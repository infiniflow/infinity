use super::*;
use parser::{CmpOp, Literal, SelectItem};

fn tables() -> Vec<(String, Vec<String>)> {
    vec![("t".to_string(), vec!["id".to_string(), "name".to_string()])]
}

/// C++ `QueryBinder::BindSelect`: the bound statement carries the plan and
/// the output names the client sees.
#[test]
fn binds_a_select_with_where_and_limit() {
    let binder = QueryBinder::new();
    let bound = binder
        .bind_select(&SelectBindRequest {
            items: &[SelectItem::Column("id".into())],
            tables: &tables(),
            join: None,
            where_pred: Some(&Predicate::simple("id", CmpOp::Ge, Literal::Int(1))),
            group_by: &[],
            having: None,
            order_by: &[],
            limit: Some(10),
            offset: None,
            distinct: false,
        })
        .unwrap();
    assert_eq!(bound.output_names, vec!["id".to_string()]);
    // `bound_select_statement_impl.cpp:840-860` puts LIMIT below the final
    // project; the binder normalizes to that shape.
    match bound.plan {
        LogicalPlan::Projection { input, .. } => match *input {
            LogicalPlan::Limit { input, n } => {
                assert_eq!(n, 10);
                assert!(matches!(*input, LogicalPlan::Filter { .. }));
            }
            other => panic!("expected limit under the projection, got {other:?}"),
        },
        other => panic!("expected projection on top, got {other:?}"),
    }
}

/// C++ `BuildFromClause` / `BuildJoin`: two tables become a join with the
/// left/right key positions bound.
#[test]
fn binds_a_join_source() {
    let binder = QueryBinder::new();
    let tables = vec![
        ("a".to_string(), vec!["aid".to_string()]),
        ("b".to_string(), vec!["bid".to_string()]),
    ];
    let join = JoinClause {
        table: "b".into(),
        left: "aid".into(),
        right: "bid".into(),
        kind: parser::JoinKind::Inner,
    };
    match binder.bind_from(&tables, Some(&join)).unwrap() {
        LogicalPlan::Join {
            left_key,
            right_key,
            left_width,
            ..
        } => assert_eq!((left_key, right_key, left_width), (0, 0, 1)),
        other => panic!("expected join, got {other:?}"),
    }
}

/// C++ `BindSelect`: the root `BindContext` resolves the select list, so a
/// qualified `t1.col` binds to that table's column and a column both joined
/// tables produce is ambiguous when written unqualified.
#[test]
fn binds_qualified_columns_through_the_bind_context() {
    let binder = QueryBinder::new();
    let tables = vec![
        ("t1".to_string(), vec!["id".to_string(), "name".to_string()]),
        (
            "t2".to_string(),
            vec!["id".to_string(), "other".to_string()],
        ),
    ];
    let join = JoinClause {
        table: "t2".into(),
        left: "id".into(),
        right: "id".into(),
        kind: parser::JoinKind::Inner,
    };

    // `t1.name`: the flat tuple is (t1.id, t1.name, t2.id, t2.other), so the
    // scan of `t1` keeps `name`.
    let bound = binder
        .bind_select(&SelectBindRequest {
            items: &[SelectItem::Column("t1.name".into())],
            tables: &tables,
            join: Some(&join),
            where_pred: None,
            group_by: &[],
            having: None,
            order_by: &[],
            limit: None,
            offset: None,
            distinct: false,
        })
        .unwrap();
    assert_eq!(bound.output_names, vec!["name".to_string()]);
    // The join key keeps `t1.id`; `t1.name` binds at flat position 1, and
    // nothing on the right side is read.
    match &bound.plan {
        LogicalPlan::Projection { exprs, .. } => assert_eq!(exprs, &[Expr::Column(1)]),
        other => panic!("expected a projection, got {other:?}"),
    }
    assert_eq!(
        scan_columns(&bound.plan, "t2").as_deref(),
        Some(&["id".to_string()][..]),
        "{:?}",
        bound.plan
    );

    // A qualified column in WHERE binds the same way.
    let bound = binder
        .bind_select(&SelectBindRequest {
            items: &[SelectItem::Star],
            tables: &tables,
            join: Some(&join),
            where_pred: Some(&Predicate::simple("t2.other", CmpOp::Eq, Literal::Int(1))),
            group_by: &[],
            having: None,
            order_by: &[],
            limit: None,
            offset: None,
            distinct: false,
        })
        .unwrap();
    assert_eq!(
        scan_columns(&bound.plan, "t2").as_deref(),
        Some(&["id".to_string(), "other".to_string()][..]),
        "{:?}",
        bound.plan
    );

    // `id` exists in both tables: unqualified is ambiguous.
    let err = binder
        .bind_select(&SelectBindRequest {
            items: &[SelectItem::Column("id".into())],
            tables: &tables,
            join: Some(&join),
            where_pred: None,
            group_by: &[],
            having: None,
            order_by: &[],
            limit: None,
            offset: None,
            distinct: false,
        })
        .unwrap_err();
    assert!(
        err.to_string().contains("Ambiguous column table_name: id"),
        "{err}"
    );

    // Qualifying it resolves.
    assert!(binder
        .bind_select(&SelectBindRequest {
            items: &[SelectItem::Column("t2.id".into())],
            tables: &tables,
            join: Some(&join),
            where_pred: None,
            group_by: &[],
            having: None,
            order_by: &[],
            limit: None,
            offset: None,
            distinct: false,
        })
        .is_ok());
}

/// The scan of `table` anywhere in `plan`.
fn scan_columns(plan: &LogicalPlan, table: &str) -> Option<Vec<String>> {
    match plan {
        LogicalPlan::Scan {
            table: scanned,
            columns,
        }
        | LogicalPlan::IndexScan {
            table: scanned,
            columns,
            ..
        } => (scanned == table).then(|| columns.clone()),
        LogicalPlan::Join { left, right, .. } => {
            scan_columns(left, table).or_else(|| scan_columns(right, table))
        }
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. }
        | LogicalPlan::Projection { input, .. }
        | LogicalPlan::Aggregate { input, .. } => scan_columns(input, table),
        LogicalPlan::CrossProduct { tables } => tables
            .iter()
            .find(|(name, _)| name == table)
            .map(|(_, cols)| cols.clone()),
        LogicalPlan::Values { .. } => None,
    }
}

/// C++ `BindInsert` / `BindDelete` / `BindUpdate`: DML binds names to
/// positions and keeps the literal rows.
#[test]
fn binds_insert_delete_and_update() {
    let binder = QueryBinder::new();
    let schema = vec!["id".to_string(), "name".to_string()];

    let insert = binder
        .bind_insert(
            "t",
            Some(&["name".to_string()]),
            &[vec![Literal::Str("a".into())]],
            &schema,
        )
        .unwrap();
    assert_eq!(insert.columns, vec!["name".to_string()]);
    assert_eq!(insert.rows, vec![vec![Value::Str("a".into())]]);
    assert!(binder
        .bind_insert("t", None, &[vec![Literal::Int(1)]], &schema)
        .is_err());

    let delete = binder
        .bind_delete(
            "t",
            Some(&Predicate::simple("id", CmpOp::Eq, Literal::Int(2))),
            &schema,
        )
        .unwrap();
    assert_eq!(delete.table, "t");
    assert!(delete.predicate.is_some());

    let update = binder
        .bind_update(
            "t",
            &[(
                "name".to_string(),
                ExprAst::Literal(Literal::Str("b".into())),
            )],
            None,
            &schema,
        )
        .unwrap();
    assert_eq!(update.assignments.len(), 1);
    assert_eq!(update.assignments[0].0, 1);
    assert!(binder
        .bind_update(
            "t",
            &[("missing".to_string(), ExprAst::Literal(Literal::Int(1)))],
            None,
            &schema
        )
        .is_err());
}

/// `QueryBinder::bind_subquery` + `CorrelatedExpressionsDetector`: a
/// predicate that names an enclosing column binds at depth 1 and is
/// reported as correlated; one that only reads the subquery's own table is
/// not.
#[test]
fn binds_subqueries_and_detects_correlation() {
    let binder = QueryBinder::new();
    let local = vec!["u".to_string()];
    let outer = vec!["t".to_string()];
    let items = [SelectItem::Column("u".into())];

    let uncorrelated = Predicate::Cmp(
        ExprAst::Column("u".into()),
        CmpOp::Eq,
        ExprAst::Literal(Literal::Int(1)),
    );
    let bound = binder
        .bind_subquery(
            SubqueryType::Exists,
            Some("s"),
            &local,
            &items,
            Some(&uncorrelated),
            &outer,
        )
        .unwrap();
    assert!(bound.correlated_columns.is_empty());

    let correlated = Predicate::Cmp(
        ExprAst::Column("u".into()),
        CmpOp::Eq,
        ExprAst::Column("t".into()),
    );
    let bound = binder
        .bind_subquery(
            SubqueryType::Exists,
            Some("s"),
            &local,
            &items,
            Some(&correlated),
            &outer,
        )
        .unwrap();
    assert_eq!(bound.correlated_columns.len(), 1);
    assert_eq!(bound.correlated_columns[0].depth, 1);
}

/// The predicate of a subquery whose single projection is a plain column:
/// `Projection(Filter(Scan))`, so the `WHERE` predicate lives one level
/// below the projection.
fn subquery_predicate(plan: &SubqueryPlan) -> &SubqueryExpr {
    let SubqueryPlan::Projection { input, .. } = plan else {
        panic!("expected a projection, got {plan:?}");
    };
    let SubqueryPlan::Filter { predicate, .. } = input.as_ref() else {
        panic!("expected a filter, got {input:?}");
    };
    predicate
}

/// A qualifier naming another table is an outer reference even when the
/// bare column also exists locally (round-4 review G2).
#[test]
fn a_qualified_outer_reference_is_not_shadowed_by_a_local_column() {
    let binder = QueryBinder::new();
    let local = vec!["a".to_string()];
    let outer = vec!["a".to_string()];
    let items = [SelectItem::Column("a".into())];
    let pred = Predicate::Cmp(
        ExprAst::Column("s.a".into()),
        CmpOp::Eq,
        ExprAst::Column("o.a".into()),
    );
    let bound = binder
        .bind_subquery(
            SubqueryType::Exists,
            Some("s"),
            &local,
            &items,
            Some(&pred),
            &outer,
        )
        .unwrap();
    assert_eq!(bound.correlated_columns.len(), 1, "{bound:?}");
    assert_eq!(bound.correlated_columns[0].depth, 1);
    // Correlation alone cannot distinguish the two bindings: `s.a` bound
    // as an outer reference would dedupe with `o.a` and still yield one
    // correlated column. Assert the sides themselves.
    let SubqueryExpr::Cmp(left, CmpOp::Eq, right) = subquery_predicate(&bound.plan) else {
        panic!("expected an equality, got {:?}", bound.plan);
    };
    assert_eq!(
        **left,
        SubqueryExpr::col(ColumnBinding::new(0, 0), 0),
        "`s.a` must read the subquery's own scan"
    );
    assert_eq!(
        **right,
        SubqueryExpr::col(ColumnBinding::new(0, 0), 1),
        "`o.a` must read the enclosing query"
    );
}

/// A qualifier that *is* the subquery's own table keeps the reference
/// local; a database-qualified `db.s.a` normalises to the same table.
#[test]
fn a_qualified_local_reference_binds_to_the_subquery_scan() {
    let binder = QueryBinder::new();
    let local = vec!["a".to_string()];
    let outer = vec!["a".to_string()];
    let items = [SelectItem::Column("a".into())];
    for qualifier in ["s.a", "db.s.a"] {
        let pred = Predicate::Cmp(
            ExprAst::Column(qualifier.into()),
            CmpOp::Eq,
            ExprAst::Literal(Literal::Int(1)),
        );
        let bound = binder
            .bind_subquery(
                SubqueryType::Exists,
                Some("s"),
                &local,
                &items,
                Some(&pred),
                &outer,
            )
            .unwrap();
        assert!(bound.correlated_columns.is_empty(), "{bound:?}");
        let SubqueryExpr::Cmp(left, CmpOp::Eq, _) = subquery_predicate(&bound.plan) else {
            panic!("expected an equality, got {:?}", bound.plan);
        };
        assert_eq!(
            **left,
            SubqueryExpr::col(ColumnBinding::new(0, 0), 0),
            "`{qualifier}` must read the subquery's own scan"
        );
    }
}

/// C++ `BindExpression`: a select expression is resolved against the bound
/// schema, so later stages only see positions.
#[test]
fn binds_an_expression_to_positions() {
    let binder = QueryBinder::new();
    let schema = vec!["id".to_string(), "name".to_string()];
    assert_eq!(
        binder
            .bind_expression(&ExprAst::Column("name".into()), &schema)
            .unwrap(),
        Expr::Column(1)
    );
    assert!(binder
        .bind_expression(&ExprAst::Column("missing".into()), &schema)
        .is_err());
}
