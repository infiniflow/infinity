use super::*;

#[test]
fn numeric_comparisons_and_arithmetic_keep_decimal_values() {
    assert_eq!(compare("2.0", "10.0").unwrap(), Ordering::Less);
    assert_eq!(compare("1.0", "1.00").unwrap(), Ordering::Equal);
    assert_eq!(compare("-2", "-0.3").unwrap(), Ordering::Less);
    assert_eq!(compare("NaN", "Infinity").unwrap(), Ordering::Greater);
    assert_eq!(
        arithmetic("1.1", &Op::Plus, "2.2", |_| Ok(())).unwrap(),
        "3.3"
    );
    assert_eq!(
        arithmetic("1", &Op::Divide, "3", |_| Ok(())).unwrap(),
        "0.33333333333333333333"
    );
    assert_eq!(
        apply_modifier("-10.75", (4 << 16) + 1 + 4).unwrap(),
        "-10.8"
    );
    assert_eq!(
        apply_modifier("123", (2 << 16) + 4).unwrap_err().code,
        "22003"
    );
}

#[test]
fn encodes_base_ten_thousand_and_preserves_scale() {
    let wire = [0, 3, 0, 1, 0x40, 0, 0, 5, 0, 1, 0x09, 0x29, 0x1a, 0x85];
    assert_eq!(numeric_binary("-12345.67890").unwrap(), wire);
    assert_eq!(from_binary(&wire).as_deref(), Some("-12345.67890"));
    for (input, value) in [
        ("1.00e-5", "0.0000100"),
        ("0002e3", "2000"),
        ("-0.00", "0.00"),
        ("NaN", "NaN"),
        ("-Infinity", "-Infinity"),
    ] {
        let wire = numeric_binary(input).unwrap();
        assert_eq!(from_binary(&wire).as_deref(), Some(value));
    }
    assert!(from_binary(&[0; 7]).is_none());
    assert!(numeric_binary("1e1000000").is_err());
}
