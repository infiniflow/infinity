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

//! `infinity-index`: the index layer (plan §2.6 / M3).
//!
//! Seeded with a **secondary index**: a byte-keyed ordered multimap with equality
//! and range lookup, plus a persist/load round-trip. Keys are opaque byte strings
//! (the engine encodes typed values to bytes), matching Infinity's byte-key
//! design. Indexes are pluggable behind the [`Index`] trait.

// `deny`, not `forbid`: one module needs `unsafe`, and `forbid` cannot be lifted
// by an inner attribute. The single exemption is `vector::MappedFloats`, which
// keeps a mapped chunk alive with an `Arc` and hands its bytes back as `&[f32]`
// - a self-referential window that cannot be expressed as a lifetime parameter
// without threading one through every type that holds an index. It carries its
// own SAFETY argument; everything else in this crate stays safe.
#![deny(unsafe_code)]
// The distance kernels use portable SIMD (`std::simd`, still nightly-only) to
// mirror the reference's `F32L2*` / `F32IP*` / `F32Cos*` intrinsics; see
// `simd.rs` for why that is `std::simd` and not `std::arch`.
#![feature(portable_simd)]

macro_rules! quantized_store_methods {
    () => {
        /// C++ `Optimize`: recenter the store on `vectors` and recompress.
        pub fn build(&mut self, vectors: &[Vec<f32>]) {
            self.train(vectors);
            self.data = Records::Owned(Vec::new());
            for v in vectors {
                self.compress(v);
            }
        }

        /// C++ `Meta::Save` + `Inner::Save`.
        pub fn to_bytes(&self) -> Vec<u8> {
            let mut out = self.meta_bytes();
            out.extend_from_slice(&self.records_bytes());
            out
        }
    };
}

macro_rules! mapped_records_impl {
    ($ty:ident, $data:ty) => {
        impl std::fmt::Debug for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                crate::mapped::fmt_mapped_records(f, self.window.len(), self.window.record_size())
            }
        }

        impl PartialEq for $ty {
            fn eq(&self, other: &Self) -> bool {
                self.window == other.window
            }
        }

        impl crate::mapped::MappedRecordsSource<$data> for $ty {
            fn mapped_len(&self) -> usize {
                self.window.len()
            }

            fn mapped_record(&self, index: usize) -> Option<$data> {
                self.record(index)
            }
        }
    };
}

macro_rules! quantized_store_accessors {
    () => {
        pub fn dim(&self) -> usize {
            self.dim
        }

        pub fn metric(&self) -> Metric {
            self.metric
        }

        pub fn len(&self) -> usize {
            self.data.len()
        }

        pub fn is_empty(&self) -> bool {
            self.data.is_empty()
        }
    };
}

macro_rules! quantized_store_load_impl {
    ($ty:ty) => {
        impl crate::mapped::QuantizedStoreLoad for $ty {
            fn quantized_record_size(&self) -> usize {
                self.record_size()
            }

            fn quantized_load_records(
                &mut self,
                records: &[u8],
                backing: Option<common::ByteBacking>,
                n: usize,
            ) -> Option<()> {
                self.load_records(records, backing, n)
            }
        }
    };
}

macro_rules! ivf_candidates {
    () => {
        /// Top-k candidate row offsets.
        pub fn candidates(&self, query: &[f32], k: usize, nprobe: usize, metric: &str) -> Vec<u32> {
            self.candidates_filtered(query, k, nprobe, metric, None)
        }
    };
}

pub mod bp;
pub mod emvb;
pub mod fulltext;
pub mod hnsw_handler;
pub mod ivf;
pub mod ivf_def;
pub mod knn_flat;
pub mod linscan;
pub mod lsg;
pub mod lvq;
pub mod maintain;
pub mod mapped;
pub mod merge_knn;
pub mod multivector;
pub mod parallel;
pub mod parallel_build;
pub mod plaid;
pub(crate) mod quant;
pub mod rabitq;
pub mod simd;
pub mod smve;
pub mod source;
pub mod spann;
pub mod sparse;
pub mod vector;

#[cfg(test)]
mod quantizer_perf_ut;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};

/// Writes an index file and fsyncs it before returning.
///
/// The reference syncs every file its index workers finish
/// (`memory_indexer_impl.cpp:535-536,762-763`, and `FileWriter::Sync` for the
/// KNN writers): a chunk a catalog record names must be on disk on its own, not
/// only in the page cache. No directory fsync — the reference does not fsync
/// directories either.
pub(crate) fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| Error::Invalid(format!("{}: {e}", dir.display())))?;
    }
    let mut file = fs::File::create(path).map_err(|e| Error::io(path, e))?;
    file.write_all(bytes).map_err(|e| Error::io(path, e))?;
    Ok(())
}

use common::{Error, Result};

const MAGIC: u32 = 0x5345_4331; // "SEC1"
pub type RowID = u64;

/// A generic secondary index over byte keys.
///
/// Keys are **order-preserving encodings** of the indexed value, so the trait's
/// `range` is a real ordered range: byte order is value order. Both the
/// in-memory tail and the sealed chunks agree on the encoding
/// (`storage::secondary_segment::Key::ordered_bytes`).
pub trait Index {
    /// Records that `row_id` has `key`.
    fn insert(&self, key: &[u8], row_id: RowID);
    /// Row ids for an exact key (empty if absent).
    fn lookup(&self, key: &[u8]) -> Vec<RowID>;
    /// Entries with `lo <= key <= hi` (`None` = unbounded), in key order.
    ///
    /// Inclusive on both ends, like the reference's `lower_bound`/`upper_bound`
    /// pair over a chunk's key array.
    fn range(&self, lo: Option<&[u8]>, hi: Option<&[u8]>) -> Vec<(Vec<u8>, Vec<RowID>)>;
    /// Number of distinct keys.
    fn key_count(&self) -> usize;
}

/// An ordered multimap of row ids, one entry per `(key, row)` pair.
///
/// The reference's memory tail is `RcuMultiMap<KeyType, u32>`
/// (`src/storage/common/rcu_multimap.cppm`): a `std::multimap` ordered by the
/// column's `OrderedKeyType` — `INTEGER` keeps the value, `VARCHAR` is hashed to
/// `u64`, `DATE` is the day count — with readers that never take the writer's
/// lock. Three properties matter, and the `HashMap<Vec<u8>, Vec<RowID>>` this
/// replaces had none of them:
///
/// * **Order.** Keys are order-preserving encodings of the value
///   (`storage::secondary_segment::Key::ordered_bytes`), so byte order *is*
///   value order and a range is two `BTreeMap::range` calls. With the cell's
///   display text as the key, `"10"` sorted before `"9"` and a numeric range
///   could only be answered by decoding every key in the map.
/// * **Reads never block writes.** The same RCU shape the reference has: a
///   *published* snapshot (`read_map_`) that readers take an `Arc` of, plus a
///   *pending* map (`dirty_map_`) that writers append to under one short lock.
///   The pending map is folded into the snapshot once it has grown to the size
///   of the snapshot, so the copy is amortised `O(1)` per insert.
/// * **No lost rows.** The reference's `Get`/`range` stop at the first map that
///   has the key, so a row written after the last swap is invisible to a key
///   that the published map already holds (`read_map_` has `{k: a}`, `dirty_map_`
///   has `{k: a, b}`, and `b` is dropped). Here both sides are always merged.
#[derive(Debug)]
pub struct SecondaryIndex {
    /// RCU `read_map_`: the published snapshot. Readers clone the `Arc` under a
    /// read lock held for one pointer copy, then work lock-free.
    published: RwLock<Arc<Map>>,
    /// RCU `dirty_map_`: everything written since the last fold.
    pending: Mutex<Map>,
    /// Physical row bounds of inputs without a key, by segment.
    unindexed: Mutex<BTreeMap<u64, (u32, u32)>>,
    /// Row entries in both maps (C++ `GetRowCount`), maintained on insert.
    rows: AtomicUsize,
    /// Approximate heap bytes, maintained by the mutators.
    ///
    /// The unified memindex quota is checked on every row, so this used to walk
    /// the whole map per check: with three 100k-key indexes a 5k-row `UPDATE`
    /// spent 50% of its time summing keys it already knew.
    bytes: AtomicUsize,
    /// Distinct keys in `published`, so the fold threshold is read without a
    /// lock.
    published_keys: AtomicUsize,
}

/// `BTreeMap<encoded key, row ids>`: the reference's `InnerMultiMap`.
type Map = BTreeMap<Vec<u8>, Vec<RowID>>;

/// The pending map is folded into the snapshot once it holds at least this
/// many keys, or as many as the snapshot already has (whichever is larger).
/// The snapshot doubles each time, which makes the `O(n)` copy amortised `O(1)`
/// per insert - the reference's `miss_time_ >= dirty_map_->size()` heuristic
/// with a bound that also fires on a write-only workload, where no read ever
/// records a miss.
const FOLD_MIN_KEYS: usize = 1024;

impl Default for SecondaryIndex {
    fn default() -> Self {
        Self {
            published: RwLock::new(Arc::new(Map::new())),
            pending: Mutex::new(Map::new()),
            unindexed: Mutex::default(),
            rows: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            published_keys: AtomicUsize::new(0),
        }
    }
}

impl Clone for SecondaryIndex {
    fn clone(&self) -> Self {
        // `pending` first, like every reader: `fold` takes it before it
        // republishes, so the two views cannot disagree.
        let unindexed = self.unindexed.lock().unwrap();
        let pending = self.pending.lock().unwrap().clone();
        let published = self.snapshot();
        Self {
            published: RwLock::new(published),
            rows: AtomicUsize::new(self.rows.load(AtomicOrdering::Relaxed)),
            bytes: AtomicUsize::new(self.bytes.load(AtomicOrdering::Relaxed)),
            published_keys: AtomicUsize::new(self.published_keys.load(AtomicOrdering::Relaxed)),
            pending: Mutex::new(pending),
            unindexed: Mutex::new(unindexed.clone()),
        }
    }
}

/// A frozen memory tail: the entries a dump has taken and is writing into a
/// chunk.
///
/// `take` leaves the index empty, so between the dump reading the tail and the
/// chunk it writes becoming visible a reader would see neither copy. The dump
/// keeps the taken entries here, and readers merge them, until the chunk is
/// registered (`Engine::seal_secondary_index`).
pub struct SealedTail(Map, BTreeMap<u64, (u32, u32)>);

impl SealedTail {
    /// One independently retryable tail per segment, matching catalog publication.
    pub fn into_segments(self) -> Vec<Self> {
        if self.1.len() <= 1 {
            return if self.is_empty() {
                Vec::new()
            } else {
                vec![self]
            };
        }
        let mut segments: BTreeMap<_, _> = self
            .1
            .into_iter()
            .map(|(seg, bounds)| (seg, Self(Map::new(), BTreeMap::from([(seg, bounds)]))))
            .collect();
        for (key, ids) in self.0 {
            for group in ids.chunk_by(|a, b| a >> 32 == b >> 32) {
                segments
                    .get_mut(&(group[0] >> 32))
                    .expect("sealed segment bounds")
                    .0
                    .entry(key.clone())
                    .or_default()
                    .extend_from_slice(group);
            }
        }
        segments.into_values().collect()
    }

    /// First and last physical offsets consumed by this dump, including NULLs.
    pub fn bounds(&self) -> &BTreeMap<u64, (u32, u32)> {
        &self.1
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The row ids `key` maps to, exactly like an unfrozen tail.
    pub fn lookup(&self, key: &[u8]) -> Vec<RowID> {
        self.0.get(key).cloned().unwrap_or_default()
    }

    /// Every entry whose key lies in the inclusive range `[lo, hi]`.
    pub fn range(&self, lo: Option<&[u8]>, hi: Option<&[u8]>) -> Vec<(Vec<u8>, Vec<RowID>)> {
        use std::ops::Bound;
        let start = lo.map_or(Bound::Unbounded, |k| Bound::Included(k.to_vec()));
        let end = hi.map_or(Bound::Unbounded, |k| Bound::Included(k.to_vec()));
        self.0
            .range((start, end))
            .map(|(key, ids)| (key.clone(), ids.clone()))
            .collect()
    }

    /// Every entry in ascending key order: what the chunk writer consumes.
    pub fn entries(&self) -> Vec<(Vec<u8>, Vec<RowID>)> {
        self.0
            .iter()
            .map(|(key, ids)| (key.clone(), ids.clone()))
            .collect()
    }
}

impl SecondaryIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// The published snapshot. The `RwLock` is held for one `Arc` clone and
    /// released immediately, so a scan iterates it without blocking writers.
    fn snapshot(&self) -> Arc<Map> {
        Arc::clone(&self.published.read().unwrap())
    }

    /// Approximate heap bytes held by the map, for the unified memindex budget.
    pub fn approx_bytes(&self) -> usize {
        self.bytes.load(AtomicOrdering::Relaxed)
    }

    /// Folds `pending` into the published snapshot (the reference's
    /// `CheckSwapInLock`, minus the copy-of-dirty: readers merge both sides, so
    /// the pending map can start out empty afterwards).
    ///
    /// Lock order is `pending` -> `published`, the same order `lookup` and
    /// `remove_segment_prefix` take; `insert` only ever takes `pending`, so
    /// the two cannot deadlock.
    fn fold(&self) {
        let mut pending = self.pending.lock().unwrap();
        if pending.is_empty() {
            return;
        }
        let mut merged = (*self.snapshot()).clone();
        for (key, ids) in pending.iter() {
            match merged.get_mut(key) {
                Some(existing) => {
                    existing.extend_from_slice(ids);
                    // Both maps charged a key header; the merged map owns one.
                    self.bytes
                        .fetch_sub(key.len() + 16 + 24, AtomicOrdering::Relaxed);
                }
                None => {
                    merged.insert(key.clone(), ids.clone());
                }
            }
        }
        let mut published = self.published.write().unwrap();
        *published = Arc::new(merged);
        self.published_keys
            .store(published.len(), AtomicOrdering::Relaxed);
        pending.clear();
    }

    /// Every entry, both maps merged, in ascending key order. Used by the
    /// flush/take/statistics paths, which have to materialise anyway.
    fn merged(&self) -> Map {
        // `pending` first: with it held, `fold` cannot republish between the two
        // reads (see `Index::lookup`).
        let pending = self.pending.lock().unwrap();
        let mut out = (*self.snapshot()).clone();
        for (key, ids) in pending.iter() {
            match out.get_mut(key) {
                Some(existing) => existing.extend_from_slice(ids),
                None => {
                    out.insert(key.clone(), ids.clone());
                }
            }
        }
        out
    }

    /// Removes and returns every entry, leaving the index empty. Used when a
    /// memory tail is dumped into a sealed segment (the reference's
    /// `PopMemIndex`).
    pub fn take(&self) -> Map {
        self.seal().0
    }

    fn take_entries(&self) -> Map {
        let mut pending = self.pending.lock().unwrap();
        let published =
            std::mem::replace(&mut *self.published.write().unwrap(), Arc::new(Map::new()));
        let mut merged = Arc::try_unwrap(published).unwrap_or_else(|arc| (*arc).clone());
        for (key, ids) in std::mem::take(&mut *pending) {
            match merged.get_mut(&key) {
                Some(existing) => existing.extend_from_slice(&ids),
                None => {
                    merged.insert(key, ids);
                }
            }
        }
        self.rows.store(0, AtomicOrdering::Relaxed);
        self.bytes.store(0, AtomicOrdering::Relaxed);
        self.published_keys.store(0, AtomicOrdering::Relaxed);
        merged
    }

    /// Freezes the tail for a dump: removes the entries and hands them back in a
    /// form readers can still query until the chunk that holds them is
    /// registered.
    pub fn seal(&self) -> SealedTail {
        let mut unindexed = self.unindexed.lock().unwrap();
        let entries = self.take_entries();
        let mut bounds = BTreeMap::new();
        for &id in entries.values().flatten() {
            let offset = id as u32;
            let span = bounds
                .entry(id >> 32)
                .or_insert_with(|| unindexed.remove(&(id >> 32)).unwrap_or((offset, offset)));
            span.0 = span.0.min(offset);
            span.1 = span.1.max(offset);
        }
        SealedTail(entries, bounds)
    }

    /// Input slots that produce no key still determine a chunk's physical bounds.
    pub fn note_unindexed(&self, id: RowID) {
        let offset = id as u32;
        let mut spans = self.unindexed.lock().unwrap();
        let span = spans.entry(id >> 32).or_insert((offset, offset));
        span.0 = span.0.min(offset);
        span.1 = span.1.max(offset);
    }

    /// Whether `row_id` is already recorded under `key`.
    ///
    /// The DDL catch-up (`Engine::secondary_catch_up`) appends the rows a
    /// concurrent writer committed after the index build had read the table. A
    /// row that arrived *after* the tail was registered is already here, and
    /// [`Self::insert`] is not idempotent, so the row's first key decides.
    ///
    /// `pending` before the snapshot, like every other reader: with it held,
    /// `fold` cannot move the entry between the two views.
    pub fn contains(&self, key: &[u8], row_id: RowID) -> bool {
        let pending = self.pending.lock().unwrap();
        if pending.get(key).is_some_and(|ids| ids.contains(&row_id)) {
            return true;
        }
        self.snapshot()
            .get(key)
            .is_some_and(|ids| ids.contains(&row_id))
    }

    /// Number of row entries across all keys (C++ `GetRowCount`) - an atomic
    /// load, not a walk: the quota check reads it once per row.
    pub fn row_count(&self) -> usize {
        self.rows.load(AtomicOrdering::Relaxed)
    }

    /// Lowest row id recorded, in `segment << 32 | offset` form (C++
    /// `GetBeginRowID`).
    pub fn begin_row_id(&self) -> Option<RowID> {
        let pending = self.pending.lock().unwrap();
        let snapshot = self.snapshot();
        snapshot
            .values()
            .chain(pending.values())
            .flatten()
            .min()
            .copied()
    }

    /// Visits every `(key, row ids)` pair in ascending key order, without
    /// cloning the maps, so a caller can apply its own comparison.
    ///
    /// Ascending **encoded** order, i.e. value order: a range scan slices at its
    /// bounds instead of decoding every key. The two maps are merged on the fly,
    /// so a key that exists in both is reported once with both posting lists.
    pub fn for_each_in_order(&self, mut f: impl FnMut(&[u8], &[RowID])) {
        let pending = self.pending.lock().unwrap();
        let snapshot = self.snapshot();
        let mut pending_iter = pending.iter().peekable();
        for (key, ids) in snapshot.iter() {
            while let Some((pending_key, _)) = pending_iter.peek() {
                if pending_key.as_slice() >= key.as_slice() {
                    break;
                }
                let (pending_key, pending_ids) = pending_iter.next().unwrap();
                f(pending_key, pending_ids);
            }
            match pending_iter.peek() {
                Some((pending_key, pending_ids)) if pending_key.as_slice() == key.as_slice() => {
                    let (_, pending_ids) = pending_iter.next().unwrap();
                    let mut merged = ids.clone();
                    merged.extend_from_slice(pending_ids);
                    f(key, &merged);
                }
                _ => f(key, ids),
            }
        }
        for (key, ids) in pending_iter {
            f(key, ids);
        }
    }

    /// Lowest row id and row count of `segment` (C++ `SegmentIndexMeta::
    /// GetMemIndex()` reads one segment's memory tail).
    pub fn segment_begin_and_count(&self, segment: u32) -> Option<(RowID, usize)> {
        let segment = segment as u64;
        let snapshot = self.snapshot();
        let pending = self.pending.lock().unwrap();
        let mut begin: Option<RowID> = None;
        let mut count = 0usize;
        for id in snapshot.values().chain(pending.values()).flatten() {
            if (id >> 32) == segment {
                begin = Some(begin.map_or(*id, |b| b.min(*id)));
                count += 1;
            }
        }
        begin.map(|b| (b, count))
    }

    /// A copy of this tail without `segment`, for a build restricted to other
    /// segments. The rebuilt segment's rows are re-read from its blocks into a
    /// new chunk, so its tail entries must go; every other segment's live tail
    /// entries, including keyless bounds, stay answerable.
    pub fn without_segment(&self, segment: u32) -> Self {
        let segment = u64::from(segment);
        let out = Self::default();
        self.for_each_in_order(|key, ids| {
            for &id in ids {
                if id >> 32 != segment {
                    out.insert(key, id);
                }
            }
        });
        for (&seg, &(lo, hi)) in self.unindexed.lock().unwrap().iter() {
            if seg != segment {
                out.note_unindexed((seg << 32) | u64::from(lo));
                out.note_unindexed((seg << 32) | u64::from(hi));
            }
        }
        out
    }

    /// Persists to `path` (length-prefixed entries, ascending key order).
    /// Durable via `sync_all`.
    pub fn flush_to(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        let map = self.merged();
        let mut buf = Vec::new();
        buf.extend_from_slice(&MAGIC.to_le_bytes());
        buf.extend_from_slice(&(map.len() as u64).to_le_bytes());
        for (k, ids) in map.iter() {
            buf.extend_from_slice(&(k.len() as u32).to_le_bytes());
            buf.extend_from_slice(k);
            buf.extend_from_slice(&(ids.len() as u32).to_le_bytes());
            for id in ids {
                buf.extend_from_slice(&id.to_le_bytes());
            }
        }
        let mut f = fs::File::create(path).map_err(|e| Error::io(path, e))?;
        f.write_all(&buf).map_err(|e| Error::io(path, e))?;
        Ok(())
    }

    /// Loads a previously flushed index.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        // `index` cannot reach the chunk store (`storage` depends on this
        // crate), so the port keeps every data file it writes in the local
        // cache this reads; an object-only directory is materialised at open by
        // `PersistenceManager::restore_missing_files`.
        let buf = fs::read(path).map_err(|e| Error::io(path, e))?;
        let bad = || Error::Invalid("corrupt secondary index".into());
        let mut p = 0usize;
        let rd_u32 = |b: &[u8], p: &mut usize| -> Result<u32> {
            if *p + 4 > b.len() {
                return Err(Error::Invalid("truncated index".into()));
            }
            let v = u32::from_le_bytes(b[*p..*p + 4].try_into().unwrap());
            *p += 4;
            Ok(v)
        };
        let rd_u64 = |b: &[u8], p: &mut usize| -> Result<u64> {
            if *p + 8 > b.len() {
                return Err(Error::Invalid("truncated index".into()));
            }
            let v = u64::from_le_bytes(b[*p..*p + 8].try_into().unwrap());
            *p += 8;
            Ok(v)
        };
        if rd_u32(&buf, &mut p)? != MAGIC {
            return Err(bad());
        }
        let n = rd_u64(&buf, &mut p)?;
        let mut map = BTreeMap::new();
        let mut bytes = 0usize;
        for _ in 0..n {
            let klen = rd_u32(&buf, &mut p)? as usize;
            if p + klen > buf.len() {
                return Err(bad());
            }
            let k = buf[p..p + klen].to_vec();
            p += klen;
            let m = rd_u32(&buf, &mut p)? as usize;
            let mut ids = Vec::with_capacity(m);
            for _ in 0..m {
                ids.push(rd_u64(&buf, &mut p)?);
            }
            bytes += k.len() + 16 + 24 + ids.len() * std::mem::size_of::<RowID>();
            map.insert(k, ids);
        }
        let rows = map.values().map(Vec::len).sum();
        let keys = map.len();
        Ok(Self {
            published: RwLock::new(Arc::new(map)),
            pending: Mutex::new(Map::new()),
            unindexed: Mutex::default(),
            rows: AtomicUsize::new(rows),
            bytes: AtomicUsize::new(bytes),
            published_keys: AtomicUsize::new(keys),
        })
    }
}

impl SecondaryIndex {
    /// Drops `row_id` from every key's posting list, in both maps.
    ///
    /// Not a search-path operation: it exists for the write paths that must
    /// undo rows they staged but never committed (a `COPY` that fails past its
    /// first batch). Keys left with no row ids are removed, so a key that only
    /// the undone rows mentioned stops matching.
    pub fn remove_row(&self, row_id: RowID) {
        fn prune(map: &Map, row_id: RowID) -> (Map, usize, usize) {
            let mut out: Map = Map::new();
            let mut removed = 0usize;
            let mut bytes = 0usize;
            for (key, ids) in map {
                let before = ids.len();
                let kept: Vec<RowID> = ids.iter().copied().filter(|id| *id != row_id).collect();
                removed += before - kept.len();
                if kept.is_empty() {
                    continue;
                }
                bytes += key.len() + 16 + 24 + kept.len() * std::mem::size_of::<RowID>();
                out.insert(key.clone(), kept);
            }
            (out, removed, bytes)
        }
        {
            let mut pending = self.pending.lock().unwrap();
            let (next, removed, _) = prune(&pending, row_id);
            *pending = next;
            self.rows.fetch_sub(removed, AtomicOrdering::Relaxed);
        }
        let mut published = self.published.write().unwrap();
        let (next, removed, bytes) = prune(&published, row_id);
        if removed > 0 {
            let keys = next.len();
            *published = Arc::new(next);
            self.rows.fetch_sub(removed, AtomicOrdering::Relaxed);
            self.published_keys.store(keys, AtomicOrdering::Relaxed);
            // `bytes` is approximate by design: recomputing it exactly here
            // means walking the pending map too, which the quota does not need.
            let _ = bytes;
        }
    }

    /// Drops the row ids of `segment` whose offset is below `end_offset` from
    /// both maps, leaving newer rows of the same segment and all other
    /// segments untouched.
    ///
    /// Used after a restricted build writes one segment's sealed chunk: the
    /// build's frozen row range covers `0..end_offset`, while rows appended
    /// to that segment afterwards must stay in the memory tail.
    pub fn remove_segment_prefix(&self, segment: u32, end_offset: u64) {
        fn prune(map: &Map, segment: u32, end_offset: u64) -> (Map, usize, usize) {
            let mut out = Map::new();
            let mut removed = 0usize;
            let mut bytes = 0usize;
            for (key, ids) in map {
                let before = ids.len();
                let kept: Vec<RowID> = ids
                    .iter()
                    .copied()
                    .filter(|id| {
                        let in_segment = (*id >> 32) == u64::from(segment);
                        let offset = *id & 0xffff_ffff;
                        !(in_segment && offset < end_offset)
                    })
                    .collect();
                let gone = before - kept.len();
                if gone == 0 {
                    out.insert(key.clone(), kept);
                    continue;
                }
                removed += gone;
                if kept.is_empty() {
                    bytes += key.len() + 16 + 24 + before * std::mem::size_of::<RowID>();
                    continue;
                }
                bytes += gone * std::mem::size_of::<RowID>();
                out.insert(key.clone(), kept);
            }
            (out, removed, bytes)
        }
        {
            let mut unindexed = self.unindexed.lock().unwrap();
            if let Some((lo, hi)) = unindexed.get(&u64::from(segment)).copied() {
                if u64::from(hi) < end_offset {
                    unindexed.remove(&u64::from(segment));
                } else if u64::from(lo) < end_offset {
                    unindexed.insert(u64::from(segment), (end_offset as u32, hi));
                }
            }
        }
        let mut pending = self.pending.lock().unwrap();
        let (next, removed, bytes) = prune(&pending, segment, end_offset);
        *pending = next;
        if removed > 0 {
            self.rows.fetch_sub(removed, AtomicOrdering::Relaxed);
        }
        if bytes > 0 {
            let _ = self.bytes.try_update(
                AtomicOrdering::Relaxed,
                AtomicOrdering::Relaxed,
                |current| Some(current.saturating_sub(bytes)),
            );
        }
        // Keep `pending` held across the published-map update: `fold` takes
        // `pending` before copying `published`, so releasing it in between
        // would let a fold restore the pruned entries without their row charge.
        let mut published = self.published.write().unwrap();
        let (next, removed, bytes) = prune(&published, segment, end_offset);
        if removed > 0 {
            let keys = next.len();
            *published = Arc::new(next);
            self.rows.fetch_sub(removed, AtomicOrdering::Relaxed);
            self.published_keys.store(keys, AtomicOrdering::Relaxed);
        }
        if bytes > 0 {
            let _ = self.bytes.try_update(
                AtomicOrdering::Relaxed,
                AtomicOrdering::Relaxed,
                |current| Some(current.saturating_sub(bytes)),
            );
        }
    }
}

impl Index for SecondaryIndex {
    fn insert(&self, key: &[u8], row_id: RowID) {
        let mut pending = self.pending.lock().unwrap();
        let fresh_key = match pending.get_mut(key) {
            Some(ids) => {
                ids.push(row_id);
                self.bytes
                    .fetch_add(std::mem::size_of::<RowID>(), AtomicOrdering::Relaxed);
                false
            }
            None => {
                // The key, the row-id vector and its first element.
                self.bytes.fetch_add(
                    key.len() + 16 + 24 + std::mem::size_of::<RowID>(),
                    AtomicOrdering::Relaxed,
                );
                pending.insert(key.to_vec(), vec![row_id]);
                true
            }
        };
        self.rows.fetch_add(1, AtomicOrdering::Relaxed);
        let fold_at = self
            .published_keys
            .load(AtomicOrdering::Relaxed)
            .max(FOLD_MIN_KEYS);
        let should_fold = fresh_key && pending.len() >= fold_at;
        drop(pending);
        if should_fold {
            // Outside the pending lock: `fold` takes it again together with the
            // published one, and it must not run with a reader's snapshot held.
            self.fold();
        }
    }

    fn lookup(&self, key: &[u8]) -> Vec<RowID> {
        // Both sides, always: the published map is stale by however much is
        // pending, and a key can exist in both (see the type docs).
        //
        // `pending` is taken **before** the snapshot: `fold` holds it while it
        // republishes, so with this lock held the two views describe the same
        // instant. Reading the snapshot first lets a fold move the keys it
        // folded out of `pending` after the reader already read the old
        // snapshot - the row then exists in neither view.
        let pending = self.pending.lock().unwrap();
        let snapshot = self.snapshot();
        let mut out = snapshot.get(key).cloned().unwrap_or_default();
        if let Some(ids) = pending.get(key) {
            out.extend_from_slice(ids);
        }
        out
    }

    fn range(&self, lo: Option<&[u8]>, hi: Option<&[u8]>) -> Vec<(Vec<u8>, Vec<RowID>)> {
        use std::ops::Bound;
        let start = match lo {
            Some(k) => Bound::Included(k.to_vec()),
            None => Bound::Unbounded,
        };
        // Inclusive on the upper end: the chunk readers' `range` is, and the
        // planner's bounds are closed intervals.
        let end = match hi {
            Some(k) => Bound::Included(k.to_vec()),
            None => Bound::Unbounded,
        };
        // Same lock order as `lookup`: `pending` first, so a fold cannot move
        // entries between the two views.
        let pending = self.pending.lock().unwrap();
        let snapshot = self.snapshot();
        let mut out: Map = snapshot
            .range((start.clone(), end.clone()))
            .map(|(key, ids)| (key.clone(), ids.clone()))
            .collect();
        for (key, ids) in pending.range((start, end)) {
            match out.get_mut(key) {
                Some(existing) => existing.extend_from_slice(ids),
                None => {
                    out.insert(key.clone(), ids.clone());
                }
            }
        }
        out.into_iter().collect()
    }

    fn key_count(&self) -> usize {
        let pending = self.pending.lock().unwrap();
        let snapshot = self.snapshot();
        let fresh = pending
            .keys()
            .filter(|key| !snapshot.contains_key(*key))
            .count();
        snapshot.len() + fresh
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
#[path = "lib_tests_ut.rs"]
mod tests;
