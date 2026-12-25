use crate::metastore_rocks::RocksMetaStore;
use crate::MetaStore;
use tempfile::tempdir;

fn open() -> (tempfile::TempDir, RocksMetaStore) {
    let dir = tempdir().unwrap();
    let s = RocksMetaStore::open(dir.path()).unwrap();
    (dir, s)
}

#[test]
fn put_get_delete() {
    let (_d, s) = open();
    assert_eq!(s.get(b"a").unwrap(), None);
    s.put(b"a", b"1").unwrap();
    assert_eq!(s.get(b"a").unwrap(), Some(b"1".to_vec()));
    s.delete(b"a").unwrap();
    assert_eq!(s.get(b"a").unwrap(), None);
}

#[test]
fn atomic_write_is_all_or_nothing() {
    let (_d, s) = open();
    s.atomic_write(&[
        (b"k1".to_vec(), b"v1".to_vec()),
        (b"k2".to_vec(), b"v2".to_vec()),
    ])
    .unwrap();
    assert_eq!(s.get(b"k1").unwrap(), Some(b"v1".to_vec()));
    assert_eq!(s.get(b"k2").unwrap(), Some(b"v2".to_vec()));
}

/// C++: `KVInstance::Put` + `KVInstance::Delete` + `Commit` — one DDL
/// commit carries the new entries *and* the removals.
#[test]
fn atomic_batch_carries_puts_and_deletes_in_one_commit() {
    let (_d, s) = open();
    s.put(b"tbl:1:old_a", b"x").unwrap();
    s.put(b"tbl:1:old_b", b"y").unwrap();
    s.put(b"tbl:1:keep", b"z").unwrap();

    s.atomic_batch(&[
        (b"tbl:1:old_a".to_vec(), None),
        (b"tbl:1:old_b".to_vec(), None),
        (b"tbl:1:new".to_vec(), Some(b"n".to_vec())),
        (b"tbl:1:keep".to_vec(), Some(b"z2".to_vec())),
    ])
    .unwrap();

    assert_eq!(s.get(b"tbl:1:old_a").unwrap(), None);
    assert_eq!(s.get(b"tbl:1:old_b").unwrap(), None);
    assert_eq!(s.get(b"tbl:1:new").unwrap(), Some(b"n".to_vec()));
    assert_eq!(s.get(b"tbl:1:keep").unwrap(), Some(b"z2".to_vec()));
    assert_eq!(s.count_prefix(b"tbl:1:").unwrap(), 2);
}

/// Deleting a key that does not exist is a no-op, not an error.
#[test]
fn atomic_batch_tolerates_missing_deletes() {
    let (_d, s) = open();
    s.atomic_batch(&[
        (b"absent".to_vec(), None),
        (b"k".to_vec(), Some(b"v".to_vec())),
    ])
    .unwrap();
    assert_eq!(s.get(b"k").unwrap(), Some(b"v".to_vec()));
}

#[test]
fn atomic_batch_empty_is_a_noop() {
    let (_d, s) = open();
    s.atomic_batch(&[]).unwrap();
    assert!(s.scan_prefix(b"").unwrap().is_empty());
}

/// C++ `kv_store_ut.cpp:29`: `Put("1")` then `Merge("2")` reads back `"3"`
/// (the numeric `String2UInt64AddOperator`).
#[test]
fn merge_accumulates_u64_values() {
    let (_d, s) = open();
    s.put(b"counter", b"1").unwrap();
    assert_eq!(s.merge(b"counter", 2).unwrap(), 3);
    assert_eq!(s.get(b"counter").unwrap(), Some(b"3".to_vec()));
    assert_eq!(s.merge(b"counter", 7).unwrap(), 10);
    assert_eq!(s.get(b"counter").unwrap(), Some(b"10".to_vec()));
    // A missing key merges against zero.
    assert_eq!(s.merge(b"fresh", 5).unwrap(), 5);
    assert_eq!(s.get(b"fresh").unwrap(), Some(b"5".to_vec()));
    // The operand must be numeric, exactly as the reference's operator.
    s.put(b"text", b"abc").unwrap();
    assert!(s.merge(b"text", 1).is_err());
}

#[test]
fn scan_prefix_is_ordered() {
    let (_d, s) = open();
    s.put(b"tbl:2", b"b").unwrap();
    s.put(b"tbl:1", b"a").unwrap();
    s.put(b"other:1", b"x").unwrap();
    let got = s.scan_prefix(b"tbl:").unwrap();
    assert_eq!(
        got,
        vec![
            (b"tbl:1".to_vec(), b"a".to_vec()),
            (b"tbl:2".to_vec(), b"b".to_vec())
        ]
    );
}

#[test]
fn survives_reopen_after_flush() {
    let dir = tempdir().unwrap();
    {
        let s = RocksMetaStore::open(dir.path()).unwrap();
        s.put(b"persist", b"yes").unwrap();
        s.flush().unwrap();
    }
    let s = RocksMetaStore::open(dir.path()).unwrap();
    assert_eq!(s.get(b"persist").unwrap(), Some(b"yes".to_vec()));
}
