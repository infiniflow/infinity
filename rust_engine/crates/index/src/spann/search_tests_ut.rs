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
