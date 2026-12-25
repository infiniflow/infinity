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

//! spann: the cluster-based vector index of `docs/SPANN_DESIGN.md`.
//!
//! The crate boundary follows §3.2: this module depends only on `crate::vector`
//! (`Metric`, `l2_sq`), `crate::rabitq` (the sign-flip RNG shared with the HNSW
//! port) and the standard library — no storage, no executor, no mmap. That is
//! what lets the whole algorithm run against `MemStore` in unit tests, and what
//! lets the chunk reader in `crates/storage` reuse it unchanged.
//!
//! Shape of the tree (§5):
//!
//! ```text
//! root (level = height, holds the child centroids as members)
//!   ├── branch (level = 2)
//!   └── leaf  (level = 1, holds row ids)
//! ```
//!
//! Every partition's codes are measured against **its own** centroid, so a leaf
//! scan needs one `QueryCode` per partition, and the centroid distance doubles
//! as the radius pruning bound (§8.3).

pub mod build;
pub mod incr;
pub mod kmeans;
pub mod page_tree;
pub mod partition;
pub mod quantize;
pub mod search;
pub mod source;
pub mod spool;
pub mod store;

pub use build::{build_tree, BuiltTree};
pub use partition::{Member, Partition};
pub use quantize::{Code, QueryCode, Rotation};
pub use search::{Beam, SearchSet};
pub use source::{Memory, VectorSource};
pub use store::{MemStore, SpannStore};

use std::fmt::{self, Display};

use crate::vector::Metric;
use common::RowMask;

/// Partition identifier. `u32` because the metadata table is 64 B per partition
/// and the root is fixed at 0.
pub type PartitionKey = u32;

/// The root is always key 0 (pre-order numbering).
pub const ROOT_KEY: PartitionKey = 0;

/// Slot encoding (`SPANN_DESIGN.md` §6.2 / D1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encode {
    /// Raw `f32` vectors, for validating the tree against a brute-force scan.
    None,
    /// 1 bit per dimension, the production encoding.
    Rabitq,
}

impl Encode {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "none" | "raw" | "f32" => Some(Encode::None),
            "rabitq" | "rabit" | "bit" => Some(Encode::Rabitq),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Encode::None => "none",
            Encode::Rabitq => "rabitq",
        }
    }

    /// Bytes of the payload column group (§6.2): codes, or the raw vector.
    pub fn code_bytes(self, dim: usize) -> usize {
        match self {
            Encode::None => dim * 4,
            Encode::Rabitq => quantize::code_bytes(dim),
        }
    }

    /// Bytes one member occupies: meta + payload.
    pub fn record_bytes(self, dim: usize) -> usize {
        match self {
            Encode::None => dim * 4,
            Encode::Rabitq => quantize::META_BYTES + quantize::code_bytes(dim),
        }
    }
}

/// Build-time knobs (`SPANN_DESIGN.md` §11.3, D3/D4).
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    pub metric: Metric,
    /// `max_partition_size` of a leaf (§11.3: 128 ≈ a 4 KB page at 1536d).
    pub max_partition_size: usize,
    /// Splits below this are refused (§9.5's anti-thrash bound).
    pub min_partition_size: usize,
    /// Target fill ratio; the leaf count follows `n / (fill · max)`.
    pub fill_factor: f32,
    pub encode: Encode,
    pub kmeans_iterations: usize,
    /// Persisted in the chunk header; rebuilds the same rotation (§18).
    pub seed: u64,
    /// Leaf partitions probed per query when the statement does not override
    /// it. The walk is best-first, so this is a *total* budget, not a per-level
    /// width (`search::Candidate`, `cspann`'s `beamSize`).
    pub base_beam: usize,
    /// Root fan-out: `num_centroids` of §11.2. The bisection tree is collapsed
    /// above `log2(root_fanout)` levels into one wide root (`build::collapse_top`).
    pub root_fanout: usize,
    /// Below this many rows the index stays **degraded** (`flat`): building a
    /// tree over a handful of rows costs a k-means and a rotation for nothing,
    /// and the exact scan is both faster and complete (§18's open question; the
    /// default is the reference's 1024).
    pub min_rows: usize,
    /// Let the recall monitor choose the search width per query (§11.3 item 4).
    /// Off by default: widening is a *statistical* bet, and an operator who wants
    /// repeatable latency asks for it explicitly with `adaptive_beam = true`.
    pub adaptive_beam: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            metric: Metric::L2,
            max_partition_size: 128,
            min_partition_size: 32,
            fill_factor: 0.9,
            encode: Encode::Rabitq,
            kmeans_iterations: 8,
            seed: 0x5EED_1234_ABCD_0001,
            base_beam: 8,
            root_fanout: 64,
            min_rows: 1024,
            adaptive_beam: false,
        }
    }
}

impl Options {
    pub fn validate(&self) -> Result<(), SpannError> {
        if self.max_partition_size < 4 {
            return Err(SpannError::InvalidOption(
                "max_partition_size",
                "must be >= 4".to_string(),
            ));
        }
        // The on-disk metadata stores a partition's member count in a `u16`
        // (`writer::META_ENTRY`), so a bigger partition would truncate the count
        // and lose rows on reload.
        if self.max_partition_size > u16::MAX as usize {
            return Err(SpannError::InvalidOption(
                "max_partition_size",
                "must be <= 65535".to_string(),
            ));
        }
        if self.min_partition_size < 2 || self.min_partition_size > self.max_partition_size {
            return Err(SpannError::InvalidOption(
                "min_partition_size",
                "must be in 2..=max_partition_size".to_string(),
            ));
        }
        if !(0.3..=1.0).contains(&self.fill_factor) {
            return Err(SpannError::InvalidOption(
                "fill_factor",
                "must be within 0.3..=1.0".to_string(),
            ));
        }
        if self.kmeans_iterations == 0 || self.kmeans_iterations > 64 {
            return Err(SpannError::InvalidOption(
                "kmeans_iterations",
                "must be in 1..=64".to_string(),
            ));
        }
        if self.base_beam == 0 || self.base_beam > 256 {
            return Err(SpannError::InvalidOption(
                "beam",
                "must be in 1..=256".to_string(),
            ));
        }
        if self.root_fanout < 2 || self.root_fanout > 4096 {
            return Err(SpannError::InvalidOption(
                "num_centroids",
                "must be in 2..=4096".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum SpannError {
    Empty,
    DimensionMismatch {
        expected: usize,
        actual: usize,
    },
    InvalidOption(&'static str, String),
    /// A chunk could not be parsed; the message names the failing section.
    Corrupt(String),
    /// The chunk is well formed but its format version is not the one this
    /// build reads. Distinct from [`Self::Corrupt`] because the recovery is
    /// different: the bytes are fine, the segment simply has to be rebuilt from
    /// the column, which a checkpoint can schedule (`VERSION` in
    /// `storage::knn_index::spann`).
    NeedsRebuild {
        found: u16,
        expected: u16,
    },
    /// The backing store (RocksDB, a file, a test double) rejected an
    /// operation. Kept as an opaque string so `crates/index` stays free of
    /// the storage crate's error type.
    Storage(String),
}

impl Display for SpannError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpannError::Empty => write!(f, "spann: no rows to index"),
            SpannError::DimensionMismatch { expected, actual } => {
                write!(f, "spann: expected dim {expected}, got {actual}")
            }
            SpannError::InvalidOption(name, why) => write!(f, "spann: invalid {name}: {why}"),
            SpannError::Corrupt(what) => write!(f, "spann: corrupt chunk: {what}"),
            SpannError::NeedsRebuild { found, expected } => write!(
                f,
                "spann: chunk version {found}, this build reads {expected}; rebuild the index"
            ),
            SpannError::Storage(what) => write!(f, "spann: store: {what}"),
        }
    }
}

impl std::error::Error for SpannError {}

/// A built spann index.
#[derive(Debug)]
pub struct SpannIndex {
    opts: Options,
    dim: usize,
    rotation: Rotation,
    store: MemStore,
}

impl SpannIndex {
    /// Builds the tree from `(row id, vector)` pairs held in memory.
    ///
    /// Convenience wrapper over [`Self::build_from_source`] for callers that
    /// already have the column resident (tests, small `CREATE INDEX`).
    pub fn build(rows: Vec<(u64, Vec<f32>)>, opts: Options) -> Result<Self, SpannError> {
        Self::build_from_source(&Memory::new(rows), opts)
    }

    /// Builds the tree over any [`VectorSource`].
    ///
    /// This is the out-of-core entry point: the builder only ever reads one
    /// vector at a time, so a source backed by a mapped scratch file keeps the
    /// 6 KB/row (1536d) column out of RSS.
    pub fn build_from_source(src: &dyn VectorSource, opts: Options) -> Result<Self, SpannError> {
        opts.validate()?;
        if src.is_empty() {
            return Err(SpannError::Empty);
        }
        let dim = src.vector(0).len();
        if dim == 0 {
            return Err(SpannError::InvalidOption(
                "dims",
                "vector dimension must be > 0".to_string(),
            ));
        }
        for i in 0..src.len() {
            let actual = src.vector(i).len();
            if actual != dim {
                return Err(SpannError::DimensionMismatch {
                    expected: dim,
                    actual,
                });
            }
        }
        let rotation = Rotation::new(dim, opts.seed);
        let normalized = crate::source::NormalizedSource::new(src);
        let source: &dyn VectorSource = if opts.metric == crate::vector::Metric::Cos {
            &normalized
        } else {
            src
        };
        let tree = build::collapse_top(
            build_tree(source, dim, &opts, &rotation),
            dim,
            &opts,
            &rotation,
        );
        Ok(Self {
            opts,
            dim,
            rotation,
            store: MemStore::new(dim, tree),
        })
    }

    /// Rebuilds an index from storage. `rotation` must be `Rotation::new(dim,
    /// opts.seed)` — the chunk only persists the seed (§6.1), and `from_parts`
    /// deliberately does not reconstruct it silently, so a mismatched seed shows
    /// up as wrong distances instead of a silent rebuild with another rotation.
    pub fn from_parts(
        opts: Options,
        dim: usize,
        rotation: Rotation,
        parts: Vec<Partition>,
        height: u32,
        root: PartitionKey,
    ) -> Self {
        let store = MemStore::from_parts(dim, root, height, parts);
        Self {
            opts,
            dim,
            rotation,
            store,
        }
    }

    pub fn opts(&self) -> &Options {
        &self.opts
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn height(&self) -> u32 {
        self.store.height()
    }

    pub fn len(&self) -> usize {
        self.store.len()
    }

    pub fn is_empty(&self) -> bool {
        self.store.is_empty()
    }

    pub fn rotation(&self) -> &Rotation {
        &self.rotation
    }

    pub fn store(&self) -> &MemStore {
        &self.store
    }

    pub fn partitions(&self) -> &[Partition] {
        self.store.partitions()
    }

    /// Heap bytes the tree owns, for §10's budget and the `spann_bytes` gauge.
    ///
    /// Counts the two centroids per partition, the child key table, the members
    /// (meta + code) and - with `encode = none` - the raw member vectors the tree
    /// keeps for the conformance path, which is the larger half of that mode's
    /// footprint. It still excludes the allocator's slack, which is why the
    /// benchmark reports it next to the process RSS rather than instead of it.
    pub fn mem_usage(&self) -> usize {
        let mut total = 0usize;
        for part in self.store.partitions() {
            total += part.dim() * 4 * 2;
            total += part.children.len() * 4;
            total += part.members.len() * std::mem::size_of::<Member>();
            for member in &part.members {
                total += member.code.bits.len();
            }
            total += part.raw_bytes();
        }
        total
    }

    /// `(key, level, centroid, radius)` in key order — what the format writer
    /// turns into section B and the metadata table.
    pub fn centroids(&self) -> Vec<(PartitionKey, u32, &[f32], f32)> {
        self.store
            .partitions()
            .iter()
            .map(|p| (p.key, p.level, p.centroid.as_slice(), p.radius))
            .collect()
    }

    /// Every covered row id, ascending (the format's section F).
    pub fn row_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .store
            .partitions()
            .iter()
            .filter(|p| p.is_leaf())
            .flat_map(|p| p.members.iter().map(|m| m.id))
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Approximate k-NN. `beam = None` uses `Options::base_beam`; `Some(usize::MAX)`
    /// disables the beam truncation (only the radius bound prunes), which is the
    /// `encode = none` exactness check.
    pub fn search(&self, q: &[f32], k: usize, beam: Option<usize>) -> Vec<(u64, f32)> {
        self.run_search(q, k, beam, None).into_sorted()
    }

    /// [`Self::search`] restricted to the rows `allowed` admits, with the mask
    /// tested per slot (`Partition::search_into`).
    pub fn search_filtered(
        &self,
        q: &[f32],
        k: usize,
        beam: Option<usize>,
        allowed: &RowMask,
    ) -> Vec<(u64, f32)> {
        self.run_search(q, k, beam, Some(allowed)).into_sorted()
    }

    /// [`Self::search_filtered`] with the beam disabled: every leaf that holds
    /// an admitted row is probed.
    ///
    /// `SpannHandle::search_filtered` calls this once its widened beam still
    /// came back short. The beam is a work bound, not a correctness one, so a
    /// selective filter must fall back to the whole tree rather than answer
    /// fewer than `k` rows while admitted rows exist.
    pub fn search_admitted_exact(&self, q: &[f32], k: usize, allowed: &RowMask) -> Vec<(u64, f32)> {
        self.run_search(q, k, Some(usize::MAX), Some(allowed))
            .into_sorted()
    }

    /// The surviving candidates with their `(id, lower, upper)` score
    /// intervals. Dynamic rescoring (`choose_rescore`) picks the subset that
    /// must be scored exactly from these bounds.
    pub fn search_intervals(
        &self,
        q: &[f32],
        k: usize,
        beam: Option<usize>,
    ) -> Vec<(u64, f32, f32)> {
        self.run_search(q, k, beam, None).into_intervals()
    }

    pub fn search_filtered_intervals(
        &self,
        q: &[f32],
        k: usize,
        beam: Option<usize>,
        allowed: &RowMask,
    ) -> Vec<(u64, f32, f32)> {
        self.run_search(q, k, beam, Some(allowed)).into_intervals()
    }

    pub fn search_admitted_exact_intervals(
        &self,
        q: &[f32],
        k: usize,
        allowed: &RowMask,
    ) -> Vec<(u64, f32, f32)> {
        self.run_search(q, k, Some(usize::MAX), Some(allowed))
            .into_intervals()
    }

    fn run_search(
        &self,
        q: &[f32],
        k: usize,
        beam: Option<usize>,
        allowed: Option<&RowMask>,
    ) -> SearchSet {
        if k == 0 || q.len() != self.dim {
            return SearchSet::new(1, 0);
        }
        let Some(root) = self.store.partition(self.store.root()) else {
            return SearchSet::new(1, 0);
        };
        let metric = self.opts.metric;
        let prepared = if metric == Metric::Cos {
            crate::vector::cosine_unit(q)
        } else {
            std::borrow::Cow::Borrowed(q)
        };
        let q = prepared.as_ref();
        let q_norm = search::query_metric_norm(q, metric);
        // `beam` is the leaf-scan budget (`cspann`'s `beamSize`): how many
        // partitions a query may probe, *not* how wide each level is. A tree that
        // grows by 2-way splits ends up ~log2(rows/CAP) levels deep - height 9 at
        // 100k x 1536d - and a per-level width of 32 reaches the leaves with
        // 32 / 2^height of the space, measured at 0.23 recall. Best-first spends
        // the same budget on the most promising partitions wherever they sit.
        let budget = beam.unwrap_or(self.opts.base_beam).max(1);
        let mut set = SearchSet::with_default_capacity(k);
        let mut queue: std::collections::BinaryHeap<search::Candidate> =
            std::collections::BinaryHeap::new();
        queue.push(search::Candidate {
            bound: 0.0,
            lower: f32::NEG_INFINITY,
            key: root.key as u64,
        });
        let mut scanned = 0usize;
        while let Some(node) = queue.pop() {
            // Radius pruning skips a subtree whose *every* row is worse than
            // the incumbent k-th upper bound. `node.lower` is already a valid
            // lower bound in the pending metric's score units.
            if let Some(kth) = set.kth_upper() {
                if !search::score_can_beat(node.lower, kth) {
                    continue;
                }
            }
            let Some(part) = self.store.partition(node.key as PartitionKey) else {
                continue;
            };
            if part.is_leaf() {
                // The budget is checked **before** the scan, so `beam = 1` scans
                // exactly one leaf. Only a leaf that admits at least one row is
                // charged; a leaf the mask rejects cannot contribute, and
                // charging it made a selective filter spend its budget on
                // partitions that add nothing and answer short.
                //
                // The admitted count comes from `search_into`, not from the
                // growth of `set`: the set prunes at its capacity, so a
                // replacement leaves its length unchanged although the leaf did
                // admit rows.
                // `beam` is a work bound for every query, not only a filtered
                // one: `allowed` is `None` when there is no mask, and gating
                // the check on it turned an unfiltered SPANN search into a
                // full leaf scan (`nprobe`/`beam` had no effect).
                if scanned >= budget {
                    break;
                }
                let query = part.make_query(&self.rotation, q);
                let admitted = part.search_into(&query, q, metric, &mut set, allowed);
                if admitted > 0 || allowed.is_none() {
                    scanned += 1;
                }
            } else {
                for child in &part.children {
                    if let Some(c) = self.store.partition(*child) {
                        let priority = search::partition_priority(q, &c.centroid, metric);
                        let lower =
                            search::partition_score_lower(q, q_norm, &c.centroid, c.radius, metric);
                        queue.push(search::Candidate {
                            bound: priority,
                            lower,
                            key: *child as u64,
                        });
                    }
                }
            }
        }
        set
    }

    /// The statement path: `ef` is the candidate budget the executor asks for.
    pub fn search_candidates(&self, q: &[f32], ef: usize) -> Vec<(u64, f32)> {
        self.search(q, ef.max(1), None)
    }
}

#[cfg(test)]
#[path = "mod_tests_ut.rs"]
mod tests;
