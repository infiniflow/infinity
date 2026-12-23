// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! C++-compatible shortest float rendering (`std::to_chars` / `std::format("{}")`).

/// Shortest float rendering (`1.0` → `1`, `0.40` → `0.4`).
///
/// Matches C++'s three-argument `std::to_chars` (used by
/// `Embedding2StringInternal`) and `std::format("{}")`: the shortest
/// round-trip representation, choosing whichever of the fixed and scientific
/// spellings is shorter (fixed wins a tie).
pub fn fmt_f32_cpp(v: f32) -> String {
    if v == 0.0 {
        return if v.is_sign_negative() { "-0" } else { "0" }.to_string();
    }
    if !v.is_finite() {
        return if v.is_nan() {
            "nan"
        } else if v > 0.0 {
            "inf"
        } else {
            "-inf"
        }
        .to_string();
    }
    fmt_cpp_float(&shortest_sci_f32(v), v.is_sign_negative(), v)
}

/// The same for a `double` cell or a half-precision element widened to `f64`.
pub fn fmt_f64_cpp(v: f64) -> String {
    if v == 0.0 {
        return if v.is_sign_negative() { "-0" } else { "0" }.to_string();
    }
    if !v.is_finite() {
        return if v.is_nan() {
            "nan"
        } else if v > 0.0 {
            "inf"
        } else {
            "-inf"
        }
        .to_string();
    }
    fmt_cpp_float(&shortest_sci_f64(v), v.is_sign_negative(), v)
}

fn sci_from_decimal(text: &str) -> String {
    let text = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().unwrap_or(0)),
        None => (text, 0),
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = String::with_capacity(int_part.len() + frac_part.len());
    digits.push_str(int_part);
    digits.push_str(frac_part);
    let mut exponent = exponent + int_part.len() as i32 - 1;
    let leading = digits.chars().take_while(|c| *c == '0').count();
    if leading == digits.len() {
        return "0e0".to_string();
    }
    digits.drain(..leading);
    exponent -= leading as i32;
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    if digits.len() == 1 {
        format!("{digits}e{exponent}")
    } else {
        format!("{}.{}e{}", &digits[..1], &digits[1..], exponent)
    }
}

fn shortest_sci_f32(v: f32) -> String {
    let mut buffer = ryu::Buffer::new();
    sci_from_decimal(buffer.format_finite(v))
}

fn shortest_sci_f64(v: f64) -> String {
    let mut buffer = ryu::Buffer::new();
    sci_from_decimal(buffer.format_finite(v))
}

fn fmt_cpp_float<T: std::fmt::Display>(sci: &str, negative: bool, value: T) -> String {
    let (mantissa, exponent) = sci.split_once('e').expect("exponent");
    let exponent: i32 = exponent.parse().expect("exponent");
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let count = digits.len() as i32;
    let mut sci_out = String::new();
    if negative {
        sci_out.push('-');
    }
    sci_out.push_str(&digits[..1]);
    if count > 1 {
        sci_out.push('.');
        sci_out.push_str(&digits[1..]);
    }
    sci_out.push('e');
    sci_out.push(if exponent < 0 { '-' } else { '+' });
    sci_out.push_str(&format!("{:02}", exponent.abs()));
    let fraction = (count - (exponent + 1)).max(0) as usize;
    let out = format!("{value:.fraction$}");
    if out.len() <= sci_out.len() {
        out
    } else {
        sci_out
    }
}

#[cfg(test)]
mod tests {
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
}
