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

async fn compact_wal_entries(
    rd: &mut BufReader<File>,
    wr: &mut BufWriter<File>,
    tmp: &Path,
    path: &Path,
    file_len: u64,
    ts: TxnTimeStamp,
) -> Result<usize> {
    let mut consumed = 0u64;
    let mut kept = 0usize;
    loop {
        let mut header = [0u8; WAL_ENTRY_HEADER_LEN];
        match rd.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(Error::io(path, e)),
        }
        // `size` indexes the rest of the record, so bound it against
        // the bytes left in the file before allocating or reading.
        let size = i32::from_le_bytes(header[0..4].try_into().unwrap());
        if size <= WAL_ENTRY_HEADER_LEN as i32 || size as u64 > file_len.saturating_sub(consumed) {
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
            wr.write_all(&frame).await.map_err(|e| Error::io(tmp, e))?;
            kept += 1;
        }
    }
    Ok(kept)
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
        let kept;
        {
            let src = File::open(&self.path)
                .await
                .map_err(|e| Error::io(&self.path, e))?;
            let mut rd = BufReader::new(src);
            let out = File::create(&tmp).await.map_err(|e| Error::io(&tmp, e))?;
            let mut wr = BufWriter::new(out);
            kept = compact_wal_entries(&mut rd, &mut wr, &tmp, &self.path, file_len, ts).await?;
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
#[path = "wal_manager_tests_ut.rs"]
mod tests;
