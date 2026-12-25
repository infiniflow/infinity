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

//! Timestamp-array MVCC (`BlockVersion`), mirroring Infinity's
//! `src/storage/catalog/meta/block_version.cppm`.
//!
//! Rows are never mutated in place: an update is *delete + append*. Visibility
//! is decided by comparing per-row delete timestamps and per-append create
//! timestamps against the reader's `begin_ts` (snapshot isolation by timestamp).
//! This deliberately does **not** use KV snapshots (plan 附录 A.2).

use ::common::{Error, Result, TxnTimeStamp};

use crate::format::BlockVersionFile;

/// One append batch: `row_count` rows are visible in total at `create_ts`.
///
/// C++: `CreateField` (`block_version.cppm:27`); `row_count_` is the
/// **cumulative** row count, not the batch size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateField {
    pub create_ts: TxnTimeStamp,
    pub row_count: i64,
}

/// MVCC state of a single block.
///
/// C++: `BlockVersion` (`block_version.cppm:44`). `deleted` is pre-sized to the
/// block capacity, so `delete(offset, ts)` addresses a slot directly, exactly
/// like the reference's `deleted_[offset]`.
#[derive(Debug, Clone, Default)]
pub struct BlockVersion {
    created: Vec<CreateField>,
    /// Per-slot delete timestamp; `0` means "not deleted".
    deleted: Vec<TxnTimeStamp>,
    latest_change_ts: TxnTimeStamp,
}

impl BlockVersion {
    /// C++: `explicit BlockVersion(size_t capacity)`.
    pub fn new(capacity: usize) -> Self {
        Self {
            created: Vec::new(),
            deleted: vec![0; capacity],
            latest_change_ts: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.deleted.len()
    }

    /// C++: `BlockVersion::Append(commit_ts, row_count)` — `row_count` is the
    /// cumulative number of rows after this batch.
    pub fn append(&mut self, commit_ts: TxnTimeStamp, row_count: i64) {
        self.created.push(CreateField {
            create_ts: commit_ts,
            row_count,
        });
        self.latest_change_ts = commit_ts;
    }

    /// C++: `BlockVersion::CommitAppend` — rewrites the batch first appended at
    /// `save_ts` once its real commit timestamp is known.
    pub fn commit_append(&mut self, save_ts: TxnTimeStamp, commit_ts: TxnTimeStamp) {
        for field in &mut self.created {
            if field.create_ts == save_ts {
                field.create_ts = commit_ts;
                break;
            }
        }
        self.latest_change_ts = commit_ts;
    }

    /// C++: `BlockVersion::Delete` — deleting a slot twice is a write-write
    /// conflict (`Status::TxnWWConflict`).
    pub fn delete(&mut self, offset: usize, commit_ts: TxnTimeStamp) -> Result<()> {
        let Some(slot) = self.deleted.get_mut(offset) else {
            return Err(Error::Storage(format!(
                "delete offset {offset} out of range"
            )));
        };
        if *slot != 0 {
            return Err(Error::TxnConflict(format!(
                "Delete twice at offset: {offset}, commit_ts: {commit_ts}, old_ts: {slot}"
            )));
        }
        *slot = commit_ts;
        self.latest_change_ts = commit_ts;
        Ok(())
    }

    /// C++: `BlockVersion::RollbackDelete`.
    pub fn rollback_delete(&mut self, offset: usize) {
        if let Some(slot) = self.deleted.get_mut(offset) {
            *slot = 0;
        }
    }

    /// C++: `BlockVersion::CheckDelete` — `deleted[offset] != 0 && <= check_ts`;
    /// an out-of-range offset is visible.
    pub fn check_delete(&self, offset: usize, check_ts: TxnTimeStamp) -> bool {
        match self.deleted.get(offset) {
            Some(&d) => d != 0 && d <= check_ts,
            None => false,
        }
    }

    /// C++: `BlockVersion::GetDeleteTS` — `size` slots starting at `offset`.
    pub fn get_delete_ts(&self, offset: usize, size: usize) -> Vec<TxnTimeStamp> {
        (offset..offset + size)
            .map(|i| self.deleted.get(i).copied().unwrap_or(0))
            .collect()
    }

    /// C++: `BlockVersion::GetCreateTS` — the create timestamp of each of
    /// `size` rows starting at `offset`.
    pub fn get_create_ts(&self, offset: usize, size: usize) -> Vec<TxnTimeStamp> {
        (offset..offset + size)
            .map(|i| self.row_create_ts(i))
            .collect()
    }

    /// Rows ever appended (the last batch's cumulative count).
    pub fn total_rows(&self) -> usize {
        self.created
            .last()
            .map(|f| f.row_count.max(0) as usize)
            .unwrap_or(0)
    }

    /// C++: `BlockVersion::GetRowCount(TxnTimeStamp)` — rows created at or
    /// before `begin_ts`.
    pub fn row_count(&self, begin_ts: TxnTimeStamp) -> usize {
        self.created
            .iter()
            .rev()
            .find(|f| f.create_ts <= begin_ts)
            .map(|f| f.row_count.max(0) as usize)
            .unwrap_or(0)
    }

    /// C++: `BlockVersion::GetCommitRowCount(commit_ts)` — the
    /// `(offset, count)` of the append batch committed exactly at
    /// `commit_ts`, so a reader outside the append txn can still see it:
    /// `rows_visible_at(begin_ts) + count`.
    ///
    /// Returns `(0, 0)` when no batch was committed at `commit_ts`, and for
    /// `MAX_TIMESTAMP` (the reference's "no commit ts" sentinel).
    pub fn commit_row_count(&self, commit_ts: TxnTimeStamp) -> (u16, i32) {
        if commit_ts == TxnTimeStamp::MAX {
            return (0, 0);
        }
        // `lower_bound` on `create_ts >= commit_ts`.
        let index = self.created.partition_point(|f| f.create_ts < commit_ts);
        let Some(field) = self.created.get(index) else {
            return (0, 0);
        };
        if field.create_ts != commit_ts {
            return (0, 0);
        }
        let total_cnt = field.row_count;
        let offset = if index == 0 {
            0
        } else {
            self.created[index - 1].row_count
        };
        (offset as u16, (total_cnt - offset) as i32)
    }

    /// The create timestamp of the row at `offset` (0 if out of range).
    pub fn row_create_ts(&self, offset: usize) -> TxnTimeStamp {
        let offset = offset as i64;
        self.created
            .iter()
            .find(|f| offset < f.row_count)
            .map(|f| f.create_ts)
            .unwrap_or(0)
    }

    /// Rows visible to snapshot `ts`: created `<= ts` and not deleted `<= ts`.
    pub fn visible_row_count(&self, ts: TxnTimeStamp) -> usize {
        (0..self.total_rows())
            .filter(|&o| self.row_create_ts(o) <= ts && !self.check_delete(o, ts))
            .count()
    }

    /// C++: `BlockVersion::latest_change_ts`.
    pub fn latest_change_ts(&self) -> TxnTimeStamp {
        self.latest_change_ts
    }

    /// C++: `BlockVersion::SaveToFile(checkpoint_ts, file_handle)` — the
    /// checkpoint-pruned `version` file.
    ///
    /// Only appends committed at or before `checkpoint_ts` are written; the
    /// rest are trimmed because the WAL replay after that checkpoint will
    /// re-append them. Delete timestamps above the checkpoint are written as
    /// `0` for the same reason. The byte layout is exactly
    /// [`BlockVersion::spill_to_file`] (and the reference's): a `u16` create
    /// count, that many `(u64 create_ts, i64 cumulative_row_count)` pairs, a
    /// `u16` capacity and one `u64` delete timestamp per slot.
    ///
    /// Returns the bytes and the reference's return value: `false` when
    /// anything was pruned (`is_modified`), i.e. the file changed relative to
    /// a checkpoint-free dump.
    pub fn save_to_file(&self, checkpoint_ts: TxnTimeStamp) -> (Vec<u8>, bool) {
        let mut create_size = self.created.len();
        let mut is_modified = false;
        while create_size > 0 && self.created[create_size - 1].create_ts > checkpoint_ts {
            create_size -= 1;
            is_modified = true;
        }
        let created = crate::format::CreatedRecords::Owned(
            self.created[..create_size]
                .iter()
                .map(|f| crate::format::VersionCreate {
                    create_ts: f.create_ts,
                    cumulative_row_count: f.row_count,
                })
                .collect(),
        );
        let deleted: Vec<TxnTimeStamp> = self
            .deleted
            .iter()
            .map(|&ts| {
                if ts <= checkpoint_ts {
                    ts
                } else {
                    is_modified = true;
                    0
                }
            })
            .collect();
        (
            BlockVersionFile {
                created,
                deleted: crate::format::DeletedSlots::Owned(deleted),
            }
            .encode(),
            !is_modified,
        )
    }

    /// C++: `BlockVersion::SpillToFile` — the serialized `version` file.
    pub fn spill_to_file(&self) -> Vec<u8> {
        let created = crate::format::CreatedRecords::Owned(
            self.created
                .iter()
                .map(|f| crate::format::VersionCreate {
                    create_ts: f.create_ts,
                    cumulative_row_count: f.row_count,
                })
                .collect(),
        );
        BlockVersionFile {
            created,
            deleted: crate::format::DeletedSlots::Owned(self.deleted.clone()),
        }
        .encode()
    }

    /// C++: `BlockVersion::LoadFromFile`.
    pub fn load_from_file(bytes: &[u8]) -> Result<Self> {
        let file = BlockVersionFile::decode(bytes)
            .map_err(|e| Error::Storage(format!("block version file: {e:?}")))?;
        let created = (0..file.created.len())
            .filter_map(|i| file.created.get(i))
            .map(|c| CreateField {
                create_ts: c.create_ts,
                row_count: c.cumulative_row_count,
            })
            .collect();
        let deleted = file.deleted.to_vec();
        Ok(Self {
            latest_change_ts: deleted.iter().copied().max().unwrap_or(0),
            created,
            deleted,
        })
    }

    /// C++: `BlockVersion::RestoreFromSnapshot(commit_ts)` — all appends
    /// collapse into one batch of the same total size, and every deleted slot
    /// moves to `commit_ts`; used when a block is restored from a table
    /// snapshot, where the whole block became visible at the snapshot's
    /// commit timestamp.
    pub fn restore_from_snapshot(&mut self, commit_ts: TxnTimeStamp) {
        let row_count = self.created.last().map(|f| f.row_count).unwrap_or(0);
        self.created.clear();
        self.created.push(CreateField {
            create_ts: commit_ts,
            row_count,
        });
        for ts in &mut self.deleted {
            if *ts != 0 {
                *ts = commit_ts;
            }
        }
        self.latest_change_ts = commit_ts;
    }
}

#[cfg(test)]
#[path = "mvcc_tests_ut.rs"]
mod tests;
