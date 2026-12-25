use super::{fmt_f32_cpp, fmt_f64_cpp};

/// `std::to_chars` (`std::format("{}")`) spells these; the fvecs fixture
/// in `test/sql/dml/import` compares against the engine byte for byte.
#[test]
fn the_shortest_form_matches_std_to_chars() {
    assert_eq!(fmt_f32_cpp(1.0), "1");
    assert_eq!(fmt_f32_cpp(0.0), "0");
    assert_eq!(fmt_f32_cpp(-0.0), "-0");
    assert_eq!(fmt_f32_cpp(0.5), "0.5");
    assert_eq!(fmt_f32_cpp(5.2582283e-05), "5.2582283e-05");
    assert_eq!(fmt_f32_cpp(1234567.0), "1234567");
    assert_eq!(fmt_f32_cpp(1.5e9), "1.5e+09");
    assert_eq!(fmt_f64_cpp(0.470703125), "0.470703125");
}

/// `0.470703125` is exactly between `0.47070312` and `0.47070313`.
/// Ryu (what `std::to_chars` uses) rounds the tie to even; Rust's own
/// shortest form rounds it up, which made the fvecs gate disagree with the
/// reference on that one element.
#[test]
// The literal is exact (`241 / 512`); clippy compares it with Rust's own
// shortest form and thinks the extra digits are redundant.
#[allow(clippy::excessive_precision)]
fn a_decimal_tie_rounds_like_ryu() {
    assert_eq!(fmt_f32_cpp(0.470703125), "0.47070312");
}
