use super::*;

/// `src/unit_test/storage/meta/entry/block_version_ut.cpp::SaveAndLoad`.
#[test]
fn save_and_load_roundtrip() {
    let mut v = BlockVersion::new(8192);
    v.append(10, 3);
    v.append(20, 9);
    v.delete(2, 30).unwrap();
    v.delete(5, 40).unwrap();
    let bytes = v.spill_to_file();
    let loaded = BlockVersion::load_from_file(&bytes).unwrap();
    assert_eq!(loaded.created, v.created);
    assert_eq!(loaded.deleted, v.deleted);
    assert_eq!(loaded.capacity(), 8192);
}

/// `SaveAndLoad2`: the file keeps the capacity, so a reopen sees the same
/// slot array even before the second append is applied.
#[test]
fn reopen_preserves_the_slot_array() {
    let mut first = BlockVersion::new(8192);
    first.append(10, 3);
    first.delete(2, 30).unwrap();
    first.delete(5, 40).unwrap();
    let bytes = first.spill_to_file();

    let mut reopened = BlockVersion::load_from_file(&bytes).unwrap();
    assert_eq!(reopened.row_count(10), 3);
    assert!(reopened.check_delete(2, 30));
    assert!(!reopened.check_delete(2, 29));
    reopened.append(20, 9);
    assert_eq!(reopened.total_rows(), 9);
    // Row 2 is deleted at 30, row 5 not before 40 → 8 of 9 visible at 30.
    assert_eq!(reopened.visible_row_count(30), 8);
}

/// `delete_test`: a double delete is rejected.
#[test]
fn delete_twice_is_rejected() {
    let mut v = BlockVersion::new(8192);
    v.delete(2, 30).unwrap();
    assert!(v.delete(2, 30).is_err());
}

/// `check_delete_test`.
#[test]
fn check_delete_compares_timestamps() {
    let mut v = BlockVersion::new(8192);
    v.delete(2, 30).unwrap();
    assert!(v.check_delete(2, 30));
    assert!(v.check_delete(2, 40));
    assert!(!v.check_delete(2, 29));
    assert!(!v.check_delete(3, 30));
    assert!(!v.check_delete(8193, 30));
}

/// `get_delete_ts_test`.
#[test]
fn get_delete_ts_returns_the_slot_range() {
    let mut v = BlockVersion::new(8192);
    v.delete(2, 30).unwrap();
    v.delete(5, 40).unwrap();
    assert_eq!(v.get_delete_ts(2, 4), vec![30, 0, 0, 40]);
}

#[test]
fn append_then_visibility() {
    let mut v = BlockVersion::new(8);
    v.append(10, 3);
    assert_eq!(v.total_rows(), 3);
    assert_eq!(v.row_count(9), 0);
    assert_eq!(v.row_count(10), 3);
    assert_eq!(v.visible_row_count(9), 0);
    assert_eq!(v.visible_row_count(10), 3);
}

#[test]
fn delete_respects_snapshot() {
    let mut v = BlockVersion::new(8);
    v.append(10, 3);
    v.delete(1, 20).unwrap();
    // A reader before the delete still sees all three rows.
    assert_eq!(v.visible_row_count(15), 3);
    // A reader after it sees two.
    assert_eq!(v.visible_row_count(20), 2);
}

#[test]
fn rollback_delete_restores_row() {
    let mut v = BlockVersion::new(8);
    v.append(10, 2);
    v.delete(0, 20).unwrap();
    v.rollback_delete(0);
    assert_eq!(v.visible_row_count(20), 2);
}

#[test]
fn update_is_delete_plus_append() {
    let mut v = BlockVersion::new(8);
    v.append(10, 2); // rows 0,1
    v.delete(1, 20).unwrap(); // delete row 1
    v.append(20, 3); // append the replacement as row 2
    assert_eq!(v.total_rows(), 3);
    assert_eq!(v.visible_row_count(20), 2); // rows 0 and 2
    assert_eq!(v.row_create_ts(2), 20);
    assert_eq!(v.row_create_ts(0), 10);
}

#[test]
fn commit_append_rewrites_the_pending_timestamp() {
    let mut v = BlockVersion::new(4);
    v.append(7, 1);
    v.commit_append(7, 11);
    assert_eq!(v.row_create_ts(0), 11);
    assert_eq!(v.latest_change_ts(), 11);
}

/// The fixture every checkpoint test starts from: three appends and two
/// deletes, one of which is below and one above the checkpoint.
fn checkpoint_fixture() -> BlockVersion {
    let mut v = BlockVersion::new(8);
    v.append(10, 3);
    v.append(20, 9);
    v.append(30, 12);
    v.delete(2, 30).unwrap();
    v.delete(5, 40).unwrap();
    v
}

/// C++ `BlockVersion::SaveToFile(checkpoint_ts, file_handle)`: the appends
/// above the checkpoint are trimmed and the future deletes are zeroed,
/// in the reference's exact byte layout.
#[test]
fn save_to_file_prunes_above_the_checkpoint() {
    let v = checkpoint_fixture();
    let (bytes, unchanged) = v.save_to_file(25);
    assert!(!unchanged, "the file was pruned");

    // u16 create count, 2 × (u64 ts, i64 rows), u16 capacity, 8 × u64.
    assert_eq!(bytes.len(), 2 + 2 * 16 + 2 + 8 * 8);
    let mut expected = Vec::new();
    expected.extend_from_slice(&2u16.to_le_bytes());
    for (ts, rows) in [(10u64, 3i64), (20, 9)] {
        expected.extend_from_slice(&ts.to_le_bytes());
        expected.extend_from_slice(&rows.to_le_bytes());
    }
    expected.extend_from_slice(&8u16.to_le_bytes());
    expected.extend_from_slice(&[0u8; 8 * 8]);
    assert_eq!(bytes, expected);

    let pruned = BlockVersion::load_from_file(&bytes).unwrap();
    assert_eq!(pruned.created.len(), 2);
    assert_eq!(pruned.capacity(), 8);
    assert_eq!(pruned.total_rows(), 9);
    // Delete timestamps above the checkpoint are dropped.
    assert!(!pruned.check_delete(2, 1000));
    assert!(!pruned.check_delete(5, 1000));
}

/// A checkpoint that covers every append and delete leaves the file
/// identical to the spill form and reports "not modified".
#[test]
fn save_to_file_at_the_checkpoint_equals_the_spill_form() {
    let v = checkpoint_fixture();
    let (bytes, unchanged) = v.save_to_file(40);
    assert!(unchanged);
    assert_eq!(bytes, v.spill_to_file());

    let (bytes, unchanged) = v.save_to_file(0);
    assert!(!unchanged);
    let pruned = BlockVersion::load_from_file(&bytes).unwrap();
    assert!(pruned.created.is_empty());
    assert_eq!(pruned.total_rows(), 0);
    assert_eq!(pruned.capacity(), 8);
}

/// C++ `BlockVersion::GetCommitRowCount`.
#[test]
fn commit_row_count_returns_the_batch_range() {
    let v = checkpoint_fixture();
    assert_eq!(v.commit_row_count(10), (0, 3));
    assert_eq!(v.commit_row_count(20), (3, 6));
    assert_eq!(v.commit_row_count(30), (9, 3));
    // Committed rows a reader at `begin_ts` cannot see yet.
    assert_eq!(v.row_count(25), 9);
    assert_eq!(v.row_count(25) + v.commit_row_count(30).1 as usize, 12);
    // No batch at that timestamp, and the "no commit ts" sentinel.
    assert_eq!(v.commit_row_count(15), (0, 0));
    assert_eq!(v.commit_row_count(TxnTimeStamp::MAX), (0, 0));
}

/// C++ `BlockVersion::RestoreFromSnapshot(commit_ts)`.
#[test]
fn restore_from_snapshot_collapses_appends() {
    let mut v = checkpoint_fixture();
    v.restore_from_snapshot(100);
    assert_eq!(v.created.len(), 1);
    assert_eq!(v.row_count(99), 0);
    assert_eq!(v.row_count(100), 12);
    assert_eq!(v.get_delete_ts(0, 8), vec![0, 0, 100, 0, 0, 100, 0, 0]);
    assert_eq!(v.latest_change_ts(), 100);
    assert_eq!(v.visible_row_count(100), 10);
}

/// An empty block restores to a single zero-row batch.
#[test]
fn restore_from_snapshot_of_an_empty_block() {
    let mut v = BlockVersion::new(4);
    v.restore_from_snapshot(7);
    assert_eq!(v.total_rows(), 0);
    assert_eq!(v.row_count(7), 0);
    assert_eq!(v.latest_change_ts(), 7);
}
