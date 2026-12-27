use super::*;
use crate::catalog_format;

#[test]
fn put_get_delete_and_prefix_scan() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RocksMetaStore::open(tmp.path()).unwrap();

    // Use the C++ key spellings so the bytes match a C++-written catalog.
    let db_id = catalog_format::catalog_db_key("default_db", 1);
    store.put(db_id.as_bytes(), b"1").unwrap();
    assert_eq!(store.get(db_id.as_bytes()).unwrap(), Some(b"1".to_vec()));

    let table = catalog_format::catalog_table_key("1", "t", 2);
    store.put(table.as_bytes(), b"9").unwrap();
    let prefix = catalog_format::catalog_table_prefix("1", "t");
    let scanned = store.scan_prefix(prefix.as_bytes()).unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].0, table.as_bytes());

    store.delete(db_id.as_bytes()).unwrap();
    assert_eq!(store.get(db_id.as_bytes()).unwrap(), None);
}

#[test]
fn atomic_write_is_all_or_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RocksMetaStore::open(tmp.path()).unwrap();
    store
        .atomic_write(&[
            (b"a".to_vec(), b"1".to_vec()),
            (b"b".to_vec(), b"2".to_vec()),
        ])
        .unwrap();
    assert_eq!(store.get(b"a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(store.get(b"b").unwrap(), Some(b"2".to_vec()));
}

#[test]
fn scan_prefix_is_key_ordered() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RocksMetaStore::open(tmp.path()).unwrap();
    for n in ["9", "10", "1"] {
        let key = catalog_format::catalog_segment_key("1", "2", n.parse().unwrap());
        store.put(key.as_bytes(), b"x").unwrap();
    }
    let prefix = catalog_format::catalog_segment_prefix("1", "2");
    let keys: Vec<String> = store
        .scan_prefix(prefix.as_bytes())
        .unwrap()
        .into_iter()
        .map(|(k, _)| String::from_utf8_lossy(&k).to_string())
        .collect();
    // Decimal ids sort lexicographically, exactly as the C++ engine's do.
    assert_eq!(
        keys,
        vec![
            "catalog|seg|1|2|1",
            "catalog|seg|1|2|10",
            "catalog|seg|1|2|9"
        ]
    );
}

#[test]
fn survives_reopen_after_flush() {
    let tmp = tempfile::tempdir().unwrap();
    {
        let store = RocksMetaStore::open(tmp.path()).unwrap();
        store.put(b"k", b"v").unwrap();
        store.flush().unwrap();
    }
    let store = RocksMetaStore::open(tmp.path()).unwrap();
    assert_eq!(store.get(b"k").unwrap(), Some(b"v".to_vec()));
}
