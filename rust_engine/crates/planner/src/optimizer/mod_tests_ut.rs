use super::*;
use crate::plan_select;
use expression::Value;
use parser::SelectItem;

fn scan() -> LogicalPlan {
    LogicalPlan::Scan {
        table: "t".into(),
        columns: vec!["id".into(), "name".into()],
    }
}

#[test]
fn limit_pushes_below_projection() {
    let plan = LogicalPlan::Limit {
        input: Box::new(LogicalPlan::Projection {
            input: Box::new(scan()),
            exprs: vec![Expr::Column(0)],
            names: vec!["id".into()],
        }),
        n: 5,
    };
    let got = normalize(plan);
    match got {
        LogicalPlan::Projection { input, .. } => {
            assert!(matches!(*input, LogicalPlan::Limit { n: 5, .. }))
        }
        other => panic!("expected projection on top, got {other:?}"),
    }
}

#[test]
fn filter_pushes_below_sort() {
    let pred = Expr::Cmp(
        Box::new(Expr::Column(0)),
        CmpOp::Gt,
        Box::new(Expr::Literal(Value::Int(1))),
    );
    let plan = LogicalPlan::Filter {
        input: Box::new(LogicalPlan::Sort {
            input: Box::new(scan()),
            keys: vec![(Expr::Column(0), true)],
        }),
        predicate: pred,
    };
    let got = normalize(plan);
    match got {
        LogicalPlan::Sort { input, .. } => {
            assert!(matches!(*input, LogicalPlan::Filter { .. }))
        }
        other => panic!("expected sort on top, got {other:?}"),
    }
}

#[test]
fn statically_true_filter_is_removed() {
    let pred = Expr::Cmp(
        Box::new(Expr::Literal(Value::Int(1))),
        CmpOp::Eq,
        Box::new(Expr::Literal(Value::Int(1))),
    );
    let got = normalize(LogicalPlan::Filter {
        input: Box::new(scan()),
        predicate: pred,
    });
    assert!(matches!(got, LogicalPlan::Scan { .. }));
}

#[test]
fn optimizer_rule_trait_runs_in_order() {
    let mut optimizer = Optimizer::new();
    optimizer.add_rule(Box::new(FastRoughFilterRule::default()));
    optimizer.add_rule(Box::new(crate::column::ColumnPruner));
    assert_eq!(
        optimizer.rule_names(),
        vec!["Apply Fast Rough Filter", "Column Pruner"]
    );
    let plan = LogicalPlan::Limit {
        input: Box::new(LogicalPlan::Projection {
            input: Box::new(scan()),
            exprs: vec![Expr::Column(0)],
            names: vec!["id".into()],
        }),
        n: 4,
    };
    let got = optimizer.optimize(plan).unwrap();
    assert!(matches!(got, LogicalPlan::Limit { .. }));
}

#[test]
fn optimize_preserves_results_end_to_end_shape() {
    // With no ORDER BY, Limit sits directly on Projection, so it is pushed down.
    let tables = vec![("t".to_string(), vec!["id".to_string(), "name".to_string()])];
    let plan = plan_select(
        &[SelectItem::Column("id".into())],
        &tables,
        None,
        Some(&parser::Predicate::simple(
            "id",
            CmpOp::Ge,
            parser::Literal::Int(1),
        )),
        &[],
        None,
        &[],
        Some(10),
        None,
        false,
    )
    .unwrap();
    let optimized = normalize(plan);
    assert!(matches!(optimized, LogicalPlan::Projection { .. }));
}

/// The production order: the executor runs the first two rules itself
/// (they need the storage catalog and the candidate is consumed before
/// lowering), then `run_plan` continues at `ColumnPruner`.
#[test]
fn production_order_matches_the_reference() {
    assert_eq!(
        Optimizer::after_rough_filter().rule_names(),
        vec!["Column Pruner", "Lazy Load", "Column Remapper"]
    );
}

/// The default rule list is the reference's order (`optimizer_impl.cpp`).
#[test]
fn default_rule_list_matches_the_reference_order() {
    let optimizer = Optimizer::with_default_rules();
    assert_eq!(
        optimizer.rule_names(),
        vec![
            "Apply Fast Rough Filter",
            "Column Pruner",
            "Lazy Load",
            "Column Remapper",
        ]
    );
}

/// `ApplyFastRoughFilter`: a statically-false predicate folds to an empty
/// relation with the scan's schema.
#[test]
fn rough_filter_folds_an_unmatchable_scan_to_no_rows() {
    let plan = LogicalPlan::Projection {
        input: Box::new(LogicalPlan::Filter {
            input: Box::new(scan()),
            predicate: Expr::Literal(Value::Bool(false)),
        }),
        exprs: vec![Expr::Column(0)],
        names: vec!["id".into()],
    };
    let got = Optimizer::with_default_rules().optimize(plan).unwrap();
    match got {
        LogicalPlan::Projection { input, .. } => match *input {
            LogicalPlan::Values { columns, rows } => {
                // pruning already ran, so only `id` survives
                assert_eq!(columns, vec!["id".to_string()]);
                assert!(rows.is_empty());
            }
            other => panic!("expected an empty relation, got {other:?}"),
        },
        other => panic!("expected projection, got {other:?}"),
    }
}

/// `IndexScanBuilder` splits the predicate: the sargable part becomes the
/// candidate's index filter, the rest stays as the plan's residual filter,
/// and `ColumnPruner` then keeps only the columns that residual reads.
#[test]
fn index_scan_builder_keeps_only_the_residual_filter() {
    use crate::column::ColumnPruner;
    use crate::index_scan::{ColumnKind, IndexCatalog, IndexScanBuilder};
    let catalog = IndexCatalog::new(&[("a", ColumnKind::Integer), ("b", ColumnKind::Integer)])
        .with_secondary("a", false);
    let pred = Expr::And(
        Box::new(Expr::Cmp(
            Box::new(Expr::Column(0)),
            CmpOp::Eq,
            Box::new(Expr::Literal(Value::Int(3))),
        )),
        Box::new(Expr::Cmp(
            Box::new(Expr::Column(1)),
            CmpOp::Gt,
            Box::new(Expr::Literal(Value::Int(1))),
        )),
    );
    let plan = LogicalPlan::Projection {
        input: Box::new(LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Scan {
                table: "t".into(),
                columns: vec!["a".into(), "b".into()],
            }),
            predicate: pred,
        }),
        exprs: vec![Expr::Column(1)],
        names: vec!["b".into()],
    };
    let indexed = IndexScanBuilder::build(plan, &catalog).unwrap();
    assert_eq!(indexed.candidates.len(), 1);
    assert_eq!(
        indexed.candidates[0].index_filter,
        Expr::Cmp(
            Box::new(Expr::Column(0)),
            CmpOp::Eq,
            Box::new(Expr::Literal(Value::Int(3)))
        )
    );
    let pruned = ColumnPruner::prune(indexed.plan).unwrap();
    match pruned {
        LogicalPlan::Projection { exprs, input, .. } => {
            // The index scan is opaque to pruning (`ColumnPruner` does not
            // visit its expression), so the projection keeps referring to
            // the scan's own layout.
            assert_eq!(exprs, vec![Expr::Column(1)]);
            match *input {
                LogicalPlan::Filter { input, predicate } => {
                    assert_eq!(
                        predicate,
                        Expr::Cmp(
                            Box::new(Expr::Column(1)),
                            CmpOp::Gt,
                            Box::new(Expr::Literal(Value::Int(1)))
                        )
                    );
                    assert!(
                        matches!(*input, LogicalPlan::IndexScan { columns, .. } if columns == ["a", "b"])
                    );
                }
                other => panic!("expected the residual filter, got {other:?}"),
            }
        }
        other => panic!("expected projection, got {other:?}"),
    }
}

/// An un-indexed column cannot answer a predicate; the builder must leave
/// the filter in place rather than drop it for an `AllTrue` evaluator.
#[test]
fn index_scan_builder_keeps_filters_it_cannot_answer() {
    use crate::index_scan::{ColumnKind, IndexCatalog, IndexScanBuilder};
    let catalog = IndexCatalog::new(&[("a", ColumnKind::Integer), ("b", ColumnKind::Integer)]);
    let plan = LogicalPlan::Filter {
        input: Box::new(LogicalPlan::Scan {
            table: "t".into(),
            columns: vec!["a".into(), "b".into()],
        }),
        predicate: Expr::Cmp(
            Box::new(Expr::Column(0)),
            CmpOp::Eq,
            Box::new(Expr::Literal(Value::Int(3))),
        ),
    };
    let indexed = IndexScanBuilder::build(plan.clone(), &catalog).unwrap();
    assert!(indexed.candidates.is_empty());
    assert_eq!(indexed.plan, plan);
}

/// `ResultCacheGetter` is the last rule and replaces a cached node.
#[test]
fn result_cache_rule_replaces_a_cache_hit() {
    use crate::result_cache::{cache_key, CacheContent, CacheMap};
    let plan = LogicalPlan::Scan {
        table: "t".into(),
        columns: vec!["id".into()],
    };
    let mut cache = CacheMap::new();
    cache.insert(
        cache_key(&plan, 9),
        CacheContent {
            columns: vec!["id".into()],
            rows: vec![vec![Value::Int(7)]],
        },
    );
    let optimizer = Optimizer::new().with_result_cache(Arc::new(cache), 9);
    assert_eq!(optimizer.rule_names(), vec!["Result Cache Getter"]);
    let got = optimizer.optimize(plan).unwrap();
    assert_eq!(
        got,
        LogicalPlan::Values {
            columns: vec!["id".into()],
            rows: vec![vec![Value::Int(7)]],
        }
    );
}
