use super::*;
use crate::{output_schema, plan_select};
use expression::Value;
use parser::SelectItem;

fn scan() -> LogicalPlan {
    LogicalPlan::Scan {
        table: "t".into(),
        columns: vec!["a".into(), "b".into(), "c".into()],
    }
}

fn project(plan: LogicalPlan, cols: &[usize]) -> LogicalPlan {
    LogicalPlan::Projection {
        input: Box::new(plan),
        exprs: cols.iter().map(|i| Expr::Column(*i)).collect(),
        names: cols.iter().map(|i| format!("c{i}")).collect(),
    }
}

/// `ColumnPruner` / `ColumnRemapper`: a projection on `c` prunes `a`/`b`
/// from the scan and remaps the surviving reference to position 0.
#[test]
fn column_pruner_keeps_only_referenced_columns() {
    let plan = project(scan(), &[2]);
    let pruned = ColumnPruner::prune(plan).unwrap();
    match pruned {
        LogicalPlan::Projection { input, exprs, .. } => {
            assert_eq!(exprs, vec![Expr::Column(0)]);
            match *input {
                LogicalPlan::Scan { columns, .. } => assert_eq!(columns, vec!["c".to_string()]),
                other => panic!("expected scan, got {other:?}"),
            }
        }
        other => panic!("expected projection, got {other:?}"),
    }
}

/// C++ `RemoveUnusedColumns`: the root `SELECT *` output is fully
/// referenced, so no scan column is removed.
#[test]
fn column_pruner_keeps_everything_for_select_star() {
    let tables = vec![(
        "t".to_string(),
        vec!["a".to_string(), "b".to_string(), "c".to_string()],
    )];
    let plan = plan_select(
        &[SelectItem::Star],
        &tables,
        None,
        None,
        &[],
        None,
        &[],
        None,
        None,
        false,
    )
    .unwrap();
    let pruned = ColumnPruner::prune(plan).unwrap();
    assert_eq!(output_schema(&pruned).len(), 3);
    assert!(matches!(pruned, LogicalPlan::Scan { columns, .. } if columns.len() == 3));
}

/// A filter reference and a projection reference are unioned; the scan
/// keeps both and every expression is remapped consistently.
#[test]
fn column_pruner_unions_filter_and_projection_references() {
    let plan = LogicalPlan::Projection {
        input: Box::new(LogicalPlan::Filter {
            input: Box::new(scan()),
            predicate: Expr::Cmp(
                Box::new(Expr::Column(1)),
                parser::CmpOp::Gt,
                Box::new(Expr::Literal(Value::Int(0))),
            ),
        }),
        exprs: vec![Expr::Column(2)],
        names: vec!["c".into()],
    };
    let pruned = ColumnPruner::prune(plan).unwrap();
    match pruned {
        LogicalPlan::Projection { input, exprs, .. } => {
            assert_eq!(exprs, vec![Expr::Column(1)]);
            match *input {
                LogicalPlan::Filter { input, predicate } => {
                    assert_eq!(
                        predicate,
                        Expr::Cmp(
                            Box::new(Expr::Column(0)),
                            parser::CmpOp::Gt,
                            Box::new(Expr::Literal(Value::Int(0)))
                        )
                    );
                    assert!(
                        matches!(*input, LogicalPlan::Scan { columns, .. } if columns == ["b", "c"])
                    );
                }
                other => panic!("expected filter, got {other:?}"),
            }
        }
        other => panic!("expected projection, got {other:?}"),
    }
}

/// `ColumnRemapper::remap` applies an externally supplied binding map to
/// every expression in the plan (C++ `BindingRemapper`).
#[test]
fn column_remapper_rewrites_all_expressions() {
    let plan = LogicalPlan::Projection {
        input: Box::new(LogicalPlan::Filter {
            input: Box::new(scan()),
            predicate: Expr::Cmp(
                Box::new(Expr::Column(2)),
                parser::CmpOp::Eq,
                Box::new(Expr::Literal(Value::Int(7))),
            ),
        }),
        exprs: vec![Expr::Column(1)],
        names: vec!["b".into()],
    };
    let map = vec![None, Some(0), Some(1)];
    let got = ColumnRemapper::new(map).remap(plan).unwrap();
    match got {
        LogicalPlan::Projection { input, exprs, .. } => {
            assert_eq!(exprs, vec![Expr::Column(0)]);
            match *input {
                LogicalPlan::Filter { predicate, .. } => assert_eq!(
                    predicate,
                    Expr::Cmp(
                        Box::new(Expr::Column(1)),
                        parser::CmpOp::Eq,
                        Box::new(Expr::Literal(Value::Int(7)))
                    )
                ),
                other => panic!("expected filter, got {other:?}"),
            }
        }
        other => panic!("expected projection, got {other:?}"),
    }
}

/// `LazyLoad::collect` reports the same per-scan set `CleanScan` keeps.
#[test]
fn lazy_load_collects_and_cleans_scan_columns() {
    let plan = LogicalPlan::Projection {
        input: Box::new(scan()),
        exprs: vec![Expr::Column(0), Expr::Column(2)],
        names: vec!["a".into(), "c".into()],
    };
    let loads = LazyLoad::collect(&plan);
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0].column_indices, vec![0, 2]);
    assert_eq!(loads[0].columns, vec!["a".to_string(), "c".to_string()]);
    let cleaned = LazyLoad::clean_scan(plan).unwrap();
    match cleaned {
        LogicalPlan::Projection { input, .. } => match *input {
            LogicalPlan::Scan { columns, .. } => {
                assert_eq!(columns, vec!["a".to_string(), "c".to_string()])
            }
            other => panic!("expected scan, got {other:?}"),
        },
        other => panic!("expected projection, got {other:?}"),
    }
}

/// Both sides of a join are pruned independently and the join keys are
/// remapped to the compacted positions.
#[test]
fn column_pruner_handles_join_offsets() {
    let left = LogicalPlan::Scan {
        table: "l".into(),
        columns: vec!["l0".into(), "l1".into()],
    };
    let right = LogicalPlan::Scan {
        table: "r".into(),
        columns: vec!["r0".into(), "r1".into(), "r2".into()],
    };
    let plan = LogicalPlan::Projection {
        input: Box::new(LogicalPlan::Join {
            left: Box::new(left),
            right: Box::new(right),
            left_key: 1,
            right_key: 2,
            left_width: 2,
        }),
        exprs: vec![Expr::Column(4)],
        names: vec!["r2".into()],
    };
    let pruned = ColumnPruner::prune(plan).unwrap();
    match pruned {
        LogicalPlan::Projection { input, exprs, .. } => {
            assert_eq!(exprs, vec![Expr::Column(1)]);
            match *input {
                LogicalPlan::Join {
                    left,
                    right,
                    left_key,
                    right_key,
                    left_width,
                } => {
                    assert_eq!((left_key, right_key, left_width), (0, 0, 1));
                    assert!(
                        matches!(*left, LogicalPlan::Scan { columns, .. } if columns == ["l1"])
                    );
                    assert!(
                        matches!(*right, LogicalPlan::Scan { columns, .. } if columns == ["r2"])
                    );
                }
                other => panic!("expected join, got {other:?}"),
            }
        }
        other => panic!("expected projection, got {other:?}"),
    }
}
