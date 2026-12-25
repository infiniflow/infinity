//! Ports of the `RcuMapTest` functional cases in
//! `test_rcu_multimap_ut.cpp`.

use super::*;

/// C++: `RcuMapTest.TestBasicInsertAndGet`.
#[test]
fn basic_insert_and_get() {
    let map: RcuMap<String, i32> = RcuMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    map.insert("key1".into(), 30);
    assert_eq!(map.get(&"key1".into(), true), Some(30));
    assert_eq!(map.get(&"key2".into(), true), Some(20));
    assert_eq!(map.get(&"key3".into(), true), None);
    assert_eq!(map.size(), 2);
}

/// C++: `RcuMapTest.TestLowercaseAliases`.
#[test]
fn lowercase_aliases() {
    let map: RcuMap<String, i32> = RcuMap::new();
    map.insert("test_key".into(), 100);
    map.insert("test_key".into(), 200);
    assert_eq!(map.get(&"test_key".into(), true), Some(200));
}

/// C++: `RcuMapTest.TestDelete`.
#[test]
fn delete() {
    let map: RcuMap<String, i32> = RcuMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    map.delete(&"key1".into());
    assert_eq!(map.get(&"key1".into(), true), None);
    assert_eq!(map.get(&"key2".into(), true), Some(20));
    map.delete(&"key2".into());
    assert_eq!(map.size(), 0);
}

/// C++: `RcuMapTest.TestGetAllValuesWithRef`.
#[test]
fn get_all_values_with_ref() {
    let map: RcuMap<String, i32> = RcuMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    map.insert("key3".into(), 30);
    let mut values = Vec::new();
    map.get_all_values_with_ref(&mut values);
    values.sort_unstable();
    assert_eq!(values, vec![10, 20, 30]);
}

/// C++: `RcuMapTest.TestGetAllKeyValuePairs`.
#[test]
fn get_all_key_value_pairs() {
    let map: RcuMap<String, i32> = RcuMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    map.insert("key3".into(), 30);
    let pairs = map.get_all_key_value_pairs();
    assert_eq!(pairs.len(), 3);
    assert_eq!(pairs[0], ("key1".to_string(), 10));
    assert_eq!(pairs[1], ("key2".to_string(), 20));
    assert_eq!(pairs[2], ("key3".to_string(), 30));
}

/// C++: `RcuMapTest.TestGarbageCollection`.
#[test]
fn garbage_collection() {
    let map: RcuMap<String, i32> = RcuMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    map.delete(&"key1".into());
    map.check_gc(now_ms().saturating_sub(1000));
    assert_eq!(map.get(&"key2".into(), true), Some(20));
}

/// C++: `RcuMapTest.TestExpiredEntries`.
#[test]
fn expired_entries() {
    let map: RcuMap<String, i32> = RcuMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    let _ = map.get(&"key1".into(), true);
    std::thread::sleep(std::time::Duration::from_millis(10));
    let expired = map.check_expired(now_ms() + 1000);
    assert!(expired.len() <= 2);
}

/// C++: `RcuMapTest.TestGetWithRcuTime`.
#[test]
fn get_with_rcu_time() {
    let map: RcuMap<String, i32> = RcuMap::new();
    map.insert("key1".into(), 10);
    map.insert("key2".into(), 20);
    assert_eq!(map.get_with_rcu_time(&"key1".into()), Some(10));
    assert_eq!(map.get_with_rcu_time(&"key2".into()), Some(20));
    assert_eq!(map.get_with_rcu_time(&"key3".into()), None);
}

/// C++: `RcuMapTest.TestUniqueKeys`.
#[test]
fn unique_keys() {
    let map: RcuMap<String, i32> = RcuMap::new();
    map.insert("key".into(), 100);
    map.insert("key".into(), 200);
    map.insert("key".into(), 300);
    assert_eq!(map.get(&"key".into(), true), Some(300));
    assert_eq!(map.size(), 1);
}

/// C++: `RcuMapTest.TestIntegerKeys`.
#[test]
fn integer_keys() {
    let map: RcuMap<i32, i32> = RcuMap::new();
    map.insert(1, 100);
    map.insert(2, 200);
    map.insert(3, 300);
    assert_eq!(map.get(&1, true), Some(100));
    assert_eq!(map.get(&2, true), Some(200));
    assert_eq!(map.get(&3, true), Some(300));
    assert_eq!(map.size(), 3);
}

/// C++: `RcuMapTest.TestEmptyMap`.
#[test]
fn empty_map() {
    let map: RcuMap<String, i32> = RcuMap::new();
    assert_eq!(map.get(&"nonexistent".into(), true), None);
    assert_eq!(map.get_value(&"nonexistent".into(), true), None);
    let mut values = Vec::new();
    map.get_all_values_with_ref(&mut values);
    assert!(values.is_empty());
    assert_eq!(map.size(), 0);
}

/// C++: `RcuMapTest.TestEmplace`.
#[test]
fn emplace() {
    let map: RcuMap<String, i32> = RcuMap::new();
    map.emplace("key1".into(), 42);
    map.emplace("key2".into(), 84);
    assert_eq!(map.get(&"key1".into(), true), Some(42));
    assert_eq!(map.get(&"key2".into(), true), Some(84));
    map.emplace("key1".into(), 168);
    assert_eq!(map.get(&"key1".into(), true), Some(168));
    assert_eq!(map.size(), 2);
}

/// C++: `RcuMapTest.TestRange`.
#[test]
fn range() {
    let map: RcuMap<i32, i32> = RcuMap::new();
    for key in [1, 3, 5, 7, 9] {
        map.insert(key, key * 100);
    }
    let result = map.range(&3, &7);
    assert_eq!(result.len(), 3);
    assert_eq!(result, vec![(3, 300), (5, 500), (7, 700)]);
}

/// C++: `RcuMapTest.TestStressInsertAndRetrieve`.
#[test]
fn stress_insert_and_retrieve() {
    let map: RcuMap<i32, i32> = RcuMap::new();
    let num_operations = 20;
    for i in 0..num_operations {
        map.insert(i % 5, i);
    }
    for key in 0..5 {
        assert!(map.get(&key, true).is_some());
    }
    assert!(map.size() > 0);
}

/// C++: `RcuMapTest.TestMapVsMultiMapBehavior`.
#[test]
fn map_vs_multimap_behavior() {
    let map: RcuMap<String, i32> = RcuMap::new();
    let multimap: RcuMultiMap<String, i32> = RcuMultiMap::new();
    for value in [10, 20, 30] {
        map.insert("test_key".into(), value);
        multimap.insert("test_key".into(), value);
    }
    assert_eq!(map.get(&"test_key".into(), true), Some(30));
    assert_eq!(map.size(), 1);
    assert_eq!(multimap.get(&"test_key".into(), true).len(), 3);
    for (key, value) in [("key1", 100), ("key2", 200), ("key3", 300)] {
        map.insert(key.into(), value);
        multimap.insert(key.into(), value);
    }
    let map_range = map.range(&"key1".into(), &"key3".into());
    let multimap_range = multimap.range(&"key1".into(), &"key3".into());
    assert!(map_range.len() >= 3);
    assert_eq!(multimap_range.len(), map_range.len());
}
