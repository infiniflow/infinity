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

//! The parsed options of one KNN scan.
//!
//! C++: `KnnScanSharedData` (`src/function/table/knn_scan_data.cppm`) and
//! `KnnSearchOption` (`src/storage/knn_index/knn_hnsw/hnsw_common.cppm`). The
//! scan loop itself lives in the executor's row pipeline; this type owns the
//! option surface it consumes.

/// `nprobe` (IVF), `ef` (HNSW) and `threshold` (distance/score cut-off).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct KnnScanOptions {
    pub nprobe: Option<usize>,
    pub ef: Option<usize>,
    pub threshold: Option<f64>,
    /// `WITH (recall_target = …)`: §11.3 item 5's budget-shaped interface. The
    /// target overrides the index's recall monitor for this statement.
    pub recall_target: Option<f32>,
    /// `WITH (latency_budget_ms = …)`: the latency half of the same interface.
    /// Only ever used to *narrow* a search whose recall is already above target.
    pub latency_budget_ms: Option<f32>,
    /// `WITH (beam = …)`: §11.3 item 5's hard override of the search width. It
    /// beats the recall monitor, which is what makes a bench able to hold the
    /// width fixed while it sweeps.
    pub beam: Option<usize>,
    /// `WITH (rerank_multiplier = …)`: Cockroach's session knob
    /// (`vector_search_rerank_multiplier`, 0..=100). It scales how many
    /// candidates the 1-bit ordering hands to the exact rescoring without
    /// touching the search width, which is the cheap half of the recall trade.
    pub rerank_multiplier: Option<usize>,
}

/// Looks up `name` in an option string, case-insensitively.
///
/// Two spellings reach this: the legacy SDK string `k=v;k=v` and the SQL
/// `WITH (k=v, k=v)` clause, which the server also forwards to `with_opts`.
/// Splitting on both separators is what lets `threshold=…` survive the second.
fn option(opts: &str, name: &str) -> Option<String> {
    opts.split([';', ',']).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_string())
    })
}

impl KnnScanOptions {
    /// `with_opts` is the SQL `WITH (…)` clause; `params` is the legacy
    /// `'topn=…;threshold=…'` string the SDK sends. The former wins.
    pub fn parse(with_opts: Option<&str>, params: &str) -> Self {
        let get = |name: &str| -> Option<String> {
            with_opts
                .and_then(|s| option(s, name))
                .or_else(|| option(params, name))
        };
        Self {
            nprobe: get("nprobe").and_then(|v| v.parse().ok()),
            ef: get("ef").and_then(|v| v.parse().ok()),
            threshold: get("threshold").and_then(|v| v.parse().ok()),
            // Out-of-range values are dropped rather than clamped: a
            // `recall_target` outside (0, 1] is a mistake, and silently
            // searching at 100% recall would hide it. The range check lives in
            // `RecallMonitor::set_target`.
            recall_target: get("recall_target").and_then(|v| v.parse::<f32>().ok()),
            latency_budget_ms: get("latency_budget_ms").and_then(|v| v.parse::<f32>().ok()),
            beam: get("beam")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|b| *b > 0),
            // Cockroach rejects the same range (0..=100) instead of clamping.
            rerank_multiplier: get("rerank_multiplier")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|m| *m <= 100),
        }
    }
}

use std::collections::{HashMap, HashSet};

use expression::Value;

use crate::engine::pg_compat::materialization;
use crate::Engine;

/// The candidate phase of a KNN scan: probe the IVF/HNSW indexes and return
/// the row ids to score exactly.
///
/// C++: the per-segment search inside `PhysicalKnnScan` that feeds `MergeKnn`
/// (`src/executor/operator/physical_scan/physical_knn_scan_impl.cpp`).
pub(crate) struct KnnCandidateScan<'a> {
    pub table: &'a str,
    /// The catalog index id in use. The memory and chunk registries are keyed
    /// by it, not by the column: a column may carry several indexes.
    pub index_id: Option<u64>,
    pub query: &'a [f32],
    pub rows: &'a [(usize, Vec<Value>)],
    /// The live row ids, when the caller has them: the coverage check needs the
    /// row set, not the rows, so an indexed query never decodes the table.
    pub live_rows: Option<&'a [usize]>,
    /// How many live rows the table has, when that is known without counting
    /// them. The query path passes the published counter, so an indexed query
    /// can prove the graph covers the table without decoding it.
    pub live_count: Option<usize>,
    pub topn: usize,
    pub metric: &'a str,
    pub options: &'a KnnScanOptions,
    /// The rows the statement's predicates admit, when they could be evaluated
    /// column-at-a-time. `None` means "no push-down": either the query has no
    /// filter, or its shape is not columnar-evaluable, and then a filtered
    /// query must not use the index at all (its candidates could all be
    /// rejected, leaving a short top-k).
    pub allowed: Option<&'a common::RowMask>,
    /// The search width the recall monitor wants (§11.3 item 4). `None` keeps
    /// the index's own `base_beam`.
    pub beam: Option<usize>,
    /// True when the column's element type is `f32` (`FLOAT`), so `encode=plain`
    /// HNSW distances are exact and do not need a wider `topn * 4` rerank pool.
    pub elem_is_f32: bool,
}

/// What the index probe answers with.
///
/// C++: the per-segment state `PhysicalKnnScan` keeps between `PlanWithIndex`
/// and `MergeKnn`. The reference never has to say "scan the whole table":
/// every segment either answers or is skipped, and a row no segment holds is
/// scored by the block scan. This type is that contract - the candidates plus
/// the live rows no segment covers (`docs/SPANN_DESIGN.md` §9.7).
pub(crate) struct KnnProbe {
    /// Rows the index says can win; the caller scores them exactly.
    pub candidates: HashSet<usize>,
    /// Live rows the index does not hold. They are scored exactly as well, so a
    /// partly covered table costs its uncovered rows instead of a decode of
    /// every row - and they may still be in the append buffer, so the caller
    /// reads them by id (block *and* buffer), not through a block pass.
    pub uncovered: Vec<usize>,
    /// Pre-scored `(row_id, sim, dist)` hits when an `encode=plain` HNSW
    /// already computed exact `f32` distances and no rows are uncovered.
    pub scored: Option<Vec<(usize, f64, f64)>>,
}

impl KnnProbe {
    /// Candidates and uncovered rows in one set: every row the exact rescoring
    /// has to look at.
    pub(crate) fn into_rows(mut self) -> crate::Result<HashSet<usize>> {
        materialization::reserve_elements::<usize>(self.uncovered.len())?;
        self.candidates.extend(self.uncovered);
        Ok(self.candidates)
    }
}

/// The index's answer, or `None` when it has nothing to say.
///
/// `None` sends the statement to the exact scan. An index that names no row at
/// all - a segment whose publication is in flight, a graph whose build holds the
/// lock, a probe that landed between two dumps - must not be read as "the table
/// has no matches". A search that answers nothing for a table that has rows is
/// the one failure a caller cannot notice or repair, so the empty answer is
/// handed back as "the index cannot help" and the rows are scored directly.
fn answered(candidates: HashSet<usize>, uncovered: Vec<usize>) -> Option<KnnProbe> {
    answered_scored(candidates, uncovered, None)
}

fn answered_scored(
    candidates: HashSet<usize>,
    uncovered: Vec<usize>,
    scored: Option<Vec<(usize, f64, f64)>>,
) -> Option<KnnProbe> {
    if candidates.is_empty() && uncovered.is_empty() && scored.as_ref().is_none_or(Vec::is_empty) {
        return None;
    }
    Some(KnnProbe {
        candidates,
        uncovered,
        scored,
    })
}

/// Whether the index covers every live row.
///
/// The HNSW path asks this as a *count*: labels are disjoint across segments
/// and each names one row, so "as many labels as live rows" is the same
/// statement as "every live row is labelled", at no set cost. Building a
/// 20k-entry set per query was 240-360 us of the ~600 us an indexed query
/// spent on the server. The IVF path knows its offsets only as a set, so it
/// keeps the identity test.
fn all_covered(q: &KnnCandidateScan<'_>, labelled: usize) -> bool {
    if let Some(live) = q.live_rows {
        return labelled == live.len();
    }
    if let Some(count) = q.live_count {
        return labelled == count;
    }
    labelled == q.rows.len()
}

/// [`all_covered`] over an explicit offset set (the IVF probe's form).
fn covers_set(q: &KnnCandidateScan<'_>, covered: &HashSet<usize>) -> bool {
    if let Some(live) = q.live_rows {
        return live.iter().all(|seq| covered.contains(seq));
    }
    // Counting only: the caller's `rows` are still empty at this point (an
    // indexed query decodes its candidates afterwards), so comparing against
    // `q.rows` said "covered" for every table - an incomplete probe answered a
    // short top-k instead of falling back to the exact scan.
    if let Some(count) = q.live_count {
        return covered.len() >= count;
    }
    q.rows.iter().all(|(seq, _)| covered.contains(seq))
}

enum KnnProbeOutcome {
    NotHandled,
    /// The branch answered the probe; the inner value is `None` when the
    /// branch's answer was "fall back to the exact scan".
    Answered(Option<KnnProbe>),
}

use KnnProbeOutcome::{Answered, NotHandled};

struct HnswProbeSnapshot {
    segments: Vec<std::sync::Arc<crate::blocks::LoadedVectorIndex>>,
    trust_label_count: bool,
    mems: Vec<std::sync::Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>>,
}

impl Engine {
    /// The beam a statement runs with when it does not name one (M4's pacer in its
    /// static form): a fraction of the tree's leaves, clamped.
    ///
    /// Measured on 1536d clustered data: 1452 leaves holds recall 1.000 at a width
    /// of 32, and 2856 leaves needs 64 - `leaves / 45` reproduces both. The cap
    /// stops a large index from turning one query into a scan of a sizeable slice of
    /// the table, and a statement's own beam always wins.
    fn search_width(explicit: Option<usize>, partitions: usize) -> usize {
        /// Past this the query is better served by a wider rerank pool than by more
        /// partitions.
        const MAX_SEARCH_BEAM: usize = 256;
        if let Some(beam) = explicit {
            return beam.max(1);
        }
        let leaves = (partitions / 2).max(1);
        (leaves / 45).clamp(crate::spann_mem::DEFAULT_SEARCH_BEAM, MAX_SEARCH_BEAM)
    }

    /// Whether exact-scanning the admitted rows is cheaper than probing the
    /// masked tree and rescoring its candidates.
    ///
    /// Exact: `admitted × 4·dim` bytes of raw vectors.
    /// Tree:  `live × (20 + ceil(dim/8))` bytes of slot pages plus
    ///        `budget × 4·dim` of exact rerank vectors.
    ///
    /// At 1536d this is ≈3.5% selectivity, at 128d ≈7%, and at 4d almost any
    /// admitted subset: the old fixed `4096`/`1/32` thresholds ignored both
    /// dimension and how much vector I/O each path reads.
    pub(crate) fn exact_admitted_cheaper(
        admitted: usize,
        live: Option<usize>,
        budget: usize,
        dim: usize,
    ) -> bool {
        if admitted == 0 {
            return false;
        }
        let Some(total) = live.filter(|total| *total > 0) else {
            return admitted <= 4096;
        };
        if admitted >= total {
            return false;
        }
        let vector_bytes = dim.max(1) as f64 * 4.0;
        let slot_bytes = 20.0 + dim.div_ceil(8) as f64;
        let exact = admitted as f64 * vector_bytes;
        let tree = total as f64 * slot_bytes + budget.max(1) as f64 * vector_bytes;
        exact <= tree
    }

    /// The live rows `covered` does not name.
    ///
    /// The ids come from the block versions - the same walk `count(*)` does -
    /// and never from a decode, so a partly covered index costs a version pass
    /// where it used to cost the whole table.
    fn uncovered_rows(
        &self,
        q: &KnnCandidateScan<'_>,
        covered: &HashSet<usize>,
    ) -> Option<Vec<usize>> {
        let allowed = |seq: usize| q.allowed.is_none_or(|mask| mask.contains(seq as u64));
        let mut out = Vec::new();
        let mut push = |seq: usize| -> Option<()> {
            if !covered.contains(&seq) && allowed(seq) {
                materialization::reserve_elements::<usize>(1).ok()?;
                out.push(seq);
            }
            Some(())
        };
        if let Some(live) = q.live_rows {
            for &seq in live {
                push(seq)?;
            }
        } else {
            let live = self.live_row_ids(q.table);
            materialization::check_active().ok()?;
            for seq in live {
                push(seq)?;
            }
            out.sort_unstable();
        }
        Some(out)
    }

    /// The candidate budget for one probe: `topn * 4` (at least 64), widened by
    /// the filter's selectivity (`§12.5` step 5).
    ///
    /// The reference does not widen and simply returns a short top-k under a
    /// 1%-selective filter; a `k`-sized candidate list cannot fill `k` results
    /// after the mask rejects most of its entries, so the list is grown by the
    /// inverse selectivity, bounded by the table.
    fn candidate_budget(&self, q: &KnnCandidateScan<'_>) -> usize {
        let base = (q.topn * 4).max(64);
        let Some(allowed) = q.allowed else {
            return base;
        };
        // `RowMask::len()` is the admitted count, and `None` for "everything"
        // (no universe to subtract from), which has no selectivity to widen by.
        let Some(admitted) = allowed.len() else {
            return base;
        };
        let len = q
            .live_count
            .or_else(|| q.live_rows.map(<[usize]>::len))
            .unwrap_or(0)
            .max(admitted as usize)
            .max(1);
        let selectivity = (admitted as f64 / len as f64).max(1e-3);
        let widened = ((base as f64) / selectivity).ceil() as usize;
        // A candidate list longer than the table is pure work: no index can
        // return more rows than it holds.
        let cap = q
            .live_count
            .or_else(|| q.live_rows.map(<[usize]>::len))
            .unwrap_or(usize::MAX);
        widened.min(cap).max(base)
    }

    pub(crate) async fn knn_candidates(&self, q: &KnnCandidateScan<'_>) -> Option<KnnProbe> {
        let tkey = self.table_key(q.table);
        // An empty mask admits no row, so answer directly rather than returning
        // None and falling back to the exact scan. Do this before index lookup
        // or lazy load so every index type behaves the same.
        if q.allowed.is_some_and(|mask| mask.is_empty()) {
            return Some(KnnProbe {
                candidates: HashSet::new(),
                uncovered: Vec::new(),
                scored: None,
            });
        }
        let index_id = q.index_id?;
        match self.knn_probe_spann(q, index_id, &tkey).await {
            Answered(probe) => return probe,
            NotHandled => {}
        }
        match self.knn_probe_ivf(q, index_id, &tkey).await {
            Answered(probe) => return probe,
            NotHandled => {}
        }
        match self.knn_probe_hnsw(q, index_id, &tkey) {
            Answered(probe) => probe,
            NotHandled => None,
        }
    }

    /// SPANN: one tree per index id, held in memory (`TableEntry::spann`). The
    /// tree speaks row ids, and the caller re-scores every candidate exactly,
    /// so the only failure mode is *coverage*: rows written after the tree was
    /// built are not in it and the exact scan has to run for those rows alone.
    async fn knn_probe_spann(
        &self,
        q: &KnnCandidateScan<'_>,
        index_id: u64,
        tkey: &str,
    ) -> KnnProbeOutcome {
        let mut spann = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(tkey)
                .and_then(|e| e.spann.get(&index_id).cloned())
        };
        if spann.is_none() {
            // After a restart the tree only exists in its chunk, and this is
            // the first place that knows somebody wants it.
            spann = self.spann_lazy_load(q.table, index_id).await;
        }
        let Some(index) = spann else {
            return NotHandled;
        };
        if index.dim() != q.query.len() {
            return Answered(None);
        }
        let width = Self::search_width(
            q.beam.or(q.options.nprobe.filter(|n| *n > 0)),
            index.shape().0,
        );
        let multiplier = q
            .options
            .rerank_multiplier
            .unwrap_or(crate::spann_mem::DEFAULT_RERANK_MULTIPLIER);
        let budget = crate::spann_mem::candidate_budget(q.topn, width, multiplier);
        let tail = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(tkey)
                .and_then(|e| e.spann_mem.get(&index_id))
                .cloned()
        };
        let mem_len = tail.as_ref().map(|t| t.len()).unwrap_or(0);
        let members = index.len().saturating_add(mem_len);
        let live = q.live_count.or_else(|| q.live_rows.map(<[usize]>::len));
        let (width, budget) = Self::knn_spann_widen(width, budget, index.shape().0, live, members);
        if materialization::reserve_elements::<(u64, f32)>(budget.saturating_mul(2)).is_err()
            || materialization::reserve_elements::<usize>(budget.saturating_mul(3)).is_err()
        {
            return Answered(None);
        }
        let dim = q.query.len();
        let allowed_explicit = q.allowed.and_then(|allowed| {
            let admitted = usize::try_from(allowed.len()?).ok()?;
            (admitted > 0 && allowed.rows().is_some()).then_some((allowed, admitted))
        });
        // Cost model: scoring the admitted rows reads one `dim × 4` vector each;
        // walking the masked tree reads about one slot record per live row plus
        // the vectors of the rows it hands to rerank.
        let exact_admitted = allowed_explicit
            .is_some_and(|(_, admitted)| Self::exact_admitted_cheaper(admitted, live, budget, dim));
        if exact_admitted {
            let Some(allowed) = q.allowed else {
                return Answered(None);
            };
            if materialization::reserve_elements::<usize>(budget.saturating_mul(3)).is_err() {
                return Answered(None);
            }
            let admitted_rows: Vec<usize> = allowed.iter().map(|id| id as usize).collect();
            self.spann_stats(index_id)
                .record(admitted_rows.len(), width, budget);
            self.spann_stats(index_id)
                .record_rerank(admitted_rows.len());
            return Answered(answered(HashSet::new(), admitted_rows));
        }
        let wanted = q.topn.max(1);
        let mut tail_answered: HashSet<usize> = HashSet::new();
        let entries = self
            .knn_spann_entries(
                q,
                index.as_ref(),
                tail.as_ref(),
                &mut tail_answered,
                width,
                budget,
                wanted,
            )
            .await;
        if materialization::reserve_elements::<(u64, f32, f32)>(entries.len()).is_err() {
            return Answered(None);
        }
        // Dynamic rescoring: U_k is the topn-th smallest upper bound; rows whose
        // lower bound is above U_k cannot enter the exact top-k.
        let (selected, _eligible) = if entries.is_empty() {
            (Vec::new(), 0)
        } else {
            index::spann::search::choose_rescore(&entries, wanted, budget)
        };
        // §16.4 telemetry: entries scanned and the subset actually rescored.
        self.spann_stats(index_id)
            .record(entries.len(), width, budget);
        self.spann_stats(index_id).record_rerank(selected.len());
        let handled: HashSet<usize> = entries.iter().map(|(id, _, _)| *id as usize).collect();
        let candidates: HashSet<usize> = selected.into_iter().map(|id| id as usize).collect();
        let Some(uncovered) = self.knn_spann_uncovered(
            q,
            index.as_ref(),
            tail.as_ref(),
            &tail_answered,
            &handled,
            &candidates,
            members,
        ) else {
            return Answered(None);
        };
        Answered(answered(candidates, uncovered))
    }

    fn knn_spann_widen(
        width: usize,
        budget: usize,
        leaves: usize,
        live: Option<usize>,
        members: usize,
    ) -> (usize, usize) {
        let Some(live) = live else {
            return (width, budget);
        };
        if live == 0 || members <= live {
            return (width, budget);
        }
        // The members are **slots** and a candidate that lands on a tombstone
        // decodes to nothing at rerank time, so both the beam and the pool are
        // widened by the share of members that is still live.
        let widen = |value: usize, ceiling: usize| {
            let scaled = ((value as u128) * (members as u128)).div_ceil(live as u128);
            (scaled as usize).clamp(value, ceiling.max(value))
        };
        (
            widen(width, leaves),
            widen(
                budget,
                crate::spann_mem::MAX_RERANK_CANDIDATES.saturating_mul(4),
            ),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn knn_spann_entries(
        &self,
        q: &KnnCandidateScan<'_>,
        index: &crate::spann_mem::SpannHandle,
        tail: Option<&std::sync::Arc<crate::spann_mem::SpannTail>>,
        tail_answered: &mut HashSet<usize>,
        width: usize,
        budget: usize,
        wanted: usize,
    ) -> Vec<(u64, f32, f32)> {
        let index_entries: Vec<(u64, f32, f32)> = match q.allowed {
            Some(allowed) => {
                let mut found = index
                    .search_filtered_intervals(q.query, budget, wanted, Some(width), allowed)
                    .await;
                if found.len() < wanted {
                    // The beam did not reach enough admitted rows. When a full
                    // masked tree walk is the cheaper fallback (the
                    // exact-admitted path above was already rejected), walk
                    // every leaf that holds an admitted row.
                    found = index
                        .search_admitted_exact_intervals(q.query, budget, allowed)
                        .await;
                }
                found
            }
            None => index.search_intervals(q.query, budget, Some(width)).await,
        };
        let mut entries = index_entries;
        if let Some(tail) = tail {
            let tail_entries = match q.allowed {
                Some(allowed) => tail.search_filtered_intervals(q.query, budget, None, allowed),
                None => tail.search_intervals(q.query, budget, None),
            };
            for (id, _, _) in &tail_entries {
                tail_answered.insert(*id as usize);
            }
            entries = index::spann::search::merge_intervals(
                vec![entries, tail_entries],
                crate::spann_mem::MAX_INTERVAL_ENTRIES,
            );
        }
        entries
    }

    #[allow(clippy::too_many_arguments)]
    fn knn_spann_uncovered(
        &self,
        q: &KnnCandidateScan<'_>,
        index: &crate::spann_mem::SpannHandle,
        tail: Option<&std::sync::Arc<crate::spann_mem::SpannTail>>,
        tail_answered: &HashSet<usize>,
        handled: &HashSet<usize>,
        candidates: &HashSet<usize>,
        members: usize,
    ) -> Option<Vec<usize>> {
        let mut uncovered: Vec<usize> = Vec::new();
        let mut uncovered_seen: HashSet<usize> = HashSet::new();
        Self::knn_spann_tail_uncovered(
            q,
            tail,
            tail_answered,
            candidates,
            &mut uncovered,
            &mut uncovered_seen,
        )?;
        let segments = match index {
            crate::spann_mem::SpannHandle::File(_) => self.spann_probe_segment_extents(q.table),
            crate::spann_mem::SpannHandle::Memory(_) => Vec::new(),
        };
        let ranges = match index.uncovered_ranges(&segments) {
            Some(ranges) if !segments.is_empty() => Some(ranges),
            _ => None,
        };
        match ranges {
            Some(ranges) => {
                self.knn_spann_range_uncovered(
                    q,
                    &ranges,
                    handled,
                    candidates,
                    &mut uncovered,
                    &mut uncovered_seen,
                )?;
            }
            // A heap tree was built over every live row at build time: the only
            // rows it cannot answer are the tail's (already added above).
            None if matches!(index, crate::spann_mem::SpannHandle::Memory(_)) => {}
            None => {
                let tree_uncovered =
                    self.knn_spann_tree_uncovered(q, index, tail_answered, members)?;
                for id in tree_uncovered {
                    if uncovered_seen.insert(id) {
                        uncovered.push(id);
                    }
                }
            }
        }
        Some(uncovered)
    }

    fn knn_spann_tail_uncovered(
        q: &KnnCandidateScan<'_>,
        tail: Option<&std::sync::Arc<crate::spann_mem::SpannTail>>,
        tail_answered: &HashSet<usize>,
        candidates: &HashSet<usize>,
        uncovered: &mut Vec<usize>,
        uncovered_seen: &mut HashSet<usize>,
    ) -> Option<()> {
        let Some(tail) = tail else {
            return Some(());
        };
        for id in tail.row_ids() {
            let id = id as usize;
            let admitted = q.allowed.is_none_or(|allowed| allowed.contains(id as u64));
            if admitted
                && !tail_answered.contains(&id)
                && !candidates.contains(&id)
                && uncovered_seen.insert(id)
            {
                materialization::reserve_elements::<usize>(1).ok()?;
                uncovered.push(id);
            }
        }
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn knn_spann_range_uncovered(
        &self,
        q: &KnnCandidateScan<'_>,
        ranges: &[(u64, u64)],
        handled: &HashSet<usize>,
        candidates: &HashSet<usize>,
        uncovered: &mut Vec<usize>,
        uncovered_seen: &mut HashSet<usize>,
    ) -> Option<()> {
        if ranges.is_empty() {
            return Some(());
        }
        materialization::reserve_elements::<usize>(ranges.len().saturating_mul(64)).ok()?;
        for id in self.live_row_ids_in_ranges(q.table, ranges) {
            let admitted = q.allowed.is_none_or(|allowed| allowed.contains(id as u64));
            if admitted
                && !handled.contains(&id)
                && !candidates.contains(&id)
                && uncovered_seen.insert(id)
            {
                materialization::reserve_elements::<usize>(1).ok()?;
                uncovered.push(id);
            }
        }
        Some(())
    }

    fn knn_spann_tree_uncovered(
        &self,
        q: &KnnCandidateScan<'_>,
        index: &crate::spann_mem::SpannHandle,
        tail_answered: &HashSet<usize>,
        members: usize,
    ) -> Option<Vec<usize>> {
        materialization::reserve_elements::<usize>(members.saturating_mul(2)).ok()?;
        let mut covered: HashSet<usize> =
            index.row_ids().into_iter().map(|id| id as usize).collect();
        covered.extend(tail_answered.iter().copied());
        self.uncovered_rows(q, &covered)
    }

    async fn knn_probe_ivf(
        &self,
        q: &KnnCandidateScan<'_>,
        index_id: u64,
        tkey: &str,
    ) -> KnnProbeOutcome {
        let mut ivf = self.knn_ivf_snapshot(tkey, index_id);
        if materialization::check_active().is_err() {
            return Answered(None);
        }
        if ivf.as_ref().is_none_or(|(segs, _)| segs.is_empty()) {
            match self.knn_reload_vector_index(q.table, index_id, tkey).await {
                Err(()) => return Answered(None),
                Ok(true) => {
                    ivf = self.knn_ivf_snapshot(tkey, index_id);
                    if materialization::check_active().is_err() {
                        return Answered(None);
                    }
                }
                Ok(false) => {}
            }
        }
        let Some((segments, mem)) = ivf else {
            return NotHandled;
        };
        Answered(self.knn_ivf_answer(q, &segments, mem))
    }

    fn knn_ivf_snapshot(
        &self,
        tkey: &str,
        index_id: u64,
    ) -> Option<(Vec<std::sync::Arc<index::ivf::IvfSegment>>, Vec<u64>)> {
        let tables = self.tables.lock().unwrap();
        let entry = tables.get(tkey)?;
        let segments = entry
            .ivf
            .get(&index_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mem = entry
            .ivf_mem
            .get(&index_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if segments.is_empty() && mem.is_empty() {
            return None;
        }
        materialization::reserve_elements::<std::sync::Arc<index::ivf::IvfSegment>>(segments.len())
            .ok()?;
        materialization::reserve_elements::<u64>(mem.len()).ok()?;
        // The tail only provides candidate identities. Exact rescoring reads
        // their vectors by id after the probe.
        let mem: Vec<u64> = mem.iter().map(|(seq, _)| *seq).collect();
        Some((segments.to_vec(), mem))
    }

    /// Returns `Ok(true)` when an IVF index was reloaded (so the snapshot must
    /// be retaken); `Err(())` aborts the probe on an inactive materialization.
    async fn knn_reload_vector_index(
        &self,
        table: &str,
        index_id: u64,
        tkey: &str,
    ) -> std::result::Result<bool, ()> {
        let has_loaded_hnsw = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(tkey)
                .and_then(|e| e.vector.get(&index_id))
                .is_some_and(|v| !v.is_empty())
        };
        if has_loaded_hnsw {
            return Ok(false);
        }
        let Ok(indexes) = self.storage.catalog.indexes_of_table(table) else {
            return Ok(false);
        };
        let Some(im) = indexes.into_iter().find(|im| im.id == index_id) else {
            return Ok(false);
        };
        if !(im.index_type.eq_ignore_ascii_case("IVF")
            || im.index_type.eq_ignore_ascii_case("HNSW"))
        {
            return Ok(false);
        }
        let reload_ivf = im.index_type.eq_ignore_ascii_case("IVF");
        if let Some(engine) = self.engine_handle() {
            crate::scheduler::scheduler()
                .spawn_blocking(move || engine.reload_vector_index_for(&im))
                .await;
        } else {
            self.reload_vector_index_for(&im);
        }
        materialization::check_active().map_err(|_| ())?;
        Ok(reload_ivf)
    }

    fn knn_ivf_answer(
        &self,
        q: &KnnCandidateScan<'_>,
        segments: &[std::sync::Arc<index::ivf::IvfSegment>],
        mem: Vec<u64>,
    ) -> Option<KnnProbe> {
        let nprobe = q.options.nprobe.unwrap_or(1);
        let budget = self.candidate_budget(q);
        materialization::reserve_elements::<usize>(mem.len().saturating_mul(2)).ok()?;
        let mut covered: HashSet<usize> = Default::default();
        let mut candidates: HashSet<usize> = Default::default();
        // The memory segment: q.rows written since the last mirror dump.
        let allowed = |seq: u64| q.allowed.is_none_or(|mask| mask.contains(seq));
        for seq in mem {
            covered.insert(seq as usize);
            if allowed(seq) {
                candidates.insert(seq as usize);
            }
        }
        for seg in segments {
            let rows = seg.row_count();
            materialization::reserve_elements::<(usize, u32, f32)>(rows).ok()?;
            materialization::reserve_elements::<usize>(budget.min(rows)).ok()?;
            for offset in seg.offsets() {
                covered.insert(offset as usize);
            }
            // The mask goes **into** the part scan (`IVF_Filter` in
            // `ivf_index_search.cppm`): filtering the truncated list here
            // instead left `topn * 4` slots filled with deleted rows.
            for offset in seg.candidates_filtered(q.query, budget, nprobe, q.metric, q.allowed) {
                candidates.insert(offset as usize);
            }
        }
        // Rows written after the mirror are not covered; only those are read by
        // the exact scan, not the table.
        if covers_set(q, &covered) {
            return answered(candidates, Vec::new());
        }
        let uncovered = self.uncovered_rows(q, &covered)?;
        answered(candidates, uncovered)
    }

    fn knn_probe_hnsw(
        &self,
        q: &KnnCandidateScan<'_>,
        index_id: u64,
        tkey: &str,
    ) -> KnnProbeOutcome {
        let Some(snapshot) = self.knn_hnsw_snapshot(tkey, index_id) else {
            return Answered(None);
        };
        let HnswProbeSnapshot {
            segments,
            trust_label_count,
            mems,
        } = snapshot;
        // No graph at all: this column is answered by the exact scan.
        if segments.is_empty() && mems.is_empty() {
            return Answered(None);
        }
        let search_option = index::hnsw_handler::KnnSearchOption { ef: q.options.ef };
        let query_metric = index::vector::Metric::parse(q.metric);
        // `encode=plain` HNSW already computes exact `f32` distances inside the
        // graph, so it does not need a `topn * 4` rerank pool.
        let mut can_prescore = Self::hnsw_can_prescore(q, &segments, &mems, query_metric);
        let k = if can_prescore {
            q.topn.max(1)
        } else {
            self.candidate_budget(q)
        };
        // Fast path for a single sealed plain segment with no in-memory tail:
        // skip `MergeKnn` and intermediate `hits` allocation.
        if segments.len() == 1 && mems.is_empty() && can_prescore {
            return self.knn_probe_hnsw_single(q, &segments[0], query_metric, k, trust_label_count);
        }
        if materialization::reserve_elements::<(usize, f64, f64)>(k.saturating_mul(2)).is_err() {
            return Answered(None);
        }
        let mut merge = index::merge_knn::MergeKnn::new(1, k, index::merge_knn::Compare::Max, None);
        merge.begin();
        let Some(seg_labelled) =
            Self::knn_hnsw_merge_segments(q, &segments, search_option, &mut merge, k)
        else {
            return Answered(None);
        };
        let Some(mem_labelled) =
            Self::knn_hnsw_merge_mems(q, &mems, &mut merge, k, query_metric, &mut can_prescore)
        else {
            return Answered(None);
        };
        let labelled = seg_labelled + mem_labelled;
        merge.end();
        let candidates: HashSet<usize> = merge
            .hits_by_idx(0)
            .iter()
            .map(|&(_, r)| r as usize)
            .collect();
        if trust_label_count && all_covered(q, labelled) {
            let scored =
                can_prescore.then(|| plain_scored_hits(merge.hits_by_idx(0), query_metric));
            return Answered(answered_scored(candidates, Vec::new(), scored));
        }
        // The counts disagree, so which rows are missing has to be answered with
        // the labels themselves.
        let Some(covered) = self.knn_hnsw_covered(&segments, &mems, labelled) else {
            return Answered(None);
        };
        let Some(uncovered) = self.uncovered_rows(q, &covered) else {
            return Answered(None);
        };
        Answered(answered(candidates, uncovered))
    }

    fn hnsw_can_prescore(
        q: &KnnCandidateScan<'_>,
        segments: &[std::sync::Arc<crate::blocks::LoadedVectorIndex>],
        mems: &[std::sync::Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>],
        query_metric: index::vector::Metric,
    ) -> bool {
        let mut can_prescore = q.elem_is_f32
            && segments.iter().all(|seg| {
                let idx = seg.index.index();
                idx.encoding() == index::vector::HnswEncoding::Plain && idx.metric() == query_metric
            });
        for mem in mems {
            if let Ok(mem) = mem.try_lock() {
                let idx = mem.index();
                can_prescore &= idx.encoding() == index::vector::HnswEncoding::Plain
                    && idx.metric() == query_metric;
            }
        }
        can_prescore
    }

    fn knn_hnsw_snapshot(&self, tkey: &str, index_id: u64) -> Option<HnswProbeSnapshot> {
        let tables = self.tables.lock().unwrap();
        let entry = tables.get(tkey)?;
        let segments = entry.vector.get(&index_id).cloned().unwrap_or_default();
        let trust_label_count = !entry.invalid_hnsw_coverage.contains(&index_id);
        let mems = entry
            .hnsw_mem
            .iter()
            .filter(|((id, _), _)| *id == index_id)
            .map(|(_, m)| std::sync::Arc::clone(m))
            .collect();
        Some(HnswProbeSnapshot {
            segments,
            trust_label_count,
            mems,
        })
    }

    fn knn_probe_hnsw_single(
        &self,
        q: &KnnCandidateScan<'_>,
        seg: &crate::blocks::LoadedVectorIndex,
        query_metric: index::vector::Metric,
        k: usize,
        trust_label_count: bool,
    ) -> KnnProbeOutcome {
        if seg.index.dims() != q.query.len() {
            return Answered(None);
        }
        let labelled = seg.labels.len();
        let seg_k = k.min(seg.labels.len().max(1));
        let search_option = index::hnsw_handler::KnnSearchOption { ef: q.options.ef };
        if materialization::reserve(
            seg.index
                .index()
                .search_workspace_bytes(seg_k, q.options.ef),
        )
        .is_err()
            || materialization::reserve_elements::<(usize, f64, f64)>(seg_k.saturating_mul(2))
                .is_err()
        {
            return Answered(None);
        }
        let raw: Vec<(usize, f32)> = match q.allowed {
            Some(allowed) => {
                seg.index
                    .search_index_filtered(q.query, seg_k, search_option, &|node| {
                        seg.labels
                            .get(node)
                            .is_some_and(|label| allowed.contains(u64::from(*label)))
                    })
            }
            None => seg.index.search_index(q.query, seg_k, search_option),
        };
        let candidates: HashSet<usize> = raw
            .iter()
            .map(|&(node, _)| seg.labels[node] as usize)
            .collect();
        if trust_label_count && all_covered(q, labelled) {
            let scored: Vec<(usize, f64, f64)> = raw
                .iter()
                .map(|&(node, d)| {
                    let (sim, dist) = metric_scores(d, query_metric);
                    (seg.labels[node] as usize, sim, dist)
                })
                .collect();
            return Answered(answered_scored(candidates, Vec::new(), Some(scored)));
        }
        if materialization::reserve_elements::<usize>(labelled).is_err() {
            return Answered(None);
        }
        let mut covered: HashSet<usize> = HashSet::with_capacity(labelled);
        covered.extend(seg.labels.iter().map(|label| *label as usize));
        let Some(uncovered) = self.uncovered_rows(q, &covered) else {
            return Answered(None);
        };
        Answered(answered(candidates, uncovered))
    }

    fn knn_hnsw_merge_segments(
        q: &KnnCandidateScan<'_>,
        segments: &[std::sync::Arc<crate::blocks::LoadedVectorIndex>],
        search_option: index::hnsw_handler::KnnSearchOption,
        merge: &mut index::merge_knn::MergeKnn,
        k: usize,
    ) -> Option<usize> {
        let mut labelled = 0usize;
        for seg in segments {
            if seg.index.dims() != q.query.len() {
                return None;
            }
            labelled += seg.labels.len();
            let seg_k = k.min(seg.labels.len().max(1));
            materialization::reserve(
                seg.index
                    .index()
                    .search_workspace_bytes(seg_k, q.options.ef),
            )
            .ok()?;
            materialization::reserve_elements::<(usize, f32)>(seg_k.saturating_mul(2)).ok()?;
            // The filter is pushed into the traversal (`hnsw_alg.cppm:133-148`):
            // a vertex the mask rejects is still walked through and only kept
            // out of the result heap, so the graph stays connected.
            let raw: Vec<(usize, f32)> = match q.allowed {
                Some(allowed) => {
                    seg.index
                        .search_index_filtered(q.query, seg_k, search_option, &|node| {
                            seg.labels
                                .get(node)
                                .is_some_and(|label| allowed.contains(u64::from(*label)))
                        })
                }
                None => seg.index.search_index(q.query, seg_k, search_option),
            };
            let hits: Vec<(f32, u64)> = raw
                .into_iter()
                .map(|(node, dist)| (dist, seg.labels[node] as u64))
                .collect();
            merge.search(0, &hits);
        }
        Some(labelled)
    }

    fn knn_hnsw_merge_mems(
        q: &KnnCandidateScan<'_>,
        mems: &[std::sync::Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>],
        merge: &mut index::merge_knn::MergeKnn,
        k: usize,
        query_metric: index::vector::Metric,
        can_prescore: &mut bool,
    ) -> Option<usize> {
        let mut labelled = 0usize;
        for mem in mems {
            // `try_lock`: the query path is synchronous. A graph the build is
            // filling is skipped, which is what an empty one would report.
            let Ok(mem) = mem.try_lock() else {
                continue;
            };
            if mem.dims != q.query.len() {
                return None;
            }
            let idx = mem.index();
            *can_prescore &= idx.encoding() == index::vector::HnswEncoding::Plain
                && idx.metric() == query_metric;
            // Coverage is what the segment *holds*, not what it returned.
            labelled += mem.rows().len();
            materialization::reserve(idx.search_workspace_bytes(k, q.options.ef)).ok()?;
            materialization::reserve_elements::<(usize, f32)>(k.min(mem.rows().len())).ok()?;
            let hits = match q.allowed {
                Some(allowed) => mem.search_filtered_with_ef(q.query, k, q.options.ef, &|row| {
                    allowed.contains(row)
                }),
                None => mem.search_with_ef(q.query, k, q.options.ef),
            };
            for (row, dist) in hits {
                merge.add_result(0, dist, row);
            }
        }
        Some(labelled)
    }

    fn knn_hnsw_covered(
        &self,
        segments: &[std::sync::Arc<crate::blocks::LoadedVectorIndex>],
        mems: &[std::sync::Arc<tokio::sync::Mutex<crate::hnsw_mem::HnswIndexInMem>>],
        labelled: usize,
    ) -> Option<HashSet<usize>> {
        materialization::reserve_elements::<usize>(labelled).ok()?;
        let mut covered: HashSet<usize> = HashSet::with_capacity(labelled);
        for seg in segments {
            covered.extend(seg.labels.iter().map(|label| *label as usize));
        }
        for mem in mems {
            if let Ok(mem) = mem.try_lock() {
                covered.extend(mem.rows().iter().map(|row| *row as usize));
            }
        }
        Some(covered)
    }
}

fn metric_scores(distance: f32, metric: index::vector::Metric) -> (f64, f64) {
    let df = f64::from(distance);
    match metric {
        index::vector::Metric::Ip => (-df, df),
        index::vector::Metric::Cos => {
            let c = -df;
            (c, 1.0 - c)
        }
        index::vector::Metric::L2 => (1.0 / (1.0 + df), df),
    }
}

fn plain_scored_hits(hits: &[(f32, u64)], metric: index::vector::Metric) -> Vec<(usize, f64, f64)> {
    hits.iter()
        .map(|&(d, row)| {
            let (sim, dist) = metric_scores(d, metric);
            (row as usize, sim, dist)
        })
        .collect()
}

/// The physical KNN scan: exact scoring and ranking of the scanned rows.
///
/// C++: `PhysicalKnnScan` (`src/executor/operator/physical_scan/physical_knn_scan.cppm`)
/// with `Execute` → `ExecuteInternalByColumnLogicalType` →
/// `ExecuteInternalByColumnDataTypeAndQueryDataType`
/// (`physical_knn_scan_impl.cpp`). The index probe is [`KnnCandidateScan`];
/// this type owns the reference's scoring/output phase.
pub(crate) struct PhysicalKnnScan<'a> {
    /// C++ `GetColumnID()`: the vector column's position in the row.
    pub column_index: usize,
    /// C++ `column_logical_type_`/`column_elem_type_`: the upper-case column
    /// declaration (e.g. `EMBEDDING(FLOAT,3)`).
    pub column_type: &'a str,
    /// `SEARCH MATCH SPARSE`.
    pub is_sparse: bool,
    /// `SEARCH MATCH TENSOR`.
    pub is_tensor: bool,
    /// A `bit` sparse column scores as an integer.
    pub is_bit_sparse: bool,
    /// C++ `real_knn_query_embedding_*`: the query as written.
    pub query_items: &'a [String],
    /// Numeric query vector when the request carried one. The dense path
    /// consumes this directly instead of re-parsing `query_items` strings.
    pub query_values: Option<&'a [f64]>,
    /// The query's declared element type (`MATCH TENSOR`'s second argument).
    pub query_elem_type: Option<&'a str>,
    pub topn: usize,
    /// `l2` | `cosine` | `ip` | `hamming`.
    pub metric: &'a str,
    pub threshold: Option<f64>,
    /// The decoded rows (`KnnScanSharedData`'s blocks).
    pub rows: &'a [(usize, Vec<Value>)],
    /// `PlanWithIndex()` result: rows the sealed index says can win.
    pub vector_candidates: Option<HashSet<usize>>,
}

/// C++ `KnnScanOperatorState`: the scored hits of one scan.
pub(crate) struct KnnScanOperatorState {
    /// `(row_id, similarity, distance)`.
    pub scored: Vec<(usize, f64, f64)>,
    /// Similarity metrics rank descending (`CompareMin`).
    pub use_sim: bool,
}

impl<'a> PhysicalKnnScan<'a> {
    /// The same scan over a different decoded row slice and candidate set.
    pub(crate) fn for_batch<'b>(
        &self,
        rows: &'b [(usize, Vec<Value>)],
        vector_candidates: Option<HashSet<usize>>,
    ) -> PhysicalKnnScan<'b>
    where
        'a: 'b,
    {
        PhysicalKnnScan {
            column_index: self.column_index,
            column_type: self.column_type,
            is_sparse: self.is_sparse,
            is_tensor: self.is_tensor,
            is_bit_sparse: self.is_bit_sparse,
            query_items: self.query_items,
            query_values: self.query_values,
            query_elem_type: self.query_elem_type,
            topn: self.topn,
            metric: self.metric,
            threshold: self.threshold,
            rows,
            vector_candidates,
        }
    }
}

impl PhysicalKnnScan<'_> {
    /// C++ `IsKnnMinHeap()`: cosine/inner product rank by similarity.
    pub(crate) fn is_knn_min_heap(&self) -> bool {
        matches!(self.metric, "cosine" | "ip")
    }

    fn use_sim(&self) -> bool {
        self.is_sparse || self.is_tensor || self.is_knn_min_heap()
    }

    fn dense_query(&self) -> Option<Vec<f64>> {
        // The dense query is independent of the scanned row. Decode it once
        // (numeric input directly, legacy string input by parsing) and expand
        // a packed bit query once, before walking the rows.
        if self.is_sparse || self.is_tensor {
            None
        } else {
            let bit_col = crate::is_bit_type(self.column_type);
            let mut qv: Vec<f64> = if let Some(values) = self.query_values {
                values.to_vec()
            } else {
                self.query_items
                    .iter()
                    .filter_map(|x| x.parse::<f64>().ok())
                    .collect()
            };
            if bit_col {
                let dim = crate::type_dim(self.column_type).unwrap_or(0);
                let multi = self.column_type.starts_with("MULTIVECTOR");
                if dim > 0 && !qv.len().is_multiple_of(dim) && (qv.len() * 8).is_multiple_of(dim) {
                    let mut bits = Vec::with_capacity(qv.len() * 8);
                    for b in &qv {
                        let byte = *b as u8;
                        for k in 0..8 {
                            bits.push(((byte >> k) & 1) as f64);
                        }
                    }
                    if !multi {
                        bits.truncate(dim);
                    }
                    qv = bits;
                } else {
                    qv = qv
                        .into_iter()
                        .map(|x| if x != 0.0 { 1.0 } else { 0.0 })
                        .collect();
                }
            }
            Some(qv)
        }
    }

    /// C++ `Execute()`: score every scanned row (or cache entry) and return
    /// the operator state, before sorting/thresholding.
    pub(crate) async fn execute(
        &self,
        // `+ Sync`: the execute future is awaited on a runtime worker and
        // boxed as `Send`, so every borrow it captures has to be `Sync`.
        keep: &(dyn Fn(&[Value]) -> bool + Sync),
        bmp_scores: &HashMap<usize, f64>,
        mv_scores: &HashMap<usize, f64>,
    ) -> crate::Result<KnnScanOperatorState> {
        let mut scored: Vec<(usize, f64, f64)> = Vec::new();
        materialization::reserve_elements::<(usize, f64, f64)>(self.rows.len())?;
        let dense_query = self.dense_query();
        for (seq, row) in self.rows {
            // The WHERE/filter predicates prune candidates before ranking.
            if !keep(row) {
                continue;
            }
            if let Some(cands) = &self.vector_candidates {
                if !cands.contains(seq) {
                    continue;
                }
            }
            // Sparse: score with the BMP block-max index (the reference's
            // `bmp_alg.cppm:SearchKnn`) instead of a per-row dot product.
            let bmp_dot = if self.is_sparse && !self.is_bit_sparse {
                bmp_scores.get(seq).copied()
            } else {
                None
            };
            if let Some(dot) = bmp_dot {
                scored.push((*seq, dot, -dot));
                continue;
            }
            let Some(cell) = row.get(self.column_index) else {
                continue;
            };
            // A stored embedding cell arrives as raw bytes now; sparse and
            // tensor cells remain text, and dense bytes are decoded straight
            // to elements below without a decimal round trip.
            let v = match cell {
                Value::Str(v) => v.as_str(),
                Value::Embedding { .. } if !self.is_tensor && !self.is_sparse => "",
                _ => continue,
            };
            if self.is_tensor {
                if let Some(score) = mv_scores.get(seq) {
                    scored.push((*seq, *score, -*score));
                    continue;
                }
                let qtext = format!("[{}]", self.query_items.join(","));
                let qtext = match crate::type_dim(self.column_type) {
                    Some(d) => crate::reshape_tensor(&qtext, d),
                    None => qtext,
                };
                let q = crate::parse_tensor_leaves(&qtext);
                // The column's declared element type and the query's declared
                // element type both drive the rounding precision.
                let col_elem = crate::tensor_elem_type(self.column_type);
                let qry_elem = match self.query_elem_type {
                    None => crate::ElemType::Float32,
                    Some(s) => crate::elem_type_named(s).ok_or_else(|| {
                        crate::Error::Invalid(format!("invalid tensor data type '{s}'"))
                    })?,
                };
                let score = crate::tensor_score(
                    &q,
                    v,
                    col_elem,
                    qry_elem,
                    self.column_type.starts_with("TENSORARRAY"),
                );
                scored.push((*seq, score, -score));
            } else if self.is_sparse {
                // A `bit` sparse vector holds bare indices; its inner product
                // is the number of shared positions.
                let dot = if self.is_bit_sparse {
                    let qidx: Vec<i64> = self
                        .query_items
                        .iter()
                        .filter_map(|x| x.trim().parse::<i64>().ok())
                        .collect();
                    let ridx: Vec<i64> = v
                        .trim()
                        .trim_start_matches('[')
                        .trim_end_matches(']')
                        .split(',')
                        .filter_map(|x| x.trim().parse::<i64>().ok())
                        .collect();
                    qidx.iter().filter(|i| ridx.contains(i)).count() as f64
                } else {
                    let (qv, rv) = (
                        crate::parse_sparse(self.query_items),
                        crate::parse_sparse_str(v),
                    );
                    crate::sparse_dot(&qv, &rv)
                };
                scored.push((*seq, dot, -dot));
            } else {
                // A `bit` embedding column stores a bit string, so both the
                // query and the stored value are read as 0/1 positions; the
                // query side was decoded once before the loop.
                let bit_col = crate::is_bit_type(self.column_type);
                let Some(qv) = dense_query.as_deref() else {
                    continue;
                };
                if qv.is_empty() {
                    continue;
                }
                // a MULTIVECTOR holds several vectors; the row scores by the
                // best-matching sub-vector
                let multivector = self.column_type.starts_with("MULTIVECTOR");
                if multivector {
                    // MAXSIM: split both sides into `dim`-sized rows and sum,
                    // over the query rows, the best similarity to a stored row.
                    let dim = crate::type_dim(self.column_type).unwrap_or(qv.len()).max(1);
                    // A bit multivector stores one bit string per row.
                    let doc_rows =
                        if crate::tensor_elem_type(self.column_type) == crate::ElemType::Bit {
                            crate::parse_bit_leaves(v)
                        } else {
                            crate::parse_tensor_leaves(v)
                        };
                    if doc_rows.is_empty() || doc_rows.iter().all(|r| r.is_empty()) {
                        continue;
                    }
                    let qrows: Vec<&[f64]> = qv.chunks(dim).collect();
                    let (mut total, mut total_dist) = (0.0f64, 0.0f64);
                    for qr in qrows {
                        let mut best: Option<(f64, f64)> = None;
                        for dr in &doc_rows {
                            if dr.len() != qr.len() {
                                continue;
                            }
                            let (sim, dist) = crate::vector_score(qr, dr, self.metric);
                            if best.map(|(b, _)| sim > b).unwrap_or(true) {
                                best = Some((sim, dist));
                            }
                        }
                        if let Some((sim, dist)) = best {
                            total += sim;
                            total_dist += dist;
                        }
                    }
                    // MAXSIM distance is the sum of the best per-row
                    // distances; the similarity is its `1/(1+d)` form.
                    scored.push((*seq, total, total_dist));
                    continue;
                }
                let rv: Vec<f64> = if let Some(raw) = crate::blocks::embedding_value_f64(cell) {
                    raw
                } else if bit_col {
                    crate::parse_bit_leaves(v).into_iter().flatten().collect()
                } else {
                    crate::parse_vec_str(v)
                };
                if rv.len() != qv.len() {
                    continue;
                }
                let (sim, dist) = crate::vector_score(qv, &rv, self.metric);
                scored.push((*seq, sim, dist));
            }
        }

        Ok(KnnScanOperatorState {
            scored,
            use_sim: self.use_sim(),
        })
    }

    /// C++ `MergeKnn`/result-handler finish: rank in the scan's direction,
    /// apply `threshold`, keep `topn`.
    ///
    /// `select_nth_unstable_by` rather than a full sort: the exact scan scores
    /// every live row, so `scored` holds a million entries for a top-100 answer
    /// and sorting all of them was most of a brute-force query's time (SIFT 1M:
    /// 947 ms per query, `sort_by` at the top of the profile). Partitioning at
    /// `topn` is O(n), and only the kept prefix is sorted.
    ///
    /// The comparator is the one this function always used - `(score, row id)`
    /// with the score direction taken from the metric - so the answer is
    /// identical to the full-sort version, including the order of ties.
    /// [`Self::finish`] without the final sort: the top-n, unordered.
    ///
    /// A block-at-a-time scan reduces its running set once per block, and only
    /// the last reduction has to be ordered - the caller's final `finish` does
    /// that. Sorting every block's set (123 blocks on SIFT 1M) was wasted work
    /// on a monotone key.
    ///
    /// The exact scan now feeds [`Self::topn_collector`] instead, which drops
    /// the per-block selection entirely. This stays as the reference the
    /// collector is tested against.
    #[cfg(test)]
    pub(crate) fn keep_topn(&self, mut scored: Vec<(usize, f64, f64)>) -> Vec<(usize, f64, f64)> {
        if self.threshold.is_some() {
            let is_dist =
                !self.is_sparse && !self.is_tensor && matches!(self.metric, "l2" | "hamming");
            let use_sim = self.is_sparse || self.is_tensor || self.is_knn_min_heap();
            scored.retain(|e| match self.threshold {
                Some(th) if is_dist => e.2 <= th,
                Some(th) if use_sim => e.1 >= th,
                Some(th) => e.2 >= th,
                None => true,
            });
        }
        if scored.len() > self.topn {
            let use_sim = self.is_sparse || self.is_tensor || self.is_knn_min_heap();
            let better = |a: &(usize, f64, f64), b: &(usize, f64, f64)| -> std::cmp::Ordering {
                let (x, y) = if use_sim { (b.1, a.1) } else { (a.2, b.2) };
                x.partial_cmp(&y)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.0.cmp(&b.0))
            };
            scored.select_nth_unstable_by(self.topn - 1, better);
            scored.truncate(self.topn);
        }
        scored
    }

    /// A running top-n across every block of a scan.
    ///
    /// The block-at-a-time exact scan used to call [`Self::keep_topn`] once per
    /// block, which ran a full `select_nth_unstable_by` over that block's 8192
    /// candidates - 123 of those on SIFT 1M, and `perf` put 16% of the query
    /// there. A scan visits each row exactly once, so the running set only has
    /// to answer "is this row better than the current n-th?", which one
    /// comparison against a cached cutoff does.
    ///
    /// `cutoff` is `None` until the set holds `topn` rows; after that it is the
    /// score of the current n-th best, and a row that cannot beat it is dropped
    /// without touching the set. Ties keep the smaller row id, the same rule
    /// [`Self::keep_topn`] uses, so the answer is unchanged.
    pub(crate) fn topn_collector(&self) -> TopN {
        TopN::new(
            self.topn,
            self.use_sim(),
            self.threshold,
            self.metric.to_string(),
        )
    }

    pub(crate) fn finish(&self, state: KnnScanOperatorState) -> KnnScanOperatorState {
        let use_sim = state.use_sim;
        // For a distance metric the threshold is an upper bound; for a
        // similarity metric it is a lower bound.
        let is_dist = !self.is_sparse && !self.is_tensor && matches!(self.metric, "l2" | "hamming");
        let passes = |sim: f64, dist: f64| -> bool {
            match self.threshold {
                None => true,
                Some(th) if is_dist => dist <= th,
                Some(th) if use_sim => sim >= th,
                Some(th) => dist >= th,
            }
        };
        // `a` sorts before `b` when `a` is the better answer.
        let better = |a: &(usize, f64, f64), b: &(usize, f64, f64)| -> std::cmp::Ordering {
            let (x, y) = if use_sim { (b.1, a.1) } else { (a.2, b.2) };
            x.partial_cmp(&y)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        };
        let mut scored: Vec<(usize, f64, f64)> = if self.threshold.is_some() {
            state
                .scored
                .into_iter()
                .filter(|e| passes(e.1, e.2))
                .collect()
        } else {
            state.scored
        };
        if scored.len() > self.topn {
            // Partition so the first `topn` are the best ones (unordered).
            scored.select_nth_unstable_by(self.topn - 1, better);
            scored.truncate(self.topn);
        }
        scored.sort_by(better);
        KnnScanOperatorState { scored, use_sim }
    }
}

#[cfg(test)]
#[path = "knn_scan_tests_ut.rs"]
mod tests;

#[cfg(test)]
#[path = "knn_scan_beam_tests_ut.rs"]
mod beam_tests;

/// A bounded top-n set, fed one scored row at a time.
///
/// See [`PhysicalKnnScan::topn_collector`]: the scan compares each row against
/// the set's current cutoff instead of re-selecting per block.
pub(crate) struct TopN {
    topn: usize,
    /// Higher is better: the score is a similarity, so the worst kept row has
    /// the smallest score. Otherwise the score is a distance.
    use_sim: bool,
    threshold: Option<f64>,
    metric: String,
    rows: Vec<(usize, f64, f64)>,
    /// The score a row has to beat to enter the full set, cached so the common
    /// reject costs one comparison.
    cutoff: Option<f64>,
    /// Index of the row that currently holds `cutoff`.
    worst: usize,
}

impl TopN {
    fn new(topn: usize, use_sim: bool, threshold: Option<f64>, metric: String) -> Self {
        Self {
            topn: topn.max(1),
            use_sim,
            threshold,
            metric,
            rows: Vec::new(),
            cutoff: None,
            worst: 0,
        }
    }

    /// Whether `row` would enter a full set: `true` while the set still has
    /// room, then a comparison against the cached cutoff.
    #[inline]
    fn admits(&self, row: &(usize, f64, f64)) -> bool {
        if self.rows.len() < self.topn {
            return true;
        }
        let Some(cutoff) = self.cutoff else {
            return true;
        };
        // Compare exactly as `keep_topn` orders rows: score first, then the
        // row id, so a tie on the score keeps the smaller id. A similarity
        // improves upward, a distance downward.
        let mine = if self.use_sim { row.1 } else { row.2 };
        let better = if self.use_sim {
            mine.partial_cmp(&cutoff)
        } else {
            cutoff.partial_cmp(&mine)
        };
        match better {
            Some(std::cmp::Ordering::Greater) => true,
            Some(std::cmp::Ordering::Equal) => row.0 < self.rows[self.worst].0,
            _ => false,
        }
    }

    /// Offers one scored row. Cheap when the set is full and the row loses.
    pub(crate) fn push(&mut self, row: (usize, f64, f64)) -> crate::Result<()> {
        if self.threshold.is_some() && !self.passes_threshold(&row) {
            return Ok(());
        }
        if !self.admits(&row) {
            return Ok(());
        }
        if self.rows.len() < self.topn {
            materialization::reserve_elements::<(usize, f64, f64)>(1)?;
            self.rows.push(row);
            if self.rows.len() == self.topn {
                self.refresh();
            }
            return Ok(());
        }
        self.rows[self.worst] = row;
        self.refresh();
        Ok(())
    }

    fn passes_threshold(&self, row: &(usize, f64, f64)) -> bool {
        let Some(th) = self.threshold else {
            return true;
        };
        let is_dist = !matches!(self.metric.as_str(), "cosine" | "ip");
        if is_dist && !self.use_sim {
            row.2 <= th
        } else if self.use_sim {
            row.1 >= th
        } else {
            row.2 >= th
        }
    }

    /// Finds the worst kept row and caches its score as the cutoff. Only the
    /// set (`topn` rows) is scanned, never a whole block.
    fn refresh(&mut self) {
        let mut worst = 0;
        for i in 1..self.rows.len() {
            if self.is_worse(&self.rows[i], &self.rows[worst]) {
                worst = i;
            }
        }
        self.worst = worst;
        self.cutoff = Some(if self.use_sim {
            self.rows[worst].1
        } else {
            self.rows[worst].2
        });
    }

    /// `a` is worse than `b` for this scan's direction: a similarity improves
    /// upward, a distance downward. Equal scores are broken by the row id, the
    /// larger id being worse.
    fn is_worse(&self, a: &(usize, f64, f64), b: &(usize, f64, f64)) -> bool {
        // "a loses to b" is the same comparison `admits` makes against the
        // cutoff, so both use one ordering rule.
        let (a_score, b_score) = if self.use_sim { (a.1, b.1) } else { (a.2, b.2) };
        let a_better = if self.use_sim {
            a_score.partial_cmp(&b_score)
        } else {
            b_score.partial_cmp(&a_score)
        };
        match a_better {
            Some(std::cmp::Ordering::Less) => true,
            Some(std::cmp::Ordering::Equal) => a.0 > b.0,
            _ => false,
        }
    }

    /// The kept rows, unordered. The caller's `finish` sorts them.
    pub(crate) fn into_rows(self) -> Vec<(usize, f64, f64)> {
        self.rows
    }
}
