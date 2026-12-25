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

//! The candidate set and the beam.
//!
//! `SearchSet` mirrors Cockroach's `search_set.go`: entries sort by
//! `(distance, errorBound, key)`, the heap only prunes once it is full, and
//! `maybe_closer` decides whether a *new* candidate can displace the current
//! worst one. `SPANN_DESIGN.md` §8.4 fixes the thresholds; the pruning rule is
//! what keeps a probe over a 128-slot partition from allocating per candidate.
//!
//! Scores are "smaller is better" for every metric: L2 stores the squared
//! distance, ip stores `-⟨o,q⟩`, cosine stores `-cos`. The executor re-scores
//! the candidates with `f64` anyway (`D1`), so this ordering only decides which
//! rows survive.

use std::collections::BTreeSet;
use std::collections::BinaryHeap;
use std::collections::HashMap;

use super::PartitionKey;
use crate::vector::{dot, l2_sq, Metric};

/// One result slot. `score` is the estimate, `err` the bound on its error.
#[derive(Clone, Copy, Debug)]
struct Entry {
    score: f32,
    err: f32,
    id: u64,
}

/// Monotonic f32 bit encoding for ordered sets (including ±infinity and ±0).
fn ordered_bits(value: f32) -> u32 {
    let bits = value.to_bits();
    if bits & 0x8000_0000 != 0 {
        !bits
    } else {
        bits ^ 0x8000_0000
    }
}

fn ordered_value(bits: u32) -> f32 {
    let raw = if bits & 0x8000_0000 != 0 {
        bits ^ 0x8000_0000
    } else {
        !bits
    };
    f32::from_bits(raw)
}

/// A row's upper bound ordered by value, with the row id breaking ties.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct UpperKey {
    upper: u32,
    id: u64,
}

impl UpperKey {
    fn of(entry: &Entry) -> Self {
        Self {
            upper: ordered_bits(entry.score + entry.err),
            id: entry.id,
        }
    }

    fn value(self) -> f32 {
        ordered_value(self.upper)
    }
}

impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for Entry {}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Entry {
    /// The heap is a **max**-heap of the worst entry: largest `score`, ties
    /// broken by the larger error bound, then by id (deterministic across runs).
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| self.err.total_cmp(&other.err))
            .then_with(|| self.id.cmp(&other.id))
    }
}

/// One partition waiting to be expanded, ordered so the heap pops the *nearest*
/// first.
///
/// Best-first is what makes recall independent of tree depth: a node at depth 3
/// competes directly with one at depth 7 on its lower bound, instead of the two
/// spending separate per-level budgets. With a level-synchronous beam a tree
/// grown by 2-way splits (one level per ~CAP rows) dilutes the beam to
/// `beam / 2^height` by the time it reaches the leaves - measured at 0.23 recall
/// on 100k x 1536d / height 9 with beam 32, against 1.0 once the walk is
/// best-first. This is Cockroach's `BestFirstSearch` (`cspann/search.go`), and
/// `beam` here is its `beamSize`: a budget on **leaf partitions scanned**, not a
/// per-level width.
#[derive(Clone, Copy, Debug)]
pub struct Candidate {
    /// Queue priority. Leaves use centroid distance so overlapping radii do
    /// not collapse the beam to a tie. The incremental L2 walk expands
    /// interior nodes by their subtree lower bound.
    pub bound: f32,
    /// L2 pruning bound, `max(0, centroid_distance - radius)`.
    pub lower: f32,
    /// Widened to `u64`: the incremental tree keys partitions by their DFS path,
    /// the published tree by a `u32` DFS ordinal.
    pub key: u64,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for Candidate {}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Candidate {
    /// Reversed on purpose: `BinaryHeap` is a max-heap, and the smallest lower
    /// bound has to come out first. Ties break on the key so a query is
    /// reproducible.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .bound
            .total_cmp(&self.bound)
            .then_with(|| other.key.cmp(&self.key))
    }
}

/// `max(0, distance - radius)` for L2, else `distance` (§8.3: the radius bounds
/// a partition's rows only under L2).
pub fn radius_lower(distance: f32, radius: f32, metric: crate::vector::Metric) -> f32 {
    if metric.is_l2() {
        (distance - radius).max(0.0)
    } else {
        distance
    }
}

/// Priority key of a partition under `metric` (smaller is better, the same
/// direction as the score returned by `metric_score`):
///
/// * L2: Euclidean distance to the centroid;
/// * Ip: `-q·c` (the best inner product ranks first);
/// * Cos: `-q̂·c` (the query is already unit-normalized).
pub fn partition_priority(q: &[f32], centroid: &[f32], metric: Metric) -> f32 {
    if metric.is_l2() {
        l2_sq(q, centroid).max(0.0).sqrt()
    } else {
        -dot(q, centroid)
    }
}

/// A valid lower bound on the **final score** of every row in a child sphere
/// `(centroid, radius)`, in the same units as `SearchSet`'s scores:
///
/// * L2: `max(0, ‖q-c‖-R)²` (squared distance, matching `metric_score`);
/// * Ip: `-q·c - ‖q‖·R` (Cauchy-Schwarz: `q·o >= q·c - ‖q‖R`);
/// * Cos: `-q̂·c - R` (the query is unit, and members are unit, so
///   `q̂·o = q̂·c + q̂·(o-c) >= q̂·c - R`).
///
/// For L2 `q_norm` is unused; for Ip it is `‖q‖`; for Cos the query must be
/// normalized first and `q_norm` is `1.0`.
pub fn partition_score_lower(
    q: &[f32],
    q_norm: f32,
    centroid: &[f32],
    radius: f32,
    metric: Metric,
) -> f32 {
    match metric {
        Metric::L2 => {
            let reach = (l2_sq(q, centroid).max(0.0).sqrt() - radius.max(0.0)).max(0.0);
            reach * reach
        }
        Metric::Ip => -dot(q, centroid) - q_norm * radius.max(0.0),
        Metric::Cos => -dot(q, centroid) - radius.max(0.0),
    }
}

/// Whether a node whose true scores are all `>= lower` can still contribute to
/// the top-k given the incumbent upper bound `kth_upper` (both in score units).
pub fn score_can_beat(lower: f32, kth_upper: f32) -> bool {
    lower <= kth_upper
}

/// The `‖q‖` factor `partition_score_lower` needs for `metric` (assumes the
/// cosine query has already been normalized).
pub fn query_metric_norm(q: &[f32], metric: Metric) -> f32 {
    match metric {
        Metric::L2 => 0.0,
        Metric::Ip => dot(q, q).max(0.0).sqrt(),
        Metric::Cos => 1.0,
    }
}

/// The top-k set of one query, with the dedupe every multi-chunk merge needs.
#[derive(Debug)]
pub struct SearchSet {
    k: usize,
    /// Once the **active** incumbents reach this many distinct rows it starts
    /// pruning: a new row that cannot beat the worst active is rejected
    /// without touching the incumbent map (`pruning_threshold` in the
    /// reference).
    capacity: usize,
    /// Lazy heap of active and superseded copies. An entry is active iff it
    /// equals the current incumbent of its id in `incumbents`; superseded
    /// copies are discarded when they reach the top.
    heap: BinaryHeap<Entry>,
    /// One incumbent entry per distinct row id.
    ///
    /// A chain **can** name one row twice: a leaf a merge copied rows out of
    /// without retiring it leaves the same row in two reachable leaves
    /// (`Coverage::duplicates`, 44 of them in one measured soak run). Keeping
    /// one incumbent per id means the heap never spends two slots on the same
    /// row, so `kth_upper`'s cutoff only turns on once `k` **distinct** rows
    /// exist; a second copy still displaces the first when it has a better
    /// lower bound.
    incumbents: HashMap<u64, Entry>,
    /// The `min(k, incumbents)` smallest upper bounds, and the rest. Keeping
    /// the low side at size `k` makes its maximum the true k-th smallest upper
    /// bound, independent of the score-ordered search heap.
    lower_uppers: BTreeSet<UpperKey>,
    upper_uppers: BTreeSet<UpperKey>,
    /// Candidates offered, for the metrics in §16.4.
    offered: usize,
}

impl SearchSet {
    pub fn new(k: usize, extra: usize) -> Self {
        let k = k.max(1);
        let capacity = k + extra;
        Self {
            k,
            capacity,
            heap: BinaryHeap::with_capacity(capacity + 1),
            incumbents: HashMap::new(),
            lower_uppers: BTreeSet::new(),
            upper_uppers: BTreeSet::new(),
            offered: 0,
        }
    }

    /// §8.4: `pruning_threshold = max(1024, (k + extra) * 2)`.
    pub fn with_default_capacity(k: usize) -> Self {
        Self::new(k, k.max(1024))
    }

    pub fn len(&self) -> usize {
        self.incumbents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.incumbents.is_empty()
    }

    pub fn offered(&self) -> usize {
        self.offered
    }

    /// Drops superseded copies sitting at the top of the heap until the
    /// maximum active incumbent is exposed.
    fn clean_top(&mut self) {
        while let Some(top) = self.heap.peek() {
            if self.incumbents.get(&top.id) == Some(top) {
                break;
            }
            self.heap.pop();
        }
    }

    /// Rebuilds the heap when superseded copies have accumulated, keeping
    /// memory bounded without paying a rebuild on every improved duplicate.
    fn compact_stale(&mut self) {
        if self.heap.len() > self.capacity.saturating_mul(2).max(64) {
            self.heap = self.incumbents.values().copied().collect();
        }
    }

    /// Keeps `lower_uppers` at exactly the `min(k, incumbents)` smallest
    /// upper bounds; `upper_uppers` holds the remainder.
    fn insert_upper(&mut self, key: UpperKey) {
        if self.lower_uppers.len() < self.k
            || self.lower_uppers.last().is_some_and(|max| key < *max)
        {
            self.lower_uppers.insert(key);
        } else {
            self.upper_uppers.insert(key);
        }
        while self.lower_uppers.len() > self.k {
            if let Some(max) = self.lower_uppers.pop_last() {
                self.upper_uppers.insert(max);
            }
        }
    }

    fn remove_upper(&mut self, key: UpperKey) {
        if !self.lower_uppers.remove(&key) {
            self.upper_uppers.remove(&key);
        }
        while self.lower_uppers.len() < self.k {
            let Some(min) = self.upper_uppers.pop_first() else {
                break;
            };
            self.lower_uppers.insert(min);
        }
    }

    /// Whether `(score, err)` could still land in the final top-k.
    pub fn maybe_closer(&self, score: f32, err: f32) -> bool {
        if self.incumbents.len() < self.capacity {
            return true;
        }
        match self.incumbents.values().max_by(|a, b| a.cmp(b)) {
            None => true,
            Some(worst) => score - err <= worst.score + worst.err,
        }
    }

    /// The `k`-th smallest upper bound among the distinct incumbent rows,
    /// for the early-stop test (`U_k`, the pruning cutoff).
    ///
    /// Returns `None` until at least `k` **distinct** rows are incumbent:
    /// duplicate copies of one row are not `k` results, and using them as a
    /// cutoff pruned the rows that would have filled the remaining slots, so
    /// `into_intervals` could return fewer than `k` row ids. The bound is the
    /// true `k`-th smallest upper bound, not the score-ordered heap top's
    /// upper bound: a low-score row can carry a large error bound and its
    /// upper bound must still participate in the cutoff.
    pub fn kth_upper(&self) -> Option<f32> {
        if self.incumbents.len() < self.k {
            return None;
        }
        self.lower_uppers.last().map(|key| key.value())
    }

    pub fn add(&mut self, score: f32, err: f32, id: u64) {
        if !score.is_finite() {
            return;
        }
        self.offered += 1;
        let lower = score - err;
        let entry = Entry { score, err, id };
        if let Some(old) = self.incumbents.get(&id).copied() {
            // A second copy bounds the same true score, so intersect the two
            // intervals instead of replacing the incumbent with the wider
            // one: a better lower bound must not discard a tighter upper
            // bound (that would rank the row by the longer interval's centre
            // in `into_sorted` / capped `choose_rescore`). The better copy's
            // narrower lower end can still shrink the interval; if it adds
            // nothing, drop it.
            let old_lower = old.score - old.err;
            let old_upper = old.score + old.err;
            let lo = old_lower.max(lower);
            let hi = old_upper.min(score + err);
            let merged = if lo <= hi {
                // Both copies bound the same true score: keep every point the
                // two intervals agree on. A wider copy cannot loosen the
                // incumbent's tighter end.
                if lo == old_lower && hi == old_upper {
                    return;
                }
                Entry {
                    score: (lo + hi) * 0.5,
                    err: (hi - lo) * 0.5,
                    id,
                }
            } else {
                // Inconsistent error bounds (disjoint intervals) cannot be
                // intersected; fall back to the older rule: keep the copy with
                // the better lower bound.
                if old_lower <= lower {
                    return;
                }
                entry
            };
            self.remove_upper(UpperKey::of(&old));
            self.insert_upper(UpperKey::of(&merged));
            self.incumbents.insert(id, merged);
            self.heap.push(merged);
            self.compact_stale();
            return;
        }
        if self.incumbents.len() >= self.capacity {
            self.clean_top();
            let Some(worst) = self.heap.peek().copied() else {
                self.insert_upper(UpperKey::of(&entry));
                self.incumbents.insert(id, entry);
                self.heap.push(entry);
                return;
            };
            if score - err > worst.score + worst.err {
                return;
            }
            let evicted = self.heap.pop().expect("peek returned an active entry");
            let old = self
                .incumbents
                .remove(&evicted.id)
                .expect("heap top names an incumbent");
            self.remove_upper(UpperKey::of(&old));
        }
        self.insert_upper(UpperKey::of(&entry));
        self.incumbents.insert(id, entry);
        self.heap.push(entry);
        self.compact_stale();
    }

    /// The surviving entries, best first, truncated to `k`.
    pub fn into_sorted(self) -> Vec<(u64, f32)> {
        let mut entries: Vec<Entry> = self.incumbents.into_values().collect();
        entries.sort_unstable();
        entries.truncate(self.k);
        entries.into_iter().map(|e| (e.id, e.score)).collect()
    }

    /// Every surviving entry as `(row_id, lower, upper)` intervals, one per
    /// row id. Both bounds contain the row's true score; the input of dynamic
    /// rescoring (`choose_rescore`).
    pub fn into_intervals(self) -> Vec<(u64, f32, f32)> {
        let mut out: Vec<(u64, f32, f32)> = self
            .incumbents
            .into_iter()
            .map(|(id, e)| (id, e.score - e.err, e.score + e.err))
            .collect();
        out.sort_by(|a, b| {
            a.1.total_cmp(&b.1)
                .then_with(|| a.2.total_cmp(&b.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        out
    }

    /// Best-first without consuming (the tree descent reads the frontier).
    pub fn best(&self) -> Option<(u64, f32)> {
        self.incumbents
            .values()
            .map(|e| (e.id, e.score))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }
}

/// Chooses the rows that exact rescoring must score from `(id, lower, upper)`
/// intervals.
///
/// Let `U_k` be the `topn`-th smallest upper bound. Every row with
/// `lower > U_k` loses to at least `topn` rows whose true scores are no larger
/// than their upper bounds, so it cannot enter the true top-`topn` and can
/// skip the I/O. Every remaining row has `lower <= U_k` and is returned,
/// subject to `cap` (the old fixed pool size; only truncates when the
/// intervals are so wide that dynamic selection would not save any work).
pub fn choose_rescore(intervals: &[(u64, f32, f32)], topn: usize, cap: usize) -> (Vec<u64>, usize) {
    let topn = topn.max(1);
    if intervals.is_empty() {
        return (Vec::new(), 0);
    }
    let selected = if intervals.len() <= topn {
        intervals.to_vec()
    } else {
        let mut uppers: Vec<f32> = intervals.iter().map(|(_, _, upper)| *upper).collect();
        let nth = topn - 1;
        uppers.select_nth_unstable_by(nth, |a, b| a.total_cmp(b));
        let threshold = uppers[nth];
        let eps = 1e-6 * (1.0 + threshold.abs());
        let limit = threshold + eps;
        intervals
            .iter()
            .copied()
            .filter(|(_, lower, _)| *lower <= limit)
            .collect()
    };
    let eligible = selected.len();
    let mut kept = selected;
    if cap > 0 && kept.len() > cap {
        // The interval guarantee no longer holds once we truncate, so spend the
        // cap the same way the fixed pool did: by estimated score (the interval
        // centre), not by its upper end. A row with a low estimate and a wide
        // error bound (e.g. a tail self-row whose approximate distance is ~0)
        // would otherwise lose its slot to noisier high-upper candidates that
        // carry the same eligibility.
        kept.sort_by(|a, b| {
            (a.1 + a.2)
                .total_cmp(&(b.1 + b.2))
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        kept.truncate(cap);
    } else {
        kept.sort_by(|a, b| {
            a.1.total_cmp(&b.1)
                .then_with(|| a.2.total_cmp(&b.2))
                .then_with(|| a.0.cmp(&b.0))
        });
    }
    (kept.into_iter().map(|(id, _, _)| id).collect(), eligible)
}

/// Merges per-segment/tail intervals conservatively (union per row id) and
/// caps the result to `cap` by the smallest lower bounds.
pub fn merge_intervals(mut parts: Vec<Vec<(u64, f32, f32)>>, cap: usize) -> Vec<(u64, f32, f32)> {
    let mut by_id: HashMap<u64, (f32, f32)> = HashMap::new();
    for intervals in parts.drain(..) {
        for (id, lower, upper) in intervals {
            by_id
                .entry(id)
                .and_modify(|(lo, hi)| {
                    *lo = lo.min(lower);
                    *hi = hi.max(upper);
                })
                .or_insert((lower, upper));
        }
    }
    let mut out: Vec<(u64, f32, f32)> = by_id
        .into_iter()
        .map(|(id, (lower, upper))| (id, lower, upper))
        .collect();
    out.sort_by(|a, b| {
        a.1.total_cmp(&b.1)
            .then_with(|| a.2.total_cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    if cap > 0 && out.len() > cap {
        out.truncate(cap);
    }
    out
}

/// The beam width at `level` (Cockroach's `beamSize /= 2^(level-LeafLevel)`).
///
/// Only the leaf level keeps the caller's width, because only the leaf scan
/// decides recall. Every level above it holds exponentially fewer partitions,
/// so widening the beam up there buys nothing and costs centroid distances;
/// keeping it at the leaf width is what made a `beam = 32` query pay the root's
/// whole level for no answer.
pub fn level_width(base: usize, level: u32) -> usize {
    let base = base.max(1);
    if level <= 1 {
        return base;
    }
    (base >> (level - 1).min(31)).max(1)
}

/// Whether a partition whose L2 **distance** lower bound is `lower_bound` can
/// still beat an incumbent k-th result scored as a **squared** distance.
///
/// The two numbers live in different units: `Partition::lower_bound` returns
/// `‖q−c‖ − R`, while every L2 score in [`SearchSet`] is `‖q−o‖²`. Comparing
/// them directly (the first version did) prunes a partition whenever its bound
/// crosses the *squared* k-th distance, which for normalised vectors - where
/// `d² < d < 1` is the common case - drops partitions that genuinely hold the
/// answer. Squaring the bound restores the inequality `d ≥ lb ⟹ d² ≥ lb²`.
pub fn l2_can_beat(lower_bound: f32, kth_squared: f32) -> bool {
    lower_bound * lower_bound <= kth_squared
}

/// A fixed-width beam of partitions, ordered by their lower bound.
#[derive(Debug)]
pub struct Beam {
    width: usize,
    items: Vec<(f32, PartitionKey)>,
}

impl Beam {
    pub fn new(width: usize) -> Self {
        Self {
            width: width.max(1),
            items: Vec::new(),
        }
    }

    pub fn with_root(root: PartitionKey) -> Self {
        Self {
            width: 1,
            items: vec![(0.0, root)],
        }
    }

    pub fn push(&mut self, lower_bound: f32, key: PartitionKey) {
        self.items.push((lower_bound, key));
        // Sort only when the buffer doubled, so a 65k-way level does not
        // re-sort 65k times.
        if self.items.len() >= self.width.saturating_mul(2).max(8) {
            self.prune();
        }
    }

    pub fn prune(&mut self) {
        self.items
            .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        self.items.truncate(self.width);
    }

    pub fn into_keys(mut self) -> Vec<PartitionKey> {
        self.prune();
        self.items.into_iter().map(|(_, key)| key).collect()
    }

    /// [`Self::into_keys`] with the bounds kept: the leaf scan tests them
    /// against the incumbent k-th result, and recomputing a centroid distance
    /// per partition at the leaf level is pure waste.
    pub fn into_items(mut self) -> Vec<(f32, PartitionKey)> {
        self.prune();
        self.items
    }

    pub fn keys(&self) -> Vec<PartitionKey> {
        self.items.iter().map(|(_, key)| *key).collect()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn width(&self) -> usize {
        self.width
    }
}

#[cfg(test)]
#[path = "search_tests_ut.rs"]
mod tests;
