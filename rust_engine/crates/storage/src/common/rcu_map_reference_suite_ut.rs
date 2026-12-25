//! Ports of `src/unit_test/storage/common/test_rcu_multimap_ut.cpp`
//! (functional cases; the benchmark cases stay performance tests).

use super::*;

fn sorted(mut values: Vec<i32>) -> Vec<i32> {
    values.sort_unstable();
    values
}

/// C++: `RcuMultiMapTest.TestBasicInsertAndGet`.
#[test]
fn basic_insert_and_get() {
    let map: RcuMultiMap<String, i32> = RcuMultiMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    map.insert("key1".into(), 30);
    assert_eq!(sorted(map.get(&"key1".into(), true)), vec![10, 30]);
    assert_eq!(map.get(&"key2".into(), true), vec![20]);
    assert!(map.get(&"key3".into(), true).is_empty());
    assert!(map.size() > 0);
}

/// C++: `RcuMultiMapTest.TestLowercaseAliases` — the aliases map to the
/// same methods in Rust.
#[test]
fn lowercase_aliases() {
    let map: RcuMultiMap<String, i32> = RcuMultiMap::new();
    map.insert("test_key".into(), 100);
    map.insert("test_key".into(), 200);
    assert_eq!(sorted(map.get(&"test_key".into(), true)), vec![100, 200]);
}

/// C++: `RcuMultiMapTest.TestDelete`.
#[test]
fn delete() {
    let map: RcuMultiMap<String, i32> = RcuMultiMap::new();
    map.insert("key1".into(), 10);
    map.insert("key1".into(), 20);
    map.insert("key2".into(), 30);
    map.delete_value(&"key1".into(), &10);
    assert_eq!(map.get(&"key1".into(), true), vec![20]);
    map.delete(&"key2".into());
    assert!(map.get(&"key2".into(), true).is_empty());
    map.delete(&"key1".into());
    assert!(map.get(&"key1".into(), true).is_empty());
}

/// C++: `RcuMultiMapTest.TestGetAllValuesWithRef`.
#[test]
fn get_all_values_with_ref() {
    let map: RcuMultiMap<String, i32> = RcuMultiMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    map.insert("key3".into(), 30);
    let mut values = Vec::new();
    map.get_all_values_with_ref(&mut values);
    assert_eq!(sorted(values), vec![10, 20, 30]);
}

/// C++: `RcuMultiMapTest.TestGarbageCollection`.
#[test]
fn garbage_collection() {
    let map: RcuMultiMap<String, i32> = RcuMultiMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    map.delete(&"key1".into());
    map.check_gc(now_ms().saturating_sub(1000));
    assert_eq!(map.get(&"key2".into(), true), vec![20]);
}

/// C++: `RcuMultiMapTest.TestExpiredEntries`.
#[test]
fn expired_entries() {
    let map: RcuMultiMap<String, i32> = RcuMultiMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    let _ = map.get(&"key1".into(), true);
    std::thread::sleep(std::time::Duration::from_millis(10));
    let expired = map.check_expired(now_ms() + 1000);
    assert!(expired.len() <= 2);
}

/// C++: `RcuMultiMapTest.TestGetWithRcuTime`.
#[test]
fn get_with_rcu_time() {
    let map: RcuMultiMap<String, i32> = RcuMultiMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    assert_eq!(map.get_with_rcu_time(&"key1".into()), vec![10]);
    assert_eq!(map.get_with_rcu_time(&"key2".into()), vec![20]);
    assert!(map.get_with_rcu_time(&"key3".into()).is_empty());
}

/// C++: `RcuMultiMapTest.TestMultipleValuesPerKey`.
#[test]
fn multiple_values_per_key() {
    let map: RcuMultiMap<i32, i32> = RcuMultiMap::new();
    for i in 0..10 {
        map.insert(42, i * 10);
    }
    assert_eq!(
        sorted(map.get(&42, true)),
        vec![0, 10, 20, 30, 40, 50, 60, 70, 80, 90]
    );
}

/// C++: `RcuMultiMapTest.TestIntegerKeys`.
#[test]
fn integer_keys() {
    let map: RcuMultiMap<i32, i32> = RcuMultiMap::new();
    map.insert(1, 100);
    map.insert(2, 200);
    map.insert(3, 300);
    assert_eq!(map.get(&1, true), vec![100]);
    assert_eq!(map.get(&2, true), vec![200]);
    assert_eq!(map.get(&3, true), vec![300]);
}

/// C++: `RcuMultiMapTest.TestEmptyMap`.
#[test]
fn empty_map() {
    let map: RcuMultiMap<String, i32> = RcuMultiMap::new();
    assert!(map.get(&"nonexistent".into(), true).is_empty());
    let mut all_values = Vec::new();
    map.get_all_values_with_ref(&mut all_values);
    assert!(all_values.is_empty());
    map.delete(&"nonexistent".into());
}

/// C++: `RcuMultiMapTest.TestStressInsertAndRetrieve`.
#[test]
fn stress_insert_and_retrieve() {
    let map: RcuMultiMap<i32, i32> = RcuMultiMap::new();
    let num_operations = 20;
    for i in 0..num_operations {
        map.insert(i % 5, i);
    }
    let mut total = 0;
    for key in 0..5 {
        let values = map.get(&key, true);
        assert!(!values.is_empty());
        total += values.len();
    }
    assert_eq!(total, num_operations as usize);
    assert!(map.size() > 0);
}

/// C++: `RcuMultiMapTest.TestDeleteFunctionality`.
#[test]
fn delete_functionality() {
    let map: RcuMultiMap<String, i32> = RcuMultiMap::new();
    map.insert("test_key".into(), 42);
    map.insert("test_key".into(), 84);
    map.insert("other_key".into(), 100);
    assert!(!map.get(&"test_key".into(), true).is_empty());
    map.delete_value(&"test_key".into(), &42);
    map.delete(&"nonexistent_key".into());
    assert!(!map.get(&"other_key".into(), true).is_empty());
    assert!(map.size() <= 3);
    map.insert("new_key".into(), 200);
    assert!(!map.get(&"new_key".into(), true).is_empty());
}

/// C++: `RcuMultiMapTest.TestDifferentValueTypes`.
#[test]
fn different_value_types() {
    let map: RcuMultiMap<String, i32> = RcuMultiMap::new();
    map.insert("key1".into(), 42);
    map.insert("key2".into(), 84);
    assert_eq!(map.get(&"key1".into(), true), vec![42]);
    assert_eq!(map.get(&"key2".into(), true), vec![84]);
}
