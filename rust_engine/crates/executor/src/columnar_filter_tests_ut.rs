use super::*;

/// Every shape the module claims to answer, checked against the row path it
/// replaces. The rows include a NULL in each interesting role: a compared
/// cell, a boolean predicate cell, and a cell `IS NULL` looks at.
fn rows() -> Vec<Vec<Value>> {
    vec![
        vec![
            Value::Int(1),
            Value::Str("a".into()),
            Value::Bool(true),
            Value::Null,
        ],
        vec![
            Value::Int(2),
            Value::Str("b".into()),
            Value::Bool(false),
            Value::Int(5),
        ],
        vec![
            Value::Int(3),
            Value::Str("c".into()),
            Value::Null,
            Value::Int(6),
        ],
    ]
}

fn col(expr: Expr) -> Box<Expr> {
    Box::new(expr)
}

fn cases() -> Vec<Expr> {
    vec![
        // Equality and every comparison, against a matching and a missing key.
        Expr::Cmp(
            col(Expr::Column(0)),
            CmpOp::Eq,
            col(Expr::Literal(Value::Int(2))),
        ),
        Expr::Cmp(
            col(Expr::Column(0)),
            CmpOp::Ne,
            col(Expr::Literal(Value::Int(2))),
        ),
        Expr::Cmp(
            col(Expr::Column(0)),
            CmpOp::Gt,
            col(Expr::Literal(Value::Int(1))),
        ),
        Expr::Cmp(
            col(Expr::Column(0)),
            CmpOp::Ge,
            col(Expr::Literal(Value::Int(3))),
        ),
        Expr::Cmp(
            col(Expr::Column(0)),
            CmpOp::Lt,
            col(Expr::Literal(Value::Int(3))),
        ),
        Expr::Cmp(
            col(Expr::Column(0)),
            CmpOp::Le,
            col(Expr::Literal(Value::Int(1))),
        ),
        // The literal on the left flips the operator.
        Expr::Cmp(
            col(Expr::Literal(Value::Int(2))),
            CmpOp::Lt,
            col(Expr::Column(0)),
        ),
        // Text, and the implicit numeric coercion `'2'` carries.
        Expr::Cmp(
            col(Expr::Column(1)),
            CmpOp::Eq,
            col(Expr::Literal(Value::Str("b".into()))),
        ),
        Expr::Cmp(
            col(Expr::Column(1)),
            CmpOp::Gt,
            col(Expr::Literal(Value::Str("a".into()))),
        ),
        Expr::Cmp(
            col(Expr::Column(0)),
            CmpOp::Eq,
            col(Expr::Literal(Value::Str("2".into()))),
        ),
        // A NULL cell makes the comparison unknown, not false.
        Expr::Cmp(
            col(Expr::Column(3)),
            CmpOp::Gt,
            col(Expr::Literal(Value::Int(5))),
        ),
        Expr::Cmp(
            col(Expr::Column(3)),
            CmpOp::Eq,
            col(Expr::Literal(Value::Null)),
        ),
        // Null tests, both polarities.
        Expr::IsNull(col(Expr::Column(3)), false),
        Expr::IsNull(col(Expr::Column(3)), true),
        // A boolean column used as the predicate, with a NULL cell.
        Expr::Column(2),
        Expr::Cmp(
            col(Expr::Column(2)),
            CmpOp::Eq,
            col(Expr::Literal(Value::Bool(true))),
        ),
        // IN / NOT IN over a numeric and a text column, a NULL cell, and a
        // NULL in the list.
        Expr::In(
            col(Expr::Column(0)),
            vec![Expr::Literal(Value::Int(1)), Expr::Literal(Value::Int(3))],
            false,
        ),
        Expr::In(
            col(Expr::Column(0)),
            vec![Expr::Literal(Value::Int(1)), Expr::Literal(Value::Int(3))],
            true,
        ),
        Expr::In(
            col(Expr::Column(0)),
            vec![Expr::Literal(Value::Int(2)), Expr::Literal(Value::Null)],
            false,
        ),
        Expr::In(
            col(Expr::Column(1)),
            vec![
                Expr::Literal(Value::Str("a".into())),
                Expr::Literal(Value::Str("c".into())),
            ],
            false,
        ),
        Expr::In(
            col(Expr::Column(3)),
            vec![Expr::Literal(Value::Int(5))],
            false,
        ),
        // Combinations, including NOT over an unknown.
        Expr::And(
            col(Expr::Cmp(
                col(Expr::Column(0)),
                CmpOp::Gt,
                col(Expr::Literal(Value::Int(1))),
            )),
            col(Expr::IsNull(col(Expr::Column(3)), false)),
        ),
        Expr::Or(
            col(Expr::Cmp(
                col(Expr::Column(0)),
                CmpOp::Eq,
                col(Expr::Literal(Value::Int(1))),
            )),
            col(Expr::Cmp(
                col(Expr::Column(1)),
                CmpOp::Eq,
                col(Expr::Literal(Value::Str("c".into()))),
            )),
        ),
        Expr::Not(col(Expr::Cmp(
            col(Expr::Column(3)),
            CmpOp::Gt,
            col(Expr::Literal(Value::Int(4))),
        ))),
        Expr::Not(col(Expr::Column(2))),
        // Fully unknown: every row is excluded, and `NOT` of it stays unknown.
        Expr::And(
            col(Expr::Cmp(
                col(Expr::Column(3)),
                CmpOp::Eq,
                col(Expr::Literal(Value::Null)),
            )),
            col(Expr::Literal(Value::Bool(true))),
        ),
    ]
}

/// The mask agrees with `Expr::eval_predicate` row for row, and `matches`
/// keeps exactly the rows the row path keeps.
#[test]
fn every_mask_agrees_with_the_row_path() {
    let rows = rows();
    let batch = Batch::from_rows(rows.clone());
    let column = |pos: usize| (pos < batch.data.len()).then_some(pos);
    for expr in cases() {
        let Some(mask) = predicate_mask(&expr, &batch, &column) else {
            panic!("{expr:?} should be evaluated column-wise");
        };
        let kept = matches(&mask);
        for (r, row) in rows.iter().enumerate() {
            assert_eq!(
                kept[r],
                expr.eval_predicate(row),
                "row {r} of {expr:?}: kept={} mask={:?} row={row:?}",
                kept[r],
                mask[r]
            );
        }
    }
}

/// The set lookup for string members answers like the row path: NULL cells stay
/// unknown, and a NULL member turns every miss into unknown.
#[test]
fn string_in_list_agrees_with_the_row_path() {
    let rows = vec![
        vec![Value::Str("a".into())],
        vec![Value::Str("b".into())],
        vec![Value::Null],
        vec![Value::Str(String::new())],
    ];
    let text = |s: &str| Expr::Literal(Value::Str(s.into()));
    let null = || Expr::Literal(Value::Null);
    let lists = [
        vec![text("a"), text("z"), text("a"), text("y")],
        vec![text("b"), null(), text("y"), text("z")],
        vec![null(), null(), null(), null()],
        vec![text(""), text("x"), text("y"), text("z")],
        vec![text("a"), null()],
    ];
    let batch = Batch::from_rows(rows.clone());
    for list in lists {
        for negated in [false, true] {
            let expr = Expr::In(col(Expr::Column(0)), list.clone(), negated);
            let mask = predicate_mask(&expr, &batch, &Some).expect("columnar");
            let expected: Vec<Option<bool>> = rows
                .iter()
                .map(|row| match expr.eval(row) {
                    Value::Bool(keep) => Some(keep),
                    _ => None,
                })
                .collect();
            assert_eq!(mask, expected, "{expr:?}");
        }
    }
}

/// The trap a `Vec<bool>` mask cannot express: `NOT (c > 4)` on a NULL `c`
/// is unknown, so the row stays out - `!false` would let it in.
#[test]
fn not_over_an_unknown_cell_keeps_the_row_out() {
    let rows = rows();
    let batch = Batch::from_rows(rows.clone());
    let column = |pos: usize| (pos < batch.data.len()).then_some(pos);
    let expr = Expr::Not(col(Expr::Cmp(
        col(Expr::Column(3)),
        CmpOp::Gt,
        col(Expr::Literal(Value::Int(4))),
    )));
    let mask = predicate_mask(&expr, &batch, &column).expect("evaluated column-wise");
    assert_eq!(mask[0], None, "NULL c is unknown, not false");
    assert!(!matches(&mask)[0], "the row must stay out");
}

#[test]
fn literal_like_preserves_nulls_and_negation_only_in_select_masks() {
    let batch = Batch::from_rows(vec![
        vec![Value::Str("查找 Café".into())],
        vec![Value::Str("查找 café".into())],
        vec![Value::Null],
    ]);
    let expr = Expr::Like(
        col(Expr::Column(0)),
        col(Expr::Literal(Value::Str("%Café%".into()))),
        None,
        true,
    );
    let expr = Expr::And(col(expr), col(Expr::Literal(Value::Bool(true))));
    assert_eq!(
        select_predicate_mask(&expr, &batch, &Some),
        Some(vec![Some(false), Some(true), None])
    );
    assert!(predicate_mask(&expr, &batch, &Some).is_none());
}

#[test]
fn simple_like_select_masks_agree_with_row_evaluation() {
    let rows = vec![
        vec![Value::Str("abc".into())],
        vec![Value::Str("prefix abc suffix".into())],
        vec![Value::Str("ABC".into())],
        vec![Value::Str("".into())],
        vec![Value::Null],
    ];
    let batch = Batch::from_rows(rows.clone());
    for pattern in ["%abc%", "abc%", "%abc", "abc", "%", "%%", ""] {
        for negated in [false, true] {
            let expr = Expr::Like(
                col(Expr::Column(0)),
                col(Expr::Literal(Value::Str(pattern.into()))),
                None,
                negated,
            );
            let mask = select_predicate_mask(&expr, &batch, &Some).expect(pattern);
            for (row, bit) in rows.iter().zip(mask) {
                let expected = match expr.eval(row) {
                    Value::Bool(value) => Some(value),
                    Value::Null => None,
                    other => panic!("unexpected LIKE result: {other:?}"),
                };
                assert_eq!(bit, expected, "pattern {pattern:?}, row {row:?}");
            }
        }
    }
}

/// A shape the module does not evaluate hands the caller the row path.
#[test]
fn complex_like_and_missing_columns_fall_back() {
    let batch = Batch::from_rows(rows());
    let column = |pos: usize| (pos < batch.data.len()).then_some(pos);
    let like = Expr::Like(
        col(Expr::Column(1)),
        col(Expr::Literal(Value::Str("a_%".into()))),
        None,
        false,
    );
    assert!(select_predicate_mask(&like, &batch, &column).is_none());
    // A column the batch does not carry is not guessed at either.
    let cmp = Expr::Cmp(
        col(Expr::Column(9)),
        CmpOp::Eq,
        col(Expr::Literal(Value::Int(1))),
    );
    assert!(predicate_mask(&cmp, &batch, &column).is_none());
    // IN only evaluates literal lists; an expression in the list falls back.
    let dynamic_in = Expr::In(col(Expr::Column(0)), vec![Expr::Column(0)], false);
    assert!(predicate_mask(&dynamic_in, &batch, &column).is_none());
    // Empty IN list: a valid row is false (or true under NOT IN), NULL unknown.
    let empty = Expr::In(col(Expr::Column(3)), vec![], false);
    assert_eq!(
        predicate_mask(&empty, &batch, &column),
        Some(vec![None, Some(false), Some(false)])
    );
}
