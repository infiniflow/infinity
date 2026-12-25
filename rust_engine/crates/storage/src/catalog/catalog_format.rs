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

#![allow(unused_doc_comments)]

macro_rules! catalog_key_fn {
    ($name:ident, $fmt:literal, s) => {
        pub fn $name(a: &str) -> String {
            format!($fmt, a)
        }
    };
    ($name:ident, $fmt:literal, ss) => {
        pub fn $name(a: &str, b: &str) -> String {
            format!($fmt, a, b)
        }
    };
    ($name:ident, $fmt:literal, su64) => {
        pub fn $name(a: &str, b: u64) -> String {
            format!($fmt, a, b)
        }
    };
    ($name:ident, $fmt:literal, sss) => {
        pub fn $name(a: &str, b: &str, c: &str) -> String {
            format!($fmt, a, b, c)
        }
    };
    ($name:ident, $fmt:literal, ssu32) => {
        pub fn $name(a: &str, b: &str, c: u32) -> String {
            format!($fmt, a, b, c)
        }
    };
    ($name:ident, $fmt:literal, ssu64) => {
        pub fn $name(a: &str, b: &str, c: u64) -> String {
            format!($fmt, a, b, c)
        }
    };
    ($name:ident, $fmt:literal, ssss) => {
        pub fn $name(a: &str, b: &str, c: &str, d: &str) -> String {
            format!($fmt, a, b, c, d)
        }
    };
    ($name:ident, $fmt:literal, sssu32) => {
        pub fn $name(a: &str, b: &str, c: &str, d: u32) -> String {
            format!($fmt, a, b, c, d)
        }
    };
    ($name:ident, $fmt:literal, sssu64) => {
        pub fn $name(a: &str, b: &str, c: &str, d: u64) -> String {
            format!($fmt, a, b, c, d)
        }
    };
    ($name:ident, $fmt:literal, ssu32s) => {
        pub fn $name(a: &str, b: &str, c: u32, d: &str) -> String {
            format!($fmt, a, b, c, d)
        }
    };
    ($name:ident, $fmt:literal, ssu32u16) => {
        pub fn $name(a: &str, b: &str, c: u32, d: u16) -> String {
            format!($fmt, a, b, c, d)
        }
    };
    ($name:ident, $fmt:literal, ssu32u64) => {
        pub fn $name(a: &str, b: &str, c: u32, d: u64) -> String {
            format!($fmt, a, b, c, d)
        }
    };
    ($name:ident, $fmt:literal, sssu32s) => {
        pub fn $name(a: &str, b: &str, c: &str, d: u32, e: &str) -> String {
            format!($fmt, a, b, c, d, e)
        }
    };
    ($name:ident, $fmt:literal, sssu32u64) => {
        pub fn $name(a: &str, b: &str, c: &str, d: u32, e: u64) -> String {
            format!($fmt, a, b, c, d, e)
        }
    };
    ($name:ident, $fmt:literal, ssu32u16s) => {
        pub fn $name(a: &str, b: &str, c: u32, d: u16, e: &str) -> String {
            format!($fmt, a, b, c, d, e)
        }
    };
    ($name:ident, $fmt:literal, ssu32u16u32) => {
        pub fn $name(a: &str, b: &str, c: u32, d: u16, e: u32) -> String {
            format!($fmt, a, b, c, d, e)
        }
    };
    ($name:ident, $fmt:literal, ssu32u16u64) => {
        pub fn $name(a: &str, b: &str, c: u32, d: u16, e: u64) -> String {
            format!($fmt, a, b, c, d, e)
        }
    };
    ($name:ident, $fmt:literal, sssu32u32u64) => {
        pub fn $name(a: &str, b: &str, c: &str, d: u32, e: u32, f: u64) -> String {
            format!($fmt, a, b, c, d, e, f)
        }
    };
    ($name:ident, $fmt:literal, sssu32u64s) => {
        pub fn $name(a: &str, b: &str, c: &str, d: u32, e: u64, f: &str) -> String {
            format!($fmt, a, b, c, d, e, f)
        }
    };
    ($name:ident, $fmt:literal, ssu32u16ss) => {
        pub fn $name(a: &str, b: &str, c: u32, d: u16, e: &str, f: &str) -> String {
            format!($fmt, a, b, c, d, e, f)
        }
    };
    ($name:ident, $fmt:literal, ssu32u16su64) => {
        pub fn $name(a: &str, b: &str, c: u32, d: u16, e: &str, f: u64) -> String {
            format!($fmt, a, b, c, d, e, f)
        }
    };
    ($name:ident, $fmt:literal, ssu32u16u32u64) => {
        pub fn $name(a: &str, b: &str, c: u32, d: u16, e: u32, f: u64) -> String {
            format!($fmt, a, b, c, d, e, f)
        }
    };
}

/// `catalog|db|{db_name}|{ts}` → the database id.
catalog_key_fn!(catalog_db_key, "catalog|db|{}|{}", su64);

/// Prefix of every [`catalog_db_key`] for a database name.
catalog_key_fn!(catalog_db_prefix, "catalog|db|{}|", s);

/// `db|{db_id}|{tag}` → a database-level tag (`comment`, `next_table_id`, …).
catalog_key_fn!(catalog_db_tag_key, "db|{}|{}", ss);

/// `catalog|tbl|{db_id}|{table_name}|{ts}` → the table id.
catalog_key_fn!(catalog_table_key, "catalog|tbl|{}|{}|{}", ssu64);

/// Prefix of every [`catalog_table_key`] for a table name.
catalog_key_fn!(catalog_table_prefix, "catalog|tbl|{}|{}|", ss);

/// Prefix of every table in a database.
catalog_key_fn!(catalog_db_table_prefix, "catalog|tbl|{}|", s);

/// `tbl|{db_id}|{table_id}|{tag}` → a table-level tag
/// (`comment`, `next_segment_id`, `next_column_id`, `next_index_id`,
/// `unsealed_segment_id`, `ft_index_cache`).
catalog_key_fn!(catalog_table_tag_key, "tbl|{}|{}|{}", sss);

/// `tbl|col|{db_id}|{table_id}|{column_name}|{ts}` → the ColumnDef JSON.
catalog_key_fn!(table_column_key, "tbl|col|{}|{}|{}|{}", sssu64);

/// Prefix of every column record of a table.
catalog_key_fn!(table_column_prefix, "tbl|col|{}|{}|", ss);

/// `col|{db_id}|{table_id}|{column_id}|{tag}` → a per-column tag.
catalog_key_fn!(column_tag_key, "col|{}|{}|{}|{}", ssss);

/// `catalog|seg|{db_id}|{table_id}|{segment_id}` → the segment's commit ts.
catalog_key_fn!(catalog_segment_key, "catalog|seg|{}|{}|{}", ssu32);

/// Prefix of every segment of a table.
catalog_key_fn!(catalog_segment_prefix, "catalog|seg|{}|{}|", ss);

/// `seg|{db_id}|{table_id}|{segment_id}|{tag}` → a segment tag
/// (`first_delete_ts`, `fast_rough_filter`).
catalog_key_fn!(catalog_segment_tag_key, "seg|{}|{}|{}|{}", ssu32s);

/// `catalog|blk|{db_id}|{table_id}|{segment_id}|{block_id}` → the block's ts.
catalog_key_fn!(catalog_block_key, "catalog|blk|{}|{}|{}|{}", ssu32u16);

/// Prefix of every block of a segment.
catalog_key_fn!(catalog_block_prefix, "catalog|blk|{}|{}|{}|", ssu32);

/// `blk|{db_id}|{table_id}|{segment_id}|{block_id}|{tag}` → a block tag
/// (`lock`, `fast_rough_filter`).
catalog_key_fn!(catalog_block_tag_key, "blk|{}|{}|{}|{}|{}", ssu32u16s);

/// `blk_col|{db_id}|{table_id}|{segment_id}|{block_id}|{column_id}|{tag}`.
catalog_key_fn!(
    catalog_block_column_tag_key,
    "blk_col|{}|{}|{}|{}|{}|{}",
    ssu32u16ss
);

/// `catalog|idx|{db_id}|{table_id}|{index_name}|{ts}` → the index id.
catalog_key_fn!(catalog_index_key, "catalog|idx|{}|{}|{}|{}", sssu64);

/// Prefix of every index name of a table.
catalog_key_fn!(catalog_table_index_prefix, "catalog|idx|{}|{}|", ss);

/// `idx|{db_id}|{table_id}|{index_id}|{tag}` → `index_base` JSON or
/// `segment_update_ts`.
catalog_key_fn!(catalog_index_tag_key, "idx|{}|{}|{}|{}", ssss);

/// `idx_seg|{db_id}|{table_id}|{index_id}|{segment_id}` → the commit ts.
catalog_key_fn!(catalog_index_segment_key, "idx_seg|{}|{}|{}|{}", sssu32);

/// Prefix of every segment of an index.
catalog_key_fn!(catalog_index_segment_prefix, "idx_seg|{}|{}|{}|", sss);

/// `idx_seg|…|{segment_id}|{tag}` → `next_chunk_id`, `mem_index`, `ft_info`.
catalog_key_fn!(
    catalog_index_segment_tag_key,
    "idx_seg|{}|{}|{}|{}|{}",
    sssu32s
);

/// `idx_chunk|{db_id}|{table_id}|{index_id}|{segment_id}|{chunk_id}`.
catalog_key_fn!(
    catalog_index_chunk_key,
    "idx_chunk|{}|{}|{}|{}|{}",
    sssu32u64
);

/// Prefix of every chunk of a segment index.
catalog_key_fn!(catalog_index_chunk_prefix, "idx_chunk|{}|{}|{}|{}|", sssu32);

/// `idx_chunk|…|{chunk_id}|{tag}` → the `chunk_info` JSON.
catalog_key_fn!(
    catalog_index_chunk_tag_key,
    "idx_chunk|{}|{}|{}|{}|{}|{}",
    sssu32u64s
);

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
catalog_key_fn!(drop_table_marker, "tbl|{}|{}|{}", ssu64);

/// Drop tombstone for a segment: `seg|{db_name}|{tbl_name}|{segment_id}|{ts}`.
catalog_key_fn!(drop_segment_marker, "seg|{}|{}|{}|{}", ssu32u64);

/// Drop tombstone for a block:
/// `blk|{db_name}|{tbl_name}|{segment_id}|{block_id}|{ts}`.
catalog_key_fn!(drop_block_marker, "blk|{}|{}|{}|{}|{}", ssu32u16u64);

/// Drop tombstone for a block column:
/// `col|{db_name}|{tbl_name}|{segment_id}|{block_id}|{column_id}|{ts}`.
catalog_key_fn!(drop_column_marker, "col|{}|{}|{}|{}|{}|{}", ssu32u16su64);

/// Prefix of every database tag: `db|{db_id}|{tag}|`.
///
/// C++: `KeyEncode::CatalogDbTagPrefix` (`kv_code_impl.cpp`).
catalog_key_fn!(catalog_db_tag_prefix, "db|{}|{}|", ss);

// ---------------------------------------------------------------------------
// Name-keyed catalog keys — C++ `KeyEncode` (`src/storage/common/kv_code.cppm`).
//
// They mirror the `catalog|…` family but address entities by name instead of
// id: the drop tombstones above are exactly their `*Key(…, ts)` forms.
// ---------------------------------------------------------------------------

/// C++: `KeyEncode::DatabaseKey` — `db|{db_name}|{ts}`.
catalog_key_fn!(database_key, "db|{}|{}", su64);

/// C++: `KeyEncode::DatabasePrefix` — `db|{db_name}|`.
catalog_key_fn!(database_prefix, "db|{}|", s);

/// C++: `KeyEncode::TableKey` — `tbl|{db_name}|{tbl_name}|{ts}`.
catalog_key_fn!(table_key, "tbl|{}|{}|{}", ssu64);

/// C++: `KeyEncode::TableKeyPrefix` — `tbl|{db_name}|{tbl_name}|`.
catalog_key_fn!(table_key_prefix, "tbl|{}|{}|", ss);

/// C++: `KeyEncode::TableSegmentKey` — `seg|{db_name}|{tbl_name}|{segment_id}|{ts}`.
catalog_key_fn!(table_segment_key, "seg|{}|{}|{}|{}", ssu32u64);

/// C++: `KeyEncode::TableSegmentKeyPrefix` — `seg|{db_name}|{tbl_name}|{segment_id}|`.
catalog_key_fn!(table_segment_key_prefix, "seg|{}|{}|{}|", ssu32);

/// C++: `KeyEncode::TableSegmentBlockKey`.
catalog_key_fn!(table_segment_block_key, "blk|{}|{}|{}|{}|{}", ssu32u16u64);

/// C++: `KeyEncode::TableSegmentBlockKeyPrefix`.
catalog_key_fn!(table_segment_block_key_prefix, "blk|{}|{}|{}|{}|", ssu32u16);

/// C++: `KeyEncode::TableSegmentBlockColumnKey`.
catalog_key_fn!(
    table_segment_block_column_key,
    "col|{}|{}|{}|{}|{}|{}",
    ssu32u16u32u64
);

/// C++: `KeyEncode::TableSegmentBlockColumnKeyPrefix`.
catalog_key_fn!(
    table_segment_block_column_key_prefix,
    "col|{}|{}|{}|{}|{}|",
    ssu32u16u32
);

/// C++: `KeyEncode::TableIndexKey` — `idx|{db_name}|{tbl_name}|{index_name}|{ts}`.
catalog_key_fn!(table_index_key, "idx|{}|{}|{}|{}", sssu64);

/// C++: `KeyEncode::TableIndexKeyPrefix` — `idx|{db_name}|{tbl_name}|{index_name}|`.
catalog_key_fn!(table_index_key_prefix, "idx|{}|{}|{}|", sss);

/// C++: `KeyEncode::TableIndexSegmentKey`.
catalog_key_fn!(table_index_segment_key, "idx_seg|{}|{}|{}|{}|{}", sssu32u64);

/// C++: `KeyEncode::TableIndexSegmentKeyPrefix`.
catalog_key_fn!(table_index_segment_key_prefix, "idx_seg|{}|{}|{}|", sss);

/// C++: `KeyEncode::TableIndexChunkKey`.
catalog_key_fn!(
    table_index_chunk_key,
    "idx_chunk|{}|{}|{}|{}|{}|{}",
    sssu32u32u64
);

/// C++: `KeyEncode::TableIndexChunkKeyPrefix`.
catalog_key_fn!(table_index_chunk_key_prefix, "idx_chunk|{}|{}|{}|", sss);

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
