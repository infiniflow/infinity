use super::*;

fn outer_col() -> DepthColumn {
    DepthColumn::outer(ColumnBinding::new(0, 1))
}

fn subquery_plan() -> SubqueryPlan {
    SubqueryPlan::scan("s", vec!["s0"], 1)
}

/// C++ `CorrelatedExpressionsDetector`: depth-1 columns mark the plan
/// correlated; depth > 1 and nested correlated subqueries are errors.
#[test]
fn correlation_detector_reports_depth() {
    let mut detector = CorrelatedExpressionsDetector::new(vec![ColumnBinding::new(0, 1)]);
    detector
        .visit_plan(&SubqueryPlan::filter(
            subquery_plan(),
            SubqueryExpr::Cmp(
                Box::new(SubqueryExpr::col(ColumnBinding::new(1, 0), 0)),
                CmpOp::Gt,
                Box::new(SubqueryExpr::Literal(Value::Int(1))),
            ),
        ))
        .unwrap();
    assert!(!detector.is_correlated());

    let mut detector = CorrelatedExpressionsDetector::new(vec![ColumnBinding::new(0, 1)]);
    detector
        .visit_plan(&SubqueryPlan::filter(
            subquery_plan(),
            SubqueryExpr::eq(
                SubqueryExpr::Column(outer_col()),
                SubqueryExpr::Literal(Value::Int(1)),
            ),
        ))
        .unwrap();
    assert!(detector.is_correlated());

    let mut detector = CorrelatedExpressionsDetector::new(Vec::new());
    assert!(detector
        .visit_plan(&SubqueryPlan::filter(
            subquery_plan(),
            SubqueryExpr::eq(
                SubqueryExpr::col(ColumnBinding::new(0, 1), 2),
                SubqueryExpr::Literal(Value::Int(1)),
            ),
        ))
        .is_err());
}

/// C++ `RewriteCorrelatedExpressions`: depth 1 becomes a local column at
/// `base_binding + offset`; a missing binding is an error.
#[test]
fn rewrite_maps_correlated_columns_to_the_base_binding() {
    let mut map = HashMap::new();
    map.insert(ColumnBinding::new(0, 1), 0);
    let rewriter = RewriteCorrelatedExpressions::new(map, ColumnBinding::new(9, 4));
    let mut plan = SubqueryPlan::filter(
        subquery_plan(),
        SubqueryExpr::eq(
            SubqueryExpr::Column(outer_col()),
            SubqueryExpr::Literal(Value::Int(1)),
        ),
    );
    rewriter.rewrite_plan(&mut plan).unwrap();
    match plan {
        SubqueryPlan::Filter { predicate, .. } => match predicate {
            SubqueryExpr::Cmp(a, _, _) => assert_eq!(
                *a,
                SubqueryExpr::Column(DepthColumn::local(ColumnBinding::new(9, 4)))
            ),
            other => panic!("expected cmp, got {other:?}"),
        },
        other => panic!("expected filter, got {other:?}"),
    }

    let rewriter = RewriteCorrelatedExpressions::new(HashMap::new(), ColumnBinding::new(9, 4));
    let mut plan = SubqueryPlan::filter(
        subquery_plan(),
        SubqueryExpr::Column(DepthColumn::outer(ColumnBinding::new(0, 2))),
    );
    assert!(rewriter.rewrite_plan(&mut plan).is_err());
}

/// C++ `DependentJoinFlattener`: an uncorrelated subplan becomes a cross
/// product with the correlated-column scan, and the offset points past the
/// subplan's output.
#[test]
fn flattener_cross_products_an_uncorrelated_subplan() {
    let mut flattener = DependentJoinFlattener::new(vec![outer_col()], HashMap::new());
    flattener
        .detect_correlated_expressions(&subquery_plan())
        .unwrap();
    let plan = flattener.push_dependent_join(subquery_plan()).unwrap();
    match plan {
        SubqueryPlan::CrossProduct { left, right, .. } => {
            assert_eq!(left.width(), 1);
            match *right {
                SubqueryPlan::Scan { columns, .. } => assert_eq!(columns, vec!["c1"]),
                other => panic!("expected correlated scan, got {other:?}"),
            }
        }
        other => panic!("expected cross product, got {other:?}"),
    }
    assert_eq!(flattener.correlated_column_base_index(), 1);
    assert_eq!(flattener.base_binding, ColumnBinding::new(0, 0));
}

/// C++ `DependentJoinFlattener`: a correlated projection is pushed and the
/// correlated columns are appended to the projection list.
#[test]
fn flattener_appends_correlated_columns_to_a_projection() {
    let map: HashMap<ColumnBinding, usize> = [(ColumnBinding::new(0, 1), 0)].into_iter().collect();
    let mut flattener = DependentJoinFlattener::new(vec![outer_col()], map);
    let plan = SubqueryPlan::projection(
        SubqueryPlan::filter(
            subquery_plan(),
            SubqueryExpr::eq(
                SubqueryExpr::Column(outer_col()),
                SubqueryExpr::Literal(Value::Int(1)),
            ),
        ),
        vec![SubqueryExpr::col(ColumnBinding::new(1, 0), 0)],
        vec!["x"],
        2,
    );
    flattener.detect_correlated_expressions(&plan).unwrap();
    let pushed = flattener.push_dependent_join(plan).unwrap();
    match pushed {
        SubqueryPlan::Projection { exprs, .. } => {
            assert_eq!(exprs.len(), 2);
            assert_eq!(
                exprs[1],
                SubqueryExpr::Column(DepthColumn::local(ColumnBinding::new(0, 0)))
            );
        }
        other => panic!("expected projection, got {other:?}"),
    }
    assert_eq!(flattener.correlated_expression_offset, 1);
}

/// C++ `SubqueryUnnest::UnnestUncorrelated`: a scalar subquery becomes a
/// cross product over `Limit(1)` + `first()`, and the returned expression
/// refers to the aggregate output.
#[test]
fn unnest_uncorrelated_scalar_builds_limit_aggregate_cross() {
    let mut root = SubqueryPlan::scan("t", vec!["a"], 0);
    let mut context = BindContext::new();
    let mut expr = SubqueryExpr::Subquery(Box::new(BoundSubquery::new(
        SubqueryType::Scalar,
        subquery_plan(),
    )));
    SubqueryUnnest::unnest_subqueries(&mut expr, &mut root, &mut context).unwrap();
    assert!(matches!(root, SubqueryPlan::CrossProduct { .. }));
    match root {
        SubqueryPlan::CrossProduct { right, .. } => match *right {
            SubqueryPlan::Aggregate { input, aggs, .. } => {
                assert!(matches!(*input, SubqueryPlan::Limit { n: 1, .. }));
                assert_eq!(aggs.len(), 1);
            }
            other => panic!("expected aggregate, got {other:?}"),
        },
        _ => unreachable!(),
    }
    assert!(matches!(expr, SubqueryExpr::Column(_)));
}

/// C++ `UnnestUncorrelated`: an `IN` subquery becomes a mark join and the
/// result is the mark column.
#[test]
fn unnest_uncorrelated_in_builds_a_mark_join() {
    let mut root = SubqueryPlan::scan("t", vec!["a"], 0);
    let mut context = BindContext::new();
    let mut sub = BoundSubquery::new(SubqueryType::In, subquery_plan());
    sub.left = Some(SubqueryExpr::col(ColumnBinding::new(0, 0), 0));
    let mut expr = SubqueryExpr::Subquery(Box::new(sub));
    SubqueryUnnest::unnest_subqueries(&mut expr, &mut root, &mut context).unwrap();
    match root {
        SubqueryPlan::Join {
            conditions, mark, ..
        } => {
            assert!(mark);
            assert_eq!(conditions.len(), 1);
        }
        other => panic!("expected mark join, got {other:?}"),
    }
    assert!(matches!(expr, SubqueryExpr::Column(_)));
}

/// C++ `UnnestUncorrelated`: EXISTS is rejected, matching the reference.
#[test]
fn unnest_uncorrelated_exists_is_rejected() {
    let mut root = SubqueryPlan::scan("t", vec!["a"], 0);
    let mut context = BindContext::new();
    let mut expr = SubqueryExpr::Subquery(Box::new(BoundSubquery::new(
        SubqueryType::Exists,
        subquery_plan(),
    )));
    assert!(SubqueryUnnest::unnest_subqueries(&mut expr, &mut root, &mut context).is_err());
}

/// C++ `UnnestCorrelated`: a correlated EXISTS becomes a mark join with an
/// equality condition on the correlated column.
#[test]
fn unnest_correlated_exists_builds_mark_join_conditions() {
    let mut root = SubqueryPlan::scan("t", vec!["a"], 0);
    let mut context = BindContext::new();
    let sub = BoundSubquery::new(
        SubqueryType::Exists,
        SubqueryPlan::filter(
            subquery_plan(),
            SubqueryExpr::eq(
                SubqueryExpr::Column(outer_col()),
                SubqueryExpr::Literal(Value::Int(1)),
            ),
        ),
    )
    .with_correlated(vec![outer_col()]);
    let mut expr = SubqueryExpr::Subquery(Box::new(sub));
    SubqueryUnnest::unnest_subqueries(&mut expr, &mut root, &mut context).unwrap();
    match root {
        SubqueryPlan::Join {
            conditions, mark, ..
        } => {
            assert!(mark);
            assert_eq!(conditions.len(), 1);
        }
        other => panic!("expected mark join, got {other:?}"),
    }
}
