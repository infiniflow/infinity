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

//! C++-compatible **catalog key space** for the RocksDB meta store
//! (RUST_REWRITE_PLAN.md §2.6.1, task #69).
//!
//! Frozen in `rust_engine/docs/CPP_FORMAT_SPEC.md` §8.2 from
//! `src/storage/common/kv_code_impl.cpp`. Every key is plain ASCII with `|` as
//! the separator and **decimal** ids, so a Rust writer produces byte-identical
//! keys to the C++ engine's `KeyEncode::*` helpers.
//!
//! Two families exist in the C++ tree and both are reproduced here:
//!   * the **new catalog** (`catalog|…`, `tbl|…`, `blk|…`, `idx|…`) used by
//!     `src/storage/catalog/meta/*`;
//!   * the **legacy txn** keys (`db|…`, `tbl|{db_name}|…`) used by
//!     `src/storage/txn/*`.
//!
//! Only the key encoding is implemented: the values (ColumnDef / IndexBase JSON,
//! the merge-operator semantics) and swapping the substrate for RocksDB remain.

/// `catalog|db|{db_name}|{ts}` → the database id.
pub fn catalog_db_key(db_name: &str, ts: u64) -> String {
    format!("catalog|db|{db_name}|{ts}")
}

/// Prefix of every [`catalog_db_key`] for a database name.
pub fn catalog_db_prefix(db_name: &str) -> String {
    format!("catalog|db|{db_name}|")
}

/// `db|{db_id}|{tag}` → a database-level tag (`comment`, `next_table_id`, …).
pub fn catalog_db_tag_key(db_id: &str, tag: &str) -> String {
    format!("db|{db_id}|{tag}")
}

/// `catalog|tbl|{db_id}|{table_name}|{ts}` → the table id.
pub fn catalog_table_key(db_id: &str, table_name: &str, ts: u64) -> String {
    format!("catalog|tbl|{db_id}|{table_name}|{ts}")
}

/// Prefix of every [`catalog_table_key`] for a table name.
pub fn catalog_table_prefix(db_id: &str, table_name: &str) -> String {
    format!("catalog|tbl|{db_id}|{table_name}|")
}

/// Prefix of every table in a database.
pub fn catalog_db_table_prefix(db_id: &str) -> String {
    format!("catalog|tbl|{db_id}|")
}

/// `tbl|{db_id}|{table_id}|{tag}` → a table-level tag
/// (`comment`, `next_segment_id`, `next_column_id`, `next_index_id`,
/// `unsealed_segment_id`, `ft_index_cache`).
pub fn catalog_table_tag_key(db_id: &str, table_id: &str, tag: &str) -> String {
    format!("tbl|{db_id}|{table_id}|{tag}")
}

/// `tbl|col|{db_id}|{table_id}|{column_name}|{ts}` → the ColumnDef JSON.
pub fn table_column_key(db_id: &str, table_id: &str, column_name: &str, ts: u64) -> String {
    format!("tbl|col|{db_id}|{table_id}|{column_name}|{ts}")
}

/// Prefix of every column record of a table.
pub fn table_column_prefix(db_id: &str, table_id: &str) -> String {
    format!("tbl|col|{db_id}|{table_id}|")
}

/// `col|{db_id}|{table_id}|{column_id}|{tag}` → a per-column tag.
pub fn column_tag_key(db_id: &str, table_id: &str, column_id: &str, tag: &str) -> String {
    format!("col|{db_id}|{table_id}|{column_id}|{tag}")
}

/// `catalog|seg|{db_id}|{table_id}|{segment_id}` → the segment's commit ts.
pub fn catalog_segment_key(db_id: &str, table_id: &str, segment_id: u32) -> String {
    format!("catalog|seg|{db_id}|{table_id}|{segment_id}")
}

/// Prefix of every segment of a table.
pub fn catalog_segment_prefix(db_id: &str, table_id: &str) -> String {
    format!("catalog|seg|{db_id}|{table_id}|")
}

/// `seg|{db_id}|{table_id}|{segment_id}|{tag}` → a segment tag
/// (`first_delete_ts`, `fast_rough_filter`).
pub fn catalog_segment_tag_key(db_id: &str, table_id: &str, segment_id: u32, tag: &str) -> String {
    format!("seg|{db_id}|{table_id}|{segment_id}|{tag}")
}

/// `catalog|blk|{db_id}|{table_id}|{segment_id}|{block_id}` → the block's ts.
pub fn catalog_block_key(db_id: &str, table_id: &str, segment_id: u32, block_id: u16) -> String {
    format!("catalog|blk|{db_id}|{table_id}|{segment_id}|{block_id}")
}

/// Prefix of every block of a segment.
pub fn catalog_block_prefix(db_id: &str, table_id: &str, segment_id: u32) -> String {
    format!("catalog|blk|{db_id}|{table_id}|{segment_id}|")
}

/// `blk|{db_id}|{table_id}|{segment_id}|{block_id}|{tag}` → a block tag
/// (`lock`, `fast_rough_filter`).
pub fn catalog_block_tag_key(
    db_id: &str,
    table_id: &str,
    segment_id: u32,
    block_id: u16,
    tag: &str,
) -> String {
    format!("blk|{db_id}|{table_id}|{segment_id}|{block_id}|{tag}")
}

/// `blk_col|{db_id}|{table_id}|{segment_id}|{block_id}|{column_id}|{tag}`.
pub fn catalog_block_column_tag_key(
    db_id: &str,
    table_id: &str,
    segment_id: u32,
    block_id: u16,
    column_id: &str,
    tag: &str,
) -> String {
    format!("blk_col|{db_id}|{table_id}|{segment_id}|{block_id}|{column_id}|{tag}")
}

/// `catalog|idx|{db_id}|{table_id}|{index_name}|{ts}` → the index id.
pub fn catalog_index_key(db_id: &str, table_id: &str, index_name: &str, ts: u64) -> String {
    format!("catalog|idx|{db_id}|{table_id}|{index_name}|{ts}")
}

/// Prefix of every index name of a table.
pub fn catalog_table_index_prefix(db_id: &str, table_id: &str) -> String {
    format!("catalog|idx|{db_id}|{table_id}|")
}

/// `idx|{db_id}|{table_id}|{index_id}|{tag}` → `index_base` JSON or
/// `segment_update_ts`.
pub fn catalog_index_tag_key(db_id: &str, table_id: &str, index_id: &str, tag: &str) -> String {
    format!("idx|{db_id}|{table_id}|{index_id}|{tag}")
}

/// `idx_seg|{db_id}|{table_id}|{index_id}|{segment_id}` → the commit ts.
pub fn catalog_index_segment_key(
    db_id: &str,
    table_id: &str,
    index_id: &str,
    segment_id: u32,
) -> String {
    format!("idx_seg|{db_id}|{table_id}|{index_id}|{segment_id}")
}

/// Prefix of every segment of an index.
pub fn catalog_index_segment_prefix(db_id: &str, table_id: &str, index_id: &str) -> String {
    format!("idx_seg|{db_id}|{table_id}|{index_id}|")
}

/// `idx_seg|…|{segment_id}|{tag}` → `next_chunk_id`, `mem_index`, `ft_info`.
pub fn catalog_index_segment_tag_key(
    db_id: &str,
    table_id: &str,
    index_id: &str,
    segment_id: u32,
    tag: &str,
) -> String {
    format!("idx_seg|{db_id}|{table_id}|{index_id}|{segment_id}|{tag}")
}

/// `idx_chunk|{db_id}|{table_id}|{index_id}|{segment_id}|{chunk_id}`.
pub fn catalog_index_chunk_key(
    db_id: &str,
    table_id: &str,
    index_id: &str,
    segment_id: u32,
    chunk_id: u64,
) -> String {
    format!("idx_chunk|{db_id}|{table_id}|{index_id}|{segment_id}|{chunk_id}")
}

/// Prefix of every chunk of a segment index.
pub fn catalog_index_chunk_prefix(
    db_id: &str,
    table_id: &str,
    index_id: &str,
    segment_id: u32,
) -> String {
    format!("idx_chunk|{db_id}|{table_id}|{index_id}|{segment_id}|")
}

/// `idx_chunk|…|{chunk_id}|{tag}` → the `chunk_info` JSON.
pub fn catalog_index_chunk_tag_key(
    db_id: &str,
    table_id: &str,
    index_id: &str,
    segment_id: u32,
    chunk_id: u64,
    tag: &str,
) -> String {
    format!("idx_chunk|{db_id}|{table_id}|{index_id}|{segment_id}|{chunk_id}|{tag}")
}

/// Global counters kept as bare keys (`src/storage/new_txn/new_txn_impl.cpp`).
pub const NEXT_DATABASE_ID: &str = "next_database_id";
/// Global next table id (bare key).
pub const NEXT_TABLE_ID: &str = "next_table_id";
/// `meta|version` — the catalog format version.
pub const META_VERSION: &str = "meta|version";
/// The value of [`META_VERSION`]: the `[general] version` of the config, which
/// the reference writes once it has upgraded a catalog
/// (`Storage::ConvertJsonIndexFormat`, `src/storage/storage_impl.cpp:1271`).
///
/// It tracks the reference's own version: `src/bin/compilation_config.cppm`
/// carries `v0.7.5-…` and `Config::CheckConfig` refuses anything else, so a
/// catalog written with an older value makes the reference run its
/// JSON-index conversion - which on a port-written catalog fails.
///
/// The reference reads it on every startup: a catalog **without** the key (or
/// with a value that is not `x.y.z`) is taken as pre-0.7.0 and put through its
/// JSON-index conversion, which on a port-written catalog aborts the startup
/// (`Storage::AdminToWriter` → `WriterToAdmin`). The config's version is fixed:
/// the reference refuses anything but this one (`Config::CheckConfig`).
pub const CATALOG_VERSION: &str = "0.7.5";

/// Drop tombstone for a table: `tbl|{db_name}|{tbl_name}|{ts}`.
pub fn drop_table_marker(db_name: &str, table_name: &str, ts: u64) -> String {
    format!("tbl|{db_name}|{table_name}|{ts}")
}

/// Drop tombstone for a segment: `seg|{db_name}|{tbl_name}|{segment_id}|{ts}`.
pub fn drop_segment_marker(db_name: &str, table_name: &str, segment_id: u32, ts: u64) -> String {
    format!("seg|{db_name}|{table_name}|{segment_id}|{ts}")
}

/// Drop tombstone for a block:
/// `blk|{db_name}|{tbl_name}|{segment_id}|{block_id}|{ts}`.
pub fn drop_block_marker(
    db_name: &str,
    table_name: &str,
    segment_id: u32,
    block_id: u16,
    ts: u64,
) -> String {
    format!("blk|{db_name}|{table_name}|{segment_id}|{block_id}|{ts}")
}

/// Drop tombstone for a block column:
/// `col|{db_name}|{tbl_name}|{segment_id}|{block_id}|{column_id}|{ts}`.
pub fn drop_column_marker(
    db_name: &str,
    table_name: &str,
    segment_id: u32,
    block_id: u16,
    column_id: &str,
    ts: u64,
) -> String {
    format!("col|{db_name}|{table_name}|{segment_id}|{block_id}|{column_id}|{ts}")
}

/// Prefix of every database tag: `db|{db_id}|{tag}|`.
///
/// C++: `KeyEncode::CatalogDbTagPrefix` (`kv_code_impl.cpp`).
pub fn catalog_db_tag_prefix(db_id: &str, tag_name: &str) -> String {
    format!("db|{db_id}|{tag_name}|")
}

// ---------------------------------------------------------------------------
// Name-keyed catalog keys — C++ `KeyEncode` (`src/storage/common/kv_code.cppm`).
//
// They mirror the `catalog|…` family but address entities by name instead of
// id: the drop tombstones above are exactly their `*Key(…, ts)` forms.
// ---------------------------------------------------------------------------

/// C++: `KeyEncode::DatabaseKey` — `db|{db_name}|{ts}`.
pub fn database_key(db_name: &str, ts: u64) -> String {
    format!("db|{db_name}|{ts}")
}

/// C++: `KeyEncode::DatabasePrefix` — `db|{db_name}|`.
pub fn database_prefix(db_name: &str) -> String {
    format!("db|{db_name}|")
}

/// C++: `KeyEncode::TableKey` — `tbl|{db_name}|{tbl_name}|{ts}`.
pub fn table_key(db_name: &str, tbl_name: &str, ts: u64) -> String {
    format!("tbl|{db_name}|{tbl_name}|{ts}")
}

/// C++: `KeyEncode::TableKeyPrefix` — `tbl|{db_name}|{tbl_name}|`.
pub fn table_key_prefix(db_name: &str, tbl_name: &str) -> String {
    format!("tbl|{db_name}|{tbl_name}|")
}

/// C++: `KeyEncode::TableSegmentKey` — `seg|{db_name}|{tbl_name}|{segment_id}|{ts}`.
pub fn table_segment_key(db_name: &str, tbl_name: &str, segment_id: u32, ts: u64) -> String {
    format!("seg|{db_name}|{tbl_name}|{segment_id}|{ts}")
}

/// C++: `KeyEncode::TableSegmentKeyPrefix` — `seg|{db_name}|{tbl_name}|{segment_id}|`.
pub fn table_segment_key_prefix(db_name: &str, tbl_name: &str, segment_id: u32) -> String {
    format!("seg|{db_name}|{tbl_name}|{segment_id}|")
}

/// C++: `KeyEncode::TableSegmentBlockKey`.
pub fn table_segment_block_key(
    db_name: &str,
    tbl_name: &str,
    segment_id: u32,
    block_id: u16,
    ts: u64,
) -> String {
    format!("blk|{db_name}|{tbl_name}|{segment_id}|{block_id}|{ts}")
}

/// C++: `KeyEncode::TableSegmentBlockKeyPrefix`.
pub fn table_segment_block_key_prefix(
    db_name: &str,
    tbl_name: &str,
    segment_id: u32,
    block_id: u16,
) -> String {
    format!("blk|{db_name}|{tbl_name}|{segment_id}|{block_id}|")
}

/// C++: `KeyEncode::TableSegmentBlockColumnKey`.
pub fn table_segment_block_column_key(
    db_name: &str,
    tbl_name: &str,
    segment_id: u32,
    block_id: u16,
    column_id: u32,
    ts: u64,
) -> String {
    format!("col|{db_name}|{tbl_name}|{segment_id}|{block_id}|{column_id}|{ts}")
}

/// C++: `KeyEncode::TableSegmentBlockColumnKeyPrefix`.
pub fn table_segment_block_column_key_prefix(
    db_name: &str,
    tbl_name: &str,
    segment_id: u32,
    block_id: u16,
    column_id: u32,
) -> String {
    format!("col|{db_name}|{tbl_name}|{segment_id}|{block_id}|{column_id}|")
}

/// C++: `KeyEncode::TableIndexKey` — `idx|{db_name}|{tbl_name}|{index_name}|{ts}`.
pub fn table_index_key(db_name: &str, tbl_name: &str, index_name: &str, ts: u64) -> String {
    format!("idx|{db_name}|{tbl_name}|{index_name}|{ts}")
}

/// C++: `KeyEncode::TableIndexKeyPrefix` — `idx|{db_name}|{tbl_name}|{index_name}|`.
pub fn table_index_key_prefix(db_name: &str, tbl_name: &str, index_name: &str) -> String {
    format!("idx|{db_name}|{tbl_name}|{index_name}|")
}

/// C++: `KeyEncode::TableIndexSegmentKey`.
pub fn table_index_segment_key(
    db_name: &str,
    tbl_name: &str,
    index_name: &str,
    segment_id: u32,
    ts: u64,
) -> String {
    format!("idx_seg|{db_name}|{tbl_name}|{index_name}|{segment_id}|{ts}")
}

/// C++: `KeyEncode::TableIndexSegmentKeyPrefix`.
pub fn table_index_segment_key_prefix(db_name: &str, tbl_name: &str, index_name: &str) -> String {
    format!("idx_seg|{db_name}|{tbl_name}|{index_name}|")
}

/// C++: `KeyEncode::TableIndexChunkKey`.
pub fn table_index_chunk_key(
    db_name: &str,
    tbl_name: &str,
    index_name: &str,
    segment_id: u32,
    chunk_id: u32,
    ts: u64,
) -> String {
    format!("idx_chunk|{db_name}|{tbl_name}|{index_name}|{segment_id}|{chunk_id}|{ts}")
}

/// C++: `KeyEncode::TableIndexChunkKeyPrefix`.
pub fn table_index_chunk_key_prefix(db_name: &str, tbl_name: &str, index_name: &str) -> String {
    format!("idx_chunk|{db_name}|{tbl_name}|{index_name}|")
}

/// C++: `GetLastPartOfKey(key, '|')` (`kv_utility_impl.cpp:198`).
pub fn get_last_part_of_key(key: &str, delimiter: char) -> String {
    match key.rsplit_once(delimiter) {
        Some((_, last)) => last.to_string(),
        None => key.to_string(),
    }
}

/// C++: `GetTimestampFromKey` (`kv_utility_impl.cpp:216`) — the commit
/// timestamp is the last `|`-separated field of a catalog key.
pub fn get_timestamp_from_key(key: &str) -> u64 {
    get_last_part_of_key(key, '|').parse().unwrap()
}

#[cfg(test)]
#[path = "catalog_format_tests_ut.rs"]
mod tests;
