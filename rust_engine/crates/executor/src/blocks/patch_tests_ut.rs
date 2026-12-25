use super::*;

#[test]
fn visibility_follows_commit_ts() {
    let mut j = PatchJournal::new();
    j.put(7, 100, Value::Int(1), 10);
    j.put(7, 100, Value::Int(2), 20);
    assert_eq!(j.get(7, 100, 5), None);
    assert_eq!(j.get(7, 100, 10), Some(&Value::Int(1)));
    assert_eq!(j.get(7, 100, 19), Some(&Value::Int(1)));
    assert_eq!(j.get(7, 100, 20), Some(&Value::Int(2)));
    // Another column of the same row is independent.
    assert_eq!(j.get(7, 101, 20), None);
    // Another row is independent.
    assert_eq!(j.get(8, 100, 20), None);
}

#[test]
fn a_later_update_of_the_same_cell_keeps_the_earlier_version() {
    let mut j = PatchJournal::new();
    j.put(3, 9, Value::Int(1), 10);
    j.put(3, 9, Value::Int(2), 20);
    // A reader between the two commits sees the first update, and one at
    // the second commit's ts sees the second.
    assert_eq!(j.get(3, 9, 15), Some(&Value::Int(1)));
    assert_eq!(j.get(3, 9, 20), Some(&Value::Int(2)));
    // A re-applied frame (same ts) replaces rather than duplicates.
    j.put(3, 9, Value::Int(2), 20);
    assert_eq!(j.row_cells(3).unwrap().len(), 2);
    assert_eq!(j.max_ts(), 20);

    // 100 updates keep 100 versions until a fold collapses them to one.
    let mut j = PatchJournal::new();
    for k in 1..=100u64 {
        j.put(3, 9, Value::Int(k as i64), k * 2);
    }
    assert_eq!(j.row_cells(3).unwrap().len(), 100);
    assert_eq!(j.max_ts(), 200);
    assert_eq!(j.get(3, 9, u64::MAX), Some(&Value::Int(100)));
    assert_eq!(j.fold_rows(&[3], 198), 99);
    assert_eq!(j.row_cells(3).unwrap().len(), 1);
    assert_eq!(j.get(3, 9, 198), None);
    assert_eq!(j.get(3, 9, u64::MAX), Some(&Value::Int(100)));
}

#[test]
fn fold_keeps_cells_newer_than_the_watermark() {
    let mut j = PatchJournal::new();
    j.put(1, 5, Value::Int(10), 4);
    j.put(2, 5, Value::Int(20), 8);
    let mut folded = Vec::new();
    j.for_each_folded(5, |row, ts| folded.push((row, ts)));
    assert_eq!(folded, vec![(1, 4)]);
    assert_eq!(j.fold_rows(&[1, 2], 5), 1);
    assert_eq!(j.get(1, 5, u64::MAX), None);
    assert_eq!(j.get(2, 5, u64::MAX), Some(&Value::Int(20)));
    assert!(j.has_column(5));
    assert_eq!(j.fold_rows(&[2], 5), 0);
    assert_eq!(j.fold_rows(&[2], 8), 1);
    assert!(j.is_empty());
    assert!(!j.has_column(5));
}

#[test]
fn bytes_follow_puts_replacements_and_folds() {
    let mut j = PatchJournal::new();
    assert_eq!(j.bytes(), 0);
    let one = cell_bytes(&Value::Int(1));
    j.put(1, 5, Value::Int(1), 10);
    assert_eq!(j.bytes(), one);
    // A same-ts replacement swaps the charge, not adds it.
    j.put(1, 5, Value::Str("abcdef".into()), 10);
    let long = cell_bytes(&Value::Str("abcdef".into()));
    assert_eq!(j.bytes(), long);
    j.put(1, 5, Value::Str("ab".into()), 10);
    let short = cell_bytes(&Value::Str("ab".into()));
    assert_eq!(j.bytes(), short);
    assert!(long > short && short > 0);
    // A new version adds; folding it frees exactly its charge.
    j.put(2, 5, Value::Int(3), 20);
    assert_eq!(j.bytes(), short + one);
    assert_eq!(j.fold_rows(&[2], 20), 1);
    assert_eq!(j.bytes(), short);
    assert_eq!(j.prune_rows(|row| row == 99), 1);
    assert_eq!(j.bytes(), 0);
    assert_eq!(j.bytes(), 0);
    j.put(4, 5, Value::Int(1), 30);
    assert!(j.bytes() > 0);
    j.clear();
    assert_eq!(j.bytes(), 0);
}

#[test]
fn prune_drops_retired_segments() {
    let mut j = PatchJournal::new();
    j.put((1u64 << 32) | 3, 1, Value::Int(1), 6);
    j.put((2u64 << 32) | 4, 1, Value::Int(2), 8);
    assert_eq!(j.prune_rows(|row| row >> 32 == 2), 1);
    assert_eq!(j.get((1u64 << 32) | 3, 1, u64::MAX), None);
    assert_eq!(j.get((2u64 << 32) | 4, 1, u64::MAX), Some(&Value::Int(2)));
    assert_eq!(j.max_ts(), 8);
}
