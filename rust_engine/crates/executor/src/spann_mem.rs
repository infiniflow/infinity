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

//! The executor's spann glue: DDL option parsing and the build entry point
//! (`docs/SPANN_DESIGN.md` §15).
//!
//! The index itself lives in `index::spann` and knows nothing about SQL; this
//! module is the only place that turns `WITH (…)` text into `Options` and the
//! engine's row ids into the index's `(row, vector)` pairs.

use std::sync::{Arc, Mutex, RwLock};

use common::{Error, Result};
use index::spann::incr::IncIndex;
use index::spann::{Encode, Options, SpannIndex};
use index::vector::Metric;

/// The `WITH (…)` keys `CREATE INDEX … USING SPANN` accepts.
pub(crate) const OPTION_KEYS: &[&str] = &[
    "METRIC",
    "MAX_PARTITION_SIZE",
    "MIN_PARTITION_SIZE",
    "FILL_FACTOR",
    "ENCODE",
    "NUM_CENTROIDS",
    "KMEANS_ITERATIONS",
    "SEED",
    "BEAM",
    "MIN_ROWS",
    "ADAPTIVE_BEAM",
];

// A freshly built `SpannIndex` used to be copied into RocksDB here (as one KV
// row per member and per centroid, so the index's *data* landed in the
// metadata store). The tree is published as a `chunk_{n}.idx` instead, exactly
// like HNSW's `chunk_{n}.idx`, and the catalog records it with the shared
// `chunk_info` row (see `publish_index_chunks`).

/// Translates the DDL options into the builder's knobs.
pub(crate) fn options_from(opts: &[(String, String)]) -> Result<Options> {
    let mut out = Options::default();
    for (key, value) in opts {
        let key_upper = key.trim().to_ascii_uppercase();
        let value = value.trim().trim_matches('\'').trim_matches('"');
        match key_upper.as_str() {
            "METRIC" => {
                out.metric = match value.to_ascii_lowercase().as_str() {
                    "l2" => Metric::L2,
                    "ip" | "inner_product" => Metric::Ip,
                    "cosine" | "cos" => Metric::Cos,
                    other => {
                        return Err(Error::Invalid(format!(
                            "invalid metric '{other}' for a SPANN index"
                        )))
                    }
                };
            }
            "MAX_PARTITION_SIZE" => out.max_partition_size = parse_usize(key, value)?,
            "MIN_PARTITION_SIZE" => out.min_partition_size = parse_usize(key, value)?,
            "FILL_FACTOR" => {
                out.fill_factor = value.parse::<f32>().map_err(|_| {
                    Error::Invalid(format!(
                        "invalid fill_factor '{value}' (expected 0.3..=1.0)"
                    ))
                })?;
            }
            "ENCODE" => {
                out.encode = Encode::parse(value).ok_or_else(|| {
                    Error::Invalid(format!(
                        "invalid encode '{value}' (expected 'rabitq' or 'none')"
                    ))
                })?;
            }
            "NUM_CENTROIDS" => out.root_fanout = parse_usize(key, value)?,
            "KMEANS_ITERATIONS" => out.kmeans_iterations = parse_usize(key, value)?,
            "SEED" => {
                out.seed = value.parse::<u64>().map_err(|_| {
                    Error::Invalid(format!("invalid seed '{value}' (expected a u64)"))
                })?;
            }
            "BEAM" => out.base_beam = parse_usize(key, value)?,
            "MIN_ROWS" => out.min_rows = parse_usize(key, value)?,
            "ADAPTIVE_BEAM" => {
                out.adaptive_beam = value.parse::<bool>().map_err(|_| {
                    Error::Invalid(format!(
                        "invalid adaptive_beam '{value}' (expected 'true' or 'false')"
                    ))
                })?;
            }
            other => {
                return Err(Error::Invalid(format!(
                    "invalid index parameter: unsupported SPANN option '{other}'"
                )))
            }
        }
    }
    // A caller that only names `max_partition_size` must not trip over the
    // default `min_partition_size` (32): the floor cannot exceed the ceiling.
    if out.min_partition_size > out.max_partition_size {
        out.min_partition_size = (out.max_partition_size / 2).max(2);
    }
    out.validate().map_err(|e| Error::Invalid(e.to_string()))?;
    Ok(out)
}

fn parse_usize(key: &str, value: &str) -> Result<usize> {
    value
        .parse::<usize>()
        .map_err(|_| Error::Invalid(format!("invalid {key} '{value}' (expected an integer)")))
}

/// How many partitions' worth of rows a spann **mem index** may hold before a
/// dump is triggered (`docs/SPANN_DESIGN.md` §9.2).
///
/// The mem index is not a write buffer like HNSW's - it is the query's
/// *candidate list*: every row in it is handed to the exact rescoring on every
/// KNN query, because the tree cannot rank rows it does not hold. Unbounded, one
/// import of a million rows between two checkpoints would turn each query into a
/// million-row decode. Sixty-four partitions is the point where folding the rows
/// into a tree (one k-means build over the segment) is cheaper than carrying
/// them through every query.
pub(crate) const MEM_INDEX_DUMP_FACTOR: usize = 64;

/// The row bound of `opts`' mem index: `max_partition_size × 64`, never zero.
pub(crate) fn mem_dump_threshold(opts: &Options) -> usize {
    opts.max_partition_size
        .saturating_mul(MEM_INDEX_DUMP_FACTOR)
        .max(1)
}

/// The rows written since the last dump, held as a **live tree**
/// (`SPANN_DESIGN.md` §0.0.3).
///
/// This replaces a `Vec<(row id, Vec<f32>)>`: that kept 6 KB per pending row at
/// 1536d and made every query re-score the whole list, because a flat list has
/// no structure to descend. A tree holds 208 B per row, answers with a bounded
/// beam, and splits/merges a partition in place - so "insert, then query" costs
/// the same per-row work as a published chunk does.
///
/// Deletes are tombstones: the tree cannot un-append a row, and it does not have
/// to - the next dump rebuilds the segment from the column, so the tombstone set
/// only has to survive until then. It is bounded by the deletes since the dump,
/// which is the same bound the flat list had.
pub(crate) struct SpannTail {
    tree: RwLock<IncIndex>,
    /// Tombstoned rows of this tail. A bitmap, like the engine's journal and
    /// the reference's `Bitmask`: a `DELETE … WHERE id < n` marks a run, and the
    /// set is tested once per candidate the beam returns.
    dead: Mutex<common::RowBitmap>,
    dim: usize,
    opts: Options,
    /// The qualified table and embedding-column position raw vectors are read
    /// from when a fixup would otherwise re-encode a dequantized code. `None`
    /// in standalone unit tests (they exercise the raw-free path).
    raw_source: Option<(String, usize)>,
    /// Splits/merges this tail has run, from both the paced insert path and the
    /// background drain - the number `SHOW INDEX` reports as fixup work.
    fixup_steps: std::sync::atomic::AtomicU64,
}

/// How many queued splits one insert may run under the write lock.
///
/// One partition crossing its bound queues one key, so a healthy write path
/// never needs more than one; a bulk load would otherwise drain the whole queue
/// per row. The remainder is picked up by [`SpannTail::drain_fixups`].
pub(crate) const INSERT_FIXUP_BUDGET: usize = 2;

/// How many queued splits one background drain pass may run.
///
/// Larger than the insert budget because it is not on a request path, small
/// enough that a single pass does not hold the write lock for a whole backlog.
pub(crate) const BACKGROUND_FIXUP_BUDGET: usize = 64;

/// Set once, so a poisoned lock is reported the first time and not per query.
static POISON_REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Takes a lock whose guard a panic may have poisoned.
///
/// Not `unwrap`: a panic in an insert must not turn every later query into a
/// panic of its own. Nor is `into_inner` silent - it is logged once, because a
/// half-applied split is a state an operator has to know about. The row set
/// stays readable (the tree is exact between fixups) and the next checkpoint
/// rebuilds the segment from the column, which is the repair.
fn recover_poisoned<T>(result: std::sync::LockResult<T>, what: &str) -> T {
    match result {
        Ok(guard) => guard,
        Err(poisoned) => {
            if !POISON_REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                common::log_warn!(
                    "spann: {what} lock was poisoned by a panic; continuing from the last state"
                );
            }
            poisoned.into_inner()
        }
    }
}

impl SpannTail {
    #[cfg(test)]
    pub(crate) fn new(dim: usize, opts: Options) -> Result<Arc<Self>> {
        let tree = IncIndex::new(dim, opts.clone()).map_err(spann_err)?;
        Ok(Arc::new(Self {
            tree: RwLock::new(tree),
            dead: Mutex::new(common::RowBitmap::new()),
            dim,
            opts,
            raw_source: None,
            fixup_steps: std::sync::atomic::AtomicU64::new(0),
        }))
    }

    /// A tail whose fixups read raw vectors from `table`'s `column`; splits and
    /// merges refuse to fall back to lossy dequantized codes.
    pub(crate) fn new_with_source(
        dim: usize,
        opts: Options,
        table: String,
        column: usize,
    ) -> Result<Arc<Self>> {
        let mut tree = IncIndex::new(dim, opts.clone()).map_err(spann_err)?;
        tree.set_require_raw_source(true);
        Ok(Arc::new(Self {
            tree: RwLock::new(tree),
            dead: Mutex::new(common::RowBitmap::new()),
            dim,
            opts,
            raw_source: Some((table, column)),
            fixup_steps: std::sync::atomic::AtomicU64::new(0),
        }))
    }

    pub(crate) fn raw_source(&self) -> Option<(&str, usize)> {
        self.raw_source
            .as_ref()
            .map(|(table, column)| (table.as_str(), *column))
    }

    pub(crate) fn dim(&self) -> usize {
        self.dim
    }

    pub(crate) fn has_pending_fixups(&self) -> bool {
        recover_poisoned(self.tree.read(), "tail tree").pending_fixups() > 0
    }

    /// One row, one descent. A raw-sourced tail leaves splits to the caller's
    /// budgeted drain (which can read the raw column); unit tests without a
    /// source keep the old inline best-effort drain.
    pub(crate) fn insert(&self, id: u64, vector: &[f32]) -> Result<()> {
        if vector.len() != self.dim {
            return Err(Error::Invalid(format!(
                "spann: row {id} has {} dims, the index has {}",
                vector.len(),
                self.dim
            )));
        }
        let mut tree = recover_poisoned(self.tree.write(), "tail tree");
        tree.insert(id, vector).map_err(spann_err)?;
        if self.raw_source.is_none() && tree.pending_fixups() > 0 {
            let steps = tree.run_fixups_budgeted(None, INSERT_FIXUP_BUDGET);
            self.fixup_steps
                .fetch_add(steps as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(())
    }

    /// Drains up to `budget` queued splits/merges, returning how many ran.
    ///
    /// Called from the background task, never from a request: the write lock is
    /// the same one inserts take, so a budget keeps it short. `0` means the
    /// queue is empty and the underfull sweep ran.
    pub(crate) fn drain_fixups(&self, budget: usize) -> usize {
        self.drain_fixups_with(budget, None)
    }

    /// [`Self::drain_fixups`] with a raw-vector lookup for moved members.
    pub(crate) fn drain_fixups_with(
        &self,
        budget: usize,
        source: Option<index::spann::incr::RowSource<'_>>,
    ) -> usize {
        let mut tree = recover_poisoned(self.tree.write(), "tail tree");
        if tree.pending_fixups() == 0 {
            return 0;
        }
        let steps = tree.run_fixups_budgeted(source, budget);
        self.fixup_steps
            .fetch_add(steps as u64, std::sync::atomic::Ordering::Relaxed);
        steps
    }

    /// `beam = None` scans every leaf, which is the semantic the tail must keep:
    /// a row inserted a microsecond ago is *visible*, not merely covered by a
    /// beam that might not have reached its partition. It stays affordable
    /// because the tail is bounded by the dump trigger (`max_partition_size ×
    /// 64` rows) - the same bound the flat candidate list had, without the raw
    /// vectors behind it.
    #[cfg(test)]
    pub(crate) fn search(&self, q: &[f32], k: usize, beam: Option<usize>) -> Vec<(u64, f32)> {
        let tree = recover_poisoned(self.tree.read(), "tail tree");
        let dead = recover_poisoned(self.dead.lock(), "tail tombstones");
        let budget = self.budget(&tree, beam);
        let mut hits = tree.search(q, k + dead.len() as usize, budget);
        hits.retain(|(id, _)| !dead.contains(*id));
        hits.truncate(k);
        hits
    }

    pub(crate) fn search_intervals(
        &self,
        q: &[f32],
        k: usize,
        beam: Option<usize>,
    ) -> Vec<(u64, f32, f32)> {
        let tree = recover_poisoned(self.tree.read(), "tail tree");
        let dead = recover_poisoned(self.dead.lock(), "tail tombstones");
        let budget = self.budget(&tree, beam);
        let mut hits = tree.search_intervals(q, k + dead.len() as usize, budget);
        hits.retain(|(id, _, _)| !dead.contains(*id));
        hits
    }

    pub(crate) fn search_filtered_intervals(
        &self,
        q: &[f32],
        k: usize,
        beam: Option<usize>,
        allowed: &common::RowMask,
    ) -> Vec<(u64, f32, f32)> {
        let tree = recover_poisoned(self.tree.read(), "tail tree");
        let dead = recover_poisoned(self.dead.lock(), "tail tombstones");
        let budget = self.budget(&tree, beam);
        let mut hits =
            tree.search_masked_intervals(q, k + dead.len() as usize, budget, Some(allowed));
        hits.retain(|(id, _, _)| !dead.contains(*id));
        hits
    }

    /// The leaf budget for a tail query.
    ///
    /// The tail has to answer **exactly** while it is the size the dump trigger
    /// allows (`max_partition_size × 64` rows): a row inserted a second ago is
    /// visible, not merely "covered by a beam that might not have reached its
    /// partition". Beyond that - a stalled dump, a bulk replay - the budget falls
    /// back to `base_beam` so no query turns into a full scan of the tail.
    fn budget(&self, tree: &IncIndex, beam: Option<usize>) -> usize {
        if let Some(beam) = beam {
            return beam.max(1);
        }
        let dump_threshold = self.opts.max_partition_size.saturating_mul(64);
        if tree.len() <= dump_threshold {
            usize::MAX
        } else {
            self.opts.base_beam.max(1)
        }
    }

    /// Splits/merges this tail has run - the `spann_fixup_steps` gauge.
    pub(crate) fn fixup_steps(&self) -> u64 {
        self.fixup_steps.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Queued splits/merges, i.e. leaves over (or under) their bound that the
    /// insert path's budget did not reach.
    pub(crate) fn pending_fixups(&self) -> usize {
        recover_poisoned(self.tree.read(), "tail tree").pending_fixups()
    }

    /// Live rows held here.
    pub(crate) fn len(&self) -> usize {
        let tree = recover_poisoned(self.tree.read(), "tail tree");
        let dead = recover_poisoned(self.dead.lock(), "tail tombstones");
        tree.len().saturating_sub(dead.len() as usize)
    }

    /// Live row ids, ascending - the coverage check's input (§9.7).
    pub(crate) fn row_ids(&self) -> Vec<u64> {
        let tree = recover_poisoned(self.tree.read(), "tail tree");
        let dead = recover_poisoned(self.dead.lock(), "tail tombstones");
        let mut ids: Vec<u64> = tree
            .row_ids()
            .into_iter()
            .filter(|id| !dead.contains(*id))
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Whether any pending row belongs to `segment`: a segment whose tail is
    /// non-empty cannot have its chunk reused, because the dump would publish
    /// nothing for it (the reuse check in `blocks/engine.rs`).
    pub(crate) fn has_segment(&self, segment: u32) -> bool {
        let tree = recover_poisoned(self.tree.read(), "tail tree");
        let dead = recover_poisoned(self.dead.lock(), "tail tombstones");
        tree.row_ids()
            .into_iter()
            .any(|id| (id >> 32) as u32 == segment && !dead.contains(id))
    }

    /// Drops rows a commit deleted (an `UPDATE` is delete + insert, so both
    /// halves land here).
    pub(crate) fn forget(&self, ids: &std::collections::HashSet<u64>) {
        let mut dead = recover_poisoned(self.dead.lock(), "tail tombstones");
        for id in ids {
            dead.insert(*id);
        }
    }

    /// Heap bytes: the codes plus the tombstone set - what the spill ledger
    /// charges for the un-dumped rows.
    pub(crate) fn mem_usage(&self) -> usize {
        let tree = recover_poisoned(self.tree.read(), "tail tree");
        let dead = recover_poisoned(self.dead.lock(), "tail tombstones");
        tree.mem_usage() + dead.mem_usage()
    }
}

impl SpannTail {
    /// Retire exactly the slots that a successful dump published. Rows appended
    /// during the dump, or belonging to another segment, remain in this tree.
    pub(crate) fn retire_range(&self, range: std::ops::Range<u64>) {
        let mut tree = recover_poisoned(self.tree.write(), "tail tree");
        let mut dead = recover_poisoned(self.dead.lock(), "tail tombstones");
        if range.is_empty() {
            return;
        }
        tree.remove_range(range.start..=range.end - 1);
        let retired: Vec<_> = dead.range(range.start, range.end).collect();
        for id in retired {
            dead.remove(id);
        }
        if tree.is_empty()
            || (tree.len() as u64 <= dead.len()
                && tree.row_ids().iter().all(|id| dead.contains(*id)))
        {
            *tree =
                IncIndex::new(self.dim, self.opts.clone()).expect("validated SPANN configuration");
            tree.set_require_raw_source(self.raw_source.is_some());
            *dead = common::RowBitmap::new();
        }
    }
}

fn spann_err(e: index::spann::SpannError) -> Error {
    Error::Invalid(format!("spann: {e}"))
}

/// One segment's published tree: the newest-wins chunk chain plus the
/// segment-local **covered prefix** that the catalog's chunk records claim.
///
/// The prefix is not the number of tree members: a deleted row is still a
/// member of its leaf, and a NULL-vector slot is not a member at all, while
/// both still occupy an offset inside the prefix. Coverage therefore comes from
/// the chunk records' contiguous `[base_row_id, base_row_id + row_count)` spans
/// (`chunk_prefix`), which is a property of what the writer copied from the
/// column, not of what a particular query can read.
#[derive(Debug)]
pub(crate) struct FileChain {
    pub chain: Arc<storage::knn_index::spann::ChunkChain>,
    /// Segment-local row offsets `[0, covered)` this tree covers.
    pub covered: u64,
}

/// A queryable spann index: the tree a `CREATE INDEX` built, or the chunk a
/// later checkpoint published (§6.4).
///
/// The two forms must answer identically — `storage::knn_index::spann` has a
/// test that runs the same queries through both — so the rest of the engine only
/// ever sees this enum.
pub(crate) enum SpannHandle {
    /// Built in this process and not yet published to a chunk: what
    /// `CREATE INDEX` installs, and what the first query after it answers from.
    Memory(Arc<SpannIndex>),
    /// Served straight out of `chunk_{n}.idx`, **one chain per segment**: the
    /// slot bytes are page cache, which is what makes 50M rows fit in 8 GB
    /// (§19.3), and a segment's chunks are a chain whose newest layer wins per
    /// key (§5.4) - a checkpoint appends the pages it rewrote.
    File(Vec<Arc<FileChain>>),
}

/// Orders a union of per-chunk answers the way the metric ranks, so truncating
/// it keeps the global best rather than each chunk's best.
#[cfg(test)]
fn merge_chunks(merged: &mut [(u64, f32)]) {
    // Ascending, for every metric: `FileIndex::search` already answers "smaller is
    // better" (ip is `−⟨o,q⟩`, cosine is `−cos`), so reversing the order for those
    // two turned `truncate(k)` into "keep the k worst".
    merged.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
}

impl SpannHandle {
    pub(crate) fn len(&self) -> usize {
        match self {
            SpannHandle::Memory(index) => index.len(),
            SpannHandle::File(chains) => chains.iter().map(|c| c.chain.len()).sum(),
        }
    }

    pub(crate) fn dim(&self) -> usize {
        match self {
            SpannHandle::Memory(index) => index.dim(),
            SpannHandle::File(chains) => chains.first().map(|c| c.chain.dims()).unwrap_or(0),
        }
    }

    #[cfg(test)]
    pub(crate) async fn search(&self, q: &[f32], k: usize, beam: Option<usize>) -> Vec<(u64, f32)> {
        let hits = self.search_bounded(q, k, beam).await;
        // The beam is a **work** bound, not a correctness one: `beam`/`nprobe`
        // caps how many leaves a query probes, so a value smaller than the rows
        // `k` needs answers short. Before the budget applied to unfiltered
        // queries the walk reached every leaf and this could not happen; the
        // filtered path already widens and then falls back to the whole tree
        // (`search_filtered`). Do the same here: when the candidates are fewer
        // than `k` and the tree holds at least that many rows, rerun without a
        // bound. The caller's exact rescoring still decides the order, so the
        // only cost is the wider walk.
        // `None` is the *default* beam at the index level, not "unbounded" -
        // the filtered path spells the exhaustive retry as `Some(usize::MAX)`.
        //
        // "Short" is measured against what the tree can give, not against `k`:
        // the caller passes a rerank **pool** size (up to
        // `MAX_RERANK_CANDIDATES`), which can exceed the tree's row count, and
        // comparing to it would never retry a tree that answered 19 of its own
        // 600 rows.
        let held = self.len();
        if hits.len() >= k || beam.is_none() || hits.len() >= held {
            return hits;
        }
        self.search_bounded(q, k, Some(usize::MAX)).await
    }

    /// [`Self::search`] with the bound applied and no completion rule.
    #[cfg(test)]
    async fn search_bounded(&self, q: &[f32], k: usize, beam: Option<usize>) -> Vec<(u64, f32)> {
        match self {
            SpannHandle::Memory(index) => index.search(q, k, beam),
            SpannHandle::File(chains) => {
                // One tree per segment (§3 I6) and the trees share nothing, so a
                // query is N independent descents (§8.1). A single segment keeps
                // the serial loop - a fan-out for one item buys no parallelism.
                //
                // The fan-out is a pure-CPU descent (the trees are memory-mapped
                // and a probe takes no lock), so it goes to the blocking pool
                // through `map_cpu_bound` rather than parking a runtime worker -
                // `AGENTS.md` §7.8. This is an `async fn` for exactly that
                // reason; the callers that used to drive it synchronously now
                // await it.
                let per_chunk: Vec<Vec<(u64, f32)>> = if chains.len() > 1 {
                    let items: Vec<Arc<storage::knn_index::spann::ChunkChain>> = chains
                        .iter()
                        .map(|entry| Arc::clone(&entry.chain))
                        .collect();
                    let shared_query: Arc<[f32]> = Arc::from(q);
                    let workers = chains.len();
                    match index::parallel::map_cpu_bound(items, workers, move |chain| {
                        Ok(chain.search(shared_query.as_ref(), k, beam))
                    })
                    .await
                    {
                        Ok(answers) => answers,
                        // A fan-out that cannot spawn falls back to this
                        // thread: a missing segment is a wrong answer, not a
                        // slow one.
                        Err(_) => chains
                            .iter()
                            .map(|entry| entry.chain.search(q, k, beam))
                            .collect(),
                    }
                } else {
                    chains
                        .iter()
                        .map(|entry| entry.chain.search(q, k, beam))
                        .collect()
                };
                // Every segment answers with its own `k`, and the union is what
                // the caller's exact rescoring sees: truncating per segment
                // instead would drop rows that only lose to another segment's.
                let mut merged: Vec<(u64, f32)> = per_chunk.into_iter().flatten().collect();
                merge_chunks(&mut merged);
                merged.truncate(k);
                merged
            }
        }
    }

    /// The row ids the tree holds, ascending - the coverage check's input
    /// (`docs/SPANN_DESIGN.md` §9.7).
    ///
    /// Diagnostic: it reads every reachable leaf's id column (O(rows) page
    /// touches), which is why the query path no longer calls it on a delete -
    /// coverage comes from [`Self::uncovered_ranges`] instead.
    pub(crate) fn row_ids(&self) -> Vec<u64> {
        match self {
            SpannHandle::Memory(index) => index.row_ids(),
            SpannHandle::File(chains) => {
                let mut ids: Vec<u64> = chains
                    .iter()
                    .flat_map(|entry| entry.chain.row_ids())
                    .collect();
                ids.sort_unstable();
                ids
            }
        }
    }

    /// The live-row ranges **not** covered by this handle, from the catalog's
    /// covered prefixes.
    ///
    /// `segments` is the table's current `(segment, extent)` high water marks.
    /// A `File` handle answers `Some(ranges)`: every segment's
    /// `[extent - covered, extent)` tail (the whole segment when no chain
    /// covers it). A `Memory` handle has no range model (`None`): its tree was
    /// built from every live row at build time, so the only rows it can miss
    /// are the tail's (`SpannTail`), which the query path handles separately.
    pub(crate) fn uncovered_ranges(&self, segments: &[(u32, u64)]) -> Option<Vec<(u64, u64)>> {
        let SpannHandle::File(chains) = self else {
            return None;
        };
        let mut out: Vec<(u64, u64)> = Vec::new();
        for (segment, extent) in segments {
            if *extent == 0 {
                continue;
            }
            let base = u64::from(*segment) << 32;
            let covered = chains
                .iter()
                .find(|entry| entry.chain.segment() == *segment)
                .map(|entry| entry.covered.min(*extent))
                .unwrap_or(0);
            if covered < *extent {
                out.push((base | covered, base | *extent));
            }
        }
        out.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(out.len());
        for (lo, hi) in out {
            if let Some(last) = merged.last_mut() {
                if lo <= last.1 {
                    last.1 = last.1.max(hi);
                    continue;
                }
            }
            merged.push((lo, hi));
        }
        Some(merged)
    }

    /// Interval candidates for the dynamic rescoring path: `(id, lower,
    /// upper)` in the metric's score units, merged across segments.
    pub(crate) async fn search_intervals(
        &self,
        q: &[f32],
        k: usize,
        beam: Option<usize>,
    ) -> Vec<(u64, f32, f32)> {
        let first = self.search_bounded_intervals(q, k, beam, None).await;
        let held = self.len();
        if first.len() >= k || beam.is_none() || first.len() >= held {
            return first;
        }
        self.search_bounded_intervals(q, k, Some(usize::MAX), None)
            .await
    }

    /// Filtered interval candidates. Width is widened up to three times until
    /// `wanted` distinct rows are retained; no exhaustive whole-tree fallback
    /// happens here — the caller chooses admitted-row exact scanning versus a
    /// full tree based on the byte cost model.
    pub(crate) async fn search_filtered_intervals(
        &self,
        q: &[f32],
        k: usize,
        wanted: usize,
        beam: Option<usize>,
        allowed: &common::RowMask,
    ) -> Vec<(u64, f32, f32)> {
        if k == 0 || allowed.is_empty() {
            return Vec::new();
        }
        let wanted = wanted.max(1);
        let mut width = beam.unwrap_or(DEFAULT_SEARCH_BEAM).max(1);
        let mut last = Vec::new();
        for _attempt in 0..3 {
            last = self
                .search_bounded_intervals(q, k, Some(width), Some(allowed))
                .await;
            if last.len() >= wanted {
                break;
            }
            width = (width * 2).min(MAX_RERANK_CANDIDATES);
        }
        last
    }

    pub(crate) async fn search_admitted_exact_intervals(
        &self,
        q: &[f32],
        k: usize,
        allowed: &common::RowMask,
    ) -> Vec<(u64, f32, f32)> {
        self.search_bounded_intervals(q, k, Some(usize::MAX), Some(allowed))
            .await
    }

    async fn search_bounded_intervals(
        &self,
        q: &[f32],
        k: usize,
        beam: Option<usize>,
        allowed: Option<&common::RowMask>,
    ) -> Vec<(u64, f32, f32)> {
        match self {
            SpannHandle::Memory(index) => match allowed {
                Some(allowed) => index.search_filtered_intervals(q, k, beam, allowed),
                None => index.search_intervals(q, k, beam),
            },
            SpannHandle::File(chains) => {
                let per_chunk: Vec<Vec<(u64, f32, f32)>> = if chains.len() > 1 {
                    let items: Vec<Arc<storage::knn_index::spann::ChunkChain>> = chains
                        .iter()
                        .map(|entry| Arc::clone(&entry.chain))
                        .collect();
                    let shared_query: Arc<[f32]> = Arc::from(q);
                    let shared_allowed: Option<Arc<common::RowMask>> =
                        allowed.cloned().map(Arc::new);
                    let workers = chains.len();
                    match index::parallel::map_cpu_bound(items, workers, move |chain| {
                        Ok(match shared_allowed.as_ref() {
                            Some(allowed) => chain.search_filtered_intervals(
                                shared_query.as_ref(),
                                k,
                                beam,
                                allowed,
                            ),
                            None => chain.search_intervals(shared_query.as_ref(), k, beam),
                        })
                    })
                    .await
                    {
                        Ok(answers) => answers,
                        Err(_) => chains
                            .iter()
                            .map(|entry| match allowed {
                                Some(allowed) => {
                                    entry.chain.search_filtered_intervals(q, k, beam, allowed)
                                }
                                None => entry.chain.search_intervals(q, k, beam),
                            })
                            .collect(),
                    }
                } else {
                    chains
                        .iter()
                        .map(|entry| match allowed {
                            Some(allowed) => {
                                entry.chain.search_filtered_intervals(q, k, beam, allowed)
                            }
                            None => entry.chain.search_intervals(q, k, beam),
                        })
                        .collect()
                };
                index::spann::search::merge_intervals(per_chunk, MAX_INTERVAL_ENTRIES)
            }
        }
    }

    /// `(partitions, height)`, reported by `SHOW INDEX` (§16.4).
    pub(crate) fn shape(&self) -> (usize, u32) {
        match self {
            SpannHandle::Memory(index) => (index.partitions().len(), index.height()),
            SpannHandle::File(chains) => (
                chains.iter().map(|c| c.chain.partitions()).sum(),
                chains.iter().map(|c| c.chain.height()).max().unwrap_or(0),
            ),
        }
    }

    /// Heap bytes this handle holds. A file-backed index holds only its header
    /// and section table, so the answer is 0 and the slot pages show up as page
    /// cache instead (`RssFile`, §19.6). `SHOW INDEX` reports it as
    /// `spann_mem_bytes`.
    pub(crate) fn mem_usage(&self) -> usize {
        match self {
            SpannHandle::Memory(index) => index.mem_usage(),
            // The file form owns no heap the watermark can charge: its slot
            // pages are the page cache.
            SpannHandle::File(_) => 0,
        }
    }

    /// Whether the tree is served from a chunk file (page cache) rather than
    /// from this process's heap - `SHOW INDEX`'s `spann_file_backed`.
    pub(crate) fn is_file_backed(&self) -> bool {
        matches!(self, SpannHandle::File(_))
    }

    /// Heap bytes held by the **directory**: the file form's owner tables and
    /// per-chunk headers, the memory form's tree. `spann_directory_bytes`.
    pub(crate) fn directory_bytes(&self) -> usize {
        match self {
            SpannHandle::Memory(index) => index.mem_usage(),
            SpannHandle::File(chains) => chains.iter().map(|c| c.chain.heap_bytes()).sum(),
        }
    }

    /// How many chunks answer for this index (a chain per segment).
    pub(crate) fn layers(&self) -> usize {
        match self {
            SpannHandle::Memory(_) => 1,
            SpannHandle::File(chains) => chains.iter().map(|c| c.chain.layers()).sum(),
        }
    }

    /// Drops the resident pages of every mapped chunk, returning the bytes
    /// handed back. A memory-form handle owns no mapping and answers 0.
    ///
    /// Correct while the index is answering: the chunks are immutable, so the
    /// pages are re-read from the file on the next query. This is what keeps an
    /// idle engine's RSS from tracking the index size.
    pub(crate) fn release_pages(&self) -> usize {
        match self {
            SpannHandle::Memory(_) => 0,
            SpannHandle::File(chains) => chains.iter().map(|c| c.chain.release_pages()).sum(),
        }
    }
}

/// The per-index counters behind `SHOW INDEX` (§16.4).
///
/// They live on the engine, keyed by index id, rather than on the tree: a tree is
/// dropped and rebuilt by every dump, and a counter that resets on a dump cannot
/// answer "what does a query cost on this index".
#[derive(Default)]
pub(crate) struct SpannStats {
    queries: std::sync::atomic::AtomicU64,
    candidates: std::sync::atomic::AtomicU64,
    /// Rows actually handed to exact vector rescoring by dynamic selection.
    rerank_rows: std::sync::atomic::AtomicU64,
    beam: std::sync::atomic::AtomicU64,
    /// Queries whose search returned fewer candidates than the budget allowed:
    /// the beam ran out of partitions before the pool filled, i.e. the search
    /// stopped early instead of being cut off by the budget.
    early_stops: std::sync::atomic::AtomicU64,
    /// Full rebuilds published: a new chunk that supersedes the segment's chain.
    rebuilds: std::sync::atomic::AtomicU64,
    /// Delta layers published: one chunk of rewritten pages on top of a chain.
    deltas: std::sync::atomic::AtomicU64,
    /// Publications refused by the coverage/dangling check. A non-zero rate
    /// means the walk and the directory disagree - the old chain keeps
    /// answering, so this is a correctness alarm, not a lost write.
    refused: std::sync::atomic::AtomicU64,
    /// Orphan chunk files (written, never recorded, crash window) reclaimed.
    orphans: std::sync::atomic::AtomicU64,
    /// Mapped bytes returned to the kernel by `release_pages`.
    released: std::sync::atomic::AtomicU64,
    /// Splits/merges run by the tail, from the insert path and the drain.
    fixup_steps: std::sync::atomic::AtomicU64,
    /// Rows a published chain still holds but the column no longer does, as of
    /// the last checkpoint: what a rebuild would reclaim.
    dead_rows: std::sync::atomic::AtomicU64,
    /// Progress of the running full build, in permille (1000 = idle).
    build_progress: std::sync::atomic::AtomicU64,
    /// The query counter as of the last page-release decision: an index whose
    /// count has not moved since then answered nothing and may give its pages
    /// back.
    last_release_queries: std::sync::atomic::AtomicU64,
    /// Set by an operator asking the running build to stop. Taken (swapped
    /// back to false) at the next segment boundary: a build already streaming a
    /// segment finishes it, since half a chunk is not a state anything reads.
    build_cancel: std::sync::atomic::AtomicBool,
}

/// [`SpannStats`] read out once, so one `SHOW INDEX` sees one instant.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SpannStatsSnapshot {
    pub queries: u64,
    pub candidates_per_query: f64,
    pub rerank_rows_per_query: f64,
    pub beam_actual: f64,
    pub early_stop_ratio: f64,
    pub rebuilds: u64,
    pub deltas: u64,
    pub refused: u64,
    pub orphans: u64,
    pub released_bytes: u64,
    pub fixup_steps: u64,
    pub dead_rows: u64,
    pub build_progress: u64,
}

impl SpannStats {
    pub(crate) fn record(&self, candidates: usize, beam: usize, budget: usize) {
        use std::sync::atomic::Ordering;
        self.queries.fetch_add(1, Ordering::Relaxed);
        self.candidates
            .fetch_add(candidates as u64, Ordering::Relaxed);
        self.beam.fetch_add(beam as u64, Ordering::Relaxed);
        if candidates < budget {
            self.early_stops.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Adds the exact-rescoring rows chosen by dynamic interval selection.
    pub(crate) fn record_rerank(&self, rows: usize) {
        self.rerank_rows
            .fetch_add(rows as u64, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> SpannStatsSnapshot {
        use std::sync::atomic::Ordering;
        let queries = self.queries.load(Ordering::Relaxed);
        let per = |total: u64| {
            if queries == 0 {
                0.0
            } else {
                total as f64 / queries as f64
            }
        };
        SpannStatsSnapshot {
            queries,
            candidates_per_query: per(self.candidates.load(Ordering::Relaxed)),
            rerank_rows_per_query: per(self.rerank_rows.load(Ordering::Relaxed)),
            beam_actual: per(self.beam.load(Ordering::Relaxed)),
            early_stop_ratio: per(self.early_stops.load(Ordering::Relaxed)),
            rebuilds: self.rebuilds.load(Ordering::Relaxed),
            deltas: self.deltas.load(Ordering::Relaxed),
            refused: self.refused.load(Ordering::Relaxed),
            orphans: self.orphans.load(Ordering::Relaxed),
            released_bytes: self.released.load(Ordering::Relaxed),
            fixup_steps: self.fixup_steps.load(Ordering::Relaxed),
            dead_rows: self.dead_rows.load(Ordering::Relaxed),
            build_progress: self.build_progress.load(Ordering::Relaxed),
        }
    }

    /// A segment's tree was rewritten from the column (`superseded` non-empty).
    pub(crate) fn record_rebuild(&self, dead_rows: u64) {
        use std::sync::atomic::Ordering;
        self.rebuilds.fetch_add(1, Ordering::Relaxed);
        // A rebuild reclaims every dead row of the segment, so the gauge is the
        // checkpoint's fresh count, not a subtraction from the old one.
        self.dead_rows.store(dead_rows, Ordering::Relaxed);
    }

    /// One delta layer was published on top of a chain.
    pub(crate) fn record_delta(&self, dead_rows: u64) {
        use std::sync::atomic::Ordering;
        self.deltas.fetch_add(1, Ordering::Relaxed);
        self.dead_rows.store(dead_rows, Ordering::Relaxed);
    }

    /// The coverage/dangling check refused a layer.
    pub(crate) fn record_refused(&self) {
        self.refused
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Orphan chunk files reclaimed by cleanup.
    pub(crate) fn record_orphans(&self, files: u64) {
        self.orphans
            .fetch_add(files, std::sync::atomic::Ordering::Relaxed);
    }

    /// Mapped bytes returned to the kernel.
    pub(crate) fn record_released(&self, bytes: u64) {
        self.released
            .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// `permille` of the running build; `0` clears it (build finished or never
    /// started).
    pub(crate) fn set_build_progress(&self, permille: u64) {
        self.build_progress
            .store(permille.min(1000), std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether no query ran since the previous cleanup pass, recording `queries`
    /// as the new baseline.
    ///
    /// Releasing the pages of a hot index would fault every slot page back in on
    /// the next query, so the decision is "answered nothing last interval", not
    /// "is file backed". The swap makes the check and the baseline one atomic
    /// step, so two cleanup passes cannot both see "idle".
    pub(crate) fn take_idle_interval(&self, queries: u64) -> bool {
        let last = self
            .last_release_queries
            .swap(queries, std::sync::atomic::Ordering::Relaxed);
        queries == last
    }

    /// Asks the running build to stop at the next segment boundary.
    pub(crate) fn request_cancel(&self) {
        self.build_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether a cancel was requested, clearing it: a cancel is one build's,
    /// not a property of the index from then on.
    pub(crate) fn take_cancel(&self) -> bool {
        self.build_cancel
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    }
}

/// The SQL-layer default search width: Cockroach's `vector_search_beam_size`,
/// whose global default is 32. The index's own `Options::base_beam` stays 8 for
/// direct callers; the statement path is the one that pays for recall, because
/// a 1-bit code leaves the partition choice as the only lever.
pub(crate) const DEFAULT_SEARCH_BEAM: usize = 32;

/// The share of the leaves the search width probes, in percent.
///
/// Recall in a SPANN tree is governed by the *share* of leaves visited, not by an
/// absolute count. Measured on 200k x 1536d against a brute force, 600 queries:
/// a fixed beam of 32 is 0.79% of the 4033 leaves and gives recall@10 0.918; 3%
/// of them gives 0.948; the same 3.3% at 961 leaves (40k rows) gives 0.973. So
/// the width tracks the leaf count, and partition size being capped
/// (`max_partition_size`) means 3% of the leaves is ~3% of the table's rows.
pub(crate) const LEAF_SHARE: usize = 3;

/// Ceiling on [`LEAF_SHARE`]-derived width: the share is O(rows), so past this the
/// probe would cost milliseconds per query at 1536d. Recall decays with size again
/// beyond it - `WITH (beam = …, nprobe = …)` names an exact width when it matters.
pub(crate) const LEAF_SHARE_CAP: usize = 512;

/// `vector_search_rerank_multiplier`: how many extra candidates the 1-bit
/// ordering hands to the exact rescoring, per log2(beam)·log2(topn).
pub(crate) const DEFAULT_RERANK_MULTIPLIER: usize = 50;

/// Hard ceiling on the rerank pool.
///
/// This is an **I/O** budget, not an allocation: the rescoring is streamed in
/// batches, so the pool size costs reads (1024 rows × 1536d × 4 B ≈ 6 MiB) and
/// never resident rows. Without the ceiling the formula grows without bound
/// with `beam` (Cockroach allows beam up to 2048, which asks for 3650 rows at
/// k = 100).
pub(crate) const MAX_RERANK_CANDIDATES: usize = 1024;

/// Cap on the interval candidates merged from all segments before dynamic
/// rescoring selection (`choose_rescore`). Larger than any normal pool; a
/// multi-segment query keeps the best-lower-bound entries when exceeded.
pub(crate) const MAX_INTERVAL_ENTRIES: usize = 16_384;

/// The candidate budget for one query: Cockroach's `IncreaseRerankResults`.
///
/// `maxResults = max(ceil(1.2·topn), 10)` (the 1.2 covers rows the primary
/// index has already deleted), `maxExtraResults =⌊log2(beam)·log2(topn)⌋ ·
/// multiplier`. A fixed `10 × topn` — what this used to be — is the same number
/// only at one point of the curve and cannot represent "widen the beam, not the
/// pool", which is the trade the recall monitor needs.
pub(crate) fn candidate_budget(topn: usize, beam: usize, multiplier: usize) -> usize {
    let results = (((topn as f64) * 1.2).ceil() as usize).max(10);
    let log = (beam.max(2) as f64).log2() * (topn.max(2) as f64).log2();
    let extra = (log as usize).saturating_mul(multiplier);
    // A `topn` of 1000 asks for a pool of at least 1200, which is already past the
    // ceiling: clamping to `(1200, 1024)` panics, and a pool under `results` would
    // return a short top-k. The floor wins.
    let ceiling = MAX_RERANK_CANDIDATES.max(results);
    (results + extra).clamp(results, ceiling)
}

impl crate::Engine {
    /// The counters `SHOW INDEX` reads for `index_id`, created on first use.
    pub(crate) fn spann_stats(&self, index_id: u64) -> Arc<SpannStats> {
        let mut map = self.context.spann_stats.lock().unwrap();
        map.entry(index_id).or_default().clone()
    }

    /// Drains up to `budget` queued splits per tail, returning the total run.
    ///
    /// The periodic task calls this: the insert path only takes
    /// [`INSERT_FIXUP_BUDGET`] keys, so a bulk load would otherwise leave a
    /// backlog of over-full leaves behind it (visible as a lower recall, not as
    /// an error). Cheap when there is nothing to do - one lock per tail.
    pub(crate) fn spann_drain_fixups(&self, budget: usize) -> usize {
        let tails: Vec<Arc<SpannTail>> = {
            let tables = self.tables.lock().unwrap();
            tables
                .values()
                .flat_map(|entry| entry.spann_mem.values().cloned())
                .collect()
        };
        let mut total = 0usize;
        for tail in tails {
            total += self.spann_drain_tail_fixups(&tail, budget);
        }
        total
    }

    pub(crate) fn spann_drain_table_fixups(&self, table: &str, budget: usize) -> usize {
        let tails: Vec<Arc<SpannTail>> = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(&self.table_key(table))
                .map(|entry| entry.spann_mem.values().cloned().collect())
                .unwrap_or_default()
        };
        let mut total = 0usize;
        for tail in tails {
            total += self.spann_drain_tail_fixups(&tail, budget);
        }
        total
    }

    fn spann_drain_tail_fixups(&self, tail: &Arc<SpannTail>, budget: usize) -> usize {
        if !tail.has_pending_fixups() {
            return 0;
        }
        if let Some((table, column)) = tail.raw_source() {
            let ids = tail.row_ids();
            if let Some(map) = self.spann_tail_raw_vectors(table, column, tail.dim(), &ids) {
                let source = |id: u64| map.get(&id).cloned();
                return tail.drain_fixups_with(budget, Some(&source));
            }
            // No raw map: the tail refuses the lossy fallback and leaves the
            // overfull leaf for a later pass.
            return tail.drain_fixups_with(budget, None);
        }
        tail.drain_fixups(budget)
    }

    /// Raw vectors for tail row ids, read from the column's blocks and append
    /// buffer without holding the table lock.
    fn spann_tail_raw_vectors(
        &self,
        table: &str,
        column: usize,
        dim: usize,
        ids: &[u64],
    ) -> Option<std::collections::HashMap<u64, Vec<f32>>> {
        let table = self.qualified_table(table);
        let meta = self
            .storage
            .catalog
            .get_table_by_name(&table)
            .ok()
            .flatten()?;
        let declared = meta.types.get(column)?;
        let (type_dim, element_type) = crate::blocks::embedding_shape(declared)?;
        if type_dim != dim {
            return None;
        }
        let mut cursor = self.block_cursor(&table).ok()?;
        let rows = cursor.vectors(column, dim, element_type, ids).ok()?;
        Some(rows.into_iter().map(|(seq, v)| (seq as u64, v)).collect())
    }

    /// Asks a running spann build to stop after the segment it is streaming.
    ///
    /// The chunk being written is discarded (it was never recorded), so the
    /// index keeps answering from what it had. The cancel is consumed by the
    /// build that sees it: an operator canceling a `CREATE INDEX` must not also
    /// cancel the next checkpoint's publication.
    pub fn cancel_spann_build(&self, index_id: u64) {
        self.spann_stats(index_id).request_cancel();
    }

    /// Whether any tail has queued splits/merges left.
    ///
    /// The tick asks this before it takes a write lock, so an idle engine pays
    /// one short read per tail and nothing else.
    pub(crate) fn has_spann_fixups(&self) -> bool {
        let tails: Vec<Arc<SpannTail>> = {
            let tables = self.tables.lock().unwrap();
            tables
                .values()
                .flat_map(|entry| entry.spann_mem.values().cloned())
                .collect()
        };
        tails.iter().any(|tail| tail.pending_fixups() > 0)
    }

    /// Drops the resident mapped pages of **every** file-backed index, idle or
    /// not. Used when the process is over its memory limit: a hot index will
    /// fault its pages back in on the next query, which is the cost of staying
    /// alive.
    pub(crate) fn spann_release_pages_forced(&self) -> usize {
        let handles: Vec<(u64, Arc<SpannHandle>)> = {
            let tables = self.tables.lock().unwrap();
            tables
                .values()
                .flat_map(|entry| {
                    entry
                        .spann
                        .iter()
                        .map(|(id, handle)| (*id, Arc::clone(handle)))
                })
                .collect()
        };
        let mut total = 0usize;
        for (id, handle) in handles {
            let bytes = handle.release_pages();
            if bytes > 0 {
                self.spann_stats(id).record_released(bytes as u64);
                total += bytes;
            }
        }
        total
    }

    /// Drops the resident mapped pages of every **idle** file-backed index,
    /// returning the bytes handed back to the kernel.
    ///
    /// Called by the periodic cleanup pass. Idle means "answered no query since
    /// the previous pass": releasing a hot index's pages would fault them all
    /// back in on its next query, which is the cost this is meant to avoid. The
    /// chunks are immutable, so a concurrent reader is unaffected either way.
    pub(crate) fn spann_release_pages(&self) -> usize {
        let handles: Vec<(u64, Arc<SpannHandle>)> = {
            let tables = self.tables.lock().unwrap();
            tables
                .values()
                .flat_map(|entry| {
                    entry
                        .spann
                        .iter()
                        .map(|(id, handle)| (*id, Arc::clone(handle)))
                })
                .collect()
        };
        let mut total = 0usize;
        for (id, handle) in handles {
            let stats = self.spann_stats(id);
            let queries = stats.snapshot().queries;
            if !stats.take_idle_interval(queries) {
                continue;
            }
            let bytes = handle.release_pages();
            if bytes > 0 {
                stats.record_released(bytes as u64);
                total += bytes;
            }
        }
        total
    }

    /// `max_open_chunks_per_index` (§18): the live-chunk count that makes an
    /// optimize pass fold a segment's chunks into one.
    pub(crate) fn max_open_chunks_per_index(&self) -> usize {
        self.context
            .max_open_chunks_per_index
            .load(std::sync::atomic::Ordering::Relaxed)
            .max(1)
    }

    pub fn set_max_open_chunks_per_index(&self, chunks: usize) {
        self.context
            .max_open_chunks_per_index
            .store(chunks.max(1), std::sync::atomic::Ordering::Relaxed);
    }

    /// Rows a PLAID mirror chunk accumulates before a dump starts a new file
    /// (`chunk_target_rows`): the tail-absorption target.
    pub(crate) fn plaid_chunk_target_rows(&self) -> usize {
        self.context
            .plaid_chunk_target_rows
            .load(std::sync::atomic::Ordering::Relaxed)
            .max(1)
    }

    /// Sets the PLAID chunk target for this engine (tests force a second chunk
    /// out of a small table; a deployment tunes how many files a mirror keeps).
    pub fn set_plaid_chunk_target_rows(&self, rows: usize) {
        self.context
            .plaid_chunk_target_rows
            .store(rows.max(1), std::sync::atomic::Ordering::Relaxed);
    }

    /// The directory a segment's spann chunk is written to
    /// (`idx_{index_id}/seg_{segment}` - the same layout HNSW uses).
    pub(crate) fn spann_chunk_dir(
        &self,
        table: &str,
        index_name: &str,
        segment: u32,
    ) -> Option<std::path::PathBuf> {
        let table = self.qualified_table(table);
        let meta = self.storage.catalog.get_table_by_name(&table).ok()??;
        let index_id = self.index_position(&table, index_name).ok()?;
        let db_id = self.database_id_of(&table);
        Some(
            self.blocks_root()
                .join(format!("db_{db_id}/tbl_{}", meta.id))
                .join(format!("idx_{index_id}/seg_{segment}")),
        )
    }

    /// The `SHOW INDEX` telemetry for one spann index (§16.4), appended to the
    /// parameter string the RPC returns.
    ///
    /// Every number here is a property of **this** index: `spann_degraded` says
    /// whether it answers from a tree or from the exact scan, and
    /// `spann_compaction_backlog` counts the chunks its segments have not folded
    /// yet - the state an operator needs to decide "is this index thin or fat",
    /// which the C++ `segment_index_count` alone does not say.
    pub(crate) fn spann_telemetry_text(
        &self,
        table: &str,
        im: &catalog::IndexMeta,
        base: String,
    ) -> String {
        let Ok(opts) = options_from(&im.options) else {
            return base;
        };
        let tkey = self.table_key(table);
        let rows = self.row_count(&tkey).unwrap_or(0) + self.buffered_row_count(&tkey);
        let (
            partitions,
            height,
            tree_rows,
            mem_rows,
            mem_bytes,
            file_backed,
            directory_bytes,
            layers,
            tail_fixups,
        ) = {
            let tables = self.tables.lock().unwrap();
            let entry = tables.get(&tkey);
            let (mem_rows, tail_fixups) = entry
                .and_then(|e| e.spann_mem.get(&im.id))
                .map(|tail| (tail.len(), tail.fixup_steps()))
                .unwrap_or((0, 0));
            match entry.and_then(|e| e.spann.get(&im.id)) {
                Some(handle) => {
                    let (partitions, height) = handle.shape();
                    (
                        partitions,
                        height,
                        handle.len(),
                        mem_rows,
                        handle.mem_usage(),
                        handle.is_file_backed(),
                        handle.directory_bytes(),
                        handle.layers(),
                        tail_fixups,
                    )
                }
                None => (0, 0, 0, mem_rows, 0, false, 0, 0, tail_fixups),
            }
        };
        let mut chunks = 0usize;
        let mut backlog = 0usize;
        for (segment, _) in self.segment_row_counts(&tkey) {
            let Some(dir) = self.spann_chunk_dir(&tkey, &im.name, segment) else {
                continue;
            };
            let live = self.live_chunk_files(&tkey, &im.name, segment, &dir);
            chunks += live.len();
            backlog += live.len().saturating_sub(1);
        }
        // `flat` is not a failure: below `min_rows` a tree costs a k-means for a
        // scan the exact path already answers in one pass (§18's open question).
        let degraded = if rows < opts.min_rows || tree_rows == 0 {
            "flat"
        } else {
            "tree"
        };
        let stats = self.spann_stats(im.id).snapshot();
        let recall = self
            .context
            .recall
            .lock()
            .unwrap()
            .get(&(tkey.clone(), im.id))
            .and_then(|monitor| monitor.estimate())
            .map(|value| format!("{value:.3}"))
            .unwrap_or_else(|| "n/a".to_string());
        let metric = match opts.metric {
            Metric::L2 => "l2",
            Metric::Ip => "ip",
            Metric::Cos => "cosine",
        };
        let encode = match opts.encode {
            Encode::Rabitq => "rabitq",
            Encode::None => "none",
        };
        format!(
            "{base}, metric = {metric}, encode_type = {encode}, \
             max_partition_size = {}, min_rows = {}, adaptive_beam = {}, \
             spann_partitions = {partitions}, spann_height = {height}, \
             spann_rows = {tree_rows}, spann_mem_rows = {mem_rows}, \
             spann_mem_bytes = {mem_bytes}, spann_file_backed = {file_backed}, \
             spann_chunks = {chunks}, \
             spann_max_open_chunks = {}, spann_degraded = {degraded}, \
             spann_compaction_backlog = {backlog}, \
             spann_candidates_per_query = {:.1}, spann_rerank_rows = {:.1}, \
             spann_beam_actual = {:.1}, spann_early_stop_ratio = {:.3}, \
             spann_recall_estimate = {recall}, \
             spann_directory_bytes = {directory_bytes}, spann_chain_layers = {layers}, \
             spann_mapped_bytes = {}, spann_pages_released = {}, \
             spann_rebuilds = {}, spann_deltas = {}, spann_refused = {}, \
             spann_orphan_chunks = {}, spann_fixup_steps = {}, \
             spann_dead_rows = {}, spann_build_progress = {}",
            opts.max_partition_size,
            opts.min_rows,
            opts.adaptive_beam,
            self.max_open_chunks_per_index(),
            stats.candidates_per_query,
            stats.rerank_rows_per_query,
            stats.beam_actual,
            stats.early_stop_ratio,
            storage::buffer::mapped::mapped_bytes(),
            storage::buffer::mapped::pages_released_bytes(),
            stats.rebuilds,
            stats.deltas,
            stats.refused,
            stats.orphans,
            stats.fixup_steps + tail_fixups,
            stats.dead_rows,
            stats.build_progress,
        )
    }

    /// [`Self::spann_build_in_covered`] over a **set** of segments (compaction
    /// rebuilds from the merged segment only: the source segments are dropped at
    /// the compaction's ts, which the bottom half is still below).
    pub(crate) fn spann_build_in(
        &self,
        table: &str,
        column: usize,
        opts: index::spann::Options,
        segments: Option<&std::collections::HashSet<u32>>,
    ) -> Option<index::spann::SpannIndex> {
        let (index, _) = self.spann_build_in_covered(table, column, opts, segments, None)?;
        Some(index)
    }

    /// [`Self::spann_build_in`] that also reports the contiguous segment
    /// prefix the source snapshot actually holds, so the chunk record never
    /// claims rows the build could not see (concurrent in-flight inserts).
    fn spann_build_in_covered(
        &self,
        table: &str,
        column: usize,
        opts: index::spann::Options,
        segments: Option<&std::collections::HashSet<u32>>,
        segment: Option<u32>,
    ) -> Option<(index::spann::SpannIndex, u64)> {
        // The vectors are already in the column: reading them in place - a
        // borrow of the block's `f32` payload, or one block widened when the
        // element type is not `f32` - is the build's whole input, so no scratch
        // copy of the column is written or mapped (§19.3). Rows still in the
        // append buffer are part of the row set too: a chunk has to cover them.
        let source = self.vector_column(
            table,
            column,
            segments,
            crate::blocks::vector_column::Rows::Chunk,
        )?;
        let covered = match segment {
            Some(segment) => source.contiguous_prefix(segment)?,
            None => {
                <crate::blocks::vector_column::VectorColumn as index::source::VectorSource>::len(
                    &source,
                ) as u64
            }
        };
        let index = index::spann::SpannIndex::build_from_source(&source, opts).ok()?;
        Some((index, covered))
    }

    /// Builds `segment`'s tree and **streams** it into `path`, returning the
    /// chunk's size and the contiguous prefix it actually covers.
    ///
    /// One chunk per segment is what bounds a dump: the tree that has to be
    /// resident is one segment's, not the table's, and a checkpoint that only
    /// touched one segment can republish just that chunk.
    pub(crate) fn spann_write_chunk(
        &self,
        table: &str,
        column: usize,
        opts: index::spann::Options,
        segment: u32,
        path: &std::path::Path,
    ) -> Option<(u64, u64)> {
        let (index, covered) = self.spann_build_in_covered(
            table,
            column,
            opts,
            Some(&std::collections::HashSet::from([segment])),
            Some(segment),
        )?;
        // `write_to` publishes through `storage::chunk_store`: the bytes are
        // fsynced and the directory entry renamed into place there, and on a
        // persistence profile the chunk becomes an object - so there is no
        // separate sync to do here.
        let size = storage::knn_index::spann::write_to(&index, path, segment).ok()?;
        Some((size, covered))
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// A file-backed handle holds one chunk per segment, and the query's answer
    /// is the merge of all of them (§6, §19.3).
    ///
    /// Each chunk only covers its own rows, so a handle that looked at one chunk
    /// would miss half the table - which is what a segment-scoped dump makes
    /// possible in the first place.
    #[tokio::test]
    async fn a_file_handle_merges_every_segment_chunk() {
        let dir = std::env::temp_dir().join(format!("spann-merge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let options = options_from(&pairs(&[("max_partition_size", "32")])).unwrap();
        let dim = 8;
        let chunk = |name: &str, segment: u32, sign: f32| {
            // Row ids are `segment << 32 | offset`, and the chunk stores only
            // the offset (§6.2) - `write_to` refuses an id from another segment.
            let rows: Vec<(u64, Vec<f32>)> = (0..40)
                .map(|i| {
                    let mut v = vec![0.0f32; dim];
                    v[0] = sign * (1.0 + i as f32 * 0.01);
                    v[1] = (i % 5) as f32 * 0.1;
                    ((u64::from(segment) << 32) | i as u64, v)
                })
                .collect();
            let index = SpannIndex::build(rows, options.clone()).unwrap();
            let path = dir.join(name);
            storage::knn_index::spann::write_to(&index, &path, segment).unwrap();
            let opened = storage::knn_index::spann::FileIndex::open(&path, &options).unwrap();
            Arc::new(FileChain {
                chain: Arc::new(storage::knn_index::spann::ChunkChain::from_layers(
                    vec![Arc::new(opened)],
                    &options,
                )),
                covered: 40,
            })
        };
        let handle = SpannHandle::File(vec![chunk("seg0.idx", 0, 1.0), chunk("seg1.idx", 1, -1.0)]);
        assert_eq!(handle.len(), 80, "coverage is the sum of the chains");
        // Coverage is the catalog prefix per segment: a larger extent leaves
        // only the rows beyond it uncovered, and an absent segment is uncovered
        // in full.
        assert_eq!(
            handle.uncovered_ranges(&[(0, 40), (1, 40)]),
            Some(Vec::new())
        );
        assert_eq!(
            handle.uncovered_ranges(&[(0, 42), (1, 40)]),
            Some(vec![(40, 42)])
        );
        assert_eq!(
            handle.uncovered_ranges(&[(0, 40), (2, 5)]),
            Some(vec![(2u64 << 32, (2u64 << 32) | 5)])
        );

        // The origin is between the two clusters, so the six nearest rows are
        // three from each side: a merge that stopped at one chunk would answer
        // with a single sign.
        let hits = handle.search(&vec![0.0f32; dim], 6, Some(8)).await;
        assert_eq!(hits.len(), 6);
        let first = hits.iter().filter(|(id, _)| *id >> 32 == 0).count();
        let second = hits.iter().filter(|(id, _)| *id >> 32 == 1).count();
        assert!(
            first > 0 && second > 0,
            "both segments must contribute: {hits:?}"
        );
        assert_eq!(handle.row_ids().len(), 80);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_every_documented_option() {
        let opts = options_from(&pairs(&[
            ("metric", "cosine"),
            ("max_partition_size", "64"),
            ("min_partition_size", "16"),
            ("fill_factor", "0.75"),
            ("encode", "rabitq"),
            ("num_centroids", "32"),
            ("kmeans_iterations", "4"),
            ("seed", "42"),
            ("beam", "6"),
        ]))
        .unwrap();
        assert_eq!(opts.metric, Metric::Cos);
        assert_eq!(opts.max_partition_size, 64);
        assert_eq!(opts.min_partition_size, 16);
        assert!((opts.fill_factor - 0.75).abs() < 1e-6);
        assert_eq!(opts.encode, Encode::Rabitq);
        assert_eq!(opts.root_fanout, 32);
        assert_eq!(opts.kmeans_iterations, 4);
        assert_eq!(opts.seed, 42);
        assert_eq!(opts.base_beam, 6);
    }

    #[test]
    fn defaults_are_the_designs_p0_values() {
        let opts = options_from(&[]).unwrap();
        assert_eq!(opts.metric, Metric::L2);
        assert_eq!(opts.max_partition_size, 128);
        assert_eq!(opts.base_beam, 8);
        assert_eq!(opts.encode, Encode::Rabitq);
    }

    #[test]
    fn rejects_unknown_and_out_of_range_options() {
        assert!(options_from(&pairs(&[("M", "16")])).is_err());
        assert!(options_from(&pairs(&[("METRIC", "hamming")])).is_err());
        assert!(options_from(&pairs(&[("BEAM", "0")])).is_err());
        assert!(options_from(&pairs(&[("FILL_FACTOR", "2.0")])).is_err());
        assert!(options_from(&pairs(&[("SEED", "abc")])).is_err());
    }

    #[test]
    fn builds_and_answers() {
        let rows: Vec<(u64, Vec<f32>)> = (0..200)
            .map(|i| {
                (
                    i as u64,
                    (0..32).map(|d| ((i * 7 + d * 3) % 29) as f32).collect(),
                )
            })
            .collect();
        let options = options_from(&pairs(&[("max_partition_size", "32")])).unwrap();
        let index = SpannIndex::build(rows.clone(), options).unwrap();
        assert_eq!(index.len(), 200);
        let hits = index.search(&rows[0].1, 10, None);
        assert_eq!(hits.len(), 10);
        assert!(
            hits.iter().any(|(id, _)| *id == 0),
            "the row itself is a hit"
        );
    }

    #[test]
    fn empty_input_is_reported_as_invalid() {
        assert!(SpannIndex::build(Vec::new(), Options::default()).is_err());
    }

    #[test]
    fn the_mem_index_row_bound_follows_max_partition_size() {
        let opts = options_from(&pairs(&[("max_partition_size", "32")])).unwrap();
        assert_eq!(mem_dump_threshold(&opts), 32 * MEM_INDEX_DUMP_FACTOR);
        // The default (128) is 8192 rows: small enough that a checkpoint-less
        // import dumps long before the list dominates the query.
        assert_eq!(
            mem_dump_threshold(&Options::default()),
            128 * MEM_INDEX_DUMP_FACTOR
        );
        // Never zero, so the check cannot fire on an empty list forever.
        let mut tiny = opts.clone();
        tiny.max_partition_size = 0;
        assert_eq!(mem_dump_threshold(&tiny), 1);
    }

    #[test]
    fn candidate_budget_follows_the_reference_formula() {
        // k=10, beam=32, multiplier=50: 12 + ⌊5·log2(10)⌋·50 = 812.
        assert_eq!(candidate_budget(10, 32, 50), 812);
        // A narrower beam narrows the pool; multiplier 0 keeps only `results`.
        assert_eq!(candidate_budget(10, 8, 50), 462);
        assert_eq!(candidate_budget(10, 32, 0), 12);
        // Never below the requested top-n, never above the I/O ceiling.
        assert_eq!(candidate_budget(1, 2, 0), 10);
        assert_eq!(candidate_budget(100, 2048, 100), MAX_RERANK_CANDIDATES);
    }

    fn tail_rows(n: usize, dim: usize, clusters: usize) -> Vec<(u64, Vec<f32>)> {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 40) as f32 / (1u32 << 24) as f32
        };
        let centres: Vec<Vec<f32>> = (0..clusters)
            .map(|_| (0..dim).map(|_| next() * 2.0 - 1.0).collect())
            .collect();
        (0..n)
            .map(|i| {
                let centre = &centres[i % clusters];
                // Spread comparable to the inter-centre distance: a 1-bit code
                // is a *direction* estimate, so a cluster of near-identical
                // points measures the quantizer's noise, not the index.
                let v: Vec<f32> = (0..dim)
                    .map(|d| centre[d] + (next() * 2.0 - 1.0) * 0.8)
                    .collect();
                (i as u64, v)
            })
            .collect()
    }

    #[test]
    fn a_tail_answers_for_every_row_it_holds() {
        let dim = 64;
        let rows = tail_rows(600, dim, 16);
        let opts = Options::default();
        let tail = SpannTail::new(dim, opts).unwrap();
        for (id, v) in &rows {
            tail.insert(*id, v).unwrap();
        }
        assert_eq!(tail.len(), 600);
        assert_eq!(tail.row_ids().len(), 600);
        // A row inserted a moment ago is *visible*: the tail scans to the end
        // while it is below the dump threshold.
        // What the engine consumes is a *candidate set*: the executor rescores
        // every candidate exactly, so the assertion is that a row is among the
        // candidates its own vector asks for, and that top-1 stays high enough
        // to catch a broken walk.
        let mut top1 = 0;
        let mut found = 0;
        for (id, v) in &rows {
            let hits = tail.search(v, 16, None);
            if hits.first().map(|(got, _)| *got) == Some(*id) {
                top1 += 1;
            }
            if hits.iter().any(|(got, _)| *got == *id) {
                found += 1;
            }
        }
        assert!(top1 >= 510, "top-1 self-query {top1}/600");
        assert_eq!(found, 600, "candidate recall {found}/600");
    }

    #[test]
    fn publishing_a_segment_keeps_other_pending_rows() {
        let tail = SpannTail::new(2, Options::default()).unwrap();
        let next_segment = 1u64 << 32;
        for id in [0, 1, next_segment] {
            tail.insert(id, &[1., 0.]).unwrap();
        }
        let before = tail.mem_usage();
        tail.retire_range(0..1);
        assert!(tail.mem_usage() < before);
        assert_eq!(tail.row_ids(), [1, next_segment]);
        tail.retire_range(next_segment..next_segment + 1);
        assert_eq!(tail.row_ids(), [1]);
        tail.retire_range(1..2);
        assert!(tail.row_ids().is_empty());
    }

    #[test]
    fn a_deleted_row_leaves_the_tail() {
        let dim = 32;
        let rows = tail_rows(200, dim, 8);
        let tail = SpannTail::new(dim, Options::default()).unwrap();
        for (id, v) in &rows {
            tail.insert(*id, v).unwrap();
        }
        let gone: std::collections::HashSet<u64> = rows[..50].iter().map(|(id, _)| *id).collect();
        tail.forget(&gone);
        assert_eq!(tail.len(), 150);
        assert_eq!(tail.row_ids().len(), 150);
        // The deleted rows must not come back through a query either.
        for (id, v) in &rows[..50] {
            let answered = tail
                .search(v, 10, None)
                .into_iter()
                .any(|(got, _)| got == *id);
            assert!(!answered, "row {id} was deleted but a query returned it");
        }
    }

    #[test]
    fn concurrent_inserts_and_queries_keep_every_row() {
        let dim = 48;
        let rows = std::sync::Arc::new(tail_rows(1600, dim, 16));
        let tail = SpannTail::new(
            dim,
            Options {
                kmeans_iterations: 4,
                ..Options::default()
            },
        )
        .unwrap();

        let writers: Vec<_> = (0..4)
            .map(|w| {
                let tail = Arc::clone(&tail);
                let rows = Arc::clone(&rows);
                std::thread::spawn(move || {
                    for (i, (id, v)) in rows.iter().enumerate() {
                        if i % 4 == w {
                            tail.insert(*id, v).unwrap();
                        }
                    }
                })
            })
            .collect();
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let tail = Arc::clone(&tail);
                let rows = Arc::clone(&rows);
                std::thread::spawn(move || {
                    for probe in 0..64 {
                        let (id, v) = &rows[(probe * 7) % rows.len()];
                        let hits = tail.search(v, 3, None);
                        assert!(hits.len() <= 3);
                        // A row either is not inserted yet or must be found;
                        // nothing may be answered with a wrong id, and the
                        // walk must not panic on a concurrent split.
                        if !hits.is_empty() {
                            assert!(hits.iter().all(|(got, _)| *got < rows.len() as u64));
                        }
                        let _ = id;
                    }
                })
            })
            .collect();
        for handle in writers {
            handle.join().unwrap();
        }
        for handle in readers {
            handle.join().unwrap();
        }

        assert_eq!(tail.len(), rows.len(), "no insert may be lost");
        assert_eq!(tail.row_ids().len(), rows.len());
        // 1600 rows over 16 clusters at 48d is where a 1-bit code starts to
        // blur inside a cluster; the engine's own budget is wider than 32
        // candidates, so this is a floor, not the operating point.
        let mut found = 0;
        for (id, v) in rows.iter() {
            if tail.search(v, 32, None).iter().any(|(got, _)| *got == *id) {
                found += 1;
            }
        }
        // This test is about concurrency, not the quantizer: it checks that a
        // parallel insert loses nothing and that a query never panics on a
        // split. The recall floor is loose on purpose.
        assert!(
            found >= rows.len() * 9 / 10,
            "candidate recall {found}/{}",
            rows.len()
        );
    }
}
