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
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// A row the index names twice - a leaf a merge copied rows out of without
    /// retiring, so the same id sits in two reachable leaves
    /// (`Coverage::duplicates`; one soak run had 44) - is ranked by its
    /// **better** copy.
    ///
    /// The walk reaches leaves in bound order, so the first copy offered is not
    /// the one whose code places the row first. Freezing the row at it answers a
    /// query without a row that the exact rescoring would have ranked first: a
    /// self-query's own copy scored 1.03 while its other copy scored 0, and at
    /// `topn = 100` the first never made the cut.
    #[test]
    fn a_row_named_twice_is_ranked_by_its_better_copy() {
        let mut set = SearchSet::new(2, 4);
        for (id, score) in [(1u64, 0.5f32), (2, 0.1), (3, 0.9), (4, 0.05)] {
            set.add(score, 0.0, id);
        }
        // The worse copy cannot help; the better one has to displace it.
        set.add(0.8, 0.0, 2);
        set.add(0.0, 0.0, 2);
        let got = set.into_sorted();
        assert_eq!(
            got.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![2, 4],
            "id 2 is ranked by its best copy and appears once: {got:?}"
        );
    }

    #[test]
    fn error_bound_is_used_when_pruning() {
        let mut set = SearchSet::new(1, 0);
        set.add(1.0, 0.0, 10);
        // 1.4 - 0.5 = 0.9 <= 1.0 + 0.0: could still be closer, admitted.
        set.add(1.4, 0.5, 11);
        // 2.5 - 0.1 = 2.4 > 1.4 + 0.5: cannot beat the incumbent, pruned.
        set.add(2.5, 0.1, 12);
        let ids: Vec<u64> = set.into_sorted().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![11]);
    }

    #[test]
    fn kth_upper_is_none_until_the_set_is_full() {
        let mut set = SearchSet::new(2, 0);
        set.add(0.5, 0.1, 1);
        assert!(set.kth_upper().is_none());
        set.add(0.7, 0.2, 2);
        // The worst surviving entry is id 2: 0.7 + 0.2.
        assert!((set.kth_upper().unwrap() - 0.9).abs() < 1e-6);
    }

    /// Improved copies of one row must not consume the heap's `k` slots or
    /// arm the pruning cutoff: with fewer than `k` distinct incumbents the
    /// cutoff stays off, and a later worse-but-new row still fills the set.
    #[test]
    fn duplicate_row_does_not_arm_cutoff_before_k_distinct_rows() {
        let mut set = SearchSet::new(2, 0);
        set.add(0.5, 0.0, 1);
        set.add(0.4, 0.0, 1); // better copy of the sole row, old copy superseded
        assert!(
            set.kth_upper().is_none(),
            "one distinct row cannot satisfy k=2"
        );
        set.add(0.9, 0.0, 2); // worse than id 1, still a required second distinct row
        assert_eq!(set.len(), 2);
        let cutoff = set
            .kth_upper()
            .expect("two distinct incumbents enable pruning");
        assert!((cutoff - 0.9).abs() < 1e-6);
        let ids: Vec<u64> = set
            .into_intervals()
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        assert_eq!(ids, vec![1, 2], "two distinct ids must survive");
    }

    /// The cutoff is the k-th smallest **upper bound**, not the upper bound
    /// of the score-heap top: a row with the worse score can still have a
    /// larger error and a larger upper bound that must be part of U_k.
    #[test]
    fn kth_upper_is_the_kth_smallest_upper_bound_not_the_score_heap_top() {
        let mut set = SearchSet::new(2, 0);
        set.add(-2.5, 1.6, 1); // upper -0.9, lower -4.1
        set.add(-1.5, 0.01, 2); // upper -1.49, lower -1.51 (heap top by score)
        let cutoff = set.kth_upper().expect("two distinct incumbents");
        assert!(
            (cutoff - (-0.9)).abs() < 1e-6,
            "U_2 must be -0.9 (max of the two uppers), got {cutoff}"
        );
        // A partition at lower -1.25 can still hold the true second-best row
        // (true score -1): it must not be pruned against the correct cutoff.
        assert!(score_can_beat(-1.25, cutoff));
        // A duplicate copy that only widens the incumbent's interval is
        // intersected away: the tighter upper -0.9 must survive.
        set.add(-2.4, 2.0, 1); // [-4.4,-0.4] intersects old [-4.1,-0.9] = old
        let cutoff = set.kth_upper().expect("two distinct incumbents");
        assert!(
            (cutoff - (-0.9)).abs() < 1e-6,
            "a wider duplicate must keep the incumbent's tighter upper, got {cutoff}"
        );
        let ids: Vec<u64> = set
            .into_intervals()
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        assert_eq!(ids, vec![1, 2]);
    }

    /// A duplicate copy that improves only the lower bound must intersect the
    /// intervals, not discard the incumbent's tighter upper bound: both copies
    /// bound the same true score.
    #[test]
    fn duplicate_row_replacement_intersects_intervals() {
        // A=[0,0], B=[1,1]; then a wider copy of A=[-1,5] has a better lower
        // bound but adds no information beyond [0,0].
        let order = || {
            let mut set = SearchSet::new(1, 2);
            set.add(0.0, 0.0, 10); // row A: exact score 0
            set.add(1.0, 0.0, 20); // row B: score 1
            set.add(2.0, 3.0, 10); // duplicate A: [-1,5], lower -1 < 0
            set
        };
        assert_eq!(
            order().into_sorted(),
            vec![(10, 0.0)],
            "the exact A interval [0,0] must still rank ahead of B"
        );
        let intervals = order().into_intervals();
        assert!(
            intervals.contains(&(10, 0.0, 0.0)),
            "A's interval must stay tight: {intervals:?}"
        );
        let (selected, _) = choose_rescore(&intervals, 1, 1);
        assert_eq!(
            selected,
            vec![10],
            "capped rescoring must keep the tighter row A"
        );
    }

    #[test]
    fn beam_keeps_the_smallest_bounds() {
        let mut beam = Beam::new(2);
        for (lb, key) in [(5.0f32, 1u32), (1.0, 2), (3.0, 3), (0.5, 4)] {
            beam.push(lb, key);
        }
        assert_eq!(beam.into_keys(), vec![4, 2]);
    }

    #[test]
    fn into_items_keeps_the_bound_of_each_key() {
        let mut beam = Beam::new(2);
        for (lb, key) in [(5.0f32, 1u32), (1.0, 2), (0.5, 4)] {
            beam.push(lb, key);
        }
        assert_eq!(beam.into_items(), vec![(0.5, 4), (1.0, 2)]);
    }

    /// Cockroach's `beamSize /= 2^(level-LeafLevel)`: only the leaf level keeps
    /// the caller's width, every level above it is halved again.
    #[test]
    fn level_width_narrows_interior_levels() {
        assert_eq!(level_width(32, 1), 32);
        assert_eq!(level_width(32, 2), 16);
        assert_eq!(level_width(32, 3), 8);
        assert_eq!(level_width(32, 4), 4);
        // Never zero, even for a beam of 1 at a tall tree.
        assert_eq!(level_width(1, 9), 1);
        assert_eq!(level_width(0, 3), 1);
    }

    /// The bound is a distance and the k-th result is a squared distance; the
    /// first version compared them directly, which pruned every partition whose
    /// bound fell between `kth` and `√kth` - i.e. most of them once vectors are
    /// normalised.
    #[test]
    fn squared_bound_is_compared_in_the_right_units() {
        // lb = 0.3 puts members at d² ≥ 0.09, inside kth = 0.25: keep it.
        assert!(l2_can_beat(0.3, 0.25));
        // lb = 0.6 puts members at d² ≥ 0.36, outside kth = 0.25: prune it.
        assert!(!l2_can_beat(0.6, 0.25));
        // A bound of exactly √kth is still admissible (ties are kept).
        assert!(l2_can_beat(0.5, 0.25));
    }

    /// Dynamic rescoring keeps every row that can still enter the true top-n
    /// (`lower <= kth smallest upper`) and skips the rest.
    #[test]
    fn choose_rescore_keeps_every_possible_top_row() {
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            (state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as f32 / 16_777_216.0
        };
        let n = 1000usize;
        let topn = 10usize;
        let mut intervals = Vec::with_capacity(n);
        let mut true_scores = Vec::with_capacity(n);
        for id in 0..n {
            let truth = next() * 10.0;
            let noise = (next() - 0.5) * 0.08;
            let err = 0.04;
            let estimate = truth + noise;
            assert!((estimate - truth).abs() <= err + 1e-5);
            true_scores.push((truth, id as u64));
            intervals.push((id as u64, estimate - err, estimate + err));
        }
        let (selected, eligible) = choose_rescore(&intervals, topn, n);
        let selected_set: HashSet<u64> = selected.iter().copied().collect();
        true_scores.sort_by(|a, b| a.0.total_cmp(&b.0));
        for &(_, id) in true_scores.iter().take(topn) {
            assert!(
                selected_set.contains(&id),
                "row {id} is in the true top-{topn} but was rescored away"
            );
        }
        assert_eq!(eligible, selected.len());
        assert!(
            selected.len() < n / 2,
            "tight intervals should select far fewer than all {n} candidates, got {}",
            selected.len()
        );
        // A cap truncates deterministically without exceeding it.
        let (capped, _) = choose_rescore(&intervals, topn, topn);
        assert_eq!(capped.len(), topn);
    }

    /// When eligibility exceeds the cap, truncation keeps the rows with the best
    /// **estimated score** (interval centre), not the tightest upper bound. A
    /// self-row with a low estimate and a wide error bound must survive.
    #[test]
    fn choose_rescore_cap_keeps_low_estimate_over_wide_bound() {
        let mut intervals: Vec<(u64, f32, f32)> =
            (1..=100).map(|id| (id as u64, 10.0, 10.005)).collect();
        // id 999: estimated score 0, but a wide error bound makes its upper 50.
        intervals.push((999, -50.0, 50.0));
        let (selected, eligible) = choose_rescore(&intervals, 10, 10);
        assert_eq!(eligible, 101);
        assert_eq!(selected.len(), 10);
        assert!(
            selected.contains(&999),
            "the zero-estimate row was dropped by upper-bound truncation: {selected:?}"
        );
    }

    /// Routing priority follows the metric: IP prefers the large-projection
    /// centroid even when it is farther in Euclidean distance.
    #[test]
    fn partition_priority_is_metric_aware() {
        let q = [1.0f32, 0.0];
        let big_same = [10.0f32, 0.0];
        let near_other = [0.0f32, 1.0];
        assert!(partition_priority(&q, &big_same, Metric::Ip) < 0.0);
        assert!(partition_priority(&q, &near_other, Metric::Ip) > -0.5);
        assert!(
            partition_priority(&q, &big_same, Metric::Ip)
                < partition_priority(&q, &near_other, Metric::Ip)
        );
        // Under L2 the Euclidean-near centroid wins instead.
        assert!(partition_priority(&q, &near_other, Metric::L2) < 2.0);
        assert!(partition_priority(&q, &big_same, Metric::L2) > 8.0);
    }

    /// The metric-aware lower bounds are valid for every row inside the
    /// centroid sphere: the true score never falls below the bound.
    #[test]
    fn partition_lower_bounds_hold_for_every_metric() {
        let dim = 16usize;
        let mut state = 0xdead_beef_1234_5678u64;
        let mut next = || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            (state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as f32 / 16_777_216.0 - 0.5
        };
        for _ in 0..64 {
            let q: Vec<f32> = (0..dim).map(|_| next() * 2.0).collect();
            let c: Vec<f32> = (0..dim).map(|_| next() * 2.0).collect();
            let delta: Vec<f32> = (0..dim).map(|_| next()).collect();
            let delta_norm = dot(&delta, &delta).sqrt().max(1e-6);
            let radius = 0.1 + next().abs();
            let o: Vec<f32> = c
                .iter()
                .zip(&delta)
                .map(|(c, d)| c + d / delta_norm * radius)
                .collect();
            let sparse_l2 = partition_score_lower(&q, 0.0, &c, radius, Metric::L2);
            let true_l2 = l2_sq(&q, &o);
            assert!(true_l2 + 1e-4 >= sparse_l2, "L2 bound violated");

            let q_norm = dot(&q, &q).sqrt();
            let ip_lower = partition_score_lower(&q, q_norm, &c, radius, Metric::Ip);
            let true_ip_score = -dot(&q, &o);
            assert!(
                true_ip_score + 1e-4 >= ip_lower,
                "IP bound violated: {true_ip_score} < {ip_lower}"
            );

            let q_unit = crate::vector::cosine_unit(&q);
            let o_unit = crate::vector::cosine_unit(&o);
            let c_unit = crate::vector::cosine_unit(&c);
            let r_unit = l2_sq(&o_unit, &c_unit).sqrt();
            let cos_lower =
                partition_score_lower(q_unit.as_ref(), 1.0, c_unit.as_ref(), r_unit, Metric::Cos);
            let true_cos_score = -dot(q_unit.as_ref(), o_unit.as_ref());
            assert!(
                true_cos_score + 1e-4 >= cos_lower,
                "cosine bound violated: {} < {}",
                true_cos_score,
                cos_lower
            );
        }
    }
}
