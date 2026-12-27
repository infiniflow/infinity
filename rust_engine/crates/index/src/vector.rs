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

/// Replaces each non-empty centroid with the mean of its member sums.
pub fn set_centroid_means(centroids: &mut [Vec<f32>], sums: &[Vec<f64>], counts: &[usize]) {
    for (c, centroid) in centroids.iter_mut().enumerate() {
        if counts[c] > 0 {
            *centroid = sums[c]
                .iter()
                .map(|s| (*s / counts[c] as f64) as f32)
                .collect();
        }
    }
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
            data: Default::default(),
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

macro_rules! impl_metric_from {
    ($target:path) => {
        impl From<Metric> for $target {
            fn from(metric: Metric) -> Self {
                match metric {
                    Metric::L2 => <$target>::L2,
                    Metric::Ip => <$target>::Ip,
                    Metric::Cos => <$target>::Cos,
                }
            }
        }
    };
}

impl_metric_from!(crate::lsg::Metric);
impl_metric_from!(crate::lvq::Metric);
impl_metric_from!(crate::rabitq::Metric);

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
pub(crate) use common::utility::sparse_ip;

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
type MappedFloats = crate::mapped::MappedSlice<f32>;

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
    fn from_borrowed(dims: usize, flat: &[f32], backing: Option<common::ByteBacking>) -> Self {
        let data = match backing {
            Some(owner) => {
                PlainData::Mapped(MappedFloats::from_raw(owner, flat.as_ptr(), flat.len()))
            }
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
                let metric = crate::lvq::Metric::from(metric);
                Store::Lvq(crate::lvq::LvqStore::new(
                    dims,
                    metric,
                    metric == crate::lvq::Metric::Cos,
                ))
            }
            HnswEncoding::Rabitq => Store::Rabitq(crate::rabitq::RabitqStore::new(
                dims,
                crate::rabitq::Metric::from(metric),
                0x5EED,
            )),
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
    backing: common::ByteBacking,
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
        backing: common::ByteBacking,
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
pub(crate) fn with_locked_neighbors<R>(
    links: &[Vec<std::sync::RwLock<Vec<u32>>>],
    layer: usize,
    node: usize,
    f: impl FnOnce(&[u32]) -> R,
) -> R {
    match links.get(layer).and_then(|l| l.get(node)) {
        Some(cell) => {
            let list = cell.read().unwrap_or_else(|e| e.into_inner());
            f(&list)
        }
        None => f(&[]),
    }
}

pub(crate) fn neighbor_candidates(
    target: usize,
    node: usize,
    list: &mut Vec<u32>,
    max_m: usize,
    mut distance: impl FnMut(usize, usize) -> f32,
) -> Option<Vec<(f32, usize)>> {
    if list.len() < max_m {
        list.push(node as u32);
        return None;
    }
    let mut cands: Vec<(f32, usize)> = Vec::with_capacity(list.len() + 1);
    cands.push((distance(target, node), node));
    for &nb in list.iter() {
        let nb = nb as usize;
        cands.push((distance(target, nb), nb));
    }
    Some(cands)
}

pub(crate) fn candidate_within(d: f32, worst: f32, len: usize, ef: usize) -> bool {
    len < ef || d <= worst
}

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
    pub backing: Option<common::ByteBacking>,
    pub n: usize,
    pub levels: Vec<usize>,
    /// The chunk's CSR adjacency, taken as decoded.
    pub graph: MappedGraph,
    pub entry: Option<usize>,
    pub max_level: usize,
}

fn read_sparse_header(
    reader: &mut SparseReader<'_>,
) -> Result<(usize, usize, usize, usize, usize)> {
    let dims = reader.u64()? as usize;
    let m = reader.u64()? as usize;
    let ef_search = reader.u64()? as usize;
    let max_level = reader.u64()? as usize;
    let n = reader.u64()? as usize;
    Ok((dims, m, ef_search, max_level, n))
}

fn read_sparse_data(reader: &mut SparseReader<'_>, n: usize) -> Result<Vec<Vec<(u32, f32)>>> {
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
    Ok(data)
}

fn read_sparse_levels(reader: &mut SparseReader<'_>, n: usize) -> Result<Vec<usize>> {
    let mut levels = Vec::with_capacity(n);
    for _ in 0..n {
        levels.push(reader.u64()? as usize);
    }
    Ok(levels)
}

fn read_sparse_entry(reader: &mut SparseReader<'_>) -> Result<Option<usize>> {
    let entry_raw = reader.u64()?;
    Ok((entry_raw != u64::MAX).then_some(entry_raw as usize))
}

fn read_sparse_links(
    reader: &mut SparseReader<'_>,
    layer_count: usize,
) -> Result<Vec<Vec<Vec<usize>>>> {
    let mut links = Vec::with_capacity(layer_count);
    for _ in 0..layer_count {
        let rows = reader.u64()? as usize;
        let mut layer = Vec::with_capacity(rows);
        for _ in 0..rows {
            let len = reader.u64()? as usize;
            let mut neighbors = Vec::with_capacity(len);
            for _ in 0..len {
                neighbors.push(u32::from_le_bytes(reader.take(4)?.try_into().unwrap()) as usize);
            }
            layer.push(neighbors);
        }
        links.push(layer);
    }
    Ok(links)
}

fn update_result_heap(result: &mut std::collections::BinaryHeap<Cand>, value: Cand) {
    if let Some(mut top) = result.peek_mut() {
        if value < *top {
            *top = value;
        }
    }
}

fn collect_search_layer_results(
    result: &mut std::collections::BinaryHeap<Cand>,
) -> Vec<(f32, usize)> {
    let mut out: Vec<(f32, usize)> = result.drain().map(|c| (c.0, c.1)).collect();
    out.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    out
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
        with_locked_neighbors(&self.links, layer, node, f)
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
        let (dims, m, ef_search, max_level, n) = read_sparse_header(&mut reader)?;
        let data = read_sparse_data(&mut reader, n)?;
        let levels = read_sparse_levels(&mut reader, n)?;
        let entry = read_sparse_entry(&mut reader)?;
        let layer_count = reader.u64()? as usize;
        let links = read_sparse_links(&mut reader, layer_count)?;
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

    /// The entry point, if any vectors were added.    /// The entry point, if any vectors were added.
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

    fn decompressed_vectors(&self) -> Vec<Vec<f32>> {
        (0..self.len()).map(|i| self.store.decompress(i)).collect()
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
        let vectors = self.decompressed_vectors();
        let metric = crate::lvq::Metric::from(self.store.metric());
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
        let vectors = self.decompressed_vectors();
        let metric = crate::rabitq::Metric::from(self.store.metric());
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
                let lvq_metric = crate::lvq::Metric::from(metric);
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
                let rabitq_metric = crate::rabitq::Metric::from(metric);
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
        let Some(cands) = neighbor_candidates(target, node, &mut list, max_m, |a, b| {
            self.distance_nodes(a, b)
        }) else {
            return;
        };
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
                let changed = match self.flat_links.get(layer, cur) {
                    Some(list) => self.tighten_nearest(q, self_id, list, &mut cur, &mut cur_d),
                    None => false,
                };
                if !changed {
                    return cur;
                }
            }
        }
        loop {
            let changed = with_locked_neighbors(&self.links, layer, cur, |list| {
                self.tighten_nearest(q, self_id, list, &mut cur, &mut cur_d)
            });
            if !changed {
                return cur;
            }
        }
    }

    fn tighten_nearest(
        &self,
        q: &HnswQuery<'_>,
        self_id: Option<usize>,
        list: &[u32],
        cur: &mut usize,
        cur_d: &mut f32,
    ) -> bool {
        let mut changed = false;
        for &nb in list.iter().rev() {
            let nb = nb as usize;
            let d = self.distance_query(q, self_id, nb);
            if d < *cur_d {
                *cur = nb;
                *cur_d = d;
                changed = true;
            }
        }
        changed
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
            if !self.collect_layer_neighbors(layer, c, nodes, mapped, visited, to_visit) {
                continue;
            }
            self.expand_search_neighbors(
                q,
                self_id,
                allowed,
                ef,
                candidate,
                result,
                to_visit,
                PREFETCH_STEP,
            );
        }
        collect_search_layer_results(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_layer_neighbors(
        &self,
        layer: usize,
        c: usize,
        nodes: usize,
        mapped: bool,
        visited: &mut Visited,
        to_visit: &mut Vec<usize>,
    ) -> bool {
        if mapped {
            let Some(list) = self.flat_links.get(layer, c) else {
                return false;
            };
            for &nb in list {
                let nb = nb as usize;
                if nb < nodes && visited.visit(nb) {
                    to_visit.push(nb);
                }
            }
            return true;
        }
        let Some(cell) = self.links.get(layer).and_then(|l| l.get(c)) else {
            return false;
        };
        let list = cell.read().unwrap_or_else(|e| e.into_inner());
        for &nb in list.iter() {
            let nb = nb as usize;
            if nb < nodes && visited.visit(nb) {
                to_visit.push(nb);
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_search_neighbors(
        &self,
        q: &HnswQuery<'_>,
        self_id: Option<usize>,
        allowed: &dyn Fn(usize) -> bool,
        ef: usize,
        candidate: &mut std::collections::BinaryHeap<std::cmp::Reverse<Cand>>,
        result: &mut std::collections::BinaryHeap<Cand>,
        to_visit: &[usize],
        prefetch_step: usize,
    ) {
        for &nb in to_visit.iter().take(prefetch_step) {
            self.store.prefetch_node(nb);
        }
        for (idx, &nb) in to_visit.iter().enumerate() {
            if let Some(&ahead) = to_visit.get(idx + prefetch_step) {
                self.store.prefetch_node(ahead);
            }
            let d = self.distance_query(q, self_id, nb);
            let worst = result.peek().map(|x| x.0).unwrap_or(f32::INFINITY);
            if candidate_within(d, worst, result.len(), ef) {
                candidate.push(Reverse(Cand(d, nb)));
                if allowed(nb) {
                    // `HeapResultHandler::AddResult`: replace the root when
                    // the new entry is better under `CompareMax`, else drop.
                    if result.len() == ef {
                        update_result_heap(result, Cand(d, nb));
                    } else {
                        result.push(Cand(d, nb));
                    }
                }
            }
        }
    }

    /// Approximate heap bytes held by the graph, for the memindex budget.    /// Approximate heap bytes held by the graph, for the memindex budget.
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
#[path = "vector_chunk_file_ut.rs"]
pub(crate) mod chunk_file;

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
#[path = "vector_tests_ut.rs"]
mod tests;

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
#[path = "vector_reference_suite_ut.rs"]
mod reference_suite;
