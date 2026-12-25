use super::{fmt_f32_cpp, fmt_f64_cpp};

#[test]
#[allow(clippy::excessive_precision)]
fn matches_three_argument_std_to_chars_at_boundaries() {
    assert_eq!(fmt_f64_cpp(0.0001), "1e-04");
    assert_eq!(fmt_f64_cpp(1234567890123450.0), "1234567890123450");
    assert_eq!(fmt_f64_cpp(12345678901234568.0), "12345678901234568");
    assert_eq!(fmt_f64_cpp(1703388266810180352.0), "1703388266810180352");
    assert_eq!(fmt_f64_cpp(0.0001234567890123456), "0.0001234567890123456");
    assert_eq!(fmt_f32_cpp(123456792.0), "123456792");
    assert_eq!(fmt_f32_cpp(1.5e9), "1.5e+09");
    assert_eq!(fmt_f32_cpp(0.470703125), "0.47070312");
}
