use super::*;

fn row() -> Vec<Value> {
    vec![Value::Int(1), Value::Str("alice".into()), Value::Float(2.5)]
}

#[test]
fn column_and_literal() {
    assert_eq!(Expr::Column(1).eval(&row()), Value::Str("alice".into()));
    assert_eq!(Expr::Literal(Value::Int(9)).eval(&row()), Value::Int(9));
}

#[test]
fn cast_parses_leading_numeric_prefix() {
    // A string that starts with digits casts to that prefix; a leading
    // non-digit yields NULL, as the C++ engine does.
    assert_eq!(
        cast_value(&Value::Str("300test".into()), "INT"),
        Value::Int(300)
    );
    assert_eq!(
        cast_value(&Value::Str("100".into()), "INT"),
        Value::Int(100)
    );
    assert_eq!(cast_value(&Value::Str("Hi200".into()), "INT"), Value::Null);
    assert_eq!(cast_value(&Value::Str("hello".into()), "INT"), Value::Null);
    assert_eq!(
        cast_value(&Value::Str("3.5x".into()), "DOUBLE"),
        Value::Float(3.5)
    );
}

#[test]
fn sum_over_empty_is_null() {
    // SUM/AVG over no non-NULL rows is NULL (COUNT is 0).
    assert_eq!(aggregate(AggFunc::Sum, &[0], false, &[]), Value::Null);
    assert_eq!(aggregate(AggFunc::Avg, &[0], false, &[]), Value::Null);
    assert_eq!(aggregate(AggFunc::Count, &[0], false, &[]), Value::Int(0));
    assert_eq!(aggregate(AggFunc::Min, &[0], false, &[]), Value::Null);
}

#[test]
fn interval_arithmetic_and_extract() {
    let f = |name: &str, args: Vec<Expr>| Expr::Func {
        name: name.into(),
        args,
    };
    let iv = |spec: &str| f("INTERVAL", vec![Expr::Literal(Value::Str(spec.into()))]);
    let r: Vec<Value> = vec![];
    // date + year + month
    let e = Expr::Binary(
        Box::new(Expr::Binary(
            Box::new(Expr::Literal(Value::Str("1970-01-01".into()))),
            BinOp::Add,
            Box::new(iv("-100 YEAR")),
        )),
        BinOp::Add,
        Box::new(iv("10 MONTH")),
    );
    assert_eq!(e.eval(&r), Value::Str("1870-11-01".into()));
    // month addition clamps to the last valid day
    let e2 = Expr::Binary(
        Box::new(Expr::Literal(Value::Str("2022-01-31".into()))),
        BinOp::Add,
        Box::new(iv("1 MONTH")),
    );
    assert_eq!(e2.eval(&r), Value::Str("2022-02-28".into()));
    // timestamp - hours
    let e3 = Expr::Binary(
        Box::new(Expr::Literal(Value::Str("6570-12-31 00:00:00".into()))),
        BinOp::Sub,
        Box::new(iv("12 HOURS")),
    );
    assert_eq!(e3.eval(&r), Value::Str("6570-12-30 12:00:00".into()));
    // EXTRACT reads the field
    let ex = f(
        "EXTRACT",
        vec![
            Expr::Literal(Value::Str("hour".into())),
            Expr::Literal(Value::Str("12:34:56".into())),
        ],
    );
    assert_eq!(ex.eval(&r), Value::Int(12));
}

#[test]
fn round_and_trunc_arity() {
    let f = |name: &str, args: Vec<Expr>| Expr::Func {
        name: name.into(),
        args,
    };
    let r = vec![Value::Int(125), Value::Null, Value::Null];
    // 1-arg ROUND preserves the type; 2-arg ROUND yields a float
    assert_eq!(f("ROUND", vec![Expr::Column(0)]).eval(&r), Value::Int(125));
    assert_eq!(
        f(
            "ROUND",
            vec![Expr::Column(0), Expr::Literal(Value::Int(-1))]
        )
        .eval(&r),
        Value::Float(130.0)
    );
    assert_eq!(
        f(
            "ROUND",
            vec![
                Expr::Literal(Value::Float(125.555)),
                Expr::Literal(Value::Int(2))
            ]
        )
        .eval(&r),
        Value::Float(125.56)
    );
    // TRUNC renders exactly `n` decimals
    assert_eq!(
        f(
            "TRUNC",
            vec![
                Expr::Literal(Value::Float(2.4)),
                Expr::Literal(Value::Int(12))
            ]
        )
        .eval(&r),
        Value::Str("2.400000000000".into())
    );
    assert_eq!(
        f(
            "TRUNC",
            vec![
                Expr::Literal(Value::Float(-2.5)),
                Expr::Literal(Value::Int(2))
            ]
        )
        .eval(&r),
        Value::Str("-2.50".into())
    );
    // A binary32 FLOAT column value widened to f64 formats like the
    // reference's `snprintf("%.2f", 2.1f)` -> "2.10", not "2.09".
    assert_eq!(
        f(
            "TRUNC",
            vec![
                Expr::Literal(Value::Float((2.1f32) as f64)),
                Expr::Literal(Value::Int(2))
            ]
        )
        .eval(&r),
        Value::Str("2.10".into())
    );
}

#[test]
fn comparisons() {
    let r = row();
    let gt = Expr::Cmp(
        Box::new(Expr::Column(0)),
        CmpOp::Gt,
        Box::new(Expr::Literal(Value::Int(0))),
    );
    assert_eq!(gt.eval(&r), Value::Bool(true));
    let le = Expr::Cmp(
        Box::new(Expr::Column(2)),
        CmpOp::Le,
        Box::new(Expr::Literal(Value::Float(2.5))),
    );
    assert_eq!(le.eval(&r), Value::Bool(true));
    // mixed int/float compare
    let eq = Expr::Cmp(
        Box::new(Expr::Column(0)),
        CmpOp::Eq,
        Box::new(Expr::Literal(Value::Float(1.0))),
    );
    assert_eq!(eq.eval(&r), Value::Bool(true));
    // string
    let se = Expr::Cmp(
        Box::new(Expr::Column(1)),
        CmpOp::Eq,
        Box::new(Expr::Literal(Value::Str("alice".into()))),
    );
    assert!(se.eval_predicate(&r));
}

#[test]
fn null_comparison_is_unknown() {
    let e = Expr::Cmp(
        Box::new(Expr::Literal(Value::Null)),
        CmpOp::Eq,
        Box::new(Expr::Literal(Value::Int(1))),
    );
    // three-valued logic: the comparison is unknown, hence falsy in a predicate
    assert_eq!(e.eval(&[]), Value::Null);
    assert!(!e.eval_predicate(&[]));
}

#[test]
fn aggregates() {
    use AggFunc::*;
    let rows = vec![
        vec![Value::Int(1), Value::Str("a".into())],
        vec![Value::Int(2), Value::Str("b".into())],
        vec![Value::Int(3), Value::Null],
    ];
    assert_eq!(aggregate(Count, &[], false, &rows), Value::Int(3));
    assert_eq!(aggregate(Count, &[1], false, &rows), Value::Int(2));
    assert_eq!(aggregate(Sum, &[0], false, &rows), Value::Int(6));
    assert_eq!(aggregate(Avg, &[0], false, &rows), Value::Float(2.0));
    assert_eq!(aggregate(Min, &[0], false, &rows), Value::Int(1));
    assert_eq!(aggregate(Max, &[0], false, &rows), Value::Int(3));
    assert_eq!(aggregate(Max, &[1], false, &rows), Value::Str("b".into()));
    assert_eq!(aggregate(First, &[0], false, &rows), Value::Int(1));
    assert_eq!(aggregate(Last, &[0], false, &rows), Value::Int(3));
    // DISTINCT over a multi-column tuple
    let dup = vec![
        vec![Value::Int(1), Value::Int(9)],
        vec![Value::Int(1), Value::Int(9)],
        vec![Value::Int(2), Value::Int(9)],
    ];
    assert_eq!(aggregate(Count, &[0, 1], true, &dup), Value::Int(2));
    assert_eq!(aggregate(Count, &[0, 1], false, &dup), Value::Int(3));
}

#[test]
fn scalar_functions() {
    let row = vec![Value::Float(2.25), Value::Str("Ab".into())];
    let f = |name: &str, args: Vec<Expr>| Expr::Func {
        name: name.into(),
        args,
    };
    assert_eq!(
        f("ROUND", vec![Expr::Column(0), Expr::Literal(Value::Int(1))]).eval(&row),
        Value::Float(2.3)
    );
    assert_eq!(
        f("SQRT", vec![Expr::Literal(Value::Float(9.0))]).eval(&row),
        Value::Float(3.0)
    );
    assert_eq!(
        f("UPPER", vec![Expr::Column(1)]).eval(&row),
        Value::Str("AB".into())
    );
    assert_eq!(f("LENGTH", vec![Expr::Column(1)]).eval(&row), Value::Int(2));
    assert_eq!(f("NOPE", vec![Expr::Column(0)]).eval(&row), Value::Null);
}

#[test]
fn literal_like_matches_expected_strings() {
    for (pattern, text, expected) in [
        ("abc%", "abcXYZ", true),
        ("abc%", "XYZabc", false),
        ("%abc", "XYZabc", true),
        ("%abc", "abcXYZ", false),
        ("%abc%", "XabcY", true),
        ("%abc%", "XABCY", false),
        ("abc", "abc", true),
        ("abc", "abcXYZ", false),
        ("", "", true),
        ("", "abc", false),
        ("%", "", true),
        ("%", "abc", true),
        ("%%", "", true),
        ("%%", "abc", true),
    ] {
        let literal = LiteralLike::parse(pattern, '\\').expect(pattern);
        assert_eq!(literal.matches(text), expected, "{text:?} LIKE {pattern:?}");
    }
    assert!(LiteralLike::parse("%", '%').is_none());
}

#[test]
fn like_with_escape() {
    assert!(like_match("cat%", "cat\\%", '\\'));
    assert!(!like_match("cat", "cat\\%", '\\'));
    assert!(like_match("hello_world", "hello\\_%", '\\'));
    assert!(like_match("hello_x", "hello#_%", '#'));
    assert!(like_match("hello world", "hello wor%", '\\'));
    assert!(!like_match("abc", "A_C", 'a')); // LIKE is case-sensitive
}

/// A NULL operand makes LIKE UNKNOWN rather than matching the text "null".
///
/// Coercing NULL to its render form made `s LIKE 'null'` select the NULL
/// row while `s IS NULL` selected it too — two predicates that disagree
/// about one row — and `s NOT LIKE 'null'` called that row a match.
#[test]
fn like_propagates_null() {
    let like = |value: Value, pattern: &str| {
        Expr::Like(
            Box::new(Expr::Literal(value)),
            Box::new(Expr::Literal(Value::Str(pattern.into()))),
            None,
            false,
        )
        .eval(&[])
    };
    assert_eq!(like(Value::Null, "null"), Value::Null);
    assert_eq!(like(Value::Null, "%"), Value::Null);
    assert_eq!(like(Value::Str("a".into()), "null"), Value::Bool(false));
    // NOT LIKE must not turn an unknown into a match either.
    assert_eq!(
        Expr::Like(
            Box::new(Expr::Literal(Value::Null)),
            Box::new(Expr::Literal(Value::Str("null".into()))),
            None,
            true,
        )
        .eval(&[]),
        Value::Null
    );
}

#[test]
fn json_extract_functions() {
    use crate::json::extract_typed;
    let doc = r#"{"year":2020,"score":1,"f":1.5,"name":"a","tags":["x","y"],"n":null}"#;
    assert_eq!(
        extract_typed(doc, "$.year", "json_extract_int"),
        Value::Int(2020)
    );
    assert_eq!(
        extract_typed(doc, "$.score", "json_extract_double"),
        Value::Float(1.0)
    );
    // a JSON float is not an int
    assert_eq!(extract_typed(doc, "$.f", "json_extract_int"), Value::Null);
    assert_eq!(
        extract_typed(doc, "$.f", "json_extract_double"),
        Value::Float(1.5)
    );
    assert_eq!(
        extract_typed(doc, "$.name", "json_extract_string"),
        Value::Str("a".into())
    );
    assert_eq!(
        extract_typed(doc, "$.tags[1]", "json_extract"),
        Value::Str("\"y\"".into())
    );
    assert_eq!(
        extract_typed(doc, "$.n", "json_extract_isnull"),
        Value::Bool(true)
    );
    assert_eq!(
        extract_typed(doc, "$.missing", "json_exists_path"),
        Value::Bool(false)
    );
    assert_eq!(
        extract_typed(doc, "$.tags", "json_extract"),
        Value::Str("[\"x\",\"y\"]".into())
    );
}

/// JSON functions see an embedding as its rendered `[a,b,c]` text.
#[test]
fn json_functions_read_embedding_values_as_rendered_text() {
    let emb = Value::Embedding {
        dimension: 3,
        element_type: 6,
        bytes: [1.0f32, 2.0, 3.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect(),
    };
    assert_eq!(emb.to_slt_string(), "[1,2,3]");
    let row = vec![emb.clone()];
    let extract_int = Expr::Func {
        name: "JSON_EXTRACT_INT".into(),
        args: vec![Expr::Column(0), Expr::Literal(Value::Str("$[1]".into()))],
    };
    assert_eq!(extract_int.eval(&row), Value::Int(2));
    let extract = Expr::Func {
        name: "JSON_EXTRACT".into(),
        args: vec![Expr::Column(0), Expr::Literal(Value::Str("$[2]".into()))],
    };
    assert_eq!(extract.eval(&row), Value::Int(3));
    let exists = Expr::Func {
        name: "JSON_EXISTS_PATH".into(),
        args: vec![Expr::Column(0), Expr::Literal(Value::Str("$[0]".into()))],
    };
    assert_eq!(exists.eval(&row), Value::Bool(true));
    let contains = Expr::Func {
        name: "JSON_CONTAINS".into(),
        args: vec![Expr::Column(0), Expr::Literal(Value::Str("2".into()))],
    };
    assert_eq!(contains.eval(&row), Value::Bool(true));
    // An embedding target compares as the JSON array `[1,2,3]`.
    let contains_target = Expr::Func {
        name: "JSON_CONTAINS".into(),
        args: vec![
            Expr::Literal(Value::Str("[[1,2,3]]".into())),
            Expr::Column(0),
        ],
    };
    assert_eq!(contains_target.eval(&row), Value::Bool(true));
    let parse = Expr::Func {
        name: "PARSE_JSON".into(),
        args: vec![Expr::Column(0)],
    };
    assert_eq!(parse.eval(&row), Value::Str("[1,2,3]".into()));
    assert_eq!(cast_value(&emb, "JSON"), Value::Str("[1,2,3]".into()));
    assert_eq!(cast_value(&emb, "VARCHAR"), Value::Str("[1,2,3]".into()));
}

/// C++ `DEFAULT_VECTOR_SIZE`.
const EXPR_VECTOR_SIZE: i64 = 8192;

// C++: src/unit_test/executor/expression/new_expression_evaluator_ut.cpp:add_bigint_constant_1
#[test]
fn expression_evaluator_add_bigint_constant_1() {
    let expr = Expr::Binary(
        Box::new(Expr::Column(0)),
        BinOp::Add,
        Box::new(Expr::Literal(Value::Int(1))),
    );
    // An empty block produces no rows.
    let empty: Vec<Vec<Value>> = Vec::new();
    let out: Vec<Value> = empty.iter().map(|row| expr.eval(row)).collect();
    assert!(out.is_empty());

    let column: Vec<Vec<Value>> = (0..EXPR_VECTOR_SIZE).map(|i| vec![Value::Int(i)]).collect();
    let out: Vec<i64> = column
        .iter()
        .map(|row| match expr.eval(row) {
            Value::Int(v) => v,
            other => panic!("expected BigInt, got {other:?}"),
        })
        .collect();
    assert_eq!(out.len(), EXPR_VECTOR_SIZE as usize);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, i as i64 + 1);
    }
}

// C++: src/unit_test/executor/expression/new_expression_evaluator_ut.cpp:subtract_constant_8192_bigint
#[test]
fn expression_evaluator_subtract_constant_8192_bigint() {
    let expr = Expr::Binary(
        Box::new(Expr::Literal(Value::Int(8192))),
        BinOp::Sub,
        Box::new(Expr::Column(0)),
    );
    let empty: Vec<Vec<Value>> = Vec::new();
    let out: Vec<Value> = empty.iter().map(|row| expr.eval(row)).collect();
    assert!(out.is_empty());

    let column: Vec<Vec<Value>> = (0..EXPR_VECTOR_SIZE).map(|i| vec![Value::Int(i)]).collect();
    let out: Vec<i64> = column
        .iter()
        .map(|row| match expr.eval(row) {
            Value::Int(v) => v,
            other => panic!("expected BigInt, got {other:?}"),
        })
        .collect();
    assert_eq!(out.len(), EXPR_VECTOR_SIZE as usize);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, EXPR_VECTOR_SIZE - i as i64);
    }
}

/// `abs(i64::MIN)` and `i64::MIN % -1` answer NULL, not a panic.
///
/// Both have no representable result in `i64`; the reference returns a
/// failed (NULL) value (`abs_impl.cpp:30-37`, `modulo_impl.cpp:30-38`).
/// The port used the checked operators, so the statement panicked and
/// `panic_guard` turned it into an internal error.
#[test]
fn integer_overflow_edges_answer_null() {
    let abs = Expr::Func {
        name: "ABS".into(),
        args: vec![Expr::Literal(Value::Int(i64::MIN))],
    };
    assert_eq!(abs.eval(&[]), Value::Null);
    // An ordinary negative still works.
    assert_eq!(
        Expr::Func {
            name: "ABS".into(),
            args: vec![Expr::Literal(Value::Int(-5))]
        }
        .eval(&[]),
        Value::Int(5)
    );

    let rem = Expr::Binary(
        Box::new(Expr::Literal(Value::Int(i64::MIN))),
        BinOp::Mod,
        Box::new(Expr::Literal(Value::Int(-1))),
    );
    assert_eq!(rem.eval(&[]), Value::Null);
    // Divide-by-zero was already NULL and stays so.
    assert_eq!(
        Expr::Binary(
            Box::new(Expr::Literal(Value::Int(7))),
            BinOp::Mod,
            Box::new(Expr::Literal(Value::Int(0)))
        )
        .eval(&[]),
        Value::Null
    );
}

/// Calls `func(name, args...)` with literal arguments.
fn call(name: &str, args: &[Value]) -> Value {
    Expr::Func {
        name: name.into(),
        args: args.iter().map(|v| Expr::Literal(v.clone())).collect(),
    }
    .eval(&[])
}

/// `CurrentDate`/`CurrentTime`/`CurrentTimestamp` answer the wall clock as
/// text at the configured bias; the shape is fixed even though the value is
/// not.
#[test]
fn current_time_functions_answer_shaped_text() {
    let date = call("CURRENT_DATE", &[]);
    let Value::Str(date) = &date else {
        panic!("current_date must be a string, got {date:?}");
    };
    assert_eq!(date.len(), 10, "{date}");
    assert_eq!(&date[4..5], "-");

    let time = call("CURRENT_TIME", &[]);
    let Value::Str(time) = &time else {
        panic!("current_time must be a string, got {time:?}");
    };
    assert_eq!(time.len(), 8, "{time}");
    assert_eq!(&time[2..3], ":");

    let ts = call("CURRENT_TIMESTAMP", &[]);
    let Value::Str(ts) = &ts else {
        panic!("current_timestamp must be a string, got {ts:?}");
    };
    assert_eq!(ts.len(), 19, "{ts}");
    assert_eq!(&ts[10..11], " ");
    assert_eq!(&ts[4..5], "-");
    assert_eq!(&ts[13..14], ":");
}

/// The numeric functions the reference registers for every scalar type:
/// each one answers NULL on a non-numeric argument rather than coercing it.
#[test]
fn numeric_scalar_functions() {
    let cases = [
        ("LN", 1.0f64, 1.0f64.ln()),
        ("LOG10", 10.0, 1.0),
        ("LOG2", 2.0, 1.0),
        ("EXP", 1.0, 1.0f64.exp()),
    ];
    for (name, input, expected) in cases {
        assert_eq!(
            call(name, &[Value::Float(input)]),
            Value::Float(expected),
            "{name}"
        );
        // A string is not a number here; the reference yields NULL.
        assert_eq!(call(name, &[Value::Str("1".into())]), Value::Null, "{name}");
    }
    for (name, expected) in [("CEIL", 2.0), ("CEILING", 2.0), ("FLOOR", 1.0)] {
        assert_eq!(
            call(name, &[Value::Float(1.2)]),
            Value::Float(expected),
            "{name}"
        );
        assert_eq!(call(name, &[Value::Null]), Value::Null, "{name}");
    }
    assert_eq!(
        call("POW", &[Value::Int(2), Value::Int(10)]),
        Value::Float(1024.0)
    );
    assert_eq!(
        call("POWER", &[Value::Float(4.0), Value::Float(0.5)]),
        Value::Float(2.0)
    );
    // A non-numeric operand makes the whole call NULL, not a partial answer.
    assert_eq!(call("POW", &[Value::Int(2), Value::Null]), Value::Null);
}

/// `EXTRACT(<field> FROM x)` arrives as `extract_<field>(x)` after the
/// parser rewrite; both spellings must answer the same component.
#[test]
fn extract_has_two_spellings() {
    assert_eq!(
        call(
            "EXTRACT",
            &[Value::Str("year".into()), Value::Str("2020-03-04".into())]
        ),
        Value::Int(2020)
    );
    assert_eq!(
        call("EXTRACT_YEAR", &[Value::Str("2020-03-04".into())]),
        Value::Int(2020)
    );
    // A non-string source is rendered the way SELECT renders it.
    assert_eq!(call("EXTRACT_YEAR", &[Value::Int(2020)]), Value::Int(2020));
    // A field name the calendar does not have is NULL.
    assert_eq!(
        call(
            "EXTRACT",
            &[Value::Str("nope".into()), Value::Str("2020-03-04".into())]
        ),
        Value::Null
    );
    assert_eq!(call("EXTRACT_YEAR", &[Value::Null]), Value::Null);
}

/// INTERVAL only accepts `"<n> <unit>"`; anything else is NULL rather than a
/// half-built tagged string.
#[test]
fn interval_requires_a_number() {
    assert_eq!(
        call("INTERVAL", &[Value::Str("10 DAY".into())]),
        Value::Str(format!("{INTERVAL_TAG}10 DAY"))
    );
    assert_eq!(
        call("INTERVAL", &[Value::Str("ten DAY".into())]),
        Value::Null
    );
    assert_eq!(call("INTERVAL", &[Value::Int(10)]), Value::Null);
}

/// The string functions: each one is NULL on a non-string argument, so a
/// numeric column never renders into a string by accident.
#[test]
fn string_scalar_functions() {
    assert_eq!(
        call("LOWER", &[Value::Str("AbC".into())]),
        Value::Str("abc".into())
    );
    assert_eq!(call("LOWER", &[Value::Null]), Value::Null);
    for (name, expected) in [
        ("REVERSE", "cba"),
        ("TRIM", "a b"),
        ("LTRIM", "a b  "),
        ("RTRIM", "  a b"),
    ] {
        let input = match name {
            "TRIM" => "  a b  ",
            "LTRIM" => "  a b  ",
            "RTRIM" => "  a b  ",
            _ => "abc",
        };
        assert_eq!(
            call(name, &[Value::Str(input.into())]),
            Value::Str(expected.into()),
            "{name}"
        );
    }
    // CHAR_POSITION is 1-based and answers 0 for "absent", not NULL.
    assert_eq!(
        call(
            "CHAR_POSITION",
            &[Value::Str("héllo".into()), Value::Str("llo".into())]
        ),
        Value::Int(3),
        "positions count characters, not bytes"
    );
    assert_eq!(
        call(
            "STRPOS",
            &[Value::Str("abc".into()), Value::Str("z".into())]
        ),
        Value::Int(0)
    );
    assert_eq!(
        call("INSTR", &[Value::Str("abc".into()), Value::Int(1)]),
        Value::Null
    );
    assert_eq!(
        call("MD5", &[Value::Str("abc".into())]),
        Value::Str("900150983cd24fb0d6963f7d28e17f72".into())
    );
    // MD5 renders a non-string the way SELECT does.
    assert_eq!(
        call("MD5", &[Value::Int(1)]),
        Value::Str("c4ca4238a0b923820dcc509a6f75849b".into())
    );
}

/// SUBSTRING is the reference's three-argument form: a zero-based start and
/// a length, clamped at the end of the string (`substring_impl.cpp:84-87`
/// registers only `(varchar, bigint, bigint)`).
#[test]
fn substring_positions() {
    let s = |start: i64, len: i64| {
        call(
            "SUBSTRING",
            &[
                Value::Str("abcdef".into()),
                Value::Int(start),
                Value::Int(len),
            ],
        )
    };
    assert_eq!(s(0, 2), Value::Str("ab".into()));
    assert_eq!(s(2, 100), Value::Str("cdef".into()));
    assert_eq!(s(4, 100), Value::Str("ef".into()));
    assert_eq!(s(100, 2), Value::Str("".into()));
    assert_eq!(s(2, 0), Value::Str("".into()));
    assert_eq!(call("SUBSTR", &[Value::Int(1), Value::Int(0)]), Value::Null);
}

/// The four LIKE spellings differ only in case sensitivity and negation;
/// the test pins all four, because a swap here silently changes a filter.
#[test]
fn like_spellings() {
    assert_eq!(
        call("LIKE", &[Value::Str("abc".into()), Value::Str("a%".into())]),
        Value::Bool(true)
    );
    assert_eq!(
        call(
            "NOT_LIKE",
            &[Value::Str("abc".into()), Value::Str("a%".into())]
        ),
        Value::Bool(false)
    );
    assert_eq!(
        call(
            "ILIKE",
            &[Value::Str("ABC".into()), Value::Str("a%".into())]
        ),
        Value::Bool(true)
    );
    assert_eq!(
        call(
            "NOT_ILIKE",
            &[Value::Str("ABC".into()), Value::Str("a%".into())]
        ),
        Value::Bool(false)
    );
    assert_eq!(
        call("LIKE", &[Value::Str("ABC".into()), Value::Str("a%".into())]),
        Value::Bool(false)
    );
}

#[test]
fn json_contains_forms() {
    // `JsonManager::json_contains` (`json_manager_impl.cpp:444`) returns
    // false unless the document itself is an array, and then compares the
    // token against the top-level elements only.
    let doc = Value::Str("[1,2,\"x\"]".into());
    assert_eq!(
        call("JSON_CONTAINS", &[doc.clone(), Value::Int(2)]),
        Value::Bool(true)
    );
    assert_eq!(
        call("JSON_CONTAINS", &[doc.clone(), Value::Int(3)]),
        Value::Bool(false)
    );
    // An object is not an array, so it contains nothing.
    assert_eq!(
        call(
            "JSON_CONTAINS",
            &[Value::Str(r#"{"a":1}"#.into()), Value::Int(1)]
        ),
        Value::Bool(false)
    );
    // Three arguments navigate to the path first; there an array *does*
    // match element-wise.
    let nested = Value::Str(r#"{"b":[1,2]}"#.into());
    assert_eq!(
        call(
            "JSON_CONTAINS",
            &[nested.clone(), Value::Str("$.b".into()), Value::Int(1)]
        ),
        Value::Bool(true)
    );
    assert_eq!(
        call(
            "JSON_CONTAINS",
            &[nested, Value::Str("$.b".into()), Value::Int(9)]
        ),
        Value::Bool(false)
    );
    assert_eq!(
        call("JSON_CONTAINS", &[Value::Null, Value::Int(1)]),
        Value::Null
    );
}

/// The predicate helpers never coerce: `ISNAN(1)` is false because 1 is not a
/// float, and IS_NULL is the only one that reads NULL as true.
#[test]
fn predicate_helpers() {
    assert_eq!(call("ISNAN", &[Value::Float(f64::NAN)]), Value::Bool(true));
    assert_eq!(call("ISNAN", &[Value::Int(1)]), Value::Bool(false));
    assert_eq!(
        call("ISINF", &[Value::Float(f64::INFINITY)]),
        Value::Bool(true)
    );
    assert_eq!(call("ISINF", &[Value::Float(1.0)]), Value::Bool(false));
    assert_eq!(call("ISFINITE", &[Value::Float(1.0)]), Value::Bool(true));
    assert_eq!(call("ISFINITE", &[Value::Int(1)]), Value::Bool(true));
    assert_eq!(
        call("ISFINITE", &[Value::Float(f64::NAN)]),
        Value::Bool(false)
    );
    assert_eq!(call("IS_NULL", &[Value::Null]), Value::Bool(true));
    assert_eq!(call("IS_NULL", &[Value::Int(0)]), Value::Bool(false));
    assert_eq!(call("IS_NOT_NULL", &[Value::Null]), Value::Bool(false));
    assert_eq!(call("IS_NOT_NULL", &[Value::Int(0)]), Value::Bool(true));
}

#[test]
fn date_part_and_parse_json() {
    assert_eq!(
        call(
            "DATEPART",
            &[Value::Str("month".into()), Value::Str("2020-03-04".into())]
        ),
        Value::Int(3)
    );
    assert_eq!(
        call("DATE_PART", &[Value::Null, Value::Str("2020-03-04".into())]),
        Value::Null
    );
    // PARSE_JSON normalises the document and NULLs a malformed one.
    assert_eq!(
        call("PARSE_JSON", &[Value::Str(r#"{ "a" : 1 }"#.into())]),
        Value::Str(r#"{"a":1}"#.into())
    );
    assert_eq!(
        call("PARSE_JSON", &[Value::Str("{oops".into())]),
        Value::Null
    );
    assert_eq!(call("PARSE_JSON", &[Value::Int(1)]), Value::Null);
}

#[test]
fn cast_and_unknown_names() {
    assert_eq!(
        call("CAST", &[Value::Str("42".into()), Value::Str("int".into())]),
        Value::Int(42)
    );
    // A missing type argument is NULL, not "cast to the default type".
    assert_eq!(call("CAST", &[Value::Str("42".into())]), Value::Null);
    assert_eq!(
        call("CAST", &[Value::Str("42".into()), Value::Null]),
        Value::Null
    );
    // `registry::func` rejects unknown names, so this arm is only reachable
    // through a hand-built expression; it must answer NULL, not panic.
    assert_eq!(call("NO_SUCH_FUNCTION", &[Value::Int(1)]), Value::Null);
}
