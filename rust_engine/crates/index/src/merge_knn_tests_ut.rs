use super::*;

fn row(segment: u32, offset: u32) -> RowID {
    ((segment as u64) << 32) | offset as u64
}

#[test]
fn merges_segments_into_the_global_top_k() {
    let mut merge = MergeKnn::new(1, 3, Compare::Max, None);
    merge.begin();
    merge.search(0, &[(0.1, row(0, 10)), (0.5, row(0, 11))]);
    merge.search(
        0,
        &[(0.05, row(1, 20)), (0.4, row(1, 21)), (0.9, row(1, 22))],
    );
    merge.end();
    assert_eq!(
        merge.ids_by_idx(0),
        vec![row(1, 20), row(0, 10), row(1, 21)]
    );
    assert_eq!(merge.distances_by_idx(0), vec![0.05, 0.1, 0.4]);
    assert_eq!(merge.get_size(0), 3);
    assert_eq!(merge.total_input_count(), 5);
}

#[test]
fn ties_drop_the_larger_row_id() {
    let mut merge = MergeKnn::new(1, 2, Compare::Max, None);
    merge.begin();
    merge.search(0, &[(1.0, 5), (1.0, 3), (1.0, 9)]);
    merge.end();
    // Row 9 is the larger id, so it is the worst of three equal distances.
    assert_eq!(merge.ids_by_idx(0), vec![3, 5]);
}

#[test]
fn threshold_is_applied_against_the_stored_distance() {
    let mut dist = MergeKnn::new(1, 4, Compare::Max, Some(0.5));
    dist.begin();
    dist.search(0, &[(0.4, 1), (0.6, 2)]);
    dist.end();
    assert_eq!(dist.ids_by_idx(0), vec![1]);

    // Cosine / inner product store negated distances and keep the largest.
    let mut sim = MergeKnn::new(1, 4, Compare::Min, Some(-0.9));
    sim.begin();
    sim.search(0, &[(-0.95, 1), (-0.5, 2)]);
    sim.end();
    assert_eq!(sim.ids_by_idx(0), vec![2]);
    assert_eq!(sim.distances_by_idx(0), vec![-0.5]);
}

#[test]
fn queries_have_independent_slots() {
    let mut merge = MergeKnn::new(2, 1, Compare::Max, None);
    merge.begin();
    merge.add_result(0, 0.2, row(0, 1));
    merge.add_result(0, 0.1, row(0, 2));
    merge.add_result(1, 0.3, row(0, 3));
    merge.add_result(1, 0.4, row(0, 4));
    merge.end();
    assert_eq!(merge.ids_by_idx(0), vec![row(0, 2)]);
    assert_eq!(merge.ids_by_idx(1), vec![row(0, 3)]);
    assert_eq!(merge.unique_ids(), vec![row(0, 2), row(0, 3)]);
}

#[test]
fn end_without_sort_keeps_every_candidate() {
    let mut merge = MergeKnn::new(1, 3, Compare::Max, None);
    merge.begin();
    merge.search(0, &[(0.3, row(0, 1)), (0.1, row(0, 2)), (0.2, row(0, 3))]);
    merge.end_without_sort();
    let mut ids = merge.ids_by_idx(0);
    ids.sort();
    assert_eq!(ids, vec![row(0, 1), row(0, 2), row(0, 3)]);
    assert_eq!(merge.get_size(0), 3);
}

#[test]
fn cosine_merge_sorts_best_first() {
    let mut merge = MergeKnn::new(1, 2, Compare::Min, None);
    merge.begin();
    // Cosine arrives as `cos - 1` (similarity - 1): larger is better.
    merge.search(
        0,
        &[(-0.2, row(0, 1)), (-0.8, row(0, 2)), (-0.5, row(0, 3))],
    );
    merge.end();
    assert_eq!(merge.ids_by_idx(0), vec![row(0, 1), row(0, 3)]);
    assert_eq!(merge.distances_by_idx(0), vec![-0.2, -0.5]);
}
