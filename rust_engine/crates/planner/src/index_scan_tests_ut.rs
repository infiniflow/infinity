use super::*;
use expression::Value;
use parser::CmpOp;

fn catalog() -> IndexCatalog {
    IndexCatalog::new(&[
        ("id", ColumnKind::BigInt),
        ("name", ColumnKind::Varchar),
        ("score", ColumnKind::Double),
        ("ok", ColumnKind::Boolean),
        ("small", ColumnKind::Integer),
    ])
    .with_secondary("id", false)
    .with_secondary("name", false)
    .with_secondary("ok", false)
}

fn col(i: usize) -> Expr {
    Expr::Column(i)
}

fn cmp(a: Expr, op: CmpOp, b: Expr) -> Expr {
    Expr::Cmp(Box::new(a), op, Box::new(b))
}

/// C++ `FilterExpressionPushDownHelper::CalcValueResult` and
/// `SimplifyCompareTypeAndValue`: a strict comparison becomes inclusive
/// with the adjacent value.
#[test]
fn helper_folds_constants_and_rewrites_strict_bounds() {
    let e = Expr::Binary(
        Box::new(Expr::Literal(Value::Int(2))),
        parser::BinOp::Add,
        Box::new(Expr::Literal(Value::Int(3))),
    );
    assert_eq!(
        FilterExpressionPushDownHelper::calc_value_result(&e).unwrap(),
        Value::Int(5)
    );
    let mut value = Value::Int(10);
    let mut cmp = FilterCompareType::Greater;
    FilterExpressionPushDownHelper::simplify_compare_type_and_value(&mut value, &mut cmp);
    assert_eq!(
        (value, cmp),
        (Value::Int(11), FilterCompareType::GreaterEqual)
    );
    let mut value = Value::Str("abc".into());
    let mut cmp = FilterCompareType::Greater;
    FilterExpressionPushDownHelper::simplify_compare_type_and_value(&mut value, &mut cmp);
    assert_eq!(cmp, FilterCompareType::GreaterEqual);
    assert_eq!(value, Value::Str("abc\0".into()));
}

/// C++ `UnwindCast`: `CAST(int_col AS BIGINT) >= 5` narrows back to the
/// underlying integer column.
#[test]
fn helper_unwinds_a_cast_to_the_source_column() {
    let cast = Expr::Func {
        name: "cast".into(),
        args: vec![col(4), Expr::Literal(Value::Str("BigInt".into()))],
    };
    let got = FilterExpressionPushDownHelper::unwind_cast(
        &cast,
        Value::Int(5),
        FilterCompareType::GreaterEqual,
        &catalog(),
    )
    .unwrap();
    assert_eq!(got.column_id, 4);
    assert_eq!(got.value, Value::Int(5));
    assert_eq!(got.functional, None);
    // A value outside the source range is always false.
    let got = FilterExpressionPushDownHelper::unwind_cast(
        &cast,
        Value::Int(i64::MIN),
        FilterCompareType::LessEqual,
        &catalog(),
    )
    .unwrap();
    assert_eq!(got.compare_type, FilterCompareType::AlwaysFalse);
}

/// C++ `EncodeJsonInteger` / `EncodeJsonDouble` / `BuildJsonTerm`.
#[test]
fn helper_encodes_json_terms_in_sortable_order() {
    let neg = FilterExpressionPushDownHelper::encode_json_integer(-1);
    let zero = FilterExpressionPushDownHelper::encode_json_integer(0);
    assert!(neg < zero);
    assert_eq!(zero, "8000000000000000");
    let neg = FilterExpressionPushDownHelper::encode_json_double(-1.0);
    let pos = FilterExpressionPushDownHelper::encode_json_double(1.0);
    assert!(neg < pos);
    let mut cmp = FilterCompareType::Equal;
    assert_eq!(
        FilterExpressionPushDownHelper::build_json_term(
            "json_extract_int",
            "$.a",
            &Value::Int(1),
            &mut cmp
        ),
        "$.a:i:8000000000000001"
    );
    let mut cmp = FilterCompareType::Greater;
    let term = FilterExpressionPushDownHelper::build_json_term(
        "json_extract_string",
        "$.a",
        &Value::Str("x".into()),
        &mut cmp,
    );
    assert_eq!(cmp, FilterCompareType::GreaterEqual);
    assert_eq!(term, "$.a:s:x\u{1}");
}

/// C++ `ExpressionIndexScanInfo::BuildTree`: a column/value comparison on
/// an indexed column is `kSecondaryIndexValueCompareExpr`; an unindexed
/// column stays unknown.
#[test]
fn expression_info_tree_classifies_secondary_comparisons() {
    let e = cmp(col(0), CmpOp::Gt, Expr::Literal(Value::Int(3)));
    let tree = ExpressionInfoTree::build(&e, &catalog());
    assert_eq!(tree.info, IndexScanInfo::SecondaryIndexValueCompareExpr);
    let e = cmp(Expr::Literal(Value::Int(3)), CmpOp::Lt, col(0));
    let tree = ExpressionInfoTree::build(&e, &catalog());
    assert_eq!(tree.info, IndexScanInfo::ValueSecondaryIndexCompareExpr);
    // Varchar only supports equality.
    let e = cmp(col(1), CmpOp::Gt, Expr::Literal(Value::Str("m".into())));
    let tree = ExpressionInfoTree::build(&e, &catalog());
    assert_eq!(tree.info, IndexScanInfo::UnknownExpr);
    let e = cmp(col(1), CmpOp::Eq, Expr::Literal(Value::Str("m".into())));
    let tree = ExpressionInfoTree::build(&e, &catalog());
    assert_eq!(tree.info, IndexScanInfo::SecondaryIndexValueCompareExpr);
}

/// `FilterExpressionPushDown::PushDownToIndexScan`: AND splits into an
/// index filter and a leftover; the evaluator covers the index part.
#[test]
fn pushdown_splits_index_and_leftover_filters() {
    let indexed = cmp(col(0), CmpOp::Gt, Expr::Literal(Value::Int(3)));
    let leftover = Expr::IsNull(Box::new(col(3)), false);
    let expression = Expr::And(Box::new(indexed.clone()), Box::new(leftover.clone()));
    let result =
        FilterExpressionPushDown::push_down_to_index_scan(&expression, &catalog()).unwrap();
    assert_eq!(result.index_filter, Some(indexed));
    assert_eq!(result.leftover_filter, Some(leftover));
    assert_eq!(
        result.index_filter_evaluator.kind(),
        EvaluatorType::SecondaryIndex
    );
}

/// C++ `IndexScanBuilder`: `Filter(Scan)` yields a candidate whose evaluator
/// is `AllTrue` when nothing is indexable.
#[test]
fn index_scan_builder_reports_candidates_and_leftover() {
    let scan = LogicalPlan::Scan {
        table: "t".into(),
        columns: vec!["id".into(), "ok".into()],
    };
    let predicate = cmp(col(0), CmpOp::Ge, Expr::Literal(Value::Int(1)));
    let plan = LogicalPlan::Filter {
        input: Box::new(scan.clone()),
        predicate: predicate.clone(),
    };
    let built = IndexScanBuilder::build(plan, &catalog()).unwrap();
    assert_eq!(built.candidates.len(), 1);
    assert_eq!(built.candidates[0].table, "t");
    assert_eq!(built.candidates[0].index_filter, predicate);
    assert_eq!(built.candidates[0].leftover_filter, None);
    assert!(matches!(built.plan, LogicalPlan::IndexScan { .. }));

    // A non-indexed predicate keeps the filter and reports no candidate.
    let plan = LogicalPlan::Filter {
        input: Box::new(scan),
        predicate: Expr::IsNull(Box::new(col(1)), false),
    };
    let built = IndexScanBuilder::build(plan, &catalog()).unwrap();
    assert!(built.candidates.is_empty());
    assert!(matches!(built.plan, LogicalPlan::Filter { .. }));
}

/// A `filter_fulltext` conjunct is answered by the evaluator **alone**. C++
/// consumes the `FilterFulltextExpression` into the index scan, and keeping
/// it above the scan made the expression interpreter's raw-word matcher the
/// final answer: the index matched `family` through the stem `famili` and the
/// residual then threw the row away. A comparison conjunct stays - a
/// secondary index's ranges only narrow candidates.
#[test]
fn the_index_scan_rule_drops_the_answered_fulltext_predicate() {
    let scan = || LogicalPlan::Scan {
        table: "t".into(),
        columns: vec!["id".into(), "name".into()],
    };
    let fulltext = Expr::FullText(1, "family".into(), String::new());
    // Alone: the plan is the index scan, nothing is left to re-check.
    let plan = LogicalPlan::Filter {
        input: Box::new(scan()),
        predicate: fulltext.clone(),
    };
    let mut optimizer = crate::optimize::Optimizer::new();
    optimizer.add_rule(Box::new(IndexScanRule::new(catalog(), None)));
    let out = optimizer.optimize(plan).unwrap();
    assert!(
        matches!(out, LogicalPlan::IndexScan { .. }),
        "the fulltext predicate is the index scan's, got {out:?}"
    );
    // Conjoined with a comparison: only the comparison stays above it.
    let compare = cmp(col(0), CmpOp::Ge, Expr::Literal(Value::Int(1)));
    let plan = LogicalPlan::Filter {
        input: Box::new(scan()),
        predicate: Expr::And(Box::new(compare.clone()), Box::new(fulltext)),
    };
    let out = optimizer.optimize(plan).unwrap();
    let LogicalPlan::Filter {
        input,
        predicate: residual,
    } = &out
    else {
        panic!("expected the comparison to stay above the scan, got {out:?}");
    };
    assert_eq!(residual, &compare);
    assert!(matches!(input.as_ref(), LogicalPlan::IndexScan { .. }));
}

/// `IndexScanRule` is the optimizer-rule form of the builder: it rewrites
/// the plan (the answered predicate is pushed down, the original stays as
/// the residual above the scan) and publishes the candidate for the
/// executor.
#[test]
fn the_index_scan_rule_writes_the_candidate_into_the_plan() {
    let scan = LogicalPlan::Scan {
        table: "t".into(),
        columns: vec!["id".into(), "ok".into()],
    };
    let predicate = cmp(col(0), CmpOp::Ge, Expr::Literal(Value::Int(1)));
    let plan = LogicalPlan::Filter {
        input: Box::new(scan),
        predicate: predicate.clone(),
    };
    let rule = IndexScanRule::new(catalog(), None);
    let mut optimizer = crate::optimize::Optimizer::new();
    optimizer.add_rule(Box::new(rule));
    let out = optimizer.optimize(plan).unwrap();
    // The scan answers the predicate by narrowing candidates, so the
    // predicate stays above it: the port's index evaluator refines a row
    // set, it does not stand in for the comparison itself.
    let LogicalPlan::Filter {
        input,
        predicate: residual,
    } = &out
    else {
        panic!("expected a filter over an index scan, got {out:?}");
    };
    assert_eq!(residual, &predicate);
    let LogicalPlan::IndexScan {
        candidate,
        table,
        columns,
    } = input.as_ref()
    else {
        panic!("expected an index scan, got {input:?}");
    };
    assert_eq!(table, "t");
    assert_eq!(columns, &vec!["id".to_string(), "ok".to_string()]);
    assert_eq!(candidate.index_filter, predicate);
    // A predicate nothing can answer leaves a plain scan.
    let rule = IndexScanRule::new(catalog(), None);
    let mut optimizer = crate::optimize::Optimizer::new();
    optimizer.add_rule(Box::new(rule));
    let plan = LogicalPlan::Filter {
        input: Box::new(LogicalPlan::Scan {
            table: "t".into(),
            columns: vec!["id".into(), "ok".into()],
        }),
        predicate: Expr::IsNull(Box::new(col(1)), false),
    };
    let out = optimizer.optimize(plan).unwrap();
    assert!(matches!(out, LogicalPlan::Filter { .. }));
    let LogicalPlan::Filter { input, .. } = out else {
        unreachable!()
    };
    assert!(matches!(*input, LogicalPlan::Scan { .. }));
}

struct RangeIndex {
    rows: Vec<(usize, Value, u32)>,
}

impl SecondaryIndexProvider for RangeIndex {
    fn range_rows(&self, column_id: usize, start: &Value, end: &Value) -> Vec<u32> {
        self.rows
            .iter()
            .filter(|(c, v, _)| {
                *c == column_id
                    && cmp_value(v, start) != Ordering::Less
                    && cmp_value(v, end) != Ordering::Greater
            })
            .map(|(_, _, r)| *r)
            .collect()
    }
}

/// C++ `IndexFilterEvaluatorSecondary::Evaluate`: only rows inside the
/// range survive. `Merge` merges intervals per column.
#[test]
fn secondary_evaluator_merges_ranges_and_filters_rows() {
    let mut a = IndexFilterEvaluatorSecondary::make(
        col(0),
        0,
        ColumnKind::BigInt,
        false,
        FilterCompareType::GreaterEqual,
        Value::Int(2),
    )
    .unwrap();
    let b = IndexFilterEvaluatorSecondary::make(
        col(0),
        0,
        ColumnKind::BigInt,
        false,
        FilterCompareType::LessEqual,
        Value::Int(3),
    )
    .unwrap();
    a.merge(&b, EvaluatorType::And).unwrap();
    assert_eq!(a.ranges, vec![(Value::Int(2), Value::Int(3))]);
    let index = RangeIndex {
        rows: vec![
            (0, Value::Int(1), 0),
            (0, Value::Int(2), 1),
            (0, Value::Int(3), 2),
            (0, Value::Int(4), 3),
        ],
    };
    let ctx = IndexEvalContext::new(4).with_secondary(&index);
    let mask = a.evaluate(&ctx).unwrap();
    assert_eq!(mask.count_true(), 2);
    assert!(mask.is_true(1) && mask.is_true(2));
}

struct TestFulltext {
    docs: Vec<(&'static str, Vec<u32>)>,
}

impl FulltextIndex for TestFulltext {
    fn postings(&self, _column: usize, _index: Option<&str>, term: &str) -> Vec<u32> {
        self.docs
            .iter()
            .find(|(t, _)| *t == term)
            .map(|(_, d)| d.clone())
            .unwrap_or_default()
    }
}

/// C++ `IndexFilterEvaluatorFulltext::Evaluate`: AND/OR query trees over
/// the term postings, plus `minimum_should_match` for OR.
#[test]
fn fulltext_evaluator_combines_term_postings() {
    let index = TestFulltext {
        docs: vec![("rust", vec![0, 1]), ("db", vec![1, 2])],
    };
    let mut evaluator = IndexFilterEvaluatorFulltext::new(
        Expr::FullText(0, "rust db".into(), String::new()),
        FulltextQuery::And(vec![
            FulltextQuery::Term("rust".into()),
            FulltextQuery::Term("db".into()),
        ]),
    );
    evaluator.optimize_query_tree();
    let ctx = IndexEvalContext::new(3).with_fulltext(&index);
    let mask = evaluator.evaluate(&ctx).unwrap();
    assert_eq!(mask.count_true(), 1);
    assert!(mask.is_true(1));

    let mut or_evaluator = evaluator.clone();
    or_evaluator.query_tree = FulltextQuery::Or(vec![
        FulltextQuery::Term("rust".into()),
        FulltextQuery::Term("db".into()),
    ]);
    or_evaluator.minimum_should_match = 2;
    let mask = or_evaluator.evaluate(&ctx).unwrap();
    assert_eq!(mask.count_true(), 1);
    assert!(mask.is_true(1));
}

#[test]
fn fulltext_group_scores_infinite_boosts_even_at_zero_threshold() {
    let index = TestFulltext {
        docs: vec![("rare", vec![0])],
    };
    let ctx = IndexEvalContext::new(1).with_fulltext(&index);
    let mut field = IndexFilterEvaluatorFulltext::new(
        Expr::FullText(0, "rare".into(), String::new()),
        FulltextQuery::Term("rare".into()),
    );
    field.boost = f32::INFINITY;
    let group = IndexFilterEvaluatorFulltextGroup {
        fields: vec![field],
        score_threshold: 0.0,
        threshold_group: None,
    };
    let mask = group.evaluate_with_budget(&ctx, |_| Ok(())).unwrap();
    assert!(!mask.is_true(0));
}

#[test]
fn sparse_multi_term_filters_charge_for_postings_only() {
    use std::cell::Cell;
    let terms = vec![
        FulltextQuery::Term("a".into()),
        FulltextQuery::Term("b".into()),
    ];
    let mut any_two = terms.clone();
    any_two.push(FulltextQuery::Term("c".into()));
    for query in [
        FulltextQuery::And(terms.clone()),
        FulltextQuery::Or(terms),
        FulltextQuery::Or(any_two),
    ] {
        let mut evaluator = IndexFilterEvaluatorFulltext::new(
            Expr::FullText(0, "a b".into(), String::new()),
            query,
        );
        evaluator.minimum_should_match = 2;
        let empty = TestFulltext { docs: Vec::new() };
        let ctx = IndexEvalContext::new(1_000_000).with_fulltext(&empty);
        let remaining = Cell::new(0usize);
        let reserve = |bytes| {
            let left = remaining
                .get()
                .checked_sub(bytes)
                .ok_or_else(|| Error::ResourceLimit("postings".into()))?;
            remaining.set(left);
            Ok(())
        };
        let mask = evaluator.evaluate_with_budget(&ctx, reserve).unwrap();
        assert_eq!(mask.count_true(), 0);

        let index = TestFulltext {
            docs: vec![("a", vec![1, 999_999]), ("b", vec![999_999])],
        };
        let ctx = ctx.with_fulltext(&index);
        assert!(matches!(
            evaluator.evaluate_with_budget(&ctx, reserve),
            Err(Error::ResourceLimit(_))
        ));
        remaining.set(512);
        let mask = evaluator.evaluate_with_budget(&ctx, reserve).unwrap();
        assert_eq!(mask.count_true(), 1);
        assert!(mask.is_true(999_999));
    }
}

/// Full-text evaluators on different columns must not merge into one tree.
#[test]
fn fulltext_evaluators_on_different_columns_do_not_merge() {
    let left = IndexFilterEvaluatorFulltext::new(
        Expr::FullText(0, "alpha".into(), String::new()),
        FulltextQuery::Term("alpha".into()),
    );
    let right = IndexFilterEvaluatorFulltext::new(
        Expr::FullText(1, "beta".into(), String::new()),
        FulltextQuery::Term("beta".into()),
    );
    let same = IndexFilterEvaluatorFulltext::new(
        Expr::FullText(0, "beta".into(), String::new()),
        FulltextQuery::Term("beta".into()),
    );
    for build in [
        index_filter_evaluator_build_from_and
            as fn(Vec<IndexFilterEvaluator>) -> IndexFilterEvaluator,
        index_filter_evaluator_build_from_or,
    ] {
        let combined = build(vec![
            IndexFilterEvaluator::Fulltext(Box::new(left.clone())),
            IndexFilterEvaluator::Fulltext(Box::new(right.clone())),
        ]);
        match combined {
            IndexFilterEvaluator::And(c) | IndexFilterEvaluator::Or(c) => {
                assert!(c.fulltext.is_some());
                assert_eq!(c.other.len(), 1);
                assert!(matches!(&c.other[0], IndexFilterEvaluator::Fulltext(_)));
            }
            other => panic!("expected logical evaluator, got {other:?}"),
        }
    }
    let merged = index_filter_evaluator_build_from_and(vec![
        IndexFilterEvaluator::Fulltext(Box::new(left)),
        IndexFilterEvaluator::Fulltext(Box::new(same)),
    ]);
    match merged {
        IndexFilterEvaluator::Fulltext(f) => {
            assert_eq!(
                f.query_tree,
                FulltextQuery::And(vec![
                    FulltextQuery::Term("alpha".into()),
                    FulltextQuery::Term("beta".into()),
                ])
            );
        }
        other => panic!("expected one merged fulltext evaluator, got {other:?}"),
    }
}

/// Regrouping an existing threshold group under an OR must keep its
/// threshold, both as a direct child and when nested inside an OR node.
#[test]
fn or_regrouping_preserves_fulltext_group_threshold() {
    let field = |column| {
        IndexFilterEvaluatorFulltext::new(
            Expr::FullText(column, "x".into(), String::new()),
            FulltextQuery::Term("x".into()),
        )
    };
    let group = |id| {
        IndexFilterEvaluator::FulltextGroup(Box::new(IndexFilterEvaluatorFulltextGroup {
            fields: vec![field(0)],
            score_threshold: 2.0,
            threshold_group: Some(id),
        }))
    };
    match index_filter_evaluator_build_from_or(vec![group(7)]) {
        IndexFilterEvaluator::FulltextGroup(g) => assert_eq!(g.score_threshold, 2.0),
        other => panic!("expected direct group, got {other:?}"),
    }
    let nested = IndexFilterEvaluator::Or(IndexFilterEvaluatorLogicalChildren {
        secondary: vec![],
        fulltext: None,
        other: vec![group(9)],
    });
    match index_filter_evaluator_build_from_or(vec![nested]) {
        IndexFilterEvaluator::FulltextGroup(g) => assert_eq!(g.score_threshold, 2.0),
        other => panic!("expected nested group, got {other:?}"),
    }
}

/// `IndexFilterEvaluatorBuildFromAnd`/`Or`: all-true/all-false children are
/// eliminated, and same-column ranges merge.
#[test]
fn logical_evaluator_builders_simplify_children() {
    let a = IndexFilterEvaluatorSecondary::make(
        col(0),
        0,
        ColumnKind::BigInt,
        false,
        FilterCompareType::GreaterEqual,
        Value::Int(1),
    )
    .unwrap();
    let b = IndexFilterEvaluatorSecondary::make(
        col(0),
        0,
        ColumnKind::BigInt,
        false,
        FilterCompareType::LessEqual,
        Value::Int(5),
    )
    .unwrap();
    let combined = index_filter_evaluator_build_from_and(vec![
        IndexFilterEvaluator::AllTrue,
        IndexFilterEvaluator::Secondary(a),
        IndexFilterEvaluator::Secondary(b),
    ]);
    match combined {
        IndexFilterEvaluator::Secondary(s) => {
            assert_eq!(s.ranges, vec![(Value::Int(1), Value::Int(5))])
        }
        other => panic!("expected one merged secondary evaluator, got {other:?}"),
    }
    assert_eq!(
        index_filter_evaluator_build_from_or(vec![
            IndexFilterEvaluator::AllTrue,
            IndexFilterEvaluator::AllFalse
        ])
        .kind(),
        EvaluatorType::AllTrue
    );
}

/// `IndexScanBuilder::build_with_regex`: a `regex()` predicate on a
/// sparse-gram column is rewritten into full-text narrowing, and the regex
/// itself stays as the residual filter.
#[test]
fn builder_rewrites_regex_into_an_index_filter() {
    use crate::regex_rewrite::RegexIndexCatalog;
    let catalog = IndexCatalog::new(&[("doc", ColumnKind::Varchar)]);
    let regex = RegexIndexCatalog::new().with_column(0, "idx_regex", 3, 12, false);
    let plan = LogicalPlan::Filter {
        input: Box::new(LogicalPlan::Scan {
            table: "t".into(),
            columns: vec!["doc".into()],
        }),
        predicate: Expr::Regex(
            0,
            Box::new(Expr::Literal(Value::Str(
                "error (reading|writing) file".into(),
            ))),
        ),
    };
    let indexed = IndexScanBuilder::build_with_regex(plan.clone(), &catalog, Some(&regex)).unwrap();
    // Without the regex catalog the predicate cannot be narrowed.
    let plain = IndexScanBuilder::build(plan, &catalog).unwrap();
    assert!(plain.candidates.is_empty());
    assert_eq!(indexed.candidates.len(), 1);
    assert!(matches!(indexed.candidates[0].index_filter, Expr::And(..)));
    // The original regex survives as the residual filter.
    assert!(matches!(
        indexed.plan,
        LogicalPlan::Filter {
            predicate: Expr::Regex(..),
            ..
        }
    ));
}

/// C++ `ApplyFastRoughFilter`: an equality becomes bloom + min/max, an
/// ordered comparison becomes a min/max filter.
#[test]
fn apply_fast_rough_filter_builds_minmax_evaluators() {
    let scan = LogicalPlan::Scan {
        table: "t".into(),
        columns: vec!["id".into()],
    };
    let eq = LogicalPlan::Filter {
        input: Box::new(scan.clone()),
        predicate: cmp(col(0), CmpOp::Eq, Expr::Literal(Value::Int(2))),
    };
    let bindings = ApplyFastRoughFilter::build(&eq, &catalog());
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].table, "t");
    assert_eq!(bindings[0].evaluator.tag(), FastRoughFilterTag::CombineAnd);

    let range = LogicalPlan::Filter {
        input: Box::new(scan),
        predicate: cmp(col(0), CmpOp::Ge, Expr::Literal(Value::Int(2))),
    };
    let bindings = ApplyFastRoughFilter::build(&range, &catalog());
    assert_eq!(
        bindings[0].evaluator.tag(),
        FastRoughFilterTag::MinMaxFilter
    );
}

fn json_catalog() -> IndexCatalog {
    IndexCatalog::new(&[
        ("id", ColumnKind::BigInt),
        ("doc", ColumnKind::Json),
        ("meta", ColumnKind::Json),
        ("path", ColumnKind::Varchar),
        ("token", ColumnKind::Varchar),
    ])
    .with_secondary("doc", true)
    .with_secondary("meta", true)
}

fn json_contains_call(column: usize, token: &str) -> Expr {
    Expr::Func {
        name: "json_contains".into(),
        args: vec![col(column), Expr::Literal(Value::Str(token.to_string()))],
    }
}

/// `json_contains(...) = true` pushes the membership term, not a path-extract comparison.
#[test]
fn json_boolean_function_eq_true_pushes_the_membership_term() {
    let catalog = json_catalog();
    let contains = json_contains_call(1, "\"a\"");
    let bare = FilterExpressionPushDown::push_down_to_index_scan(&contains, &catalog).unwrap();
    assert_eq!(bare.index_filter, Some(contains.clone()));
    match &bare.index_filter_evaluator {
        IndexFilterEvaluator::Secondary(sec) => assert_eq!(
            sec.ranges,
            vec![(Value::Str("$:s:a".into()), Value::Str("$:s:a".into()))]
        ),
        other => panic!("expected a secondary evaluator, got {other:?}"),
    }

    for rhs in [Value::Str("true".into()), Value::Bool(true)] {
        let eq_true = cmp(contains.clone(), CmpOp::Eq, Expr::Literal(rhs));
        let tree = ExpressionInfoTree::build(&eq_true, &catalog);
        assert_eq!(tree.info, IndexScanInfo::JsonSecondaryIndexFunctionExpr);
        let pushed = FilterExpressionPushDown::push_down_to_index_scan(&eq_true, &catalog).unwrap();
        assert_eq!(pushed.index_filter, Some(eq_true));
        match &pushed.index_filter_evaluator {
            IndexFilterEvaluator::Secondary(sec) => assert_eq!(
                sec.ranges,
                vec![(Value::Str("$:s:a".into()), Value::Str("$:s:a".into()))]
            ),
            other => panic!("expected a secondary evaluator, got {other:?}"),
        }
    }

    let reversed = cmp(
        Expr::Literal(Value::Str("true".into())),
        CmpOp::Eq,
        contains.clone(),
    );
    let pushed = FilterExpressionPushDown::push_down_to_index_scan(&reversed, &catalog).unwrap();
    assert_eq!(pushed.index_filter, Some(reversed));
    assert_eq!(
        pushed.index_filter_evaluator.kind(),
        EvaluatorType::SecondaryIndex
    );

    let func_eq = Expr::Func {
        name: "=".into(),
        args: vec![contains, Expr::Literal(Value::Str("true".into()))],
    };
    let pushed = FilterExpressionPushDown::push_down_to_index_scan(&func_eq, &catalog).unwrap();
    assert_eq!(pushed.index_filter, Some(func_eq));
    match &pushed.index_filter_evaluator {
        IndexFilterEvaluator::Secondary(sec) => assert_eq!(
            sec.ranges,
            vec![(Value::Str("$:s:a".into()), Value::Str("$:s:a".into()))]
        ),
        other => panic!("expected a secondary evaluator, got {other:?}"),
    }
}

/// 3-arg `json_contains` takes its token from `args[2]`, not from the boolean literal.
#[test]
fn json_contains_three_args_eq_true_uses_the_token_argument() {
    let catalog = json_catalog();
    let call = Expr::Func {
        name: "json_contains".into(),
        args: vec![
            col(1),
            Expr::Literal(Value::Str("$.tags".into())),
            Expr::Literal(Value::Str("\"a\"".into())),
        ],
    };
    let eq_true = cmp(call, CmpOp::Eq, Expr::Literal(Value::Str("true".into())));
    let pushed = FilterExpressionPushDown::push_down_to_index_scan(&eq_true, &catalog).unwrap();
    match &pushed.index_filter_evaluator {
        IndexFilterEvaluator::Secondary(sec) => assert_eq!(
            sec.ranges,
            vec![(
                Value::Str("$.tags:s:a".into()),
                Value::Str("$.tags:s:a".into())
            )]
        ),
        other => panic!("expected a secondary evaluator, got {other:?}"),
    }
}

/// `json_exists_path = true` pushes the path term; `= false` stays residual.
#[test]
fn json_exists_path_false_stays_on_the_row_filter() {
    let catalog = json_catalog();
    let exists = Expr::Func {
        name: "json_exists_path".into(),
        args: vec![col(2), Expr::Literal(Value::Str("$.tags".into()))],
    };
    let eq_true = cmp(
        exists.clone(),
        CmpOp::Eq,
        Expr::Literal(Value::Str("true".into())),
    );
    let pushed = FilterExpressionPushDown::push_down_to_index_scan(&eq_true, &catalog).unwrap();
    assert_eq!(pushed.index_filter, Some(eq_true));
    match &pushed.index_filter_evaluator {
        IndexFilterEvaluator::Secondary(sec) => assert_eq!(
            sec.ranges,
            vec![(
                Value::Str("$.tags:p:".into()),
                Value::Str("$.tags:p:".into())
            )]
        ),
        other => panic!("expected a secondary evaluator, got {other:?}"),
    }

    for negative in [
        cmp(
            exists.clone(),
            CmpOp::Eq,
            Expr::Literal(Value::Str("false".into())),
        ),
        cmp(exists.clone(), CmpOp::Eq, Expr::Literal(Value::Bool(false))),
        cmp(
            exists.clone(),
            CmpOp::Ne,
            Expr::Literal(Value::Str("true".into())),
        ),
        cmp(exists, CmpOp::Gt, Expr::Literal(Value::Str("false".into()))),
    ] {
        let tree = ExpressionInfoTree::build(&negative, &catalog);
        assert_eq!(tree.info, IndexScanInfo::UnknownExpr);
        let pushed =
            FilterExpressionPushDown::push_down_to_index_scan(&negative, &catalog).unwrap();
        assert_eq!(pushed.index_filter, None);
        assert_eq!(pushed.index_filter_evaluator.kind(), EvaluatorType::AllTrue);
        assert_eq!(pushed.leftover_filter, Some(negative));
    }
}

#[test]
fn json_contains_negated_comparisons_do_not_push_the_positive_term() {
    let catalog = json_catalog();
    let contains = json_contains_call(1, "\"a\"");
    for negative in [
        cmp(
            contains.clone(),
            CmpOp::Eq,
            Expr::Literal(Value::Str("false".into())),
        ),
        cmp(
            contains.clone(),
            CmpOp::Eq,
            Expr::Literal(Value::Bool(false)),
        ),
        cmp(
            contains.clone(),
            CmpOp::Ne,
            Expr::Literal(Value::Str("true".into())),
        ),
        cmp(contains.clone(), CmpOp::Eq, Expr::Literal(Value::Int(1))),
        cmp(
            contains,
            CmpOp::Lt,
            Expr::Literal(Value::Str("true".into())),
        ),
    ] {
        let tree = ExpressionInfoTree::build(&negative, &catalog);
        assert_eq!(tree.info, IndexScanInfo::UnknownExpr);
        let pushed =
            FilterExpressionPushDown::push_down_to_index_scan(&negative, &catalog).unwrap();
        assert_eq!(pushed.index_filter, None);
        assert_eq!(pushed.index_filter_evaluator.kind(), EvaluatorType::AllTrue);
        assert_eq!(pushed.leftover_filter, Some(negative));
    }
}

#[test]
fn json_dynamic_path_or_token_stays_on_the_row_filter() {
    let catalog = json_catalog();
    let contains = |args: Vec<Expr>| Expr::Func {
        name: "json_contains".into(),
        args,
    };
    let exists = |args: Vec<Expr>| Expr::Func {
        name: "json_exists_path".into(),
        args,
    };
    let eq_true = |e: Expr| cmp(e, CmpOp::Eq, Expr::Literal(Value::Str("true".into())));
    let exprs = [
        exists(vec![col(2), col(3)]),
        eq_true(exists(vec![col(2), col(3)])),
        contains(vec![col(1), col(4)]),
        eq_true(contains(vec![col(1), col(4)])),
        contains(vec![
            col(2),
            col(3),
            Expr::Literal(Value::Str("\"a\"".into())),
        ]),
        eq_true(contains(vec![
            col(2),
            Expr::Literal(Value::Str("$.tags".into())),
            col(4),
        ])),
        eq_true(contains(vec![col(2), col(3), col(4)])),
    ];
    for expr in exprs {
        let tree = ExpressionInfoTree::build(&expr, &catalog);
        assert_eq!(tree.info, IndexScanInfo::UnknownExpr, "{expr:?}");
        let pushed = FilterExpressionPushDown::push_down_to_index_scan(&expr, &catalog).unwrap();
        assert_eq!(pushed.index_filter, None, "{expr:?}");
        assert_eq!(pushed.index_filter_evaluator.kind(), EvaluatorType::AllTrue);
        assert_eq!(pushed.leftover_filter, Some(expr));
    }
}
