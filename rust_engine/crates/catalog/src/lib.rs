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

//! `infinity-catalog`: metadata built on top of the [`MetaStore`] KV substrate
//! (plan §2.2 / §6). Tables get monotonic ids from a persisted counter; a name
//! index maps name -> id; column names are stored with the table.

#![forbid(unsafe_code)]

pub mod layout;
/// Versioned metadata cache (C++ `MetaCache`).
pub mod meta_cache;
mod pg_oid;
/// C++-compatible value encoding for catalog records (spec §8.6).
pub mod value_format;

pub use pg_oid::PgObject;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use common::{Error, Result};
use storage::{MetaStore, RocksMetaStore};

/// Placeholder for "this record is created by the DDL in flight".
///
/// The C++ catalog keys carry the creating transaction's commit timestamp
/// (`KeyEncode::CatalogDbKey(db_name, commit_ts)`), and that value only exists
/// once the transaction commits. A DDL therefore stamps its new records with
/// this sentinel and the caller replaces it with the reserved commit timestamp
/// before the batch is written ([`Catalog::restamp`]). It cannot collide with a
/// real timestamp: the clock is a `u64` that increments by two.
pub const DDL_TS_SENTINEL: u64 = u64::MAX;

/// The storage hint of a `SPARSE` column: `WITH (SORT)` / `WITH (SORTED)`.
///
/// C++: `SparseStoreType` (`parser/type/info/sparse_info.h:29-33`). Only
/// `SPARSE` columns carry one; every other column stores `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SparseStore {
    /// `WITH (SORT)` / the default: values sorted row-wise on write.
    Sort,
    /// `WITH (SORTED)`: the column is declared pre-sorted.
    Sorted,
}

impl SparseStore {
    /// The C++ `SparseStoreType` ordinal (`sparse_info.h:29-33`).
    pub fn as_i64(self) -> i64 {
        match self {
            Self::Sort => 0,
            Self::Sorted => 1,
        }
    }
}

/// The name a `CREATE TABLE` is recorded under: a bare name belongs to
/// `default_db`.
///
/// A dot is what makes a name qualified - never the database list. Reading
/// `t` as `<db>.<table>` because a database `t` happens to exist makes the same
/// statement create `t.t` on one directory and `default_db.t` on another, and
/// a reader that resolves `t` in `default_db` first then sees the wrong table.
pub fn qualify_new_table_name(name: &str) -> String {
    if name.contains('.') || name.is_empty() {
        name.to_string()
    } else {
        format!("default_db.{name}")
    }
}

/// Splits a trailing `WITH (SORT|SORTED)` hint off a declared type text, so a
/// type stream can carry the sparse storage hint without a side channel.
///
/// `SPARSE(FLOAT,30000) WITH (SORTED)` -> (`SPARSE(FLOAT,30000)`, `Sorted`).
/// Anything else is returned unchanged with `None`.
pub fn split_sparse_store_suffix(type_text: &str) -> (&str, Option<SparseStore>) {
    let trimmed = type_text.trim_end();
    let up = trimmed.to_ascii_uppercase();
    let Some(pos) = up.rfind("WITH") else {
        return (trimmed, None);
    };
    let tail = up[pos..].replace(char::is_whitespace, "");
    match tail.as_str() {
        "WITH(SORT)" => (trimmed[..pos].trim_end(), Some(SparseStore::Sort)),
        "WITH(SORTED)" => (trimmed[..pos].trim_end(), Some(SparseStore::Sorted)),
        _ => (trimmed, None),
    }
}

/// Outcome of [`Catalog::drop_index`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DroppedIndex {
    /// The catalog id of the marked index record, or `None` when the drop
    /// only removed a name-only (expression) index from the table's tag.
    pub index_id: Option<u64>,
}

/// Metadata of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableMeta {
    pub id: u64,
    pub name: String,
    pub columns: Vec<String>,
    /// Per-column default as its `.slt` text form (`None` = no default).
    pub defaults: Vec<Option<String>>,
    /// Per-column `NOT NULL` flag.
    pub not_nulls: Vec<bool>,
    /// Per-column declared type text (e.g. `TENSOR(FLOAT,4)`).
    pub types: Vec<String>,
    /// Per-column `COMMENT '…'`.
    pub comments: Vec<Option<String>>,
    /// Per-column ids. C++ assigns a stable id when a column is created and
    /// never reuses it, so `DROP COLUMN` leaves a hole (the block files are
    /// named `<id>.col`).
    pub ids: Vec<u64>,
    /// Per-column sparse storage hint (`None` for non-sparse columns and for
    /// old catalogs written before the hint was persisted).
    pub sparse_stores: Vec<Option<SparseStore>>,
}

impl TableMeta {
    /// This table pinned to the columns whose ids are `ids`, in the given order.
    ///
    /// The checkpoint writes the schema **as of its bound** (`NewTxn::Checkpoint`
    /// reads `GetColumnDefs` at its begin ts), so a column a later transaction
    /// added must not take part in that write: its cells do not exist yet.
    pub fn at_ids(&self, ids: &[u64]) -> TableMeta {
        let mut pinned = self.clone();
        pinned.columns.clear();
        pinned.defaults.clear();
        pinned.not_nulls.clear();
        pinned.types.clear();
        pinned.comments.clear();
        pinned.sparse_stores.clear();
        pinned.ids.clear();
        for id in ids {
            let Some(at) = self.ids.iter().position(|current| current == id) else {
                continue;
            };
            pinned.columns.push(self.columns[at].clone());
            pinned
                .defaults
                .push(self.defaults.get(at).cloned().flatten());
            pinned
                .not_nulls
                .push(self.not_nulls.get(at).copied().unwrap_or(false));
            pinned.types.push(self.types[at].clone());
            pinned
                .comments
                .push(self.comments.get(at).cloned().flatten());
            pinned
                .sparse_stores
                .push(self.sparse_stores.get(at).cloned().flatten());
            pinned.ids.push(*id);
        }
        pinned
    }
}

impl TableMeta {
    pub fn column_count(&self) -> usize {
        self.columns.len()
    }
}

/// Strips any `WITH (SORT|SORTED)` suffix from each declared type and returns
/// the bare type texts plus the per-column hint. An explicit hint wins over
/// the one encoded in the text.
fn normalize_types(
    types: &[String],
    sparse_stores: &[Option<SparseStore>],
    len: usize,
) -> (Vec<String>, Vec<Option<SparseStore>>) {
    (0..len)
        .map(|i| {
            let raw = types.get(i).map(String::as_str).unwrap_or("");
            let (bare, from_text) = split_sparse_store_suffix(raw);
            let hint = sparse_stores.get(i).copied().flatten().or(from_text);
            (bare.to_string(), hint)
        })
        .unzip()
}

/// C++ `NEXT_DATABASE_ID` (`default_values.cppm:341`): the last database id
/// handed out. It lives in the same KV as the reference's, so a directory the
/// reference wrote continues its sequence.
const NEXT_DATABASE_ID_KEY: &[u8] = b"next_database_id";

/// Metadata of an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexMeta {
    pub name: String,
    pub table: String,
    pub column: String,
    /// `CREATE INDEX … USING <kind>`, upper-cased (`HNSW`, `FULLTEXT`, …);
    /// empty when the statement did not name one.
    pub index_type: String,
    /// `WITH (…)` options, keys upper-cased as the parser yields them.
    pub options: Vec<(String, String)>,
    /// The C++ index id: a per-table counter starting at 1, never reused, so
    /// `DROP INDEX` leaves a hole (`idx_{id}` directories).
    pub id: u64,
}

impl IndexMeta {}

/// Catalog façade over a `MetaStore`.
pub struct Catalog {
    store: Arc<dyn MetaStore>,
    counter_lock: Mutex<()>,
    /// When a DDL captures its batch ([`Self::capture`]), newly created records
    /// are stamped with [`DDL_TS_SENTINEL`] and the caller substitutes the
    /// transaction's commit timestamp with [`Self::restamp`].
    capture: RwLock<Option<Capture>>,
    /// Decoded table records, keyed by qualified name.
    ///
    /// Resolving a name reads the catalog store and decodes the record, which
    /// costs ~14 us; one query resolves its table's schema about nine times
    /// (scan, index catalog, declared types, row reader, ...), so the engine
    /// spent more time decoding the same record than scanning its rows. Every
    /// path that changes a table clears this first, so a hit answers what a
    /// re-read would.
    table_cache: Mutex<std::collections::HashMap<String, TableMeta>>,
    /// Decoded index records, keyed by qualified table name.
    ///
    /// The store holds only the C++ key space (plan §4.1), so every index
    /// lookup used to re-read the whole layout plus the whole `catalog|idx|`
    /// prefix. One bounded build per table answers the same records; the
    /// invalidation is the table cache's.
    index_cache: Mutex<std::collections::HashMap<String, Arc<Vec<IndexMeta>>>>,
    /// Bumped per table, by bare name, on every [`Self::invalidate_table_indexes`].
    /// That invalidation leaves `ddl_epoch` alone, so a fill of `index_cache`
    /// checks this too: a list read before an index DDL committed must not be
    /// inserted after the commit's invalidation, where nothing would drop it.
    index_generations: Mutex<std::collections::HashMap<String, u64>>,
    /// How many DDL calls are in flight. A DDL reads the table it is about to
    /// change and then writes it, so both a cache filled before the call and
    /// one filled *during* it would be stale afterwards: reads bypass the
    /// cache while this is non-zero, and the guard clears it again on exit.
    ddl_depth: std::sync::atomic::AtomicUsize,
    /// Bumped on every invalidation. A read that began before one must not
    /// publish what it read: the record it holds may predate the change that
    /// caused the invalidation.
    ddl_epoch: std::sync::atomic::AtomicU64,
    /// Monotonic in-memory `next_table_id` per `db_id`, initialized lazily from
    /// the store so concurrent `CreateTable` calls can allocate IDs under
    /// `counter_lock` and release `ddl_lock` before `commit_at`.
    next_table_ids: Mutex<HashMap<String, u64>>,
    /// Monotonic in-memory `next_index_id` per `(db_id, table_id)`, initialized
    /// lazily from the store so `CreateIndex` can allocate IDs without waiting
    /// for prior commits to land.
    next_index_ids: Mutex<HashMap<(String, u64), u64>>,
    /// Cached `db_name -> db_id`, cleared on `invalidate_tables`.
    db_ids: Mutex<HashMap<String, u64>>,
    /// Cached `table_name -> (db_id, table_id, create_ts)`, invalidated
    /// per-table or globally alongside `table_cache`.
    table_records: Mutex<HashMap<String, (u64, u64, u64)>>,
}

thread_local! {
    /// Per-thread depth of `Catalog::capture` / `Catalog::begin_ddl`.
    /// Only the thread currently staging a DDL needs to bypass `table_cache`
    /// and read the `Overlay` under `self.capture`; other concurrent workers
    /// must keep hitting `table_cache` without contending on `self.capture`.
    static THREAD_DDL_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

struct ThreadDdlScope;

impl ThreadDdlScope {
    fn enter() -> Self {
        THREAD_DDL_DEPTH.with(|d| d.set(d.get() + 1));
        Self
    }
}

impl Drop for ThreadDdlScope {
    fn drop(&mut self) {
        THREAD_DDL_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Ends a DDL call: leaves the depth and drops what was cached while it ran.
struct DdlGuard<'a> {
    catalog: &'a Catalog,
    _scope: ThreadDdlScope,
}

impl Drop for DdlGuard<'_> {
    fn drop(&mut self) {
        self.catalog
            .ddl_depth
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.catalog.invalidate_tables();
    }
}

/// Ends an index DDL call: invalidates only `index_cache` for `table` without
/// wiping `table_cache` or bumping `ddl_epoch` across unrelated tables.
struct IndexDdlGuard<'a> {
    catalog: &'a Catalog,
    table: &'a str,
    _scope: ThreadDdlScope,
}

impl Drop for IndexDdlGuard<'_> {
    fn drop(&mut self) {
        self.catalog.invalidate_table_indexes(self.table);
    }
}

#[cfg(test)]
thread_local! {
    /// Runs once in [`Catalog::indexes_cached`] between its store scan and
    /// its cache insert, to land a DDL in that window.
    static AFTER_INDEX_SCAN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// The C++ key-space prefixes this catalog owns. Sweeping them is how the
/// [`Catalog`]'s C++-only mode removes everything a drop would otherwise leave
/// behind (`catalog_format.rs`).
const CPP_KEY_PREFIXES: [&str; 5] = ["catalog|", "db|", "tbl|", "col|", "idx|"];

/// One entry of a catalog commit: `Some(value)` writes the key, `None` deletes
/// it (`MetaStore::atomic_batch`).
pub type BatchItem = (Vec<u8>, Option<Vec<u8>>);

/// A DDL's writes while they are still in flight.
///
/// `batch` is what the caller commits; `view` is the same writes as a
/// read-through map, so a statement that performs **several** catalog
/// mutations (`DROP TABLE` removes the table and then its index records,
/// `DROP DATABASE` drops every table it holds) reads the state its own earlier
/// step produced instead of the store's stale one. Without it the second step
/// would rewrite the layout from the pre-step records and resurrect what the
/// first step removed.
#[derive(Default)]
struct Capture {
    batch: Vec<BatchItem>,
    view: HashMap<Vec<u8>, Option<Vec<u8>>>,
}

/// The store as the DDL in flight sees it: the captured writes overlay the
/// committed ones. Only reads go through here; a write inside a capture is
/// already recorded by [`Catalog::rewrite_catalog`].
struct Overlay<'a> {
    inner: &'a dyn MetaStore,
    view: &'a HashMap<Vec<u8>, Option<Vec<u8>>>,
}

impl MetaStore for Overlay<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.view.get(key) {
            Some(value) => Ok(value.clone()),
            None => self.inner.get(key),
        }
    }

    fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        self.inner.put(key, value)
    }

    fn delete(&self, key: &[u8]) -> Result<()> {
        self.inner.delete(key)
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut rows: Vec<(Vec<u8>, Vec<u8>)> = self
            .inner
            .scan_prefix(prefix)?
            .into_iter()
            .filter(|(key, _)| !self.view.contains_key(key))
            .collect();
        for (key, value) in self.view {
            if let (true, Some(value)) = (key.starts_with(prefix), value) {
                rows.push((key.clone(), value.clone()));
            }
        }
        // `MetaStore::scan_prefix` returns key order and the layout readers
        // rely on it.
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(rows)
    }

    fn flush(&self) -> Result<()> {
        self.inner.flush()
    }
}

/// Keeps only the last operation on each key of a batch.
///
/// A C++-layout rewrite deletes every key the layout owns and then writes the
/// live ones back, so the same key can appear as a delete and a put in one
/// batch. Collapsing duplicates makes the outcome (last write wins)
/// independent of how a backend orders operations inside one commit.
fn last_op_per_key(mut items: Vec<BatchItem>) -> Vec<BatchItem> {
    let mut seen: std::collections::HashSet<Vec<u8>> = Default::default();
    let mut out: Vec<BatchItem> = Vec::with_capacity(items.len());
    for item in items.drain(..).rev() {
        if seen.insert(item.0.clone()) {
            out.push(item);
        }
    }
    out.reverse();
    out
}

fn parse_name_only_indexes(bytes: &[u8], table: &str) -> Vec<IndexMeta> {
    let mut out = Vec::new();
    for name in String::from_utf8_lossy(bytes).split(',') {
        let name = name.trim();
        if !name.is_empty() {
            out.push(IndexMeta {
                name: name.to_string(),
                table: table.to_string(),
                column: String::new(),
                index_type: String::new(),
                options: Vec::new(),
                id: 0,
            });
        }
    }
    out
}

macro_rules! columns_basic_fn {
    ($(#[$meta:meta])* $vis:vis fn $fn_name:ident ($self:ident, $name:ident, $columns:ident, $defaults:ident, $not_nulls:ident) $body:block) => {
        $(#[$meta])*
        $vis fn $fn_name(
            &$self,
            $name: &str,
            $columns: &[String],
            $defaults: &[Option<String>],
            $not_nulls: &[bool],
        ) -> Result<TableMeta> $body
    };
}

macro_rules! columns_metadata_fn {
    ($(#[$meta:meta])* $vis:vis fn $fn_name:ident ($self:ident, $name:ident, $columns:ident, $defaults:ident, $not_nulls:ident, $types:ident, $comments:ident) $body:block) => {
        $(#[$meta])*
        $vis fn $fn_name(
            &$self,
            $name: &str,
            $columns: &[String],
            $defaults: &[Option<String>],
            $not_nulls: &[bool],
            $types: &[String],
            $comments: &[Option<String>],
        ) -> Result<TableMeta> $body
    };
}

macro_rules! columns_sparse_fn {
    ($(#[$meta:meta])* $vis:vis fn $fn_name:ident ($self:ident, $name:ident, $columns:ident, $defaults:ident, $not_nulls:ident, $types:ident, $comments:ident, $sparse:ident) $body:block) => {
        $(#[$meta])*
        #[allow(clippy::too_many_arguments)]
        $vis fn $fn_name(
            &$self,
            $name: &str,
            $columns: &[String],
            $defaults: &[Option<String>],
            $not_nulls: &[bool],
            $types: &[String],
            $comments: &[Option<String>],
            $sparse: &[Option<SparseStore>],
        ) -> Result<TableMeta> $body
    };
}

impl Catalog {
    /// Native metadata uses the C++ key space (plan §2.6.1 item ④).
    /// Optional PostgreSQL object IDs are stored under their own prefix.
    pub fn with_store(store: Arc<dyn MetaStore>) -> Self {
        Self {
            store,
            counter_lock: Mutex::new(()),
            capture: RwLock::new(None),
            table_cache: Mutex::new(std::collections::HashMap::new()),
            index_cache: Mutex::new(std::collections::HashMap::new()),
            index_generations: Mutex::new(std::collections::HashMap::new()),
            ddl_depth: std::sync::atomic::AtomicUsize::new(0),
            ddl_epoch: std::sync::atomic::AtomicU64::new(0),
            next_table_ids: Mutex::new(HashMap::new()),
            next_index_ids: Mutex::new(HashMap::new()),
            db_ids: Mutex::new(HashMap::new()),
            table_records: Mutex::new(HashMap::new()),
        }
    }

    /// Enters a DDL call: reads on this thread stop using the cache and the
    /// cache is dropped both now and when the returned guard goes out of scope.
    fn begin_ddl(&self) -> DdlGuard<'_> {
        self.ddl_depth
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.invalidate_tables();
        DdlGuard {
            catalog: self,
            _scope: ThreadDdlScope::enter(),
        }
    }

    fn begin_index_ddl<'a>(&'a self, table: &'a str) -> IndexDdlGuard<'a> {
        self.invalidate_table_indexes(table);
        IndexDdlGuard {
            catalog: self,
            table,
            _scope: ThreadDdlScope::enter(),
        }
    }

    /// Drops every cached table and index record and makes in-flight reads
    /// decline to publish theirs.
    ///
    /// A DDL calls this twice: entering it (so the call does not read a record
    /// from before its own change) and again after the commit lands. The second
    /// one is what matters for correctness: a DDL method returns *before* its
    /// transaction commits, and a reader in that window would otherwise
    /// repopulate the cache with the pre-commit schema, which the commit then
    /// makes permanently stale.
    pub fn invalidate_tables(&self) {
        let mut cache = self.table_cache.lock().unwrap();
        self.ddl_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        cache.clear();
        self.index_cache.lock().unwrap().clear();
        self.db_ids.lock().unwrap().clear();
        self.table_records.lock().unwrap().clear();
    }

    /// Invalidates cached table and index metadata for a single table only,
    /// avoiding a global cache wipe on concurrent per-table DDLs.
    pub fn invalidate_table(&self, table: &str) {
        let mut cache = self.table_cache.lock().unwrap();
        self.ddl_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let bare = table.rsplit('.').next().unwrap_or(table);
        cache.retain(|k, _| k != table && k != bare && k.rsplit('.').next() != Some(bare));
        let mut idx_cache = self.index_cache.lock().unwrap();
        idx_cache.retain(|k, _| k != table && k != bare && k.rsplit('.').next() != Some(bare));
        let mut rec_cache = self.table_records.lock().unwrap();
        rec_cache.retain(|k, _| k != table && k != bare && k.rsplit('.').next() != Some(bare));
    }

    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let store = RocksMetaStore::open(path)?;
        Ok(Self::with_store(Arc::new(store)))
    }

    pub fn store(&self) -> &Arc<dyn MetaStore> {
        &self.store
    }

    /// Databases recorded in the C++ key space. An empty database still has a
    /// `catalog|db|{name}|{ts}` record, so the scan is authoritative.
    fn databases(&self) -> Result<Vec<String>> {
        let mut out = vec!["default_db".to_string()];
        for name in self.database_records()? {
            if !out.contains(&name) {
                out.push(name);
            }
        }
        Ok(out)
    }

    /// The databases that actually **have a record** in the C++ key space.
    ///
    /// `default_db` is created by the reference's startup transaction
    /// (`Storage::CreateDefaultDB`, only when `system_start_ts == 0`), so it is
    /// not implied: a directory that never ran that transaction has no record
    /// for it, and `CREATE DATABASE` has to write one.
    fn database_records(&self) -> Result<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        for (k, _) in self.with_view(|store| store.scan_prefix(b"catalog|db|"))? {
            let text = String::from_utf8_lossy(&k).to_string();
            if let Some(name) = text.split('|').nth(2) {
                if !out.iter().any(|d| d == name) {
                    out.push(name.to_string());
                }
            }
        }
        // A record a `drop|db|…` marker deprecated is not a database
        // (`CatalogMeta::GetDBMeta` reports the name as gone; only `Cleanup`
        // removes the record).
        let mut live = Vec::with_capacity(out.len());
        for name in out {
            if self.has_database_record(&name)? {
                live.push(name);
            }
        }
        Ok(live)
    }

    /// Invalidates cached index metadata for a single table only, leaving
    /// `table_cache` and `ddl_epoch` untouched so concurrent `CreateIndex`
    /// calls on other tables keep their `TableMeta` cache hits. It bumps the
    /// table's generation instead, so a fill of that table's list in flight
    /// does not insert what it read before.
    pub fn invalidate_table_indexes(&self, table: &str) {
        let bare = table.rsplit('.').next().unwrap_or(table);
        let mut idx_cache = self.index_cache.lock().unwrap();
        *self
            .index_generations
            .lock()
            .unwrap()
            .entry(bare.to_string())
            .or_default() += 1;
        idx_cache.retain(|k, _| k != table && k != bare && k.rsplit('.').next() != Some(bare));
    }

    /// The table's [`Self::index_generations`] count, by bare name.
    fn index_generation(&self, table: &str) -> u64 {
        let bare = table.rsplit('.').next().unwrap_or(table);
        self.index_generations
            .lock()
            .unwrap()
            .get(bare)
            .copied()
            .unwrap_or(0)
    }

    /// Runs `f` against the store as the DDL in flight sees it: either the
    /// store itself, or the store with the captured writes applied.
    fn with_view<T>(&self, f: impl FnOnce(&dyn MetaStore) -> Result<T>) -> Result<T> {
        if THREAD_DDL_DEPTH.with(|d| d.get() == 0) {
            return f(self.store.as_ref());
        }
        let guard = self.capture.read().unwrap();
        match guard.as_ref() {
            Some(capture) => f(&Overlay {
                inner: self.store.as_ref(),
                view: &capture.view,
            }),
            None => f(self.store.as_ref()),
        }
    }

    fn tables(&self) -> Result<Vec<TableMeta>> {
        // A table hanging under a database `drop|db|…` deprecated is gone with
        // it: the reference's `CleanDB` walks the database's tables, and a
        // reader resolves the name against the live databases first.
        let live = self.databases()?;
        let mut tables = self.with_view(|store| crate::layout::read_tables_as_meta(store))?;
        tables.retain(|t| {
            let db = t.name.split('.').next().unwrap_or(&t.name).to_string();
            live.contains(&db)
        });
        Ok(tables)
    }

    fn indexes(&self) -> Result<Vec<IndexMeta>> {
        self.with_view(|store| {
            let tables = crate::layout::read_layout(store)?;
            let table_by_id: HashMap<(String, String), String> = tables
                .iter()
                .map(|t| {
                    (
                        (t.db_id.to_string(), t.table_id.to_string()),
                        format!("{}.{}", t.db_name, t.table_name),
                    )
                })
                .collect();
            let mut out = Vec::new();
            for def in crate::layout::read_indexes(store)? {
                if let Some(meta) =
                    crate::layout::index_meta_of_with_map(&def, &table_by_id, &tables)
                {
                    out.push(meta);
                }
            }
            // A record read back from the C++ key space carries the id the
            // reference handed out; a record without one (a hand-written one)
            // is numbered per table (1-based, as `CREATE INDEX` would) -
            // skipping the ids the other records already hold, so the fallback
            // cannot hand two indexes the same id.
            Self::assign_fallback_ids(&mut out);
            // Name-only indexes — the engine does not materialise an expression
            // target such as `c1 + 5`, so it has no C++ `IndexBase`; its name
            // lives under a supplementary table tag (`write_layout_from`).
            for t in &tables {
                let tag = storage::catalog_format::catalog_table_tag_key(
                    &t.db_id.to_string(),
                    &t.table_id.to_string(),
                    "rust_name_only_indexes",
                );
                let Some(bytes) = store.get(tag.as_bytes())? else {
                    continue;
                };
                out.extend(parse_name_only_indexes(
                    &bytes,
                    &format!("{}.{}", t.db_name, t.table_name),
                ));
            }
            Ok(out)
        })
    }

    /// Numbers records that arrived without an id (hand-written ones) per
    /// table, 1-based and skipping the ids already in use.
    fn assign_fallback_ids(out: &mut [IndexMeta]) {
        let mut next: HashMap<String, u64> = HashMap::new();
        let mut taken: HashMap<String, std::collections::HashSet<u64>> = HashMap::new();
        for im in out.iter() {
            if im.id > 0 {
                taken.entry(im.table.clone()).or_default().insert(im.id);
            }
        }
        for im in out.iter_mut() {
            if im.id == 0 {
                let used = taken.entry(im.table.clone()).or_default();
                let n = next.entry(im.table.clone()).or_insert(0);
                loop {
                    *n += 1;
                    if !used.contains(n) {
                        break;
                    }
                }
                im.id = *n;
                used.insert(*n);
            }
        }
    }

    /// The indexes of one table, resolved with one bounded prefix scan and
    /// cached per table.
    ///
    /// The store holds only the C++ key space (plan 4.1), so the native
    /// idx: keys do not exist and list_indexes re-reads the whole layout plus
    /// the whole catalog|idx| prefix on every call. This resolves one table
    /// instead: one read_table, one scan of catalog|idx|{db}|{tbl}|, then point
    /// gets for each index. A warm lookup is a hash hit; a miss costs O(that
    /// table's indexes), not O(all tables).
    pub fn indexes_of_table(&self, table: &str) -> Result<Vec<IndexMeta>> {
        let Some(qualified) = self.qualified_table_name(table)? else {
            return Ok(Vec::new());
        };
        self.indexes_cached(table, &qualified)
    }

    /// The qualified name of `table`, or `None` when it does not exist.
    ///
    /// A qualified name resolves by its own record. A bare one may not: the
    /// engine normally qualifies names first, but the per-row index hook is
    /// handed whatever the statement used, and `list_indexes` callers used to
    /// match a bare name against the short half. The fallback scan only runs
    /// when the direct lookup misses, and the result is cached under the name
    /// that was asked for.
    fn qualified_table_name(&self, table: &str) -> Result<Option<String>> {
        if let Some(meta) = self.get_table_by_name(table)? {
            return Ok(Some(meta.name));
        }
        if table.contains('.') {
            return Ok(None);
        }
        Ok(self
            .list_tables()?
            .into_iter()
            .find(|t| t.name.rsplit('.').next() == Some(table))
            .map(|t| t.name))
    }

    /// One index by table and name; None when the table or the index is gone.
    pub fn index_by_name(&self, table: &str, name: &str) -> Result<Option<IndexMeta>> {
        Ok(self
            .indexes_of_table(table)?
            .into_iter()
            .find(|im| im.name == name))
    }

    fn indexes_cached(&self, key: &str, qualified: &str) -> Result<Vec<IndexMeta>> {
        if THREAD_DDL_DEPTH.with(|d| d.get() > 0) {
            return self.indexes_of_table_uncached(qualified);
        }
        let epoch = self.ddl_epoch.load(std::sync::atomic::Ordering::SeqCst);
        if let Some(hit) = self.index_cache.lock().unwrap().get(key) {
            return Ok((**hit).clone());
        }
        // Read before the scan: a commit the scan misses writes the store
        // after this point, and its invalidation bumps the generation after
        // that write.
        let generation = self.index_generation(qualified);
        let built = Arc::new(self.indexes_of_table_uncached(qualified)?);
        #[cfg(test)]
        if let Some(hook) = AFTER_INDEX_SCAN.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
        let mut cache = self.index_cache.lock().unwrap();
        if self.ddl_epoch.load(std::sync::atomic::Ordering::SeqCst) == epoch
            && self.index_generation(qualified) == generation
        {
            cache.insert(key.to_string(), built.clone());
            if key != qualified {
                // Answer the qualified spelling from the same build.
                cache.insert(qualified.to_string(), built.clone());
            }
        }
        Ok((*built).clone())
    }

    fn indexes_of_table_uncached(&self, table: &str) -> Result<Vec<IndexMeta>> {
        let (db_name, bare) = match table.split_once('.') {
            Some((db, t)) => (db.to_string(), t.to_string()),
            None => (
                self.databases()?
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "default_db".to_string()),
                table.to_string(),
            ),
        };
        self.with_view(|store| {
            let Some(layout) = crate::layout::read_table_header_only(store, &db_name, &bare)?
            else {
                return Ok(Vec::new());
            };
            let db_id = layout.db_id.to_string();
            let table_id = layout.table_id.to_string();
            let prefix = format!("catalog|idx|{db_id}|{table_id}|");
            let mut newest: HashMap<String, (u64, String)> = HashMap::new();
            for (k, v) in store.scan_prefix(prefix.as_bytes())? {
                let key = String::from_utf8_lossy(&k).to_string();
                let Some(fields) = crate::layout::split_index_key(&key) else {
                    continue;
                };
                let Ok(ts) = fields[5].parse::<u64>() else {
                    continue;
                };
                let slot = newest
                    .entry(fields[4].to_string())
                    .or_insert((0, String::new()));
                if ts >= slot.0 {
                    *slot = (ts, String::from_utf8_lossy(&v).to_string());
                }
            }
            let mut names: Vec<(String, (u64, String))> = newest.into_iter().collect();
            names.sort_by(|a, b| a.0.cmp(&b.0));
            let mut out: Vec<IndexMeta> = Vec::new();
            for (name, (ts, index_id)) in names {
                if crate::layout::is_dropped(
                    store,
                    &crate::layout::dropped_index_key(&db_id, &table_id, &name, ts, &index_id),
                )? {
                    continue;
                }
                let tag = storage::catalog_format::catalog_index_tag_key(
                    &db_id,
                    &table_id,
                    &index_id,
                    "index_base",
                );
                let Some(bytes) = store.get(tag.as_bytes())? else {
                    continue;
                };
                let Some(mut def) = crate::value_format::index_def_from_bytes(&bytes) else {
                    continue;
                };
                def.owner = Some((db_id.clone(), table_id.clone()));
                def.index_id = index_id.parse().ok();
                let Some(meta) = crate::layout::index_meta_of(&def, std::slice::from_ref(&layout))
                else {
                    continue;
                };
                out.push(meta);
            }
            Self::assign_fallback_ids(&mut out);
            // A name-only index (an expression target such as c1 + 5) has no
            // C++ IndexBase; its name lives under a per-table tag.
            let tag = storage::catalog_format::catalog_table_tag_key(
                &db_id,
                &table_id,
                "rust_name_only_indexes",
            );
            if let Some(bytes) = store.get(tag.as_bytes())? {
                out.extend(parse_name_only_indexes(
                    &bytes,
                    &format!("{}.{}", layout.db_name, layout.table_name),
                ));
            }
            Ok(out)
        })
    }

    /// Republished the whole C++ layout from `dbs`/`tables`/`indexes` after
    /// first deleting every record the layout owns, so a dropped entity cannot
    /// survive as a stale key.
    ///
    /// The deletes and the rewritten records reach the store as **one**
    /// `atomic_batch`: a crash between the sweep and the rewrite would leave a
    /// partially emptied `catalog|`/`tbl|`/`col|` layout, which is exactly the
    /// bytes the C++ engine reads on the next open.
    fn rewrite_catalog(
        &self,
        dbs: &[String],
        tables: &[TableMeta],
        indexes: &[IndexMeta],
    ) -> Result<()> {
        // The sweep covers the `catalog|` prefix, which holds the segment and
        // block records of the block mirror: read them first so a DDL republishes
        // them unchanged instead of leaving the C++ reader with a segmentless
        // table.
        let segments = crate::layout::read_segments(self.store.as_ref())?;
        // While a DDL is in flight the layout is computed from what that DDL
        // has already written, not from the store: dropping a database rewrites
        // the layout once per table it holds, and each rewrite must see the
        // previous one.
        let mut slot = self.capture.write().unwrap();
        let (sweep, layout) = match slot.as_ref() {
            Some(capture) => {
                let view = Overlay {
                    inner: self.store.as_ref(),
                    view: &capture.view,
                };
                (
                    self.layout_sweep(&view)?,
                    self.write_layout_batch_from(&view, dbs, tables, indexes, &segments)?,
                )
            }
            None => (
                self.layout_sweep(self.store.as_ref())?,
                self.write_layout_batch(dbs, tables, indexes, &segments)?,
            ),
        };
        let batch = last_op_per_key([sweep, layout].concat());
        // A DDL under a transaction hands its writes to the caller
        // (`Engine::ddl_commit`), which writes them together with the WAL record
        // that carries the commit timestamp this layout is stamped with.
        if let Some(capture) = slot.as_mut() {
            for (key, value) in &batch {
                capture.view.insert(key.clone(), value.clone());
            }
            capture.batch.extend(batch);
            return Ok(());
        }
        drop(slot);
        self.store.atomic_batch(&batch)
    }

    /// Runs `f` with this catalog's C++-layout writes collected instead of
    /// applied, returning them so the caller can commit them through a
    /// transaction.
    ///
    /// Reads inside `f` see the writes `f` already made ([`Self::with_view`]),
    /// so a statement that mutates the catalog more than once sees its own
    /// effects. Only one DDL runs at a time (`Engine::ddl_commit` holds the
    /// lock), so a single slot is enough; a nested capture is a programming
    /// error and is reported rather than silently nesting.
    pub fn capture<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<(T, Vec<BatchItem>)> {
        let _scope = ThreadDdlScope::enter();
        {
            let mut slot = self.capture.write().unwrap();
            if slot.is_some() {
                return Err(Error::Catalog("nested catalog capture".into()));
            }
            *slot = Some(Capture::default());
        }
        let out = f();
        // A native catalog's `f` wrote the catalog's own key space; the C++
        // layout it describes is what the typed WAL command is derived from
        // (`create_table_command_from_batch` and friends read `catalog|tbl|`,
        // `tbl|col|` and `catalog|idx|`), so mirror it inside this capture.
        // C++-only mode already rewrote it inside `f`; a checkpoint mirrors it
        // too, which is what covers a directory no DDL touched.
        // `f` wrote nothing in the native key space, so it changed no table,
        // column or index: the C++ layout it would produce is the one already
        // there. `DROP TABLE IF EXISTS <missing>` is exactly this case, and a
        // test that drops a thousand absent tables spent a full layout rewrite
        // (list everything, sweep every key, then compare every key against the
        // store to decide the statement was a no-op) on each of them.
        let capture = self.capture.write().unwrap().take().unwrap_or_default();
        Ok((out?, last_op_per_key(capture.batch)))
    }

    /// Replaces the DDL sentinel in every **newly written** key with `ts`, the
    /// commit timestamp the caller reserved for the transaction.
    ///
    /// Only the puts are re-stamped: a sentinel names a record this DDL creates.
    /// A **delete** names a record that already exists, so its key carries that
    /// record's *real* commit ts — the sweep that drops a stale layout deletes
    /// such keys, and re-stamping one would aim it at a key that does not exist,
    /// leaving the real record behind. (This is why a `DROP TABLE` after a
    /// restore wrote sentinel-ts keys used to delete nothing.)
    pub fn restamp(batch: &mut [BatchItem], ts: u64) {
        let from = format!("|{DDL_TS_SENTINEL}");
        let to = format!("|{ts}");
        for (key, value) in batch.iter_mut() {
            // Skip deletions: their key is the existing record's, already stamped.
            if value.is_none() {
                continue;
            }
            // A `drop|…` marker carries its timestamp in the **value**
            // (`KeyEncode::DropTableKey(…) -> to_string(commit_ts)`), and the
            // key names the object's create ts - restamping the key would move
            // the marker off the record it deprecates.
            if key.starts_with(b"drop|") {
                *value = Some(ts.to_string().into_bytes());
                continue;
            }
            if let Ok(text) = std::str::from_utf8(key) {
                if text.ends_with(&from) {
                    let mut replaced = text[..text.len() - from.len()].to_string();
                    replaced.push_str(&to);
                    *key = replaced.into_bytes();
                }
            }
        }
    }

    /// Republishes the whole C++ layout from the **current** native catalog,
    /// deleting every record the layout owns first. A checkpoint must call
    /// this (not [`Self::write_layout`]) so a dropped database, table or
    /// index cannot survive as a stale key on the next open. Like [`Self::rewrite_catalog`], the sweep and
    /// the rewrite are one commit.
    pub fn rewrite_layout(&self, store: &dyn MetaStore) -> Result<usize> {
        let _ddl = self.begin_ddl();
        let dbs = self.list_databases()?;
        let tables = self.list_tables()?;
        let indexes = self.list_indexes()?;
        let segments = crate::layout::read_segments(store)?;
        let layout = self.write_layout_batch(&dbs, &tables, &indexes, &segments)?;
        let written = layout.len();
        let mut batch = self.layout_sweep(store)?;
        batch.extend(layout);
        store.atomic_batch(&last_op_per_key(batch))?;
        Ok(written)
    }

    /// Publishes the segment layer of a block mirror the engine just wrote
    /// (`catalog|seg|…`, `catalog|blk|…`, `first_delete_ts`, and the table's
    /// `next_segment_id` / `unsealed_segment_id`).
    ///
    /// A targeted write: nothing is swept, so a checkpoint can publish blocks
    /// after [`Self::rewrite_layout`] (or, in C++-only mode, after the DDL
    /// that created the mirror).
    pub fn publish_segments(&self, set: &crate::layout::SegmentSet) -> Result<usize> {
        let _ddl = self.begin_ddl();
        crate::layout::write_segments(self.store.as_ref(), set)
    }

    /// Publishes the sealed-chunk layer of the table's index mirrors
    /// (`idx_seg|…`, `idx_seg|…|next_chunk_id`, `idx_chunk|…|chunk_info`), so the
    /// reference knows the segment's rows are already indexed and does not try
    /// to rebuild them into its memory index at startup.
    pub fn publish_index_segments(
        &self,
        set: &crate::layout::SegmentSet,
        indexes: &[crate::layout::IndexSegment],
    ) -> Result<usize> {
        // Same as the segment marks: the dump's command carries the chunk
        // records, so replay re-creates them.
        crate::layout::write_index_segments(self.store.as_ref(), set, indexes)
    }

    /// The chunk id `segment`'s next dump takes
    /// (`SegmentIndexMeta::GetAndSetNextChunkID`).
    ///
    /// The counter, not a count of files: it only ever moves forward, so an id
    /// is never reused even after `Cleanup` dropped the chunk that held it.
    pub fn next_chunk_id(
        &self,
        db_id: &str,
        table_id: &str,
        index_id: u64,
        segment: u32,
    ) -> Result<u32> {
        self.with_view(|store| {
            let tag = storage::catalog_format::catalog_index_segment_tag_key(
                db_id,
                table_id,
                &index_id.to_string(),
                segment,
                "next_chunk_id",
            );
            let counter = store
                .get(tag.as_bytes())?
                .and_then(|v| String::from_utf8_lossy(&v).parse::<u32>().ok())
                .unwrap_or(0);
            let records =
                crate::layout::read_index_chunks(store, db_id, table_id, &index_id.to_string())?;
            let from_records = records
                .into_iter()
                .find(|(id, _)| *id == segment)
                .and_then(|(_, chunks)| chunks.iter().map(|(id, _)| *id).max())
                .map(|id| id as u32 + 1)
                .unwrap_or(0);
            Ok(counter.max(from_records))
        })
    }

    /// Takes the next chunk id **and** raises the counter in one batch
    /// (`SegmentIndexMeta::GetAndSetNextChunkID`).
    ///
    /// [`Self::next_chunk_id`] only reads: two recorders that both read it and
    /// then both append would publish two chunks under one id, and
    /// `append_index_chunk` overwrites rather than rejecting.
    ///
    /// `counter_lock` serialises the read against the raise, the way
    /// `create_table_typed` holds it for the table counter: the batch alone is
    /// an unconditional write, so two callers that read 7 before either wrote
    /// would both store 8 and both return 7.
    pub fn take_next_chunk_id(
        &self,
        db_id: &str,
        table_id: &str,
        index_id: u64,
        segment: u32,
    ) -> Result<u32> {
        let _counter = self.counter_lock.lock().unwrap();
        let id = self.next_chunk_id(db_id, table_id, index_id, segment)?;
        let tag = storage::catalog_format::catalog_index_segment_tag_key(
            db_id,
            table_id,
            &index_id.to_string(),
            segment,
            "next_chunk_id",
        );
        self.store
            .atomic_batch(&[(tag.into_bytes(), Some((id + 1).to_string().into_bytes()))])?;
        Ok(id)
    }

    /// Records one chunk a seal just wrote, leaving the segment's other chunks
    /// alone (`NewCatalog::AddNewChunkIndex1`).
    pub fn append_index_chunk(
        &self,
        set: &crate::layout::SegmentSet,
        index: &crate::layout::IndexSegment,
        chunk: &crate::layout::IndexChunk,
    ) -> Result<usize> {
        crate::layout::append_index_chunk(self.store.as_ref(), set, index, chunk)
    }

    /// Replaces one segment's chunk list (`RemoveChunkIDs` + `AddNewChunkIndex1`).
    pub fn replace_segment_chunks(
        &self,
        set: &crate::layout::SegmentSet,
        index_id: u64,
        segment: u32,
        chunks: &[crate::layout::IndexChunk],
    ) -> Result<usize> {
        crate::layout::replace_segment_chunks(self.store.as_ref(), set, index_id, segment, chunks)
    }

    /// Marks `segments` as deprecated at `ts` (a compaction's commit ts), for
    /// the table and for each of `index_ids`.
    pub fn drop_segments(
        &self,
        set: &crate::layout::SegmentSet,
        index_ids: &[u64],
        segments: &[u32],
        ts: u64,
    ) -> Result<usize> {
        // No flush: the drop marks ride in the compaction's WAL command and are
        // replayed by `wal::replay`; the store is flushed at the checkpoint.
        crate::layout::write_drops(self.store.as_ref(), set, index_ids, segments, ts)
    }

    /// The segments of `db_id`.`table_id` a compaction deprecated.
    ///
    /// Read through the DDL-in-flight's view, like every other layout read: a
    /// transaction that marks the segments and then asks what is visible (a
    /// `Cleanup` in the same transaction, a read right after `COMPACT`) has to
    /// see its own marks, or it treats the deprecated source segments as live
    /// and reads their rows a second time next to the merged segment's.
    pub fn dropped_segments(&self, db_id: &str, table_id: &str) -> Result<Vec<u32>> {
        self.with_view(|store| crate::layout::dropped_segments(store, db_id, table_id))
    }

    /// [`Self::dropped_segments`] with the ts of each deprecation, so a reader
    /// can ignore the ones that were recorded after it started.
    pub fn dropped_segments_with_ts(&self, db_id: &str, table_id: &str) -> Result<Vec<(u32, u64)>> {
        self.with_view(|store| crate::layout::dropped_segments_with_ts(store, db_id, table_id))
    }

    /// The deletes a C++-layout rewrite performs before writing the layout.
    ///
    /// A `drop|…` marker deprecates records without removing them - that is
    /// `Cleanup`'s job - so the sweep has to leave them alone: republishing the
    /// layout is what a `DROP TABLE t; CREATE TABLE t` does, and deleting the
    /// dropped table's records here would give the directory a key space the
    /// reference never has.
    fn layout_sweep(&self, store: &dyn MetaStore) -> Result<Vec<BatchItem>> {
        let mut deletes: Vec<BatchItem> = Vec::new();
        let keep = crate::layout::dropped_record_prefixes(store)?;
        for prefix in CPP_KEY_PREFIXES {
            for (k, _) in store.scan_prefix(prefix.as_bytes())? {
                let key = String::from_utf8_lossy(&k);
                if keep.iter().any(|p| key.starts_with(p.as_str())) {
                    continue;
                }
                deletes.push((k, None));
            }
        }
        for k in ["next_database_id", "next_table_id", "meta|version"] {
            deletes.push((k.as_bytes().to_vec(), None));
        }
        Ok(deletes)
    }

    /// The next table id, plus the counter value that must be committed with it.
    ///
    /// The caller holds `counter_lock` and commits both in one batch, so the
    /// counter can never run ahead of the table record (`alloc_id` used to
    /// commit it on its own, leaving a gap if the process died right after).
    fn reserve_table_id(&self, table: &str) -> Result<(u64, u64)> {
        // Table ids are **per database** (`DBMeta::GetNextTableID` on the
        // database's own `next_table_id` tag), and the counter only ever
        // grows: a dropped table's id is never handed out again, or the new
        // table would inherit its block directory.
        let db_name = table.split('.').next().unwrap_or(table);
        let db_id = self.database_id_of_name(db_name)?.unwrap_or(1).to_string();
        {
            let mut ids = self.next_table_ids.lock().unwrap();
            if let Some(next) = ids.get_mut(&db_id) {
                let cur = *next;
                *next = cur + 1;
                return Ok((cur, cur + 1));
            }
        }
        let tag = storage::catalog_format::catalog_db_tag_key(&db_id, "next_table_id");
        let previous = self
            .with_view(|store| store.get(tag.as_bytes()))?
            .and_then(|v| String::from_utf8_lossy(&v).parse::<u64>().ok());
        // The tag is the counter a CREATE TABLE keeps, and it only grows. A
        // directory without it (one this port never stamped) falls back to
        // the ids the catalog still holds, which costs a whole-catalog read.
        //
        // **The retained dropped ids are part of that.** A `drop|tbl|…` marker
        // deprecates a table's name but keeps its records and its block
        // directory until `Cleanup`; `tables()` hides it at once, so a
        // live-only maximum would hand the dropped table's id to the next
        // `CREATE TABLE` and that table would inherit its blocks. Marker key:
        // `drop|tbl|{db_id}/{name}/{create_ts}/{table_id}`.
        let next = match previous {
            Some(previous) => previous,
            None => {
                let live = self
                    .tables()?
                    .into_iter()
                    .filter(|t| t.name.split('.').next() == Some(db_name))
                    .map(|t| t.id + 1)
                    .max();
                let prefix = format!("drop|tbl|{db_id}/");
                let dropped = self.with_view(|store| {
                    store.scan_prefix(prefix.as_bytes()).map(|entries| {
                        entries
                            .iter()
                            .filter_map(|(k, _)| {
                                let key = String::from_utf8_lossy(k);
                                let table_id = key.rsplit('/').next()?.parse::<u64>().ok()?;
                                Some(table_id + 1)
                            })
                            .max()
                    })
                })?;
                live.into_iter().chain(dropped).max().unwrap_or(0)
            }
        };
        self.next_table_ids.lock().unwrap().insert(db_id, next + 1);
        Ok((next, next + 1))
    }

    /// Creates a table with the given column names; fails if the name exists.
    /// Creates a table whose columns are all `VARCHAR`.
    ///
    /// A convenience for callers that only need a table to exist (a test, a
    /// scratch directory); a real schema goes through
    /// [`Self::create_table_typed`]. The C++ catalog encoding requires every
    /// column to carry a type, so this has to supply one.
    pub fn create_table(&self, name: &str, columns: &[String]) -> Result<TableMeta> {
        self.create_table_with_defaults(name, columns, &vec![None; columns.len()])
    }

    /// Creates a table with explicit per-column defaults and NOT NULL flags.
    pub fn create_table_with_defaults(
        &self,
        name: &str,
        columns: &[String],
        defaults: &[Option<String>],
    ) -> Result<TableMeta> {
        let _ddl = self.begin_ddl();
        self.create_table_full(name, columns, defaults, &vec![false; columns.len()])
    }

    columns_basic_fn!(
        /// Creates a table with full column metadata.
        pub fn create_table_full(self, name, columns, defaults, not_nulls) {
            let _ddl = self.begin_ddl();
            // The C++ catalog encoding requires a type per column; a caller
            // that did not name one gets `VARCHAR`, the type the reference's
            // DDL parser defaults an untyped column to.
            self.create_table_typed(
                name,
                columns,
                defaults,
                not_nulls,
                &vec!["VARCHAR".to_string(); columns.len()],
                &vec![None; columns.len()],
            )
        }
    );

    columns_metadata_fn!(
        /// Creates a table with full column metadata including type text.
        pub fn create_table_typed(self, name, columns, defaults, not_nulls, types, comments) {
            let _ddl = self.begin_ddl();
            self.create_table_typed_with_sparse_stores(
                name,
                columns,
                defaults,
                not_nulls,
                types,
                comments,
                &[],
            )
        }
    );

    columns_sparse_fn!(
        /// Creates a table with full column metadata, including the `SPARSE`
        /// storage hint per column.
        ///
        /// A hint may also arrive as a trailing `WITH (SORT|SORTED)` on the type
        /// text; it is split off here so [`TableMeta::types`] always holds the
        /// bare declaration (which is what `DESCRIBE` prints, matching the C++
        /// `DataType::ToString()`).
        pub fn create_table_typed_with_sparse_stores(self, name, columns, defaults, not_nulls, types, comments, sparse_stores) {
            // A bare name means `default_db.<name>`: `t` is the table, never
            // the database that happens to share its spelling.
            let qualified = qualify_new_table_name(name);
            let existing = self.get_table_by_name(&qualified)?;
            self.create_table_typed_resolved(
                &qualified,
                existing.as_ref(),
                columns,
                defaults,
                not_nulls,
                types,
                comments,
                sparse_stores,
                true,
            )
        }
    );

    /// [`Self::create_table_typed_with_sparse_stores`] with the name already
    /// resolved.
    ///
    /// Inside a capture `get_table_by_name` re-reads the store (the cache is
    /// bypassed there), and the caller has just done that lookup to decide
    /// whether a crashed `DROP TABLE` left orphans behind - one resolution is
    /// enough for both.
    #[allow(clippy::too_many_arguments)]
    pub fn create_table_typed_existing(
        &self,
        name: &str,
        existing: Option<&TableMeta>,
        columns: &[String],
        defaults: &[Option<String>],
        not_nulls: &[bool],
        types: &[String],
        comments: &[Option<String>],
        sparse_stores: &[Option<SparseStore>],
    ) -> Result<TableMeta> {
        self.create_table_typed_resolved(
            name,
            existing,
            columns,
            defaults,
            not_nulls,
            types,
            comments,
            sparse_stores,
            true,
        )
    }

    /// The body of both entries: `resolved` says the caller already looked the
    /// name up, so a duplicate is decided from `existing` alone.
    #[allow(clippy::too_many_arguments)]
    fn create_table_typed_resolved(
        &self,
        name: &str,
        existing: Option<&TableMeta>,
        columns: &[String],
        defaults: &[Option<String>],
        not_nulls: &[bool],
        types: &[String],
        comments: &[Option<String>],
        sparse_stores: &[Option<SparseStore>],
        resolved: bool,
    ) -> Result<TableMeta> {
        let _ddl = self.begin_ddl();
        // The `CREATE TABLE … PROPERTIES (bloom_filter_columns = …)` flag is
        // **not** recorded here: the reference's `ColumnDef::ToJson` omits
        // `build_bloom_filter_`, so the catalog it writes reads back as
        // all-false. The flag survives only in the WAL's `CreateTableV2`.

        // Both entries qualify first, but a caller of this resolved form may
        // still hand in a bare name (a test, or `create_table_typed_existing`'s
        // caller): resolve it here too, so the id, the record and the name the
        // caller gets back all name **one** table. `split('.').next()` used to
        // read the table's own name as the database, staging `t.t` whenever a
        // database `t` existed.
        let qualified = qualify_new_table_name(name);
        let name = qualified.as_str();
        if existing.is_some() || (!resolved && self.get_table_by_name(name)?.is_some()) {
            return Err(Error::Catalog(format!("table '{name}' already exists")));
        }
        // The counter is committed in the same batch as the table, so its lock
        // must be held until the batch lands: two concurrent `CREATE TABLE`s
        // must not claim one id.
        let _counter = self.counter_lock.lock().unwrap();
        let (id, _next_counter) = self.reserve_table_id(name)?;
        let (types, sparse_stores) = normalize_types(types, sparse_stores, columns.len());
        let meta = TableMeta {
            id,
            name: name.to_string(),
            columns: columns.to_vec(),
            defaults: defaults.to_vec(),
            not_nulls: not_nulls.to_vec(),
            types,
            comments: comments.to_vec(),
            ids: (0..columns.len() as u64).collect(),
            sparse_stores,
        };
        let db_name = name.split('.').next().unwrap_or(name).to_string();
        let bare = name.rsplit('.').next().unwrap_or(name).to_string();
        let db_id = self.database_id_of_name(&db_name)?.unwrap_or(1);
        // A fresh name under a live database is one table's worth of
        // records; only a name that already has a record needs the full
        // sweep, which is what reconciles the leftovers (a re-created name,
        // a dropped table's column records).
        let name_records = self.with_view(|store| {
            let prefix = storage::catalog_format::catalog_table_prefix(&db_id.to_string(), &bare);
            store.scan_prefix(prefix.as_bytes())
        })?;
        if name_records.is_empty() && self.has_database_record(&db_name)? {
            let batch = crate::layout::stage_new_table(db_id, &meta, id + 1)?;
            self.stage(&batch)?;
            return Ok(meta);
        }
        let mut tables = self.tables()?;
        tables.push(meta.clone());
        self.rewrite_catalog(&self.databases()?, &tables, &self.indexes()?)?;
        Ok(meta)
    }

    columns_basic_fn!(
        /// Appends columns (with optional defaults / NOT NULL) to an existing table.
        pub fn add_columns(self, name, columns, defaults, not_nulls) {
            let _ddl = self.begin_ddl();
            // Same default as `create_table`: the C++ encoding requires a type,
            // so an untyped column becomes `VARCHAR` rather than failing.
            self.add_columns_typed(
                name,
                columns,
                defaults,
                not_nulls,
                &vec!["VARCHAR".to_string(); columns.len()],
                &vec![None; columns.len()],
            )
        }
    );

    columns_metadata_fn!(
        /// Appends columns with type text.
        pub fn add_columns_typed(self, name, columns, defaults, not_nulls, types, comments) {
            let _ddl = self.begin_ddl();
            self.add_columns_typed_with_sparse_stores(
                name,
                columns,
                defaults,
                not_nulls,
                types,
                comments,
                &[],
            )
        }
    );

    columns_sparse_fn!(
        /// Appends columns with type text and their `SPARSE` storage hints.
        pub fn add_columns_typed_with_sparse_stores(self, name, columns, defaults, not_nulls, types, comments, sparse_stores) {
            let _ddl = self.begin_ddl();
            let mut meta = self
                .get_table_by_name(name)?
                .ok_or_else(|| Error::Catalog(format!("table '{name}' does not exist")))?;
            let (types, sparse_stores) = normalize_types(types, sparse_stores, columns.len());
            let first = meta.columns.len();
            // `TableMeta::GetNextColumnID` is a **counter**: it hands out the stored
            // value and `AddColumns` advances it. Deriving the id from the live
            // columns instead handed a dropped column's id to the next `ADD COLUMN`,
            // so the new column inherited the old one's `{id}.col` files. The tag
            // only moves forward, so the larger of it and the live ids wins (`+1`
            // covers a directory written before the tag existed).
            let db_id = self
                .database_id_of_name(meta.name.split('.').next().unwrap_or(&meta.name))?
                .unwrap_or(1);
            let first_id = self.next_column_id_of(db_id, meta.id, &meta.ids)?;
            for (next_id, (i, c)) in (first_id..).zip(columns.iter().enumerate()) {
                if meta.columns.iter().any(|x| x == c) {
                    return Err(Error::Catalog(format!("column '{c}' already exists")));
                }
                meta.columns.push(c.clone());
                meta.defaults.push(defaults.get(i).cloned().flatten());
                meta.not_nulls
                    .push(not_nulls.get(i).copied().unwrap_or(false));
                meta.types.push(types.get(i).cloned().unwrap_or_default());
                meta.comments.push(comments.get(i).cloned().flatten());
                meta.sparse_stores
                    .push(sparse_stores.get(i).copied().flatten());
                meta.ids.push(next_id);
            }
            // `NewTxn::AddColumns` writes the added columns' records and the
            // table's `next_column_id` tag, nothing else: each record carries
            // **this DDL's** commit ts (`AddColumnsV2` -> the record is created
            // in that transaction), which a whole-layout rewrite would replace
            // with the table's create ts.
            //
            // The database is the one the **resolved record** names (`meta.name`),
            // not one recomputed from the argument: a bare `t` may have resolved to
            // a table in another database, and reading `name.split('.')` off it
            // wrote the records into database 1 - where they were invisible to the
            // table, and the `next_column_id` tag could overwrite another table's.
            let batch = crate::layout::stage_added_columns(db_id, &meta, first)?;
            self.stage(&batch)?;
            Ok(meta)
        }
    );

    /// Removes a column from an existing table.
    /// C++ `NewTxn::DropColumns` (`new_txn_impl.cpp:762`).
    ///
    /// The C++ key space is append-only: the column's `tbl|col|` record stays
    /// and the drop is a **marker**. `DropColumnsData` writes
    /// `drop|tbl_col|{db}/{table}/{name}/{create_ts}` - which
    /// `TableMeta::LoadColumnDefs` reads to decide whether the column is live -
    /// and one `drop|blk_col|{db}/{table}/{seg}/{block}/{column_def}` per block.
    /// No record is removed and no block is rewritten: `{column_id}.col` names
    /// the column **id**, ids are never recycled, so the file stays where it is
    /// until `Cleanup` removes it and the columns beside it do not move.
    pub fn drop_column(&self, name: &str, column: &str, blocks: &[(u32, u16)]) -> Result<usize> {
        let _ddl = self.begin_ddl();
        let meta = self
            .get_table_by_name(name)?
            .ok_or_else(|| Error::Catalog(format!("table '{name}' does not exist")))?;
        let idx = meta
            .columns
            .iter()
            .position(|c| c == column)
            .ok_or_else(|| Error::Catalog(format!("column '{column}' does not exist")))?;

        let (db_str, _) = self.db_and_bare_name(name)?;
        let table_id = meta.id.to_string();
        // The marker is keyed by the ts the column was **created** with, so a
        // column of the same name that is created again later (a new record, a
        // new id) is not hidden by it.
        let prefix = format!("tbl|col|{db_str}|{table_id}|{column}|");
        let newest = self.with_view(|store| {
            let mut newest: Option<(u64, Vec<u8>)> = None;
            for (k, v) in store.scan_prefix(prefix.as_bytes())? {
                let text = String::from_utf8_lossy(&k).to_string();
                let Some(ts) = text.rsplit('|').next().and_then(|t| t.parse::<u64>().ok()) else {
                    continue;
                };
                if newest.as_ref().is_none_or(|(seen, _)| ts >= *seen) {
                    newest = Some((ts, v));
                }
            }
            Ok(newest)
        })?;
        let Some((create_ts, def_json)) = newest else {
            return Err(Error::Catalog(format!("column '{column}' does not exist")));
        };
        let keep = String::from_utf8_lossy(&def_json).to_string();
        let sentinel = Some(DDL_TS_SENTINEL.to_string().into_bytes());
        let mut batch: Vec<BatchItem> = vec![(
            format!("drop|tbl_col|{db_str}/{table_id}/{column}/{create_ts}").into_bytes(),
            sentinel.clone(),
        )];
        // The blocks come from the caller: the catalog keeps no record of them
        // until a checkpoint publishes the segment layer (`read_segments`), and
        // the reference enumerates them from the catalog it maintains eagerly.
        // The executor's block files are the authority here.
        for (seg, blk) in blocks {
            batch.push((
                format!("drop|blk_col|{db_str}/{table_id}/{seg}/{blk}/{keep}").into_bytes(),
                sentinel.clone(),
            ));
        }
        // The value is the commit ts; `restamp` fills it in when the DDL
        // commit takes its timestamp (`KeyEncode::DropTableColumnKey` carries
        // the ts in the value, the key names the object's create ts).
        self.stage(&batch)?;
        Ok(idx)
    }

    /// Every schema change of `table` with the column ids that were live at
    /// it: `(commit ts, ids in schema order)`, ascending.
    ///
    /// Read from the catalog itself (the versioned column records and the
    /// drop markers), so it also covers the changes a checkpoint already
    /// published, whose frames the log no longer has. A replayed row uses it to
    /// learn which ids its cells belong to.
    /// The column ids that were live at `ts`, in schema order.
    ///
    /// The checkpoint writes blocks with the schema of its own commit ts (the
    /// reference reads `GetColumnDefs` there), so a column added later must not
    /// take part in that write.
    pub fn schema_ids_at(&self, table: &str, ts: u64) -> Result<Vec<u64>> {
        let timeline = self.column_timeline(table)?;
        if let Some((_, ids)) = timeline
            .iter()
            .rev()
            .find(|(change_ts, _)| *change_ts <= ts)
        {
            return Ok(ids.clone());
        }
        Ok(self
            .get_table_by_name(table)?
            .map(|meta| {
                let mut ids = meta.ids;
                ids.sort_unstable();
                ids
            })
            .unwrap_or_default())
    }

    /// The table's schema as of `ts`, complete enough to write a block.
    ///
    /// `schema_ids_at` answers "which ids", which is all a *reader* of the
    /// buffer needs. A block writer also needs each column's declared type,
    /// layout and default, and it must not take them from the **current**
    /// table: a column dropped since `ts` is gone from there, and a column
    /// added since `ts` has no cells in these rows. Rebuilding the `TableMeta`
    /// from the record that was live at `ts` is what this returns.
    ///
    /// `None` when the table does not exist (no `catalog|tbl|` record), which
    /// is distinct from "exists with no columns".
    pub fn schema_at(&self, table: &str, ts: u64) -> Result<Option<TableMeta>> {
        let (db_id, bare) = self.db_and_bare_name(table)?;
        let Ok(db_id_num) = db_id.parse::<u64>() else {
            return Ok(None);
        };
        let resolved = self.with_view(|store| {
            let Some((table_id, _)) =
                crate::layout::table_record(store, &db_id.to_string(), &bare)?
            else {
                return Ok(None);
            };
            let columns = crate::layout::schema_at(store, db_id_num, table_id, ts)?;
            Ok(Some((table_id, columns)))
        })?;
        let Some((table_id, columns)) = resolved else {
            return Ok(None);
        };
        if columns.is_empty() {
            // The table existed but no column record is at or before `ts`:
            // report it as "not yet", not as a schema-less table.
            return Ok(None);
        }
        let layout = crate::layout::TableLayout {
            db_name: String::new(),
            db_id: db_id_num,
            table_name: bare,
            table_id,
            columns,
            next_column_id: 0,
        };
        Ok(Some(crate::layout::table_meta_of(&layout)))
    }

    pub fn column_timeline(&self, table: &str) -> Result<Vec<(u64, Vec<u64>)>> {
        let (db_id, bare) = self.db_and_bare_name(table)?;
        let Ok(db_id) = db_id.parse::<u64>() else {
            return Ok(Vec::new());
        };
        self.with_view(|store| {
            let Some((table_id, _)) =
                crate::layout::table_record(store, &db_id.to_string(), &bare)?
            else {
                return Ok(Vec::new());
            };
            crate::layout::column_timeline(store, db_id, table_id)
        })
    }

    /// The table with `id`, or `None` when no table has it.
    ///
    /// **Ambiguous by construction**: table ids are per database - the first
    /// table of `default_db` and the first table of `db2` both get `0` - so an
    /// id alone cannot name a table once more than one database has one. This
    /// returns the table when exactly one matches and an error when several do,
    /// rather than silently answering with the first. A caller that knows the
    /// database should use [`Self::get_table_by_name`] with a qualified name.
    pub fn get_table(&self, id: u64) -> Result<Option<TableMeta>> {
        let mut matches = self.tables()?.into_iter().filter(|t| t.id == id);
        let first = matches.next();
        match (first, matches.next()) {
            (None, _) => Ok(None),
            (Some(table), None) => Ok(Some(table)),
            (Some(table), Some(other)) => Err(Error::Catalog(format!(
                "table id {id} is ambiguous: '{}' and '{}' (ids are per database)",
                table.name, other.name
            ))),
        }
    }

    /// The tables of one database (a `DROP DATABASE` only needs those).
    pub fn tables_of_database(&self, db: &str) -> Result<Vec<TableMeta>> {
        let tables = self.with_view(|store| crate::layout::read_tables_of_db(store, db))?;
        Ok(tables.iter().map(crate::layout::table_meta_of).collect())
    }

    /// Runs `f` on the cached `TableMeta` for `name` without cloning the
    /// whole metadata struct (column lists, types, indexes).
    fn captures_ddl(&self) -> bool {
        THREAD_DDL_DEPTH.with(|d| d.get() > 0)
    }

    pub fn with_cached_table<R>(
        &self,
        name: &str,
        f: impl FnOnce(&TableMeta) -> R,
    ) -> Result<Option<R>> {
        if self.captures_ddl() {
            return Ok(self.get_table_by_name_uncached(name)?.as_ref().map(f));
        }
        let epoch = self.ddl_epoch.load(std::sync::atomic::Ordering::SeqCst);
        if let Some(meta) = self.table_cache.lock().unwrap().get(name) {
            return Ok(Some(f(meta)));
        }
        let found = self.get_table_by_name_uncached(name)?;
        let out = found.as_ref().map(f);
        if let Some(meta) = found {
            let mut cache = self.table_cache.lock().unwrap();
            if self.ddl_epoch.load(std::sync::atomic::Ordering::SeqCst) == epoch {
                cache.insert(name.to_string(), meta);
            }
        }
        Ok(out)
    }

    pub fn get_table_by_name(&self, name: &str) -> Result<Option<TableMeta>> {
        // Inside a capture the read is answered through an overlay of the
        // transaction's own uncommitted DDL, so a cached record would answer
        // from before that DDL. Captures are DDL-only and short, so they simply
        // bypass the cache.
        if self.captures_ddl() {
            return self.get_table_by_name_uncached(name);
        }
        let epoch = self.ddl_epoch.load(std::sync::atomic::Ordering::SeqCst);
        if let Some(meta) = self.table_cache.lock().unwrap().get(name) {
            return Ok(Some(meta.clone()));
        }
        let found = self.get_table_by_name_uncached(name)?;
        if let Some(meta) = &found {
            // Publish only a record read inside one invalidation epoch. The
            // comparison and the insert hold the cache lock, which
            // `invalidate_tables` also takes to bump the epoch, so a clear
            // cannot slip between them.
            let mut cache = self.table_cache.lock().unwrap();
            if self.ddl_epoch.load(std::sync::atomic::Ordering::SeqCst) == epoch {
                cache.insert(name.to_string(), meta.clone());
            }
        }
        Ok(found)
    }

    fn get_table_by_name_uncached(&self, name: &str) -> Result<Option<TableMeta>> {
        // A qualified name resolves by its own record; only a bare one has
        // to search every database (the session qualifies names before they
        // get here, so this is the rare path).
        if let Some((db, table)) = name.split_once('.') {
            let found = self.with_view(|store| crate::layout::read_table(store, db, table))?;
            return Ok(found.as_ref().map(crate::layout::table_meta_of));
        }
        // A bare name is looked up in `default_db` first: that is the
        // database every unqualified statement resolves against, and the
        // point read is a couple of keys. Reading every table and filtering
        // - which is what this did - made a `DROP TABLE` of a bare name cost
        // O(tables) per statement (0.22 ms against the reference's 0.07 on
        // a 1000-table directory). Only a name that is not in `default_db`
        // pays for the scan, and there the database list bounds it.
        if let Some(found) =
            self.with_view(|store| crate::layout::read_table(store, "default_db", name))?
        {
            return Ok(Some(crate::layout::table_meta_of(&found)));
        }
        // Not in the default database: try the others by name, still as a
        // point read each. Listing every table and filtering turned a miss
        // into a full catalog scan, which `DROP TABLE IF EXISTS <missing>`
        // paid on every call.
        for db in self.database_records()? {
            if db == "default_db" {
                continue;
            }
            if let Some(found) =
                self.with_view(|store| crate::layout::read_table(store, &db, name))?
            {
                return Ok(Some(crate::layout::table_meta_of(&found)));
            }
        }
        Ok(None)
    }

    pub fn list_tables(&self) -> Result<Vec<TableMeta>> {
        self.tables()
    }

    /// Drops a table by name. Returns `true` if it existed.
    ///
    /// A **marker**, like the reference's `NewTxn::PrepareCommitDropTable`: the
    /// records it deprecates (columns, segment layer, index records) stay until
    /// `Cleanup` walks them, and the name stops resolving because
    /// `get_table_by_name` refuses a record with a marker.
    pub fn drop_table(&self, name: &str) -> Result<bool> {
        let meta = self.get_table_by_name(name)?;
        self.drop_table_meta(name, meta.as_ref())
    }

    /// [`Self::drop_table`] with the record the caller already resolved.
    ///
    /// Inside a capture every `get_table_by_name` re-reads the store (the cache
    /// is bypassed so the statement's own uncommitted DDL is visible), so the
    /// caller's lookup is worth handing over instead of repeating.
    pub fn drop_table_meta(&self, name: &str, meta: Option<&TableMeta>) -> Result<bool> {
        let _ddl = self.begin_ddl();
        // A name that already has a marker is gone: `DROP TABLE` reports it
        // as absent, exactly as `CatalogMeta::GetTableMeta` does.
        if meta.is_none() && self.get_table_by_name(name)?.is_none() {
            return Ok(false);
        }
        let (db_id, bare) = self.db_and_bare_name(name)?;
        let Some((table_id, create_ts)) =
            crate::layout::table_record(self.store.as_ref(), &db_id, &bare)?
        else {
            return Ok(false);
        };
        let key = crate::layout::dropped_table_key(&db_id, &bare, create_ts, &table_id.to_string());
        self.stage(&[(key.into_bytes(), Some(Self::drop_marker_value()))])?;
        Ok(true)
    }

    /// Renames a table, keeping its id and metadata.
    pub fn rename_table(&self, old: &str, new: &str) -> Result<()> {
        let _ddl = self.begin_ddl();
        if self.get_table_by_name(new)?.is_some() {
            return Err(Error::Catalog(format!("table '{new}' already exists")));
        }
        let mut meta = self
            .get_table_by_name(old)?
            .ok_or_else(|| Error::Catalog(format!("table '{old}' does not exist")))?;
        meta.name = new.to_string();
        // `PrepareCommitRenameTable` writes two records and nothing else:
        //   drop|tbl_name|{db}/{old}/{create_ts}/{table_id} = <commit ts>
        //   catalog|tbl|{db}|{new}|{commit_ts}            = {table_id}
        // The table keeps its id, so the column, segment, block and index
        // records - all keyed by it - are untouched: no restamp, no
        // renumbering, no copy. The old name stops resolving through the
        // marker (`DBMeta::GetTableID` checks it next to `drop|tbl|`).
        let (db_str, bare_old) = self.db_and_bare_name(old)?;
        let bare_new = new.rsplit('.').next().unwrap_or(new);
        if bare_old == bare_new {
            return Ok(());
        }
        let prefix = format!(
            "{}{bare_old}|",
            storage::catalog_format::catalog_db_table_prefix(&db_str)
        );
        let create_ts = self.with_view(|store| {
            let mut newest = 0u64;
            for (k, _) in store.scan_prefix(prefix.as_bytes())? {
                let text = String::from_utf8_lossy(&k).to_string();
                if let Some(ts) = text.rsplit('|').next().and_then(|t| t.parse::<u64>().ok()) {
                    newest = newest.max(ts);
                }
            }
            Ok(newest)
        })?;
        let sentinel = Some(DDL_TS_SENTINEL.to_string().into_bytes());
        self.stage(&[
            (
                crate::layout::renamed_table_key(
                    &db_str,
                    &bare_old,
                    create_ts,
                    &meta.id.to_string(),
                )
                .into_bytes(),
                sentinel,
            ),
            (
                format!(
                    "{}{bare_new}|{DDL_TS_SENTINEL}",
                    storage::catalog_format::catalog_db_table_prefix(&db_str)
                )
                .into_bytes(),
                Some(meta.id.to_string().into_bytes()),
            ),
        ])?;
        Ok(())
    }

    /// Registers a database name. `if_not_exists` tolerates an existing name.
    pub fn create_database(&self, name: &str, if_not_exists: bool) -> Result<()> {
        let _ddl = self.begin_ddl();
        // `NewTxn::CreateDatabase` writes one record, one tag and the id
        // counter. A name that already has a record - a live one, a dropped
        // one the `drop|db|…` marker still holds, or the implied
        // `default_db` - keeps the full rewrite below, whose sweep is what
        // reconciles the leftovers. Anything else is the common case, and
        // the rewrite rebuilt every table and index record for nothing:
        // 1000 databases cost 43 ms per call, 10,000 over twenty minutes.
        if name != "default_db" && !self.has_database_record(name)? {
            let id = self.next_id_from_records()?;
            self.stage(&[
                (
                    storage::catalog_format::NEXT_DATABASE_ID
                        .as_bytes()
                        .to_vec(),
                    Some(id.to_string().into_bytes()),
                ),
                (
                    storage::catalog_format::catalog_db_key(name, crate::DDL_TS_SENTINEL)
                        .into_bytes(),
                    Some(id.to_string().into_bytes()),
                ),
                (
                    storage::catalog_format::catalog_db_tag_key(&id.to_string(), "next_table_id")
                        .into_bytes(),
                    Some(b"0".to_vec()),
                ),
            ])?;
            return Ok(());
        }
        let mut dbs = self.databases()?;
        if self.database_records()?.iter().any(|d| d == name) {
            return if if_not_exists {
                Ok(())
            } else {
                Err(Error::Catalog(format!("database '{name}' already exists")))
            };
        }
        // `databases()` already lists `default_db` (the reference
        // implies it), so pushing it again would write the database twice
        // and hand it two ids: the layout would then emit
        // `db|1|next_table_id` *and* `db|2|next_table_id`.
        if !dbs.iter().any(|d| d == name) {
            // `NewTxn::CreateDatabase` applies `IncrLatestID(next_database_id)`
            // and writes the counter in the same transaction.
            let id = self.next_id_from_records()?;
            self.stage(&[(
                storage::catalog_format::NEXT_DATABASE_ID
                    .as_bytes()
                    .to_vec(),
                Some(id.to_string().into_bytes()),
            )])?;
            dbs.push(name.to_string());
        }
        self.rewrite_catalog(&dbs, &self.tables()?, &self.indexes()?)?;
        Ok(())
    }

    /// Stages one write into the open capture, or applies it at once when there
    /// is none (a checkpoint or an import path without a DDL transaction).
    ///
    /// The write joins the capture's **view** as well: a statement that writes
    /// a counter and then reads it back (a `CREATE DATABASE` bumping
    /// `next_database_id` before its layout rewrite) must see its own write,
    /// not the value the store had when the statement started.
    pub(crate) fn stage(&self, items: &[BatchItem]) -> Result<()> {
        let mut slot = self.capture.write().unwrap();
        match slot.as_mut() {
            Some(capture) => {
                for (key, value) in items {
                    capture.view.insert(key.clone(), value.clone());
                }
                capture.batch.extend(items.iter().cloned());
                Ok(())
            }
            None => self.store.atomic_batch(items),
        }
    }

    /// The value a `drop|…` marker carries: the commit ts of the transaction
    /// that deprecated the object.
    fn drop_marker_value() -> Vec<u8> {
        DDL_TS_SENTINEL.to_string().into_bytes()
    }

    /// `(db_id, bare table name)` for a qualified table name.
    fn db_and_bare_name(&self, table: &str) -> Result<(String, String)> {
        let (db_name, bare) = match table.split_once('.') {
            Some((db, bare)) => (db.to_string(), bare.to_string()),
            None => (
                self.databases()?
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "default_db".into()),
                table.to_string(),
            ),
        };
        let db_id = self.database_id_of_name(&db_name)?.unwrap_or(1).to_string();
        Ok((db_id, bare))
    }

    /// Writes the two system tags a C++-written directory always carries
    /// (`NewCatalog::Init`): the catalog version and the database counter.
    ///
    /// The version is **upgraded** in place when it differs, not only written
    /// when absent: the reference compares it with its own build version at
    /// startup and runs its JSON-index conversion for anything older
    /// (`Storage::ConvertJsonIndexFormat`), which aborts on a port-written
    /// catalog. A directory this build opened must therefore carry its version
    /// even when the open runs no DDL and no checkpoint - leaving an older value
    /// behind would make the reference fail to start on it. The database
    /// counter, unlike the version, is only initialised when absent: it is
    /// real state, not a format stamp.
    pub fn init_key_space(&self) -> Result<()> {
        use storage::catalog_format::{CATALOG_VERSION, META_VERSION, NEXT_DATABASE_ID};
        if self.store.get(META_VERSION.as_bytes())?.as_deref() != Some(CATALOG_VERSION.as_bytes()) {
            self.store
                .put(META_VERSION.as_bytes(), CATALOG_VERSION.as_bytes())?;
        }
        if self.store.get(NEXT_DATABASE_ID.as_bytes())?.is_none() {
            self.store.put(NEXT_DATABASE_ID.as_bytes(), b"0")?;
        }
        self.store.flush()?;
        Ok(())
    }

    /// The id `CREATE DATABASE` hands out next: the stored counter + 1
    /// (`IncrLatestID(db_id_str, NEXT_DATABASE_ID)`).
    pub fn next_database_id(&self) -> Result<u64> {
        Ok(self
            .store
            .get(NEXT_DATABASE_ID_KEY)?
            .and_then(|v| String::from_utf8_lossy(&v).parse::<u64>().ok())
            .unwrap_or(0)
            + 1)
    }

    /// The same for the C++ key space: `IncrLatestID(NEXT_DATABASE_ID)`, which
    /// is the stored counter + 1 (`NewTxn::CreateDatabase`).
    ///
    /// The counter is the authority (`NewCatalog::Init` writes it on the first
    /// open). A directory that predates it - one this port wrote before the
    /// counter existed - starts from the highest recorded id instead.
    fn next_id_from_records(&self) -> Result<u64> {
        let counter = match self
            .store
            .get(NEXT_DATABASE_ID_KEY)?
            .and_then(|v| String::from_utf8_lossy(&v).parse::<u64>().ok())
        {
            Some(counter) => counter,
            // No counter (a directory this port wrote before it existed, or a
            // catalog driven without `init_key_space`): the ids in use are
            // the recorded ones plus the id `default_db` is implied to have -
            // it is the first database, and `db_id_of` numbers it by position.
            None => self
                .store
                .scan_prefix(b"catalog|db|")?
                .into_iter()
                .filter_map(|(_, v)| String::from_utf8_lossy(&v).parse::<u64>().ok())
                .max()
                .unwrap_or(0)
                .max(self.databases()?.len() as u64),
        };
        Ok(counter + 1)
    }

    /// Every recorded database with its id, in name order.
    pub fn database_ids(&self) -> Result<Vec<(String, u64)>> {
        let mut out = Vec::new();
        for (k, v) in self.store.scan_prefix(b"db:")? {
            let name = String::from_utf8_lossy(&k[3..]).to_string();
            let id = String::from_utf8_lossy(&v).parse::<u64>().unwrap_or(0);
            out.push((name, id));
        }
        Ok(out)
    }

    /// The id of `name`; `None` when the database has no record.
    pub fn database_id_of_name(&self, name: &str) -> Result<Option<u64>> {
        // The C++ key space keeps the id in the record's value, and that is
        // what names the `db_{id}` directory - including for a database
        // that was dropped and created again (the dropped record is still
        // there, so the newest one is the live id).
        if THREAD_DDL_DEPTH.with(|d| d.get() == 0) {
            if let Some(&id) = self.db_ids.lock().unwrap().get(name) {
                return Ok(Some(id));
            }
            let epoch = self.ddl_epoch.load(std::sync::atomic::Ordering::SeqCst);
            let found = crate::layout::db_record(self.store.as_ref(), name)?.map(|(id, _)| id);
            if let Some(id) = found {
                let mut cache = self.db_ids.lock().unwrap();
                if self.ddl_epoch.load(std::sync::atomic::Ordering::SeqCst) == epoch {
                    cache.insert(name.to_string(), id);
                }
            }
            return Ok(found);
        }
        Ok(crate::layout::db_record(self.store.as_ref(), name)?.map(|(id, _)| id))
    }

    /// Resolves `(db_id, table_id, table_create_ts)` for `table` in
    /// using `table_records` / `db_ids` caches when
    /// outside a `DdlGuard` capture.
    pub fn table_record_cached(&self, table: &str) -> Result<Option<(u64, u64, u64)>> {
        let in_ddl = THREAD_DDL_DEPTH.with(|d| d.get() > 0);
        if !in_ddl {
            if let Some(&rec) = self.table_records.lock().unwrap().get(table) {
                return Ok(Some(rec));
            }
        }
        let epoch = self.ddl_epoch.load(std::sync::atomic::Ordering::SeqCst);
        let (db_name, bare) = match table.split_once('.') {
            Some((db, bare)) => (db, bare),
            None => ("default_db", table),
        };
        let Some(db_id) = self.database_id_of_name(db_name)? else {
            return Ok(None);
        };
        let db_id_str = db_id.to_string();
        let Some((table_id, ts)) =
            crate::layout::table_record(self.store.as_ref(), &db_id_str, bare)?
        else {
            return Ok(None);
        };
        let rec = (db_id, table_id, ts);
        if !in_ddl {
            let mut cache = self.table_records.lock().unwrap();
            if self.ddl_epoch.load(std::sync::atomic::Ordering::SeqCst) == epoch {
                cache.insert(table.to_string(), rec);
            }
        }
        Ok(Some(rec))
    }

    /// Whether `name` is **recorded** as a database, as opposed to being
    /// implied by the C++ reader.
    ///
    /// `default_db` is created by the reference's startup transaction
    /// (`Storage::CreateDefaultDB`), so an empty directory has no record for
    /// it: startup has to write one, and `CREATE DATABASE` must not treat it as
    /// already existing.
    pub fn has_database_record(&self, name: &str) -> Result<bool> {
        // A record a `drop|db|…` marker deprecated is not a database:
        // `CatalogMeta::GetDBMeta` reports the name as gone and only
        // `Cleanup` takes the record away.
        let Some((id, ts)) = crate::layout::db_record(self.store.as_ref(), name)? else {
            return Ok(false);
        };
        let marker = crate::layout::dropped_db_key(name, ts, &id.to_string());
        Ok(self.store.get(marker.as_bytes())?.is_none())
    }

    /// The **name** recorded for `db_id`, live or dropped.
    ///
    /// `list_databases()` filters out a database a `drop|db|…` marker
    /// deprecated, so it cannot answer this once the database itself is gone -
    /// which is exactly when a dropped table's files are reclaimed. This walks
    /// the `catalog|db|{name}|…` records instead and compares their values,
    /// so a dropped `tenant` still resolves to `"tenant"`.
    pub fn database_name_of_id(&self, db_id: u64) -> Result<Option<String>> {
        let wanted = db_id.to_string();
        for (k, v) in self.store.scan_prefix(b"catalog|db|")? {
            let key = String::from_utf8_lossy(&k).to_string();
            let Some(name) = key.split('|').nth(2) else {
                continue;
            };
            if String::from_utf8_lossy(&v).trim() == wanted {
                return Ok(Some(name.to_string()));
            }
        }
        // `default_db` has no record until the startup transaction writes one,
        // and its id is 0.
        if db_id == 0 {
            return Ok(Some("default_db".to_string()));
        }
        Ok(None)
    }

    /// Removes a database registration. `if_exists` tolerates a missing name.
    ///
    /// Like [`Self::drop_table`] this is a marker in the C++ key space:
    /// `NewTxn::PrepareCommitDropDB` writes
    /// `drop|db|{name}/{create_ts}/{db_id}` and `CatalogMeta::GetDBMeta` reports
    /// the name as gone. The database's tables are **not** touched here — the
    /// reference's cleanup walks them (`NewCatalog::CleanDB`) and removes the
    /// records and files.
    pub fn drop_database(&self, name: &str, if_exists: bool) -> Result<bool> {
        let _ddl = self.begin_ddl();
        if !self.has_database_record(name)? {
            return if if_exists {
                Ok(false)
            } else {
                Err(Error::Catalog(format!("database '{name}' does not exist")))
            };
        }
        let Some((db_id, create_ts)) = crate::layout::db_record(self.store.as_ref(), name)? else {
            return Ok(false);
        };
        let key = crate::layout::dropped_db_key(name, create_ts, &db_id.to_string());
        self.stage(&[(key.into_bytes(), Some(Self::drop_marker_value()))])?;
        Ok(true)
    }

    /// Names of all registered databases, plus the built-in `default_db`.
    pub fn list_databases(&self) -> Result<Vec<String>> {
        self.databases()
    }

    /// Creates an index on `table(column)`; returns its metadata.
    pub fn create_index(&self, name: &str, table: &str, column: &str) -> Result<IndexMeta> {
        self.create_index_typed(name, table, column, "", &[])
    }

    /// Creates an index, recording the `USING <kind>` type and `WITH (…)`
    /// options so the C++ catalog can be written faithfully.
    pub fn create_index_typed(
        &self,
        name: &str,
        table: &str,
        column: &str,
        index_type: &str,
        options: &[(String, String)],
    ) -> Result<IndexMeta> {
        let _ddl = self.begin_index_ddl(table);
        // Per-table index ids start at 1 and are never reused. The counter is
        // the authority in both modes: deriving the id from the **live** indexes
        // hands a dropped index's id to the new one, which then inherits its
        // records and its `drop|idx|` marker.
        let id = self.next_index_id(table)?;
        self.create_index_typed_with_id(name, table, column, index_type, options, id)
    }

    /// `TableMeta::GetNextColumnID`: the table's `next_column_id` tag.
    ///
    /// A counter, not a count of the live columns: `DROP COLUMN c; ADD COLUMN c`
    /// must not hand the new column the dropped one's id, or it inherits that
    /// column's `{id}.col` files. The tag only moves forward, so the larger of
    /// it and the live ids wins (`+1` covers a directory written before the tag
    /// existed).
    fn next_column_id_of(&self, db_id: u64, table_id: u64, live: &[u64]) -> Result<u64> {
        let tag = storage::catalog_format::catalog_table_tag_key(
            &db_id.to_string(),
            &table_id.to_string(),
            "next_column_id",
        );
        let previous = self
            .with_view(|store| store.get(tag.as_bytes()))?
            .and_then(|v| String::from_utf8_lossy(&v).parse::<u64>().ok())
            .unwrap_or(0);
        Ok(previous.max(live.iter().copied().max().map_or(0, |v| v + 1)))
    }

    /// `TableMeta::GetNextIndexID`: the table's `next_index_id` tag, incremented
    /// and stored, and the new value is the id the index gets.
    ///
    /// The counter is what keeps the ids monotonic: `DROP INDEX` only writes a
    /// marker and leaves the index's records in place, so deriving the next id
    /// from the *live* indexes would hand the dropped index's id to the new one -
    /// which then inherits the old record's key, and with it the drop marker.
    fn next_index_id(&self, table: &str) -> Result<u64> {
        let (db_id, bare) = self.db_and_bare_name(table)?;
        let live_max = |cat: &Self| -> u64 {
            let short = table.split('.').next_back().unwrap_or(table);
            cat.list_indexes_for_table(table)
                .unwrap_or_default()
                .iter()
                .filter(|i| i.table == table || i.table == short)
                .map(|i| i.id)
                .max()
                .unwrap_or(0)
        };
        let table_id = if let Some(&(_, tid, _)) = self.table_records.lock().unwrap().get(table) {
            Some(tid)
        } else {
            crate::layout::table_record(self.store.as_ref(), &db_id, &bare)?.map(|(tid, _)| tid)
        };
        let Some(table_id) = table_id else {
            // No C++ table record yet (a native-only catalog before its first
            // layout rewrite): there is no counter to read, so the live ids are
            // the only history. They are correct here because nothing has been
            // dropped yet in such a catalog.
            return Ok(live_max(self) + 1);
        };
        let tag = storage::catalog_format::catalog_table_tag_key(
            &db_id,
            &table_id.to_string(),
            "next_index_id",
        );
        let id = {
            let mut ids = self.next_index_ids.lock().unwrap();
            if let Some(cached) = ids.get_mut(&(db_id.clone(), table_id)) {
                *cached += 1;
                *cached
            } else {
                let (previous, live_max) = self.with_view(|store| {
                    let prev = store
                        .get(tag.as_bytes())?
                        .and_then(|v| String::from_utf8_lossy(&v).parse::<u64>().ok())
                        .unwrap_or(0);
                    let live =
                        crate::layout::read_table_indexes(store, &db_id, &table_id.to_string())?
                            .iter()
                            .filter_map(|d| d.index_id)
                            .max()
                            .unwrap_or(0);
                    Ok((prev, live))
                })?;
                // The counter is the authority, but a catalog that has records and no
                // tag yet (one written before the tag existed) still has to start past
                // the live ids.
                let next_id = previous.max(live_max) + 1;
                ids.insert((db_id, table_id), next_id);
                next_id
            }
        };
        // The layout rewrite below re-reads this tag and keeps the larger value,
        // so staging it is what makes the counter survive the rewrite.
        self.stage(&[(tag.into_bytes(), Some(id.to_string().into_bytes()))])?;
        Ok(id)
    }

    /// Creates an index under a **given** id.
    ///
    /// Importing a reference-written catalog has to keep the reference's ids:
    /// the id names the index's directory (`idx_{id}/seg_0/`) and its records
    /// (`idx|{db}|{tbl}|{id}|index_base`), so an imported index that got a
    /// different id would have its chunk mirror read as another index's.
    pub fn create_index_typed_with_id(
        &self,
        name: &str,
        table: &str,
        column: &str,
        index_type: &str,
        options: &[(String, String)],
        id: u64,
    ) -> Result<IndexMeta> {
        let meta = IndexMeta {
            name: name.to_string(),
            table: table.to_string(),
            column: column.to_string(),
            index_type: index_type.to_ascii_uppercase(),
            options: options.to_vec(),
            id,
        };
        // `NewTxn::CreateIndex` writes the index's own records and nothing
        // else: `catalog|idx|{db}|{table_id}|{name}|{commit_ts}` = the id
        // and `idx|{db}|{table_id}|{id}|index_base` = the reference's
        // `IndexBase` JSON. A whole-catalog rewrite restamped every table,
        // column and segment record with this DDL's ts (measured: the
        // column records moved from their create ts to the index's) and
        // swept records the layout does not emit.
        // A **bare** table name means `default_db.<name>`, not `<name>.<name>`:
        // the database part must come from resolving the record, the same way
        // `table_record_cached` does. Reading it off the string made
        // `create_index("i", "t", …)` look for a database called `t`.
        let bare = table.rsplit('.').next().unwrap_or(table);
        let db_name = match table.split_once('.') {
            Some((db, _)) => db,
            None => "default_db",
        };
        let fast_cached = self.fast_index_def(table, bare, &meta);
        let (db_str, table_id, mut batch, fast_def) = if let Some((db_str, table_id, def)) =
            fast_cached
        {
            (db_str, table_id, Vec::new(), Some(def))
        } else {
            let (db_str, table_id, def) = self.resolved_index_def(table, bare, db_name, &meta)?;
            (db_str, table_id, Vec::new(), def)
        };
        if meta.column.is_empty() {
            // An expression index has no `IndexBase`; the reference keeps
            // it in a table tag (see `write_layout_batch`).
            self.push_name_only_index(&db_str, &table_id, name, &mut batch)?;
        } else {
            let def = fast_def
                .ok_or_else(|| Error::Catalog(format!("index '{name}' has no C++ record")))?;
            Self::push_index_def_records(&mut batch, &db_str, &table_id, name, id, &def);
        }
        self.stage(&batch)?;
        Ok(meta)
    }

    fn fast_index_def(
        &self,
        table: &str,
        bare: &str,
        meta: &IndexMeta,
    ) -> Option<(String, String, value_format::IndexDefValue)> {
        let has_pending_table_writes = self.capture.read().unwrap().as_ref().is_some_and(|c| {
            c.view
                .keys()
                .any(|k| k.starts_with(b"catalog|tbl|") || k.starts_with(b"catalog|tbl_col|"))
        });
        if has_pending_table_writes || meta.column.is_empty() {
            return None;
        }
        let rec = self.table_records.lock().unwrap().get(table).copied();
        let col_type = self.table_cache.lock().unwrap().get(table).and_then(|tm| {
            tm.columns
                .iter()
                .position(|c| c == &meta.column)
                .and_then(|i| tm.types.get(i).cloned())
        });
        rec.and_then(|(db_id_num, table_id_num, _)| {
            crate::layout::index_def_for_cached(meta, bare, col_type.as_deref())
                .map(|def| (db_id_num.to_string(), table_id_num.to_string(), def))
        })
    }

    fn resolved_index_def(
        &self,
        table: &str,
        bare: &str,
        db_name: &str,
        meta: &IndexMeta,
    ) -> Result<(String, String, Option<value_format::IndexDefValue>)> {
        let (db_str, _) = self.db_and_bare_name(table)?;
        let needs_columns = !meta.column.is_empty()
            && !matches!(
                meta.index_type.as_str(),
                "HNSW" | "SPANN" | "FULLTEXT" | "BMP" | "SMVE" | "PLAID" | "EMVB" | "DISKANN"
            );
        let layout = if needs_columns {
            // `FUNC_COLUMN` names the base column a functional index
            // reads. Without one the target is the **expression**
            // (`substring(c2, 0, 5)`), which is not a column name:
            // filtering the read by it returned a table with no
            // columns, and `index_def_for` then had no base column to
            // resolve and answered "no C++ record" - a plain
            // `CREATE INDEX` failing. Not every expression carries the
            // option (`functional_parts` only recognises a
            // single-argument call, so `sqrt(c1)` is described and
            // `substring(c2, 0, 5)` is not), so the fallback is the
            // whole column list rather than the expression.
            let target_col = meta
                .options
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("FUNC_COLUMN"))
                .map(|(_, v)| v.as_str());
            let read = |col: Option<&str>| match col {
                Some(col) => {
                    crate::layout::read_table_for_column(self.store.as_ref(), db_name, bare, col)
                }
                None => crate::layout::read_table(self.store.as_ref(), db_name, bare),
            };
            read(target_col)?
        } else {
            crate::layout::read_table_header_only(self.store.as_ref(), db_name, bare)?
        };
        let Some(layout) = layout else {
            return Err(Error::Catalog(format!("table '{table}' does not exist")));
        };
        let table_id = layout.table_id.to_string();
        let def = if meta.column.is_empty() {
            None
        } else {
            Some(crate::layout::index_def_for(meta, &layout).ok_or_else(|| {
                Error::Catalog(format!("index '{}' has no C++ record", meta.name))
            })?)
        };
        Ok((db_str, table_id, def))
    }

    fn push_name_only_index(
        &self,
        db_str: &str,
        table_id: &str,
        name: &str,
        batch: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
    ) -> Result<()> {
        let tag = storage::catalog_format::catalog_table_tag_key(
            db_str,
            table_id,
            "rust_name_only_indexes",
        );
        let mut names: Vec<String> = self
            .with_view(|store| store.get(tag.as_bytes()))?
            .map(|v| {
                String::from_utf8_lossy(&v)
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        names.push(name.to_string());
        batch.push((tag.into_bytes(), Some(names.join(",").into_bytes())));
        Ok(())
    }
    fn push_index_def_records(
        batch: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
        db_str: &str,
        table_id: &str,
        name: &str,
        id: u64,
        def: &value_format::IndexDefValue,
    ) {
        batch.push((
            storage::catalog_format::catalog_index_key(db_str, table_id, name, DDL_TS_SENTINEL)
                .into_bytes(),
            Some(id.to_string().into_bytes()),
        ));
        batch.push((
            storage::catalog_format::catalog_index_tag_key(
                db_str,
                table_id,
                &id.to_string(),
                "index_base",
            )
            .into_bytes(),
            Some(value_format::index_def_bytes(def)),
        ));
    }

    pub fn list_indexes(&self) -> Result<Vec<IndexMeta>> {
        self.indexes()
    }

    /// Returns the column name if an index named `name` already exists on `table`.
    pub fn find_index_for_table(&self, table: &str, name: &str) -> Result<Option<String>> {
        let cached_ids = self.table_record_cached(table)?;
        self.with_view(|store| {
            let (db_id, table_id) = match cached_ids {
                Some((db_id, table_id, _)) => (db_id.to_string(), table_id.to_string()),
                None => {
                    let db_name = table.split('.').next().unwrap_or(table);
                    let bare = table.rsplit('.').next().unwrap_or(table);
                    let Some(t) = crate::layout::read_table_header_only(store, db_name, bare)?
                    else {
                        return Ok(None);
                    };
                    (t.db_id.to_string(), t.table_id.to_string())
                }
            };
            if let Some((index_id, ts)) =
                crate::layout::index_record(store, &db_id, &table_id, name)?
            {
                let dropped = crate::layout::dropped_index_key(
                    &db_id,
                    &table_id,
                    name,
                    ts,
                    &index_id.to_string(),
                );
                if store.get(dropped.as_bytes())?.is_none() {
                    let tag = storage::catalog_format::catalog_index_tag_key(
                        &db_id,
                        &table_id,
                        &index_id.to_string(),
                        "index_base",
                    );
                    if let Some(bytes) = store.get(tag.as_bytes())? {
                        if let Some(def) = value_format::index_def_from_bytes(&bytes) {
                            return Ok(Some(
                                def.base.column_names.into_iter().next().unwrap_or_default(),
                            ));
                        }
                    }
                    return Ok(Some(String::new()));
                }
            }
            let tag = storage::catalog_format::catalog_table_tag_key(
                &db_id,
                &table_id,
                "rust_name_only_indexes",
            );
            if let Some(bytes) = store.get(tag.as_bytes())? {
                if String::from_utf8_lossy(&bytes)
                    .split(',')
                    .any(|s| s.trim() == name)
                {
                    return Ok(Some(String::new()));
                }
            }
            Ok(None)
        })
    }

    /// Lists the indexes belonging to a single table (`db.table` or bare name).
    pub fn list_indexes_for_table(&self, table: &str) -> Result<Vec<IndexMeta>> {
        self.with_view(|store| {
            let db_name = table.split('.').next().unwrap_or(table);
            let bare = table.rsplit('.').next().unwrap_or(table);
            let Some(layout) = crate::layout::read_table(store, db_name, bare)? else {
                return Ok(Vec::new());
            };
            let tables = [layout];
            let t = &tables[0];
            let mut out = Vec::new();
            for def in crate::layout::read_table_indexes(
                store,
                &t.db_id.to_string(),
                &t.table_id.to_string(),
            )? {
                if let Some(meta) = crate::layout::index_meta_of(&def, &tables) {
                    out.push(meta);
                }
            }
            Self::assign_fallback_ids(&mut out);
            let tag = storage::catalog_format::catalog_table_tag_key(
                &t.db_id.to_string(),
                &t.table_id.to_string(),
                "rust_name_only_indexes",
            );
            if let Some(bytes) = store.get(tag.as_bytes())? {
                out.extend(parse_name_only_indexes(
                    &bytes,
                    &format!("{}.{}", t.db_name, t.table_name),
                ));
            }
            Ok(out)
        })
    }

    /// Drops `table`'s index named `name`; another table's index of the same
    /// name stays (`NewTxn::DropIndexByName(db_name, table_name, index_name)`).
    ///
    /// The marker-only drop, used by `DROP INDEX` and by WAL replay. See
    /// [`Self::drop_index_on`] for the form that also rewrites the catalog
    /// layout, which is what `ALTER TABLE … DROP COLUMN` needs.
    ///
    /// A marker, like the other drops: `NewTxn::DropIndexByName` leaves
    /// `catalog|idx|…` and the index's chunk records alone and writes
    /// `drop|idx|{db}/{table}/{name}/{create_ts}/{index_id}`; the reference's
    /// cleanup removes both.
    ///
    /// `table` is resolved through `table_record_cached`, so callers must pass
    /// a qualified `db.table` name rather than a bare table name.
    ///
    /// Returns `Some(DroppedIndex)` when an index was dropped (carrying the
    /// marked record's `index_id`, or `None` for a name-only expression index),
    /// and `None` when `table` or `name` did not exist.
    pub fn drop_index(&self, table: &str, name: &str) -> Result<Option<DroppedIndex>> {
        let _ddl = self.begin_ddl();
        let Some((db_id, table_id, _)) = self.table_record_cached(table)? else {
            return Ok(None);
        };
        let (db_id, table_id) = (db_id.to_string(), table_id.to_string());
        let mut staged: Vec<BatchItem> = Vec::new();
        let mut dropped_id: Option<u64> = None;
        for def in crate::layout::read_table_indexes(self.store.as_ref(), &db_id, &table_id)?
            .iter()
            .filter(|d| d.base.index_name == name)
        {
            let Some(index_id) = def.index_id else {
                continue;
            };
            let Some((_, create_ts)) =
                crate::layout::index_record(self.store.as_ref(), &db_id, &table_id, name)?
            else {
                continue;
            };
            let key = crate::layout::dropped_index_key(
                &db_id,
                &table_id,
                name,
                create_ts,
                &index_id.to_string(),
            );
            staged.push((key.into_bytes(), Some(Self::drop_marker_value())));
            dropped_id = Some(index_id);
        }
        // An index whose target is an expression has no `IndexBase` and
        // therefore no `catalog|idx|` record to mark: its name lives in the
        // table's `rust_name_only_indexes` tag, so dropping it means taking
        // it out of that list.
        let tag = storage::catalog_format::catalog_table_tag_key(
            &db_id,
            &table_id,
            "rust_name_only_indexes",
        );
        if let Some(bytes) = self.store.get(tag.as_bytes())? {
            let text = String::from_utf8_lossy(&bytes).to_string();
            let names: Vec<&str> = text.split(',').filter(|n| !n.is_empty()).collect();
            if names.contains(&name) {
                let kept: Vec<&str> = names.into_iter().filter(|n| *n != name).collect();
                staged.push((
                    tag.into_bytes(),
                    if kept.is_empty() {
                        None
                    } else {
                        Some(kept.join(",").into_bytes())
                    },
                ));
            }
        }
        if staged.is_empty() {
            return Ok(None);
        }
        self.stage(&staged)?;
        Ok(Some(DroppedIndex {
            index_id: dropped_id,
        }))
    }

    /// Drops `table`'s index named `name`.
    ///
    /// Writes the drop marker and rewrites the catalog layout; this is the form
    /// `ALTER TABLE … DROP COLUMN` uses. [`Self::drop_index`] is marker-only,
    /// which is what `DROP INDEX` and WAL replay need.
    ///
    /// `table` is resolved through `get_table_by_name`, so callers should pass
    /// a qualified `db.table` name rather than a bare table name.
    ///
    /// **Atomic only under [`Self::capture`].** The marker and the layout
    /// rewrite are two `stage` calls, so a caller outside a capture commits the
    /// marker and then starts a second batch - a failed rewrite would leave the
    /// marker written. Every DDL path goes through `Engine::ddl_commit`, which
    /// wraps the call in a capture, and that is the form to use.
    pub fn drop_index_on(&self, table: &str, name: &str) -> Result<bool> {
        let _ddl = self.begin_ddl();
        // One commit: the `drop|idx|` marker and the layout rewrite that removes
        // the `catalog|idx|` records have to land together. Staged on its own
        // (which is what `stage` does outside a capture) the marker committed
        // first, so a failure in the rewrite left the index deprecated by the
        // marker and still declared by the catalog.
        //
        // A caller already inside a capture - `ALTER TABLE … DROP COLUMN` drops
        // the column's index in the same statement, and `capture` refuses to
        // nest - already gets one commit for the whole statement, so the
        // marker and the rewrite go into that capture.
        //
        let in_capture = self
            .capture
            .read()
            .map(|slot| slot.is_some())
            .unwrap_or(false);
        if in_capture {
            return self.drop_index_on_staged(table, name);
        }
        let (out, batch) = self.capture(|| self.drop_index_on_staged(table, name))?;
        if !batch.is_empty() {
            self.store.atomic_batch(&batch)?;
        }
        Ok(out)
    }

    fn drop_index_on_staged(&self, table: &str, name: &str) -> Result<bool> {
        // The index records name their table **qualified**, so the argument
        // has to be resolved the way every other lookup resolves it. A bare
        // `t` compared against `default_db.t` matched nothing, and the call
        // answered `false` with the index still declared.
        //
        // The qualified form is what the filter matches. Keeping the `short`
        // alternative would let a bare `t` take a `db2.t` index that happens
        // to share the name, which is exactly what the qualification avoids.
        let table = &self
            .get_table_by_name(table)?
            .map(|meta| meta.name)
            .unwrap_or_else(|| table.to_string());
        let mut indexes = self.indexes()?;
        let before = indexes.len();
        // The record being dropped, before it leaves the list: its id names
        // the `idx_{id}` directory a later `Cleanup` removes. Without the
        // marker the catalog would forget the index while its chunk files
        // stayed on disk for ever.
        let dropped = indexes
            .iter()
            .find(|i| i.name == name && i.table == *table)
            .cloned();
        indexes.retain(|i| !(i.name == name && i.table == *table));
        if indexes.len() == before {
            return Ok(false);
        }
        if let (Some(im), Some((db_id, table_id, _))) = (dropped, self.table_record_cached(table)?)
        {
            // The marker's timestamp is the **index's** create ts, not the
            // table's: readers match `drop|idx|…` against
            // `crate::layout::index_record`, which returns the ts from the
            // index's own `catalog|idx|…` key. Using the table's here wrote a
            // marker no reader would ever match, so the index looked present
            // and its chunk directory was never reclaimed.
            let index_ts = crate::layout::index_record(
                self.store.as_ref(),
                &db_id.to_string(),
                &table_id.to_string(),
                &im.name,
            )?
            .map(|(_, ts)| ts);
            if let Some(index_ts) = index_ts {
                let key = crate::layout::dropped_index_key(
                    &db_id.to_string(),
                    &table_id.to_string(),
                    &im.name,
                    index_ts,
                    &im.id.to_string(),
                );
                self.stage(&[(key.into_bytes(), Some(Self::drop_marker_value()))])?;
            }
        }
        self.rewrite_catalog(&self.databases()?, &self.tables()?, &indexes)?;
        Ok(true)
    }

    pub fn flush(&self) -> Result<()> {
        self.store.flush()
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
#[path = "lib_tests_ut.rs"]
mod tests;
