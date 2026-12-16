// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Append-only redo log, byte-compatible with the reference
//! (`src/storage/wal/`).
//!
//! The file is a stream of `WalEntry` records and nothing else — no magic, no
//! per-engine frame. An entry is (`wal_entry_impl.cpp:2180-2271`):
//!
//! ```text
//! [size: i32][checksum: u32][txn_id: i64][commit_ts: u64]   // WalEntryHeader, 24 bytes
//! [cmd_count: i32][cmd]...
//! [size: i32]                                               // the leading size, again
//! ```
//!
//! `size` counts the whole entry including both size fields; `checksum` is
//! CRC-32/IEEE over those `size` bytes with the checksum field itself zeroed.
//! The trailing copy exists so the reference's backward iterator can find the
//! previous entry; `ReadAdv` cross-checks it against the leading size.
//!
//! The reader applies the reference's three checks in the same order and with
//! the same outcome (stop replay, "this is not an entry"):
//!
//! 1. `size` must be in `(sizeof(header), bytes handed in]`
//!    (`wal_entry_impl.cpp:2229`),
//! 2. the trailing `i32` must equal `size` (`wal_entry_impl.cpp:2233`),
//! 3. the CRC, recomputed with the checksum field zeroed, must match
//!    (`wal_entry_impl.cpp:2239`).
//!
//! So a crash during append leaves a valid prefix and recovery stops at the
//! first torn / corrupt record. Appends are serialized by `&mut self` (single
//! writer), matching the engine's serial `WriteWAL` stage.

// The WAL is a **storage-layer** writer: it runs below `executor` (which owns
// the scheduler and its session/read_ts carriers), so it cannot reach
// `scheduler().spawn_blocking`, and it needs none of what that helper carries
// - a WAL job touches one `File` and no statement state. Every call here is a
// single bounded syscall (open / write / `sync_data` / rename) dispatched to
// the pool so the async worker stays free, which is exactly `AGENTS.md` §7.3.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};

use ::common::{Error, Result, TxnTimeStamp};

use crate::wal_entry::{WalEntry, WAL_ENTRY_HEADER_LEN};

// Port of the reference's `storage/wal` subsystem, one module per source
// unit. `log_file` and `bottom_executor` are done; `wal_manager` and
// `wal_entry` follow.

/// Append-only WAL writer for a single file.
///
/// One file, one writer: every method takes `&mut self`, and the engine gives
/// it exactly one owner - the flush thread in `txn::TxnManager`, which is the
/// reference's `new_flush_thread_` (`wal_manager.cppm:132`). The reference
/// keeps that thread and `wal_handle_` in one class; here the file is this
/// type and the thread wrapper is `WalFlushThread`, because the crash suite drives
/// `append`/`sync` directly on a thread of its own and must keep doing so.
pub struct WalManager {
    path: PathBuf,
    file: Arc<std::fs::File>,
    /// `NewFlush` appends a batch of entries and then fsyncs once, so the
    /// commit ts of the newest entry in the file is what that `Sync()` covers.
    ///
    /// Like the reference's `max_commit_ts_`, this starts at 0 on every open:
    /// records recovered from a non-empty active log do not seed it, so the
    /// first checkpoint after a reopen skips sealing until a new append raises
    /// this writer's high-water mark.
    appended_ts: TxnTimeStamp,
    /// Recovered records count toward size rotation before the first append.
    recovered_ts: TxnTimeStamp,
    /// Physical append sequence of this writer (increments once per successful
    /// `append`); sync frontiers use it instead of `appended_ts` because
    /// standalone checkpoint/cleanup commits can append out of commit-ts order.
    appended_seq: u64,
    /// Tracked byte length of the active WAL file to avoid an async `fstat`
    /// (`metadata().await`) on every `append`.
    file_size: u64,
    /// Seal timestamp of the last rotation. Kept inside the writer so a
    /// sealed file name can only move forward, even when a standalone write
    /// overtakes a smaller commit ts. Starts at 0 on open (the reference's
    /// `last_swap_wal_ts_` is also zero after a restart).
    last_swap: TxnTimeStamp,
    append_repair_failed: bool,
    /// Set when a rotation renamed the old log but could not open (or sync)
    /// the replacement. The writer stays disabled so an acknowledged append
    /// can never land in the old sealed inode under a filename recovery skips.
    rotate_poisoned: bool,
}

impl WalManager {
    /// Cuts a WAL file back to the end of its last whole record.
    ///
    /// Only the **tail** is ever shortened: the walk stops at the first record
    /// that does not decode, and `decode_entries` has already decided whether
    /// that is a torn tail or mid-log damage. Damage is reported instead of
    /// silently repaired, and an intact file is left untouched (no write at
    /// all when the whole file decodes).
    async fn truncate_torn_tail(path: &Path) -> Result<TxnTimeStamp> {
        let bytes = match tokio::fs::read(path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(Error::io(path, e)),
        };
        let mut rest = &bytes[..];
        let mut good = 0usize;
        let mut recovered_ts = 0;
        while !rest.is_empty() {
            match WalEntry::read_adv(rest) {
                Some((entry, size)) => {
                    recovered_ts = recovered_ts.max(entry.commit_ts);
                    rest = &rest[size..];
                    good += size;
                }
                None => break,
            }
        }
        if good == bytes.len() {
            return Ok(recovered_ts);
        }
        // Suffix data must be written before the length is cut: a crash between
        // the two leaves a longer file whose extra bytes are still a prefix of
        // the same record, which the next open repairs the same way.
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .await
            .map_err(|e| Error::io(path, e))?;
        file.set_len(good as u64)
            .await
            .map_err(|e| Error::io(path, e))?;
        file.sync_data().await.map_err(|e| Error::io(path, e))?;
        Ok(recovered_ts)
    }

    /// Opens (creating if needed) the WAL at `path` for appending.
    pub async fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        // A crash leaves the last record incomplete, and this handle appends at
        // the end of the file. Keeping those bytes would put the next commit
        // *after* a record whose declared end no longer matches anything, and
        // the following recovery would read the pair as mid-log damage - a
        // failed open where the previous decoder silently dropped the new
        // commit. Repair the tail once, here, before any append.
        let recovered_ts = Self::truncate_torn_tail(&path).await?;
        let open_path = path.clone();
        let (file, file_size) =
            tokio::task::spawn_blocking(move || -> std::io::Result<(std::fs::File, u64)> {
                if let Some(parent) = open_path.parent() {
                    crate::format::create_dir_all_synced(parent)?;
                }
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&open_path)?;
                let len = file.metadata()?.len();
                Ok((file, len))
            })
            .await
            .map_err(|e| Error::Wal(format!("WAL open join: {e}")))?
            .map_err(|e| Error::io(&path, e))?;
        sync_wal_parent(&path).await?;
        Ok(Self {
            path,
            file: Arc::new(file),
            appended_ts: 0,
            recovered_ts,
            appended_seq: 0,
            file_size,
            last_swap: 0,
            append_repair_failed: false,
            rotate_poisoned: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends one entry and returns the byte offset it started at.
    ///
    /// The actual file write runs on the blocking pool while the caller (an
    /// owned, serialized WAL operation) keeps the writer lock. Cancelling an
    /// outer request cannot drop that operation or release the writer while
    /// the kernel write is still in flight, and a runtime worker is never
    /// parked in `write`.
    pub async fn append(&mut self, entry: &WalEntry) -> Result<u64> {
        if self.append_repair_failed {
            return Err(Error::Wal(
                "WAL append disabled after a failed tail repair".into(),
            ));
        }
        if self.rotate_poisoned {
            return Err(Error::Wal(
                "WAL writer disabled after a failed rotation".into(),
            ));
        }
        let mut buf = Vec::with_capacity(entry.size_in_bytes());
        entry.write_adv(&mut buf);
        let offset = self.file_size;
        let len = buf.len() as u64;
        let file = self.file.clone();
        let write_res = tokio::task::spawn_blocking(move || {
            use std::io::Write;
            if let Err(error) = (&*file).write_all(&buf) {
                // A short write is not a complete WAL frame. Remove its bytes
                // before the next append can turn it into mid-log corruption.
                let repair = if file.metadata().is_ok_and(|meta| meta.len() == offset) {
                    Ok(())
                } else {
                    file.set_len(offset).and_then(|()| file.sync_data())
                };
                return Err((error, repair.err()));
            }
            Ok(())
        })
        .await;
        match write_res {
            Err(error) => {
                self.append_repair_failed = true;
                return Err(Error::Wal(format!("WAL append join: {error}")));
            }
            Ok(Err((error, Some(repair)))) => {
                self.append_repair_failed = true;
                return Err(Error::Wal(format!(
                    "WAL write failed ({error}), tail repair failed ({repair})"
                )));
            }
            Ok(Err((error, None))) => return Err(Error::io(&self.path, error)),
            Ok(Ok(())) => {}
        }
        self.file_size += len;
        self.appended_ts = self.appended_ts.max(entry.commit_ts);
        self.appended_seq += 1;
        // The write itself is not synced: the transaction manager owns the WAL
        // flush policy and can sync multiple appends together.
        Ok(offset)
    }

    /// The highest commit ts appended by this writer, including sealed files.
    pub fn appended_ts(&self) -> TxnTimeStamp {
        self.appended_ts
    }

    /// Physical append sequence: increments on every successful `append`,
    /// independent of the entry's commit ts.
    pub fn appended_seq(&self) -> u64 {
        self.appended_seq
    }

    /// Makes everything appended so far durable through the current file.
    pub async fn sync(&mut self) -> Result<()> {
        Self::sync_handle_to_disk(self.sync_handle()?).await
    }

    /// Shares the current inode with a caller flushing outside the write lock.
    pub fn sync_handle(&self) -> Result<Arc<std::fs::File>> {
        if self.rotate_poisoned {
            return Err(Error::Wal(
                "WAL sync disabled after a failed rotation".into(),
            ));
        }
        Ok(self.file.clone())
    }

    /// Flushes the WAL file data and any metadata required to read it.
    pub async fn sync_handle_to_disk(handle: Arc<std::fs::File>) -> Result<()> {
        tokio::task::spawn_blocking(move || handle.sync_data())
            .await
            .map_err(|e| Error::Wal(format!("WAL sync join: {e}")))?
            .map_err(|e| Error::Wal(format!("WAL sync: {e}")))
    }

    /// Seals the active log as `wal.log.{seal_ts}` and starts a fresh one.
    /// Rotation is O(1); like `WalManager::SwapWalFile` it closes the old file
    /// and renames it. The directory is synced because the rename and the new
    /// file's name only survive a power loss once the directory entry does.
    ///
    /// The writer owns `last_swap` and the rotation target: a seal that does
    /// not advance beyond the previous one is skipped (the reference's
    /// `SwapWalFile` returns on `max_commit_ts <= last_swap_wal_ts_`), and an
    /// already existing sealed file is an error rather than an overwrite.
    pub async fn rotate(&mut self, seal_ts: TxnTimeStamp) -> Result<bool> {
        if self.rotate_poisoned {
            return Err(Error::Wal(
                "WAL writer disabled after a failed rotation".into(),
            ));
        }
        if seal_ts <= self.last_swap {
            return Ok(false);
        }
        // The reference's `error_if_duplicate=true`: never rename over an
        // existing sealed segment. On Unix `rename` replaces the target
        // silently, which would lose the frame/records in the older segment.
        let sealed = self.path.with_extension(format!("log.{seal_ts}"));
        if tokio::fs::try_exists(&sealed)
            .await
            .map_err(|e| Error::io(&sealed, e))?
        {
            return Err(Error::Wal(format!(
                "sealed WAL file {} already exists",
                sealed.display()
            )));
        }
        if self.append_repair_failed {
            return Err(Error::Wal(
                "WAL rotation disabled after a failed tail repair".into(),
            ));
        }
        // The reference syncs the handle before it renames it away
        // (`WalManager::SwapWalFile`, #3534): a rename only makes the *name*
        // durable, so the contents have to be on disk first. Commit entries are
        // synced one by one, but the checkpoint frame is appended unsynced and
        // `rotate_wal_if_large` can run before `sync_wal`.
        self.sync().await?;
        tokio::fs::rename(&self.path, &sealed)
            .await
            .map_err(|e| Error::io(&sealed, e))?;
        let open_path = self.path.clone();
        let file = match tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&open_path)
        })
        .await
        {
            Ok(Ok(file)) => file,
            Ok(Err(error)) => {
                self.rotate_poisoned = true;
                return Err(Error::io(&self.path, error));
            }
            Err(error) => {
                self.rotate_poisoned = true;
                return Err(Error::Wal(format!("WAL rotate open join: {error}")));
            }
        };
        self.file = Arc::new(file);
        self.file_size = 0;
        self.last_swap = seal_ts;
        // A directory is synced through a plain `File`: `tokio::fs::File`
        // cannot open one portably, and the fsync is the whole point (the
        // rename is only durable once the directory entry is). It is still a
        // real fsync, so it stays on the blocking pool instead of a worker.
        if let Err(error) = sync_wal_parent(&self.path).await {
            self.rotate_poisoned = true;
            return Err(error);
        }
        Ok(true)
    }

    /// Rotates the active log for a checkpoint frame if it holds records and
    /// its maximum appended commit ts advances past the last seal. Runs inside
    /// the writer lock so the chosen timestamp names the exact file contents.
    pub async fn rotate_for_checkpoint(&mut self) -> Result<bool> {
        if self.file_size == 0 {
            return Ok(false);
        }
        let seal = self.appended_ts;
        self.rotate(seal).await
    }

    /// Rotates a full active log using the writer's own maximum appended
    /// commit ts, under the same serialization as [`Self::append`].
    pub async fn rotate_if_large(&mut self, threshold: u64) -> Result<bool> {
        if self.file_size < threshold {
            return Ok(false);
        }
        let seal = self.appended_ts.max(self.recovered_ts);
        self.rotate(seal).await
    }

    /// Current size of the WAL in bytes.
    pub async fn file_size(&self) -> Result<u64> {
        Ok(self.file_size)
    }

    /// Rewrites the WAL keeping only entries with `commit_ts > ts`, streaming
    /// record by record so a multi-gigabyte log never has to fit in memory.
    /// Returns the number of entries retained. The append handle is reopened on
    /// the new inode.
    pub async fn truncate_up_to_streaming(&mut self, ts: TxnTimeStamp) -> Result<usize> {
        let tmp = self.path.with_extension("log.compact");
        let file_len = self.file_size().await?;
        let mut consumed = 0u64;
        let mut kept = 0usize;
        {
            let src = File::open(&self.path)
                .await
                .map_err(|e| Error::io(&self.path, e))?;
            let mut rd = BufReader::new(src);
            let out = File::create(&tmp).await.map_err(|e| Error::io(&tmp, e))?;
            let mut wr = BufWriter::new(out);
            loop {
                let mut header = [0u8; WAL_ENTRY_HEADER_LEN];
                match rd.read_exact(&mut header).await {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(Error::io(&self.path, e)),
                }
                // `size` indexes the rest of the record, so bound it against
                // the bytes left in the file before allocating or reading.
                let size = i32::from_le_bytes(header[0..4].try_into().unwrap());
                if size <= WAL_ENTRY_HEADER_LEN as i32
                    || size as u64 > file_len.saturating_sub(consumed)
                {
                    break; // torn / corrupt tail
                }
                let mut frame = Vec::with_capacity(size as usize);
                frame.extend_from_slice(&header);
                let mut body = vec![0u8; size as usize - WAL_ENTRY_HEADER_LEN];
                if rd.read_exact(&mut body).await.is_err() {
                    break; // torn frame at the tail
                }
                frame.extend_from_slice(&body);
                let Some((entry, _)) = WalEntry::read_adv(&frame) else {
                    break; // trailing size or checksum disagrees
                };
                consumed += size as u64;
                if entry.commit_ts > ts {
                    wr.write_all(&frame).await.map_err(|e| Error::io(&tmp, e))?;
                    kept += 1;
                }
            }
            wr.flush().await.map_err(|e| Error::io(&tmp, e))?;
            // `sync_data` through the writer's own handle: `BufWriter` flushes
            // to it on `flush`, so the bytes are on the filesystem before the
            // rename below.
            wr.get_ref()
                .sync_data()
                .await
                .map_err(|e| Error::io(&tmp, e))?;
        }
        tokio::fs::rename(&tmp, &self.path)
            .await
            .map_err(|e| Error::io(&self.path, e))?;
        *self = WalManager::open(&self.path).await?;
        Ok(kept)
    }

    /// Reads every decodable entry from a WAL file path.
    ///
    /// A torn tail (the crash's last partial frame) ends the walk normally; a
    /// record that fails to decode while a valid frame still follows is an
    /// error, not a short read - see [`decode_entries`].
    pub async fn read_all(path: impl AsRef<Path>) -> Result<Vec<WalEntry>> {
        let path = path.as_ref();
        match tokio::fs::read(path).await {
            Ok(buf) => decode_entries(&buf),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    /// Replays entries with `commit_ts > checkpoint_ts` (recovery helper).
    pub async fn replay_since(
        path: impl AsRef<Path>,
        checkpoint_ts: TxnTimeStamp,
        mut f: impl FnMut(&WalEntry) -> Result<()>,
    ) -> Result<usize> {
        let mut n = 0;
        for entry in Self::read_all(path).await? {
            if entry.commit_ts > checkpoint_ts {
                f(&entry)?;
                n += 1;
            }
        }
        Ok(n)
    }

    /// Rewrites the WAL keeping only entries with `commit_ts > ts` (used at a
    /// checkpoint). Returns the number of entries retained.
    pub async fn truncate_up_to_ts(path: impl AsRef<Path>, ts: TxnTimeStamp) -> Result<usize> {
        let path = path.as_ref();
        let keep: Vec<WalEntry> = Self::read_all(path)
            .await?
            .into_iter()
            .filter(|r| r.commit_ts > ts)
            .collect();
        let tmp = path.with_extension("log.compact");
        {
            let mut f = File::create(&tmp).await.map_err(|e| Error::io(&tmp, e))?;
            for entry in &keep {
                let mut buf = Vec::with_capacity(entry.size_in_bytes());
                entry.write_adv(&mut buf);
                f.write_all(&buf).await.map_err(|e| Error::io(&tmp, e))?;
            }
            f.sync_data().await.map_err(|e| Error::io(&tmp, e))?;
        }
        tokio::fs::rename(&tmp, path)
            .await
            .map_err(|e| Error::io(path, e))?;
        sync_wal_parent(path).await?;
        Ok(keep.len())
    }
}

async fn sync_wal_parent(path: &Path) -> Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        crate::definition::format::sync_parent(&path).map_err(|e| Error::io(&path, e))
    })
    .await
    .map_err(|e| Error::Wal(format!("WAL directory sync: {e}")))?
}

/// Walks a byte buffer as a stream of `WalEntry` records.
///
/// Each iteration hands [`WalEntry::read_adv`] the rest of the buffer, which is
/// exactly the `max_bytes` the reference passes to `WalEntry::ReadAdv` from
/// `WalEntryIterator::Next`.
///
/// A record that does not decode ends the walk, because the reference stops
/// there too. The two cases are not the same, though, and this function tells
/// them apart **from the record header alone**:
///
/// - **The tail** — the header is incomplete, or the `size` it declares reaches
///   past the end of the file, or the record fills exactly the rest of the file
///   and still does not decode. Nothing was written over and nothing follows it,
///   so the prefix decoded so far is everything the log holds. A crash leaves
///   this shape, and so does a record that was written whole but corrupt at the
///   very end: the recoverable prefix is the same either way. This returns
///   `Ok`.
/// - **Damage in the middle** — the record's `size` fits and **bytes continue
///   past it**, yet the record does not decode. The reference would drop every
///   commit behind the damage; returning them as "the whole log" is how a
///   reader silently loses rows. This returns an error naming the offset and how
///   much of the file lies beyond it.
///
/// The decision deliberately never looks **inside** a record. An `AppendV2`
/// carries opaque column data, so any byte pattern at all - including the image
/// of a whole `WalEntry` - can appear in a payload; scanning one for "the next
/// frame" would report a torn tail as corruption whenever a table happened to
/// store those bytes. The header is the only part of a record whose meaning is
/// fixed, and it is enough: the `size` tells where the record would end, and the
/// file length tells whether anything follows.
pub(crate) fn decode_entries(buf: &[u8]) -> Result<Vec<WalEntry>> {
    let mut out = Vec::new();
    let mut consumed = 0usize;
    let mut rest = buf;
    while !rest.is_empty() {
        match WalEntry::read_adv(rest) {
            Some((entry, size)) => {
                out.push(entry);
                rest = &rest[size..];
                consumed += size;
            }
            None => {
                if let Some(beyond) = damage_beyond(rest) {
                    return Err(Error::Wal(format!(
                        "WAL is corrupt at offset {consumed}: a {}-byte record there does \
                         not decode, and {beyond} byte(s) of log lie beyond it",
                        declared_size(rest).unwrap_or(0)
                    )));
                }
                break;
            }
        }
    }
    Ok(out)
}

/// The `size` a record header declares, when a whole one is present.
fn declared_size(buf: &[u8]) -> Option<i64> {
    if buf.len() < crate::wal_entry::WAL_ENTRY_HEADER_LEN {
        return None;
    }
    Some(i32::from_le_bytes(buf[0..4].try_into().ok()?) as i64)
}

/// For a record that does not decode, how many bytes of log lie **beyond** it.
///
/// `None` means there are none: the header is cut short, the declared `size`
/// reaches past the end of the file, or the record ends exactly at the end of
/// the file. All three are the tail - there is no commit behind the break to
/// lose.
///
/// The writer appends a whole frame at a time, so a crash leaves either a
/// complete record or a prefix of one; a record whose `size` fits and which is
/// followed by more log is a record that was written and is wrong.
fn damage_beyond(buf: &[u8]) -> Option<usize> {
    let size = declared_size(buf)?;
    let header = crate::wal_entry::WAL_ENTRY_HEADER_LEN as i64;
    // A size that cannot describe a record is **not** automatically a tail: a
    // negative size, or one smaller than the header that carries it, is a
    // complete header holding an impossible value. If bytes follow it, that is
    // damage - a header of `-1` in front of an intact record used to end the
    // walk `Ok` and drop the record without a word.
    //
    // Size `0` is the one impossible value that stays a tail: it is what a
    // zero-filled page left by a crash looks like, and nothing in it is a
    // record to lose.
    if size < header {
        let header_len = header as usize;
        return (size != 0 && buf.len() > header_len).then(|| buf.len() - header_len);
    }
    let end = usize::try_from(size).ok()?;
    (end < buf.len()).then(|| buf.len() - end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wal_entry::{WalCmd, WalRowId};
    use tokio::fs::OpenOptions;

    fn tempdir() -> std::io::Result<tempfile::TempDir> {
        let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/wal-manager");
        std::fs::create_dir_all(&parent)?;
        tempfile::tempdir_in(parent)
    }

    fn entry(txn_id: i64, commit_ts: u64) -> WalEntry {
        WalEntry::new(txn_id, commit_ts, vec![])
    }

    /// Bytes of one entry with `txn_id = 42`, `commit_ts = 7` and two commands
    /// (`DELETE_V2` of `db1`/`t1` row `(1, 3)`, then `CHECKPOINT_V2(9)`),
    /// transcribed by hand from `wal_entry_impl.cpp:2180-2211`:
    ///
    /// ```text
    /// 4b 00 00 00              size = 75 (whole entry)
    /// 23 d1 aa 7a              CRC32IEEE with this field zeroed
    /// 2a 00 00 00 00 00 00 00  txn_id = 42
    /// 07 00 00 00 00 00 00 00  commit_ts = 7
    /// 02 00 00 00              cmd_count = 2
    /// 19                       WalCommandType::DELETE_V2
    /// 03 00 00 00 "db1"        db_name
    /// 00 00 00 00              db_id
    /// 02 00 00 00 "t1"         table_name
    /// 00 00 00 00              table_id
    /// 01 00 00 00              one row id
    /// 03 00 00 00  01 00 00 00  RowID segment_offset = 3, segment_id = 1
    ///                          (`row_id.h:36-47`: the union's `u64` value is
    ///                          written little-endian, so offset comes first)
    /// 68                       WalCommandType::CHECKPOINT_V2
    /// 09 00 00 00 00 00 00 00  max_commit_ts = 9 (i64)
    /// 4b 00 00 00              size = 75 again
    /// ```
    ///
    /// The checksum is the literal value `zlib.crc32` (== CRC-32/IEEE) yields
    /// for these bytes with the field zeroed, so this also pins the CRC
    /// algorithm.
    const GOLDEN_ENTRY: [u8; 75] = [
        0x4b, 0x00, 0x00, 0x00, 0x23, 0xd1, 0xaa, 0x7a, 0x2a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x19, 0x03,
        0x00, 0x00, 0x00, 0x64, 0x62, 0x31, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x74,
        0x31, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x68, 0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x4b, 0x00, 0x00, 0x00,
    ];

    fn golden_entry() -> WalEntry {
        WalEntry::new(
            42,
            7,
            vec![
                WalCmd::Delete {
                    db_name: "db1".to_string(),
                    db_id: String::new(),
                    table_name: "t1".to_string(),
                    table_id: String::new(),
                    row_ids: vec![WalRowId::new(1, 3)],
                },
                WalCmd::Checkpoint { max_commit_ts: 9 },
            ],
        )
    }

    #[tokio::test]
    async fn rotated_wal_retains_checkpoint_and_active_wal_frontier() {
        let dir = tempdir().unwrap();
        let mut wal = WalManager::open(dir.path().join("wal.log")).await.unwrap();
        let create = WalCmd::CreateDatabase {
            db_name: "db".into(),
            db_id: "1".into(),
            db_comment: String::new(),
        };
        wal.append(&WalEntry::new(1, 2, vec![create.clone()]))
            .await
            .unwrap();

        wal.append(&WalEntry::new(
            2,
            4,
            vec![WalCmd::Checkpoint { max_commit_ts: 3 }],
        ))
        .await
        .unwrap();
        wal.rotate(4).await.unwrap();
        wal.append(&WalEntry::new(3, 6, vec![create]))
            .await
            .unwrap();
        WalManager::sync_handle_to_disk(wal.sync_handle().unwrap())
            .await
            .unwrap();
        assert_eq!(wal.appended_ts(), 6);
        let sealed = WalManager::read_all(dir.path().join("wal.log.4"))
            .await
            .unwrap();
        assert_eq!(sealed.len(), 2);
        assert!(matches!(
            sealed[1].cmds.as_slice(),
            [WalCmd::Checkpoint { max_commit_ts: 3 }]
        ));
        let active = WalManager::read_all(wal.path()).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].commit_ts, 6);
    }

    /// The writer must produce the reference's bytes, not merely something the
    /// Rust reader understands, and the reader must accept those bytes.
    #[tokio::test]
    async fn writer_emits_the_reference_bytes_and_reader_accepts_them() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut w = WalManager::open(&path).await.unwrap();
        w.append(&golden_entry()).await.unwrap();
        drop(w);

        assert_eq!(std::fs::read(&path).unwrap(), GOLDEN_ENTRY);
        assert_eq!(
            WalManager::read_all(&path).await.unwrap(),
            vec![golden_entry()]
        );
    }

    /// Check 3 (`wal_entry_impl.cpp:2239`): a payload byte that does not match
    /// the checksum makes `ReadAdv` reject the entry, so replay stops there.
    #[tokio::test]
    async fn a_corrupt_byte_fails_the_checksum() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut bytes = GOLDEN_ENTRY.to_vec();
        bytes[33] ^= 0xFF; // inside the `db1` string
        std::fs::write(&path, &bytes).unwrap();
        assert!(WalManager::read_all(&path).await.unwrap().is_empty());
    }

    /// Damage in the **middle** of a log is an error, not a shorter log.
    ///
    /// A torn tail is normal: nothing follows it, so the decoded prefix is the
    /// whole log. A record that fails to decode while **more log follows it** is
    /// a different thing - the commits behind it are lost if the reader calls
    /// the prefix "everything" - so `read_all` must report it.
    #[tokio::test]
    async fn a_corrupt_record_in_the_middle_is_reported() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let second = entry(43, 8);
        let mut bytes = GOLDEN_ENTRY.to_vec();
        second.write_adv(&mut bytes);
        let beyond = bytes.len() - GOLDEN_ENTRY.len();
        // Damage the first record's payload, leaving the second intact.
        bytes[33] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        let err = WalManager::read_all(&path).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("offset 0"),
            "error should name the offset: {msg}"
        );
        assert!(
            msg.contains(&format!("{beyond} byte(s) of log lie beyond it")),
            "error should say how much log the damage hides: {msg}"
        );
    }

    /// An impossible size in a header is damage when a record follows it.
    ///
    /// A negative size, or one smaller than the header itself, describes no
    /// record at all; treating it as a tail ended the walk `Ok` and dropped the
    /// intact records behind it. Size `0` stays a tail: that is a zero-filled
    /// page, not a record to lose.
    #[tokio::test]
    async fn an_impossible_size_with_bytes_behind_it_is_damage() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut bytes = Vec::new();
        for bad in [-1i32, 1, 23] {
            bytes.clear();
            bytes.extend_from_slice(&bad.to_le_bytes());
            bytes.extend_from_slice(&[0u8; 20]); // rest of a 24-byte header
            bytes.extend_from_slice(&GOLDEN_ENTRY); // an intact record behind it
            std::fs::write(&path, &bytes).unwrap();
            let err = match WalManager::read_all(&path).await {
                Ok(entries) => panic!("size {bad} should be damage, got {} entries", entries.len()),
                Err(err) => err,
            };
            assert!(err.to_string().contains("corrupt at offset 0"), "{err}");
        }
        // `0` is the zero-filled tail a crash can leave: recoverable.
        bytes.clear();
        bytes.extend_from_slice(&0i32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 20]);
        std::fs::write(&path, &bytes).unwrap();
        assert!(WalManager::read_all(&path).await.unwrap().is_empty());
    }

    /// Opening a WAL that ends in a torn record cuts it back, so the next
    /// append cannot turn the tear into mid-log damage.
    ///
    /// Appends go to the end of the file. Leaving the torn bytes there put the
    /// next commit behind a record whose declared end matches nothing, and the
    /// following recovery reported corruption instead of opening.
    #[tokio::test]
    async fn opening_repairs_a_torn_tail_before_appending() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut bytes = GOLDEN_ENTRY.to_vec();
        // A record whose declared size reaches past the end of the file.
        bytes.extend_from_slice(&200i32.to_le_bytes());
        bytes.extend_from_slice(&[0x11u8; 40]);
        std::fs::write(&path, &bytes).unwrap();

        let mut wal = WalManager::open(&path).await.unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap().len(),
            GOLDEN_ENTRY.len(),
            "the torn tail must be cut before the first append"
        );
        // The next commit lands right after the last whole record, and the file
        // decodes cleanly - no mid-log damage.
        wal.append(&entry(43, 8)).await.unwrap();
        drop(wal);
        let records = WalManager::read_all(&path).await.unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].commit_ts, 8);
    }

    /// A record's own bytes inside a row payload do not change the verdict.
    ///
    /// An `AppendV2` carries opaque column data, so a table can legitimately
    /// store the exact image of a whole `WalEntry` (as a `UInt8` embedding, for
    /// one) - checksum included, since the CRC is over the frame. A reader that
    /// scanned the payload for "the next frame" would find that image and call
    /// this torn tail mid-log damage, refusing a directory the reference
    /// recovers. The verdict comes from the header: the declared size reaches
    /// past the end of the file, so nothing lies beyond the break.
    #[tokio::test]
    async fn an_embedded_frame_does_not_change_the_verdict() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        // An outer record whose payload holds the golden entry's bytes and then
        // a partial fill; the crash cut it before the declared size.
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&200i32.to_le_bytes()); // declared size, more than follows
        bytes.extend_from_slice(&0u32.to_le_bytes()); // checksum
        bytes.extend_from_slice(&7i64.to_le_bytes()); // txn id
        bytes.extend_from_slice(&9u64.to_le_bytes()); // commit ts
        bytes.extend_from_slice(&1i32.to_le_bytes()); // one command
        bytes.push(24); // APPEND_V2
        bytes.extend_from_slice(&GOLDEN_ENTRY); // the "row data"
        bytes.extend_from_slice(&[0xA5u8; 40]); // the rest of that row data
        std::fs::write(&path, &bytes).unwrap();
        assert!(
            WalManager::read_all(&path).await.unwrap().is_empty(),
            "a complete frame inside a payload must not be mistaken for a boundary"
        );
    }

    /// The same bytes with the damage in the **last** record still decode to
    /// the intact prefix: that is a torn tail, not corruption.
    #[tokio::test]
    async fn a_corrupt_last_record_keeps_the_prefix() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut bytes = GOLDEN_ENTRY.to_vec();
        entry(43, 8).write_adv(&mut bytes);
        let tail = bytes.len();
        // Inside the second record's `txn_id`: the CRC covers it, and no frame
        // follows, so this is a torn tail.
        bytes[tail - 20] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(
            WalManager::read_all(&path).await.unwrap(),
            vec![golden_entry()]
        );
    }

    /// Check 2 (`wal_entry_impl.cpp:2233`): the trailing `i32` must repeat the
    /// leading size.
    #[tokio::test]
    async fn a_mismatched_trailing_size_is_rejected() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut bytes = GOLDEN_ENTRY.to_vec();
        let wrong = 74i32;
        bytes[71..75].copy_from_slice(&wrong.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert!(WalManager::read_all(&path).await.unwrap().is_empty());
    }

    /// Check 1 (`wal_entry_impl.cpp:2229`): the leading size may not exceed the
    /// bytes handed to `ReadAdv` — a torn tail is not an entry.
    #[tokio::test]
    async fn a_truncated_entry_is_rejected() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        std::fs::write(&path, &GOLDEN_ENTRY[..71]).unwrap();
        assert!(WalManager::read_all(&path).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rotation_seals_the_active_log() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut w = WalManager::open(&path).await.unwrap();
        w.append(&entry(1, 1)).await.unwrap();
        w.rotate(1).await.unwrap();
        w.append(&entry(2, 2)).await.unwrap();
        assert!(dir.path().join("wal.log.1").exists());
        assert_eq!(WalManager::read_all(&path).await.unwrap().len(), 1);
        assert_eq!(
            WalManager::read_all(dir.path().join("wal.log.1"))
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn recovered_size_rotation_and_poisoned_sync() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut w = WalManager::open(&path).await.unwrap();
        w.append(&entry(1, 6)).await.unwrap();
        w.append(&entry(2, 4)).await.unwrap();
        drop(w);
        let mut w = WalManager::open(&path).await.unwrap();
        assert!(!w.rotate_for_checkpoint().await.unwrap());
        assert!(w.rotate_if_large(1).await.unwrap());
        assert!(dir.path().join("wal.log.6").exists());
        w.rotate_poisoned = true;
        assert!(w.sync().await.is_err());
    }

    #[tokio::test]
    async fn rotation_refuses_to_overwrite_an_existing_seal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut w = WalManager::open(&path).await.unwrap();
        w.append(&entry(1, 1)).await.unwrap();
        assert!(w.rotate(1).await.unwrap(), "first seal must advance");
        assert!(
            !w.rotate(1).await.unwrap(),
            "a second rotation at the same seal timestamp must be skipped"
        );
        let sealed = dir.path().join("wal.log.2");
        std::fs::write(&sealed, b"keep-me").unwrap();
        w.append(&entry(2, 1)).await.unwrap();
        let error = w.rotate(2).await.unwrap_err();
        assert!(
            error.to_string().contains("already exists"),
            "unexpected error: {error}"
        );
        assert_eq!(std::fs::read(&sealed).unwrap(), b"keep-me");
        assert!(!w.rotate(1).await.unwrap());
        assert_eq!(std::fs::read(&sealed).unwrap(), b"keep-me");
    }

    #[tokio::test]
    async fn streaming_truncate_keeps_only_newer_records() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut w = WalManager::open(&path).await.unwrap();
        for ts in 1..=10u64 {
            w.append(&entry(ts as i64, ts)).await.unwrap();
        }
        assert_eq!(w.truncate_up_to_streaming(6).await.unwrap(), 4);
        let recs = WalManager::read_all(&path).await.unwrap();
        assert_eq!(
            recs.iter().map(|r| r.commit_ts).collect::<Vec<_>>(),
            vec![7, 8, 9, 10]
        );
        // the append handle points at the rewritten file
        w.append(&entry(11, 11)).await.unwrap();
        assert_eq!(WalManager::read_all(&path).await.unwrap().len(), 5);
    }

    #[tokio::test]
    async fn a_rejected_append_preserves_the_next_frame_boundary() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut wal = WalManager::open(&path).await.unwrap();
        wal.append(&WalEntry::new(1, 10, vec![])).await.unwrap();
        let length = wal.file_size;
        let writable =
            std::mem::replace(&mut wal.file, Arc::new(std::fs::File::open(&path).unwrap()));
        assert!(wal.append(&WalEntry::new(2, 20, vec![])).await.is_err());
        assert_eq!(wal.file_size, length);

        wal.file = writable;
        assert_eq!(
            wal.append(&WalEntry::new(3, 30, vec![])).await.unwrap(),
            length
        );
        let frames = WalManager::read_all(&path).await.unwrap();
        assert_eq!(
            frames
                .iter()
                .map(|frame| frame.commit_ts)
                .collect::<Vec<_>>(),
            [10, 30]
        );
    }

    #[tokio::test]
    async fn append_and_read_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut w = WalManager::open(&path).await.unwrap();
        w.append(&WalEntry::new(1, 10, vec![])).await.unwrap();
        w.append(&WalEntry::new(
            2,
            20,
            vec![WalCmd::Checkpoint { max_commit_ts: 9 }],
        ))
        .await
        .unwrap();

        let recs = WalManager::read_all(&path).await.unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0], WalEntry::new(1, 10, vec![]));
        assert_eq!(
            recs[1],
            WalEntry::new(2, 20, vec![WalCmd::Checkpoint { max_commit_ts: 9 }])
        );
    }

    #[tokio::test]
    async fn torn_tail_is_ignored() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        {
            let mut w = WalManager::open(&path).await.unwrap();
            w.append(&entry(1, 10)).await.unwrap();
        }
        // simulate a crash mid-append: a header claiming more bytes than exist
        {
            let mut f = OpenOptions::new().append(true).open(&path).await.unwrap();
            f.write_all(&4096i32.to_le_bytes()).await.unwrap();
            f.write_all(&0u32.to_le_bytes()).await.unwrap();
            f.write_all(&0u64.to_le_bytes()).await.unwrap();
            f.write_all(&0u64.to_le_bytes()).await.unwrap();
            f.sync_data().await.unwrap();
        }
        let recs = WalManager::read_all(&path).await.unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].txn_id, 1);
    }

    #[tokio::test]
    async fn replay_since_filters_by_commit_ts() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut w = WalManager::open(&path).await.unwrap();
        for i in 1..=5u64 {
            w.append(&entry(i as i64, i)).await.unwrap();
        }
        drop(w);
        let mut seen = vec![];
        let n = WalManager::replay_since(&path, 3, |r| {
            seen.push(r.txn_id);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(seen, vec![4, 5]);
    }

    #[tokio::test]
    async fn truncate_keeps_tail() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut w = WalManager::open(&path).await.unwrap();
        for i in 1..=5u64 {
            w.append(&entry(i as i64, i)).await.unwrap();
        }
        drop(w);
        let kept = WalManager::truncate_up_to_ts(&path, 3).await.unwrap();
        assert_eq!(kept, 2);
        let recs = WalManager::read_all(&path).await.unwrap();
        assert_eq!(
            recs.iter().map(|r| r.txn_id).collect::<Vec<_>>(),
            vec![4, 5]
        );
    }
}
