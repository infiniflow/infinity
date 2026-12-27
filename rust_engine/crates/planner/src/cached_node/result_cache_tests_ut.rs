use super::*;
use crate::output_schema;
use expression::Value;

fn scan() -> LogicalPlan {
    LogicalPlan::Scan {
        table: "t".into(),
        columns: vec!["a".into()],
    }
}

/// A cached scan is replaced by a `Values` node with the cached rows.
#[test]
fn result_cache_getter_replaces_a_hit() {
    let plan = scan();
    let key = cache_key(&plan, 42);
    let mut cache = CacheMap::new();
    cache.insert(
        key,
        CacheContent {
            columns: vec!["a".into()],
            rows: vec![vec![Value::Int(1)]],
        },
    );
    let got = ResultCacheGetter::rewrite(plan, &cache, 42);
    assert_eq!(
        got,
        LogicalPlan::Values {
            columns: vec!["a".into()],
            rows: vec![vec![Value::Int(1)]],
        }
    );
}

/// A miss (including a different begin timestamp) leaves the plan alone.
#[test]
fn result_cache_getter_keeps_a_miss() {
    let plan = scan();
    let mut cache = CacheMap::new();
    cache.insert(
        cache_key(&plan, 1),
        CacheContent {
            columns: vec!["a".into()],
            rows: vec![vec![Value::Int(1)]],
        },
    );
    assert_eq!(ResultCacheGetter::rewrite(plan.clone(), &cache, 2), plan);
}

/// A hit on a child rewrites only that child (C++ visits children).
#[test]
fn result_cache_getter_rewrites_nested_nodes() {
    let plan = LogicalPlan::Limit {
        input: Box::new(scan()),
        n: 3,
    };
    let mut cache = CacheMap::new();
    cache.insert(
        cache_key(&scan(), 7),
        CacheContent {
            columns: vec!["a".into()],
            rows: vec![vec![Value::Int(5)]],
        },
    );
    let got = ResultCacheGetter::rewrite(plan, &cache, 7);
    match got {
        LogicalPlan::Limit { input, n } => {
            assert_eq!(n, 3);
            assert!(matches!(*input, LogicalPlan::Values { .. }));
        }
        other => panic!("expected limit, got {other:?}"),
    }
    assert_eq!(output_schema(&scan()), vec!["a".to_string()]);
}
