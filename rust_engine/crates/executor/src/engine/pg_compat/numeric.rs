// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{cmp::Ordering, fmt::Write as _};

use num_bigint::{BigInt, Sign};
use parser::postgres::ast::BinaryOperator as Op;

use super::QueryError;

const POSITIVE: u16 = 0x0000;
const NEGATIVE: u16 = 0x4000;
const NAN: u16 = 0xc000;
const INFINITY: u16 = 0xd000;
const NEG_INFINITY: u16 = 0xf000;
const MAX_SCALE: u16 = 16_383;

struct Numeric {
    sign: u16,
    weight: i16,
    scale: u16,
    digits: Vec<u16>,
}

impl Numeric {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (sign, absolute) = split_sign(text);
        if let Some(special) = special_value(absolute, sign) {
            return Some(Self {
                sign: special,
                weight: 0,
                scale: 0,
                digits: Vec::new(),
            });
        }
        let (mantissa, exponent) = split_exponent(absolute)?;
        let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let scale = parsed_scale(integer, fraction, exponent)?;
        let Some((digits, weight)) = significant_digits(integer, fraction, exponent)? else {
            return Some(Self {
                sign: POSITIVE,
                weight: 0,
                scale,
                digits: Vec::new(),
            });
        };
        Some(Self {
            sign,
            weight,
            scale,
            digits,
        })
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(8 + self.digits.len() * 2);
        bytes.extend_from_slice(&(self.digits.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&self.weight.to_be_bytes());
        bytes.extend_from_slice(&self.sign.to_be_bytes());
        bytes.extend_from_slice(&self.scale.to_be_bytes());
        for digit in &self.digits {
            bytes.extend_from_slice(&digit.to_be_bytes());
        }
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (header, raw) = bytes.split_at_checked(8)?;
        let count = usize::from(u16::from_be_bytes(header[0..2].try_into().ok()?));
        let weight = i16::from_be_bytes(header[2..4].try_into().ok()?);
        let sign = u16::from_be_bytes(header[4..6].try_into().ok()?);
        let scale = u16::from_be_bytes(header[6..8].try_into().ok()?);
        if !matches!(sign, POSITIVE | NEGATIVE | NAN | INFINITY | NEG_INFINITY)
            || scale > MAX_SCALE
            || raw.len() != count * 2
        {
            return None;
        }
        if matches!(sign, NAN | INFINITY | NEG_INFINITY) && count != 0 {
            return None;
        }
        let digits = raw
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes)
            .collect::<Vec<_>>();
        if digits.iter().any(|&digit| digit > 9_999) {
            return None;
        }
        Some(Self {
            sign,
            weight,
            scale,
            digits,
        })
    }

    fn text(&self) -> String {
        match self.sign {
            NAN => return "NaN".to_owned(),
            INFINITY => return "Infinity".to_owned(),
            NEG_INFINITY => return "-Infinity".to_owned(),
            _ => {}
        }
        let digit = |group: i32| {
            usize::try_from(i32::from(self.weight) - group)
                .ok()
                .and_then(|index| self.digits.get(index))
                .copied()
                .unwrap_or(0)
        };
        let mut output = String::new();
        if self.sign == NEGATIVE && self.digits.iter().any(|&digit| digit > 0) {
            output.push('-');
        }
        let weight = i32::from(self.weight);
        if weight >= 0 && !self.digits.is_empty() {
            let _ = write!(output, "{}", digit(weight));
            for group in (0..weight).rev() {
                let _ = write!(output, "{:04}", digit(group));
            }
        } else {
            output.push('0');
        }
        if self.scale > 0 {
            output.push('.');
            let final_len = output.len() + usize::from(self.scale);
            for group in 1..=i32::from(self.scale.div_ceil(4)) {
                let _ = write!(output, "{:04}", digit(-group));
            }
            output.truncate(final_len);
        }
        output
    }

    fn order_class(&self) -> u8 {
        match self.sign {
            NEG_INFINITY => 0,
            NEGATIVE if !self.digits.is_empty() => 1,
            POSITIVE | NEGATIVE if self.digits.is_empty() => 2,
            INFINITY => 4,
            NAN => 5,
            _ => 3,
        }
    }

    fn integer(&self) -> BigInt {
        let text = self.text();
        let digits: Vec<u8> = text.bytes().filter(|byte| *byte != b'.').collect();
        BigInt::parse_bytes(&digits, 10).expect("finite numeric has decimal digits")
    }

    fn decimal_capacity(&self) -> usize {
        (usize::try_from(self.weight).unwrap_or_default() + 1) * 4 + usize::from(self.scale)
    }
}

pub fn numeric_binary(text: &str) -> Result<Vec<u8>, QueryError> {
    Numeric::parse(text)
        .map(|value| value.encode())
        .ok_or_else(|| QueryError::new("22003", "invalid or out-of-range PostgreSQL numeric"))
}

fn validate_numeric(text: &str, code: &'static str, message: &str) -> Result<(), QueryError> {
    Numeric::parse(text)
        .map(|_| ())
        .ok_or_else(|| QueryError::new(code, message))
}

pub(super) fn validate_literal(text: &str) -> Result<(), QueryError> {
    validate_numeric(text, "22003", "invalid or out-of-range PostgreSQL numeric")
}

pub(super) fn validate_text(text: &str) -> Result<(), QueryError> {
    validate_numeric(text, "22P02", "invalid PostgreSQL numeric value")
}

fn parse_pair(left: &str, right: &str) -> Result<(Numeric, Numeric), QueryError> {
    let (Some(left), Some(right)) = (Numeric::parse(left), Numeric::parse(right)) else {
        return Err(QueryError::new("22P02", "invalid PostgreSQL numeric value"));
    };
    Ok((left, right))
}

pub(super) fn compare(left: &str, right: &str) -> Result<Ordering, QueryError> {
    let (left, right) = parse_pair(left, right)?;
    let class = left.order_class();
    let ordering = class.cmp(&right.order_class());
    if ordering != Ordering::Equal || !matches!(class, 1 | 3) {
        return Ok(ordering);
    }
    let magnitude = left
        .weight
        .cmp(&right.weight)
        .then_with(|| left.digits.cmp(&right.digits));
    Ok(if class == 1 {
        magnitude.reverse()
    } else {
        magnitude
    })
}

fn power_of_ten(places: u16) -> BigInt {
    BigInt::from(10).pow(u32::from(places))
}

fn rounded_division(left: BigInt, right: BigInt) -> BigInt {
    let quotient = &left / &right;
    let remainder = left % right.clone();
    let twice_remainder = remainder.magnitude() << 1usize;
    if &twice_remainder < right.magnitude() {
        quotient
    } else if remainder.sign() == right.sign() {
        quotient + 1
    } else {
        quotient - 1
    }
}

fn decimal_text(integer: BigInt, scale: u16) -> Result<String, QueryError> {
    let mut text = integer.magnitude().to_str_radix(10);
    let scale = usize::from(scale);
    if text.len().saturating_sub(scale) > 131_072 {
        return Err(QueryError::new(
            "22003",
            "PostgreSQL numeric result is out of range",
        ));
    }
    if scale > 0 {
        if text.len() <= scale {
            text = format!("{text:0>width$}", width = scale + 1);
        }
        text.insert(text.len() - scale, '.');
    }
    if integer.sign() == Sign::Minus {
        text.insert(0, '-');
    }
    Ok(text)
}

pub(super) fn apply_modifier(text: &str, modifier: i32) -> Result<String, QueryError> {
    let value = Numeric::parse(text)
        .ok_or_else(|| QueryError::new("22P02", "invalid PostgreSQL numeric value"))?;
    if modifier < 4 || value.sign == NAN {
        return Ok(value.text());
    }
    if matches!(value.sign, INFINITY | NEG_INFINITY) {
        return Err(QueryError::new(
            "22003",
            "infinity exceeds NUMERIC precision",
        ));
    }
    let modifier = modifier - 4;
    let precision = (modifier >> 16) as usize;
    let scale = (modifier & 0x7ff) as u16;
    let integer = value.integer();
    let rounded = if scale >= value.scale {
        integer * power_of_ten(scale - value.scale)
    } else {
        rounded_division(integer, power_of_ten(value.scale - scale))
    };
    if rounded.magnitude().to_str_radix(10).len() > precision {
        return Err(QueryError::new("22003", "value exceeds NUMERIC precision"));
    }
    decimal_text(rounded, scale)
}

fn split_sign(text: &str) -> (u16, &str) {
    match text.strip_prefix('-') {
        Some(text) => (NEGATIVE, text),
        None => (POSITIVE, text.strip_prefix('+').unwrap_or(text)),
    }
}

fn special_value(absolute: &str, sign: u16) -> Option<u16> {
    if absolute.eq_ignore_ascii_case("nan") {
        return Some(NAN);
    }
    if absolute.eq_ignore_ascii_case("infinity") || absolute.eq_ignore_ascii_case("inf") {
        return Some(if sign == NEGATIVE {
            NEG_INFINITY
        } else {
            INFINITY
        });
    }
    None
}

fn split_exponent(absolute: &str) -> Option<(&str, i64)> {
    match absolute.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => Some((mantissa, exponent.parse::<i64>().ok()?)),
        None => Some((absolute, 0)),
    }
}

fn parsed_scale(integer: &str, fraction: &str, exponent: i64) -> Option<u16> {
    let digit_count = integer.len().checked_add(fraction.len())?;
    if digit_count == 0
        || !integer
            .bytes()
            .chain(fraction.bytes())
            .all(|digit| digit.is_ascii_digit())
    {
        return None;
    }
    let decimal = i64::try_from(integer.len()).ok()?.checked_add(exponent)?;
    let scale = u16::try_from(
        i64::try_from(digit_count)
            .ok()?
            .checked_sub(decimal)?
            .max(0),
    )
    .ok()?;
    (scale <= MAX_SCALE).then_some(scale)
}

fn significant_digits(
    integer: &str,
    fraction: &str,
    exponent: i64,
) -> Option<Option<(Vec<u16>, i16)>> {
    let decimal = i64::try_from(integer.len()).ok()?.checked_add(exponent)?;
    let mut significant = integer
        .bytes()
        .chain(fraction.bytes())
        .enumerate()
        .filter(|(_, digit)| *digit != b'0')
        .peekable();
    let Some(&(first, _)) = significant.peek() else {
        return Some(None);
    };
    let weight = i16::try_from(decimal.checked_sub(1 + first as i64)?.div_euclid(4)).ok()?;
    let mut digits = Vec::new();
    for (index, digit) in significant {
        let power = decimal.checked_sub(1 + index as i64)?;
        let group = usize::try_from(i64::from(weight).checked_sub(power.div_euclid(4))?).ok()?;
        if group >= usize::from(u16::MAX) {
            return None;
        }
        if digits.len() <= group {
            digits.resize(group + 1, 0);
        }
        digits[group] += u16::from(digit - b'0') * 10_u16.pow(power.rem_euclid(4) as u32);
    }
    Some(Some((digits, weight)))
}

pub(super) fn negate(
    text: &str,
    reserve: impl FnOnce(usize) -> Result<(), QueryError>,
) -> Result<String, QueryError> {
    let mut value = Numeric::parse(text)
        .ok_or_else(|| QueryError::new("22P02", "invalid PostgreSQL numeric value"))?;
    reserve(value.decimal_capacity().saturating_add(12))?;
    value.sign = match value.sign {
        POSITIVE => NEGATIVE,
        NEGATIVE => POSITIVE,
        INFINITY => NEG_INFINITY,
        NEG_INFINITY => INFINITY,
        _ => NAN,
    };
    Ok(value.text())
}

pub(super) fn arithmetic(
    left: &str,
    op: &Op,
    right: &str,
    reserve: impl FnOnce(usize) -> Result<(), QueryError>,
) -> Result<String, QueryError> {
    let (left, right) = parse_pair(left, right)?;
    reserve(arithmetic_reserve(&left, &right, op))?;
    if let Some(text) = special_arithmetic(&left, op, &right)? {
        return Ok(text);
    }
    finite_arithmetic(&left, op, &right)
}

fn arithmetic_reserve(left: &Numeric, right: &Numeric, op: &Op) -> usize {
    let l_digits = left.decimal_capacity();
    let r_digits = right.decimal_capacity();
    let work = if matches!(op, Op::Multiply | Op::Divide | Op::Modulo) {
        (l_digits / 4 + 1).saturating_mul(r_digits / 4 + 1)
    } else {
        0
    };
    l_digits
        .saturating_add(r_digits)
        .saturating_mul(8)
        .saturating_add(work)
}

fn special_arithmetic(
    left: &Numeric,
    op: &Op,
    right: &Numeric,
) -> Result<Option<String>, QueryError> {
    if matches!(left.sign, NAN) || matches!(right.sign, NAN) {
        return Ok(Some("NaN".to_owned()));
    }
    let l_infinite = matches!(left.sign, INFINITY | NEG_INFINITY);
    let r_infinite = matches!(right.sign, INFINITY | NEG_INFINITY);
    let l_negative = matches!(left.sign, NEGATIVE | NEG_INFINITY);
    let r_negative = matches!(right.sign, NEGATIVE | NEG_INFINITY);
    if !r_infinite && right.digits.is_empty() && matches!(op, Op::Divide | Op::Modulo) {
        return Err(QueryError::new("22012", "division by zero"));
    }
    if !l_infinite && !r_infinite {
        return Ok(None);
    }
    let text = infinity_operation(
        left, op, right, l_infinite, r_infinite, l_negative, r_negative,
    )?;
    Ok(Some(text))
}

#[allow(clippy::too_many_arguments)]
fn infinity_operation(
    left: &Numeric,
    op: &Op,
    right: &Numeric,
    l_infinite: bool,
    r_infinite: bool,
    l_negative: bool,
    r_negative: bool,
) -> Result<String, QueryError> {
    let text = match op {
        Op::Plus | Op::Minus => infinity_sum(op, l_infinite, r_infinite, l_negative, r_negative),
        Op::Multiply => {
            infinity_product(left, right, l_infinite, r_infinite, l_negative, r_negative)
        }
        Op::Divide => infinity_divide(l_infinite, r_infinite, l_negative, r_negative),
        Op::Modulo => return infinity_mod(left, l_infinite),
        _ => return Err(QueryError::new("42883", "unsupported NUMERIC operator")),
    };
    Ok(text.to_owned())
}

fn infinity_text(negative: bool) -> &'static str {
    if negative {
        "-Infinity"
    } else {
        "Infinity"
    }
}

fn infinity_sum(
    op: &Op,
    l_infinite: bool,
    r_infinite: bool,
    l_negative: bool,
    r_negative: bool,
) -> &'static str {
    let r_negative = r_negative ^ matches!(op, Op::Minus);
    if l_infinite && r_infinite && l_negative != r_negative {
        "NaN"
    } else {
        infinity_text(if l_infinite { l_negative } else { r_negative })
    }
}

fn infinity_product(
    left: &Numeric,
    right: &Numeric,
    l_infinite: bool,
    r_infinite: bool,
    l_negative: bool,
    r_negative: bool,
) -> &'static str {
    if !l_infinite && left.digits.is_empty() || !r_infinite && right.digits.is_empty() {
        "NaN"
    } else {
        infinity_text(l_negative != r_negative)
    }
}

fn infinity_divide(
    l_infinite: bool,
    r_infinite: bool,
    l_negative: bool,
    r_negative: bool,
) -> &'static str {
    if l_infinite && r_infinite {
        "NaN"
    } else if l_infinite {
        infinity_text(l_negative != r_negative)
    } else {
        "0"
    }
}

fn infinity_mod(left: &Numeric, l_infinite: bool) -> Result<String, QueryError> {
    if l_infinite {
        Ok("NaN".to_owned())
    } else {
        Ok(left.text())
    }
}

fn finite_arithmetic(left: &Numeric, op: &Op, right: &Numeric) -> Result<String, QueryError> {
    let common_scale = left.scale.max(right.scale);
    match op {
        Op::Plus | Op::Minus | Op::Modulo => finite_sum(left, op, right, common_scale),
        Op::Multiply => finite_product(left, right),
        Op::Divide => finite_quotient(left, right, common_scale),
        _ => Err(QueryError::new("42883", "unsupported NUMERIC operator")),
    }
}

fn finite_sum(
    left: &Numeric,
    op: &Op,
    right: &Numeric,
    common_scale: u16,
) -> Result<String, QueryError> {
    let left = left.integer() * power_of_ten(common_scale - left.scale);
    let right = right.integer() * power_of_ten(common_scale - right.scale);
    let result = match op {
        Op::Plus => left + right,
        Op::Minus => left - right,
        Op::Modulo => left % right,
        _ => unreachable!(),
    };
    decimal_text(result, common_scale)
}

fn finite_product(left: &Numeric, right: &Numeric) -> Result<String, QueryError> {
    let scale = left.scale + right.scale;
    let product = left.integer() * right.integer();
    if scale > MAX_SCALE {
        decimal_text(
            rounded_division(product, power_of_ten(scale - MAX_SCALE)),
            MAX_SCALE,
        )
    } else {
        decimal_text(product, scale)
    }
}

fn finite_quotient(
    left: &Numeric,
    right: &Numeric,
    common_scale: u16,
) -> Result<String, QueryError> {
    let weight = i32::from(left.weight)
        - i32::from(right.weight)
        - i32::from(left.digits.first().copied().unwrap_or(0) <= right.digits[0]);
    let scale = (16 - weight * 4)
        .max(i32::from(common_scale))
        .clamp(0, 1000) as u16;
    let numerator = left.integer() * power_of_ten(common_scale - left.scale + scale);
    let denominator = right.integer() * power_of_ten(common_scale - right.scale);
    decimal_text(rounded_division(numerator, denominator), scale)
}

pub(super) fn canonical_text(text: &str) -> Option<String> {
    Numeric::parse(text).map(|value| value.text())
}

pub(super) fn from_binary(bytes: &[u8]) -> Option<String> {
    Numeric::decode(bytes).map(|value| value.text())
}

#[cfg(test)]
#[path = "numeric_tests_ut.rs"]
mod tests;
