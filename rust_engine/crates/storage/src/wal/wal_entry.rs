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

//! Structured WAL entries — the counterpart of the reference's `WalEntry`,
//! `WalCmd*`, `WalEntryIterator` and `WalListIterator`
//! (`src/storage/wal/wal_entry.cppm`, `wal_entry_impl.cpp`).
//!
//! [`crate::wal::WalManager`] writes the bytes of [`WalEntry::write_adv`]
//! directly; there is no engine-private frame around them.
//!
//! # Wire format
//!
//! An entry is serialized exactly like the reference
//! (`wal_entry_impl.cpp:2193`):
//!
//! ```text
//! [size: i32][checksum: u32][txn_id: i64][commit_ts: u64]
//! [cmd_count: i32][cmd]...
//! [size: i32]                       // copy of the leading size
//! ```
//!
//! `size` counts the whole entry including both size fields; `checksum` is
//! CRC-32/IEEE over those `size` bytes with the checksum field itself zeroed
//! (`wal_entry_impl.cpp:2203-2210`). The trailing copy lets the backward
//! iterator find the previous entry; `ReadAdv` cross-checks it against the
//! leading size (`wal_entry_impl.cpp:2233`).
//!
//! Strings are `[len: i32][bytes]`, integers little-endian. The payloads of the
//! individual commands follow `WalCmd*::WriteAdv`.
//!
//! Two payloads are *not* the reference's bytes, and cannot be without porting
//! the reference's storage encoding:
//!
//! * `WalCmd::Append` embeds a `DataBlock`, whose serialization is this
//!   storage layer's own self-describing column frame (see
//!   [`crate::data_block::Column::write_adv`] and its "design change" note).
//! * `WalCmd::KvBatch` (`WalCommandType::KvBatch`, 102) is a Rust-engine
//!   extension with no reference counterpart at all; it carries catalog/DDL
//!   records whose value codec lives in `infinity-catalog`.
//!
//! The remaining command payloads carry the reference's own scalars
//! (`i32`/`u64`/`[len][bytes]` in the reference order), with one exception:
//! the nested `TableDef`/`ColumnDef`/`IndexBase` blobs of
//! `CreateTable`/`AddColumns`/`CreateIndex` are this crate's own layout, not
//! the reference's `WriteAdv` chains (which carry `DataType` type info,
//! `ConstantExpr` defaults, bloom flags and per-index-type option structs the
//! Rust model does not have). The commit path never emits those commands — see
//! `infinity-txn`'s `build_commands` — so they exist only for round-tripping
//! entries this engine wrote.

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use ::common::{Error, LogicalType, Result, TxnTimeStamp};

use crate::crc::{crc32_ieee, Crc32};
use crate::data_block::{BlockValue, Column, ColumnVector, DataBlock};

/// `WalEntryHeader` (`wal_entry.cppm:879`) is 24 bytes on the wire.
pub const WAL_ENTRY_HEADER_LEN: usize = 24;

/// C++: `WalCommandType` (`wal_entry.cppm:42`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i8)]
pub enum WalCommandType {
    Invalid = 0,
    CreateDatabaseV2 = 8,
    DropDatabaseV2 = 9,
    CreateTableV2 = 10,
    DropTableV2 = 11,
    AlterInfoV2 = 12,
    CreateIndexV2 = 13,
    DropIndexV2 = 14,
    ImportV2 = 23,
    AppendV2 = 24,
    DeleteV2 = 25,
    RenameTableV2 = 43,
    AddColumnsV2 = 44,
    DropColumnsV2 = 45,
    AlterIndexV2 = 46,
    CheckpointV2 = 104,
    CompactV2 = 105,
    DumpIndexV2 = 107,
    Cleanup = 108,
    CreateTableSnapshot = 110,
    CreateDbSnapshot = 111,
    CreateSystemSnapshot = 112,
    RestoreTableSnapshot = 113,
    RestoreDatabaseSnapshot = 114,
    RestoreSystemSnapshot = 115,
    /// **Rust-engine extension** (no C++ counterpart): the cells an in-place
    /// `UPDATE` of non-indexed columns changed. Replay re-applies them to the
    /// patch journal; 116 is beyond the reference enum's largest value.
    PatchV2 = 116,
    /// **Rust-engine extension** (no C++ counterpart; 102 is unused by the
    /// reference enum). Carries the exact KV write batch of the commands the
    /// committing layer can identify but not encode in one of the typed
    /// payloads above (catalog/DDL records, whose codec lives in
    /// `infinity-catalog`, and data values that are not valid UTF-8 row text).
    /// Replay applies the batch as-is; see [`KvBatchKind`].
    KvBatch = 102,
}

impl WalCommandType {
    fn from_i8(v: i8) -> Option<Self> {
        Some(match v {
            0 => Self::Invalid,
            8 => Self::CreateDatabaseV2,
            9 => Self::DropDatabaseV2,
            10 => Self::CreateTableV2,
            11 => Self::DropTableV2,
            12 => Self::AlterInfoV2,
            13 => Self::CreateIndexV2,
            14 => Self::DropIndexV2,
            23 => Self::ImportV2,
            24 => Self::AppendV2,
            25 => Self::DeleteV2,
            43 => Self::RenameTableV2,
            44 => Self::AddColumnsV2,
            45 => Self::DropColumnsV2,
            46 => Self::AlterIndexV2,
            104 => Self::CheckpointV2,
            105 => Self::CompactV2,
            107 => Self::DumpIndexV2,
            108 => Self::Cleanup,
            110 => Self::CreateTableSnapshot,
            111 => Self::CreateDbSnapshot,
            112 => Self::CreateSystemSnapshot,
            113 => Self::RestoreTableSnapshot,
            114 => Self::RestoreDatabaseSnapshot,
            115 => Self::RestoreSystemSnapshot,
            116 => Self::PatchV2,
            102 => Self::KvBatch,
            _ => return None,
        })
    }
}

/// C++: `RowID` (`src/parser/type/complex/row_id.h:27`): 8 bytes, written as
/// the little-endian `u64` value, i.e. `segment_offset` first and
/// `segment_id` second. (The Rust engine's [`::common::RowID`] is that
/// same packed `u64`; WAL entries keep the reference's pair.)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct WalRowId {
    pub segment_id: u32,
    pub segment_offset: u32,
}

impl WalRowId {
    pub fn new(segment_id: u32, segment_offset: u32) -> Self {
        Self {
            segment_id,
            segment_offset,
        }
    }

    /// The engine's packed row sequence (`segment_id << 32 | segment_offset`),
    /// the `seq` in the `row:{table}:{seq}` / `del:{table}:{seq}` keys.
    pub fn to_u64(self) -> u64 {
        ((self.segment_id as u64) << 32) | self.segment_offset as u64
    }

    /// Inverse of [`WalRowId::to_u64`].
    pub fn from_u64(seq: u64) -> Self {
        Self {
            segment_id: (seq >> 32) as u32,
            segment_offset: seq as u32,
        }
    }
}

/// C++: `ConstraintType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstraintType {
    PrimaryKey = 1,
    NotNull = 2,
    Unique = 3,
    Invalid = 4,
}

/// C++: `ColumnDef` as carried by `WalCmdCreateTableV2`/`WalCmdAddColumnsV2`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalColumnDef {
    pub column_id: u32,
    pub name: String,
    pub logical_type: LogicalType,
    pub constraints: Vec<ConstraintType>,
}

/// C++: `TableDef` as carried by `WalCmdCreateTableV2`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalTableDef {
    pub db_name: String,
    pub table_name: String,
    pub table_id: String,
    pub comment: String,
    pub columns: Vec<WalColumnDef>,
}

impl WalTableDef {
    pub fn new(
        db_name: impl Into<String>,
        table_name: impl Into<String>,
        table_id: impl Into<String>,
        comment: impl Into<String>,
        columns: Vec<WalColumnDef>,
    ) -> Self {
        Self {
            db_name: db_name.into(),
            table_name: table_name.into(),
            table_id: table_id.into(),
            comment: comment.into(),
            columns,
        }
    }
}

/// C++: `IndexBase` as carried by `WalCmdCreateIndexV2`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalIndexBase {
    pub index_name: String,
    pub comment: String,
    pub index_id: String,
    pub column_names: Vec<String>,
    pub index_type: String,
    pub params: Vec<(String, String)>,
}

impl WalIndexBase {
    pub fn new(
        index_name: impl Into<String>,
        comment: impl Into<String>,
        index_id: impl Into<String>,
        column_names: Vec<String>,
        index_type: impl Into<String>,
        params: Vec<(String, String)>,
    ) -> Self {
        Self {
            index_name: index_name.into(),
            comment: comment.into(),
            index_id: index_id.into(),
            column_names,
            index_type: index_type.into(),
            params,
        }
    }
}

/// What a [`WalCmd::KvBatch`] carries. Rust-engine extension; see
/// [`WalCommandType::KvBatch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum KvBatchKind {
    /// Catalog / DDL records (`db:`, `tbl:`, `tblname:`, `idx:`, counters…).
    /// Their value codec lives in `infinity-catalog` (`TableMeta::encode`),
    /// and replaying them as typed `WalCmdCreateTableV2`/… needs the catalog
    /// operations the executor owns, so the exact records ride along here.
    Catalog = 1,
    /// Any other record the committing layer cannot type (snapshot blobs,
    /// non-UTF-8 row values, …).
    Other = 2,
    /// Keys to **remove** from the KV, not records to write. The keys carry a
    /// placeholder value (the record they delete is gone, so there is nothing
    /// to store); replay applies them as deletions. Kept apart from the two
    /// kinds above because a batch that only deletes has no record to write,
    /// and because a key can be deleted in the same transaction that writes
    /// others.
    Delete = 3,
}

impl KvBatchKind {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Catalog,
            2 => Self::Other,
            3 => Self::Delete,
            _ => return None,
        })
    }
}

/// C++: `WalBlockInfo` (`wal_entry.cppm:93`). `BlockID` is `u16`
/// (`src/common/infinity_type.cppm:30`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalBlockInfo {
    pub block_id: u16,
    pub row_count: u16,
    pub row_capacity: u16,
    /// `(buffer_count, last_chunk_offset)` per column outline.
    pub outline_infos: Vec<(u32, u64)>,
}

/// C++: `WalSegmentInfo` (`wal_entry.cppm:114`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalSegmentInfo {
    pub segment_id: u32,
    pub column_count: u64,
    pub row_count: u64,
    pub actual_row_count: u64,
    pub row_capacity: u64,
    pub block_infos: Vec<WalBlockInfo>,
}

/// C++: `WalChunkIndexInfo` (`wal_entry.cppm:156`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalChunkIndexInfo {
    pub chunk_id: u32,
    pub base_name: String,
    pub base_row_id: WalRowId,
    pub row_count: u32,
    pub term_count: u32,
    pub index_size: u32,
    pub deprecate_ts: TxnTimeStamp,
}

/// C++: `WalSegmentIndexInfo` (`wal_entry.cppm:181`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalSegmentIndexInfo {
    pub segment_id: u32,
    pub chunk_infos: Vec<WalChunkIndexInfo>,
}

/// C++: `WalCmd` hierarchy (`wal_entry.cppm:202-877`).
#[derive(Clone, Debug, PartialEq)]
pub enum WalCmd {
    CreateDatabase {
        db_name: String,
        db_id: String,
        db_comment: String,
    },
    DropDatabase {
        db_name: String,
        db_id: String,
        create_ts: TxnTimeStamp,
    },
    CreateTable {
        db_name: String,
        db_id: String,
        table_id: String,
        table_def: crate::wal::ddl_def::TableDef,
    },
    DropTable {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        create_ts: TxnTimeStamp,
        table_key: String,
    },
    CreateIndex {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        index_id: String,
        index_base: crate::wal::index_def::IndexDef,
        segment_index_infos: Vec<WalSegmentIndexInfo>,
        table_key: String,
    },
    DropIndex {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        index_name: String,
        index_id: String,
        create_ts: TxnTimeStamp,
        index_key: String,
    },
    Import {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        segment_info: WalSegmentInfo,
    },
    Append {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        row_ranges: Vec<(WalRowId, u64)>,
        /// The rows, in the reference's `DataBlock` form (`wal::block`).
        block: Vec<crate::wal::block::BlockColumn>,
    },
    Delete {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        row_ids: Vec<WalRowId>,
    },
    /// **Rust-engine extension**: an in-place `UPDATE` of columns no index
    /// reads. `row_ids[k]` names the row whose cells are row `k` of `block`;
    /// `columns` lists the changed columns' ids in the block's column order
    /// (the block carries **only** those changed columns, one per row).
    Patch {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        row_ids: Vec<WalRowId>,
        columns: Vec<u64>,
        block: Vec<crate::wal::block::BlockColumn>,
    },
    Checkpoint {
        max_commit_ts: TxnTimeStamp,
    },
    Compact {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        index_names: Vec<String>,
        index_ids: Vec<String>,
        new_segment_infos: Vec<WalSegmentInfo>,
        deprecated_segment_ids: Vec<u32>,
    },
    DumpIndex {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        index_name: String,
        index_id: String,
        segment_id: u32,
        chunk_infos: Vec<WalChunkIndexInfo>,
        deprecate_ids: Vec<u32>,
        table_key: String,
    },
    RenameTable {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        new_table_name: String,
        old_table_key: String,
    },
    AddColumns {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        column_idx_list: Vec<u32>,
        column_defs: Vec<crate::wal::ddl_def::ColumnDef>,
        table_key: String,
    },
    DropColumns {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        column_names: Vec<String>,
        column_ids: Vec<u32>,
        table_key: String,
        column_keys: Vec<String>,
    },
    Cleanup {
        timestamp: TxnTimeStamp,
    },
    /// C++ `WalCmdCreateTableSnapshot` (`wal_entry.cppm:744`).
    CreateTableSnapshot {
        db_name: String,
        table_name: String,
        snapshot_name: String,
        /// The reference stores the creating transaction's **begin** ts
        /// (`CreateTableSnapshotTxnStore::max_commit_ts_`).
        max_commit_ts: TxnTimeStamp,
    },
    /// C++ `WalCmdCreateDBSnapshot` (`wal_entry.cppm:765`).
    CreateDbSnapshot {
        db_name: String,
        snapshot_name: String,
        max_commit_ts: TxnTimeStamp,
    },
    /// C++ `WalCmdCreateSystemSnapshot` (`wal_entry.cppm:784`).
    CreateSystemSnapshot {
        snapshot_name: String,
        max_commit_ts: TxnTimeStamp,
    },
    /// C++ `WalCmdRestoreTableSnapshot` (`wal_entry.cppm:802`).
    ///
    /// `index_cmds` are `WalCmdCreateIndexV2`s, each written as a whole command
    /// (its own type byte included), so replay can rebuild the indexes.
    RestoreTableSnapshot {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        snapshot_name: String,
        table_def: crate::wal::ddl_def::TableDef,
        segment_infos: Vec<WalSegmentInfo>,
        index_cmds: Vec<WalCmd>,
        /// Data files restored into the data directory, relative to it.
        files: Vec<String>,
    },
    /// C++ `WalCmdRestoreDatabaseSnapshot` (`wal_entry.cppm:836`).
    RestoreDatabaseSnapshot {
        db_name: String,
        db_id: String,
        db_comment: String,
        snapshot_name: String,
        table_cmds: Vec<WalCmd>,
    },
    /// C++ `WalCmdRestoreSystemSnapshot` (`wal_entry.cppm:863`).
    RestoreSystemSnapshot {
        snapshot_name: String,
        db_cmds: Vec<WalCmd>,
    },
    /// C++ `WalCmdAlterIndexV2` (`wal_entry.cppm`).
    ///
    /// `params` are the `WITH (…)` options the statement carried
    /// (`InitParameter`, `statement_common.h:66`), in statement order and with
    /// the statement's own spelling (`compress_to_rabitq`). They are part of
    /// the record's identity: dropping them made a replayed `ALTER INDEX` look
    /// like a no-op, so an index re-optimised after the last checkpoint came
    /// back with its old configuration.
    AlterIndex {
        db_name: String,
        db_id: String,
        table_name: String,
        table_id: String,
        index_name: String,
        index_id: String,
        params: Vec<(String, String)>,
    },
    /// C++ `WalCommandType::ALTER_INFO_V2` (12).
    ///
    /// The reference decodes no payload for this command (`WalCmd::ReadAdv`
    /// has no arm for it), so a frame carrying it cannot be a commit the
    /// reference wrote; the port keeps the type so the frame does not truncate
    /// the log.
    AlterInfo,
    /// Rust-engine extension: an exact KV write batch that could not be
    /// expressed as one of the typed commands above. Replay applies the writes
    /// atomically, so nothing is silently dropped.
    KvBatch {
        kind: KvBatchKind,
        writes: Vec<(Vec<u8>, Vec<u8>)>,
    },
}

impl WalCmd {
    pub fn command_type(&self) -> WalCommandType {
        match self {
            WalCmd::CreateDatabase { .. } => WalCommandType::CreateDatabaseV2,
            WalCmd::DropDatabase { .. } => WalCommandType::DropDatabaseV2,
            WalCmd::CreateTable { .. } => WalCommandType::CreateTableV2,
            WalCmd::DropTable { .. } => WalCommandType::DropTableV2,
            WalCmd::CreateIndex { .. } => WalCommandType::CreateIndexV2,
            WalCmd::DropIndex { .. } => WalCommandType::DropIndexV2,
            WalCmd::Import { .. } => WalCommandType::ImportV2,
            WalCmd::Append { .. } => WalCommandType::AppendV2,
            WalCmd::Delete { .. } => WalCommandType::DeleteV2,
            WalCmd::Patch { .. } => WalCommandType::PatchV2,
            WalCmd::Checkpoint { .. } => WalCommandType::CheckpointV2,
            WalCmd::Compact { .. } => WalCommandType::CompactV2,
            WalCmd::DumpIndex { .. } => WalCommandType::DumpIndexV2,
            WalCmd::RenameTable { .. } => WalCommandType::RenameTableV2,
            WalCmd::AddColumns { .. } => WalCommandType::AddColumnsV2,
            WalCmd::DropColumns { .. } => WalCommandType::DropColumnsV2,
            WalCmd::Cleanup { .. } => WalCommandType::Cleanup,
            WalCmd::CreateTableSnapshot { .. } => WalCommandType::CreateTableSnapshot,
            WalCmd::CreateDbSnapshot { .. } => WalCommandType::CreateDbSnapshot,
            WalCmd::CreateSystemSnapshot { .. } => WalCommandType::CreateSystemSnapshot,
            WalCmd::RestoreTableSnapshot { .. } => WalCommandType::RestoreTableSnapshot,
            WalCmd::RestoreDatabaseSnapshot { .. } => WalCommandType::RestoreDatabaseSnapshot,
            WalCmd::RestoreSystemSnapshot { .. } => WalCommandType::RestoreSystemSnapshot,
            WalCmd::AlterIndex { .. } => WalCommandType::AlterIndexV2,
            WalCmd::AlterInfo => WalCommandType::AlterInfoV2,
            WalCmd::KvBatch { .. } => WalCommandType::KvBatch,
        }
    }
}

/// C++: `WalEntry` (`wal_entry.cppm:888`). `size`/`checksum` are produced on
/// write (see [`WalEntry::write_adv`]); the in-memory entry compares like the
/// reference, over `txn_id`, `commit_ts` and the command list
/// (`wal_entry_impl.cpp:2153`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WalEntry {
    pub txn_id: i64,
    pub commit_ts: TxnTimeStamp,
    pub cmds: Vec<WalCmd>,
}

impl WalEntry {
    pub fn new(txn_id: i64, commit_ts: TxnTimeStamp, cmds: Vec<WalCmd>) -> Self {
        Self {
            txn_id,
            commit_ts,
            cmds,
        }
    }

    /// C++: `WalEntry::GetSizeInBytes` (`wal_entry_impl.cpp:2169`).
    pub fn size_in_bytes(&self) -> usize {
        let mut counter = CountSink(0);
        self.encode_entry(&mut counter);
        counter.0
    }

    /// C++: `WalEntry::IsCheckPoint` (`wal_entry_impl.cpp:2273`): returns the
    /// largest `max_commit_ts` among the checkpoint commands.
    pub fn checkpoint_ts(&self) -> Option<TxnTimeStamp> {
        self.cmds
            .iter()
            .filter_map(|cmd| match cmd {
                WalCmd::Checkpoint { max_commit_ts } => Some(*max_commit_ts),
                _ => None,
            })
            .max()
    }

    pub fn is_checkpoint(&self) -> bool {
        self.checkpoint_ts().is_some()
    }

    fn encode_entry<S: Sink>(&self, sink: &mut S) {
        put_i32(sink, 0); // size placeholder
        put_u32(sink, 0); // checksum placeholder
        put_i64(sink, self.txn_id);
        put_u64(sink, self.commit_ts);
        put_i32(sink, self.cmds.len() as i32);
        for cmd in &self.cmds {
            encode_cmd(sink, cmd);
        }
        put_i32(sink, 0); // trailing size placeholder
    }

    /// C++: `WalEntry::WriteAdv` (`wal_entry_impl.cpp:2193`). Appends exactly
    /// [`WalEntry::size_in_bytes`] bytes to `out`.
    pub fn write_adv(&self, out: &mut Vec<u8>) {
        let start = out.len();
        self.encode_entry(out);
        let size = (out.len() - start) as i32;
        out[start..start + 4].copy_from_slice(&size.to_le_bytes());
        out[start + 4..start + 8].copy_from_slice(&0u32.to_le_bytes());
        // The trailing size copy was written as zero; store the real value in
        // it before computing the checksum (the reference includes the pad).
        let end = out.len();
        out[end - 4..].copy_from_slice(&size.to_le_bytes());
        let checksum = crc32_ieee(&out[start..end]);
        out[start + 4..start + 8].copy_from_slice(&checksum.to_le_bytes());
    }

    /// C++: `WalEntry::ReadAdv` (`wal_entry_impl.cpp:2213`). Returns the entry
    /// and the number of bytes it occupies, decoding an embedded `DataBlock`
    /// with this engine's own layout (see [`Self::read_adv_in`]).
    pub fn read_adv(buf: &[u8]) -> Option<(Self, usize)> {
        // Both engines seal segments as `wal.log.{ts}` and both frame an entry
        // the same way, so the file name cannot say which block layout an
        // `AppendV2` uses. The record itself can: the reference's
        // `DataBlock::WriteAdv` image is *not* parseable as this crate's frame
        // (its first field after the column count is a `LogicalType`, which the
        // port's frame reads as a row count), while the port's frame is
        // parseable as the reference's only for a block whose row count happens
        // to look like a type + vector type + a tail that fits. Trying the
        // reference first therefore decodes either engine's records.
        Self::read_adv_in(buf, DataBlockLayout::Reference)
            .or_else(|| Self::read_adv_in(buf, DataBlockLayout::Port))
    }

    /// [`Self::read_adv`] with an explicit block layout.
    pub fn read_adv_in(buf: &[u8], layout: DataBlockLayout) -> Option<(Self, usize)> {
        if buf.len() < WAL_ENTRY_HEADER_LEN {
            return None;
        }
        let size = i32::from_le_bytes(buf[0..4].try_into().ok()?) as i64;
        if size <= WAL_ENTRY_HEADER_LEN as i64 || size > buf.len() as i64 {
            return None;
        }
        let size = size as usize;
        let stored_checksum = u32::from_le_bytes(buf[4..8].try_into().ok()?);
        let trailing = i32::from_le_bytes(buf[size - 4..size].try_into().ok()?);
        if trailing as usize != size {
            return None;
        }
        let mut hasher = Crc32::new();
        hasher.update(&buf[..4]);
        hasher.update(&[0u8; 4]);
        hasher.update(&buf[8..size]);
        if hasher.finalize() != stored_checksum {
            return None;
        }

        // The header carries `txn_id` and `commit_ts`; the command count is the
        // first field behind it (`wal_entry_impl.cpp:2251`).
        let txn_id = i64::from_le_bytes(buf[8..16].try_into().ok()?);
        let commit_ts = u64::from_le_bytes(buf[16..24].try_into().ok()?);
        let mut cursor = Cursor::new(&buf[WAL_ENTRY_HEADER_LEN..size - 4]);
        let count = cursor.i32()?;
        if count < 0 {
            return None;
        }
        let mut cmds = Vec::with_capacity(count as usize);
        for _ in 0..count {
            cmds.push(decode_cmd(&mut cursor, layout)?);
        }
        Some((
            Self {
                txn_id,
                commit_ts,
                cmds,
            },
            size,
        ))
    }
}

/// C++: `WalEntryIterator` (`wal_entry.cppm:927`). Forward iteration starts at
/// offset 0; backward iteration starts at end-of-file and steps over the
/// trailing size copies. The stream is exactly the reference's `WalEntry`
/// records — the engine has no frame of its own.
#[derive(Debug)]
pub struct WalEntryIterator {
    file_name: PathBuf,
    is_backward: bool,
    off: usize,
    buf: Vec<u8>,
}

impl WalEntryIterator {
    /// C++: `WalEntryIterator::Make` (`wal_entry_impl.cpp:2433`).
    pub async fn make(wal_path: impl AsRef<Path>, is_backward: bool) -> Result<Self> {
        let file_name = wal_path.as_ref().to_path_buf();
        let buf = tokio::fs::read(&file_name)
            .await
            .map_err(|e| Error::io(&file_name, e))?;
        let off = if is_backward { buf.len() } else { 0 };
        Ok(Self {
            file_name,
            is_backward,
            off,
            buf,
        })
    }

    pub fn file_name(&self) -> &Path {
        &self.file_name
    }

    /// C++: `WalEntryIterator::HasNext` (`wal_entry.cppm:938`).
    pub fn has_next(&self) -> bool {
        if self.is_backward {
            self.off > 0
        } else {
            self.off < self.buf.len()
        }
    }

    /// C++: `WalEntryIterator::GetOffset` (`wal_entry.cppm:942`).
    pub fn get_offset(&self) -> usize {
        self.off
    }

    /// C++: `WalEntryIterator::Next` (`wal_entry_impl.cpp:2447`). Returns
    /// `None` without advancing when the next record is torn or corrupt, so
    /// [`Self::get_all_entries`] can stop there.
    #[allow(clippy::should_implement_trait)] // the C++ name is `Next`
    pub fn next(&mut self) -> Option<WalEntry> {
        if self.is_backward {
            if self.off < 4 {
                return None;
            }
            let entry_size =
                i32::from_le_bytes(self.buf[self.off - 4..self.off].try_into().ok()?) as i64;
            if entry_size <= 0 || entry_size as usize > self.off {
                return None;
            }
            let entry_size = entry_size as usize;
            let (entry, _) = WalEntry::read_adv(&self.buf[self.off - entry_size..])?;
            self.off -= entry_size;
            Some(entry)
        } else {
            if self.off + 4 > self.buf.len() {
                return None;
            }
            let entry_size =
                i32::from_le_bytes(self.buf[self.off..self.off + 4].try_into().ok()?) as i64;
            if entry_size <= 0 || self.off + entry_size as usize > self.buf.len() {
                return None;
            }
            let entry_size = entry_size as usize;
            let (entry, _) = WalEntry::read_adv(&self.buf[self.off..self.off + entry_size])?;
            self.off += entry_size;
            Some(entry)
        }
    }

    /// C++: `WalEntryIterator::GetAllEntries` (`wal_entry_impl.cpp:2500`).
    /// Backward iteration returns the entries in file order.
    pub fn get_all_entries(&mut self) -> Vec<WalEntry> {
        let mut entries = Vec::new();
        while self.has_next() {
            let Some(entry) = self.next() else {
                break;
            };
            entries.push(entry);
        }
        if self.is_backward {
            entries.reverse();
        }
        entries
    }

    /// C++: `WalEntryIterator::IsGood` (`wal_entry_impl.cpp:2518`): true when
    /// the whole file was consumed.
    pub fn is_good(&self) -> bool {
        if self.is_backward {
            self.off == 0
        } else {
            self.off == self.buf.len()
        }
    }
}

/// C++: `WalListIterator` (`wal_entry.cppm:957`). Walks the WAL files from the
/// newest to the oldest, after [`Self::new`] has purged every file whose tail
/// is damaged past the latest reachable checkpoint.
#[derive(Debug)]
pub struct WalListIterator {
    wal_list: VecDeque<PathBuf>,
    iter: Option<WalEntryIterator>,
}

impl WalListIterator {
    /// C++: `WalListIterator::WalListIterator` (`wal_entry_impl.cpp:2520`).
    pub async fn new(wal_list: &[PathBuf]) -> Result<Self> {
        let mut iterator = Self {
            wal_list: wal_list.iter().cloned().collect(),
            iter: None,
        };
        iterator.purge_bad_entries_after_latest_checkpoint().await;
        if let Some(front) = iterator.wal_list.front() {
            iterator.iter = Some(WalEntryIterator::make(front, true).await?);
        }
        Ok(iterator)
    }

    /// C++: `WalListIterator::PurgeBadEntriesAfterLatestCheckpoint`
    /// (`wal_entry_impl.cpp:2532`).
    async fn purge_bad_entries_after_latest_checkpoint(&mut self) {
        let mut found_checkpoint = false;
        let mut file_num = 0usize;
        let mut cur = 0usize;

        while !found_checkpoint && cur < self.wal_list.len() {
            let path = self.wal_list[cur].clone();
            let mut bad_offset: Option<usize> = None;

            let mut iter = match WalEntryIterator::make(&path, false).await {
                Ok(iter) => iter,
                Err(_) => {
                    // A file that cannot be read holds nothing.
                    let _ = crate::virtual_store::VirtualStore::delete_file(&path);
                    self.wal_list.drain(..=cur);
                    cur = 0;
                    file_num = 0;
                    continue;
                }
            };
            while iter.has_next() {
                match iter.next() {
                    Some(entry) => {
                        if entry.is_checkpoint() {
                            found_checkpoint = true;
                        }
                    }
                    None => {
                        bad_offset = Some(iter.get_offset());
                        break;
                    }
                }
            }

            let Some(bad_offset) = bad_offset else {
                cur += 1;
                file_num += 1;
                continue;
            };

            // Damage in front of a checkpoint is covered by that checkpoint:
            // peek backward, which walks the intact tail first.
            let mut ignore_bad_entry = false;
            if let Ok(mut backward_iter) = WalEntryIterator::make(&path, true).await {
                while backward_iter.has_next() {
                    match backward_iter.next() {
                        Some(entry) => {
                            if entry.is_checkpoint() {
                                ignore_bad_entry = backward_iter.get_offset() > bad_offset;
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
            if ignore_bad_entry {
                found_checkpoint = true;
                cur += 1;
                file_num += 1;
                continue;
            }

            if bad_offset == 0 {
                let _ = crate::virtual_store::VirtualStore::delete_file(&path);
                let remove = (file_num + 1).min(self.wal_list.len());
                self.wal_list.drain(..remove);
                cur = 0;
                file_num = 0;
            } else {
                let _ = crate::virtual_store::VirtualStore::truncate(&path, bad_offset as u64);
                let remove = file_num.min(self.wal_list.len());
                self.wal_list.drain(..remove);
                cur = 1;
                file_num = 1;
            }
        }
        self.iter = None;
    }

    /// C++: `WalListIterator::HasNext` (`wal_entry_impl.cpp:2615`).
    pub async fn has_next(&mut self) -> bool {
        let Some(iter) = self.iter.as_ref() else {
            return false;
        };
        if iter.has_next() {
            return true;
        }
        loop {
            if self.wal_list.len() <= 1 {
                return false;
            }
            self.wal_list.pop_front();
            let front = self.wal_list.front().expect("non-empty").clone();
            match WalEntryIterator::make(front, true).await {
                Ok(next_iter) => {
                    let has = next_iter.has_next();
                    self.iter = Some(next_iter);
                    if has {
                        return true;
                    }
                }
                Err(_) => {
                    self.iter = None;
                    return false;
                }
            }
        }
    }

    /// C++: `WalListIterator::Next` (`wal_entry_impl.cpp:2634`).
    #[allow(clippy::should_implement_trait)] // the C++ name is `Next`
    pub fn next(&mut self) -> Option<WalEntry> {
        self.iter.as_mut().and_then(WalEntryIterator::next)
    }

    #[cfg(test)]
    fn files(&self) -> &VecDeque<PathBuf> {
        &self.wal_list
    }
}

// ---------------------------------------------------------------------------
// Serialization primitives
// ---------------------------------------------------------------------------

trait Sink {
    fn put(&mut self, bytes: &[u8]);
}

impl Sink for Vec<u8> {
    fn put(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }
}

struct CountSink(usize);

impl Sink for CountSink {
    fn put(&mut self, bytes: &[u8]) {
        self.0 += bytes.len();
    }
}

fn put_i8<S: Sink>(sink: &mut S, v: i8) {
    sink.put(&v.to_le_bytes());
}
fn put_u8<S: Sink>(sink: &mut S, v: u8) {
    sink.put(&v.to_le_bytes());
}
fn put_u16<S: Sink>(sink: &mut S, v: u16) {
    sink.put(&v.to_le_bytes());
}
fn put_u32<S: Sink>(sink: &mut S, v: u32) {
    sink.put(&v.to_le_bytes());
}
fn put_i32<S: Sink>(sink: &mut S, v: i32) {
    sink.put(&v.to_le_bytes());
}
fn put_u64<S: Sink>(sink: &mut S, v: u64) {
    sink.put(&v.to_le_bytes());
}
fn put_i64<S: Sink>(sink: &mut S, v: i64) {
    sink.put(&v.to_le_bytes());
}
fn put_str<S: Sink>(sink: &mut S, v: &str) {
    put_i32(sink, v.len() as i32);
    sink.put(v.as_bytes());
}
fn put_len<S: Sink>(sink: &mut S, len: usize) {
    put_i32(sink, len as i32);
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn i8(&mut self) -> Option<i8> {
        Some(self.u8()? as i8)
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn i32(&mut self) -> Option<i32> {
        Some(i32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn f64(&mut self) -> Option<f64> {
        Some(f64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<String> {
        let len = self.i32()?;
        if len < 0 {
            return None;
        }
        let bytes = self.take(len as usize)?;
        String::from_utf8(bytes.to_vec()).ok()
    }
    fn len(&mut self) -> Option<usize> {
        let len = self.i32()?;
        if len < 0 {
            return None;
        }
        Some(len as usize)
    }
    /// Bytes left in the payload.
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    /// The unconsumed tail of the buffer (for `ddl_def::Reader`).
    fn remaining_slice(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }
}

fn logical_type_from(code: u8, dim: u32) -> Option<LogicalType> {
    Some(match code {
        0 => LogicalType::Invalid,
        1 => LogicalType::Boolean,
        2 => LogicalType::TinyInt,
        3 => LogicalType::SmallInt,
        4 => LogicalType::Integer,
        5 => LogicalType::BigInt,
        6 => LogicalType::HugeInt,
        7 => LogicalType::Float,
        8 => LogicalType::Double,
        9 => LogicalType::Decimal,
        10 => LogicalType::Varchar,
        11 => LogicalType::Date,
        12 => LogicalType::Time,
        13 => LogicalType::DateTime,
        14 => LogicalType::Timestamp,
        15 => LogicalType::Interval,
        16 => LogicalType::Uuid,
        17 => LogicalType::Array,
        18 => LogicalType::Mixed,
        19 => LogicalType::Embedding(dim),
        20 => LogicalType::Null,
        21 => LogicalType::Tuple,
        22 => LogicalType::RowID,
        23 => LogicalType::Missing,
        24 => LogicalType::Json,
        _ => return None,
    })
}

fn read_block_value(cursor: &mut Cursor<'_>) -> Option<BlockValue> {
    Some(match cursor.u8()? {
        0 => BlockValue::Null,
        1 => BlockValue::Bool(cursor.u8()? != 0),
        2 => BlockValue::TinyInt(cursor.i8()?),
        3 => BlockValue::SmallInt(cursor.u16()? as i16),
        4 => BlockValue::Int32(cursor.i32()?),
        5 => BlockValue::Int(cursor.i64()?),
        6 => BlockValue::HugeInt(i128::from_le_bytes(cursor.take(16)?.try_into().ok()?)),
        7 => BlockValue::Float(cursor.f32()?),
        8 => BlockValue::Double(cursor.f64()?),
        9 => BlockValue::Decimal(::common::DecimalT::new(
            i128::from_le_bytes(cursor.take(16)?.try_into().ok()?),
            cursor.u32()?,
        )),
        10 => BlockValue::Str(cursor.string()?),
        11 => BlockValue::Date(::common::DateT::new(cursor.i32()?)),
        12 => BlockValue::Time(::common::TimeT::new(cursor.i32()?)),
        13 => BlockValue::DateTime(::common::DateTimeT::new(cursor.i32()?, cursor.i32()?)),
        14 => BlockValue::Timestamp(::common::TimestampT::new(cursor.i32()?, cursor.i32()?)),
        15 => BlockValue::Interval(::common::IntervalT::new(cursor.i32()?)),
        16 => BlockValue::Uuid(cursor.take(16)?.try_into().ok()?),
        17 => {
            let n = cursor.len()?;
            let mut v = Vec::with_capacity(n);
            for _ in 0..n {
                v.push(cursor.f32()?);
            }
            BlockValue::Embedding(v)
        }
        18 => {
            let n = cursor.len()?;
            let mut v = Vec::with_capacity(n);
            for _ in 0..n {
                v.push(cursor.i64()?);
            }
            BlockValue::Array(v)
        }
        19 => BlockValue::Mixed(::common::MixedT::new(cursor.string()?)),
        20 => BlockValue::RowId(crate::data_block::RowIdT::new(cursor.u32()?, cursor.u32()?)),
        21 => BlockValue::Json(::common::json::parse(&cursor.string()?)?),
        _ => return None,
    })
}

fn empty_column(logical_type: LogicalType) -> Option<Column> {
    Some(match logical_type {
        LogicalType::Boolean => Column::Bool(ColumnVector::new()),
        LogicalType::TinyInt => Column::TinyInt(ColumnVector::new()),
        LogicalType::SmallInt => Column::SmallInt(ColumnVector::new()),
        LogicalType::Integer => Column::Int32(ColumnVector::new()),
        LogicalType::BigInt => Column::Int(ColumnVector::new()),
        LogicalType::HugeInt => Column::HugeInt(ColumnVector::new()),
        LogicalType::Float => Column::Float32(ColumnVector::new()),
        LogicalType::Double => Column::Float(ColumnVector::new()),
        LogicalType::Decimal => Column::Decimal(ColumnVector::new()),
        LogicalType::Varchar => Column::Str(ColumnVector::new()),
        LogicalType::Date => Column::Date(ColumnVector::new()),
        LogicalType::Time => Column::Time(ColumnVector::new()),
        LogicalType::DateTime => Column::DateTime(ColumnVector::new()),
        LogicalType::Timestamp => Column::Timestamp(ColumnVector::new()),
        LogicalType::Interval => Column::Interval(ColumnVector::new()),
        LogicalType::Uuid => Column::Uuid(ColumnVector::new()),
        LogicalType::Array => Column::Array(ColumnVector::new()),
        LogicalType::Mixed => Column::Mixed(ColumnVector::new()),
        LogicalType::Json => Column::Json(ColumnVector::new()),
        LogicalType::Embedding(_) => Column::Embedding(ColumnVector::new()),
        LogicalType::RowID => Column::RowId(ColumnVector::new()),
        _ => return None,
    })
}

/// A `wal.rust` (port layout) block as reference columns.
///
/// That layout is what earlier builds of this crate wrote: a typed port block.
/// Its columns are turned back into the reference form so the command carries
/// one representation, whichever file it was read from.
fn port_block_columns(block: DataBlock) -> Option<Vec<crate::wal::block::BlockColumn>> {
    crate::wal::block::from_data_block(&block)
}

/// How the `DataBlock` inside a `WalCmd::Append` is encoded.
///
/// The two engines log appends in different block layouts:
///
/// * [`Self::Port`] is this crate's own self-describing column frame
///   (`put_data_block`), written to `wal.rust`.
/// * [`Self::Reference`] is C++ `DataBlock::WriteAdv` (`data_block_impl.cpp:353`):
///   a column count followed by the raw `ColumnVector::WriteAdv` images
///   (`column_vector_impl.cpp:2661`) — `DataType::WriteAdv`,
///   `ColumnVectorType`, `tail_index`, the typed slots, the var buffer and the
///   null bitmap. This is what `wal.log`/`wal.log.{ts}` carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataBlockLayout {
    Port,
    Reference,
}

fn read_data_block(cursor: &mut Cursor<'_>) -> Option<DataBlock> {
    let column_count = cursor.len()?;
    let row_count = cursor.len()?;
    // Every row of every column costs at least one byte in this frame, so a
    // row count past the payload is a different layout's bytes rather than a
    // huge block (it is what the reference's image looks like here).
    if row_count > cursor.remaining() {
        return None;
    }
    let mut columns = Vec::with_capacity(column_count);
    let mut values: Vec<Vec<BlockValue>> = Vec::with_capacity(column_count);
    for _ in 0..column_count {
        let code = cursor.u8()?;
        let dim = if code == 19 { cursor.u32()? } else { 0 };
        let logical_type = logical_type_from(code, dim)?;
        columns.push(empty_column(logical_type)?);
        let mut column_values = Vec::with_capacity(row_count);
        for _ in 0..row_count {
            column_values.push(if cursor.u8()? == 0 {
                BlockValue::Null
            } else {
                read_block_value(cursor)?
            });
        }
        values.push(column_values);
    }
    let mut block = DataBlock::new(columns, row_count);
    for (column, column_values) in values.into_iter().enumerate() {
        for value in column_values {
            block.append_value(column, value).ok()?;
        }
    }
    block.finalize();
    Some(block)
}

fn encode_segment_info<S: Sink>(sink: &mut S, info: &WalSegmentInfo) {
    put_u32(sink, info.segment_id);
    put_u64(sink, info.column_count);
    put_u64(sink, info.row_count);
    put_u64(sink, info.actual_row_count);
    put_u64(sink, info.row_capacity);
    put_len(sink, info.block_infos.len());
    for block in &info.block_infos {
        put_u16(sink, block.block_id);
        put_u16(sink, block.row_count);
        put_u16(sink, block.row_capacity);
        put_len(sink, block.outline_infos.len());
        for (count, offset) in &block.outline_infos {
            put_u32(sink, *count);
            put_u64(sink, *offset);
        }
    }
}

fn decode_segment_info(cursor: &mut Cursor<'_>) -> Option<WalSegmentInfo> {
    let segment_id = cursor.u32()?;
    let column_count = cursor.u64()?;
    let row_count = cursor.u64()?;
    let actual_row_count = cursor.u64()?;
    let row_capacity = cursor.u64()?;
    let count = cursor.len()?;
    let mut block_infos = Vec::with_capacity(count);
    for _ in 0..count {
        let block_id = cursor.u16()?;
        let row_count = cursor.u16()?;
        let row_capacity = cursor.u16()?;
        let outline_count = cursor.len()?;
        let mut outline_infos = Vec::with_capacity(outline_count);
        for _ in 0..outline_count {
            outline_infos.push((cursor.u32()?, cursor.u64()?));
        }
        block_infos.push(WalBlockInfo {
            block_id,
            row_count,
            row_capacity,
            outline_infos,
        });
    }
    Some(WalSegmentInfo {
        segment_id,
        column_count,
        row_count,
        actual_row_count,
        row_capacity,
        block_infos,
    })
}

fn encode_chunk_info<S: Sink>(sink: &mut S, info: &WalChunkIndexInfo) {
    put_u32(sink, info.chunk_id);
    put_str(sink, &info.base_name);
    // `RowID` is a union of `u64` with `{u32 segment_offset, u32 segment_id}`
    // on little-endian (`src/parser/type/complex/row_id.h:36-47`), so the
    // offset is written first.
    put_u32(sink, info.base_row_id.segment_offset);
    put_u32(sink, info.base_row_id.segment_id);
    put_u32(sink, info.row_count);
    put_u32(sink, info.term_count);
    put_u32(sink, info.index_size);
    put_u64(sink, info.deprecate_ts);
}

fn decode_chunk_info(cursor: &mut Cursor<'_>) -> Option<WalChunkIndexInfo> {
    let chunk_id = cursor.u32()?;
    let base_name = cursor.string()?;
    let segment_offset = cursor.u32()?;
    let segment_id = cursor.u32()?;
    Some(WalChunkIndexInfo {
        chunk_id,
        base_name,
        base_row_id: WalRowId::new(segment_id, segment_offset),
        row_count: cursor.u32()?,
        term_count: cursor.u32()?,
        index_size: cursor.u32()?,
        deprecate_ts: cursor.u64()?,
    })
}

fn encode_table_def<S: Sink>(sink: &mut S, def: &crate::wal::ddl_def::TableDef) {
    // Reference `TableDef::WriteAdv` (see `wal::ddl_def`), marshalled through
    // the WAL's `Sink`.
    let mut buf = Vec::new();
    def.write_adv(&mut buf);
    sink.put(&buf);
}

fn decode_table_def(cursor: &mut Cursor<'_>) -> Option<crate::wal::ddl_def::TableDef> {
    use crate::wal::ddl_def::{Reader, TableDef};
    let mut reader = Reader::new(cursor.remaining_slice());
    let def = TableDef::read_adv(&mut reader).ok()?;
    let used = reader.pos();
    cursor.take(used)?;
    Some(def)
}

fn encode_index_base<S: Sink>(sink: &mut S, base: &crate::wal::index_def::IndexDef) {
    // Reference `IndexBase::WriteAdv` (+ the subclass fields), via `index_def`.
    let mut buf = Vec::new();
    base.write_adv(&mut buf);
    sink.put(&buf);
}

fn decode_index_base(cursor: &mut Cursor<'_>) -> Option<crate::wal::index_def::IndexDef> {
    use crate::wal::ddl_def::Reader;
    use crate::wal::index_def::IndexDef;
    let mut reader = Reader::new(cursor.remaining_slice());
    let def = IndexDef::read_adv(&mut reader).ok()?;
    let used = reader.pos();
    cursor.take(used)?;
    Some(def)
}

fn encode_cmd<S: Sink>(sink: &mut S, cmd: &WalCmd) {
    put_i8(sink, cmd.command_type() as i8);
    match cmd {
        WalCmd::CreateDatabase {
            db_name,
            db_id,
            db_comment,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, db_comment);
        }
        WalCmd::DropDatabase {
            db_name,
            db_id,
            create_ts,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_u64(sink, *create_ts);
        }
        WalCmd::CreateTable {
            db_name,
            db_id,
            table_id,
            table_def,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_id);
            encode_table_def(sink, table_def);
        }
        WalCmd::DropTable {
            db_name,
            db_id,
            table_name,
            table_id,
            create_ts,
            table_key,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_u64(sink, *create_ts);
            put_str(sink, table_key);
        }
        WalCmd::CreateIndex {
            db_name,
            db_id,
            table_name,
            table_id,
            index_id,
            index_base,
            segment_index_infos,
            table_key,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_str(sink, index_id);
            encode_index_base(sink, index_base);
            put_len(sink, segment_index_infos.len());
            for info in segment_index_infos {
                put_u32(sink, info.segment_id);
                put_len(sink, info.chunk_infos.len());
                for chunk in &info.chunk_infos {
                    encode_chunk_info(sink, chunk);
                }
            }
            put_str(sink, table_key);
        }
        WalCmd::DropIndex {
            db_name,
            db_id,
            table_name,
            table_id,
            index_name,
            index_id,
            create_ts,
            index_key,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_str(sink, index_name);
            put_str(sink, index_id);
            put_u64(sink, *create_ts);
            put_str(sink, index_key);
        }
        WalCmd::Import {
            db_name,
            db_id,
            table_name,
            table_id,
            segment_info,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            encode_segment_info(sink, segment_info);
        }
        WalCmd::Append {
            db_name,
            db_id,
            table_name,
            table_id,
            row_ranges,
            block,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_len(sink, row_ranges.len());
            for (row_id, count) in row_ranges {
                // RowID on the wire is `{segment_offset, segment_id}`
                // (`src/parser/type/complex/row_id.h:36-47`).
                put_u32(sink, row_id.segment_offset);
                put_u32(sink, row_id.segment_id);
                put_u64(sink, *count);
            }
            // `DataBlock::WriteAdv`: the block is already in the reference's
            // typed column layout.
            sink.put(&crate::wal::block::encode_block(block));
        }
        WalCmd::Delete {
            db_name,
            db_id,
            table_name,
            table_id,
            row_ids,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_len(sink, row_ids.len());
            for row_id in row_ids {
                put_u32(sink, row_id.segment_offset);
                put_u32(sink, row_id.segment_id);
            }
        }
        WalCmd::Patch {
            db_name,
            db_id,
            table_name,
            table_id,
            row_ids,
            columns,
            block,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_len(sink, row_ids.len());
            for row_id in row_ids {
                put_u32(sink, row_id.segment_offset);
                put_u32(sink, row_id.segment_id);
            }
            put_len(sink, columns.len());
            for column in columns {
                put_u64(sink, *column);
            }
            sink.put(&crate::wal::block::encode_block(block));
        }
        WalCmd::Checkpoint { max_commit_ts } => put_u64(sink, *max_commit_ts),
        WalCmd::Compact {
            db_name,
            db_id,
            table_name,
            table_id,
            index_names,
            index_ids,
            new_segment_infos,
            deprecated_segment_ids,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_len(sink, index_names.len());
            for name in index_names {
                put_str(sink, name);
            }
            put_len(sink, index_ids.len());
            for id in index_ids {
                put_str(sink, id);
            }
            put_len(sink, new_segment_infos.len());
            for info in new_segment_infos {
                encode_segment_info(sink, info);
            }
            put_len(sink, deprecated_segment_ids.len());
            for id in deprecated_segment_ids {
                put_u32(sink, *id);
            }
        }
        WalCmd::DumpIndex {
            db_name,
            db_id,
            table_name,
            table_id,
            index_name,
            index_id,
            segment_id,
            chunk_infos,
            deprecate_ids,
            table_key,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_str(sink, index_name);
            put_str(sink, index_id);
            put_u32(sink, *segment_id);
            put_len(sink, chunk_infos.len());
            for chunk in chunk_infos {
                encode_chunk_info(sink, chunk);
            }
            put_len(sink, deprecate_ids.len());
            for id in deprecate_ids {
                put_u32(sink, *id);
            }
            put_str(sink, table_key);
        }
        WalCmd::RenameTable {
            db_name,
            db_id,
            table_name,
            table_id,
            new_table_name,
            old_table_key,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_str(sink, new_table_name);
            put_str(sink, old_table_key);
        }
        WalCmd::AddColumns {
            db_name,
            db_id,
            table_name,
            table_id,
            column_idx_list,
            column_defs,
            table_key,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_len(sink, column_idx_list.len());
            for idx in column_idx_list {
                put_u32(sink, *idx);
            }
            put_len(sink, column_defs.len());
            for def in column_defs {
                let mut buf = Vec::new();
                def.write_adv(&mut buf);
                sink.put(&buf);
            }
            put_str(sink, table_key);
        }
        WalCmd::DropColumns {
            db_name,
            db_id,
            table_name,
            table_id,
            column_names,
            column_ids,
            table_key,
            column_keys,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_len(sink, column_names.len());
            for name in column_names {
                put_str(sink, name);
            }
            put_len(sink, column_ids.len());
            for id in column_ids {
                // `column_ids_` is 8 bytes on the wire (u64), not u32.
                put_u64(sink, *id as u64);
            }
            put_str(sink, table_key);
            put_len(sink, column_keys.len());
            for key in column_keys {
                put_str(sink, key);
            }
        }
        WalCmd::Cleanup { timestamp } => put_u64(sink, *timestamp),
        WalCmd::CreateTableSnapshot {
            db_name,
            table_name,
            snapshot_name,
            max_commit_ts,
        } => {
            put_str(sink, db_name);
            put_str(sink, table_name);
            put_str(sink, snapshot_name);
            put_u64(sink, *max_commit_ts);
        }
        WalCmd::CreateDbSnapshot {
            db_name,
            snapshot_name,
            max_commit_ts,
        } => {
            put_str(sink, db_name);
            put_str(sink, snapshot_name);
            put_u64(sink, *max_commit_ts);
        }
        WalCmd::CreateSystemSnapshot {
            snapshot_name,
            max_commit_ts,
        } => {
            put_str(sink, snapshot_name);
            put_u64(sink, *max_commit_ts);
        }
        WalCmd::RestoreTableSnapshot {
            db_name,
            db_id,
            table_name,
            table_id,
            snapshot_name,
            table_def,
            segment_infos,
            index_cmds,
            files,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_str(sink, snapshot_name);
            let mut buf = Vec::new();
            table_def.write_adv(&mut buf);
            sink.put(&buf);
            put_len(sink, segment_infos.len());
            for info in segment_infos {
                encode_segment_info(sink, info);
            }
            put_len(sink, index_cmds.len());
            for cmd in index_cmds {
                // Each index command carries its own type byte.
                encode_cmd(sink, cmd);
            }
            put_len(sink, files.len());
            for file in files {
                put_str(sink, file);
            }
        }
        WalCmd::RestoreDatabaseSnapshot {
            db_name,
            db_id,
            db_comment,
            snapshot_name,
            table_cmds,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, db_comment);
            put_str(sink, snapshot_name);
            put_len(sink, table_cmds.len());
            for cmd in table_cmds {
                encode_cmd(sink, cmd);
            }
        }
        WalCmd::RestoreSystemSnapshot {
            snapshot_name,
            db_cmds,
        } => {
            put_str(sink, snapshot_name);
            put_len(sink, db_cmds.len());
            for cmd in db_cmds {
                encode_cmd(sink, cmd);
            }
        }
        WalCmd::AlterIndex {
            db_name,
            db_id,
            table_name,
            table_id,
            index_name,
            index_id,
            params,
        } => {
            put_str(sink, db_name);
            put_str(sink, db_id);
            put_str(sink, table_name);
            put_str(sink, table_id);
            put_str(sink, index_name);
            put_str(sink, index_id);
            put_len(sink, params.len());
            for (name, value) in params {
                put_str(sink, name);
                put_str(sink, value);
            }
        }
        WalCmd::AlterInfo => {}
        WalCmd::KvBatch { kind, writes } => {
            put_u8(sink, *kind as u8);
            put_len(sink, writes.len());
            for (key, value) in writes {
                put_len(sink, key.len());
                sink.put(key);
                put_len(sink, value.len());
                sink.put(value);
            }
        }
    }
}

fn decode_cmd(cursor: &mut Cursor<'_>, layout: DataBlockLayout) -> Option<WalCmd> {
    let command_type = WalCommandType::from_i8(cursor.i8()?)?;
    Some(match command_type {
        WalCommandType::CreateDatabaseV2 => WalCmd::CreateDatabase {
            db_name: cursor.string()?,
            db_id: cursor.string()?,
            db_comment: cursor.string()?,
        },
        WalCommandType::DropDatabaseV2 => WalCmd::DropDatabase {
            db_name: cursor.string()?,
            db_id: cursor.string()?,
            create_ts: cursor.u64()?,
        },
        WalCommandType::CreateTableV2 => WalCmd::CreateTable {
            db_name: cursor.string()?,
            db_id: cursor.string()?,
            table_id: cursor.string()?,
            table_def: decode_table_def(cursor)?,
        },
        WalCommandType::DropTableV2 => WalCmd::DropTable {
            db_name: cursor.string()?,
            db_id: cursor.string()?,
            table_name: cursor.string()?,
            table_id: cursor.string()?,
            create_ts: cursor.u64()?,
            table_key: cursor.string()?,
        },
        WalCommandType::CreateIndexV2 => {
            let db_name = cursor.string()?;
            let db_id = cursor.string()?;
            let table_name = cursor.string()?;
            let table_id = cursor.string()?;
            let index_id = cursor.string()?;
            let index_base = decode_index_base(cursor)?;
            let segment_count = cursor.len()?;
            let mut segment_index_infos = Vec::with_capacity(segment_count);
            for _ in 0..segment_count {
                let segment_id = cursor.u32()?;
                let chunk_count = cursor.len()?;
                let mut chunk_infos = Vec::with_capacity(chunk_count);
                for _ in 0..chunk_count {
                    chunk_infos.push(decode_chunk_info(cursor)?);
                }
                segment_index_infos.push(WalSegmentIndexInfo {
                    segment_id,
                    chunk_infos,
                });
            }
            WalCmd::CreateIndex {
                db_name,
                db_id,
                table_name,
                table_id,
                index_id,
                index_base,
                segment_index_infos,
                table_key: cursor.string()?,
            }
        }
        WalCommandType::DropIndexV2 => WalCmd::DropIndex {
            db_name: cursor.string()?,
            db_id: cursor.string()?,
            table_name: cursor.string()?,
            table_id: cursor.string()?,
            index_name: cursor.string()?,
            index_id: cursor.string()?,
            create_ts: cursor.u64()?,
            index_key: cursor.string()?,
        },
        WalCommandType::ImportV2 => WalCmd::Import {
            db_name: cursor.string()?,
            db_id: cursor.string()?,
            table_name: cursor.string()?,
            table_id: cursor.string()?,
            segment_info: decode_segment_info(cursor)?,
        },
        WalCommandType::AppendV2 => {
            let db_name = cursor.string()?;
            let db_id = cursor.string()?;
            let table_name = cursor.string()?;
            let table_id = cursor.string()?;
            let range_count = cursor.len()?;
            let mut row_ranges = Vec::with_capacity(range_count);
            for _ in 0..range_count {
                let segment_offset = cursor.u32()?;
                let segment_id = cursor.u32()?;
                row_ranges.push((WalRowId::new(segment_id, segment_offset), cursor.u64()?));
            }
            WalCmd::Append {
                db_name,
                db_id,
                table_name,
                table_id,
                row_ranges,
                block: match layout {
                    DataBlockLayout::Port => port_block_columns(read_data_block(cursor)?)?,
                    DataBlockLayout::Reference => {
                        let (columns, used) =
                            crate::wal::block::decode_block(cursor.remaining_slice())?;
                        cursor.take(used)?;
                        columns
                    }
                },
            }
        }
        WalCommandType::DeleteV2 => {
            let db_name = cursor.string()?;
            let db_id = cursor.string()?;
            let table_name = cursor.string()?;
            let table_id = cursor.string()?;
            let count = cursor.len()?;
            let mut row_ids = Vec::with_capacity(count);
            for _ in 0..count {
                let segment_offset = cursor.u32()?;
                let segment_id = cursor.u32()?;
                row_ids.push(WalRowId::new(segment_id, segment_offset));
            }
            WalCmd::Delete {
                db_name,
                db_id,
                table_name,
                table_id,
                row_ids,
            }
        }
        WalCommandType::PatchV2 => {
            let db_name = cursor.string()?;
            let db_id = cursor.string()?;
            let table_name = cursor.string()?;
            let table_id = cursor.string()?;
            let row_count = cursor.len()?;
            let mut row_ids = Vec::with_capacity(row_count);
            for _ in 0..row_count {
                let segment_offset = cursor.u32()?;
                let segment_id = cursor.u32()?;
                row_ids.push(WalRowId::new(segment_id, segment_offset));
            }
            let column_count = cursor.len()?;
            let mut columns = Vec::with_capacity(column_count);
            for _ in 0..column_count {
                columns.push(cursor.u64()?);
            }
            WalCmd::Patch {
                db_name,
                db_id,
                table_name,
                table_id,
                row_ids,
                columns,
                block: match layout {
                    DataBlockLayout::Port => port_block_columns(read_data_block(cursor)?)?,
                    DataBlockLayout::Reference => {
                        let (block_columns, used) =
                            crate::wal::block::decode_block(cursor.remaining_slice())?;
                        cursor.take(used)?;
                        block_columns
                    }
                },
            }
        }
        WalCommandType::CheckpointV2 => WalCmd::Checkpoint {
            max_commit_ts: cursor.u64()?,
        },
        WalCommandType::CompactV2 => {
            let db_name = cursor.string()?;
            let db_id = cursor.string()?;
            let table_name = cursor.string()?;
            let table_id = cursor.string()?;
            let name_count = cursor.len()?;
            let mut index_names = Vec::with_capacity(name_count);
            for _ in 0..name_count {
                index_names.push(cursor.string()?);
            }
            let id_count = cursor.len()?;
            let mut index_ids = Vec::with_capacity(id_count);
            for _ in 0..id_count {
                index_ids.push(cursor.string()?);
            }
            let segment_count = cursor.len()?;
            let mut new_segment_infos = Vec::with_capacity(segment_count);
            for _ in 0..segment_count {
                new_segment_infos.push(decode_segment_info(cursor)?);
            }
            let deprecated_count = cursor.len()?;
            let mut deprecated_segment_ids = Vec::with_capacity(deprecated_count);
            for _ in 0..deprecated_count {
                deprecated_segment_ids.push(cursor.u32()?);
            }
            WalCmd::Compact {
                db_name,
                db_id,
                table_name,
                table_id,
                index_names,
                index_ids,
                new_segment_infos,
                deprecated_segment_ids,
            }
        }
        WalCommandType::DumpIndexV2 => {
            let db_name = cursor.string()?;
            let db_id = cursor.string()?;
            let table_name = cursor.string()?;
            let table_id = cursor.string()?;
            let index_name = cursor.string()?;
            let index_id = cursor.string()?;
            let segment_id = cursor.u32()?;
            let chunk_count = cursor.len()?;
            let mut chunk_infos = Vec::with_capacity(chunk_count);
            for _ in 0..chunk_count {
                chunk_infos.push(decode_chunk_info(cursor)?);
            }
            let deprecate_count = cursor.len()?;
            let mut deprecate_ids = Vec::with_capacity(deprecate_count);
            for _ in 0..deprecate_count {
                deprecate_ids.push(cursor.u32()?);
            }
            WalCmd::DumpIndex {
                db_name,
                db_id,
                table_name,
                table_id,
                index_name,
                index_id,
                segment_id,
                chunk_infos,
                deprecate_ids,
                table_key: cursor.string()?,
            }
        }
        WalCommandType::RenameTableV2 => WalCmd::RenameTable {
            db_name: cursor.string()?,
            db_id: cursor.string()?,
            table_name: cursor.string()?,
            table_id: cursor.string()?,
            new_table_name: cursor.string()?,
            old_table_key: cursor.string()?,
        },
        WalCommandType::AddColumnsV2 => {
            let db_name = cursor.string()?;
            let db_id = cursor.string()?;
            let table_name = cursor.string()?;
            let table_id = cursor.string()?;
            let idx_count = cursor.len()?;
            let mut column_idx_list = Vec::with_capacity(idx_count);
            for _ in 0..idx_count {
                column_idx_list.push(cursor.u32()?);
            }
            let def_count = cursor.len()?;
            let mut column_defs = Vec::with_capacity(def_count);
            for _ in 0..def_count {
                use crate::wal::ddl_def::{ColumnDef, Reader};
                let mut reader = Reader::new(cursor.remaining_slice());
                let def = ColumnDef::read_adv(&mut reader).ok()?;
                let used = reader.pos();
                cursor.take(used)?;
                column_defs.push(def);
            }
            WalCmd::AddColumns {
                db_name,
                db_id,
                table_name,
                table_id,
                column_idx_list,
                column_defs,
                table_key: cursor.string()?,
            }
        }
        WalCommandType::DropColumnsV2 => {
            let db_name = cursor.string()?;
            let db_id = cursor.string()?;
            let table_name = cursor.string()?;
            let table_id = cursor.string()?;
            let name_count = cursor.len()?;
            let mut column_names = Vec::with_capacity(name_count);
            for _ in 0..name_count {
                column_names.push(cursor.string()?);
            }
            let id_count = cursor.len()?;
            let mut column_ids = Vec::with_capacity(id_count);
            for _ in 0..id_count {
                column_ids.push(cursor.u64()? as u32);
            }
            let table_key = cursor.string()?;
            let key_count = cursor.len()?;
            let mut column_keys = Vec::with_capacity(key_count);
            for _ in 0..key_count {
                column_keys.push(cursor.string()?);
            }
            WalCmd::DropColumns {
                db_name,
                db_id,
                table_name,
                table_id,
                column_names,
                column_ids,
                table_key,
                column_keys,
            }
        }
        // `ALTER INDEX` carries an `InitParameter` list: `db`, `db_id`,
        // `table`, `table_id`, `index`, `index_id`, then `i32 count` followed
        // by `count` × (`name`, `value`) strings
        // (`WalCmdAlterIndexV2::WriteAdv`, `wal_entry_impl.cpp:1394`). The
        // parameters are the command's content - replay applies them - so they
        // are decoded rather than skipped.
        WalCommandType::AlterIndexV2 => {
            let db_name = cursor.string()?;
            let db_id = cursor.string()?;
            let table_name = cursor.string()?;
            let table_id = cursor.string()?;
            let index_name = cursor.string()?;
            let index_id = cursor.string()?;
            let count = cursor.len()?;
            let mut params = Vec::with_capacity(count);
            for _ in 0..count {
                let name = cursor.string()?;
                let value = cursor.string()?;
                params.push((name, value));
            }
            WalCmd::AlterIndex {
                db_name,
                db_id,
                table_name,
                table_id,
                index_name,
                index_id,
                params,
            }
        }
        // `ALTER INFO` has no payload the reference can decode
        // (`WalCmd::ReadAdv` has no arm for it). It is kept as its own type so
        // the frame does not truncate the log, and so nothing pretends to be a
        // KV write it never was.
        WalCommandType::AlterInfoV2 => WalCmd::AlterInfo,
        WalCommandType::Cleanup => WalCmd::Cleanup {
            timestamp: cursor.u64()?,
        },
        WalCommandType::CreateTableSnapshot => WalCmd::CreateTableSnapshot {
            db_name: cursor.string()?,
            table_name: cursor.string()?,
            snapshot_name: cursor.string()?,
            max_commit_ts: cursor.u64()?,
        },
        WalCommandType::CreateDbSnapshot => WalCmd::CreateDbSnapshot {
            db_name: cursor.string()?,
            snapshot_name: cursor.string()?,
            max_commit_ts: cursor.u64()?,
        },
        WalCommandType::CreateSystemSnapshot => WalCmd::CreateSystemSnapshot {
            snapshot_name: cursor.string()?,
            max_commit_ts: cursor.u64()?,
        },
        WalCommandType::RestoreTableSnapshot => {
            let db_name = cursor.string()?;
            let db_id = cursor.string()?;
            let table_name = cursor.string()?;
            let table_id = cursor.string()?;
            let snapshot_name = cursor.string()?;
            let table_def = {
                use crate::wal::ddl_def::Reader;
                let mut reader = Reader::new(cursor.remaining_slice());
                let def = crate::wal::ddl_def::TableDef::read_adv(&mut reader).ok()?;
                cursor.take(reader.pos())?;
                def
            };
            let segment_count = cursor.len()?;
            let mut segment_infos = Vec::with_capacity(segment_count);
            for _ in 0..segment_count {
                segment_infos.push(decode_segment_info(cursor)?);
            }
            let index_count = cursor.len()?;
            let mut index_cmds = Vec::with_capacity(index_count);
            for _ in 0..index_count {
                index_cmds.push(decode_cmd(cursor, layout)?);
            }
            let file_count = cursor.len()?;
            let mut files = Vec::with_capacity(file_count);
            for _ in 0..file_count {
                files.push(cursor.string()?);
            }
            WalCmd::RestoreTableSnapshot {
                db_name,
                db_id,
                table_name,
                table_id,
                snapshot_name,
                table_def,
                segment_infos,
                index_cmds,
                files,
            }
        }
        WalCommandType::RestoreDatabaseSnapshot => {
            let db_name = cursor.string()?;
            let db_id = cursor.string()?;
            let db_comment = cursor.string()?;
            let snapshot_name = cursor.string()?;
            let table_count = cursor.len()?;
            let mut table_cmds = Vec::with_capacity(table_count);
            for _ in 0..table_count {
                table_cmds.push(decode_cmd(cursor, layout)?);
            }
            WalCmd::RestoreDatabaseSnapshot {
                db_name,
                db_id,
                db_comment,
                snapshot_name,
                table_cmds,
            }
        }
        WalCommandType::RestoreSystemSnapshot => {
            let snapshot_name = cursor.string()?;
            let db_count = cursor.len()?;
            let mut db_cmds = Vec::with_capacity(db_count);
            for _ in 0..db_count {
                db_cmds.push(decode_cmd(cursor, layout)?);
            }
            WalCmd::RestoreSystemSnapshot {
                snapshot_name,
                db_cmds,
            }
        }
        WalCommandType::KvBatch => {
            let kind = KvBatchKind::from_u8(cursor.u8()?)?;
            let count = cursor.len()?;
            let mut writes = Vec::with_capacity(count);
            for _ in 0..count {
                let key_len = cursor.len()?;
                let key = cursor.take(key_len)?.to_vec();
                let value_len = cursor.len()?;
                let value = cursor.take(value_len)?.to_vec();
                writes.push((key, value));
            }
            WalCmd::KvBatch { kind, writes }
        }
        _ => return None,
    })
}

/// Appends `entries` to the WAL file at `path` (test/replay helper mirroring
/// `MockWalFile`).
pub fn append_entries(path: impl AsRef<Path>, entries: &[WalEntry]) -> Result<()> {
    let path = path.as_ref();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| Error::io(path, e))?;
    for entry in entries {
        let expected = entry.size_in_bytes();
        let mut buf = Vec::with_capacity(expected);
        entry.write_adv(&mut buf);
        debug_assert_eq!(buf.len(), expected);
        file.write_all(&buf).map_err(|e| Error::io(path, e))?;
    }
    file.sync_data().map_err(|e| Error::io(path, e))?;
    crate::format::sync_parent(path).map_err(|e| Error::io(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const DEFAULT_VECTOR_SIZE: usize = 8192;

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:48` (`MockTableDesc2`).
    fn mock_table_desc2() -> crate::wal::ddl_def::TableDef {
        use crate::wal::ddl_def::{
            ColumnDef, ConstantExpr, ConstraintType as RefConstraint, DataType,
            LogicalType as RefLogical, TableDef, TypeInfo,
        };
        let col = |id, lt, name: &str, cons: Vec<RefConstraint>| ColumnDef {
            id,
            column_type: DataType {
                logical_type: lt,
                type_info: TypeInfo::None,
            },
            name: name.to_string(),
            constraints: cons,
            comment: String::new(),
            default_expr: ConstantExpr::Null,
            build_bloom_filter: false,
        };
        TableDef {
            schema_name: "default_db".to_string(),
            table_name: "tbl1".to_string(),
            table_comment: String::new(),
            columns: vec![
                col(
                    0,
                    RefLogical::TinyInt,
                    "tiny_int_col",
                    vec![RefConstraint::Unique, RefConstraint::NotNull],
                ),
                col(
                    1,
                    RefLogical::BigInt,
                    "big_int_col",
                    vec![RefConstraint::PrimaryKey],
                ),
                col(
                    2,
                    RefLogical::Double,
                    "double_col",
                    vec![RefConstraint::NotNull],
                ),
            ],
        }
    }

    /// C++: `wal_entry_ut.cpp:83` (`MakeSegmentInfo`). Note the reference
    /// builds a local `block_infos_` vector and never assigns it, so the
    /// returned `block_infos_` stays empty; mirror that.
    fn make_segment_info(
        row_count: usize,
        _commit_ts: TxnTimeStamp,
        column_count: usize,
    ) -> WalSegmentInfo {
        WalSegmentInfo {
            segment_id: 0,
            column_count: column_count as u64,
            row_count: row_count as u64,
            actual_row_count: row_count as u64,
            row_capacity: (row_count * 2) as u64,
            block_infos: Vec::new(),
        }
    }

    fn mock_block_columns(row_count: usize) -> Vec<crate::wal::block::BlockColumn> {
        use crate::wal::block::{BlockColumn, ColumnValues};
        use crate::wal::ddl_def::{DataType, LogicalType, TypeInfo};
        let bools: Vec<bool> = (0..row_count).map(|i| i % 2 == 0).collect();
        let tinies: Vec<i8> = (0..row_count).map(|i| i as i8).collect();
        vec![
            BlockColumn::new(
                DataType {
                    logical_type: LogicalType::Boolean,
                    type_info: TypeInfo::None,
                },
                ColumnValues::Bools(bools),
            ),
            BlockColumn::new(
                DataType {
                    logical_type: LogicalType::TinyInt,
                    type_info: TypeInfo::None,
                },
                ColumnValues::TinyInts(tinies),
            ),
        ]
    }

    fn data_entry(commit_ts: TxnTimeStamp) -> WalEntry {
        let row_count = DEFAULT_VECTOR_SIZE;
        WalEntry::new(
            0,
            commit_ts,
            vec![
                WalCmd::CreateDatabase {
                    db_name: "default2".to_string(),
                    db_id: "1".to_string(),
                    db_comment: "default2_comment".to_string(),
                },
                WalCmd::CreateTable {
                    db_name: "default_db".to_string(),
                    db_id: "0".to_string(),
                    table_id: "1".to_string(),
                    table_def: mock_table_desc2(),
                },
                WalCmd::Import {
                    db_name: "default_db".to_string(),
                    db_id: "0".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "1".to_string(),
                    segment_info: make_segment_info(row_count, commit_ts, 2),
                },
                WalCmd::Append {
                    db_name: "db1".to_string(),
                    db_id: "2".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "1".to_string(),
                    row_ranges: vec![(WalRowId::new(0, 0), 8192)],
                    block: mock_block_columns(row_count),
                },
            ],
        )
    }

    /// C++: `wal_entry_ut.cpp:103` (`MockWalFile`).
    fn mock_wal_file(path: &Path) {
        for commit_ts in 0..3u64 {
            append_entries(path, &[data_entry(commit_ts)]).unwrap();
        }
        append_entries(
            path,
            &[WalEntry::new(
                0,
                5,
                vec![WalCmd::Compact {
                    db_name: "db1".to_string(),
                    db_id: "2".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "1".to_string(),
                    index_names: Vec::new(),
                    index_ids: Vec::new(),
                    new_segment_infos: (0..3).map(|_| make_segment_info(1, 0, 2)).collect(),
                    deprecated_segment_ids: vec![0, 1, 2],
                }],
            )],
        )
        .unwrap();
        append_entries(
            path,
            &[WalEntry::new(
                0,
                3,
                vec![WalCmd::Checkpoint { max_commit_ts: 123 }],
            )],
        )
        .unwrap();
        append_entries(
            path,
            &[WalEntry::new(
                0,
                4,
                vec![WalCmd::DropTable {
                    db_name: "db1".to_string(),
                    db_id: "2".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "1".to_string(),
                    create_ts: 1,
                    table_key: "table_key".to_string(),
                }],
            )],
        )
        .unwrap();
    }

    async fn wal_entry_offsets(path: &Path) -> Vec<usize> {
        let mut offsets = Vec::new();
        let mut iter = WalEntryIterator::make(path, false).await.unwrap();
        while iter.has_next() {
            offsets.push(iter.get_offset());
            if iter.next().is_none() {
                break;
            }
        }
        offsets
    }

    fn corrupt_entry(path: &Path, entry_offset: usize) {
        let offset = entry_offset + WAL_ENTRY_HEADER_LEN;
        let mut buf = std::fs::read(path).unwrap();
        buf[offset] ^= 0xFF;
        std::fs::write(path, buf).unwrap();
    }

    async fn mock_wal_file_without_checkpoint(path: &Path) -> Vec<usize> {
        mock_wal_file(path);
        let offsets = wal_entry_offsets(path).await;
        assert!(
            offsets.len() >= 5,
            "mock WAL produced {} entries",
            offsets.len()
        );
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(offsets[4] as u64).unwrap();
        offsets[..4].to_vec()
    }

    async fn mock_wal_pair(newer: &Path, older: &Path) -> Vec<usize> {
        mock_wal_file(older);
        mock_wal_file_without_checkpoint(newer).await
    }

    async fn replay_to_first_checkpoint(iterator: &mut WalListIterator) -> TxnTimeStamp {
        let mut max_commit_ts = 0;
        while iterator.has_next().await {
            let Some(entry) = iterator.next() else {
                break;
            };
            if let Some(ts) = entry.checkpoint_ts() {
                max_commit_ts = ts;
                break;
            }
        }
        max_commit_ts
    }

    async fn drain_wal_list(iterator: &mut WalListIterator) -> Vec<TxnTimeStamp> {
        let mut commit_tss = Vec::new();
        while iterator.has_next().await {
            let Some(entry) = iterator.next() else {
                break;
            };
            commit_tss.push(entry.commit_ts);
        }
        commit_tss
    }

    /// The command encoding is byte-for-byte the reference's writer
    /// (`WalEntry::WriteAdv` at `wal_entry_impl.cpp:2193` +
    /// `WalCmdDeleteV2::WriteAdv` at `:1345`). The expected frame is spelled
    /// out field by field — `[size][checksum][txn_id][commit_ts][cmd_count]`
    /// `[type][db_name][db_id][table_name][table_id][row_count]`
    /// `[segment_id][segment_offset][size]` — and the checksum is filled in
    /// with the shared CRC-32/IEEE (`crc32_ieee`), which is what
    /// `CRC32IEEE::makeCRC` computes with the checksum field zeroed.
    #[tokio::test]
    async fn delete_entry_matches_the_cpp_writer_byte_for_byte() {
        let entry = WalEntry::new(
            3,
            7,
            vec![WalCmd::Delete {
                db_name: "db1".to_string(),
                db_id: "1".to_string(),
                table_name: "tbl1".to_string(),
                table_id: "2".to_string(),
                row_ids: vec![WalRowId::new(1, 3)],
            }],
        );

        let size = 70i32;
        let mut expected = Vec::new();
        expected.extend_from_slice(&size.to_le_bytes()); // size_
        expected.extend_from_slice(&0u32.to_le_bytes()); // checksum_, patched below
        expected.extend_from_slice(&3i64.to_le_bytes()); // txn_id_
        expected.extend_from_slice(&7u64.to_le_bytes()); // commit_ts_
        expected.extend_from_slice(&1i32.to_le_bytes()); // cmd count
        expected.push(25); // WalCommandType::DELETE_V2
        for text in ["db1", "1", "tbl1", "2"] {
            expected.extend_from_slice(&(text.len() as i32).to_le_bytes());
            expected.extend_from_slice(text.as_bytes());
        }
        expected.extend_from_slice(&1i32.to_le_bytes()); // row id count
                                                         // `RowID` is a union over `u64` whose little-endian members are
                                                         // `{segment_offset_, segment_id_}` in that order
                                                         // (`src/parser/type/complex/row_id.h:36-47`).
        expected.extend_from_slice(&3u32.to_le_bytes()); // segment_offset
        expected.extend_from_slice(&1u32.to_le_bytes()); // segment_id
        expected.extend_from_slice(&size.to_le_bytes()); // trailing size copy
        assert_eq!(expected.len(), size as usize);
        let checksum = crc32_ieee(&expected);
        expected[4..8].copy_from_slice(&checksum.to_le_bytes());

        let mut written = Vec::new();
        entry.write_adv(&mut written);
        assert_eq!(written, expected);
        assert_eq!(entry.size_in_bytes(), size as usize);
        assert_eq!(WalEntry::read_adv(&written), Some((entry, size as usize)));
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:212` (`ReadWriteV2`).
    #[tokio::test]
    async fn read_write_v2_roundtrips_every_command() {
        let entry = WalEntry::new(
            0,
            0,
            vec![
                WalCmd::CreateDatabase {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    db_comment: "default2_comment".to_string(),
                },
                WalCmd::DropDatabase {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    create_ts: 1,
                },
                WalCmd::CreateTable {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_id: "2".to_string(),
                    table_def: mock_table_desc2(),
                },
                WalCmd::DropTable {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    create_ts: 1,
                    table_key: "table_key".to_string(),
                },
                WalCmd::Import {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    segment_info: make_segment_info(100, 8, 2),
                },
                WalCmd::CreateIndex {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    index_id: "3".to_string(),
                    index_base: {
                        use crate::wal::index_def::{IndexBase, IndexDef, IndexType};
                        IndexDef::Secondary {
                            base: IndexBase {
                                index_type: IndexType::Secondary,
                                index_name: "idx1".to_string(),
                                index_comment: "test comment".to_string(),
                                file_name: "idx1_tbl1".to_string(),
                                column_names: vec!["col1".to_string(), "col2".to_string()],
                            },
                            cardinality: 0,
                            is_json: false,
                        }
                    },
                    segment_index_infos: Vec::new(),
                    table_key: "table_key".to_string(),
                },
                WalCmd::DropIndex {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    index_name: "idx1".to_string(),
                    index_id: "3".to_string(),
                    create_ts: 1,
                    index_key: "index_key".to_string(),
                },
                WalCmd::Append {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    row_ranges: vec![(WalRowId::new(0, 0), DEFAULT_VECTOR_SIZE as u64)],
                    block: mock_block_columns(DEFAULT_VECTOR_SIZE),
                },
                WalCmd::Delete {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    row_ids: vec![WalRowId::new(1, 3)],
                },
                WalCmd::Checkpoint { max_commit_ts: 123 },
                WalCmd::Compact {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    index_names: Vec::new(),
                    index_ids: Vec::new(),
                    new_segment_infos: (0..3).map(|_| make_segment_info(1, 0, 2)).collect(),
                    deprecated_segment_ids: vec![0, 1, 2],
                },
                WalCmd::DumpIndex {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    index_name: "idx1".to_string(),
                    index_id: "3".to_string(),
                    segment_id: 0,
                    chunk_infos: vec![WalChunkIndexInfo {
                        chunk_id: 2,
                        base_name: "base_name".to_string(),
                        base_row_id: WalRowId::new(0, 0),
                        row_count: 4,
                        term_count: 0,
                        index_size: 0,
                        deprecate_ts: 0,
                    }],
                    deprecate_ids: vec![0, 1],
                    table_key: "table_key".to_string(),
                },
                WalCmd::RenameTable {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    new_table_name: "tbl2".to_string(),
                    old_table_key: "old_table_key".to_string(),
                },
                WalCmd::AddColumns {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    column_idx_list: vec![3, 4],
                    column_defs: vec![
                        {
                            use crate::wal::ddl_def::{
                                ColumnDef as RCol, ConstantExpr as RConst, DataType as RType,
                                LogicalType as RLogic, TypeInfo as RTI,
                            };
                            RCol {
                                id: 3,
                                column_type: RType {
                                    logical_type: RLogic::Boolean,
                                    type_info: RTI::None,
                                },
                                name: "boolean_col".to_string(),
                                constraints: Vec::new(),
                                comment: String::new(),
                                default_expr: RConst::Null,
                                build_bloom_filter: false,
                            }
                        },
                        {
                            use crate::wal::ddl_def::{
                                ColumnDef as RCol, ConstantExpr as RConst, DataType as RType,
                                EmbeddingDataType as RElem, LogicalType as RLogic, TypeInfo as RTI,
                            };
                            RCol {
                                id: 4,
                                column_type: RType {
                                    logical_type: RLogic::Embedding,
                                    type_info: RTI::Embedding {
                                        element_type: RElem::Float,
                                        dimension: 16,
                                    },
                                },
                                name: "embedding_col".to_string(),
                                constraints: Vec::new(),
                                comment: String::new(),
                                default_expr: RConst::Null,
                                build_bloom_filter: false,
                            }
                        },
                    ],
                    table_key: "table_key".to_string(),
                },
                WalCmd::DropColumns {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    column_names: vec!["boolean_col".to_string(), "embedding_col".to_string()],
                    column_ids: vec![3, 4],
                    table_key: "table_key".to_string(),
                    column_keys: vec!["column_key1".to_string(), "column_key2".to_string()],
                },
                WalCmd::KvBatch {
                    kind: KvBatchKind::Catalog,
                    writes: vec![
                        (b"tbl:1".to_vec(), b"value".to_vec()),
                        (b"idx:2".to_vec(), Vec::new()),
                    ],
                },
                WalCmd::CreateTableSnapshot {
                    db_name: "db1".to_string(),
                    table_name: "tbl1".to_string(),
                    snapshot_name: "snap1".to_string(),
                    max_commit_ts: 7,
                },
                WalCmd::CreateDbSnapshot {
                    db_name: "db1".to_string(),
                    snapshot_name: "snap2".to_string(),
                    max_commit_ts: 9,
                },
                WalCmd::CreateSystemSnapshot {
                    snapshot_name: "snap3".to_string(),
                    max_commit_ts: 11,
                },
                WalCmd::RestoreTableSnapshot {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    table_name: "tbl1".to_string(),
                    table_id: "2".to_string(),
                    snapshot_name: "snap1".to_string(),
                    table_def: mock_table_desc2(),
                    segment_infos: vec![make_segment_info(100, 8, 2)],
                    index_cmds: vec![WalCmd::CreateIndex {
                        db_name: "db1".to_string(),
                        db_id: "1".to_string(),
                        table_name: "tbl1".to_string(),
                        table_id: "2".to_string(),
                        index_id: "3".to_string(),
                        index_base: {
                            use crate::wal::index_def::{IndexBase, IndexDef, IndexType};
                            IndexDef::Secondary {
                                base: IndexBase {
                                    index_type: IndexType::Secondary,
                                    index_name: "idx1".to_string(),
                                    index_comment: String::new(),
                                    file_name: "idx1_tbl1".to_string(),
                                    column_names: vec!["col1".to_string()],
                                },
                                cardinality: 0,
                                is_json: false,
                            }
                        },
                        segment_index_infos: Vec::new(),
                        table_key: "table_key".to_string(),
                    }],
                    files: vec![
                        "db_1/tbl_2/seg_0/blk_0/0.col".to_string(),
                        "db_1/tbl_2/seg_0/blk_0/version".to_string(),
                    ],
                },
                WalCmd::RestoreDatabaseSnapshot {
                    db_name: "db1".to_string(),
                    db_id: "1".to_string(),
                    db_comment: String::new(),
                    snapshot_name: "snap2".to_string(),
                    table_cmds: vec![WalCmd::RestoreTableSnapshot {
                        db_name: "db1".to_string(),
                        db_id: "1".to_string(),
                        table_name: "tbl1".to_string(),
                        table_id: "2".to_string(),
                        snapshot_name: "snap2".to_string(),
                        table_def: mock_table_desc2(),
                        segment_infos: Vec::new(),
                        index_cmds: Vec::new(),
                        files: vec!["db_1/tbl_2/seg_0/blk_0/0.col".to_string()],
                    }],
                },
                WalCmd::RestoreSystemSnapshot {
                    snapshot_name: "snap3".to_string(),
                    db_cmds: vec![WalCmd::RestoreDatabaseSnapshot {
                        db_name: "db1".to_string(),
                        db_id: "1".to_string(),
                        db_comment: "c".to_string(),
                        snapshot_name: "snap3".to_string(),
                        table_cmds: Vec::new(),
                    }],
                },
            ],
        );

        let expected = entry.size_in_bytes();
        let mut buf = Vec::with_capacity(expected);
        entry.write_adv(&mut buf);
        assert_eq!(buf.len(), expected);

        let (decoded, consumed) = WalEntry::read_adv(&buf).expect("decode entry");
        assert_eq!(decoded, entry);
        assert_eq!(consumed, expected);
    }

    /// `WalCmdCreateTableSnapshot::WriteAdv` (`wal_entry_impl.cpp:1289`),
    /// `WalCmdCreateDBSnapshot::WriteAdv` (`:1297`) and
    /// `WalCmdCreateSystemSnapshot::WriteAdv` (`:1304`): the type byte, then
    /// each string as `[i32 length][bytes]`, then the `max_commit_ts` as a
    /// little-endian `u64`.
    #[tokio::test]
    async fn create_snapshot_commands_write_the_reference_layout() {
        fn string(bytes: &mut Vec<u8>, value: &str) {
            bytes.extend_from_slice(&(value.len() as i32).to_le_bytes());
            bytes.extend_from_slice(value.as_bytes());
        }

        let mut buf = Vec::new();
        encode_cmd(
            &mut buf,
            &WalCmd::CreateTableSnapshot {
                db_name: "default_db".to_string(),
                table_name: "snap_t".to_string(),
                snapshot_name: "s1".to_string(),
                max_commit_ts: 21,
            },
        );
        let mut want = vec![110u8];
        string(&mut want, "default_db");
        string(&mut want, "snap_t");
        string(&mut want, "s1");
        want.extend_from_slice(&21u64.to_le_bytes());
        assert_eq!(buf, want);

        let mut buf = Vec::new();
        encode_cmd(
            &mut buf,
            &WalCmd::CreateDbSnapshot {
                db_name: "default_db".to_string(),
                snapshot_name: "s2".to_string(),
                max_commit_ts: 23,
            },
        );
        let mut want = vec![111u8];
        string(&mut want, "default_db");
        string(&mut want, "s2");
        want.extend_from_slice(&23u64.to_le_bytes());
        assert_eq!(buf, want);

        let mut buf = Vec::new();
        encode_cmd(
            &mut buf,
            &WalCmd::CreateSystemSnapshot {
                snapshot_name: "s3".to_string(),
                max_commit_ts: 25,
            },
        );
        let mut want = vec![112u8];
        string(&mut want, "s3");
        want.extend_from_slice(&25u64.to_le_bytes());
        assert_eq!(buf, want);
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:339`
    /// (`WalEntryIterator`).
    #[tokio::test]
    async fn wal_entry_iterator_replay_stops_at_checkpoint() {
        let dir = tempdir().unwrap();
        let wal_file = dir.path().join("wal.log");
        mock_wal_file(&wal_file);

        let mut iterator = WalEntryIterator::make(&wal_file, true).await.unwrap();
        assert_eq!(iterator.get_all_entries().len(), 6);

        let mut replay_entries = Vec::new();
        let mut max_commit_ts = 0;
        let mut iterator = WalEntryIterator::make(&wal_file, true).await.unwrap();
        while iterator.has_next() {
            let Some(entry) = iterator.next() else {
                break;
            };
            if let Some(ts) = entry.checkpoint_ts() {
                max_commit_ts = ts;
                break;
            }
            replay_entries.push(entry);
        }
        while iterator.has_next() {
            let Some(entry) = iterator.next() else {
                break;
            };
            if entry.commit_ts > max_commit_ts {
                replay_entries.push(entry);
            }
        }

        assert_eq!(max_commit_ts, 123);
        assert_eq!(replay_entries.len(), 1);
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:409`
    /// (`WalListIterator`).
    #[tokio::test]
    async fn wal_list_iterator_replay_stops_at_checkpoint() {
        let dir = tempdir().unwrap();
        let wal_file1 = dir.path().join("wal.log");
        let wal_file2 = dir.path().join("wal2.log");
        mock_wal_file(&wal_file1);
        mock_wal_file(&wal_file2);

        let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2.clone()])
            .await
            .unwrap();
        assert_eq!(drain_wal_list(&mut iterator).await.len(), 12);

        let mut iterator = WalListIterator::new(&[wal_file1, wal_file2]).await.unwrap();
        let mut replay_entries = Vec::new();
        let mut max_commit_ts = 0;
        while iterator.has_next().await {
            let Some(entry) = iterator.next() else {
                break;
            };
            if let Some(ts) = entry.checkpoint_ts() {
                max_commit_ts = ts;
                break;
            }
            replay_entries.push(entry);
        }
        while iterator.has_next().await {
            let Some(entry) = iterator.next() else {
                break;
            };
            if entry.commit_ts > max_commit_ts {
                replay_entries.push(entry);
            }
        }
        assert_eq!(max_commit_ts, 123);
        assert_eq!(replay_entries.len(), 1);
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:564`
    /// (`DamagedEntryBeforeCheckpointIsIgnored`).
    #[tokio::test]
    async fn damaged_entry_before_checkpoint_is_ignored() {
        let dir = tempdir().unwrap();
        let wal_file = dir.path().join("wal.log");
        mock_wal_file(&wal_file);
        let offsets = wal_entry_offsets(&wal_file).await;
        assert!(!offsets.is_empty());
        let size_before = std::fs::metadata(&wal_file).unwrap().len();
        corrupt_entry(&wal_file, offsets[0]);

        let mut iterator = WalListIterator::new(std::slice::from_ref(&wal_file))
            .await
            .unwrap();
        assert_eq!(replay_to_first_checkpoint(&mut iterator).await, 123);
        assert_eq!(std::fs::metadata(&wal_file).unwrap().len(), size_before);
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:582`
    /// (`DamagedEntryTruncatesWalFile`).
    #[tokio::test]
    async fn damaged_entry_truncates_wal_file() {
        let dir = tempdir().unwrap();
        let wal_file1 = dir.path().join("wal.log");
        let wal_file2 = dir.path().join("wal2.log");
        let offsets = mock_wal_pair(&wal_file1, &wal_file2).await;
        corrupt_entry(&wal_file1, offsets[2]);

        let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2])
            .await
            .unwrap();
        assert_eq!(replay_to_first_checkpoint(&mut iterator).await, 123);
        assert_eq!(
            std::fs::metadata(&wal_file1).unwrap().len(),
            offsets[2] as u64
        );
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:597`
    /// (`DamagedFirstEntryDropsWalFile`).
    #[tokio::test]
    async fn damaged_first_entry_drops_wal_file() {
        let dir = tempdir().unwrap();
        let wal_file1 = dir.path().join("wal.log");
        let wal_file2 = dir.path().join("wal2.log");
        let offsets = mock_wal_pair(&wal_file1, &wal_file2).await;
        corrupt_entry(&wal_file1, offsets[0]);

        let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2.clone()])
            .await
            .unwrap();
        assert_eq!(replay_to_first_checkpoint(&mut iterator).await, 123);
        assert!(!wal_file1.exists());
        assert!(wal_file2.exists());
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:614`
    /// (`DamagedTailAfterCheckpointIsTruncated`).
    #[tokio::test]
    async fn damaged_tail_after_checkpoint_is_truncated() {
        let dir = tempdir().unwrap();
        let wal_file = dir.path().join("wal.log");
        mock_wal_file(&wal_file);
        let offsets = wal_entry_offsets(&wal_file).await;
        assert_eq!(offsets.len(), 6);
        corrupt_entry(&wal_file, offsets[5]);

        let mut iterator = WalListIterator::new(std::slice::from_ref(&wal_file))
            .await
            .unwrap();
        let drained = drain_wal_list(&mut iterator).await;
        assert_eq!(
            std::fs::metadata(&wal_file).unwrap().len(),
            offsets[5] as u64
        );
        assert_eq!(drained.len(), 5);
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:634`
    /// (`DamagedOlderFileDropsNewerOnes`).
    #[tokio::test]
    async fn damaged_older_file_drops_newer_ones() {
        let dir = tempdir().unwrap();
        let wal_file1 = dir.path().join("wal.log");
        let wal_file2 = dir.path().join("wal2.log");
        let wal_file3 = dir.path().join("wal3.log");
        let offsets = mock_wal_pair(&wal_file1, &wal_file3).await;
        mock_wal_file_without_checkpoint(&wal_file2).await;
        assert_eq!(offsets.len(), 4);

        corrupt_entry(&wal_file1, offsets[2]);
        corrupt_entry(&wal_file2, offsets[0]);

        let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2.clone(), wal_file3])
            .await
            .unwrap();
        let drained = drain_wal_list(&mut iterator).await;
        assert_eq!(
            std::fs::metadata(&wal_file1).unwrap().len(),
            offsets[2] as u64
        );
        assert!(!wal_file2.exists());
        assert_eq!(drained.len(), 6);
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:657`
    /// (`NoCheckpointStillPurgesDamage`).
    #[tokio::test]
    async fn no_checkpoint_still_purges_damage() {
        let dir = tempdir().unwrap();
        let wal_file1 = dir.path().join("wal.log");
        let wal_file2 = dir.path().join("wal2.log");
        let offsets = mock_wal_file_without_checkpoint(&wal_file1).await;
        mock_wal_file_without_checkpoint(&wal_file2).await;
        assert_eq!(offsets.len(), 4);
        corrupt_entry(&wal_file1, offsets[1]);

        let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2])
            .await
            .unwrap();
        let drained = drain_wal_list(&mut iterator).await;
        assert_eq!(
            std::fs::metadata(&wal_file1).unwrap().len(),
            offsets[1] as u64
        );
        assert_eq!(drained.len(), 5);
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:676`
    /// (`TornTailStopsIteration`).
    #[tokio::test]
    async fn torn_tail_stops_iteration() {
        let dir = tempdir().unwrap();
        let wal_file = dir.path().join("wal.log");
        mock_wal_file(&wal_file);
        let offsets = wal_entry_offsets(&wal_file).await;
        assert!(offsets.len() >= 6);
        let file = OpenOptions::new().write(true).open(&wal_file).unwrap();
        file.set_len(offsets[5] as u64 + 5).unwrap();

        let mut iter = WalEntryIterator::make(&wal_file, false).await.unwrap();
        let entries = iter.get_all_entries();
        assert_eq!(entries.len(), 5);
        assert!(!iter.is_good());
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:713`
    /// (`CorruptedTrailingSizeIsRecoveredByForwardScan`).
    #[tokio::test]
    async fn corrupted_trailing_size_is_recovered_by_forward_scan() {
        let dir = tempdir().unwrap();
        let wal_file = dir.path().join("wal.log");
        mock_wal_file(&wal_file);
        let offsets = wal_entry_offsets(&wal_file).await;
        assert!(offsets.len() >= 6);

        let mut buf = std::fs::read(&wal_file).unwrap();
        let leading =
            i32::from_le_bytes(buf[offsets[5]..offsets[5] + 4].try_into().unwrap()) as usize;
        let trail_pos = offsets[5] + leading - 4;
        buf[trail_pos..trail_pos + 4].copy_from_slice(&1024i32.to_le_bytes());
        std::fs::write(&wal_file, buf).unwrap();

        let mut iterator = WalListIterator::new(std::slice::from_ref(&wal_file))
            .await
            .unwrap();
        let drained = drain_wal_list(&mut iterator).await;
        assert_eq!(
            std::fs::metadata(&wal_file).unwrap().len(),
            offsets[5] as u64
        );
        assert_eq!(drained.len(), 5);
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:735`
    /// (`EmptyWalFileIsNotAnError`).
    #[tokio::test]
    async fn empty_wal_file_is_not_an_error() {
        let dir = tempdir().unwrap();
        let wal_file = dir.path().join("wal.log");
        std::fs::write(&wal_file, []).unwrap();

        let mut iter = WalEntryIterator::make(&wal_file, false).await.unwrap();
        assert!(iter.get_all_entries().is_empty());
        assert!(iter.is_good());
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:749`
    /// (`FileShorterThanEntrySize`).
    #[tokio::test]
    async fn file_shorter_than_entry_size_is_empty() {
        let dir = tempdir().unwrap();
        let wal_file = dir.path().join("wal.log");
        mock_wal_file(&wal_file);
        let file = OpenOptions::new().write(true).open(&wal_file).unwrap();
        file.set_len(2).unwrap();

        let mut forward = WalEntryIterator::make(&wal_file, false).await.unwrap();
        assert!(forward.get_all_entries().is_empty());
        assert!(!forward.is_good());

        let mut backward = WalEntryIterator::make(&wal_file, true).await.unwrap();
        assert!(backward.get_all_entries().is_empty());
        assert!(!backward.is_good());
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:768`
    /// (`AllFilesPurgedLeavesEmptyList`).
    #[tokio::test]
    async fn all_files_purged_leaves_empty_list() {
        let dir = tempdir().unwrap();
        let wal_file1 = dir.path().join("wal.log");
        let wal_file2 = dir.path().join("wal2.log");
        let offsets1 = mock_wal_file_without_checkpoint(&wal_file1).await;
        let offsets2 = mock_wal_file_without_checkpoint(&wal_file2).await;
        assert_eq!(offsets1.len(), 4);
        assert_eq!(offsets2.len(), 4);

        corrupt_entry(&wal_file1, offsets1[0]);
        corrupt_entry(&wal_file2, offsets2[0]);

        let mut iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2.clone()])
            .await
            .unwrap();
        assert!(!wal_file1.exists());
        assert!(!wal_file2.exists());
        assert!(!iterator.has_next().await);
        assert!(iterator.next().is_none());
    }

    /// C++: `src/unit_test/storage/wal/wal_entry_ut.cpp:793`
    /// (`DamageAccumulatesToCheckpointFile`).
    #[tokio::test]
    async fn damage_accumulates_to_checkpoint_file() {
        let dir = tempdir().unwrap();
        let wal_file1 = dir.path().join("wal.log");
        let wal_file2 = dir.path().join("wal2.log");
        let wal_file3 = dir.path().join("wal3.log");
        let wal_file4 = dir.path().join("wal4.log");
        let offsets1 = mock_wal_file_without_checkpoint(&wal_file1).await;
        mock_wal_file_without_checkpoint(&wal_file2).await;
        let offsets3 = mock_wal_file_without_checkpoint(&wal_file3).await;
        mock_wal_file(&wal_file4);
        assert_eq!(offsets1.len(), 4);
        assert_eq!(offsets3.len(), 4);

        corrupt_entry(&wal_file1, offsets1[2]);
        corrupt_entry(&wal_file3, offsets3[0]);

        let mut iterator = WalListIterator::new(&[
            wal_file1.clone(),
            wal_file2.clone(),
            wal_file3.clone(),
            wal_file4.clone(),
        ])
        .await
        .unwrap();
        assert_eq!(
            std::fs::metadata(&wal_file1).unwrap().len(),
            offsets1[2] as u64
        );
        assert!(wal_file2.exists());
        assert!(!wal_file3.exists());
        assert!(wal_file4.exists());
        assert_eq!(replay_to_first_checkpoint(&mut iterator).await, 123);
    }

    /// The purge drops only files it has to; the retained list starts at the
    /// checkpoint file. C++: `wal_entry_impl.cpp:2532`.
    #[tokio::test]
    async fn purge_keeps_the_checkpoint_file_at_the_front() {
        let dir = tempdir().unwrap();
        let wal_file1 = dir.path().join("wal.log");
        let wal_file2 = dir.path().join("wal2.log");
        let offsets = mock_wal_pair(&wal_file1, &wal_file2).await;
        corrupt_entry(&wal_file1, offsets[0]);

        let iterator = WalListIterator::new(&[wal_file1.clone(), wal_file2.clone()])
            .await
            .unwrap();
        assert_eq!(iterator.files().len(), 1);
        assert_eq!(iterator.files()[0], wal_file2);
    }

    /// A command type the port does not model must not truncate the log.
    ///
    /// `ALTER_INDEX_V2` carries an `InitParameter` list; `decode_cmd` used to
    /// return `None` for it, and `decode_entries` stops at the first `None`, so
    /// every later commit in that log — the rows a restart has to replay — was
    /// silently dropped.
    #[test]
    fn an_alter_index_frame_does_not_truncate_the_log() {
        // One frame: ALTER_INDEX_V2 with six strings and one parameter, then a
        // CHECKPOINT_V2 in the *next* frame.
        let mut alter = Vec::new();
        put_i32(&mut alter, 0); // size
        put_u32(&mut alter, 0); // checksum
        put_i64(&mut alter, 7); // txn id
        put_u64(&mut alter, 20); // commit ts
        put_i32(&mut alter, 1); // one command
        put_i8(&mut alter, WalCommandType::AlterIndexV2 as i8);
        for s in ["db", "1", "t", "2", "idx", "3"] {
            put_str(&mut alter, s);
        }
        put_i32(&mut alter, 1); // one parameter
        put_str(&mut alter, "compress_to_rabitq");
        put_str(&mut alter, "");
        put_i32(&mut alter, 0); // trailing size
        let size = alter.len() as i32;
        alter[0..4].copy_from_slice(&size.to_le_bytes());
        let end = alter.len();
        alter[end - 4..].copy_from_slice(&size.to_le_bytes());
        let checksum = crc32_ieee(&alter);
        alter[4..8].copy_from_slice(&checksum.to_le_bytes());

        let mut checkpoint = Vec::new();
        WalEntry::new(8, 22, vec![WalCmd::Checkpoint { max_commit_ts: 21 }])
            .write_adv(&mut checkpoint);

        let mut log = alter.clone();
        log.extend_from_slice(&checkpoint);
        let mut entries = Vec::new();
        let mut rest: &[u8] = &log;
        while let Some((entry, size)) = WalEntry::read_adv(rest) {
            entries.push(entry);
            rest = &rest[size..];
        }
        assert_eq!(
            entries.len(),
            2,
            "the checkpoint after ALTER INDEX was lost"
        );
        assert_eq!(entries[1].commit_ts, 22);
        assert!(entries[1].is_checkpoint());
        // The parameters are the command's content: replay applies them, so a
        // decode that dropped them left a re-optimised index with its old
        // configuration.
        assert_eq!(
            entries[0].cmds,
            vec![WalCmd::AlterIndex {
                db_name: "db".into(),
                db_id: "1".into(),
                table_name: "t".into(),
                table_id: "2".into(),
                index_name: "idx".into(),
                index_id: "3".into(),
                params: vec![("compress_to_rabitq".into(), "".into())],
            }]
        );
    }

    /// `ALTER INDEX` must round-trip through the writer unchanged, parameters
    /// included, and the bytes must be the reference's layout
    /// (`wal_entry_impl.cpp:1394`).
    #[test]
    fn alter_index_roundtrips_through_write_adv() {
        let cmd = WalCmd::AlterIndex {
            db_name: "db".into(),
            db_id: "7".into(),
            table_name: "t".into(),
            table_id: "9".into(),
            index_name: "idx".into(),
            index_id: "11".into(),
            params: vec![
                ("compress_to_lvq".into(), "".into()),
                ("lvq_avg".into(), "".into()),
            ],
        };
        let entry = WalEntry::new(5, 6, vec![cmd.clone()]);
        let mut bytes = Vec::new();
        entry.write_adv(&mut bytes);
        assert_eq!(WalEntry::read_adv(&bytes), Some((entry, bytes.len())));
    }
}
