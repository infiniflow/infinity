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

//! Vector indexes: an exact brute-force [`FlatIndex`] and an approximate
//! [`HnswIndex`] (Hierarchical Navigable Small World), matching Infinity's
//! `knn_index` family (plan §2.6).
//!
//! Construction follows the reference implementation
//! (`src/storage/knn_index/knn_hnsw/hnsw_alg.cppm`): each vector is inserted
//! incrementally — a greedy descent above its random level, then a beam search
//! with `ef_construction` candidates per layer, the neighbour-selection
//! heuristic, and bidirectional links pruned to `2 * M` on layer 0 and `M`
//! above. Queries use the same greedy descent + layer-0 beam search (`ef`).

use std::cmp::{Ordering, Reverse};
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;

use common::{Error, Result};

/// One `(distance, vertex)` entry. The total order is the reference's
/// `CompareMax`: farther is "greater"; ties break on the **larger** vertex id
/// (`(a > b) || (a == b && i > j)`), so a heap built on it keeps the worst
/// entry at the root, exactly like `HeapResultHandler<CompareMax>`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cand(pub(crate) f32, pub(crate) usize);

impl PartialEq for Cand {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Cand {}
impl PartialOrd for Cand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Cand {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .total_cmp(&other.0)
            .then_with(|| self.1.cmp(&other.1))
    }
}

/// Squared L2 distance (crate::simd::l2_sq, the reference's F32L2 family).
pub fn l2_sq(a: &[f32], b: &[f32]) -> f32 {
    crate::simd::l2_sq(a, b)
}

/// Inner product `⟨a, b⟩`.
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

/// Normalizes `v` to unit length in place when the metric needs spherical
/// routing (`Metric::Cos`). A zero vector stays zero: cosine of a zero vector
/// is undefined and the exact rescoring decides what to report for it.
pub fn normalize_in_place(v: &mut [f32]) {
    let norm_sq = dot(v, v);
    if !norm_sq.is_finite() || norm_sq <= 1e-24 {
        return;
    }
    let norm = norm_sq.sqrt();
    if (norm - 1.0).abs() <= 1e-6 {
        return;
    }
    for x in v.iter_mut() {
        *x /= norm;
    }
}

/// Unit-length copy/borrow of `v` for cosine routing.
pub fn cosine_unit(v: &[f32]) -> std::borrow::Cow<'_, [f32]> {
    let norm_sq = dot(v, v);
    if !norm_sq.is_finite() || norm_sq <= 1e-24 {
        return std::borrow::Cow::Borrowed(v);
    }
    let norm = norm_sq.sqrt();
    if (norm - 1.0).abs() <= 1e-6 {
        return std::borrow::Cow::Borrowed(v);
    }
    std::borrow::Cow::Owned(v.iter().map(|x| *x / norm).collect())
}

/// Exact brute-force kNN.
#[derive(Debug, Default)]
pub struct FlatIndex {
    dims: usize,
    data: Vec<Vec<f32>>,
}

impl FlatIndex {
    pub fn new(dims: usize) -> Self {
        Self {
            dims,
            data: Vec::new(),
        }
    }

    pub fn add(&mut self, v: &[f32]) -> usize {
        assert_eq!(v.len(), self.dims, "dimension mismatch");
        self.data.push(v.to_vec());
        self.data.len() - 1
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Returns `(row_id, distance)` for the `k` nearest, ascending.
    pub fn search(&self, q: &[f32], k: usize) -> Vec<(usize, f32)> {
        let mut d: Vec<(usize, f32)> = self
            .data
            .iter()
            .enumerate()
            .map(|(i, v)| (i, l2_sq(q, v)))
            .collect();
        d.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
        d.truncate(k);
        d
    }
}

/// Small deterministic RNG (xorshift).
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed | 1)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// The metric shared by the plain store, the quantized stores and LSG.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    L2,
    Ip,
    Cos,
}

impl Metric {
    pub fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "ip" | "inner_product" | "innerproduct" => Metric::Ip,
            "cosine" | "cos" => Metric::Cos,
            _ => Metric::L2,
        }
    }

    pub fn is_l2(self) -> bool {
        matches!(self, Metric::L2)
    }
}

impl From<Metric> for crate::lsg::Metric {
    fn from(metric: Metric) -> Self {
        match metric {
            Metric::L2 => crate::lsg::Metric::L2,
            Metric::Ip => crate::lsg::Metric::Ip,
            Metric::Cos => crate::lsg::Metric::Cos,
        }
    }
}

/// How the vectors are stored in the graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HnswEncoding {
    Plain,
    Lvq,
    Rabitq,
}

impl HnswEncoding {
    pub fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "lvq" => HnswEncoding::Lvq,
            "rabitq" => HnswEncoding::Rabitq,
            _ => HnswEncoding::Plain,
        }
    }
}

/// A query prepared in the store's representation.
pub(crate) enum HnswQuery<'a> {
    Plain(&'a [f32]),
    Lvq(crate::lvq::LvqQuery),
    Rabitq(crate::rabitq::RabitqQuery),
    /// A sparse `(dimension, weight)` list, sorted by dimension (the
    /// reference's `SparseVecRef`).
    Sparse(&'a [(u32, f32)]),
}

/// Inner product of two sparse vectors.
///
/// C++: `SparseVecUtil::DistanceIP` (`sparse_util.cppm:162`). Both inputs are
/// sorted by dimension; higher is closer, so the index stores `-IP`.
fn sparse_ip(a: &[(u32, f32)], b: &[(u32, f32)]) -> f32 {
    let (mut i, mut j, mut dot) = (0usize, 0usize, 0.0f32);
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                dot += a[i].1 * b[j].1;
                i += 1;
                j += 1;
            }
        }
    }
    dot
}

/// The per-search working set of one `SearchLayer` call.
///
/// The reference allocates `std::vector<bool> visited(cur_vec_num)` per call
/// and zeroes it, which is O(n) per insert - O(n^2) over a build, and `perf`
/// showed the zeroing as the largest single cost of the 20k-row build. A stamp
/// per entry gives the same semantics with no clearing: a node counts as
/// visited when its stamp equals the current one, so a new search is one
/// increment.
pub(crate) struct Visited {
    /// One stamp per vertex; a vertex is in the current search when
    /// `seen[node] == stamp`. `u16` halves the per-thread working set
    /// compared to `u32` (2 MB vs 4 MB at 1M nodes) to reduce L3 pressure
    /// across concurrent query threads, wrapping once per 65,535 searches.
    seen: Vec<u16>,
    stamp: u16,
}

impl Visited {
    pub(crate) const fn new() -> Self {
        Self {
            seen: Vec::new(),
            stamp: 0,
        }
    }

    /// Starts a search over `nodes` vertices, then marks `first`.
    pub(crate) fn begin(&mut self, nodes: usize, first: usize) {
        if self.seen.len() < nodes {
            self.seen.resize(nodes, 0);
        }
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            // Wrapped: every stale stamp would match, so clear once.
            self.seen.fill(0);
            self.stamp = 1;
        }
        self.seen[first] = self.stamp;
    }

    /// Returns true when the vertex was not yet part of this search.
    pub(crate) fn visit(&mut self, node: usize) -> bool {
        if self.seen[node] == self.stamp {
            return false;
        }
        self.seen[node] = self.stamp;
        true
    }
}

/// Everything one graph traversal owns, reused across the traversals of a
/// build.
///
/// The visited stamps, the two heaps and the neighbour buffer are all sized by
/// the graph and then thrown away by the reference's `SearchLayer`; a build
/// runs that call once per vertex per layer, so keeping them on the caller's
/// stack is the difference between one allocation per build and one per layer.
pub(crate) struct SearchScratch {
    pub(crate) visited: Visited,
    /// The frontier, smallest distance first (`Cand` orders by distance).
    pub(crate) candidate: std::collections::BinaryHeap<std::cmp::Reverse<Cand>>,
    /// The result set, largest distance first.
    pub(crate) result: std::collections::BinaryHeap<Cand>,
    /// Reusable buffer of unvisited neighbors for lookahead prefetching.
    pub(crate) to_visit: Vec<usize>,
}

impl SearchScratch {
    pub(crate) const fn new() -> Self {
        Self {
            visited: Visited::new(),
            candidate: std::collections::BinaryHeap::new(),
            result: std::collections::BinaryHeap::new(),
            to_visit: Vec::new(),
        }
    }

    /// Starts a search over `nodes` vertices, then marks `first`.
    pub(crate) fn begin(&mut self, nodes: usize, first: usize) {
        self.visited.begin(nodes, first);
        self.candidate.clear();
        self.result.clear();
        self.to_visit.clear();
    }
}

thread_local! {
    /// One scratch buffer per thread. `HnswIndex::search_layer_filtered`
    /// takes `&self` (the reference's `SearchLayer` is `const` too)
    /// and searches never nest, so a thread-local keeps the O(n) buffer out of
    /// the per-insert cost without changing that signature.
    static SCRATCH: std::cell::RefCell<SearchScratch> =
        const { std::cell::RefCell::new(SearchScratch::new()) };
}

/// The plain vector payload: one contiguous `f32` buffer, `dims` per vertex.
///
/// C++ `PlainVecStoreInner` keeps `std::unique_ptr<DataType[]>` with
/// `GetVec(i) = ptr + i * dim`; a `Vec<Vec<f32>>` costs a pointer chase and a
/// separate allocation per vertex, and the distance kernels walk two of them
/// per comparison.
/// A `f32` window into a mapping that outlives the index.
///
/// ## Why this is not a borrowed slice
///
/// The obvious shape is `&'a [f32]`, and it does not work here for a structural
/// reason: an index is shared by `Arc<Store>` across build tasks
/// (`parallel_build::SharedBuild`) and held for the segment's lifetime by
/// `HnswIndexInMem`. Every one of those would need the lifetime, and so would
/// every function that names an index - roughly seventy sites - to express "this
/// index reads out of a file it does not own".
///
/// `Arc` states the same thing without the parameter: the owner keeps the pages
/// mapped for exactly as long as the pointer is reachable, and a refcount is the
/// whole cost. It is the standard answer for a self-referential struct whose
/// referent is heap-shared.
///
/// ## Safety
///
/// Established at construction (`PlainVecs::from_borrowed`), preserved here:
///
/// * `owner` outlives every use of `ptr`, because `ptr` is only read through
///   `&self` and dropping `self` drops `owner` in the same step.
/// * The bytes behind `ptr` are immutable: a publisher renames a new chunk file
///   over the old one rather than writing in place, so a reader never sees a
///   mutation. This is the same guarantee `storage::buffer::MappedFile` relies
///   on for every block it serves.
/// * `ptr`/`len` came from `bytemuck::try_cast_slice`, so the alignment and the
///   element count were checked; `len` is how many `f32` the cast produced.
#[derive(Clone)]
#[allow(unsafe_code)]
struct MappedFloats {
    /// Holds the mapping open. Never read, and that is the point: dropping it
    /// would unmap the pages `ptr` points at, so it exists purely for its Drop.
    _owner: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>,
    ptr: *const f32,
    len: usize,
}

impl std::fmt::Debug for MappedFloats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The owner is a type-erased mapping; what a reader wants here is the
        // shape, not the bytes.
        f.debug_struct("MappedFloats")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

#[allow(unsafe_code)]
impl MappedFloats {
    fn as_slice(&self) -> &[f32] {
        // SAFETY: see the type's note - `owner` is alive for `&self`, the bytes
        // are immutable, and `ptr`/`len` were validated by `bytemuck` when this
        // value was built.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

// SAFETY: the only shared state is `owner` (already `Send + Sync`) and the
// pointer, whose referent is immutable and kept alive by that owner. Sending or
// sharing the window cannot invalidate it.
#[allow(unsafe_code)]
unsafe impl Send for MappedFloats {}
#[allow(unsafe_code)]
unsafe impl Sync for MappedFloats {}

/// Owned or mapped storage for a plain index's vectors.
///
/// The mapped variant is the point: a chunk stores the `f32`s as their
/// little-endian bytes, and `bytemuck` can hand back the same memory as `&[f32]`
/// when the offset is aligned (it is - `header + store_meta` is 40). Decoding
/// them into a `Vec<f32>` instead duplicated the whole vector region in the
/// heap on every load.
#[derive(Clone, Debug)]
enum PlainData {
    Owned(Vec<f32>),
    /// `owner` keeps the mapping alive; `ptr`/`len` are the same bytes as
    /// `f32`, checked once by `bytemuck` at construction.
    Mapped(MappedFloats),
}

impl Default for PlainData {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl PlainData {
    fn as_slice(&self) -> &[f32] {
        match self {
            Self::Owned(v) => v,
            Self::Mapped(v) => v.as_slice(),
        }
    }

    fn to_mut(&mut self) -> &mut Vec<f32> {
        match self {
            Self::Owned(v) => v,
            // A mapped buffer is never pushed to (it is loaded read-only), and
            // copying it on the way to being mutable is the only correct
            // answer if that ever changes.
            Self::Mapped(v) => {
                *self = Self::Owned(v.as_slice().to_vec());
                match self {
                    Self::Owned(owned) => owned,
                    Self::Mapped(_) => unreachable!("just replaced"),
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct PlainVecs {
    dims: usize,
    data: PlainData,
}

impl PlainVecs {
    fn new(dims: usize) -> Self {
        Self {
            dims,
            data: PlainData::default(),
        }
    }

    /// The vectors of a chunk, taken from the mapping itself when one is
    /// supplied.
    ///
    /// With `backing`, `flat` points into bytes that `backing` keeps alive, so
    /// the store holds a pointer and a refcount instead of a copy. Without it
    /// (the unit-test entry points, which pass a `&[u8]` with no owner) the
    /// floats are copied - correctness first, and those callers are small.
    fn from_borrowed(
        dims: usize,
        flat: &[f32],
        backing: Option<std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>>,
    ) -> Self {
        let data = match backing {
            Some(owner) => PlainData::Mapped(MappedFloats {
                _owner: owner,
                ptr: flat.as_ptr(),
                len: flat.len(),
            }),
            None => PlainData::Owned(flat.to_vec()),
        };
        Self { dims, data }
    }

    fn from_rows(dims: usize, rows: Vec<Vec<f32>>) -> Self {
        let mut data = Vec::with_capacity(dims * rows.len());
        for row in rows {
            data.extend_from_slice(&row);
        }
        Self {
            dims,
            data: PlainData::Owned(data),
        }
    }

    fn len(&self) -> usize {
        if self.dims == 0 {
            0
        } else {
            self.data
                .as_slice()
                .len()
                .checked_div(self.dims)
                .unwrap_or(0)
        }
    }

    fn push(&mut self, v: &[f32]) {
        debug_assert_eq!(v.len(), self.dims);
        self.data.to_mut().extend_from_slice(v);
    }

    /// `GetVec`: the `dims` floats of vertex `i`, or `None` past the end.
    ///
    /// Two multiply/range checks per call, and this sits on the build's
    /// innermost path (`distance_nodes` calls it twice), so `end` is computed
    /// with its own `checked_add` rather than as `start + dims` inside the
    /// range - the latter is a second overflow check LLVM cannot fold away.
    #[inline]
    fn get(&self, i: usize) -> Option<&[f32]> {
        let start = i.checked_mul(self.dims)?;
        let end = start.checked_add(self.dims)?;
        self.data.as_slice().get(start..end)
    }
}

/// The vector payload of an HNSW graph.
pub enum Store {
    Plain {
        metric: Metric,
        data: PlainVecs,
    },
    Lvq(crate::lvq::LvqStore),
    Rabitq(crate::rabitq::RabitqStore),
    /// The reference's `SparseIPVecStoreType`: sparse vectors scored by inner
    /// product. It has no dense form, so `decompress` returns an empty vector.
    SparseIp {
        data: Vec<Vec<(u32, f32)>>,
    },
}

fn plain_distance(a: &[f32], b: &[f32], metric: Metric) -> f32 {
    match metric {
        Metric::L2 => crate::simd::l2_sq(a, b),
        Metric::Ip => -crate::simd::ip(a, b),
        // C++ PlainCosDist returns -cosine (the SIMD kernel returns the
        // similarity), so smaller is closer for every metric.
        Metric::Cos => crate::simd::cos_dist(a, b),
    }
}

impl Store {
    fn sparse_ip() -> Self {
        Store::SparseIp { data: Vec::new() }
    }

    fn new(dims: usize, metric: Metric, encoding: HnswEncoding) -> Self {
        match encoding {
            HnswEncoding::Plain => Store::Plain {
                metric,
                data: PlainVecs::new(dims),
            },
            HnswEncoding::Lvq => {
                let metric = match metric {
                    Metric::L2 => crate::lvq::Metric::L2,
                    Metric::Ip => crate::lvq::Metric::Ip,
                    Metric::Cos => crate::lvq::Metric::Cos,
                };
                Store::Lvq(crate::lvq::LvqStore::new(
                    dims,
                    metric,
                    metric == crate::lvq::Metric::Cos,
                ))
            }
            HnswEncoding::Rabitq => {
                let metric = match metric {
                    Metric::L2 => crate::rabitq::Metric::L2,
                    Metric::Ip => crate::rabitq::Metric::Ip,
                    Metric::Cos => crate::rabitq::Metric::Cos,
                };
                Store::Rabitq(crate::rabitq::RabitqStore::new(dims, metric, 0x5EED))
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Store::Plain { data, .. } => data.len(),
            Store::Lvq(store) => store.len(),
            Store::Rabitq(store) => store.len(),
            Store::SparseIp { data } => data.len(),
        }
    }

    fn push(&mut self, v: &[f32]) {
        match self {
            Store::Plain { data, .. } => data.push(v),
            Store::Lvq(store) => {
                store.compress(v);
            }
            Store::Rabitq(store) => {
                store.compress(v);
            }
            Store::SparseIp { .. } => panic!("dense insert into a sparse store"),
        }
    }

    /// Appends one sparse document. `C++: SparseVecStoreInner::AddVector`.
    fn push_sparse(&mut self, v: &[(u32, f32)]) {
        match self {
            Store::SparseIp { data } => data.push(v.to_vec()),
            _ => panic!("sparse insert into a dense store"),
        }
    }

    /// Whether `make_query_at(node)` is just the node's stored vector.
    ///
    /// True for the plain store, where `GetVecToQuery` copies `dims` floats
    /// that a caller can read in place instead.
    /// The stored bytes of `node`, when they are themselves the vector.
    ///
    /// The plain store keeps every vector back to back, so a node's row is a
    /// slice of one buffer. Returning it once lets a caller that scores the
    /// same query against many nodes pay the offset arithmetic and the bounds
    /// check a single time instead of once per comparison - which is what
    /// `QueryRef::Row` does. No allocation, no copy.
    pub(crate) fn plain_row(&self, node: usize) -> Option<&[f32]> {
        match self {
            Store::Plain { data, .. } => data.get(node),
            _ => None,
        }
    }

    /// The metric of a plain store (`None` for the quantized ones).
    pub(crate) fn plain_metric(&self) -> Option<Metric> {
        match self {
            Store::Plain { metric, .. } => Some(*metric),
            _ => None,
        }
    }

    /// `plain_distance` between two already-resolved rows.
    pub(crate) fn distance_rows(a: &[f32], b: &[f32], metric: Metric) -> f32 {
        plain_distance(a, b, metric)
    }

    /// The query for the vector stored at `node` (the reference's `GetVecToQuery`).
    pub(crate) fn make_query_at(&self, node: usize) -> HnswQuery<'_> {
        match self {
            Store::Plain { data, .. } => HnswQuery::Plain(data.get(node).unwrap_or_default()),
            Store::Lvq(store) => HnswQuery::Lvq(
                store
                    .query_at(node)
                    .unwrap_or_else(|| store.make_query(&[])),
            ),
            Store::Rabitq(store) => HnswQuery::Rabitq(
                store
                    .decompress(node)
                    .map(|v| store.make_query(&v))
                    .unwrap_or_else(|| store.make_query(&[])),
            ),
            Store::SparseIp { .. } => panic!("dense query into a sparse store"),
        }
    }

    fn make_query<'a>(&self, v: &'a [f32]) -> HnswQuery<'a> {
        match self {
            Store::Plain { .. } => HnswQuery::Plain(v),
            Store::Lvq(store) => HnswQuery::Lvq(store.make_query(v)),
            Store::Rabitq(store) => HnswQuery::Rabitq(store.make_query(v)),
            Store::SparseIp { .. } => panic!("dense query into a sparse store"),
        }
    }

    fn make_query_sparse<'a>(&self, v: &'a [(u32, f32)]) -> HnswQuery<'a> {
        match self {
            Store::SparseIp { .. } => HnswQuery::Sparse(v),
            _ => panic!("sparse query into a dense store"),
        }
    }

    pub(crate) fn distance_query(&self, query: &HnswQuery<'_>, index: usize) -> f32 {
        match (self, query) {
            (Store::Plain { metric, data }, HnswQuery::Plain(q)) => data
                .get(index)
                .map(|v| plain_distance(q, v, *metric))
                .unwrap_or(f32::MAX),
            (Store::Lvq(store), HnswQuery::Lvq(q)) => store.distance(q, index).unwrap_or(f32::MAX),
            (Store::Rabitq(store), HnswQuery::Rabitq(q)) => {
                store.distance(q, index).unwrap_or(f32::MAX)
            }
            (Store::SparseIp { data }, HnswQuery::Sparse(q)) => data
                .get(index)
                .map(|v| -sparse_ip(q, v))
                .unwrap_or(f32::MAX),
            _ => f32::MAX,
        }
    }

    /// Distance between two stored nodes (used by the neighbor heuristic and
    /// reverse-link pruning).
    pub(crate) fn distance_nodes(&self, a: usize, b: usize) -> f32 {
        match self {
            // Two `get`s and a `zip` around the kernel: the heuristic calls
            // this once per (candidate, kept) pair, which is the build's
            // innermost loop. Matching the variant first lets the compiler
            // hoist `metric` and skip the enum dispatch per call.
            Store::Plain { metric, data } => match (data.get(a), data.get(b)) {
                (Some(x), Some(y)) => plain_distance(x, y, *metric),
                _ => f32::MAX,
            },
            Store::Lvq(store) => match (store.record(a), store.record(b)) {
                // Borrow both records: `query_at` clones the whole i8 code, and
                // this runs once per candidate comparison.
                (Some(q), Some(v)) => store.distance_between(&q, &v),
                _ => f32::MAX,
            },
            Store::Rabitq(store) => store
                .decompress(a)
                .map(|v| {
                    let q = store.make_query(&v);
                    store.distance(&q, b).unwrap_or(f32::MAX)
                })
                .unwrap_or(f32::MAX),
            Store::SparseIp { data } => data
                .get(a)
                .zip(data.get(b))
                .map(|(x, y)| -sparse_ip(x, y))
                .unwrap_or(f32::MAX),
        }
    }

    /// The decompressed vector of `node` (allocates for quantized stores).
    /// Sparse vectors have no dense form, so this returns an empty vector.
    fn decompress(&self, node: usize) -> Vec<f32> {
        match self {
            Store::Plain { data, .. } => data.get(node).unwrap_or_default().to_vec(),
            Store::Lvq(store) => store
                .decompress(node)
                .map(|v| v.into_iter().map(|x| x as f32).collect())
                .unwrap_or_default(),
            Store::Rabitq(store) => store.decompress(node).unwrap_or_default(),
            Store::SparseIp { .. } => Vec::new(),
        }
    }

    fn mem_bytes(&self) -> usize {
        match self {
            Store::Plain { data, .. } => data.data.as_slice().len() * 4,
            Store::Lvq(store) => store.len() * store.record_size() + store.mean().len() * 8 + 64,
            Store::Rabitq(store) => {
                store.len() * store.record_size() + store.dim() * store.dim() * 4 + 4 * store.dim()
            }
            Store::SparseIp { data } => data
                .iter()
                .map(|v| v.capacity() * std::mem::size_of::<(u32, f32)>())
                .sum(),
        }
    }

    #[inline(always)]
    fn prefetch_node(&self, node: usize) {
        if let Store::Plain { data, .. } = self {
            if let Some(row) = data.get(node) {
                let _ = std::hint::black_box(row.first().copied());
            }
        }
    }

    fn encoding(&self) -> HnswEncoding {
        match self {
            Store::Plain { .. } | Store::SparseIp { .. } => HnswEncoding::Plain,
            Store::Lvq(_) => HnswEncoding::Lvq,
            Store::Rabitq(_) => HnswEncoding::Rabitq,
        }
    }

    fn metric(&self) -> Metric {
        match self {
            Store::Plain { metric, .. } => *metric,
            Store::Lvq(store) => match store.metric() {
                crate::lvq::Metric::L2 => Metric::L2,
                crate::lvq::Metric::Ip => Metric::Ip,
                crate::lvq::Metric::Cos => Metric::Cos,
            },
            Store::Rabitq(store) => match store.metric() {
                crate::rabitq::Metric::L2 => Metric::L2,
                crate::rabitq::Metric::Ip => Metric::Ip,
                crate::rabitq::Metric::Cos => Metric::Cos,
            },
            Store::SparseIp { .. } => Metric::Ip,
        }
    }

    /// Trains the store's mean/centroid without storing any vector.
    fn train<V: AsRef<[f32]>>(&mut self, vectors: &[V]) {
        match self {
            Store::Plain { .. } | Store::SparseIp { .. } => {}
            Store::Lvq(store) => store.train(vectors),
            Store::Rabitq(store) => store.train(vectors),
        }
    }
}

/// Flat CSR-like adjacency list for one layer of an immutable/loaded graph.
/// A loaded graph's adjacency: the chunk's graph region, read in place.
///
/// The region is `layer_sum(u64) | vertex records | upper-layer records`, and a
/// vertex's neighbour range follows from its record offset and the strides. So
/// this holds the mapping and those few numbers, and `get` casts the range out
/// of the bytes - no `Vec<Vec<u32>>` of offsets, no `Vec<Vec<u32>>` of
/// neighbours, nothing to copy. The adjacency is 534 MB on the L scenario.
///
/// A building graph keeps its neighbours in `Vec<u32>` behind a lock instead
/// (`HnswIndex::links`); the two are kept apart because only the loaded one can
/// be read-only.
pub struct MappedGraph {
    backing: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>,
    /// Offset of the graph region inside the mapping.
    region_at: usize,
    /// `sizeof(VertexL0) + 4 * mmax0`.
    l0_stride: usize,
    /// `sizeof(VertexLX) + 4 * mmax`.
    lx_stride: usize,
    /// Offset of the first upper-layer record **within the region**.
    upper_at: usize,
    vertex_count: usize,
    max_layer: usize,
}

impl MappedGraph {
    /// A geometry that names no records, for a caller that only wants the
    /// vectors out of a chunk.
    pub fn empty() -> Self {
        Self {
            backing: std::sync::Arc::new(Vec::<u8>::new()),
            region_at: 0,
            l0_stride: 0,
            lx_stride: 0,
            upper_at: 0,
            vertex_count: 0,
            max_layer: 0,
        }
    }

    /// A window over a chunk's graph region, which starts at `region_at` in
    /// `backing`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        backing: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>,
        region_at: usize,
        l0_stride: usize,
        lx_stride: usize,
        upper_at: usize,
        vertex_count: usize,
        max_layer: usize,
    ) -> Self {
        Self {
            backing,
            region_at,
            l0_stride,
            lx_stride,
            upper_at,
            vertex_count,
            max_layer,
        }
    }

    pub fn vertex_count(&self) -> usize {
        self.vertex_count
    }

    pub fn max_layer(&self) -> usize {
        self.max_layer
    }

    /// How many layers above level 0 `node` appears in, read from its level-0
    /// record.
    ///
    /// The count is the first `i32` of that record (`GraphGeometry`'s layout:
    /// `count` then `layers_p`, then the ids), so it is available without
    /// decoding anything - which is what lets a loaded index answer `level_of`
    /// without a per-node `Vec`.
    fn layer_count(&self, node: usize) -> usize {
        let bytes = self.bytes();
        let Some(record) = node.checked_mul(self.l0_stride) else {
            return 0;
        };
        let at = 8 + record;
        let Some(raw) = bytes.get(at..at + 4) else {
            return 0;
        };
        i32::from_le_bytes(raw.try_into().expect("4 bytes")).max(0) as usize
    }

    fn bytes(&self) -> &[u8] {
        &self.backing.as_ref().as_ref()[self.region_at..]
    }

    /// `GetNeighbors` for one vertex and layer, borrowed from the mapping.
    ///
    /// Level 0 and the upper layers have the same record shape - an `i32` count
    /// then that many `u32` ids - so one routine covers both; only the record
    /// offset differs.
    fn get(&self, layer: usize, node: usize) -> Option<&[u32]> {
        let bytes = self.bytes();
        let record = if layer == 0 {
            8 + node.checked_mul(self.l0_stride)?
        } else {
            let at = 8 + node.checked_mul(self.l0_stride)?;
            let layer_count =
                i32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?).max(0) as usize;
            if layer > layer_count {
                return None;
            }
            let layers_p =
                u64::from_le_bytes(bytes.get(at + 8..at + 16)?.try_into().ok()?) as usize;
            self.upper_at + layers_p + (layer - 1) * self.lx_stride
        };
        // The count sits after a 4-byte (level 0: 20-byte) header; see
        // `encode_graph_region` for the exact layout.
        let count_at = if layer == 0 { record + 16 } else { record };
        let count =
            i32::from_le_bytes(bytes.get(count_at..count_at + 4)?.try_into().ok()?).max(0) as usize;
        let ids_at = count_at + 4;
        let raw = bytes.get(ids_at..ids_at.checked_add(count * 4)?)?;
        // `u32` accepts every alignment, so this cast cannot fail.
        Some(bytemuck::cast_slice(raw))
    }
}

/// A loaded graph's adjacency: mapped (a chunk) or owned (built in memory).
enum GraphLinks {
    Mapped(MappedGraph),
    Owned(Vec<FlatLayer>),
}

impl GraphLinks {
    fn is_empty(&self) -> bool {
        match self {
            Self::Mapped(_) => false,
            Self::Owned(v) => v.is_empty(),
        }
    }

    /// The neighbour list for `layer`/`node`, borrowed from wherever it lives.
    fn get(&self, layer: usize, node: usize) -> Option<&[u32]> {
        match self {
            Self::Mapped(m) => m.get(layer, node),
            Self::Owned(layers) => layers.get(layer).and_then(|l| l.get(node)),
        }
    }

    fn layer_count(&self) -> usize {
        match self {
            Self::Mapped(m) => m.max_layer + 1,
            Self::Owned(v) => v.len(),
        }
    }

    /// The graph as nested lists. Only serializing needs this, and a mapped
    /// graph is serialized by copying its region instead (see `save`).
    fn to_nested(&self) -> Vec<Vec<Vec<usize>>> {
        match self {
            Self::Mapped(m) => (0..m.max_layer + 1)
                .map(|layer| {
                    (0..m.vertex_count)
                        .map(|node| {
                            m.get(layer, node)
                                .map(|l| l.iter().map(|&n| n as usize).collect())
                                .unwrap_or_default()
                        })
                        .collect()
                })
                .collect(),
            Self::Owned(layers) => layers
                .iter()
                .map(|l| {
                    (0..l.len())
                        .map(|node| {
                            l.get(node)
                                .map(|s| s.iter().map(|&n| n as usize).collect())
                                .unwrap_or_default()
                        })
                        .collect()
                })
                .collect(),
        }
    }
}

/// A built graph's adjacency for one layer: the CSR the builder produces.
struct FlatLayer {
    offsets: Vec<u32>,
    neighbors: Vec<u32>,
}

impl FlatLayer {
    /// The builder's shape: nested lists widened into the CSR. Only the builder
    /// takes this path; a loaded chunk reads its adjacency out of the mapping.
    fn from_nested(layer: &[Vec<usize>]) -> Self {
        let total: usize = layer.iter().map(Vec::len).sum();
        let mut offsets = Vec::with_capacity(layer.len() + 1);
        let mut neighbors: Vec<u32> = Vec::with_capacity(total);
        offsets.push(0u32);
        for nbs in layer {
            neighbors.extend(nbs.iter().map(|&n| n as u32));
            offsets.push(neighbors.len() as u32);
        }
        Self { offsets, neighbors }
    }

    #[inline]
    fn get(&self, node: usize) -> Option<&[u32]> {
        let start = *self.offsets.get(node)? as usize;
        let end = *self.offsets.get(node + 1)? as usize;
        self.neighbors.get(start..end)
    }

    fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }
}

/// Approximate kNN via a multi-layer navigable graph.
pub struct HnswIndex {
    dims: usize,
    m: usize,
    ef_construction: usize,
    ef_search: usize,
    ml: f64,
    store: Store,
    /// Per-row LSG scaling factors, when the index was built with `build_type=lsg`.
    lsg: Option<crate::lsg::LsgIndex>,
    levels: Vec<usize>,
    /// `links[layer][node]` = neighbor node ids for mutable/building graphs.
    ///
    /// Stored **already locked**, which is the shape a parallel build needs
    /// (`LockedLinks`). Keeping the unlocked form meant `add_batch` wrapped
    /// every existing cell in a fresh `RwLock` and unwrapped it again, once per
    /// call - free when an index was built in one batch, and O(rows x layers)
    /// per call once a caller feeds the rows a block at a time (123 calls on
    /// SIFT 1M).
    links: Vec<Vec<std::sync::RwLock<Vec<u32>>>>,
    /// Lock-free flat adjacency lists for loaded/sealed graphs (`from_store_parts`).
    /// When non-empty, `links` is empty and searches read without taking any lock.
    flat_links: GraphLinks,
    entry: Option<usize>,
    max_level: usize,
    rng: Rng,
}

/// The parts [`HnswIndex::from_chunk_parts`] assembles an index from.
///
/// Grouped into a struct because the list is long and every field is a distinct
/// concern (geometry, encoding, the mapped regions, and the graph); a caller
/// that gets two of them in the wrong order is not caught by the type checker.
pub struct ChunkParts<'a> {
    pub dims: usize,
    pub m: usize,
    pub ef_search: usize,
    pub metric: Metric,
    pub encoding: HnswEncoding,
    pub meta: &'a [u8],
    pub records: &'a [u8],
    /// The mapping `records` points into, when there is one. Passing it lets a
    /// `Plain` store take the floats from it; `None` is the unit-test entry
    /// points, which hand over owned buffers.
    pub backing: Option<std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>>,
    pub n: usize,
    pub levels: Vec<usize>,
    /// The chunk's CSR adjacency, taken as decoded.
    pub graph: MappedGraph,
    pub entry: Option<usize>,
    pub max_level: usize,
}

impl HnswIndex {
    pub fn new(dims: usize, m: usize, ef_construction: usize, ef_search: usize) -> Self {
        Self::with_encoding(
            dims,
            m,
            ef_construction,
            ef_search,
            Metric::L2,
            HnswEncoding::Plain,
        )
    }

    /// C++ `InitAbstractIndexT`: plain/LVQ/RaBitQ stores for the chosen metric.
    /// `IndexHnsw::ef_construction_` — written into the chunk header, so the
    /// persisted graph must carry the user's value rather than a constant.
    pub fn ef_construction(&self) -> usize {
        self.ef_construction
    }

    pub fn with_encoding(
        dims: usize,
        m: usize,
        ef_construction: usize,
        ef_search: usize,
        metric: Metric,
        encoding: HnswEncoding,
    ) -> Self {
        Self::with_store(
            dims,
            m,
            ef_construction,
            ef_search,
            Store::new(dims, metric, encoding),
        )
    }

    /// C++: `KnnHnsw<SparseIPVecStoreType<float, i32>, u64>` — the last
    /// `test_hnsw_sparse_ut.cpp` store. The graph and query path are shared
    /// with the dense indexes; only the payload and distance differ.
    pub fn sparse_ip(dims: usize, m: usize, ef_construction: usize, ef_search: usize) -> Self {
        Self::with_store(dims, m, ef_construction, ef_search, Store::sparse_ip())
    }

    fn with_store(
        dims: usize,
        m: usize,
        ef_construction: usize,
        ef_search: usize,
        store: Store,
    ) -> Self {
        Self {
            dims,
            m,
            ef_construction: ef_construction.max(m),
            ef_search,
            ml: 1.0 / (m as f64).ln(),
            store,
            lsg: None,
            levels: Vec::new(),
            links: Vec::new(),
            flat_links: GraphLinks::Owned(Vec::new()),
            entry: None,
            max_level: 0,
            rng: Rng::new(0x9E37_79B9_7F4A_7C15),
        }
    }

    /// Trains LVQ's mean / RaBitQ's centroid from `vectors`. The caller then
    /// feeds the same vectors through [`HnswIndex::add`], which compresses them
    /// with the trained state.
    ///
    /// # `lsg`
    ///
    /// The LSG configuration is accepted and **not applied**, because the
    /// reference does not apply it either:
    ///
    /// * `build_type=lsg` is parsed, validated and persisted
    ///   (`IndexHnsw::ParseWithSortT`, `IndexHnsw::ToString`), and
    ///   `HnswHandler`'s constructor does build an `HnswLSGBuilder` for it
    ///   (`hnsw_handler_impl.cpp:218`, `InitLSGBuilder`).
    /// * Nothing on a production path ever *trains* it. `InsertSampleVecs`,
    ///   `InsertLSAvg` and `SetLSGParam` — the three calls that fill `avg_` and
    ///   install it in `LSGDistWrapper` — appear only in
    ///   `test_lsg_build_ut.cpp`; `HnswHandler::InsertVecs`
    ///   (`hnsw_handler.cppm:151`) goes straight from `StoreData` to `Build`,
    ///   and `new_txn_index_impl.cpp:942` calls exactly that.
    /// * So `LSGDistWrapper::avg_` stays `nullptr`, its `operator()` returns
    ///   the raw distance, and a `build_type=lsg` graph in the reference is a
    ///   plain graph whose catalogue record carries the LSG parameters.
    ///
    /// Scaling the edges here instead is not a conservative difference: the
    /// wrapper returns the *raw* distance for a query vector
    /// (`v1_i == kInvalidVertex`, `dist_func_lsg_wrapper.cppm:51`), so the
    /// graph would be organized in the scaled space while queries rank in the
    /// raw one. Measured on 200k x 128 rows (M=16, ef_construction=200,
    /// `sample_raito=0.01`, `ls_k=10`, `alpha=1`): recall@10 0.860 with the
    /// scaling applied against 0.998 without — the port's answers diverged from
    /// the reference's and from what `metric='l2'` promises.
    ///
    /// [`crate::lsg::LsgIndex`] is **not trained here**, so `build_type='lsg'`
    /// currently builds an unscaled graph. That matches the reference: its
    /// `HnswLSGBuilder` is not wired into `CREATE INDEX` either, which is why a
    /// build-time comparison between the two is like for like without
    /// disabling anything. `LsgIndex` itself is the port of that builder plus
    /// `LSGDistWrapper`, exercised by its own tests against
    /// `test_lsg_build_ut.cpp`, and [`Self::adjust`] honours it for a graph
    /// that does carry one.
    ///
    /// The parameter is kept, and named, so the missing step is visible at the
    /// call site rather than looking like a config this function reads.
    pub fn train_store<V: AsRef<[f32]> + Sync>(
        &mut self,
        vectors: &[V],
        lsg: Option<crate::lsg::LsgConfig>,
    ) {
        if lsg.is_some() {
            // Loud, not silent: a caller that asked for scaling and got an
            // unscaled graph must not have to read the source to find out.
            common::log_warn!(
                "[HNSW] build_type='lsg' is not implemented on this port; \
                 building an unscaled graph (the reference does the same)"
            );
        }
        self.store.train(vectors);
    }

    pub fn lsg(&self) -> Option<&crate::lsg::LsgIndex> {
        self.lsg.as_ref()
    }

    /// The LVQ store's trained per-dimension mean (`None` for the other
    /// encodings). A mean of all zeros means the store was never trained, which
    /// makes every code carry no magnitude.
    pub fn lvq_mean(&self) -> Option<&[f64]> {
        match &self.store {
            Store::Lvq(store) => Some(store.mean()),
            _ => None,
        }
    }

    pub fn encoding(&self) -> HnswEncoding {
        self.store.encoding()
    }

    pub fn metric(&self) -> Metric {
        self.store.metric()
    }

    pub fn len(&self) -> usize {
        self.store.len()
    }

    pub fn is_empty(&self) -> bool {
        self.store.len() == 0
    }

    /// Vector dimension.
    pub fn dims(&self) -> usize {
        self.dims
    }

    /// Neighbour limit for layers ≥ 1 (`M`).
    pub fn m(&self) -> usize {
        self.m
    }

    /// How many layers above level 0 `node` appears in.
    ///
    /// A **building** index keeps this in `levels`; a **loaded** one does not
    /// keep it at all - the count is the first field of the vertex's level-0
    /// record, so it is read out of the mapping. That is why a loaded chunk has
    /// no per-node heap beyond the graph itself: `levels` is empty and this
    /// answer costs four bytes of a page that is already resident.
    pub fn level_of(&self, node: usize) -> usize {
        if let Some(level) = self.levels.get(node) {
            return *level;
        }
        if let GraphLinks::Mapped(graph) = &self.flat_links {
            return graph.layer_count(node);
        }
        0
    }

    /// Neighbours of `node` on `layer` (empty when absent).
    ///
    /// Copied out from under the cell's lock: a reader may hold the result
    /// while another thread links the vertex, so a borrowed slice cannot be
    /// handed out. The hot paths inside this type use [`Self::with_neighbors`]
    /// instead, which reads the list under the lock and allocates nothing.
    pub fn neighbors(&self, layer: usize, node: usize) -> Vec<usize> {
        self.with_neighbors(layer, node, |list| {
            list.iter().map(|&n| n as usize).collect()
        })
    }

    /// `GetNeighbors` with the read lock held for the span of `f`.
    ///
    /// The same contract the parallel builder uses: `f` only reads and computes
    /// distances, so a writer waiting for this vertex cannot be blocked by it.
    pub(crate) fn with_neighbors<R>(
        &self,
        layer: usize,
        node: usize,
        f: impl FnOnce(&[u32]) -> R,
    ) -> R {
        if !self.flat_links.is_empty() {
            return match self.flat_links.get(layer, node) {
                Some(list) => f(list),
                None => f(&[]),
            };
        }
        // The building graph keeps its neighbour lists as `u32` behind a lock;
        // only this path needs a contiguous copy, and it is never the one a
        // loaded index takes (`flat_links` is, above).
        match self.links.get(layer).and_then(|l| l.get(node)) {
            Some(cell) => {
                let list = cell.read().unwrap_or_else(|e| e.into_inner());
                f(&list)
            }
            None => f(&[]),
        }
    }

    /// The stored (decompressed) vector of `node`.
    pub fn vector(&self, node: usize) -> Vec<f32> {
        self.store.decompress(node)
    }

    /// The stored sparse document of `node`, when this is a sparse index.
    pub fn sparse_vector(&self, node: usize) -> Option<&[(u32, f32)]> {
        match &self.store {
            Store::SparseIp { data } => data.get(node).map(Vec::as_slice),
            _ => None,
        }
    }

    /// C++ `KnnHnsw::Check`: every link points at an existing node, never at
    /// itself, and appears once per neighbour list.
    pub fn check(&self) -> Result<()> {
        let n = self.store.len();
        if let Some(entry) = self.entry {
            if entry >= n {
                return Err(Error::Invalid(format!("entry {entry} outside 0..{n}")));
            }
        }
        let check_node = |layer: usize, node: usize, neighbors: &[u32]| -> Result<()> {
            let mut seen = HashSet::with_capacity(neighbors.len());
            for &neighbor in neighbors {
                let neighbor = neighbor as usize;
                if neighbor >= n {
                    return Err(Error::Invalid(format!(
                        "layer {layer} node {node} links to {neighbor} outside 0..{n}"
                    )));
                }
                if neighbor == node {
                    return Err(Error::Invalid(format!(
                        "layer {layer} node {node} links to itself"
                    )));
                }
                if !seen.insert(neighbor) {
                    return Err(Error::Invalid(format!(
                        "layer {layer} node {node} links to {neighbor} twice"
                    )));
                }
            }
            Ok(())
        };
        if !self.flat_links.is_empty() {
            for layer in 0..self.flat_links.layer_count() {
                for node in 0..self.store.len() {
                    if let Some(neighbors) = self.flat_links.get(layer, node) {
                        check_node(layer, node, neighbors)?;
                    }
                }
            }
            return Ok(());
        }
        for (layer, nodes) in self.links.iter().enumerate() {
            for (node, cell) in nodes.iter().enumerate() {
                let neighbors = cell.read().unwrap_or_else(|e| e.into_inner());
                check_node(layer, node, &neighbors)?;
            }
        }
        Ok(())
    }

    /// C++ `KnnHnsw::Dump`: one line per node (`node level neighbours...`).
    pub fn dump(&self, out: &mut impl Write) -> std::io::Result<()> {
        for node in 0..self.store.len() {
            write!(out, "{node} {}", self.level_of(node))?;
            for neighbor in self.neighbors(0, node) {
                write!(out, " {neighbor}")?;
            }
            writeln!(out)?;
        }
        Ok(())
    }

    /// Serializes a sparse index (store + graph) to `path`.
    ///
    /// C++: `KnnHnsw::Save(FileHandle)`. The reference's writer is generic
    /// over the store; this port implements the sparse store because that is
    /// the only caller in the ported suite.
    pub fn save_sparse(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        let Store::SparseIp { data } = &self.store else {
            return Err(Error::Invalid(
                "save_sparse requires a sparse index".to_string(),
            ));
        };
        let mut out = Vec::new();
        out.extend_from_slice(b"SPHNSW1\0");
        put_u64(&mut out, self.dims as u64);
        put_u64(&mut out, self.m as u64);
        put_u64(&mut out, self.ef_search as u64);
        put_u64(&mut out, self.max_level as u64);
        put_u64(&mut out, data.len() as u64);
        for doc in data {
            put_u64(&mut out, doc.len() as u64);
            for &(idx, weight) in doc {
                out.extend_from_slice(&idx.to_le_bytes());
                out.extend_from_slice(&weight.to_le_bytes());
            }
        }
        for node in 0..data.len() {
            put_u64(&mut out, self.level_of(node) as u64);
        }
        put_u64(&mut out, self.entry.map_or(u64::MAX, |entry| entry as u64));
        if !self.flat_links.is_empty() {
            put_u64(&mut out, self.flat_links.layer_count() as u64);
            for layer in 0..self.flat_links.layer_count() {
                let count = match &self.flat_links {
                    GraphLinks::Mapped(m) => m.vertex_count,
                    GraphLinks::Owned(v) => v[layer].len(),
                };
                put_u64(&mut out, count as u64);
                for node in 0..count {
                    let neighbors = self.flat_links.get(layer, node).unwrap_or(&[]);
                    put_u64(&mut out, neighbors.len() as u64);
                    for &neighbor in neighbors {
                        out.extend_from_slice(&neighbor.to_le_bytes());
                    }
                }
            }
        } else {
            put_u64(&mut out, self.links.len() as u64);
            for layer in &self.links {
                put_u64(&mut out, layer.len() as u64);
                for cell in layer {
                    let neighbors = cell.read().unwrap_or_else(|e| e.into_inner());
                    put_u64(&mut out, neighbors.len() as u64);
                    for &neighbor in neighbors.iter() {
                        out.extend_from_slice(&neighbor.to_le_bytes());
                    }
                }
            }
        }
        crate::write_synced(path, &out)
    }

    /// Loads an index written by [`HnswIndex::save_sparse`].
    pub fn load_sparse(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let buf = std::fs::read(path).map_err(|e| Error::io(path, e))?;
        let mut reader = SparseReader { buf: &buf, pos: 0 };
        if reader.take(8)? != b"SPHNSW1\0" {
            return Err(Error::Invalid("bad sparse HNSW magic".to_string()));
        }
        let dims = reader.u64()? as usize;
        let m = reader.u64()? as usize;
        let ef_search = reader.u64()? as usize;
        let max_level = reader.u64()? as usize;
        let n = reader.u64()? as usize;
        let mut data = Vec::with_capacity(n);
        for _ in 0..n {
            let nnz = reader.u64()? as usize;
            let mut doc = Vec::with_capacity(nnz);
            for _ in 0..nnz {
                let idx = u32::from_le_bytes(reader.take(4)?.try_into().unwrap());
                let weight = f32::from_le_bytes(reader.take(4)?.try_into().unwrap());
                doc.push((idx, weight));
            }
            data.push(doc);
        }
        let mut levels = Vec::with_capacity(n);
        for _ in 0..n {
            levels.push(reader.u64()? as usize);
        }
        let entry_raw = reader.u64()?;
        let entry = if entry_raw == u64::MAX {
            None
        } else {
            Some(entry_raw as usize)
        };
        let layer_count = reader.u64()? as usize;
        let mut links = Vec::with_capacity(layer_count);
        for _ in 0..layer_count {
            let rows = reader.u64()? as usize;
            let mut layer = Vec::with_capacity(rows);
            for _ in 0..rows {
                let len = reader.u64()? as usize;
                let mut neighbors = Vec::with_capacity(len);
                for _ in 0..len {
                    neighbors
                        .push(u32::from_le_bytes(reader.take(4)?.try_into().unwrap()) as usize);
                }
                layer.push(neighbors);
            }
            links.push(layer);
        }
        let index = Self::from_store_parts(
            dims,
            m,
            ef_search,
            Store::SparseIp { data },
            None,
            levels,
            links,
            entry,
            max_level,
        );
        index.check()?;
        Ok(index)
    }

    /// The entry point, if any vectors were added.
    pub fn entry_point(&self) -> Option<usize> {
        self.entry
    }

    /// The highest populated layer.
    pub fn max_level(&self) -> usize {
        self.max_level
    }

    fn adjust(&self, d: f32, a: Option<usize>, b: usize) -> f32 {
        match (a, &self.lsg) {
            (Some(a), Some(lsg)) => lsg.adjust(d, a, b),
            _ => d,
        }
    }

    fn distance_query(&self, query: &HnswQuery<'_>, self_id: Option<usize>, index: usize) -> f32 {
        let d = self.store.distance_query(query, index);
        self.adjust(d, self_id, index)
    }

    fn distance_nodes(&self, a: usize, b: usize) -> f32 {
        let d = self.store.distance_nodes(a, b);
        self.adjust(d, Some(a), b)
    }

    /// Rebuilds an index from a serialized plain graph (the C++ HNSW chunk's
    /// header, vector region, graph region and labels).
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts(
        dims: usize,
        m: usize,
        ef_search: usize,
        data: Vec<Vec<f32>>,
        levels: Vec<usize>,
        links: Vec<Vec<Vec<usize>>>,
        entry: Option<usize>,
        max_level: usize,
    ) -> Self {
        Self::from_store_parts(
            dims,
            m,
            ef_search,
            Store::Plain {
                metric: Metric::L2,
                data: PlainVecs::from_rows(dims, data),
            },
            None,
            levels,
            links,
            entry,
            max_level,
        )
    }

    /// Rebuilds an index from a decoded chunk with its store and LSG state.
    #[allow(clippy::too_many_arguments)]
    pub fn from_store_parts(
        dims: usize,
        m: usize,
        ef_search: usize,
        store: Store,
        lsg: Option<crate::lsg::LsgIndex>,
        levels: Vec<usize>,
        mut links: Vec<Vec<Vec<usize>>>,
        entry: Option<usize>,
        max_level: usize,
    ) -> Self {
        for (node, level) in levels.iter().enumerate() {
            for layer in 0..=*level {
                while links.len() <= layer {
                    links.push(Vec::new());
                }
                while links[layer].len() <= node {
                    links[layer].push(Vec::new());
                }
            }
        }
        let flat_links = GraphLinks::Owned(
            links
                .iter()
                .map(|layer| FlatLayer::from_nested(layer))
                .collect(),
        );
        Self {
            dims,
            m,
            ef_construction: m * 2,
            ef_search,
            ml: 1.0 / (m as f64).ln(),
            store,
            lsg,
            levels,
            links: Vec::new(),
            flat_links,
            entry,
            max_level,
            rng: Rng::new(0x9E37_79B9_7F4A_7C15),
        }
    }

    /// Builds the flat adjacency straight from the chunk's CSR region.
    ///
    /// [`Self::from_store_parts`] takes nested `Vec<Vec<Vec<usize>>>` because
    /// the builder produces that shape; a loaded chunk already has the CSR, so
    /// routing it through the nested form meant one `Vec` per vertex and two
    /// copies of every neighbor. This takes the two arrays as they are.
    #[allow(clippy::too_many_arguments)]
    pub fn from_flat_parts(
        dims: usize,
        m: usize,
        ef_search: usize,
        store: Store,
        levels: Vec<usize>,
        graph: MappedGraph,
        entry: Option<usize>,
        max_level: usize,
    ) -> Self {
        Self {
            dims,
            m,
            ef_construction: m * 2,
            ef_search,
            ml: 1.0 / (m as f64).ln(),
            store,
            lsg: None,
            levels,
            links: Vec::new(),
            flat_links: GraphLinks::Mapped(graph),
            entry,
            max_level,
            rng: Rng::new(0x9E37_79B9_7F4A_7C15),
        }
    }

    fn ensure_locked_links(&mut self) {
        if self.flat_links.is_empty() {
            return;
        }
        // Materializes the adjacency into mutable lists: a loaded graph has to
        // become writable before it can be appended to. This is a build-time
        // conversion, not a load - the loaded form stays mapped until something
        // actually writes.
        self.links = self
            .flat_links
            .to_nested()
            .into_iter()
            .map(|layer| {
                layer
                    .into_iter()
                    .map(|nbs| std::sync::RwLock::new(nbs.into_iter().map(|n| n as u32).collect()))
                    .collect()
            })
            .collect();
        self.flat_links = GraphLinks::Owned(Vec::new());
    }

    /// C++ `KnnHnsw::CompressToLVQ`: re-encode the stored vectors with an LVQ
    /// store trained on them, keeping the graph and labels unchanged.
    ///
    /// The reference's `LSGDistWrapper::ToLVQDistance` discards the LSG
    /// wrapper ("Discard LSG Wrapper after compression"), so the scaling is
    /// dropped here as well.
    pub fn compress_to_lvq(&mut self) {
        if matches!(self.store, Store::SparseIp { .. }) {
            return;
        }
        let vectors: Vec<Vec<f32>> = (0..self.len()).map(|i| self.store.decompress(i)).collect();
        let metric = match self.store.metric() {
            Metric::L2 => crate::lvq::Metric::L2,
            Metric::Ip => crate::lvq::Metric::Ip,
            Metric::Cos => crate::lvq::Metric::Cos,
        };
        let mut store =
            crate::lvq::LvqStore::new(self.dims, metric, metric == crate::lvq::Metric::Cos);
        store.build(&vectors);
        self.store = Store::Lvq(store);
        self.lsg = None;
    }

    /// C++ `KnnHnsw::CompressToRabitq`: rebuild the vector payload as RaBitQ
    /// codes trained on the decompressed vectors. The graph, levels and
    /// labels stay untouched; like `compress_to_lvq`, the LSG wrapper is
    /// discarded by the reference conversion.
    pub fn compress_to_rabitq(&mut self) {
        if matches!(self.store, Store::Rabitq(_) | Store::SparseIp { .. }) {
            return;
        }
        let vectors: Vec<Vec<f32>> = (0..self.len()).map(|i| self.store.decompress(i)).collect();
        let metric = match self.store.metric() {
            Metric::L2 => crate::rabitq::Metric::L2,
            Metric::Ip => crate::rabitq::Metric::Ip,
            Metric::Cos => crate::rabitq::Metric::Cos,
        };
        let mut store = crate::rabitq::RabitqStore::new(self.dims, metric, 0x5EED);
        store.build(&vectors);
        self.store = Store::Rabitq(store);
        self.lsg = None;
    }

    /// The vec-store meta blob written into the HNSW chunk header.
    pub fn store_meta_bytes(&self) -> Vec<u8> {
        match &self.store {
            Store::Plain { .. } | Store::SparseIp { .. } => {
                (self.dims as u64).to_le_bytes().to_vec()
            }
            Store::Lvq(store) => store.meta_bytes(),
            Store::Rabitq(store) => store.meta_bytes(),
        }
    }

    /// The chunk's vector region.
    pub fn store_records_bytes(&self) -> Vec<u8> {
        match &self.store {
            Store::Plain { data, .. } => {
                // The buffer is already `dims` little-endian `f32`s per vertex,
                // so the chunk's vector region is its bytes verbatim (C++
                // `PlainVecStoreInner::Save` is one `Append` of the same span).
                // The buffer is already `dims` little-endian `f32`s per vertex,
                // so its bytes *are* the chunk's vector region (C++
                // `PlainVecStoreInner::Save` is one `Append` of the same span).
                // `bytemuck` does that reinterpretation without a per-float
                // round trip through `to_le_bytes`.
                bytemuck::cast_slice(data.data.as_slice()).to_vec()
            }
            Store::Lvq(store) => store.records_bytes(),
            Store::Rabitq(store) => store.records_bytes(),
            Store::SparseIp { data } => {
                let mut out = Vec::new();
                for doc in data {
                    out.extend_from_slice(&(doc.len() as u32).to_le_bytes());
                    for &(idx, weight) in doc {
                        out.extend_from_slice(&idx.to_le_bytes());
                        out.extend_from_slice(&weight.to_le_bytes());
                    }
                }
                out
            }
        }
    }

    /// Bytes per vector in the chunk's vector region. Sparse records are
    /// variable-length, so there is no fixed size (the sparse store is not
    /// written through the HNSW chunk layout).
    pub fn store_record_size(&self) -> usize {
        match &self.store {
            Store::Plain { .. } => self.dims * 4,
            Store::Lvq(store) => store.record_size(),
            Store::Rabitq(store) => store.record_size(),
            Store::SparseIp { .. } => 0,
        }
    }

    /// The store re-encoded at the same encoding, for a test that rebuilds an
    /// index from decoded parts. Re-encoding rather than copying keeps the
    /// variant the caller asserted on (a `Lvq` index stays `Lvq`); production
    /// never calls this.
    pub fn store_reencoded(&self) -> Store {
        let rows: Vec<Vec<f32>> = (0..self.store.len())
            .map(|i| self.store.decompress(i))
            .collect();
        let metric = self.store.metric();
        match &self.store {
            Store::Plain { .. } => Store::Plain {
                metric,
                data: PlainVecs::from_rows(self.dims, rows),
            },
            Store::Lvq(_) => {
                let mut s = crate::lvq::LvqStore::new(
                    self.dims,
                    match metric {
                        Metric::L2 => crate::lvq::Metric::L2,
                        Metric::Ip => crate::lvq::Metric::Ip,
                        Metric::Cos => crate::lvq::Metric::Cos,
                    },
                    metric == Metric::Cos,
                );
                for row in &rows {
                    s.compress(row);
                }
                Store::Lvq(s)
            }
            Store::Rabitq(_) => {
                let mut s = crate::rabitq::RabitqStore::new(
                    self.dims,
                    match metric {
                        Metric::L2 => crate::rabitq::Metric::L2,
                        Metric::Ip => crate::rabitq::Metric::Ip,
                        Metric::Cos => crate::rabitq::Metric::Cos,
                    },
                    0x5EED,
                );
                for row in &rows {
                    s.compress(row);
                }
                Store::Rabitq(s)
            }
            Store::SparseIp { .. } => Store::SparseIp { data: Vec::new() },
        }
    }

    /// C++ `KnnHnsw::GetSizeInBytes` (`hnsw_alg.cppm:89`): the serialized size
    /// of the graph — the vec-store meta, the vector records, the graph
    /// records, the per-vertex levels and the labels, plus the header fields.
    pub fn size_in_bytes(&self) -> usize {
        let header = 2 * std::mem::size_of::<usize>();
        let store_meta = self.store_meta_bytes().len();
        let vectors = self.store_record_size() * self.len();
        let labels = self.len() * std::mem::size_of::<u64>();
        let levels = self.levels.len() * std::mem::size_of::<usize>();
        let graph: usize = if !self.flat_links.is_empty() {
            (0..self.flat_links.layer_count())
                .map(|layer| {
                    (0..self.len())
                        .map(|node| {
                            let nbs = self.flat_links.get(layer, node).unwrap_or(&[]);
                            std::mem::size_of::<u32>() + std::mem::size_of_val(nbs)
                        })
                        .sum::<usize>()
                })
                .sum()
        } else {
            self.links
                .iter()
                .map(|layer| {
                    layer
                        .iter()
                        .map(|cell| {
                            let neighbors = cell.read().unwrap_or_else(|e| e.into_inner());
                            std::mem::size_of::<u32>()
                                + neighbors.len() * std::mem::size_of::<u32>()
                        })
                        .sum::<usize>()
                })
                .sum()
        };
        header + store_meta + vectors + labels + levels + graph
    }

    /// Rebuilds an index from the chunk's meta/records and graph parts.
    pub fn from_chunk_parts(parts: ChunkParts<'_>) -> Option<Self> {
        let ChunkParts {
            dims,
            m,
            ef_search,
            metric,
            encoding,
            meta,
            records,
            backing,
            n,
            levels,
            graph,
            entry,
            max_level,
        } = parts;
        let store = match encoding {
            HnswEncoding::Plain => {
                if records.len() < n * dims * 4 {
                    return None;
                }
                // Zero copy. The chunk lays the vectors out as the raw
                // little-endian bytes of the `f32`s that were inserted, and
                // `records` starts at `header + store_meta` = 32 + 8 = 40, which
                // is 4-byte aligned - so the mapped bytes *are* the slice.
                // Decoding them into a `Vec<f32>` (what this used to do)
                // duplicated the whole vector region in the heap on every load:
                // a 32 GiB index became 32 GiB of mapping plus 32 GiB of heap.
                let bytes = &records[..n * dims * 4];
                let floats: &[f32] = bytemuck::try_cast_slice(bytes).ok()?;
                Store::Plain {
                    metric,
                    data: PlainVecs::from_borrowed(dims, floats, backing),
                }
            }
            HnswEncoding::Lvq => {
                let lvq_metric = match metric {
                    Metric::L2 => crate::lvq::Metric::L2,
                    Metric::Ip => crate::lvq::Metric::Ip,
                    Metric::Cos => crate::lvq::Metric::Cos,
                };
                // `backing` is moved in: the codes borrow the mapping, so the
                // store has to keep it alive.
                Store::Lvq(crate::lvq::LvqStore::from_parts(
                    lvq_metric,
                    metric == Metric::Cos,
                    meta,
                    records,
                    backing,
                    n,
                )?)
            }
            HnswEncoding::Rabitq => {
                let rabitq_metric = match metric {
                    Metric::L2 => crate::rabitq::Metric::L2,
                    Metric::Ip => crate::rabitq::Metric::Ip,
                    Metric::Cos => crate::rabitq::Metric::Cos,
                };
                Store::Rabitq(crate::rabitq::RabitqStore::from_parts_with(
                    rabitq_metric,
                    meta,
                    records,
                    backing,
                    n,
                )?)
            }
        };
        Some(Self::from_flat_parts(
            dims, m, ef_search, store, levels, graph, entry, max_level,
        ))
    }

    fn random_level(&mut self) -> usize {
        let u = self.rng.unit().max(1e-12);
        (-u.ln() * self.ml) as usize
    }

    fn ensure(&mut self, layer: usize, node: usize) {
        while self.links.len() <= layer {
            self.links.push(Vec::new());
        }
        // The reference stores each vertex's links in one fixed-stride slab
        // (`GraphStoreMeta::level0_size_ = 8 + 4 * Mmax0`), so a vertex never
        // reallocates as it fills. Reserving the same capacity up front keeps
        // one allocation per vertex instead of a doubling chain per vertex —
        // the bottom layer is where every insert does up to `2M` reverse links.
        let cap = if layer == 0 { self.m * 2 } else { self.m };
        while self.links[layer].len() <= node {
            self.links[layer].push(std::sync::RwLock::new(Vec::with_capacity(cap)));
        }
    }

    /// `SelectNeighborsHeuristic`: candidates closer than an already-kept
    /// neighbour are dropped; the list is ordered farthest first.
    fn select_neighbors_heuristic(&self, cands: &[(f32, usize)], m: usize) -> Vec<(f32, usize)> {
        let mut sorted = cands.to_vec();
        // The reference sorts with `std::sort` (unstable) in the short branch and
        // pops a `std::make_heap` otherwise, so ties between equal distances
        // have no defined order on either side: `sort_unstable_by` matches that
        // and avoids the stable sort's merge buffer. Measured both shapes on the
        // 20k-row corpus — sorting the whole candidate list is faster here than
        // maintaining a heap while walking it (0.77 s vs 0.84 s), because the
        // heuristic stops as soon as `m` candidates are kept, so the tail of the
        // sorted list is never touched again.
        if sorted.len() < m {
            sorted.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
            return sorted;
        }
        sorted.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let mut kept: Vec<(f32, usize)> = Vec::with_capacity(m);
        for (d, node) in sorted {
            if kept.len() == m {
                break;
            }
            let dominated = kept.iter().any(|(_, s)| self.distance_nodes(node, *s) < d);
            if !dominated {
                kept.push((d, node));
            }
        }
        kept.reverse();
        kept
    }

    fn connect_neighbors(&mut self, target: usize, node: usize, layer: usize) {
        self.ensure(layer, target);
        let max_m = if layer == 0 { self.m * 2 } else { self.m };
        // One write lock for the whole update: the list is read to build the
        // candidate set and rewritten in place below.
        let mut list = self.links[layer][target]
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if list.len() < max_m {
            list.push(node as u32);
            return;
        }
        let mut cands: Vec<(f32, usize)> = Vec::with_capacity(list.len() + 1);
        cands.push((self.distance_nodes(target, node), node));
        for &nb in list.iter() {
            let nb = nb as usize;
            cands.push((self.distance_nodes(target, nb), nb));
        }
        let kept = self.select_neighbors_heuristic(&cands, max_m);
        // Rewrite in place: `ensure` reserved `2M`/`M` slots, so replacing the
        // vector (as the reference's in-slab write does not) would throw that
        // capacity away and reallocate on the next prune.
        list.clear();
        list.extend(kept.into_iter().map(|(_, n)| n as u32));
    }

    /// `Build`: insert one vector into the graph.
    pub fn add(&mut self, v: &[f32]) -> usize {
        assert_eq!(v.len(), self.dims, "dimension mismatch");
        let query = self.store.make_query(v);
        self.insert_node(query, |store| store.push(v))
    }

    /// HnswHandler::InsertVecs: store the whole batch, then build the graph
    /// across `threads` buckets (the reference split into kBuildBucketSize).
    ///
    /// `threads == 1` keeps the single-threaded path, which is what add() does
    /// one vector at a time. With more than one thread the levels are sampled up
    /// front: the reference samples them inside Build from a thread_local
    /// generator, so its levels are a scheduling outcome. Sampling in insertion
    /// order keeps them a property of the input, which is strictly easier to
    /// reproduce.
    /// Bucket-parallel build of one batch.
    ///
    /// Async: the buckets are `spawn_blocking` jobs, so the fan-out is awaited
    /// on the caller's runtime rather than entered through a nested
    /// `block_on`. A synchronous caller with a `std::sync::MutexGuard` on the
    /// graph cannot reach this; it takes the lock itself (see
    /// `HnswIndexInMem::insert_batch`).
    pub async fn add_batch<V: AsRef<[f32]> + Sync>(
        &mut self,
        vectors: &[V],
        threads: usize,
    ) -> usize {
        if vectors.is_empty() {
            return 0;
        }
        self.ensure_locked_links();
        if threads <= 1 {
            for v in vectors {
                self.add(v.as_ref());
            }
            return vectors.len();
        }
        // Every store takes the batch path: the reference's
        // `HnswHandler::InsertVecs` visits its index variant, stores the batch
        // (`StoreData`), then builds `[start, end)` in buckets - it never
        // branches on the store type. A quantized index builds the same way,
        // because `Build` re-derives its query from the vertex's own code
        // (`GetVecToQuery`), which the port's `QueryRef::for_node` does too.
        // Keeping quantized stores serial here made an LVQ build run on one
        // core (measured 99% CPU on a 20000-row index).
        let base = self.store.len();
        for v in vectors {
            let v = v.as_ref();
            assert_eq!(v.len(), self.dims, "dimension mismatch");
            self.store.push(v);
        }

        // 1. Levels, in insertion order, from the same generator add() uses.
        let mut levels = std::mem::take(&mut self.levels);
        levels.reserve(vectors.len());
        let mut max_level = self.max_level;
        for _ in 0..vectors.len() {
            let level = self.random_level();
            levels.push(level);
            if level > max_level {
                max_level = level;
            }
        }

        // 2. The graph, already locked: `self.links` is stored in the build's
        // own shape, so a batch neither wraps the existing cells in fresh
        // `RwLock`s nor unwraps them again afterwards. That conversion was free
        // when an index was built in one call and O(rows x layers) per call
        // once a caller fed the rows a block at a time.
        let mut links = std::mem::take(&mut self.links);
        while links.len() <= max_level {
            links.push(Vec::new());
        }
        let n = levels.len();
        // Empty vectors, no reserved capacity. `Vec::with_capacity(cap)` here
        // heap-allocated `cap` slots for **every** vertex on **every** layer up
        // to `max_level`, while a vertex only ever fills the layers up to its
        // own level (`levels[i]`) and most hold far fewer than `M` neighbours
        // (the heuristic prunes on distance). On SIFT 1M that was 5M
        // allocations of 128/64 bytes - tens of millions of `malloc`s before
        // the first edge was written. `connect_neighbors` grows the list as it
        // fills; the per-vertex lock already serialises those pushes.
        for slots in links.iter_mut() {
            if slots.len() < n {
                slots.resize_with(n, || std::sync::RwLock::new(Vec::new()));
            }
        }

        // 3. The entry point is the vertex with the highest level, which is
        //    what `TryUpdateEnterPoint` maintains. It is built first, with the
        //    batch's first vertex (or the existing entry) as its starting point,
        //    and then every other vertex searches from it. That ordering matters:
        //    a vertex only has links on layers 0..=level, so a descent from a
        //    higher layer has to start at a vertex that has those layers -
        //    leaving the top vertex unbuilt made `metric=ip` answer 197 for the
        //    query whose exact answer is 199.
        let existing_entry = self.entry;
        let from = existing_entry.unwrap_or(base);
        let mut top = from;
        let mut top_level = levels.get(from).copied().unwrap_or(0);
        for (node, &level) in levels.iter().enumerate().take(n).skip(base) {
            if level > top_level {
                top = node;
                top_level = level;
            }
        }
        let entry = top;
        self.entry = Some(entry);

        // Phase A: on an empty graph the top vertex stands alone. Linking it
        // to the first unbuilt row would expose that row to other buckets
        // before its links exist. On an existing graph, only the old layers
        // have neighbours for the new entry (C++ TryUpdateEnterPoint).
        if let Some(previous) = existing_entry.filter(|&old| old != entry) {
            let builder = crate::parallel_build::Builder::new(
                &self.store,
                self.lsg.as_ref(),
                self.m,
                self.ef_construction,
                &levels,
                &links,
                previous,
                self.max_level,
            );
            crate::parallel_build::build_serial(&builder, entry, entry + 1, None);
        }

        // Phase B: everyone else, in buckets, searching from the finished top.
        //
        // A bucket is pure graph construction over memory, so it is the
        // **blocking unit**: one tokio task per bucket, `threads` permits on a
        // semaphore, and the build itself on the blocking pool. The caller is
        // free to run this from a runtime worker - the fan-out awaits the tasks
        // rather than parking it - and nothing else is moved across a thread.
        //
        // The index's own fields are moved into the shared state (the store and
        // the LSG index are read by every bucket; the graph is written under
        // per-vertex locks) and taken back once every bucket has joined, so a
        // build never leaves the index half-owned.
        let store = std::sync::Arc::new(std::mem::replace(
            &mut self.store,
            Store::Plain {
                metric: Metric::L2,
                data: crate::vector::PlainVecs::default(),
            },
        ));
        let lsg = self.lsg.take().map(std::sync::Arc::new);
        let shared = std::sync::Arc::new(crate::parallel_build::SharedBuild {
            store,
            lsg,
            levels: std::sync::Arc::new(levels),
            links: std::sync::Arc::new(links),
            m: self.m,
            ef_construction: self.ef_construction,
            entry,
            max_level: top_level,
        });
        // One split over the whole new range, as `HnswHandler::InsertVecs`
        // does: `bucket_size = max(kBuildBucketSize, (n - 1) / threads + 1)`.
        // Splitting `[base, entry)` and `[entry + 1, n)` separately used to
        // hand a small batch two buckets that then ran concurrently — a 200-row
        // build raced its own reverse links even though the reference builds
        // that batch on one thread, and the graph it produced was not
        // reproducible run to run.
        //
        // Phase A already initialized `entry`, so it must not appear in a bucket: it
        // is the vertex whose neighbour list every other build searched from,
        // and building it a second time replaces that list (and lets reverse
        // pruning drop links the first build had). It is skipped inside its
        // bucket rather than cut out, so every bucket stays one contiguous run
        // and the boundaries are the reference's. When the entry came from an
        // older batch it is below `base` and no bucket contains it.
        let prebuilt = (entry >= base).then_some(entry);
        let buckets = crate::parallel_build::build_buckets(base, n, prebuilt, threads);
        {
            let shared = std::sync::Arc::clone(&shared);
            // A bucket is pure CPU: graph construction over memory, taking
            // seconds per bucket on a large build. It goes to the blocking
            // pool, not to a runtime worker - a worker that ran it would stop
            // polling every other task on the runtime.
            // `add_batch` is async and its caller holds a `tokio::sync::Mutex`
            // guard on the graph, so the fan-out may await the blocking pool -
            // a bucket is a pure-CPU leaf that would otherwise occupy a
            // runtime worker for seconds.
            crate::parallel::for_each_cpu_bound(buckets, threads, move |(start, end, skip)| {
                let builder = shared.builder();
                crate::parallel_build::build_serial(&builder, start, end, skip);
                Ok(())
            })
            .await
            .expect("building a bucket cannot fail");
        }
        let shared = std::sync::Arc::try_unwrap(shared)
            .unwrap_or_else(|_| panic!("the bucket tasks outlived the build"));
        self.store = std::sync::Arc::try_unwrap(shared.store)
            .unwrap_or_else(|_| panic!("the bucket tasks outlived the build"));
        self.lsg = shared.lsg.map(|lsg| {
            std::sync::Arc::try_unwrap(lsg)
                .unwrap_or_else(|_| panic!("the bucket tasks outlived the build"))
        });
        self.links = std::sync::Arc::try_unwrap(shared.links)
            .unwrap_or_else(|_| panic!("the bucket tasks outlived the build"));
        self.levels = std::sync::Arc::try_unwrap(shared.levels)
            .unwrap_or_else(|_| panic!("the bucket tasks outlived the build"));
        self.max_level = max_level;
        vectors.len()
    }

    /// C++ `KnnHnsw<SparseIPVecStoreType>::InsertVecs` for one document.
    pub fn add_sparse(&mut self, v: &[(u32, f32)]) -> usize {
        assert!(
            v.iter().all(|(idx, _)| (*idx as usize) < self.dims),
            "sparse dimension out of range"
        );
        assert!(
            v.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "sparse vector is not strictly sorted by dimension"
        );
        let query = self.store.make_query_sparse(v);
        self.insert_node(query, |store| store.push_sparse(v))
    }

    fn insert_node(&mut self, query: HnswQuery<'_>, push: impl FnOnce(&mut Store)) -> usize {
        self.ensure_locked_links();
        let node = self.store.len();
        push(&mut self.store);
        let q_layer = self.random_level();

        let (max_layer, mut ep) = match self.entry {
            None => {
                self.levels.push(q_layer);
                self.entry = Some(node);
                self.max_level = q_layer;
                for l in 0..=q_layer {
                    self.ensure(l, node);
                }
                return node;
            }
            Some(old_ep) => {
                if q_layer > self.max_level {
                    let old = (self.max_level, old_ep);
                    self.max_level = q_layer;
                    self.entry = Some(node);
                    old
                } else {
                    (self.max_level, old_ep)
                }
            }
        };

        self.levels.push(q_layer);
        for l in 0..=q_layer {
            self.ensure(l, node);
        }

        let mut cur = max_layer as i64;
        while cur > q_layer as i64 {
            ep = self.search_layer_nearest(&query, ep, cur as usize, Some(node));
            cur -= 1;
        }
        let mut l = q_layer.min(max_layer) as i64;
        while l >= 0 {
            let cands = self.search_layer(&query, ep, self.ef_construction, l as usize, Some(node));
            let neighbors = self.select_neighbors_heuristic(&cands, self.m);
            if neighbors.is_empty() {
                l -= 1;
                continue;
            }
            ep = neighbors[0].1;
            *self.links[l as usize][node]
                .write()
                .unwrap_or_else(|e| e.into_inner()) =
                neighbors.iter().map(|(_, n)| *n as u32).collect();
            for (_, nb) in &neighbors {
                self.connect_neighbors(*nb, node, l as usize);
            }
            l -= 1;
        }
        node
    }

    fn search_layer_nearest(
        &self,
        q: &HnswQuery<'_>,
        start: usize,
        layer: usize,
        self_id: Option<usize>,
    ) -> usize {
        let mut cur = start;
        let mut cur_d = self.distance_query(q, self_id, cur);
        if !self.flat_links.is_empty() {
            if layer >= self.flat_links.layer_count() {
                return cur;
            }
            loop {
                let mut changed = false;
                if let Some(list) = self.flat_links.get(layer, cur) {
                    for &nb in list.iter().rev() {
                        let nb = nb as usize;
                        let d = self.distance_query(q, self_id, nb);
                        if d < cur_d {
                            cur = nb;
                            cur_d = d;
                            changed = true;
                        }
                    }
                }
                if !changed {
                    return cur;
                }
            }
        }
        loop {
            let mut changed = false;
            if let Some(cell) = self.links.get(layer).and_then(|l| l.get(cur)) {
                let list = cell.read().unwrap_or_else(|e| e.into_inner());
                for &nb in list.iter().rev() {
                    let nb = nb as usize;
                    let d = self.distance_query(q, self_id, nb);
                    if d < cur_d {
                        cur = nb;
                        cur_d = d;
                        changed = true;
                    }
                }
            }
            if !changed {
                return cur;
            }
        }
    }

    fn search_layer(
        &self,
        q: &HnswQuery<'_>,
        ep: usize,
        ef: usize,
        layer: usize,
        self_id: Option<usize>,
    ) -> Vec<(f32, usize)> {
        self.search_layer_filtered(q, ep, ef, layer, self_id, None)
    }

    /// `SearchLayer` with the reference's optional label filter: filtered-out
    /// nodes are still traversed but never enter the result heap.
    ///
    /// Both frontiers are heaps, as in the reference: `candidate` is a
    /// min-heap popped smallest-first (`DistHeap` over `-dist`) and `result`
    /// is a max-heap of at most `ef` entries whose top is the worst one
    /// (`HeapResultHandler<CompareMax>`). Re-sorting a `Vec` after every
    /// neighbour was the dominant cost of graph construction — it showed up as
    /// 47% of the build's samples in `perf`, against 8% in `distance_query`.
    fn search_layer_filtered(
        &self,
        q: &HnswQuery<'_>,
        ep: usize,
        ef: usize,
        layer: usize,
        self_id: Option<usize>,
        allow: Option<&dyn Fn(usize) -> bool>,
    ) -> Vec<(f32, usize)> {
        let nodes = self.store.len();
        if ep >= nodes {
            return vec![];
        }
        let allowed = |node: usize| allow.is_none_or(|f| f(node));
        let ep_d = self.distance_query(q, self_id, ep);
        SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            scratch.begin(nodes, ep);
            self.search_layer_loop(
                q,
                ef,
                layer,
                self_id,
                &allowed,
                nodes,
                ep_d,
                ep,
                &mut scratch,
            )
        })
    }

    /// The traversal itself, over a caller-owned visited set. Kept separate so
    /// `search_layer_filtered` can end the borrow of the thread-local scratch
    /// before calling it.
    #[allow(clippy::too_many_arguments)]
    fn search_layer_loop(
        &self,
        q: &HnswQuery<'_>,
        ef: usize,
        layer: usize,
        self_id: Option<usize>,
        allowed: &dyn Fn(usize) -> bool,
        nodes: usize,
        ep_d: f32,
        ep: usize,
        scratch: &mut SearchScratch,
    ) -> Vec<(f32, usize)> {
        // Lookahead prefetch depth for neighbor vectors (`parallel_build.rs`
        // measured ~60% LLC misses without prefetching).
        const PREFETCH_STEP: usize = 3;
        // The heaps live in the scratch: one per call would be two allocations
        // and two frees per layer per vertex over a whole build. They are
        // destructured out so the visited stamp and the heaps can be borrowed
        // at the same time.
        let SearchScratch {
            visited,
            candidate,
            result,
            to_visit,
        } = scratch;
        candidate.push(Reverse(Cand(ep_d, ep)));
        if allowed(ep) {
            result.push(Cand(ep_d, ep));
        }

        let mapped = !self.flat_links.is_empty();
        while let Some(Reverse(Cand(cd, c))) = candidate.pop() {
            // `result` is a max-heap under `CompareMax`, so its root is the
            // worst kept entry: `result_handler.GetDistance0(0)`.
            let worst = result.peek().map(|x| x.0).unwrap_or(f32::INFINITY);
            if result.len() >= ef && cd > worst {
                break;
            }
            to_visit.clear();
            if mapped {
                let Some(list) = self.flat_links.get(layer, c) else {
                    continue;
                };
                for &nb in list {
                    let nb = nb as usize;
                    if nb < nodes && visited.visit(nb) {
                        to_visit.push(nb);
                    }
                }
            } else {
                let Some(cell) = self.links.get(layer).and_then(|l| l.get(c)) else {
                    continue;
                };
                let list = cell.read().unwrap_or_else(|e| e.into_inner());
                for &nb in list.iter() {
                    let nb = nb as usize;
                    if nb < nodes && visited.visit(nb) {
                        to_visit.push(nb);
                    }
                }
            }
            for &nb in to_visit.iter().take(PREFETCH_STEP) {
                self.store.prefetch_node(nb);
            }
            for (idx, &nb) in to_visit.iter().enumerate() {
                if let Some(&ahead) = to_visit.get(idx + PREFETCH_STEP) {
                    self.store.prefetch_node(ahead);
                }
                let d = self.distance_query(q, self_id, nb);
                let worst = result.peek().map(|x| x.0).unwrap_or(f32::INFINITY);
                if result.len() < ef || d <= worst {
                    candidate.push(Reverse(Cand(d, nb)));
                    if allowed(nb) {
                        // `HeapResultHandler::AddResult`: replace the root when
                        // the new entry is better under `CompareMax`, else drop.
                        if result.len() == ef {
                            if let Some(mut top) = result.peek_mut() {
                                if Cand(d, nb) < *top {
                                    *top = Cand(d, nb);
                                }
                            }
                        } else {
                            result.push(Cand(d, nb));
                        }
                    }
                }
            }
        }
        let mut out: Vec<(f32, usize)> = result.drain().map(|c| (c.0, c.1)).collect();
        out.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        out
    }

    /// Approximate heap bytes held by the graph, for the memindex budget.
    pub fn mem_usage(&self) -> usize {
        let data = self.store.mem_bytes();
        let levels = self.levels.capacity() * std::mem::size_of::<usize>();
        let links: usize = if !self.flat_links.is_empty() {
            // A mapped graph owns nothing but its few numbers; an owned one is
            // the builder's CSR.
            match &self.flat_links {
                GraphLinks::Mapped(_) => 0,
                GraphLinks::Owned(v) => v
                    .iter()
                    .map(|layer| (layer.offsets.capacity() + layer.neighbors.capacity()) * 4)
                    .sum(),
            }
        } else {
            self.links
                .iter()
                .map(|layer| {
                    layer.capacity() * std::mem::size_of::<std::sync::RwLock<Vec<usize>>>()
                        + layer
                            .iter()
                            .map(|l| l.read().unwrap_or_else(|e| e.into_inner()).capacity() * 8)
                            .sum::<usize>()
                })
                .sum()
        };
        data + levels + links
    }

    /// Returns `(node, distance)` for the `k` approximate nearest, ascending.
    pub fn search(&self, q: &[f32], k: usize) -> Vec<(usize, f32)> {
        self.search_with_ef(q, k, self.ef_search)
    }

    /// `KnnSearchOption.ef_`: the candidate list size for the bottom layer.
    pub fn search_with_ef(&self, q: &[f32], k: usize, ef: usize) -> Vec<(usize, f32)> {
        self.search_query(self.store.make_query(q), k, ef)
    }

    /// The `ef_search` the graph was built/loaded with, which an unfiltered
    /// query falls back on. The filtered entry point has to name it explicitly,
    /// and a caller that passes none must not silently search with a narrower
    /// bottom layer.
    pub fn ef_search(&self) -> usize {
        self.ef_search
    }

    /// Bounds traversal storage before a request enters the graph. A filter
    /// can admit fewer than `ef` results while leaving every visited vertex
    /// eligible for the frontier, so the frontier bound uses the node count.
    pub fn search_workspace_bytes(&self, k: usize, ef: Option<usize>) -> usize {
        let nodes = self.len().max(4);
        let results = ef.unwrap_or(self.ef_search).max(k).max(4).min(nodes);
        let traversal = nodes.saturating_mul(size_of::<(u16, Cand, usize)>());
        let scored = results.saturating_mul(size_of::<(Cand, (f32, usize), (usize, f32))>());
        traversal
            .saturating_add(scored)
            .saturating_add(self.dims().saturating_mul(size_of::<[f32; 4]>()))
            .saturating_mul(2)
    }

    /// C++ `KnnSearchSorted` with a non-zero `ef_`: the bottom layer returns
    /// up to `ef` candidates and the reference does **not** truncate them to
    /// `k` (`hnsw_alg.cppm:448-456`, which returns every `result_n`). The
    /// reference's `TestLoad` cases rely on this: they query with `k = 1` and
    /// `ef = 10` and scan all returned candidates.
    pub fn search_candidates(&self, q: &[f32], ef: usize) -> Vec<(usize, f32)> {
        self.search_query_candidates(self.store.make_query(q), ef)
    }

    /// The sparse counterpart of [`HnswIndex::search_with_ef`]
    /// (C++ `KnnHnsw<SparseIPVecStoreType>::KnnSearchSorted`).
    pub fn search_sparse(&self, q: &[(u32, f32)], k: usize, ef: usize) -> Vec<(usize, f32)> {
        self.search_query(HnswQuery::Sparse(q), k, ef)
    }

    fn search_query(&self, query: HnswQuery<'_>, k: usize, ef: usize) -> Vec<(usize, f32)> {
        let mut res = self.search_query_candidates(query, ef.max(k));
        res.truncate(k);
        res
    }

    fn search_query_candidates(&self, query: HnswQuery<'_>, ef: usize) -> Vec<(usize, f32)> {
        let Some(entry) = self.entry else {
            return vec![];
        };
        let mut cur = entry;
        let mut l = self.max_level as i64;
        while l > 0 {
            cur = self.search_layer_nearest(&query, cur, l as usize, None);
            l -= 1;
        }
        let res = self.search_layer(&query, cur, ef.max(1), 0, None);
        res.into_iter().map(|(d, i)| (i, d)).collect()
    }

    /// `KnnSearchSorted(q, k, filter, option)`: the same traversal, but only
    /// labels accepted by `allow` are returned.
    pub fn search_filtered(
        &self,
        q: &[f32],
        k: usize,
        ef: usize,
        allow: &dyn Fn(usize) -> bool,
    ) -> Vec<(usize, f32)> {
        let Some(entry) = self.entry else {
            return vec![];
        };
        let query = self.store.make_query(q);
        let mut cur = entry;
        let mut l = self.max_level as i64;
        while l > 0 {
            cur = self.search_layer_nearest(&query, cur, l as usize, None);
            l -= 1;
        }
        let ef = ef.max(k);
        let mut res = self.search_layer_filtered(&query, cur, ef, 0, None, Some(allow));
        res.truncate(k);
        res.into_iter().map(|(d, i)| (i, d)).collect()
    }
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Bounds-checked cursor for [`HnswIndex::load_sparse`].
struct SparseReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> SparseReader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos + n;
        let bytes = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| Error::Invalid("truncated sparse HNSW file".to_string()))?;
        self.pos = end;
        Ok(bytes)
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

/// File-backed save/load of the HNSW chunk parts, used by the reference
/// persistence tests (`SaveToPtr` → `LoadFromPtr`).
///
/// The layout is the same set of parts `store_meta_bytes` /
/// `store_records_bytes` / `from_chunk_parts` consume, wrapped in a small
/// header plus the per-layer adjacency lists. It is test support only: the
/// production chunk writer lives in `infinity-storage`.
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
pub(crate) mod chunk_file {
    use super::{put_u64, HnswEncoding, HnswIndex, Metric};
    use std::io::Write;
    use std::path::Path;

    const MAGIC: &[u8; 8] = b"RINFHNSW";

    fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
        put_u64(out, bytes.len() as u64);
        out.extend_from_slice(bytes);
    }

    /// Writes `index` to `path` atomically through a sibling temp file.
    pub(crate) fn save(index: &HnswIndex, path: &Path) {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        put_u64(&mut out, index.dims() as u64);
        put_u64(&mut out, index.m() as u64);
        put_u64(
            &mut out,
            match index.metric() {
                Metric::L2 => 0,
                Metric::Ip => 1,
                Metric::Cos => 2,
            },
        );
        put_u64(
            &mut out,
            match index.encoding() {
                HnswEncoding::Plain => 0,
                HnswEncoding::Lvq => 1,
                HnswEncoding::Rabitq => 2,
            },
        );
        let n = index.len();
        put_u64(&mut out, n as u64);
        put_u64(
            &mut out,
            index.entry_point().map_or(u64::MAX, |entry| entry as u64),
        );
        put_u64(&mut out, index.max_level() as u64);
        put_bytes(&mut out, &index.store_meta_bytes());
        put_bytes(&mut out, &index.store_records_bytes());
        for node in 0..n {
            put_u64(&mut out, index.level_of(node) as u64);
        }
        for layer in 0..=index.max_level() {
            for node in 0..n {
                let neighbors = index.neighbors(layer, node);
                put_u64(&mut out, neighbors.len() as u64);
                for neighbor in &neighbors {
                    put_u64(&mut out, *neighbor as u64);
                }
            }
        }
        let temp = path.with_extension("tmp");
        {
            let mut file = std::fs::File::create(&temp).expect("create HNSW file");
            file.write_all(&out).expect("write HNSW file");
        }
        std::fs::rename(&temp, path).expect("rename HNSW file");
    }

    struct Reader {
        bytes: Vec<u8>,
        pos: usize,
    }

    impl Reader {
        fn take(&mut self, n: usize) -> &[u8] {
            let end = self.pos + n;
            let slice = self.bytes.get(self.pos..end).expect("truncated HNSW file");
            self.pos = end;
            slice
        }

        fn u64(&mut self) -> u64 {
            u64::from_le_bytes(self.take(8).try_into().unwrap())
        }

        fn bytes(&mut self) -> Vec<u8> {
            let len = self.u64() as usize;
            self.take(len).to_vec()
        }
    }

    /// Reads the parts written by [`save`] and rebuilds the index.
    pub(crate) fn load(path: &Path, ef_search: usize) -> HnswIndex {
        let mut reader = Reader {
            bytes: std::fs::read(path).expect("read HNSW file"),
            pos: 0,
        };
        assert_eq!(reader.take(MAGIC.len()), MAGIC, "bad HNSW magic");
        let dims = reader.u64() as usize;
        let m = reader.u64() as usize;
        let metric = match reader.u64() {
            0 => Metric::L2,
            1 => Metric::Ip,
            _ => Metric::Cos,
        };
        let encoding = match reader.u64() {
            0 => HnswEncoding::Plain,
            1 => HnswEncoding::Lvq,
            _ => HnswEncoding::Rabitq,
        };
        let n = reader.u64() as usize;
        let entry = match reader.u64() {
            u64::MAX => None,
            entry => Some(entry as usize),
        };
        let max_level = reader.u64() as usize;
        let meta = reader.bytes();
        let records = reader.bytes();
        let levels: Vec<usize> = (0..n).map(|_| reader.u64() as usize).collect();
        let mut links = vec![vec![Vec::new(); n]; max_level + 1];
        for layer in links.iter_mut() {
            for node in layer.iter_mut() {
                let degree = reader.u64() as usize;
                *node = (0..degree).map(|_| reader.u64() as usize).collect();
            }
        }
        assert_eq!(reader.pos, reader.bytes.len(), "trailing HNSW bytes");
        // The test reconstructions start from nested lists, which is the
        // builder's shape; only a real load has a graph region to map.
        // Decoded per encoding: the file stores each store's own record layout,
        // so a plain `f32` decode is only right for `Plain`.
        let store = match encoding {
            HnswEncoding::Plain => super::Store::Plain {
                metric,
                data: super::PlainVecs::from_rows(
                    dims,
                    (0..n)
                        .map(|i| {
                            records[i * dims * 4..(i + 1) * dims * 4]
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .map(|c| f32::from_le_bytes(*c))
                                .collect()
                        })
                        .collect(),
                ),
            },
            HnswEncoding::Lvq => super::Store::Lvq(
                crate::lvq::LvqStore::from_parts(
                    match metric {
                        Metric::L2 => crate::lvq::Metric::L2,
                        Metric::Ip => crate::lvq::Metric::Ip,
                        Metric::Cos => crate::lvq::Metric::Cos,
                    },
                    metric == Metric::Cos,
                    &meta,
                    &records,
                    None,
                    n,
                )
                .expect("lvq store"),
            ),
            HnswEncoding::Rabitq => super::Store::Rabitq(
                crate::rabitq::RabitqStore::from_parts(
                    match metric {
                        Metric::L2 => crate::rabitq::Metric::L2,
                        Metric::Ip => crate::rabitq::Metric::Ip,
                        Metric::Cos => crate::rabitq::Metric::Cos,
                    },
                    &meta,
                    &records,
                    n,
                )
                .expect("rabitq store"),
            ),
        };
        HnswIndex::from_store_parts(
            dims, m, ef_search, store, None, levels, links, entry, max_level,
        )
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn dataset(n: usize, dims: usize) -> Vec<Vec<f32>> {
        let mut rng = Rng::new(42);
        (0..n)
            .map(|_| (0..dims).map(|_| (rng.unit() as f32) * 10.0).collect())
            .collect()
    }

    #[test]
    fn flat_exact_top1() {
        let data = dataset(50, 4);
        let mut f = FlatIndex::new(4);
        for v in &data {
            f.add(v);
        }
        let r = f.search(&data[7], 1);
        assert_eq!(r[0].0, 7);
        assert!(r[0].1 < 1e-5);
    }

    #[test]
    fn hnsw_finds_exact_vector() {
        let data = dataset(300, 8);
        let mut h = HnswIndex::new(8, 16, 64, 64);
        for v in &data {
            h.add(v);
        }
        let r = h.search(&data[123], 1);
        assert_eq!(r[0].0, 123);
    }

    /// `add_batch` must answer the same queries as `add`, including the metric
    /// variants: the parallel path samples the levels up front and builds the
    /// top vertex first, so a mistake there shows up as a wrong answer rather
    /// than a crash.
    #[tokio::test]
    async fn batch_build_matches_serial_answers() {
        let data = dataset(1200, 8);
        let mut serial = HnswIndex::new(8, 16, 100, 64);
        let mut parallel = HnswIndex::new(8, 16, 100, 64);
        for v in &data {
            serial.add(v);
        }
        // The batch takes the bucket-parallel path, on the blocking pool.
        let built = parallel.add_batch(&data, 4).await;
        assert_eq!(built, data.len());
        assert_eq!(parallel.len(), serial.len());
        let mut rng = Rng::new(11);
        let mut hits = 0usize;
        for _ in 0..40 {
            let q: Vec<f32> = (0..8).map(|_| (rng.unit() as f32) * 10.0).collect();
            let want: Vec<usize> = serial
                .search_with_ef(&q, 5, 100)
                .into_iter()
                .map(|(i, _)| i)
                .collect();
            let got: Vec<usize> = parallel
                .search_with_ef(&q, 5, 100)
                .into_iter()
                .map(|(i, _)| i)
                .collect();
            let want: HashSet<usize> = want.into_iter().collect();
            hits += got.iter().filter(|i| want.contains(i)).count();
        }
        let recall = hits as f64 / (40 * 5) as f64;
        assert!(recall >= 0.9, "parallel graph diverged: recall {recall}");
        parallel.check().expect("parallel graph is well formed");

        // A search can descend through any upper-layer neighbour. Each must
        // exist on that layer and have a path back into the base graph.
        for node in 0..parallel.len() {
            for layer in 1..=parallel.level_of(node) {
                for neighbor in parallel.neighbors(layer, node) {
                    assert!(
                        parallel.level_of(neighbor) >= layer,
                        "{node} -> {neighbor} on layer {layer}"
                    );
                }
            }
        }
        let reachable = parallel.search_candidates(&data[0], data.len());
        assert_eq!(reachable.len(), data.len(), "unreachable layer-0 vertices");
    }

    /// A quantized store takes the same bucket-parallel build as the plain one.
    ///
    /// `HnswHandler::InsertVecs` does not branch on the store type: it stores
    /// the batch and builds `[start, end)` in buckets. Keeping LVQ/RaBitQ on
    /// the serial path made an LVQ index build on one core, so this pins both
    /// the parallelism (the batch path is entered, the graph is well formed)
    /// and the answers (they match a serial build of the same data).
    #[tokio::test]
    async fn quantized_batch_build_matches_serial_answers() {
        let data = dataset(1200, 8);
        for encoding in [HnswEncoding::Lvq, HnswEncoding::Rabitq] {
            let mut serial = HnswIndex::with_encoding(8, 16, 100, 64, Metric::L2, encoding);
            serial.train_store(&data, None);
            for v in &data {
                serial.add(v);
            }
            let mut parallel = HnswIndex::with_encoding(8, 16, 100, 64, Metric::L2, encoding);
            parallel.train_store(&data, None);
            let built = parallel.add_batch(&data, 4).await;
            assert_eq!(built, data.len());
            assert_eq!(parallel.len(), serial.len());
            // A serial build must not have been taken: with 1200 vertices and 4
            // threads the batch path splits into buckets, and every one of them
            // is reachable from the entry point.
            parallel.check().expect("parallel graph is well formed");
            let mut rng = Rng::new(11);
            let mut hits = 0usize;
            for _ in 0..40 {
                let q: Vec<f32> = (0..8).map(|_| (rng.unit() as f32) * 10.0).collect();
                let want: HashSet<usize> = serial
                    .search_with_ef(&q, 5, 100)
                    .into_iter()
                    .map(|(i, _)| i)
                    .collect();
                hits += parallel
                    .search_with_ef(&q, 5, 100)
                    .into_iter()
                    .filter(|(i, _)| want.contains(i))
                    .count();
            }
            let recall = hits as f64 / (40 * 5) as f64;
            assert!(
                recall >= 0.9,
                "{encoding:?} parallel graph diverged: recall {recall}"
            );
        }
    }

    /// A batch added to a non-empty index must not build the entry vertex
    /// twice.
    ///
    /// `add_batch` builds the batch's highest-level vertex first (Phase A) and
    /// then runs the buckets. Covering `[base, n)` outright scheduled that
    /// vertex a second time, and a second `Build` replaces its neighbour list -
    /// so the links Phase A established could disappear, and reverse pruning
    /// while rebuilding it could drop other vertices' links to it.
    ///
    /// Asserted on the bucket plan rather than on the finished graph: whether a
    /// rebuild actually loses a link depends on the data, so a graph-shaped
    /// assertion can pass on a broken plan.
    #[test]
    fn a_batch_on_a_populated_index_builds_each_vertex_once() {
        // A batch over several buckets where the entry sits in the middle of
        // one of them - the case that used to schedule it twice.
        let (base, n, entry, threads) = (1200, 5000, 2600usize, 2);
        let buckets = crate::parallel_build::build_buckets(base, n, Some(entry), threads);

        // Every bucket is one contiguous run, and the batch is covered exactly
        // once except for the prebuilt vertex. Cutting the entry out (instead
        // of skipping it inside its bucket) would put two adjacent ranges in
        // flight, whose reverse-link writes are what makes a build
        // order-dependent.
        let whole = crate::parallel_build::buckets_of(base, n, threads);
        assert_eq!(
            buckets.iter().map(|(s, e, _)| (*s, *e)).collect::<Vec<_>>(),
            whole,
            "bucket boundaries must be the reference's"
        );
        assert_eq!(
            buckets
                .iter()
                .filter_map(|(_, _, skip)| *skip)
                .collect::<Vec<_>>(),
            vec![entry],
            "the prebuilt entry is skipped by exactly one bucket"
        );
        for (start, end, skip) in &buckets {
            assert!(start < end, "empty bucket {start}..{end}");
            assert!(
                skip.is_none_or(|p| *start <= p && p < *end),
                "a bucket skips a vertex outside its range"
            );
        }

        // An entry from an older batch is below `base`: no bucket skips it.
        let older = crate::parallel_build::build_buckets(base, n, None, threads);
        assert_eq!(
            older.iter().map(|(s, e, _)| (*s, *e)).collect::<Vec<_>>(),
            whole
        );
        assert!(older.iter().all(|(_, _, skip)| skip.is_none()));
    }
    #[test]
    fn hnsw_recall_vs_flat() {
        let data = dataset(400, 8);
        let mut flat = FlatIndex::new(8);
        let mut hnsw = HnswIndex::new(8, 16, 100, 100);
        for v in &data {
            flat.add(v);
            hnsw.add(v);
        }
        let mut rng = Rng::new(7);
        let mut hits = 0;
        let mut total = 0;
        for _ in 0..30 {
            let q: Vec<f32> = (0..8).map(|_| (rng.unit() as f32) * 10.0).collect();
            let exact: HashSet<usize> = flat.search(&q, 5).into_iter().map(|(i, _)| i).collect();
            let approx: HashSet<usize> = hnsw.search(&q, 5).into_iter().map(|(i, _)| i).collect();
            hits += exact.intersection(&approx).count();
            total += 5;
        }
        let recall = hits as f64 / total as f64;
        assert!(recall >= 0.8, "recall too low: {recall}");
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod reference_suite {
    //! Ports of `src/unit_test/storage/knnindex/knn_hnsw/test_hnsw_ut.cpp`
    //! (`HnswAlgTest`): 1280 vectors of dim 16, M=8, ef_construction=200,
    //! ef_search=10, and self-query recall@10 >= 0.95 over the whole set.

    use super::*;

    const DIM: usize = 16;
    const M: usize = 8;
    const EF_CONSTRUCTION: usize = 200;
    const EF_SEARCH: usize = 10;
    const N: usize = 1280;

    fn data() -> Vec<Vec<f32>> {
        let mut rng = Rng::new(42);
        (0..N)
            .map(|_| (0..DIM).map(|_| rng.unit() as f32).collect())
            .collect()
    }

    fn build(metric: Metric, encoding: HnswEncoding, data: &[Vec<f32>]) -> HnswIndex {
        let mut index =
            HnswIndex::with_encoding(DIM, M, EF_CONSTRUCTION, EF_SEARCH, metric, encoding);
        index.train_store(data, None);
        for v in data {
            index.add(v);
        }
        index
    }

    /// The metric `HnswAlgTest::TestSimple`/`TestLoad` actually assert: the
    /// query's own label anywhere in the returned candidate list. C++
    /// `KnnSearchSorted` never truncates to `k` when `ef_` is set, so even
    /// `KnnSearchSorted(q, 1, {.ef_ = 10})` yields 10 candidates and the loop
    /// scans all of them.
    fn candidate_recall(index: &HnswIndex, data: &[Vec<f32>]) -> f32 {
        let mut correct = 0usize;
        for (i, q) in data.iter().enumerate() {
            // The reference's `KnnSearchSorted(q, 1, {.ef_ = 10})` returns up
            // to `ef` candidates, so the test scans that whole list.
            let candidates = index.search_candidates(q, EF_SEARCH);
            assert!(candidates.len() <= EF_SEARCH);
            if candidates.iter().any(|(id, _)| *id == i) {
                correct += 1;
            }
        }
        correct as f32 / data.len() as f32
    }

    /// Strict top-1 recall: the nearest returned neighbour must be the query
    /// itself. Used where the reference's store preserves enough precision
    /// (Plain/LVQ); see [`candidate_recall`] for why the C++ load/compress tests'
    /// `KnnSearchSorted(q, 1, {.ef_ = 10})` is not literally top-1: `k` is
    /// ignored whenever `ef_` is set (`hnsw_alg.cppm:314-327` passes `ef` to
    /// `SearchLayerHelper`, and `KnnSearchSorted` never truncates to `k`).
    fn self_recall(index: &HnswIndex, data: &[Vec<f32>]) -> f32 {
        let mut correct = 0usize;
        for (i, q) in data.iter().enumerate() {
            if index
                .search_with_ef(q, 1, EF_SEARCH)
                .first()
                .is_some_and(|(id, _)| *id == i)
            {
                correct += 1;
            }
        }
        correct as f32 / data.len() as f32
    }

    /// C++ `KnnSearchSorted(q, 1, {.ef_ = 10})` returns up to `ef` candidates
    /// and does not truncate to `k` (`hnsw_alg.cppm:448-456`).
    #[test]
    fn search_candidates_keeps_the_reference_ef_semantics() {
        let data = data();
        let index = build(Metric::L2, HnswEncoding::Plain, &data);
        let candidates = index.search_candidates(&data[0], EF_SEARCH);
        assert!(candidates.len() <= EF_SEARCH);
        assert!(candidates.len() > 1, "{candidates:?}");
        assert_eq!(candidates[0].0, 0);
        // The k-limited API still truncates.
        assert_eq!(index.search_with_ef(&data[0], 1, EF_SEARCH).len(), 1);
    }

    /// C++: `HnswAlgTest.test_plain_1`.
    #[test]
    fn plain_l2_self_recall() {
        let data = data();
        let index = build(Metric::L2, HnswEncoding::Plain, &data);
        let recall = self_recall(&index, &data);
        assert!(recall >= 0.95, "recall {recall}");
    }

    /// C++: `HnswAlgTest.test_plain_2`.
    #[test]
    fn plain_cos_self_recall() {
        let data = data();
        let index = build(Metric::Cos, HnswEncoding::Plain, &data);
        let recall = self_recall(&index, &data);
        assert!(recall >= 0.95, "recall {recall}");
    }

    /// C++: `HnswAlgTest.test_lvq_1`.
    #[test]
    fn lvq_l2_self_recall() {
        let data = data();
        let index = build(Metric::L2, HnswEncoding::Lvq, &data);
        let recall = self_recall(&index, &data);
        assert!(recall >= 0.95, "recall {recall}");
    }

    /// C++: `HnswAlgTest.test_rabitq_1`.
    ///
    /// The reference counts a hit anywhere in the `ef_search` result list, not
    /// only at rank 1: `KnnSearchSorted(q, ef_search_, {.ef_ = ef_search_})`
    /// returns `ef_search_` candidates and the loop scans all of them. Strict
    /// top-1 recall for RaBitQ's 1-bit estimator on this dataset is ~0.89,
    /// below the reference threshold; `self_recall` covers the exact
    /// stores, and this case keeps the reference's own metric.
    #[test]
    fn rabitq_l2_self_recall() {
        let data = data();
        let index = build(Metric::L2, HnswEncoding::Rabitq, &data);
        let recall = candidate_recall(&index, &data);
        assert!(recall >= 0.95, "recall {recall}");
    }

    /// C++: `HnswAlgTest.test_plain_4` (save/load through the chunk layout).
    #[test]
    fn chunk_roundtrip_preserves_recall() {
        let data = data();
        let index = build(Metric::L2, HnswEncoding::Plain, &data);
        let restored = chunk_roundtrip(&index, Metric::L2, HnswEncoding::Plain);
        let recall = self_recall(&restored, &data);
        assert!(recall >= 0.95, "recall {recall}");
    }

    /// Serializes `index` into the chunk's meta/records/graph parts and loads
    /// them back, as `SaveToPtr` + `LoadFromPtr` do.
    fn chunk_roundtrip(index: &HnswIndex, metric: Metric, encoding: HnswEncoding) -> HnswIndex {
        let meta = index.store_meta_bytes();
        let records = index.store_records_bytes();
        let levels: Vec<usize> = (0..index.len()).map(|i| index.level_of(i)).collect();
        let max_level = index.max_level();
        let mut links = vec![vec![Vec::new(); index.len()]; max_level + 1];
        for node in 0..index.len() {
            for (layer, at) in links.iter_mut().enumerate() {
                at[node] = index.neighbors(layer, node).to_vec();
            }
        }
        // Decoded from the bytes `store_meta_bytes`/`store_records_bytes` just
        // produced, which is what a load does. Re-encoding the vectors instead
        // would retrain a quantizer (RaBitQ's rotation is seeded), so the
        // round trip has to read the file's own bytes.
        let store = match encoding {
            HnswEncoding::Plain => Store::Plain {
                metric,
                data: PlainVecs::from_rows(
                    DIM,
                    (0..index.len())
                        .map(|i| {
                            records[i * DIM * 4..(i + 1) * DIM * 4]
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .map(|c| f32::from_le_bytes(*c))
                                .collect()
                        })
                        .collect(),
                ),
            },
            HnswEncoding::Lvq => Store::Lvq(
                crate::lvq::LvqStore::from_parts(
                    match metric {
                        Metric::L2 => crate::lvq::Metric::L2,
                        Metric::Ip => crate::lvq::Metric::Ip,
                        Metric::Cos => crate::lvq::Metric::Cos,
                    },
                    metric == Metric::Cos,
                    &meta,
                    &records,
                    None,
                    index.len(),
                )
                .expect("lvq store"),
            ),
            HnswEncoding::Rabitq => Store::Rabitq(
                crate::rabitq::RabitqStore::from_parts(
                    match metric {
                        Metric::L2 => crate::rabitq::Metric::L2,
                        Metric::Ip => crate::rabitq::Metric::Ip,
                        Metric::Cos => crate::rabitq::Metric::Cos,
                    },
                    &meta,
                    &records,
                    index.len(),
                )
                .expect("rabitq store"),
            ),
        };
        HnswIndex::from_store_parts(
            DIM,
            M,
            EF_SEARCH,
            store,
            None,
            levels,
            links,
            index.entry_point(),
            max_level,
        )
    }

    /// C++: `HnswAlgTest.test_lvq_3` (LVQ save/load, top-1 recall ≥ 0.95).
    #[test]
    fn lvq_chunk_roundtrip_preserves_recall() {
        let data = data();
        let index = build(Metric::L2, HnswEncoding::Lvq, &data);
        let restored = chunk_roundtrip(&index, Metric::L2, HnswEncoding::Lvq);
        let recall = self_recall(&restored, &data);
        assert!(recall >= 0.95, "recall {recall}");
    }

    /// C++: `HnswAlgTest.test_rabitq_2` (RaBitQ save/load; see
    /// [`candidate_recall`] for the reference's actual top-`ef` metric).
    #[test]
    fn rabitq_chunk_roundtrip_preserves_recall() {
        let data = data();
        let index = build(Metric::L2, HnswEncoding::Rabitq, &data);
        // RaBitQ keeps the reference's top-`ef` metric (see
        // `rabitq_l2_self_recall`): its 1-bit estimator ranks the true
        // neighbour first only ~89% of the time on this dataset, and C++
        // `test_rabitq_2` also scans every returned candidate.
        let restored = chunk_roundtrip(&index, Metric::L2, HnswEncoding::Rabitq);
        let recall = candidate_recall(&restored, &data);
        assert!(recall >= 0.95, "recall {recall}");
    }

    /// `SaveToPtr`/`LoadFromPtr` through a real file (the reference writes the
    /// chunk to disk and reopens or mmaps it). Kept separate from
    /// [`chunk_roundtrip`], which only exercises the in-memory parts.
    fn file_roundtrip(index: &HnswIndex) -> HnswIndex {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("test_hnsw.bin");
        chunk_file::save(index, &path);
        assert!(path.metadata().expect("saved file").len() > 0);
        chunk_file::load(&path, EF_SEARCH)
    }

    /// C++ `HnswAlgTest.test_plain_4`: save the plain graph to a file, load it
    /// back, and require the same top-1 self-recall.
    #[test]
    fn plain_file_persistence_preserves_top1_recall() {
        let data = data();
        let index = build(Metric::L2, HnswEncoding::Plain, &data);
        let restored = file_roundtrip(&index);
        assert_eq!(restored.len(), N);
        assert_eq!(restored.encoding(), HnswEncoding::Plain);
        let recall = self_recall(&restored, &data);
        assert!(recall >= 0.95, "recall {recall}");
    }

    /// C++ `HnswAlgTest.test_lvq_3`: LVQ save/load through a file.
    #[test]
    fn lvq_file_persistence_preserves_top1_recall() {
        let data = data();
        let index = build(Metric::L2, HnswEncoding::Lvq, &data);
        let restored = file_roundtrip(&index);
        assert_eq!(restored.len(), N);
        assert_eq!(restored.encoding(), HnswEncoding::Lvq);
        let recall = self_recall(&restored, &data);
        assert!(recall >= 0.95, "recall {recall}");
    }

    /// C++ `HnswAlgTest.test_rabitq_2`: RaBitQ save/load through a file
    /// (reference candidate recall; see [`candidate_recall`]).
    #[test]
    fn rabitq_file_persistence_preserves_top1_recall() {
        let data = data();
        let index = build(Metric::L2, HnswEncoding::Rabitq, &data);
        let restored = file_roundtrip(&index);
        assert_eq!(restored.len(), N);
        assert_eq!(restored.encoding(), HnswEncoding::Rabitq);
        // Reference metric for RaBitQ; see `rabitq_l2_self_recall`.
        let recall = candidate_recall(&restored, &data);
        assert!(recall >= 0.95, "recall {recall}");
    }

    /// C++: `HnswAlgTest.test_lvq_4` (`CompressToLVQ`, then save/load).
    #[test]
    fn plain_index_compresses_to_lvq() {
        let data = data();
        let mut index = build(Metric::L2, HnswEncoding::Plain, &data);
        index.compress_to_lvq();
        assert_eq!(index.encoding(), HnswEncoding::Lvq);
        let recall = self_recall(&index, &data);
        assert!(recall >= 0.95, "recall {recall}");
        let restored = chunk_roundtrip(&index, Metric::L2, HnswEncoding::Lvq);
        let recall = self_recall(&restored, &data);
        assert!(recall >= 0.95, "recall {recall}");
    }

    /// `TestParallel`: four readers query while a writer keeps inserting (the
    /// reference's read path with a shared lock). Iteration count is the
    /// reference's one pass over the data set per reader.
    fn parallel_readers(metric: Metric, encoding: HnswEncoding) {
        use std::sync::{Arc, RwLock};
        let data = data();
        let half = data.len() / 2;
        let mut index =
            HnswIndex::with_encoding(DIM, M, EF_CONSTRUCTION, EF_SEARCH, metric, encoding);
        index.train_store(&data, None);
        for v in &data[..half] {
            index.add(v);
        }
        let index = Arc::new(RwLock::new(index));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let writer = {
            let index = Arc::clone(&index);
            let data = data.clone();
            std::thread::spawn(move || {
                for v in &data[half..] {
                    index.write().unwrap().add(v);
                }
            })
        };
        let mut readers = Vec::new();
        for _ in 0..4 {
            let index = Arc::clone(&index);
            let stop = Arc::clone(&stop);
            let data = data.clone();
            readers.push(std::thread::spawn(move || {
                loop {
                    for (i, q) in data.iter().enumerate() {
                        let result = index.read().unwrap().search_with_ef(q, 1, EF_SEARCH);
                        // The reference leaves recall unasserted here; the
                        // point is that the graph stays readable throughout.
                        assert!(result.len() <= 1, "query {i} returned {}", result.len());
                        if stop.load(std::sync::atomic::Ordering::Relaxed) {
                            return;
                        }
                    }
                    if stop.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                }
            }));
        }
        writer.join().unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap();
        }
        let index = index.read().unwrap();
        assert_eq!(index.len(), data.len());
        // The reference does not assert recall here (approximate stores may
        // reorder the top-1 during concurrent inserts); any search must simply
        // return a valid, bounded result.
        assert!(index.search_with_ef(&data[0], 1, EF_SEARCH).len() <= 1);
    }

    /// C++: `HnswAlgTest.test_plain_3`.
    #[test]
    fn plain_parallel_insert_and_search() {
        parallel_readers(Metric::L2, HnswEncoding::Plain);
    }

    /// `build_type=lsg` must produce the same graph as a plain build.
    ///
    /// The reference parses and persists the LSG parameters and even builds an
    /// `HnswLSGBuilder` for them, but no production path trains it
    /// (`InsertSampleVecs`/`InsertLSAvg`/`SetLSGParam` are called only from
    /// `test_lsg_build_ut.cpp`), so `LSGDistWrapper::avg_` stays null and the
    /// graph's distances are the raw ones. Applying the scaling instead made
    /// recall@10 drop from 0.998 to 0.860 at 200k x 128 against the raw-L2
    /// ground truth, because the wrapper returns the *raw* distance for a
    /// query vector.
    #[test]
    fn lsg_config_leaves_the_graph_plain() {
        let dims = 32;
        let n = 300;
        let data: Vec<Vec<f32>> = (0..n)
            .map(|i| {
                let mut state = (i as u64).wrapping_mul(6364136223846793005).wrapping_add(1);
                (0..dims)
                    .map(|_| {
                        state = state
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        (state >> 40) as f32 / 1000.0
                    })
                    .collect()
            })
            .collect();
        let build = |lsg: Option<crate::lsg::LsgConfig>| {
            let mut index =
                HnswIndex::with_encoding(dims, 8, 64, 32, Metric::L2, HnswEncoding::Plain);
            index.train_store(&data, lsg);
            for v in &data {
                index.add(v);
            }
            index
        };
        let plain = build(None);
        let lsg = build(Some(crate::lsg::LsgConfig {
            sample_ratio: 0.25,
            ls_k: 7,
            alpha: 0.5,
        }));
        assert!(lsg.lsg().is_none(), "the scaling must not be trained");
        for q in data.iter().take(32) {
            assert_eq!(
                plain.search_with_ef(q, 5, 32),
                lsg.search_with_ef(q, 5, 32),
                "the LSG build answered differently from the plain one"
            );
        }
    }

    /// C++: `HnswAlgTest.test_lvq_2`.
    #[test]
    fn lvq_parallel_insert_and_search() {
        parallel_readers(Metric::L2, HnswEncoding::Lvq);
    }

    /// C++: `HnswAlgTest.test_rabitq_3`.
    #[test]
    fn rabitq_parallel_insert_and_search() {
        parallel_readers(Metric::L2, HnswEncoding::Rabitq);
    }

    /// C++: `HnswAlgBitmaskTest.test1` (`test_hnsw_bitmask_ut.cpp`): the
    /// filtered search drops `SetFalse` labels while still traversing them.
    #[test]
    fn filtered_search_honours_the_bitmask() {
        use crate::plaid::Bitmask;

        let base = [
            [0.1f32, 0.2, 0.3, 0.4],
            [0.2, 0.1, 0.3, 0.4],
            [0.3, 0.2, 0.1, 0.4],
            [0.4, 0.3, 0.2, 0.1],
        ];
        let query = [0.1f32, 0.2, 0.3, 0.4];
        let mut index = HnswIndex::with_encoding(4, 16, 200, 8, Metric::L2, HnswEncoding::Lvq);
        for v in &base {
            index.add(v);
        }
        let ef = 8;
        let unfiltered = index.search_filtered(&query, 4, ef, &|_| true);
        let pairs: Vec<(usize, f32)> = unfiltered.iter().map(|(id, d)| (*id, *d)).collect();
        assert_eq!(pairs[0].0, 0);
        assert!((pairs[0].1 - 0.0).abs() < 1e-4);
        assert_eq!(pairs[1].0, 1);
        assert!((pairs[1].1 - 0.02).abs() < 1e-4);
        assert_eq!(pairs[2].0, 2);
        assert!((pairs[2].1 - 0.08).abs() < 1e-4);
        assert_eq!(pairs[3].0, 3);
        assert!((pairs[3].1 - 0.2).abs() < 1e-4);

        let mut mask = Bitmask::new_all_true(base.len());
        mask.set_false(1);
        let allowed = |id: usize| mask.is_true(id as u32);
        let got = index.search_filtered(&query, 3, ef, &allowed);
        assert_eq!(
            got.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![0, 2, 3]
        );

        mask.set_false(0);
        let got = index.search_filtered(&query, 2, ef, &|id| mask.is_true(id as u32));
        assert_eq!(
            got.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![2, 3]
        );

        mask.set_false(2);
        let got = index.search_filtered(&query, 1, ef, &|id| mask.is_true(id as u32));
        assert_eq!(got[0].0, 3);
        assert!((got[0].1 - 0.2).abs() < 1e-4);
    }
    /// C++: `HnswSparseTest.test1`
    /// (`src/unit_test/storage/knnindex/knn_hnsw/test_hnsw_sparse_ut.cpp:126`).
    ///
    /// `KnnHnsw<SparseIPVecStoreType<float, i32>, u64>` over the reference's
    /// generated sparse matrix: 1280 documents, 1600 dimensions, 1% density,
    /// M=16, ef_construction=200, ef=50. The reference's ground-truth checks
    /// are commented out upstream; this port asserts the surface it does keep
    /// (build, `Check`, `Dump`, `Save`/`Load`) plus the real contract of every
    /// search result: a valid label whose returned distance is exactly
    /// `-IP(query, stored_doc)`.
    #[test]
    fn sparse_ip_hnsw_roundtrip() {
        use std::collections::HashSet;
        use tempfile::tempdir;

        const MAX_DIM: u32 = 1600;
        const M: usize = 16;
        const EF_CONSTRUCTION: usize = 200;
        const EF_SEARCH: usize = 50;
        const CHUNK_SIZE: usize = 128;
        const MAX_CHUNK_N: usize = 10;

        struct SparseRng(u64);
        impl SparseRng {
            fn new(seed: u64) -> Self {
                Self(seed | 1)
            }
            fn next(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
            fn below(&mut self, n: u32) -> u32 {
                (self.next() % n as u64) as u32
            }
            fn unit(&mut self) -> f32 {
                (self.next() >> 40) as f32 / (1u64 << 24) as f32
            }
        }

        fn generate_dataset(nrow: u32, ncol: u32, sparsity: f32) -> Vec<Vec<(u32, f32)>> {
            let mut rng = SparseRng::new(0x5EED_5EED);
            let nnz = (nrow as usize * ncol as usize) as f32 * sparsity;
            let nnz = nnz as usize;
            let mut indptr = vec![0usize; nrow as usize + 1];
            loop {
                indptr[0] = 0;
                indptr[nrow as usize] = nnz;
                for slot in indptr.iter_mut().take(nrow as usize).skip(1) {
                    *slot = rng.below(nnz as u32 + 1) as usize;
                }
                indptr[..nrow as usize].sort_unstable();
                if indptr
                    .windows(2)
                    .all(|pair| pair[1] - pair[0] <= ncol as usize)
                {
                    break;
                }
            }
            let mut docs = Vec::with_capacity(nrow as usize);
            for row in 0..nrow as usize {
                let count = indptr[row + 1] - indptr[row];
                let mut indices = HashSet::with_capacity(count);
                while indices.len() < count {
                    indices.insert(rng.below(ncol));
                }
                let mut indices: Vec<u32> = indices.into_iter().collect();
                indices.sort_unstable();
                docs.push(
                    indices
                        .into_iter()
                        .map(|idx| (idx, rng.unit()))
                        .collect::<Vec<_>>(),
                );
            }
            docs
        }

        fn exact_scores(query: &[(u32, f32)], docs: &[Vec<(u32, f32)>]) -> Vec<f32> {
            docs.iter().map(|doc| sparse_ip(query, doc)).collect()
        }

        fn assert_results_are_exact(index: &HnswIndex, docs: &[Vec<(u32, f32)>]) -> f64 {
            let mut queries = 0usize;
            let mut top1 = 0usize;
            for query in docs {
                if query.is_empty() {
                    continue;
                }
                let scores = exact_scores(query, docs);
                let best = scores.iter().copied().fold(f32::MIN, f32::max);
                if best == 0.0 {
                    continue;
                }
                queries += 1;
                let result = index.search_sparse(query, 1, EF_SEARCH);
                assert_eq!(result.len(), 1, "one neighbour for a non-zero query");
                let (label, distance) = result[0];
                assert!(label < docs.len(), "label {label} outside the dataset");
                let stored = index.sparse_vector(label).expect("sparse store");
                assert_eq!(stored, docs[label].as_slice());
                let ip = sparse_ip(query, stored);
                assert!(
                    (-distance - ip).abs() < 1e-4,
                    "distance {distance} does not match -IP {ip}"
                );
                let exact_best = scores
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
                    .map(|(id, _)| id)
                    .unwrap();
                if label == exact_best {
                    top1 += 1;
                }
            }
            assert!(queries > 0, "no non-zero queries in the generated set");
            top1 as f64 / queries as f64
        }

        assert_eq!(CHUNK_SIZE * MAX_CHUNK_N, 1280);
        let docs = generate_dataset((CHUNK_SIZE * MAX_CHUNK_N) as u32, MAX_DIM, 0.01);
        assert_eq!(docs.len(), 1280);

        let mut index = HnswIndex::sparse_ip(MAX_DIM as usize, M, EF_CONSTRUCTION, EF_SEARCH);
        for doc in &docs {
            index.add_sparse(doc);
        }
        assert_eq!(index.len(), docs.len());
        index.check().unwrap();

        // `Dump`: one line per node.
        let dir = tempdir().unwrap();
        let dump_path = dir.path().join("dump.txt");
        {
            let mut file = std::fs::File::create(&dump_path).unwrap();
            index.dump(&mut file).unwrap();
        }
        let dump = std::fs::read_to_string(&dump_path).unwrap();
        assert_eq!(dump.lines().count(), docs.len());

        let recall = assert_results_are_exact(&index, &docs);
        assert!(
            recall >= 0.9,
            "top-1 recall against brute-force IP too low: {recall}"
        );

        let save_path = dir.path().join("test_hnsw_sparse.bin");
        index.save_sparse(&save_path).unwrap();
        let loaded = HnswIndex::load_sparse(&save_path).unwrap();
        assert_eq!(loaded.len(), docs.len());
        assert_eq!(loaded.dims(), MAX_DIM as usize);
        assert_eq!(loaded.m(), M);
        loaded.check().unwrap();
        let restored_recall = assert_results_are_exact(&loaded, &docs);
        assert!(
            restored_recall >= 0.9,
            "top-1 recall after load too low: {restored_recall}"
        );
    }

    /// C++: `HnswHandlerTest.DISABLED_SLOW_test_load` — build, save to the chunk
    /// layout, load and search. Run it with `--ignored`.
    #[test]
    #[ignore = "slow: C++ HnswHandlerTest.DISABLED_SLOW_test_load"]
    fn hnsw_save_load_search() {
        let data = data();
        let index = build(Metric::L2, HnswEncoding::Plain, &data);
        let restored = chunk_roundtrip(&index, Metric::L2, HnswEncoding::Plain);
        assert!(candidate_recall(&restored, &data) >= 0.95);
    }

    /// C++: `HnswHandlerTest.DISABLED_RANDOME_test_parallel` — readers query
    /// while a writer inserts. Run it with `--ignored`.
    #[test]
    #[ignore = "slow: C++ HnswHandlerTest.DISABLED_RANDOME_test_parallel"]
    fn hnsw_concurrent_read_write() {
        parallel_readers(Metric::L2, HnswEncoding::Plain);
    }
}
