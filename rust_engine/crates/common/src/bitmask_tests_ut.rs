use super::*;

#[test]
fn the_all_true_flag_survives_a_clear_and_a_merge() {
    let mut mask = Bitmask::all_true(10);
    assert!(mask.is_all_true());
    assert_eq!(mask.count_true(), 10);
    mask.set_false(3);
    assert!(!mask.is_all_true());
    assert_eq!(mask.count_true(), 9);
    assert!(!mask.is_true(3));
    // Clearing the last false bit brings the shortcut back.
    mask.set_true(3);
    assert!(mask.is_all_true());
    assert_eq!(mask.count_true(), 10);
}

#[test]
fn a_bit_outside_the_universe_is_never_true() {
    let mut mask = Bitmask::all_true(4);
    assert!(!mask.is_true(4));
    assert!(!mask.is_true(u32::MAX));
    // And writing one does not grow the universe.
    mask.set_true(9);
    assert_eq!(mask.count(), 4);
    assert_eq!(mask.count_true(), 4);
}

#[test]
fn merge_and_and_merge_or_match_the_reference() {
    let mut a = Bitmask::all_false(8);
    a.set_true(1);
    a.set_true(2);
    let mut b = Bitmask::all_false(8);
    b.set_true(2);
    b.set_true(3);

    let mut and = a.clone();
    and.merge_and(&b);
    assert_eq!(and.iter().collect::<Vec<_>>(), vec![2]);

    let mut or = a.clone();
    or.merge_or(&b);
    assert_eq!(or.iter().collect::<Vec<_>>(), vec![1, 2, 3]);

    // `all_true` is the identity for `&` and the annihilator for `|`.
    let mut with_true = Bitmask::all_true(8);
    with_true.merge_and(&a);
    assert_eq!(with_true, a);
    let mut or_true = a.clone();
    or_true.merge_or(&Bitmask::all_true(8));
    assert!(or_true.is_all_true());
}

#[test]
fn a_merge_across_universes_leaves_the_receiver_untouched() {
    // The reference aborts here (`RoaringBitmap::MergeAnd: ... different
    // sizes`). A release build must not import the other bitmap's universe:
    // that made `count` name 1 while `values` held rows 1 and 2, so
    // `count_false` underflowed and `iter` emitted rows outside the range.
    let mut a = Bitmask::all_false(1);
    let mut wider = Bitmask::all_false(3);
    wider.set_true(1);
    wider.set_true(2);

    let before = a.clone();
    a.merge_or(&wider);
    assert_eq!(a, before);
    assert_eq!(a.count(), 1);
    assert_eq!(a.count_true(), 0);
    assert_eq!(a.count_false(), 1);
    assert_eq!(a.iter().collect::<Vec<_>>(), Vec::<u32>::new());

    // The same for `&`, including the all-true shortcut in the receiver -
    // it clones `other` and would carry its count along.
    let mut all_true = Bitmask::all_true(1);
    all_true.merge_and(&wider);
    assert_eq!(all_true, Bitmask::all_true(1));
}

#[test]
fn a_run_of_row_ids_compresses_to_a_fraction_of_a_hash_set() {
    // 980 consecutive deletions: the shape `DELETE FROM t WHERE id < 980`
    // produces, and the reason the reference uses roaring here.
    let mut rows: RowBitmap = (0..980u64).collect();
    // `RunOptimize()`: the caller does this once the set is finished, which
    // is where the reference calls it too (`common_query_filter_impl.cpp:238`).
    rows.run_optimize();
    assert_eq!(rows.len(), 980);
    assert!(rows.contains(0));
    assert!(rows.contains(979));
    assert!(!rows.contains(980));
    assert!(
        rows.mem_usage() < 200,
        "a run container should hold this in tens of bytes, got {}",
        rows.mem_usage()
    );
}

#[test]
fn row_ids_from_several_segments_never_widen_each_other() {
    let mut rows = RowBitmap::new();
    rows.extend((0..5u64).collect::<Vec<_>>());
    // Segment 3, offset 7.
    rows.insert((3u64 << 32) | 7);
    assert_eq!(rows.len(), 6);
    assert!(rows.contains((3u64 << 32) | 7));
    assert!(!rows.contains(3u64 << 32));
    assert_eq!(rows.to_vec(), vec![0, 1, 2, 3, 4, (3u64 << 32) | 7]);
}
