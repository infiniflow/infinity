// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `infinity-expression`: scalar expressions and their evaluation over a row.
//! Seeded with literals, column references and comparisons (M2).

#![forbid(unsafe_code)]

mod embedding;
pub use embedding::embedding_element_text;
pub mod fde;
pub mod json;
pub mod md5;
pub mod regex;
pub mod regex_literal;
pub mod registry;
pub mod scalar;

use std::cmp::Ordering;

use parser::{AggFunc, BinOp, CmpOp, Literal};

/// A runtime value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
    Null,
    /// A stored embedding cell kept as its raw typed bytes instead of rendered
    /// decimal text. The wire/Thrift path packs these bytes straight like the
    /// C++ `ColumnVector`; only display paths render it to text.
    Embedding {
        dimension: usize,
        element_type: i32,
        bytes: Vec<u8>,
    },
}

impl Value {
    pub fn from_literal(l: &Literal) -> Value {
        match l {
            Literal::Int(i) => Value::Int(*i),
            Literal::Float(f) => Value::Float(*f),
            Literal::Str(s) => Value::Str(s.clone()),
            Literal::Null => Value::Null,
            // Vectors / arrays render as `[a,b,c]` with elements re-joined compactly.
            Literal::Array(items) => Value::Str(format!("[{}]", items.join(","))),
            Literal::Vector(items) => {
                let parts: Vec<String> = items.iter().map(|x| x.to_string()).collect();
                Value::Str(format!("[{}]", parts.join(",")))
            }
        }
    }

    /// `.slt`-style rendering (REAL fixed 6 decimals, per PoC H).
    pub fn to_slt_string(&self) -> String {
        match self {
            Value::Int(i) => i.to_string(),
            Value::Float(f) => format!("{f:.6}"),
            Value::Str(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            Value::Null => "null".to_string(),
            Value::Embedding {
                dimension,
                element_type,
                bytes,
            } => embedding::render_embedding(*dimension, *element_type, bytes),
        }
    }

    /// [`Self::to_slt_string`] without the copy of a `Str` cell: the caller owns
    /// the value, so a text column's cell moves into the result instead of being
    /// cloned (20000 rows of a VARCHAR projection paid 20000 extra allocations).
    pub fn into_slt_string(self) -> String {
        match self {
            Value::Str(s) => s,
            other => other.to_slt_string(),
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    }

    /// Text-facing view used by the string functions: a raw embedding renders
    /// lazily to its old `[a,b,c]` form, while numbers/booleans stay `None`.
    fn text_cow(&self) -> Option<std::borrow::Cow<'_, str>> {
        match self {
            Value::Str(s) => Some(std::borrow::Cow::Borrowed(s)),
            Value::Embedding { .. } => Some(std::borrow::Cow::Owned(self.to_slt_string())),
            _ => None,
        }
    }

    /// Total-ish comparison: numeric vs numeric, string vs string; else `None`.
    pub fn partial_cmp_value(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Null, _) | (_, Value::Null) => None,
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            _ => match (self.as_f64(), other.as_f64()) {
                (Some(a), Some(b)) => a.partial_cmp(&b),
                _ => match (self, other) {
                    (Value::Str(a), Value::Str(b)) => Some(a.cmp(b)),
                    // booleans compare against their textual form too
                    (Value::Bool(b), Value::Str(s2)) => Some(b.to_string().cmp(s2)),
                    (Value::Str(s2), Value::Bool(b)) => Some(s2.cmp(&b.to_string())),
                    // Embeddings keep their old text-facing comparison
                    // behaviour rather than becoming universally incomparable.
                    (Value::Embedding { .. }, Value::Embedding { .. }) => {
                        Some(self.to_slt_string().cmp(&other.to_slt_string()))
                    }
                    (Value::Embedding { .. }, Value::Str(b)) => Some(self.to_slt_string().cmp(b)),
                    (Value::Str(a), Value::Embedding { .. }) => Some(a.cmp(&other.to_slt_string())),
                    (Value::Embedding { .. }, Value::Bool(b)) => {
                        Some(self.to_slt_string().cmp(&b.to_string()))
                    }
                    (Value::Bool(b), Value::Embedding { .. }) => {
                        Some(b.to_string().cmp(&other.to_slt_string()))
                    }
                    // implicit numeric coercion: number vs numeric string
                    (Value::Str(a), other2) => match (a.trim().parse::<f64>(), other2.as_f64()) {
                        (Ok(f), Some(g)) => f.partial_cmp(&g),
                        _ => None,
                    },
                    (other2, Value::Str(b)) => match (other2.as_f64(), b.trim().parse::<f64>()) {
                        (Some(f), Ok(g)) => f.partial_cmp(&g),
                        _ => None,
                    },
                    _ => None,
                },
            },
        }
    }
}

/// A scalar expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Column(usize),
    Literal(Value),
    Cmp(Box<Expr>, CmpOp, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    /// `expr IS [NOT] NULL`.
    IsNull(Box<Expr>, bool),
    /// `expr [NOT] LIKE pattern [ESCAPE c]`.
    Like(Box<Expr>, Box<Expr>, Option<char>, bool),
    /// `expr [NOT] IN (…)`.
    In(Box<Expr>, Vec<Expr>, bool),
    /// `a <op> b` arithmetic.
    Binary(Box<Expr>, BinOp, Box<Expr>),
    /// A scalar function call. Build it through [`registry::func`], which rejects
    /// names this crate does not implement (a typo is a bind-time error, as in the
    /// reference binder); [`crate::Expr::eval`] only evaluates known names.
    Func {
        name: String,
        args: Vec<Expr>,
    },
    /// `filter_text(col, '…', 'opts')` / `filter_fulltext(col, '…', 'opts')`:
    /// term matching over the given column's text (the third field carries the
    /// option string).
    FullText(usize, String, String),
    /// `regex(col, pattern)`: regular-expression search over a column's text.
    Regex(usize, Box<Expr>),
}

impl Expr {
    pub fn eval(&self, row: &[Value]) -> Value {
        match self {
            Expr::Column(i) => row.get(*i).cloned().unwrap_or(Value::Null),
            Expr::Literal(v) => v.clone(),
            Expr::Cmp(a, op, b) => {
                let x = a.eval(row);
                let y = b.eval(row);
                match x.partial_cmp_value(&y) {
                    Some(ord) => {
                        let r = match op {
                            CmpOp::Eq => ord == Ordering::Equal,
                            CmpOp::Ne => ord != Ordering::Equal,
                            CmpOp::Lt => ord == Ordering::Less,
                            CmpOp::Le => ord != Ordering::Greater,
                            CmpOp::Gt => ord == Ordering::Greater,
                            CmpOp::Ge => ord != Ordering::Less,
                        };
                        Value::Bool(r)
                    }
                    // A NULL operand makes the comparison unknown (falsy in WHERE).
                    None => Value::Null,
                }
            }
            // three-valued logic: NULL propagates unless the result is forced
            Expr::And(a, b) => {
                let (x, y) = (a.eval(row), b.eval(row));
                match (x, y) {
                    (Value::Bool(false), _) | (_, Value::Bool(false)) => Value::Bool(false),
                    (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                    _ => Value::Null,
                }
            }
            Expr::Or(a, b) => {
                let (x, y) = (a.eval(row), b.eval(row));
                match (x, y) {
                    (Value::Bool(true), _) | (_, Value::Bool(true)) => Value::Bool(true),
                    (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                    _ => Value::Null,
                }
            }
            Expr::Not(a) => match a.eval(row) {
                Value::Bool(b) => Value::Bool(!b),
                _ => Value::Null,
            },
            Expr::IsNull(a, neg) => {
                let is_null = matches!(a.eval(row), Value::Null);
                Value::Bool(is_null != *neg)
            }
            Expr::Like(a, pat, esc, neg) => {
                // Three-valued logic: a NULL on either side makes the result
                // UNKNOWN, as it does for a comparison. Coercing it to the text
                // `"null"` instead made `s LIKE 'null'` match the NULL row and
                // `s NOT LIKE 'null'` call that same row a match, so the two
                // predicates disagreed with `IS NULL` about one row.
                let value = a.eval(row);
                let pattern_value = pat.eval(row);
                if matches!(value, Value::Null) || matches!(pattern_value, Value::Null) {
                    return Value::Null;
                }
                let text = match value {
                    Value::Str(s) => s,
                    other => other.to_slt_string(),
                };
                let pattern = match pattern_value {
                    Value::Str(s) => s,
                    other => other.to_slt_string(),
                };
                // Infinity escapes with `\` unless ESCAPE says otherwise
                let e = esc.unwrap_or('\\');
                Value::Bool(like_match(&text, &pattern, e) != *neg)
            }
            Expr::In(a, vals, neg) => {
                let x = a.eval(row);
                if matches!(x, Value::Null) {
                    return Value::Null;
                }
                let evaluated: Vec<Value> = vals.iter().map(|v| v.eval(row)).collect();
                // Compare with implicit numeric coercion (`'90.5' IN (90.5)`).
                let found = evaluated
                    .iter()
                    .any(|v| x.partial_cmp_value(v) == Some(std::cmp::Ordering::Equal));
                if found {
                    // a match decides the answer regardless of NULLs in the list
                    return Value::Bool(!*neg);
                }
                if evaluated.iter().any(|v| matches!(v, Value::Null)) {
                    return Value::Null; // no match + a NULL => unknown
                }
                Value::Bool(*neg)
            }
            Expr::Binary(a, op, b) => {
                let x = a.eval(row);
                let y = b.eval(row);
                eval_binary(&x, *op, &y)
            }
            Expr::Func { name, args } => eval_func(name, args, row),
            Expr::FullText(i, q, opts) => {
                let text = match row.get(*i) {
                    Some(Value::Str(s)) => s.clone(),
                    Some(other) => other.to_slt_string(),
                    None => String::new(),
                };
                Value::Bool(fulltext_match(&text, q, opts))
            }
            Expr::Regex(i, pat) => {
                let text = match row.get(*i) {
                    Some(Value::Str(s)) => s.clone(),
                    Some(other) => other.to_slt_string(),
                    None => String::new(),
                };
                let pattern = match pat.eval(row) {
                    Value::Str(s) => s,
                    other => other.to_slt_string(),
                };
                Value::Bool(regex::is_match(&text, &pattern))
            }
        }
    }

    /// Convenience: evaluate as a boolean predicate (non-bool/NULL => false).
    pub fn eval_predicate(&self, row: &[Value]) -> bool {
        matches!(self.eval(row), Value::Bool(true))
    }
}

/// Evaluates `a <op> b` with numeric promotion; NULL propagates.
/// Sentinel prefix marking an encoded interval string (`<tag><n> <unit>`).
const INTERVAL_TAG: char = '\u{1}';

fn parse_interval(s: &str) -> Option<(i64, String)> {
    let rest = s.strip_prefix(INTERVAL_TAG)?;
    let (n, unit) = rest.split_once(' ')?;
    Some((n.trim().parse().ok()?, unit.trim().to_ascii_uppercase()))
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// A parsed date / time / datetime, used for `± INTERVAL` arithmetic.
struct Dt {
    y: i64,
    mo: i64,
    d: i64,
    h: i64,
    mi: i64,
    s: i64,
    has_date: bool,
    has_time: bool,
}

fn parse_dt(s: &str) -> Option<Dt> {
    let s = s.trim();
    let (dp, tp) = if let Some((a, b)) = s.split_once(' ') {
        (Some(a), Some(b))
    } else if s.contains(':') {
        (None, Some(s))
    } else {
        (Some(s), None)
    };
    let (y, mo, d) = match dp {
        Some(dp) => {
            let p: Vec<&str> = dp.split('-').collect();
            if p.len() != 3 {
                return None;
            }
            (p[0].parse().ok()?, p[1].parse().ok()?, p[2].parse().ok()?)
        }
        None => (1970, 1, 1),
    };
    let (h, mi, sec) = match tp {
        Some(tp) => {
            let p: Vec<&str> = tp.split(':').collect();
            let g = |i: usize| -> i64 {
                p.get(i)
                    .map(|v| v.split('.').next().unwrap_or(v).trim().parse().unwrap_or(0))
                    .unwrap_or(0)
            };
            (g(0), g(1), g(2))
        }
        None => (0, 0, 0),
    };
    Some(Dt {
        y,
        mo,
        d,
        h,
        mi,
        s: sec,
        has_date: dp.is_some(),
        has_time: tp.is_some(),
    })
}

impl Dt {
    fn clamp_day(&mut self) {
        let dim = days_in_month(self.y, self.mo);
        if self.d > dim {
            self.d = dim;
        }
    }

    fn add_days(&mut self, n: i64) {
        let (y, m, d) = civil_from_days(days_from_civil(self.y, self.mo, self.d) + n);
        self.y = y;
        self.mo = m;
        self.d = d;
    }

    fn add_seconds(&mut self, secs: i64) {
        let total = self.h * 3600 + self.mi * 60 + self.s + secs;
        let days = total.div_euclid(86400);
        let rem = total.rem_euclid(86400);
        if days != 0 && self.has_date {
            self.add_days(days);
        }
        self.h = rem / 3600;
        self.mi = (rem % 3600) / 60;
        self.s = rem % 60;
    }

    fn add(&mut self, n: i64, unit: &str) -> Option<()> {
        match unit {
            "YEAR" | "YEARS" => {
                self.y += n;
                self.clamp_day();
            }
            "MONTH" | "MONTHS" => {
                let total = (self.y * 12 + (self.mo - 1)) + n;
                self.y = total.div_euclid(12);
                self.mo = total.rem_euclid(12) + 1;
                self.clamp_day();
            }
            "WEEK" | "WEEKS" => self.add_days(n * 7),
            "DAY" | "DAYS" => self.add_days(n),
            "HOUR" | "HOURS" => self.add_seconds(n * 3600),
            "MINUTE" | "MINUTES" => self.add_seconds(n * 60),
            "SECOND" | "SECONDS" => self.add_seconds(n),
            _ => return None,
        }
        Some(())
    }

    fn render(&self) -> String {
        if self.has_date && self.has_time {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                self.y, self.mo, self.d, self.h, self.mi, self.s
            )
        } else if self.has_date {
            format!("{:04}-{:02}-{:02}", self.y, self.mo, self.d)
        } else {
            format!("{:02}:{:02}:{:02}", self.h, self.mi, self.s)
        }
    }
}

/// Applies `date/time ± interval`; returns `None` when neither operand is a
/// date/time paired with an interval.
fn datetime_arith(x: &str, op: BinOp, y: &str) -> Option<Value> {
    let (base, n, unit, sub) = match (parse_interval(x), parse_interval(y)) {
        (None, Some((n, u))) => (x, n, u, op == BinOp::Sub),
        (Some((n, u)), None) if op == BinOp::Add => (y, n, u, false),
        _ => return None,
    };
    let mut dt = parse_dt(base)?;
    dt.add(if sub { -n } else { n }, &unit)?;
    Some(Value::Str(dt.render()))
}

fn eval_binary(a: &Value, op: BinOp, b: &Value) -> Value {
    // date/time ± interval, or interval + date/time
    if let (Value::Str(x), Value::Str(y)) = (a, b) {
        if let Some(v) = datetime_arith(x, op, y) {
            return v;
        }
    }
    let (x, y) = match (a, b) {
        (Value::Int(x), Value::Int(y)) if matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul) => {
            let v = match op {
                BinOp::Add => x.wrapping_add(*y),
                BinOp::Sub => x.wrapping_sub(*y),
                _ => x.wrapping_mul(*y),
            };
            return Value::Int(v);
        }
        (Value::Int(x), Value::Int(y)) if op == BinOp::Mod => {
            // `i64::MIN % -1` overflows the remainder; the reference answers
            // NULL (`modulo_impl.cpp:30-38`).
            return match *y {
                0 => Value::Null,
                -1 => x.checked_rem(-1).map(Value::Int).unwrap_or(Value::Null),
                _ => Value::Int(x % y),
            };
        }
        _ => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => (x, y),
            _ => return Value::Null,
        },
    };
    Value::Float(match op {
        BinOp::Add => x + y,
        BinOp::Sub => x - y,
        BinOp::Mul => x * y,
        BinOp::Div => {
            if y == 0.0 {
                return Value::Null;
            }
            x / y
        }
        BinOp::Mod => {
            if y == 0.0 {
                return Value::Null;
            }
            x % y
        }
    })
}

/// `CAST(value AS type)`; out-of-range / unparseable numeric casts yield NULL.
/// The leading numeric prefix of `s` (optional sign, digits, optional fraction
/// and exponent), or `None` when `s` does not start with a number. Mirrors the
/// implicit string-to-number cast behind `CAST('300test' AS INT)`.
fn leading_number(s: &str) -> Option<&str> {
    let t = s.trim_start();
    let bytes = t.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let digits_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == digits_start {
        return None;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        let j = i + 1;
        let mut k = j;
        while k < bytes.len() && bytes[k].is_ascii_digit() {
            k += 1;
        }
        if k > j {
            i = k;
        }
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let mut k = i + 1;
        if k < bytes.len() && (bytes[k] == b'+' || bytes[k] == b'-') {
            k += 1;
        }
        let d0 = k;
        while k < bytes.len() && bytes[k].is_ascii_digit() {
            k += 1;
        }
        if k > d0 {
            i = k;
        }
    }
    Some(&t[..i])
}

fn cast_value(v: &Value, ty: &str) -> Value {
    if matches!(v, Value::Null) {
        return Value::Null;
    }
    let as_int = |v: &Value| -> Option<i64> {
        match v {
            Value::Int(i) => Some(*i),
            Value::Float(f) => Some(*f as i64),
            Value::Bool(b) => Some(i64::from(*b)),
            Value::Str(s) => s
                .trim()
                .parse::<i64>()
                .ok()
                .or_else(|| leading_number(s).and_then(|p| p.parse::<i64>().ok())),
            Value::Null | Value::Embedding { .. } => None,
        }
    };
    // C++ casts a floating value to a 32/64-bit integer with `std::nearbyint`
    // (round half to even); only the narrow integer casts truncate.
    let as_int_round = |v: &Value| -> Option<i64> {
        match v {
            Value::Float(f) => Some(f.round_ties_even() as i64),
            other => as_int(other),
        }
    };
    let as_float = |v: &Value| -> Option<f64> {
        match v {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            Value::Bool(b) => Some(f64::from(u8::from(*b))),
            Value::Str(s) => s
                .trim()
                .parse::<f64>()
                .ok()
                .or_else(|| leading_number(s).and_then(|p| p.parse::<f64>().ok())),
            Value::Null | Value::Embedding { .. } => None,
        }
    };
    match ty {
        "TINYINT" => as_int(v)
            .and_then(|i| i8::try_from(i).ok())
            .map(|i| Value::Int(i as i64))
            .unwrap_or(Value::Null),
        "SMALLINT" => as_int(v)
            .and_then(|i| i16::try_from(i).ok())
            .map(|i| Value::Int(i as i64))
            .unwrap_or(Value::Null),
        "INT" | "INTEGER" => as_int_round(v)
            .and_then(|i| i32::try_from(i).ok())
            .map(|i| Value::Int(i as i64))
            .unwrap_or(Value::Null),
        "BIGINT" => as_int_round(v).map(Value::Int).unwrap_or(Value::Null),
        "FLOAT" | "REAL" => match as_float(v) {
            Some(f) => Value::Float((f as f32) as f64),
            None => Value::Null,
        },
        "DOUBLE" => as_float(v).map(Value::Float).unwrap_or(Value::Null),
        "BOOL" | "BOOLEAN" => match v {
            Value::Bool(b) => Value::Bool(*b),
            Value::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Value::Bool(true),
                "false" | "0" => Value::Bool(false),
                _ => Value::Null,
            },
            Value::Int(i) => Value::Bool(*i != 0),
            _ => Value::Null,
        },
        // JSON: re-serialise compactly with sorted keys.
        "JSON" => match v.text_cow() {
            Some(s) => match crate::json::parse(&s) {
                Some(j) => Value::Str(j.compact()),
                None => Value::Str(s.into_owned()),
            },
            None => v.clone(),
        },
        // VARCHAR / TEXT / STRING and anything else: render as text.
        _ => Value::Str(v.to_slt_string()),
    }
}

/// Parsed date/time components (`None` when absent from the text form).
#[derive(Default)]
struct DtFields {
    year: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
    hour: Option<i64>,
    minute: Option<i64>,
    second: Option<i64>,
}

fn dt_fields(s: &str) -> DtFields {
    let mut f = DtFields::default();
    let s = s.trim();
    let (date_part, time_part) = if let Some((a, b)) = s.split_once(' ') {
        (Some(a), Some(b))
    } else if s.contains(':') {
        (None, Some(s))
    } else {
        (Some(s), None)
    };
    if let Some(d) = date_part {
        // a leading '-' denotes a BC year
        let (neg, dd) = match d.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, d),
        };
        let mut it = dd.split('-');
        if let Some(y) = it.next().and_then(|x| x.parse::<i64>().ok()) {
            f.year = Some(if neg { -y } else { y });
        }
        f.month = it.next().and_then(|x| x.parse().ok());
        f.day = it.next().and_then(|x| x.parse().ok());
    }
    if let Some(t) = time_part {
        let mut it = t.split(':');
        f.hour = it.next().and_then(|x| x.parse().ok());
        f.minute = it.next().and_then(|x| x.parse().ok());
        f.second = it
            .next()
            .and_then(|x| x.split('.').next().unwrap_or(x).parse().ok());
    }
    f
}

/// Days since 1970-01-01 (Howard Hinnant's civil algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Evaluates a date/time component function.
fn dt_component(s: &str, field: &str) -> Value {
    let f = dt_fields(s);
    let int = |o: Option<i64>| o.map(Value::Int).unwrap_or(Value::Null);
    match field {
        "YEAR" => int(f.year),
        "MONTH" | "MON" => int(f.month),
        "DAY" | "DAYOFMONTH" => int(f.day),
        "HOUR" => int(f.hour.or(Some(0))),
        "MINUTE" => int(f.minute.or(Some(0))),
        "SECOND" => int(f.second.or(Some(0))),
        "QUARTER" => int(f.month.map(|m| (m - 1) / 3 + 1)),
        "ERA" => int(f.year.map(|y| i64::from(y > 0))),
        "CENTURY" => int(f.year.map(|y| {
            if y > 0 {
                (y - 1) / 100 + 1
            } else {
                -((-y) / 100 + 1)
            }
        })),
        "EPOCH" => match (f.year, f.month, f.day) {
            (Some(y), Some(m), Some(d)) => {
                let days = days_from_civil(y, m, d);
                if f.hour.is_some() {
                    Value::Int(
                        days * 86400
                            + f.hour.unwrap_or(0) * 3600
                            + f.minute.unwrap_or(0) * 60
                            + f.second.unwrap_or(0),
                    )
                } else {
                    Value::Int(days)
                }
            }
            _ => Value::Null,
        },
        "WEEKOFYEAR" | "WEEK" => match (f.year, f.month, f.day) {
            (Some(y), Some(m), Some(d)) => Value::Int(iso_week(y, m, d)),
            _ => Value::Null,
        },
        "DAYOFYEAR" => match (f.year, f.month, f.day) {
            (Some(y), Some(m), Some(d)) => {
                Value::Int(days_from_civil(y, m, d) - days_from_civil(y, 1, 1) + 1)
            }
            _ => Value::Null,
        },
        // weekday: 0 = Sunday … 6 = Saturday
        "WEEKDAY" => match (f.year, f.month, f.day) {
            (Some(y), Some(m), Some(d)) => Value::Int((days_from_civil(y, m, d) + 4).rem_euclid(7)),
            _ => Value::Null,
        },
        // day of week: ISO-8601, 1 = Monday … 7 = Sunday
        "DAYOFWEEK" => match (f.year, f.month, f.day) {
            (Some(y), Some(m), Some(d)) => {
                Value::Int((days_from_civil(y, m, d) + 3).rem_euclid(7) + 1)
            }
            _ => Value::Null,
        },
        _ => Value::Null,
    }
}

/// ISO-8601 week number.
fn iso_week(y: i64, m: i64, d: i64) -> i64 {
    let days = days_from_civil(y, m, d);
    // ISO weekdays: Monday = 1 … Sunday = 7 (1970-01-01 was a Thursday = 4).
    let dow = (days.rem_euclid(7)) + 4;
    let dow = if dow > 7 { dow - 7 } else { dow };
    let thursday = days - (dow - 4);
    let (ty, _, _) = civil_from_days(thursday);
    let jan1 = days_from_civil(ty, 1, 1);
    (thursday - jan1) / 7 + 1
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Tokenises text into lowercase word tokens.
fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect()
}

/// `filter_text` semantics: whitespace-separated terms are AND-ed; `OR`
/// separates alternatives; every term of a group must appear.
/// Required number of matching terms for a group of `optional` terms, from a
/// Lucene `minimum_should_match` spec: a whitespace-separated list of
/// `[n<]value` clauses evaluated in order (the last applicable one wins), where
/// `value` is a count, a percentage, or a negative form.
pub fn minimum_should_match(spec: &str, optional: usize) -> usize {
    if optional == 0 {
        return 0;
    }
    let clause_value = |value: &str| -> Option<usize> {
        let (num, pct) = match value.strip_suffix('%') {
            Some(n) => (n, true),
            None => (value, false),
        };
        let n: i64 = num.trim().parse().ok()?;
        if pct {
            let scaled = (optional as f64 * n.unsigned_abs() as f64 / 100.0).floor() as i64;
            Some(if n < 0 {
                (optional as i64 - scaled).max(0) as usize
            } else {
                scaled.max(0) as usize
            })
        } else {
            Some(if n < 0 {
                (optional as i64 + n).max(0) as usize
            } else {
                n as usize
            })
        }
    };
    let mut required = 1usize.min(optional);
    for clause in spec.split_whitespace() {
        match clause.split_once('<') {
            Some((cond, rest)) => {
                let cond: i64 = match cond.trim().parse() {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if optional as i64 > cond {
                    match clause_value(rest.trim()) {
                        Some(v) => required = v.min(optional),
                        None => continue,
                    }
                } else {
                    required = optional;
                }
            }
            None => match clause_value(clause) {
                Some(v) => required = v.min(optional),
                None => continue,
            },
        }
    }
    required
}

/// `filter_text` / `filter_fulltext` term matching. The query is split into
/// `OR` groups (the default operator is `or`, so the last group's terms each
/// count as optional); `operator=and` and `minimum_should_match` refine how
/// many terms a group must contain.
fn fulltext_match(text: &str, query: &str, opts: &str) -> bool {
    let doc = tokens(text);
    let mut operator_and = false;
    let mut msm: Option<String> = None;
    for part in opts.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            match k.trim().to_ascii_lowercase().as_str() {
                "operator" if v.trim().eq_ignore_ascii_case("and") => operator_and = true,
                "minimum_should_match" => msm = Some(v.trim().to_string()),
                _ => {}
            }
        }
    }
    let mut groups: Vec<Vec<String>> = vec![Vec::new()];
    for w in query.split_whitespace() {
        if w.eq_ignore_ascii_case("or") {
            groups.push(Vec::new());
        } else {
            groups.last_mut().unwrap().extend(tokens(w));
        }
    }
    groups.iter().filter(|g| !g.is_empty()).any(|g| {
        let hits = g.iter().filter(|t| doc.iter().any(|d| d == *t)).count();
        let need = if operator_and {
            g.len()
        } else if let Some(m) = &msm {
            minimum_should_match(m, g.len())
        } else {
            1
        };
        need > 0 && hits >= need
    })
}

/// A LIKE pattern with at most one wildcard at each boundary.
/// With an unescaped percent wildcard, `%` and `%%` both match an empty substring.
pub enum LiteralLike<'a> {
    Contains(&'a str),
    Prefix(&'a str),
    Suffix(&'a str),
    Exact(&'a str),
}

impl<'a> LiteralLike<'a> {
    pub fn parse(pattern: &'a str, escape: char) -> Option<Self> {
        if escape == '%' {
            return None;
        }
        if pattern == "%" {
            return Some(Self::Contains(""));
        }
        let leading = pattern.strip_prefix('%');
        let body = leading.unwrap_or(pattern);
        let trailing = body.strip_suffix('%');
        let literal = trailing.unwrap_or(body);
        if literal.contains(['%', '_', escape]) {
            return None;
        }
        Some(match (leading.is_some(), trailing.is_some()) {
            (true, true) => Self::Contains(literal),
            (false, true) => Self::Prefix(literal),
            (true, false) => Self::Suffix(literal),
            (false, false) => Self::Exact(literal),
        })
    }

    pub fn matches(&self, text: &str) -> bool {
        match *self {
            Self::Contains(literal) => text.contains(literal),
            Self::Prefix(literal) => text.starts_with(literal),
            Self::Suffix(literal) => text.ends_with(literal),
            Self::Exact(literal) => text == literal,
        }
    }

    pub fn matches_case_insensitive(&self, text: &str) -> bool {
        let text = fold_like(text);
        match *self {
            Self::Contains(literal) => text.contains(&fold_like(literal)),
            Self::Prefix(literal) => text.starts_with(&fold_like(literal)),
            Self::Suffix(literal) => text.ends_with(&fold_like(literal)),
            Self::Exact(literal) => text == fold_like(literal),
        }
    }
}

fn fold_like(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// SQL `LIKE`: `%` matches any run of characters, `_` a single character.
pub fn like_match(text: &str, pattern: &str, escape: char) -> bool {
    if let Some(literal) = LiteralLike::parse(pattern, escape) {
        return literal.matches(text);
    }
    like_match_pattern(text, pattern, escape, false)
}

/// Evaluates a general LIKE pattern after the caller has checked for a
/// literal fast path. ILIKE folds literals only after recognizing escapes.
pub fn like_match_pattern(text: &str, pattern: &str, escape: char, insensitive: bool) -> bool {
    #[derive(Clone, Copy)]
    enum Token {
        Any,
        One,
        Literal(char),
    }

    let mut tokens = Vec::new();
    let mut it = pattern.chars();
    while let Some(c) = it.next() {
        let token = match c {
            c if c == escape => Token::Literal(it.next().unwrap_or(c)),
            '%' => Token::Any,
            '_' => Token::One,
            c => Token::Literal(c),
        };
        match token {
            Token::Literal(c) if insensitive => tokens.extend(c.to_lowercase().map(Token::Literal)),
            token => tokens.push(token),
        }
    }
    let folded;
    let text = if insensitive {
        folded = fold_like(text);
        folded.as_str()
    } else {
        text
    };
    // Each column matches one pattern prefix. Keep the previous row's
    // diagonal before overwriting its cell with the current row.
    let mut matches = vec![false; tokens.len() + 1];
    matches[0] = true;
    for (index, token) in tokens.iter().enumerate() {
        matches[index + 1] = matches[index] && matches!(token, Token::Any);
    }
    for c in text.chars() {
        let mut diagonal = matches[0];
        matches[0] = false;
        for (index, token) in tokens.iter().enumerate() {
            let above = matches[index + 1];
            matches[index + 1] = match token {
                Token::Any => above || matches[index],
                Token::One => diagonal,
                Token::Literal(literal) => diagonal && c == *literal,
            };
            diagonal = above;
        }
    }
    matches[tokens.len()]
}

/// Evaluates a scalar function. The name must be one of the functions registered
/// in [`registry`]: callers construct calls through [`registry::func`], which
/// rejects an unknown name at bind time instead of letting it evaluate to NULL.
/// Evaluates a scalar function. The name must be one of the functions registered
/// in [`registry`]: callers construct calls through [`registry::func`], which
/// rejects an unknown name at bind time instead of letting it evaluate to NULL.
///
/// Each family lives in its own helper, so a new function joins its family's
/// match instead of growing this dispatcher. The families' name sets are
/// disjoint, so the order of the calls does not affect the answer.
fn eval_func(name: &str, args: &[Expr], row: &[Value]) -> Value {
    let up = name.to_ascii_uppercase();
    for family in [
        eval_numeric_func as fn(&str, &[Expr], &[Value]) -> Option<Value>,
        eval_string_func as fn(&str, &[Expr], &[Value]) -> Option<Value>,
        eval_like_func as fn(&str, &[Expr], &[Value]) -> Option<Value>,
        eval_json_func as fn(&str, &[Expr], &[Value]) -> Option<Value>,
        eval_datetime_func as fn(&str, &[Expr], &[Value]) -> Option<Value>,
        eval_predicate_func as fn(&str, &[Expr], &[Value]) -> Option<Value>,
    ] {
        if let Some(value) = family(&up, args, row) {
            return value;
        }
    }
    // `registry::func` rejects every name no family implements, so this is
    // only reachable through a hand-built expression; it answers NULL rather
    // than panicking.
    Value::Null
}

/// The numeric family: one arm per name, each NULL on a non-numeric argument.
fn eval_numeric_func(name: &str, args: &[Expr], row: &[Value]) -> Option<Value> {
    let a0 = || args.first().map(|e| e.eval(row)).unwrap_or(Value::Null);
    let a1 = || args.get(1).map(|e| e.eval(row)).unwrap_or(Value::Null);
    Some(match name {
        "POW" | "POWER" => match (a0().as_f64(), a1().as_f64()) {
            (Some(x), Some(y)) => Value::Float(x.powf(y)),
            _ => Value::Null,
        },
        "SQRT" => a0()
            .as_f64()
            .map(|v| Value::Float(v.sqrt()))
            .unwrap_or(Value::Null),
        "LN" => a0()
            .as_f64()
            .map(|v| Value::Float(v.ln()))
            .unwrap_or(Value::Null),
        "LOG10" => a0()
            .as_f64()
            .map(|v| Value::Float(v.log10()))
            .unwrap_or(Value::Null),
        "LOG2" => a0()
            .as_f64()
            .map(|v| Value::Float(v.log2()))
            .unwrap_or(Value::Null),
        "EXP" => a0()
            .as_f64()
            .map(|v| Value::Float(v.exp()))
            .unwrap_or(Value::Null),
        // `abs(i64::MIN)` has no representable result; the reference answers
        // NULL (`abs_impl.cpp:30-37`) instead of panicking on the negation.
        "ABS" => match a0() {
            Value::Int(i) => i.checked_abs().map(Value::Int).unwrap_or(Value::Null),
            Value::Float(f) => Value::Float(f.abs()),
            _ => Value::Null,
        },
        "CEIL" | "CEILING" => a0()
            .as_f64()
            .map(|v| Value::Float(v.ceil()))
            .unwrap_or(Value::Null),
        "FLOOR" => a0()
            .as_f64()
            .map(|v| Value::Float(v.floor()))
            .unwrap_or(Value::Null),
        "ROUND" => {
            let x = a0();
            // 1-argument ROUND preserves the argument's type; 2-argument ROUND
            // returns a float, rounded to `n` decimal places (negative `n`
            // rounds to tens/hundreds/…).
            if args.len() < 2 {
                return Some(match x {
                    Value::Int(i) => Value::Int(i),
                    Value::Float(f) => Value::Float(f.round()),
                    _ => Value::Null,
                });
            }
            let xf = match &x {
                Value::Float(f) => *f,
                Value::Int(i) => *i as f64,
                _ => return Some(Value::Null),
            };
            let n = match a1() {
                Value::Int(i) => i,
                Value::Float(f) => f as i64,
                _ => 0,
            };
            let m = 10f64.powi(n as i32);
            Value::Float((xf * m).round() / m)
        }
        "TRUNC" | "TRUNCATE" => {
            let Some(xf) = a0().as_f64() else {
                return Some(Value::Null);
            };
            let n = match a1() {
                Value::Int(i) => i,
                Value::Float(f) => f as i64,
                _ => 0,
            };
            // Match the reference's `snprintf("%.*f", n, value)`: format the
            // stored float directly instead of `trunc(x*10^n)/10^n`, which
            // turns a binary32 value like 2.1 (2.0999999…) into 2.09.
            Value::Str(format!("{xf:.prec$}", prec = n.max(0) as usize))
        }
        // 1-based position of a substring, or 0 when absent
        _ => return None,
    })
}

/// The string family. Every arm answers NULL for a non-string argument.
fn eval_string_func(name: &str, args: &[Expr], row: &[Value]) -> Option<Value> {
    let a0 = || args.first().map(|e| e.eval(row)).unwrap_or(Value::Null);
    let a1 = || args.get(1).map(|e| e.eval(row)).unwrap_or(Value::Null);
    Some(match name {
        "CHAR_POSITION" | "STRPOS" | "INSTR" => match (a0().text_cow(), a1().text_cow()) {
            (Some(hay), Some(needle)) => match hay.find(needle.as_ref()) {
                Some(i) => Value::Int(hay[..i].chars().count() as i64 + 1),
                None => Value::Int(0),
            },
            _ => Value::Null,
        },
        "UPPER" => match a0().text_cow() {
            Some(s) => Value::Str(s.to_uppercase()),
            None => Value::Null,
        },
        "LOWER" => match a0().text_cow() {
            Some(s) => Value::Str(s.to_lowercase()),
            None => Value::Null,
        },
        "LENGTH" | "CHAR_LENGTH" | "LEN" => match a0().text_cow() {
            Some(s) => Value::Int(s.chars().count() as i64),
            None => Value::Null,
        },
        "REVERSE" => match a0().text_cow() {
            Some(s) => Value::Str(s.chars().rev().collect()),
            None => Value::Null,
        },
        "TRIM" => match a0().text_cow() {
            Some(s) => Value::Str(s.trim().to_string()),
            None => Value::Null,
        },
        "LTRIM" => match a0().text_cow() {
            Some(s) => Value::Str(s.trim_start().to_string()),
            None => Value::Null,
        },
        "RTRIM" => match a0().text_cow() {
            Some(s) => Value::Str(s.trim_end().to_string()),
            None => Value::Null,
        },
        "SUBSTRING" | "SUBSTR" => match a0().text_cow() {
            Some(s) => {
                let chars: Vec<char> = s.chars().collect();
                let start = match a1() {
                    Value::Int(i) if i >= 0 => i as usize,
                    Value::Int(i) => chars.len().saturating_sub((-i) as usize),
                    _ => 0,
                };
                let len = match args.get(2).map(|e| e.eval(row)) {
                    Some(Value::Int(i)) if i >= 0 => Some(i as usize),
                    _ => None,
                };
                let end = len
                    .map(|l| (start + l).min(chars.len()))
                    .unwrap_or(chars.len());
                let start = start.min(chars.len());
                Value::Str(chars[start..end].iter().collect())
            }
            _ => Value::Null,
        },
        "MD5" => match a0() {
            Value::Str(s) => Value::Str(md5::md5_hex(&s)),
            other => Value::Str(md5::md5_hex(&other.to_slt_string())),
        },
        _ => return None,
    })
}

/// The four LIKE spellings, which differ only in case folding and negation.
fn eval_like_func(name: &str, args: &[Expr], row: &[Value]) -> Option<Value> {
    let a0 = || args.first().map(|e| e.eval(row)).unwrap_or(Value::Null);
    let a1 = || args.get(1).map(|e| e.eval(row)).unwrap_or(Value::Null);
    Some(match name {
        "LIKE" | "NOT_LIKE" | "ILIKE" | "NOT_ILIKE" => {
            let text = match a0() {
                Value::Null => return Some(Value::Null),
                Value::Str(s) => s,
                other => other.to_slt_string(),
            };
            let pattern = match a1() {
                Value::Null => return Some(Value::Null),
                Value::Str(s) => s,
                other => other.to_slt_string(),
            };
            let up = name.to_ascii_uppercase();
            let ci = up == "ILIKE" || up == "NOT_ILIKE";
            let neg = up == "NOT_LIKE" || up == "NOT_ILIKE";
            let matched = if ci {
                like_match(&text.to_lowercase(), &pattern.to_lowercase(), '\\')
            } else {
                like_match(&text, &pattern, '\\')
            };
            Value::Bool(matched != neg)
        }
        _ => return None,
    })
}

/// The JSON family: extract, contains and parse.
fn eval_json_func(name: &str, args: &[Expr], row: &[Value]) -> Option<Value> {
    let a0 = || args.first().map(|e| e.eval(row)).unwrap_or(Value::Null);
    let a1 = || args.get(1).map(|e| e.eval(row)).unwrap_or(Value::Null);
    Some(match name {
        "JSON_EXTRACT"
        | "JSON_EXTRACT_STRING"
        | "JSON_EXTRACT_INT"
        | "JSON_EXTRACT_DOUBLE"
        | "JSON_EXTRACT_FLOAT"
        | "JSON_EXTRACT_BOOL"
        | "JSON_EXTRACT_ISNULL"
        | "JSON_EXISTS_PATH" => {
            // `text_cow` keeps embeddings readable as their `[a,b,c]` text.
            let doc_value = a0();
            let doc = match doc_value.text_cow() {
                Some(s) => s,
                None => return Some(Value::Null),
            };
            let path = match a1() {
                Value::Str(s) => s,
                _ => return Some(Value::Null),
            };
            json::extract_typed(&doc, &path, &name.to_ascii_lowercase())
        }
        "JSON_CONTAINS" => {
            let doc_value = a0();
            let doc = match doc_value.text_cow() {
                Some(s) => s,
                None => return Some(Value::Null),
            };
            if args.len() == 2 {
                return Some(json::contains_value(&doc, &a1()));
            }
            let path = match a1() {
                Value::Str(s) => s,
                _ => return Some(Value::Null),
            };
            let target = args.get(2).map(|e| e.eval(row)).unwrap_or(Value::Null);
            json::contains(&doc, &path, &target)
        }
        "PARSE_JSON" => match a0().text_cow() {
            Some(s) => match json::parse(&s) {
                Some(v) => Value::Str(v.compact()),
                None => Value::Null,
            },
            None => Value::Null,
        },
        _ => return None,
    })
}

/// The date/time family, including both EXTRACT spellings.
fn eval_datetime_func(name: &str, args: &[Expr], row: &[Value]) -> Option<Value> {
    let a0 = || args.first().map(|e| e.eval(row)).unwrap_or(Value::Null);
    let a1 = || args.get(1).map(|e| e.eval(row)).unwrap_or(Value::Null);
    Some(match name {
        "INTERVAL" => match a0() {
            Value::Str(s) => {
                let (n, unit) = s.trim().split_once(' ').unwrap_or((s.trim(), ""));
                match n.parse::<i64>() {
                    Ok(v) => Value::Str(format!("{INTERVAL_TAG}{v} {unit}")),
                    Err(_) => Value::Null,
                }
            }
            _ => Value::Null,
        },
        "EXTRACT" => {
            let field = match a0() {
                Value::Str(s) => s.to_ascii_uppercase(),
                _ => return Some(Value::Null),
            };
            let src = match a1() {
                Value::Str(s) => s,
                other => other.to_slt_string(),
            };
            dt_component(&src, &field)
        }
        // The parser rewrites `EXTRACT(<field> FROM x)` to `extract_<field>(x)`.
        n if n.starts_with("EXTRACT_") => {
            let field = &n["EXTRACT_".len()..];
            let src = match a0() {
                Value::Str(s) => s,
                other => other.to_slt_string(),
            };
            dt_component(&src, field)
        }
        "YEAR" | "MONTH" | "DAY" | "HOUR" | "MINUTE" | "SECOND" | "QUARTER" | "ERA" | "CENTURY"
        | "EPOCH" | "WEEKOFYEAR" | "WEEK" | "DAYOFMONTH" | "DAYOFYEAR" | "WEEKDAY"
        | "DAYOFWEEK" => {
            let s = match a0() {
                Value::Str(s) => s,
                _ => return Some(Value::Null),
            };
            dt_component(&s, &name.to_ascii_uppercase())
        }
        "DATEPART" | "DATE_PART" => {
            let field = match a0() {
                Value::Str(s) => s,
                _ => return Some(Value::Null),
            };
            let val = match a1() {
                Value::Str(s) => s,
                _ => return Some(Value::Null),
            };
            dt_component(&val, &field.to_ascii_uppercase())
        }
        // `CurrentDate`/`CurrentTime`/`CurrentTimestamp`: the wall clock shifted
        // by `[general] time_zone_bias` (`config->hour_offset_` in C++).
        "CURRENT_DATE" => Value::Str(common::datetime::local_now_text().0),
        "CURRENT_TIME" => Value::Str(common::datetime::local_now_text().1),
        "CURRENT_TIMESTAMP" => Value::Str(common::datetime::local_now_text().2),
        _ => return None,
    })
}

/// Type-inspection predicates and CAST.
fn eval_predicate_func(name: &str, args: &[Expr], row: &[Value]) -> Option<Value> {
    let a0 = || args.first().map(|e| e.eval(row)).unwrap_or(Value::Null);
    let a1 = || args.get(1).map(|e| e.eval(row)).unwrap_or(Value::Null);
    Some(match name {
        "ISNAN" => Value::Bool(matches!(a0(), Value::Float(f) if f.is_nan())),
        "ISINF" => Value::Bool(matches!(a0(), Value::Float(f) if f.is_infinite())),
        // An integer is finite by construction. The `Value::Int` arm has to be
        // outside the `matches!` guard: a guard only runs after the pattern
        // matched, so `matches!(x, Value::Float(f) if … || matches!(x, Value::Int(_)))`
        // can never see an `Int` and answered `false` for every integer.
        "ISFINITE" => Value::Bool(match a0() {
            Value::Float(f) => f.is_finite(),
            Value::Int(_) => true,
            _ => false,
        }),
        "IS_NULL" => Value::Bool(matches!(a0(), Value::Null)),
        "IS_NOT_NULL" => Value::Bool(!matches!(a0(), Value::Null)),
        "CAST" => {
            let ty = match a1() {
                Value::Str(s) => s.to_ascii_uppercase(),
                _ => return Some(Value::Null),
            };
            cast_value(&a0(), &ty)
        }
        // `registry::func` rejects every other name, so this arm is unreachable for
        // calls built through it; a hand-built expression still yields NULL rather
        // than panicking.
        _ => return None,
    })
}

/// Computes an aggregate over `rows`. Empty `cols` means `COUNT(*)`.
/// `distinct` deduplicates the gathered value tuples first.
/// NULLs are ignored for `SUM/AVG/MIN/MAX` and for `COUNT(col)`.
pub fn aggregate(func: AggFunc, cols: &[usize], distinct: bool, rows: &[Vec<Value>]) -> Value {
    if func == AggFunc::Count && cols.is_empty() {
        return Value::Int(rows.len() as i64);
    }
    if cols.is_empty() {
        return Value::Int(0);
    }
    let mut tuples: Vec<Vec<Value>> = Vec::new();
    for r in rows {
        let mut t = Vec::with_capacity(cols.len());
        let mut ok = true;
        for &c in cols {
            match r.get(c) {
                Some(v) => t.push(v.clone()),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            tuples.push(t);
        }
    }
    if distinct {
        // Values may hold floats (not `Hash`), so dedupe on their text form.
        let mut seen = std::collections::HashSet::new();
        tuples.retain(|t| {
            let key: Vec<String> = t.iter().map(|v| v.to_slt_string()).collect();
            seen.insert(key)
        });
    }
    let vals: Vec<&Value> = if cols.len() == 1 {
        tuples
            .iter()
            .map(|t| &t[0])
            .filter(|v| **v != Value::Null)
            .collect()
    } else {
        tuples.iter().map(|t| &t[0]).collect()
    };

    match func {
        AggFunc::Count => {
            // COUNT(col) ignores NULLs; COUNT(DISTINCT a, b) counts tuples.
            let n = if cols.len() == 1 {
                vals.len()
            } else {
                tuples.len()
            };
            Value::Int(n as i64)
        }
        AggFunc::Sum | AggFunc::Avg => {
            let mut sum = 0f64;
            let mut all_int = true;
            for v in &vals {
                match v {
                    Value::Int(i) => sum += *i as f64,
                    Value::Float(f) => {
                        sum += *f;
                        all_int = false;
                    }
                    _ => {}
                }
            }
            if vals.is_empty() {
                // SUM/AVG over no non-NULL values is NULL, not zero.
                return Value::Null;
            }
            match func {
                AggFunc::Sum if all_int => Value::Int(sum as i64),
                _ => Value::Float(
                    sum / if func == AggFunc::Avg {
                        vals.len() as f64
                    } else {
                        1.0
                    },
                ),
            }
        }
        AggFunc::Min | AggFunc::Max | AggFunc::First | AggFunc::Last => {
            if matches!(func, AggFunc::First) {
                return vals.first().map(|v| (*v).clone()).unwrap_or(Value::Null);
            }
            if matches!(func, AggFunc::Last) {
                return vals.last().map(|v| (*v).clone()).unwrap_or(Value::Null);
            }
            let mut best: Option<&Value> = None;
            for v in vals {
                best = Some(match best {
                    None => v,
                    Some(b) => match v.partial_cmp_value(b) {
                        Some(std::cmp::Ordering::Less) if func == AggFunc::Min => v,
                        Some(std::cmp::Ordering::Greater) if func == AggFunc::Max => v,
                        _ => b,
                    },
                });
            }
            best.cloned().unwrap_or(Value::Null)
        }
    }
}

#[cfg(test)]
mod tests {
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
}
