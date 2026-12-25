use super::*;

#[test]
fn the_all_true_mask_admits_everything_without_storing_anything() {
    let mask = RowMask::all_true();
    assert!(mask.is_all_true());
    assert!(mask.contains(0));
    assert!(mask.contains(u64::MAX));
    assert_eq!(mask.next_ge(12345), Some(12345));
    assert_eq!(mask.len(), None);
}

#[test]
fn an_explicit_mask_seeks_like_the_references_next_set_bit() {
    let mask = RowMask::from_rows([3u64, 9, 40].into_iter().collect());
    assert!(mask.contains(9));
    assert!(!mask.contains(10));
    assert_eq!(mask.next_ge(0), Some(3));
    assert_eq!(mask.next_ge(3), Some(3));
    assert_eq!(mask.next_ge(4), Some(9));
    assert_eq!(mask.next_ge(41), None);
    assert_eq!(mask.len(), Some(3));
}

#[test]
fn row_ids_of_several_segments_share_one_mask() {
    // The reference's `map<SegmentID, Bitmask>` is the treemap's own
    // partition map: segment 2 and segment 0 coexist without either
    // widening the other.
    let mut rows = RowBitmap::new();
    rows.insert(5);
    rows.insert((2u64 << 32) | 1);
    let mask = RowMask::from_rows(rows);
    assert!(mask.contains(5));
    assert!(mask.contains((2u64 << 32) | 1));
    assert!(!mask.contains(6));
    assert_eq!(mask.next_ge(1u64 << 32), Some((2u64 << 32) | 1));
}

#[test]
fn a_tombstone_hides_a_row_from_both_halves() {
    let mask = RowMask::from_rows((0..10u64).collect())
        .with_excluded(Some([1u64, 2, 3].into_iter().collect()));
    assert!(mask.contains(0));
    assert!(!mask.contains(2));
    assert_eq!(mask.len(), Some(7));
    assert_eq!(mask.next_ge(1), Some(4));
}

#[test]
fn a_delete_without_a_predicate_still_filters_the_probe() {
    // No predicate (the predicate half admits everything) but the table has
    // deletes: the mask is not `all_true`, and the tombstone still hides its
    // row. This is the case the port used to answer short, because the
    // probe had no filter to work with at all.
    let mask = RowMask::all_true().with_excluded(Some([5u64, 6].into_iter().collect()));
    assert!(!mask.is_all_true());
    assert!(mask.contains(4));
    assert!(!mask.contains(5));
    assert_eq!(mask.next_ge(0), Some(0));
    assert_eq!(mask.next_ge(5), Some(7));
    assert_eq!(mask.len(), None);
}

#[test]
fn a_seek_past_a_long_run_of_tombstones_does_not_restart_the_walk() {
    // The case the quadratic seek was reported on: 100k admitted rows, all
    // but the last 2k excluded. Every excluded row must cost one step of
    // the exclusion cursor, not a fresh scan from row 0.
    let mask =
        RowMask::from_rows((0..100_000u64).collect()).with_excluded(Some((0..98_000u64).collect()));
    assert_eq!(mask.next_ge(0), Some(98_000));
    assert_eq!(mask.next_ge(97_999), Some(98_000));
    assert_eq!(mask.next_ge(98_000), Some(98_000));
    assert_eq!(mask.next_ge(99_999), Some(99_999));
    assert_eq!(mask.next_ge(100_000), None);
}

#[test]
fn a_seek_over_an_exclusion_only_mask_steps_past_the_tombstones() {
    // `all_true` plus deletes: the predicate half admits everything, so the
    // seek walks the exclusion cursor rather than an admit cursor.
    let excluded: RowBitmap = (0..98_000u64).collect();
    let mask = RowMask::all_true().with_excluded(Some(excluded));
    assert_eq!(mask.next_ge(0), Some(98_000));
    assert_eq!(mask.next_ge(97_000), Some(98_000));
    assert_eq!(mask.next_ge(110_000), Some(110_000));
}

#[test]
fn a_sparse_admission_over_a_dense_tombstone_range_seeks_instead_of_stepping() {
    // Two admissions, ten million tombstones between them. Stepping the
    // exclusion cursor through the range would cost one step per tombstone
    // for an admission that sits far above it, so the admit walk re-seeks
    // per candidate.
    let mask = RowMask::from_rows([0u64, 10_000_000].into_iter().collect())
        .with_excluded(Some((0..10_000_000u64).collect()));
    assert_eq!(mask.next_ge(0), Some(10_000_000));
    assert_eq!(mask.next_ge(1), Some(10_000_000));
    assert_eq!(mask.next_ge(10_000_001), None);
}
