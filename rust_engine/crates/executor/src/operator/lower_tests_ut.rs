use super::*;
use expression::Expr;
use parser::AggFunc;
use parser::CmpOp;

fn scan() -> LogicalPlan {
    LogicalPlan::Scan {
        table: "t".into(),
        columns: vec!["c1".into(), "c2".into()],
    }
}

fn projection(input: LogicalPlan) -> LogicalPlan {
    LogicalPlan::Projection {
        input: Box::new(input),
        exprs: vec![Expr::Column(0)],
        names: vec!["c1".into()],
    }
}

fn kinds(lowered: &Lowered) -> Vec<super::super::PhysicalOperatorType> {
    lowered
        .operators
        .iter()
        .map(|operator| operator.operator_type())
        .collect()
}

#[test]
fn lowers_a_projection_over_a_scan() {
    let plan = LogicalPlan::Projection {
        input: Box::new(scan()),
        exprs: vec![Expr::Column(1)],
        names: vec!["c2".into()],
    };
    let lowered = lower(&plan).unwrap();
    assert_eq!(
        kinds(&lowered),
        vec![super::super::PhysicalOperatorType::Projection]
    );
    assert_eq!(lowered.names, vec!["c2".to_string()]);
    match &lowered.source {
        SourceKind::Table { table, columns } => {
            assert_eq!(table, "t");
            assert_eq!(columns, &["c1".to_string(), "c2".to_string()]);
        }
        other => panic!("expected a table scan, got {other:?}"),
    }
}

#[test]
fn a_scan_without_a_projection_lowers_to_an_empty_chain() {
    let lowered = lower(&scan()).unwrap();
    assert!(lowered.operators.is_empty());
    assert_eq!(lowered.names, vec!["c1".to_string(), "c2".to_string()]);
}

#[test]
fn lowers_a_filter() {
    let plan = LogicalPlan::Projection {
        input: Box::new(LogicalPlan::Filter {
            input: Box::new(scan()),
            predicate: Expr::Cmp(
                Box::new(Expr::Column(0)),
                CmpOp::Gt,
                Box::new(Expr::Literal(Value::Int(1))),
            ),
        }),
        exprs: vec![Expr::Column(1)],
        names: vec!["c2".into()],
    };
    let lowered = lower(&plan).unwrap();
    // Execution order: the filter sits nearest the scan.
    assert_eq!(
        kinds(&lowered),
        vec![
            super::super::PhysicalOperatorType::Filter,
            super::super::PhysicalOperatorType::Projection
        ]
    );
    assert_eq!(lowered.names, vec!["c2".to_string()]);
}

#[test]
fn lowers_an_aggregate() {
    let plan = LogicalPlan::Aggregate {
        input: Box::new(scan()),
        group_keys: vec![Expr::Column(0)],
        group_names: vec!["c1".into()],
        aggs: vec![(AggFunc::Count, Vec::new(), false, "count".into())],
    };
    let lowered = lower(&plan).unwrap();
    assert_eq!(
        kinds(&lowered),
        vec![super::super::PhysicalOperatorType::Aggregate]
    );
    // Without a projection above it, the aggregate names the output.
    assert_eq!(lowered.names, vec!["c1".to_string(), "count".to_string()]);
}

#[test]
fn lowers_a_limit_over_a_projection() {
    let plan = LogicalPlan::Limit {
        input: Box::new(projection(scan())),
        n: 5,
    };
    let lowered = lower(&plan).unwrap();
    assert_eq!(
        kinds(&lowered),
        vec![
            super::super::PhysicalOperatorType::Projection,
            super::super::PhysicalOperatorType::Limit
        ]
    );
}

#[test]
fn an_offset_becomes_a_limit_with_an_offset_budget() {
    let plan = LogicalPlan::Limit {
        input: Box::new(LogicalPlan::Offset {
            input: Box::new(projection(scan())),
            n: 3,
        }),
        n: 5,
    };
    let lowered = lower(&plan).unwrap();
    assert_eq!(
        kinds(&lowered),
        vec![
            super::super::PhysicalOperatorType::Projection,
            super::super::PhysicalOperatorType::Limit,
            super::super::PhysicalOperatorType::Limit
        ]
    );
}

#[test]
fn fuses_a_sort_and_its_limit_into_one_top() {
    let plan = LogicalPlan::Limit {
        input: Box::new(LogicalPlan::Sort {
            input: Box::new(projection(scan())),
            keys: vec![(Expr::Column(0), true)],
        }),
        n: 10,
    };
    let lowered = lower(&plan).unwrap();
    assert_eq!(
        kinds(&lowered),
        vec![
            super::super::PhysicalOperatorType::Projection,
            super::super::PhysicalOperatorType::Top
        ]
    );
}

#[test]
fn a_sort_without_a_limit_lowers_to_a_sort() {
    let plan = LogicalPlan::Sort {
        input: Box::new(projection(scan())),
        keys: vec![(Expr::Column(0), true)],
    };
    let lowered = lower(&plan).unwrap();
    assert_eq!(
        kinds(&lowered),
        vec![
            super::super::PhysicalOperatorType::Projection,
            super::super::PhysicalOperatorType::Sort
        ]
    );
    assert_eq!(lowered.names, vec!["c1".to_string()]);
}

#[test]
fn a_projection_over_values_lowers_with_a_values_source() {
    let plan = LogicalPlan::Projection {
        input: Box::new(LogicalPlan::Values {
            columns: vec!["a".into()],
            rows: vec![vec![Value::Int(1)]],
        }),
        exprs: vec![Expr::Column(0)],
        names: vec!["a".into()],
    };
    let lowered = lower(&plan).unwrap();
    assert_eq!(lowered.operators.len(), 1);
    assert_eq!(lowered.names, vec!["a".to_string()]);
    match &lowered.source {
        SourceKind::Values { columns, rows } => {
            assert_eq!(columns, &["a".to_string()]);
            assert_eq!(rows, &vec![vec![Value::Int(1)]]);
        }
        other => panic!("expected a values source, got {other:?}"),
    }
}

#[test]
fn a_join_becomes_a_join_source() {
    let plan = LogicalPlan::Projection {
        input: Box::new(LogicalPlan::Join {
            left: Box::new(LogicalPlan::Scan {
                table: "l".into(),
                columns: vec!["a".into()],
            }),
            right: Box::new(LogicalPlan::Scan {
                table: "r".into(),
                columns: vec!["b".into()],
            }),
            left_key: 0,
            right_key: 0,
            left_width: 1,
        }),
        exprs: vec![Expr::Column(0), Expr::Column(1)],
        names: vec!["a".into(), "b".into()],
    };
    let lowered = lower(&plan).unwrap();
    match &lowered.source {
        SourceKind::Join {
            columns,
            left,
            right,
            ..
        } => {
            assert_eq!(left, "l");
            assert_eq!(right, "r");
            assert_eq!(columns, &["a".to_string(), "b".to_string()]);
        }
        other => panic!("expected a join source, got {other:?}"),
    }
}
