use super::*;
use tempfile::tempdir;

/// C++: `kv_store_ut.cpp:29` (`kv_store0`).
///
/// Get-miss, Put/Get, numeric Merge (`"1"` + `"2"` = `"3"`), Delete and
/// Destroy.
#[test]
fn kv_store0() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("rocksdb_transaction_example");
    let store = KVStore::open(&path).unwrap();

    assert!(store.get("key1").is_err());

    store.put("key1", "1").unwrap();
    assert_eq!(store.get("key1").unwrap(), b"1");

    store.merge("key1", "2").unwrap();
    assert_eq!(store.get("key1").unwrap(), b"3");

    store.delete("key1").unwrap();
    assert!(store.get("key1").is_err());

    drop(store);
    KVStore::destroy(&path).unwrap();
    assert!(!path.exists());
}

/// C++: `kv_store_ut.cpp:65` (`DISABLED_SLOW_kv_store1`).
///
/// Multi-version transactions: uncommitted writes are invisible, a second
/// writer of a key locked by another live transaction gets `Resource
/// busy`, a write to a key changed after the snapshot conflicts, rejected
/// writes are skipped at commit, and rollback discards.
#[test]
#[ignore = "slow: C++ TestTxnKVStoreTest.DISABLED_SLOW_kv_store1"]
fn kv_store1_multi_version_transactions() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("rocksdb_transaction_example");
    let store = KVStore::open(&path).unwrap();
    let mut instance1 = store.get_instance();

    assert!(instance1.get("abc").is_err());
    instance1.put("abc", "def").unwrap();

    let mut instance2 = store.get_instance();
    assert!(instance2.get("abc").is_err());
    instance2.put("xyz", "zzz").unwrap();
    assert!(instance2.put("abc", "def").is_err());

    assert_eq!(instance2.get("xyz").unwrap(), b"zzz");

    let mut instance4 = store.get_instance();

    instance1.commit().unwrap();
    instance2.commit().unwrap();

    let error = instance4.put("abc", "xxx").unwrap_err();
    assert!(error.to_string().contains("Resource busy"), "{error}");
    instance4.rollback().unwrap();

    let mut instance3 = store.get_instance();
    assert_eq!(instance3.get("xyz").unwrap(), b"zzz");
    assert_eq!(instance3.get("abc").unwrap(), b"def");
    instance3.commit().unwrap();

    drop((instance1, instance2, instance3, instance4));
    drop(store);
    KVStore::destroy(&path).unwrap();
}

/// C++: `kv_store_ut.cpp:141` (`kv_store2`).
///
/// A transaction commit does not write the WAL. Without `Flush` it is lost
/// on reopen; with `Flush` it survives.
#[test]
fn kv_store2_disable_wal() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("rocksdb_transaction_example");

    {
        let store = KVStore::open(&path).unwrap();
        let mut instance = store.get_instance();
        assert!(instance.get("abc").is_err());
        instance.put("abc", "def").unwrap();
        instance.commit().unwrap();
    }
    {
        let store = KVStore::open(&path).unwrap();
        assert!(store.get("abc").is_err());
    }
    KVStore::destroy(&path).unwrap();

    {
        let store = KVStore::open(&path).unwrap();
        let mut instance = store.get_instance();
        assert!(instance.get("abc").is_err());
        instance.put("abc", "def").unwrap();
        instance.commit().unwrap();
        store.flush().unwrap();
    }
    {
        let store = KVStore::open(&path).unwrap();
        let mut instance = store.get_instance();
        assert_eq!(instance.get("abc").unwrap(), b"def");
        instance.commit().unwrap();
    }
    drop(KVStore::destroy(&path));
}

/// C++: `kv_store_ut.cpp:209` (`kv_store3`).
///
/// Snapshot-isolated iterator: an iterator opened on an instance that was
/// created before another instance committed keeps the old view.
#[test]
fn kv_store3_snapshot_isolated_iterator() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("rocksdb_transaction_example");
    let store = KVStore::open(&path).unwrap();

    {
        let mut instance1 = store.get_instance();
        assert!(instance1.get("abc").is_err());
        instance1.put("db|db1|10", "10").unwrap();
        instance1.commit().unwrap();

        let mut instance2 = store.get_instance();
        let mut instance1 = store.get_instance();

        instance1.delete("db|db1|10").unwrap();
        instance1.put("db|db1|20", "20").unwrap();
        instance1.commit().unwrap();

        let prefix = "db|db1|";
        let mut iter = instance2.iterator().unwrap();
        iter.seek(prefix);
        let mut seen = Vec::new();
        while iter.valid() && iter.key().starts_with(prefix.as_bytes()) {
            seen.push((
                String::from_utf8(iter.key().to_vec()).unwrap(),
                String::from_utf8(iter.value().to_vec()).unwrap(),
            ));
            iter.next();
        }
        assert_eq!(seen, vec![("db|db1|10".to_string(), "10".to_string())]);
        instance2.commit().unwrap();
    }

    drop(store);
    KVStore::destroy(&path).unwrap();
}

/// C++: `kv_store_ut.cpp:263` (`kv_store4`).
///
/// `CreateBackup` / `Destroy` / `RestoreFromBackup` round-trips both the
/// prefix-iterated pairs and a point read.
#[test]
fn kv_store4_backup_restore() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("rocksdb_transaction_example");
    let backup_path = dir.path().join("rocksdb_example_backup");

    {
        let store = KVStore::open(&path).unwrap();
        let mut instance = store.get_instance();
        instance.put("db|db1|10", "10").unwrap();
        instance.put("abc", "def").unwrap();
        instance.commit().unwrap();
        store.flush().unwrap();

        let files = store.create_backup(&backup_path).unwrap();
        assert!(!files.is_empty(), "backup contains no files");
    }
    KVStore::destroy(&path).unwrap();

    KVStore::restore_from_backup(&backup_path, &path).unwrap();
    let store = KVStore::open(&path).unwrap();
    {
        let mut instance = store.get_instance();
        let prefix = "db|db1|";
        let mut iter = instance.iterator().unwrap();
        iter.seek(prefix);
        let mut seen = Vec::new();
        while iter.valid() && iter.key().starts_with(prefix.as_bytes()) {
            seen.push((
                String::from_utf8(iter.key().to_vec()).unwrap(),
                String::from_utf8(iter.value().to_vec()).unwrap(),
            ));
            iter.next();
        }
        assert_eq!(seen, vec![("db|db1|10".to_string(), "10".to_string())]);
        assert_eq!(instance.get("abc").unwrap(), b"def");
        instance.commit().unwrap();
    }
    drop(store);
    KVStore::destroy(&path).unwrap();
}

/// C++: `kv_store_ut.cpp:329` (`kv_store5`).
///
/// Raw transaction snapshot plus iterator lower/upper bounds: seeking
/// `key` under `[key1, key4)` visits `key1`..`key3` only.
#[test]
fn kv_store5_transaction_snapshot_iterator_bounds() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("rocksdb_two_phases_transaction");

    {
        let store = KVStore::open(&path).unwrap();
        let mut txn1 = store.get_instance();
        for i in 1..=5 {
            txn1.put(&format!("key{i}"), &format!("value{i}")).unwrap();
        }
        txn1.commit().unwrap();

        let mut txn2 = store.get_instance();
        let mut iter = txn2
            .iterator_with_bounds(Some("key1"), Some("key4"))
            .unwrap();
        iter.seek("key");
        let mut seen = Vec::new();
        while iter.valid() && iter.key().starts_with(b"key") {
            seen.push(String::from_utf8(iter.key().to_vec()).unwrap());
            iter.next();
        }
        assert_eq!(
            seen,
            vec!["key1".to_string(), "key2".to_string(), "key3".to_string()]
        );
        txn2.commit().unwrap();
    }

    KVStore::destroy(&path).unwrap();
}

/// C++: `kv_store_ut.cpp:504` (`wal`).
///
/// A WAL-disabled direct put is lost on reopen without a flush, while a
/// WAL-enabled put survives because it is flushed to the WAL.
#[test]
fn wal_disabled_put_is_lost_without_flush() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("rocksdb_wal");

    {
        let store = KVStore::open(&path).unwrap();
        store.put("foo1", "bar1").unwrap();
        store.put_with_options("foo2", "bar2", false).unwrap();
    }

    let store = KVStore::open(&path).unwrap();
    assert!(store.get("foo1").is_err());
    assert_eq!(store.get("foo2").unwrap(), b"bar2");
    drop(store);
    KVStore::destroy(&path).unwrap();
}

/// C++: `kv_store_ut.cpp:538` (`txn_conflict_same_key_snapshot_isolation`).
///
/// Two transactions share snapshot T0; B commits first. A keeps reading
/// the old snapshot, its write of the same key is rejected, and A's commit
/// therefore leaves B's value in place.
#[test]
fn txn_conflict_same_key_snapshot_isolation() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("rocksdb_snapshot_isolation");
    let store = KVStore::open(&path).unwrap();

    let key = "seg|2|0|0|first_delete_ts";
    let mut txn_a = store.get_instance();
    let mut txn_b = store.get_instance();

    assert!(txn_a.get(key).is_err());

    txn_b.put(key, "14").unwrap();
    txn_b.commit().unwrap();

    assert!(txn_a.get(key).is_err());

    let error = txn_a.put(key, "16").unwrap_err();
    assert!(error.to_string().contains("Resource busy"), "{error}");
    txn_a.commit().unwrap();

    {
        let mut verify = store.get_instance();
        assert_eq!(verify.get(key).unwrap(), b"14");
        verify.commit().unwrap();
    }

    drop(store);
    KVStore::destroy(&path).unwrap();
}
