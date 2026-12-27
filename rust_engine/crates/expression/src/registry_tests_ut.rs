use super::*;
use crate::Value;

fn call(name: &str, args: Vec<Expr>) -> Expr {
    func(name, args).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// A typo is a compile error naming the offending function, not a NULL row.
#[test]
fn unknown_function_is_rejected_by_name() {
    let err = func("foobar", vec![Expr::Column(0)]).unwrap_err();
    assert_eq!(err, "unknown function 'foobar'");
    assert_eq!(
        check_function("Foobar").unwrap_err(),
        "unknown function 'Foobar'"
    );
    assert!(
        matches!(func("extract_weekday_of_month", vec![]), Err(e) if e.contains("extract_weekday_of_month"))
    );
}

/// Every scalar the crate implements still evaluates; one representative per family.
#[test]
fn implemented_families_still_evaluate() {
    let row = vec![Value::Str("2024-03-05 12:34:56".into())];
    // arithmetic
    assert_eq!(
        call(
            "POW",
            vec![Expr::Literal(Value::Int(2)), Expr::Literal(Value::Int(10))]
        )
        .eval(&row),
        Value::Float(1024.0)
    );
    // string
    assert_eq!(
        call("UPPER", vec![Expr::Literal(Value::Str("abc".into()))]).eval(&row),
        Value::Str("ABC".into())
    );
    // date
    assert_eq!(
        call("YEAR", vec![Expr::Column(0)]).eval(&row),
        Value::Int(2024)
    );
    // json
    assert_eq!(
        call(
            "JSON_EXTRACT",
            vec![
                Expr::Literal(Value::Str(r#"{"a":{"b":7}}"#.into())),
                Expr::Literal(Value::Str("$.a.b".into()))
            ]
        )
        .eval(&row),
        Value::Int(7)
    );
    // machine learning: the FDE family is the `fde` module's encoder.
    assert!(is_known_function("fde"));
    let cfg = crate::fde::FixedDimensionalEncodingConfig {
        dimension: 2,
        ..Default::default()
    };
    assert_eq!(
        crate::fde::generate_fixed_dimensional_encoding(&[1.0, 2.0, 3.0, 4.0], &cfg),
        Some(vec![4.0, 6.0])
    );
}

/// Lookup is case-insensitive and the aliases C++ registers all resolve.
#[test]
fn case_insensitive_and_aliases_resolve() {
    for name in [
        "abs",
        "Abs",
        "ABS", // upper case wins in C++ but lookup lower-cases
        "length",
        "char_length",
        "CHAR_LENGTH", // one FunctionSet in C++
        "char_position",
        "strpos",
        "instr",
        "pow",
        "power",
        "trunc",
        "truncate",
        "substring",
        "substr",
        "datepart",
        "date_part",
        "weekofyear",
        "dayofmonth",
        "dayofweek",
        "dayofyear",
        "is_null",
        "json_extract_string",
        "json_exists_path",
        "md5",
        "regex",
        "fde",
    ] {
        assert!(is_known_function(name), "{name} should resolve");
    }
    // the parser-rewritten EXTRACT form
    assert!(is_known_function("extract_hour"));
    assert!(is_known_function("EXTRACT_SECOND"));
    // special functions resolved by the planner / executor
    assert!(is_known_function("subquery"));
    assert!(is_known_function("Exists"));
    // the remaining names from C++ `RegisterSpecialFunction`
    assert!(is_known_function("create_timestamp"));
    assert!(is_known_function("DELETE_TIMESTAMP"));
    assert!(is_known_function("similarity_factors"));
    // `UNNEST` is expanded by the executor before the call is compiled
    assert!(is_known_function("Unnest"));
}

/// The whitelist has no duplicates and every entry resolves case-insensitively.
#[test]
fn registry_entries_are_unique_and_known() {
    let mut seen = std::collections::HashSet::new();
    for name in SCALAR_FUNCTIONS.iter().chain(SPECIAL_FUNCTIONS) {
        assert!(seen.insert(name.to_ascii_uppercase()), "duplicate {name}");
        assert!(is_known_function(name));
        assert!(!name.trim().is_empty());
    }
    assert!(SCALAR_FUNCTIONS.len() >= 50, "registry shrank unexpectedly");
}
