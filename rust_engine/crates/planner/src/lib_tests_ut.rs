use super::*;
use parser::SelectAgg;

fn tables() -> Vec<(String, Vec<String>)> {
    vec![("t".into(), vec!["id".into(), "name".into()])]
}

#[test]
fn plan_scan_only() {
    let p = plan_select(
        &[SelectItem::Star],
        &tables(),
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
    assert_eq!(
        p,
        LogicalPlan::Scan {
            table: "t".into(),
            columns: vec!["id".into(), "name".into()]
        }
    );
}

/// A nested query must be resolved by the caller: the planner cannot run a
/// `SELECT`, and an unresolved `EXISTS`/`SUBQUERY` would compile to an
/// unknown function, which evaluates to `NULL` (a silent false).
#[test]
fn plan_select_rejects_unresolved_subqueries() {
    let exists = ExprAst::Func {
        name: "EXISTS".into(),
        args: vec![ExprAst::Func {
            name: "SUBQUERY".into(),
            args: vec![ExprAst::Literal(Literal::Str("SELECT id FROM t".into()))],
        }],
    };
    let err = plan_select(
        &[SelectItem::Star],
        &tables(),
        None,
        Some(&Predicate::IsTrue(exists)),
        &[],
        None,
        &[],
        None,
        None,
        false,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("subqueries must be resolved"),
        "{err}"
    );
}

/// An unknown scalar function is a planning error, not a NULL column: the
/// reference binder rejects it in `BuildFuncExpr`
/// (`src/planner/expression_binder_impl.cpp:453`) through the catalog registry.
#[test]
fn unknown_scalar_function_is_rejected() {
    let call = |name: &str, arg: ExprAst| SelectItem::Func {
        name: name.into(),
        args: vec![arg],
    };
    let err = plan_select(
        &[call("foobar", ExprAst::Column("id".into()))],
        &tables(),
        None,
        None,
        &[],
        None,
        &[],
        None,
        None,
        false,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("unknown function 'foobar'"),
        "{err}"
    );

    // The same call inside WHERE fails the same way.
    let pred = Predicate::IsTrue(ExprAst::Func {
        name: "foobar".into(),
        args: vec![ExprAst::Column("id".into())],
    });
    let err = plan_select(
        &[SelectItem::Star],
        &tables(),
        None,
        Some(&pred),
        &[],
        None,
        &[],
        None,
        None,
        false,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("unknown function 'foobar'"),
        "{err}"
    );

    // And on the aggregate output (`compile_agg_expr`'s HAVING arm).
    let having = Predicate::IsTrue(ExprAst::Func {
        name: "foobar".into(),
        args: vec![ExprAst::Literal(Literal::Int(1))],
    });
    let err = plan_select(
        &[call("ABS", ExprAst::Literal(Literal::Int(1)))],
        &tables(),
        None,
        None,
        &[ExprAst::Column("id".into())],
        Some(&having),
        &[],
        None,
        None,
        false,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("unknown function 'foobar'"),
        "{err}"
    );
}

/// Functions the registry knows still plan, including the reference's
/// case-insensitive spellings.
#[test]
fn known_scalar_functions_still_plan() {
    for name in ["ABS", "abs", "AbS", "char_length", "JSON_EXTRACT", "year"] {
        let p = plan_select(
            &[SelectItem::Func {
                name: name.into(),
                args: vec![ExprAst::Column("id".into())],
            }],
            &tables(),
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
        let exprs = match p {
            LogicalPlan::Projection { exprs, .. } => exprs,
            other => panic!("expected a projection, got {other:?}"),
        };
        assert!(
            matches!(&exprs[0], Expr::Func { name: n, .. } if n == name),
            "{name} should compile to a scalar call, got {:?}",
            exprs[0]
        );
    }
}

#[test]
fn plan_global_aggregate() {
    let items = vec![
        SelectItem::Aggregate(SelectAgg {
            func: AggFunc::Count,
            args: vec![],
            arg_exprs: vec![],
            distinct: false,
        }),
        SelectItem::Aggregate(SelectAgg {
            func: AggFunc::Sum,
            args: vec!["id".into()],
            arg_exprs: vec![],
            distinct: false,
        }),
    ];
    let p = plan_select(
        &items,
        &tables(),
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
    // the select list is always projected over the aggregate output
    let inner = match p {
        LogicalPlan::Projection { input, .. } => *input,
        other => panic!("expected projection, got {other:?}"),
    };
    match inner {
        LogicalPlan::Aggregate {
            group_keys, aggs, ..
        } => {
            assert!(group_keys.is_empty());
            assert_eq!(aggs.len(), 2);
            assert_eq!(aggs[1].3, "sum(id)");
        }
        other => panic!("expected aggregate, got {other:?}"),
    }
}

#[test]
fn plan_join() {
    let t = vec![
        ("a".to_string(), vec!["aid".to_string(), "an".to_string()]),
        ("b".to_string(), vec!["bid".to_string(), "bn".to_string()]),
    ];
    let j = JoinClause {
        table: "b".into(),
        left: "aid".into(),
        right: "bid".into(),
        kind: parser::JoinKind::Inner,
    };
    let p = plan_select(
        &[SelectItem::Star],
        &t,
        Some(&j),
        None,
        &[],
        None,
        &[],
        None,
        None,
        false,
    )
    .unwrap();
    match p {
        LogicalPlan::Join {
            left_key,
            right_key,
            left_width,
            ..
        } => {
            assert_eq!((left_key, right_key, left_width), (0, 0, 2));
        }
        other => panic!("expected join, got {other:?}"),
    }
}

/// `plan_select` finishes with `ColumnPruner` + `ColumnRemapper`: the scan
/// keeps only the projected column, and the projection's binding is
/// rewritten onto the compacted position.
#[test]
fn plan_select_prunes_unreferenced_scan_columns() {
    let tables = vec![(
        "t".to_string(),
        vec!["a".to_string(), "b".to_string(), "c".to_string()],
    )];
    let p = plan_select(
        &[SelectItem::Column("b".into())],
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
    match p {
        LogicalPlan::Projection {
            input,
            exprs,
            names,
        } => {
            assert_eq!(exprs, vec![Expr::Column(0)]);
            assert_eq!(names, vec!["b".to_string()]);
            assert!(matches!(*input, LogicalPlan::Scan { columns, .. } if columns == ["b"]));
        }
        other => panic!("expected projection, got {other:?}"),
    }
}

/// A column only the filter reads survives pruning, and its reference is
/// remapped together with the projected one.
#[test]
fn plan_select_keeps_filter_columns() {
    let tables = vec![(
        "t".to_string(),
        vec!["a".to_string(), "b".to_string(), "c".to_string()],
    )];
    let p = plan_select(
        &[SelectItem::Column("c".into())],
        &tables,
        None,
        Some(&Predicate::simple("b", parser::CmpOp::Gt, Literal::Int(1))),
        &[],
        None,
        &[],
        None,
        None,
        false,
    )
    .unwrap();
    match p {
        LogicalPlan::Projection { input, exprs, .. } => {
            assert_eq!(exprs, vec![Expr::Column(1)]);
            match *input {
                LogicalPlan::Filter { input, predicate } => {
                    assert_eq!(
                        predicate,
                        Expr::Cmp(
                            Box::new(Expr::Column(0)),
                            parser::CmpOp::Gt,
                            Box::new(Expr::Literal(Value::Int(1)))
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

#[test]
fn unknown_and_ambiguous_columns() {
    assert!(plan_select(
        &[SelectItem::Column("nope".into())],
        &tables(),
        None,
        None,
        &[],
        None,
        &[],
        None,
        None,
        false,
    )
    .is_err());
    let dup = vec![
        ("a".to_string(), vec!["k".to_string()]),
        ("b".to_string(), vec!["k".to_string()]),
    ];
    assert!(plan_select(
        &[SelectItem::Column("k".into())],
        &dup,
        None,
        None,
        &[],
        None,
        &[],
        None,
        None,
        false,
    )
    .is_err());
}
