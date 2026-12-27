use super::*;

/// C++: `MockCachedNode` (`result_cache_manager_ut.cpp`): the key is the
/// string plus the output names.
struct MockNode {
    key: String,
    names: Vec<String>,
}

impl MockNode {
    fn node(key: &str, names: &[&str]) -> Box<dyn CachedNode> {
        Box::new(Self {
            key: key.to_string(),
            names: names.iter().map(|n| n.to_string()).collect(),
        })
    }
}

impl CachedNode for MockNode {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn hash(&self) -> u64 {
        let mut h = self.key.len() as u64;
        for b in self.key.bytes() {
            h = h.wrapping_mul(131).wrapping_add(b as u64);
        }
        h
    }

    fn eq_node(&self, other: &dyn CachedNode) -> bool {
        match other.as_any().downcast_ref::<Self>() {
            Some(other) => other.key == self.key,
            None => false,
        }
    }

    fn output_names(&self) -> Vec<String> {
        self.names.clone()
    }

    fn node_type(&self) -> &'static str {
        "Mock"
    }
}

fn block(n: usize) -> DataBlock {
    let columns: Vec<crate::data_block::Column> = (0..n)
        .map(|_| crate::data_block::Column::Int(Default::default()))
        .collect();
    DataBlock::new(columns, 1)
}

/// `src/unit_test/storage/result_cache_manager_ut.cpp::test1`.
#[test]
fn cache_projects_columns_and_merges_new_ones() {
    let mut cache = ResultCacheManager::new(100);

    assert!(cache
        .get_cache(MockNode::node("key1", &["col1", "col2"]).as_ref())
        .is_none());

    assert!(cache.add_cache(MockNode::node("key1", &["col1", "col2"]), vec![block(2)]));
    let hit = cache
        .get_cache(MockNode::node("key1", &["col1", "col2"]).as_ref())
        .expect("cached");
    assert_eq!(hit.column_map, vec![0, 1]);

    let hit = cache
        .get_cache(MockNode::node("key1", &["col2"]).as_ref())
        .expect("projection hit");
    assert_eq!(hit.column_map, vec![1]);

    assert!(cache
        .get_cache(MockNode::node("key1", &["col1", "col2", "col3"]).as_ref())
        .is_none());
    assert!(!cache.add_cache(
        MockNode::node("key1", &["col1", "col2", "col3"]),
        vec![block(3)]
    ));
    let hit = cache
        .get_cache(MockNode::node("key1", &["col3"]).as_ref())
        .expect("merged column");
    assert_eq!(hit.column_map, vec![2]);
}

/// `result_cache_manager_ut.cpp::test2` — LRU eviction at capacity.
#[test]
fn cache_evicts_the_least_recently_used_entry() {
    let mut cache = ResultCacheManager::new(2);
    assert!(cache.add_cache(MockNode::node("key1", &["col1"]), vec![]));
    assert!(cache.add_cache(MockNode::node("key2", &["col2"]), vec![]));
    assert!(cache
        .get_cache(MockNode::node("key1", &["col1"]).as_ref())
        .is_some());
    assert!(cache.add_cache(MockNode::node("key3", &["col1", "col2", "col3"]), vec![]));
    assert!(cache
        .get_cache(MockNode::node("key2", &["col2"]).as_ref())
        .is_none());
}

#[test]
fn drop_table_removes_only_matching_scan_nodes() {
    struct ScanNode;
    impl CachedNode for ScanNode {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn hash(&self) -> u64 {
            7
        }
        fn eq_node(&self, other: &dyn CachedNode) -> bool {
            other.node_type() == "Match"
        }
        fn output_names(&self) -> Vec<String> {
            vec!["col".to_string()]
        }
        fn node_type(&self) -> &'static str {
            "Match"
        }
        fn schema_name(&self) -> &str {
            "default_db"
        }
        fn table_name(&self) -> &str {
            "t"
        }
    }
    let mut cache = ResultCacheManager::new(4);
    assert!(cache.add_cache(Box::new(ScanNode), vec![]));
    assert_eq!(cache.drop_table("default_db", "t"), 1);
    assert_eq!(cache.cache_num_used(), 0);
}
