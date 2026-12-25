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

//! A **chain of chunks** that together form one tree (`SPANN_DESIGN.md` §5.4,
//! §6.5 without a manifest object: the catalog's chunk records *are* the
//! manifest).
//!
//! A checkpoint no longer rebuilds a segment's tree. It rewrites the partitions
//! that changed - a leaf that took rows, a node whose children changed, the
//! nodes a split created - and publishes them as one more chunk:
//!
//! ```text
//! chunk_7.idx  (newest)  leaf 41 (rewritten), leaf 42/43 (split), node 40
//! chunk_3.idx            the tree as of the last full build
//! ```
//!
//! Resolution is **newest wins per key**: a node key names one partition, and
//! the first layer that mentions it is its current page. The walk therefore
//! starts at the root of the newest layer that holds it and resolves every child
//! through the same table, which is what lets a delta chunk carry dangling
//! edges - its untouched children (and its ancestors) stay in older chunks.
//!
//! Cost of resolution: one binary search over `keys`, plus the page read itself.
//! For 390k partitions the table is ~3 MB, built once at open.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use common::RowMask;
use index::spann::search::{self, SearchSet};
use index::spann::{Member, Options, PartitionKey, SpannError, ROOT_KEY};
use index::vector::Metric;

use super::{FileIndex, TreeMeta};

/// One row of the merged directory: the newest copy of a partition.
#[derive(Clone, Debug, PartialEq)]
pub struct ChainMeta {
    pub key: PartitionKey,
    pub level: u32,
    pub members: usize,
    pub radius: f32,
    pub children: Vec<PartitionKey>,
    pub centroid: Vec<f32>,
}

impl From<TreeMeta> for ChainMeta {
    fn from(meta: TreeMeta) -> Self {
        Self {
            key: meta.key,
            level: meta.level,
            members: meta.members,
            radius: meta.radius,
            children: meta.children,
            centroid: meta.centroid,
        }
    }
}

impl ChainMeta {
    /// The page of `key` inside one layer, as the chain reports it.
    fn read(chunk: &FileIndex, key: PartitionKey) -> Option<Self> {
        let meta = chunk.meta(key)?;
        Some(Self {
            key: meta.key,
            level: meta.level,
            members: meta.count as usize,
            radius: meta.radius,
            children: chunk.children(key),
            centroid: chunk.centroid(key)?,
        })
    }
}

/// What a chain covers, as the coverage check needs it (§9.7).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Coverage {
    /// Rows reachable from the root.
    pub rows: usize,
    /// Row ids held by more than one reachable leaf: a bug, never a state.
    pub duplicates: Vec<u64>,
    /// Rows the caller asked about that no reachable leaf holds. Filled by
    /// [`ChunkChain::covers`]; empty for a plain [`ChunkChain::coverage`].
    pub missing: Vec<u64>,
    /// Child edges naming a key no layer holds: the chain is incomplete, so the
    /// subtree behind the edge is invisible.
    pub dangling: Vec<PartitionKey>,
}

impl Coverage {
    pub fn is_complete(&self) -> bool {
        self.duplicates.is_empty() && self.missing.is_empty() && self.dangling.is_empty()
    }
}

/// Layers that together answer as one tree.
#[derive(Debug)]
pub struct ChunkChain {
    /// **Newest first.** A key is served by the first layer that names it.
    layers: Vec<Arc<FileIndex>>,
    /// `(key, layer)`, ascending by key. The entry for a duplicate key is the
    /// newest layer, because the layers were walked newest-first while building.
    owners: Vec<(PartitionKey, u32)>,
    root: PartitionKey,
    beam: usize,
}

impl ChunkChain {
    /// Opens the chain. `paths` must be **newest first** - the order the catalog
    /// hands the chunks back in, newest chunk id first.
    pub fn open(paths: &[std::path::PathBuf], opts: &Options) -> Result<Self, SpannError> {
        if paths.is_empty() {
            return Err(SpannError::Corrupt(
                "a chain needs at least one chunk".to_string(),
            ));
        }
        let mut layers = Vec::with_capacity(paths.len());
        for path in paths {
            layers.push(Arc::new(FileIndex::open(path, opts)?));
        }
        Ok(Self::from_layers(layers, opts))
    }

    /// [`Self::open`] over already-mapped chunks.
    pub fn from_layers(layers: Vec<Arc<FileIndex>>, opts: &Options) -> Self {
        debug_assert!(!layers.is_empty(), "callers check before opening");
        let mut owners: Vec<(PartitionKey, u32)> = Vec::new();
        let mut seen: HashSet<PartitionKey> = HashSet::new();
        for (layer, chunk) in layers.iter().enumerate() {
            // Keys, not `tree_meta`: the owner table needs the key set and
            // nothing else, and `tree_meta` copies a `dims`-sized centroid per
            // node - at 1536d that is the difference between 4 B and 6 KB per
            // partition, per layer, per open (a checkpoint opens the chain twice
            // and reloads it once).
            for key in chunk.keys() {
                if seen.insert(key) {
                    owners.push((key, layer as u32));
                }
            }
        }
        owners.sort_by_key(|(key, _)| *key);
        // The root is the smallest key either way (keys are allocated in
        // creation order), but taking it from the table rather than assuming 0
        // keeps a re-keyed chunk readable.
        let root = owners
            .first()
            .map(|(key, _)| *key)
            .filter(|key| *key == ROOT_KEY)
            .or_else(|| {
                // A chunk built by an older writer numbers by DFS position, where
                // the root is still the smallest key.
                owners.first().map(|(key, _)| *key)
            })
            .unwrap_or(ROOT_KEY);
        Self {
            layers,
            owners,
            root,
            beam: opts.base_beam,
        }
    }

    /// Number of chunks in the chain, newest first.
    pub fn layers(&self) -> usize {
        self.layers.len()
    }

    /// The bytes this chain holds in the heap: the owner table plus each
    /// layer's header/rotation. The slot pages are page cache and are not part
    /// of it (`buffer::mapped::mapped_bytes` reports those).
    pub fn heap_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.owners.capacity() * std::mem::size_of::<(PartitionKey, u32)>()
            + self
                .layers
                .iter()
                .map(|layer| layer.heap_bytes())
                .sum::<usize>()
    }

    /// Drops the resident pages of every layer, returning the bytes released.
    ///
    /// A chain is the only long-lived owner of a segment's chunk mappings, so
    /// this is the call that brings an idle index's RSS back down without
    /// closing it: the pages come back from the file on the next query.
    pub fn release_pages(&self) -> usize {
        self.layers.iter().map(|layer| layer.release_pages()).sum()
    }

    /// The segment every layer was written for.
    pub fn segment(&self) -> u32 {
        self.layers
            .first()
            .map(|layer| layer.segment())
            .unwrap_or(0)
    }

    /// The chain with `layer` as its **newest** chunk.
    ///
    /// What a checkpoint needs: it already holds the chain that is answering, so
    /// the delta must not be assembled by re-opening the older layers from their
    /// paths - each open maps and validates a file, and the base chunk is the
    /// same bytes it validated on the previous checkpoint. The owner table is
    /// rebuilt from the new layer's keys plus the ones it does not name, which
    /// is four bytes per partition.
    pub fn with_newest(&self, layer: Arc<FileIndex>) -> Self {
        let mut owners: Vec<(PartitionKey, u32)> =
            Vec::with_capacity(self.owners.len() + layer.partitions());
        let mut newest: HashSet<PartitionKey> = HashSet::with_capacity(layer.partitions());
        for key in layer.keys() {
            if newest.insert(key) {
                owners.push((key, 0));
            }
        }
        for (key, old) in &self.owners {
            if !newest.contains(key) {
                // The old layers shift down by one.
                owners.push((*key, old + 1));
            }
        }
        owners.sort_by_key(|(key, _)| *key);
        let mut layers = Vec::with_capacity(self.layers.len() + 1);
        layers.push(layer);
        layers.extend(self.layers.iter().cloned());
        let root = owners
            .first()
            .map(|(key, _)| *key)
            .filter(|key| *key == ROOT_KEY)
            .or_else(|| owners.first().map(|(key, _)| *key))
            .unwrap_or(ROOT_KEY);
        Self {
            layers,
            owners,
            root,
            beam: self.beam,
        }
    }

    pub fn root(&self) -> PartitionKey {
        self.root
    }

    pub fn dims(&self) -> usize {
        self.layers.first().map(|layer| layer.dims()).unwrap_or(0)
    }

    pub fn metric(&self) -> Metric {
        self.layers
            .first()
            .map(|layer| layer.metric())
            .unwrap_or(Metric::L2)
    }

    pub fn height(&self) -> u32 {
        self.meta(self.root).map(|meta| meta.level).unwrap_or(0)
    }

    /// Partitions in the merged directory, counting shadowed copies once.
    pub fn partitions(&self) -> usize {
        self.owners.len()
    }

    /// The highest key any layer names. New nodes take keys above it, which is
    /// why a delta never collides with a published page.
    pub fn max_key(&self) -> u64 {
        self.owners
            .last()
            .map(|(key, _)| u64::from(*key))
            .unwrap_or(0)
    }

    fn owner(&self, key: PartitionKey) -> Option<usize> {
        self.owners
            .binary_search_by_key(&key, |(owner, _)| *owner)
            .ok()
            .map(|at| self.owners[at].1 as usize)
    }

    /// The current page of `key`: the newest layer that names it.
    pub fn meta(&self, key: PartitionKey) -> Option<ChainMeta> {
        let layer = self.owner(key)?;
        ChainMeta::read(&self.layers[layer], key)
    }

    pub fn centroid(&self, key: PartitionKey) -> Option<Vec<f32>> {
        let layer = self.owner(key)?;
        self.layers[layer].centroid(key)
    }

    pub fn children(&self, key: PartitionKey) -> Vec<PartitionKey> {
        self.meta(key).map(|meta| meta.children).unwrap_or_default()
    }

    /// A published leaf's rows: `(key) -> members`, the page a split reads back.
    pub fn slot_members(&self, key: PartitionKey) -> Option<Vec<Member>> {
        let layer = self.owner(key)?;
        self.layers[layer].slot_members(key)
    }

    /// `key`'s row ids only, from its owning layer.
    ///
    /// Separate from [`Self::slot_members`] because the two can disagree: the
    /// ids column reads on its own (`4 B/row`) while the codes page is what a
    /// scan needs, so a leaf whose codes cannot be read is "covered" by
    /// [`Self::row_ids`] and invisible to [`Self::search`].
    pub fn slot_row_ids(&self, key: PartitionKey) -> Option<Vec<u64>> {
        let layer = self.owner(key)?;
        self.layers[layer].slot_row_ids(key)
    }

    /// The merged directory, ascending by key - what a live tree loads.
    pub fn tree_meta(&self) -> Vec<ChainMeta> {
        self.owners
            .iter()
            .filter_map(|(key, layer)| ChainMeta::read(&self.layers[*layer as usize], *key))
            .collect()
    }

    /// Rows the **reachable** leaves hold (§6.2 section F's role, per chain).
    ///
    /// Reachability, not "every layer's leaves": a leaf a merge retired is still
    /// named by an older chunk, but the parent's current page no longer points
    /// at it, so its rows moved and must not be counted twice.
    pub fn row_ids(&self) -> Vec<u64> {
        let mut ids = Vec::new();
        self.walk_leaves(|key, layer, _meta| {
            if let Some(rows) = self.layers[layer].slot_row_ids(key) {
                ids.extend(rows);
            }
        });
        ids
    }

    /// Rows the directory says are covered - no page read, so this is what a
    /// `SHOW INDEX` or a query's coverage test can afford.
    pub fn len(&self) -> usize {
        let mut rows = 0;
        self.walk_leaves(|_key, _layer, meta| rows += meta.members);
        rows
    }

    pub fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }

    /// Visits every reachable leaf once: `(key, layer, meta)`.
    fn walk_leaves(&self, mut visit: impl FnMut(PartitionKey, usize, ChainMeta)) {
        let mut stack = vec![self.root];
        let mut seen: BTreeSet<PartitionKey> = BTreeSet::new();
        while let Some(key) = stack.pop() {
            if !seen.insert(key) {
                continue;
            }
            let Some(layer) = self.owner(key) else {
                continue;
            };
            let Some(meta) = self.meta(key) else {
                continue;
            };
            if meta.level <= 1 {
                visit(key, layer, meta);
            } else {
                stack.extend(meta.children.iter().copied());
            }
        }
    }

    /// Reachability, duplicate rows and dangling edges - the three ways a delta
    /// can be wrong.
    /// Child edges that land on no layer - the half of [`Self::coverage`] that
    /// needs the directory only.
    ///
    /// `coverage` also reads every reachable leaf's slot page, because it counts
    /// rows and looks for duplicates: O(rows) page misses, which a checkpoint
    /// cannot afford on its own publish path. This is O(partitions) and catches
    /// the failure a truncated delta produces (an edge into a page no chunk
    /// holds), which is the one the publisher has to refuse.
    pub fn dangling(&self) -> Vec<PartitionKey> {
        let mut out = Vec::new();
        for (key, _) in &self.owners {
            let Some(meta) = self.meta(*key) else {
                continue;
            };
            for child in meta.children {
                if self.owner(child).is_none() {
                    out.push(child);
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    pub fn coverage(&self) -> Coverage {
        let mut out = Coverage::default();
        let mut seen: HashMap<u64, PartitionKey> = HashMap::new();
        self.walk_leaves(|key, layer, _meta| {
            let Some(rows) = self.layers[layer].slot_row_ids(key) else {
                return;
            };
            for id in rows {
                out.rows += 1;
                if let Some(other) = seen.insert(id, key) {
                    if other != key {
                        out.duplicates.push(id);
                    }
                }
            }
        });
        out.duplicates.sort_unstable();
        out.duplicates.dedup();
        // Every edge, from every node the chain can reach or name, must land on
        // some layer: an edge to a missing key is what a truncated delta looks
        // like.
        for (key, _) in &self.owners {
            let Some(meta) = self.meta(*key) else {
                continue;
            };
            for child in meta.children {
                if self.owner(child).is_none() {
                    out.dangling.push(child);
                }
            }
        }
        out.dangling.sort_unstable();
        out.dangling.dedup();
        out
    }

    /// [`Self::coverage`] plus "which live rows the tree does **not** hold".
    ///
    /// The caller's `live` is the segment's row set; a delta that dropped a leaf
    /// page shows up here rather than as a silently smaller index. This is a
    /// diagnostic (the tests' `covers`), not a query path, so it takes a plain
    /// set rather than the [`RowBitmap`] a filter uses.
    pub fn covers(&self, live: &HashSet<u64>) -> Coverage {
        let mut out = self.coverage();
        let mut held: HashSet<u64> = HashSet::new();
        self.walk_leaves(|key, layer, _meta| {
            if let Some(rows) = self.layers[layer].slot_row_ids(key) {
                held.extend(rows);
            }
        });
        out.missing = live.difference(&held).copied().collect();
        out.missing.sort_unstable();
        out
    }

    /// Approximate k-NN over the whole chain. Same best-first walk as
    /// [`FileIndex::search`], with every key resolved through [`Self::meta`].
    pub fn search(&self, q: &[f32], k: usize, beam: Option<usize>) -> Vec<(u64, f32)> {
        self.run_search(q, k, beam, None).into_sorted()
    }

    pub fn search_filtered(
        &self,
        q: &[f32],
        k: usize,
        beam: Option<usize>,
        allowed: &RowMask,
    ) -> Vec<(u64, f32)> {
        self.run_search(q, k, beam, Some(allowed)).into_sorted()
    }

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

    /// The admitted rows this chain holds, scored exactly.
    ///
    /// `SpannHandle::search_filtered` calls this once its widened beam still
    /// came back short: the beam is a work bound, not a correctness one, so a
    /// selective filter must fall back to walking every leaf rather than answer
    /// fewer than `k` rows while admitted rows exist.
    pub fn search_admitted_exact(&self, q: &[f32], k: usize, allowed: &RowMask) -> Vec<(u64, f32)> {
        self.run_search(q, k, Some(usize::MAX), Some(allowed))
            .into_sorted()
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
        let dims = self.dims();
        if k == 0 || q.len() != dims || self.owners.is_empty() {
            return SearchSet::new(1, 0);
        }
        let metric = self.metric();
        let prepared = if metric == Metric::Cos {
            index::vector::cosine_unit(q)
        } else {
            std::borrow::Cow::Borrowed(q)
        };
        let q = prepared.as_ref();
        let q_norm = search::query_metric_norm(q, metric);
        let budget = beam.unwrap_or(self.beam).max(1);
        let mut set = SearchSet::with_default_capacity(k);
        let mut queue: std::collections::BinaryHeap<search::Candidate> =
            std::collections::BinaryHeap::new();
        queue.push(search::Candidate {
            bound: 0.0,
            lower: f32::NEG_INFINITY,
            key: u64::from(self.root),
        });
        let mut scanned = 0usize;
        while let Some(node) = queue.pop() {
            if let Some(kth) = set.kth_upper() {
                if !search::score_can_beat(node.lower, kth) {
                    continue;
                }
            }
            let key = node.key as PartitionKey;
            let Some(meta) = self.meta(key) else {
                continue;
            };
            if meta.level <= 1 {
                // The budget is checked **before** the scan, so `beam = 1`
                // scans exactly one leaf. Only a leaf that admits at least one
                // row is charged: a leaf the mask rejects cannot contribute, and
                // charging it made a selective filter come back short.
                if scanned >= budget {
                    break;
                }
                let admitted = match self.owner(key) {
                    Some(layer) => self.layers[layer].scan_leaf_into(key, q, allowed, &mut set),
                    None => 0,
                };
                if admitted > 0 || allowed.is_none() {
                    scanned += 1;
                }
                continue;
            }
            for child in meta.children {
                let Some(centroid) = self.centroid(child) else {
                    continue;
                };
                let radius = self.meta(child).map(|meta| meta.radius).unwrap_or(0.0);
                let priority = search::partition_priority(q, &centroid, metric);
                let lower = search::partition_score_lower(q, q_norm, &centroid, radius, metric);
                queue.push(search::Candidate {
                    bound: priority,
                    lower,
                    key: u64::from(child),
                });
            }
        }
        set
    }
}
impl index::spann::page_tree::PageSource for ChunkChain {
    fn page(&self, key: u64) -> Option<index::spann::page_tree::PageMeta> {
        let key = PartitionKey::try_from(key).ok()?;
        let meta = self.meta(key)?;
        Some(index::spann::page_tree::PageMeta {
            key: u64::from(meta.key),
            level: meta.level,
            centroid: meta.centroid,
            radius: meta.radius,
            children: meta.children.into_iter().map(u64::from).collect(),
            count: meta.members,
        })
    }

    fn slots(&self, key: u64) -> Option<Vec<Member>> {
        self.slot_members(PartitionKey::try_from(key).ok()?)
    }
}

#[cfg(test)]
#[path = "chain_tests_ut.rs"]
mod tests;
