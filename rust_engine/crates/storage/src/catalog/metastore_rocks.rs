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

//! RocksDB-backed `MetaStore` for a **C++-compatible catalog** (plan §2.6.1
//! item 4: "Catalog KV 需切到 RocksDB").
//!
//! The C++ engine stores its catalog in RocksDB under the key space frozen in
//! `docs/CPP_FORMAT_SPEC.md` §8.2; `infinity-storage::catalog_format` renders
//! those keys. This module provides the substrate, so pointing the engine at a
//! directory the C++ engine wrote (or handing it one) uses the same bytes.
//!
//! This is the only substrate: the catalog and the row store both live in a
//! RocksDB, the same one the reference writes.

use std::path::Path;
use std::sync::Mutex;

use ::common::{Error, Result};
use rocksdb::{Options, Snapshot, WriteBatch, WriteOptions, DB};

use crate::metastore::MetaStore;
use crate::persistence::{PM_OBJECT_PREFIX, PM_OBJECT_STAT_PREFIX};

/// Optional PostgreSQL compatibility keys. OID allocation is durable before
/// a client observes its result, independently of regular catalog checkpoints.
pub const PG_OID_PREFIX: &[u8] = b"pg_oid|";

fn re(e: rocksdb::Error) -> Error {
    Error::Storage(format!("rocksdb: {e}"))
}

/// The reference writes its catalog keys with `disableWAL = true`
/// (`kv_store_impl.cpp:311,441`); only the object bookkeeping keys keep the log
/// on, and then flush it with `FlushWAL(false)` — a userspace flush, never an
/// `fsync` (`persistence_manager_impl.cpp:141`, `obj_stat_accessor_impl.cpp:160`).
fn keeps_wal(key: &[u8]) -> bool {
    key.starts_with(PM_OBJECT_PREFIX.as_bytes())
        || key.starts_with(PM_OBJECT_STAT_PREFIX.as_bytes())
}

fn write_options(wal: bool) -> WriteOptions {
    let mut opts = WriteOptions::default();
    opts.disable_wal(!wal);
    opts
}

/// A `MetaStore` over a RocksDB directory (one default column family, matching
/// the C++ engine's `catalog` directory).
pub struct RocksMetaStore {
    db: DB,
    /// Serialises read-modify-write operations across this database handle.
    merge_lock: Mutex<()>,
}

impl RocksMetaStore {
    /// Opens (creating if needed) a RocksDB database at `path`.
    ///
    /// `create_if_missing` mirrors the C++ open path. Like the reference's
    /// `KVStore`, the handle keeps a WAL for object bookkeeping keys. Batches
    /// allocating PostgreSQL OIDs use a synced WAL. Other keys become durable
    /// at the checkpoint's `Flush()`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        crate::format::create_dir_all_synced(path).map_err(|e| Error::io(path, e))?;
        let mut opts = Options::default();
        opts.create_if_missing(true);
        let db = DB::open(&opts, path).map_err(re)?;
        Ok(Self {
            db,
            merge_lock: Mutex::new(()),
        })
    }
}

impl MetaStore for RocksMetaStore {
    fn read_modify_write_lock(&self) -> &Mutex<()> {
        &self.merge_lock
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.db.get(key).map_err(re)
    }

    fn read_snapshot(&self, allowance: usize) -> Result<Box<dyn MetaStore + '_>> {
        Ok(Box::new(ReadSnapshot {
            snapshot: self.db.snapshot(),
            remaining: Mutex::new(allowance),
        }))
    }

    fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        let wal = keeps_wal(key);
        self.db
            .put_opt(key, value, &write_options(wal))
            .map_err(re)?;
        if wal {
            self.db.flush_wal(false).map_err(re)?;
        }
        Ok(())
    }

    fn delete(&self, key: &[u8]) -> Result<()> {
        let wal = keeps_wal(key);
        self.db.delete_opt(key, &write_options(wal)).map_err(re)?;
        if wal {
            self.db.flush_wal(false).map_err(re)?;
        }
        Ok(())
    }

    fn atomic_batch(&self, items: &[(Vec<u8>, Option<Vec<u8>>)]) -> Result<()> {
        let mut batch = WriteBatch::default();
        for (key, value) in items {
            match value {
                Some(value) => batch.put(key, value),
                None => batch.delete(key),
            }
        }
        let oid_allocation = items.iter().any(|(key, _)| key.starts_with(PG_OID_PREFIX));
        let wal = oid_allocation || items.iter().any(|(key, _)| keeps_wal(key));
        let mut options = write_options(wal);
        options.set_sync(oid_allocation);
        self.db.write_opt(batch, &options).map_err(re)?;
        if wal && !oid_allocation {
            self.db.flush_wal(false).map_err(re)?;
        }
        Ok(())
    }

    fn merge(&self, key: &[u8], delta: u64) -> Result<u64> {
        let _guard = self.merge_lock.lock().unwrap();
        let merged = crate::metastore::merge_delta(self.get(key)?.as_deref(), delta)?;
        self.put(key, merged.to_string().as_bytes())?;
        Ok(merged)
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.scan_prefix_page(prefix, prefix, usize::MAX)
    }

    fn scan_prefix_page(
        &self,
        prefix: &[u8],
        start: &[u8],
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        // RocksDB iterates in key order, which is the order the trait promises.
        let mut out = Vec::new();
        let iter = self.db.iterator(rocksdb::IteratorMode::From(
            start.max(prefix),
            rocksdb::Direction::Forward,
        ));
        for item in iter.take(limit) {
            let (k, v) = item.map_err(re)?;
            if !k.starts_with(prefix) {
                break;
            }
            out.push((k.to_vec(), v.to_vec()));
        }
        Ok(out)
    }

    fn scan_range(&self, start: &[u8], end: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        let iter = self.db.iterator(rocksdb::IteratorMode::From(
            start,
            rocksdb::Direction::Forward,
        ));
        for item in iter {
            let (k, v) = item.map_err(re)?;
            if k.as_ref() >= end {
                break;
            }
            out.push((k.to_vec(), v.to_vec()));
        }
        Ok(out)
    }

    fn flush(&self) -> Result<()> {
        // `KVStore::Flush()` (`kv_store_impl.cpp:390`) is one `Flush()`: the
        // memtable becomes an SST (RocksDB fsyncs it), and nothing syncs a log
        // because the catalog writes never entered one. The checkpoint is the
        // durability boundary, so that is all this step has to do.
        self.db.flush().map_err(re)
    }
}

struct ReadSnapshot<'a> {
    snapshot: Snapshot<'a>,
    remaining: Mutex<usize>,
}

impl ReadSnapshot<'_> {
    fn reserve(&self, bytes: usize) -> Result<()> {
        let mut remaining = self.remaining.lock().unwrap();
        // Include transient decoding and amortized allocation around each KV.
        let bytes = (bytes.saturating_add(size_of::<(Vec<u8>, Vec<u8>)>())).saturating_mul(4);
        *remaining = remaining.checked_sub(bytes).ok_or_else(|| {
            Error::ResourceLimit("metadata snapshot read allowance exceeded".into())
        })?;
        Ok(())
    }
}

impl MetaStore for ReadSnapshot<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(value) = self.snapshot.get_pinned(key).map_err(re)? else {
            return Ok(None);
        };
        self.reserve(value.len())?;
        Ok(Some(value.to_vec()))
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut output = Vec::new();
        let mut iter = self.snapshot.raw_iterator();
        iter.seek(prefix);
        while let Some((key, value)) = iter.item() {
            if !key.starts_with(prefix) {
                break;
            }
            self.reserve(key.len().saturating_add(value.len()))?;
            output.push((key.to_vec(), value.to_vec()));
            iter.next();
        }
        iter.status().map_err(re)?;
        Ok(output)
    }

    fn put(&self, _key: &[u8], _value: &[u8]) -> Result<()> {
        Err(Error::NotSupport("write to metadata snapshot".into()))
    }

    fn delete(&self, _key: &[u8]) -> Result<()> {
        Err(Error::NotSupport("delete from metadata snapshot".into()))
    }

    fn flush(&self) -> Result<()> {
        Err(Error::NotSupport("flush metadata snapshot".into()))
    }
}

#[cfg(test)]
#[path = "metastore_rocks_tests_ut.rs"]
mod tests;
