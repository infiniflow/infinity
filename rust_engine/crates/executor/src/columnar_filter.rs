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

//! Column-at-a-time evaluation of filter predicates.
//!
//! `Expr::eval` is row-at-a-time: the caller materialises every cell of a row
//! into `Vec<Value>` and walks the tree on it. For a 40 k-row batch that is 40 k
//! row buffers and, for a varchar column, one `String` per cell, before a single
//! row is decided.
//!
//! This module evaluates the same predicate over a whole [`Batch`] and returns
//! one mask. It covers the shapes a `WHERE` actually takes - `col <op> literal`,
//! `col IN (literal, ...)`, `AND`/`OR`/`NOT`, `IS [NOT] NULL`, and a boolean
//! column used as the predicate itself. SELECT scans also support simple literal
//! `LIKE`. Other shapes return `None` so the caller can use the row path.
//!
//! The mask is three-valued (`None` = unknown) so `NOT (c = 1)` keeps a NULL `c`
//! out, exactly as `Expr::eval` does; a plain `Vec<bool>` cannot express that.
//! [`matches`] is the projection onto "the row is kept".

use expression::{Expr, LiteralLike, Value};
use parser::CmpOp;

use crate::columnar::{Batch, ColumnData};

macro_rules! mask_entry {
    ($(#[$meta:meta])* $name:ident, $allow_literal_like:expr) => {
        $(#[$meta])*
        pub(crate) fn $name(
            expr: &Expr,
            batch: &Batch,
            column: &dyn Fn(usize) -> Option<usize>,
        ) -> Option<Vec<Option<bool>>> {
            evaluate_mask(expr, batch, column, $allow_literal_like)
        }
    };
}

mask_entry!(
    /// The mask `expr` produces over `batch`, or `None` when this module does not
    /// evaluate that shape.
    ///
    /// `column` maps a schema position to the index of the batch column carrying it.
    predicate_mask,
    false
);

mask_entry!(
    /// Keep LIKE masks confined to SELECT scans: allowing them in vector search
    /// can replace exact scoring with approximate index search and change top-k.
    select_predicate_mask,
    true
);

fn evaluate_mask(
    expr: &Expr,
    batch: &Batch,
    column: &dyn Fn(usize) -> Option<usize>,
    allow_literal_like: bool,
) -> Option<Vec<Option<bool>>> {
    match expr {
        Expr::Cmp(a, op, b) => cmp_column_mask(a, *op, b, batch, column),
        Expr::Like(value, pattern, escape, negated) if allow_literal_like => {
            literal_like_mask(value, pattern, *escape, *negated, batch, column)
        }
        Expr::Not(a) => Some(not_mask(&evaluate_mask(
            a,
            batch,
            column,
            allow_literal_like,
        )?)),
        Expr::IsNull(a, neg) => is_null_mask(a, *neg, batch, column),
        Expr::In(a, values, negated) => in_list_mask(a, values, *negated, batch, column),
        Expr::And(a, b) => combine_expr_masks(a, b, batch, column, allow_literal_like, and_mask),
        Expr::Or(a, b) => combine_expr_masks(a, b, batch, column, allow_literal_like, or_mask),
        // A bare boolean column: `WHERE flag` (NULL is "not true", not false).
        Expr::Column(pos) => batch.data[column(*pos)?].bool_mask(),
        Expr::Literal(Value::Bool(value)) => Some(vec![Some(*value); batch.row_count]),
        _ => None,
    }
}

type MaskCombine = fn(&[Option<bool>], &[Option<bool>]) -> Vec<Option<bool>>;

fn combine_expr_masks(
    a: &Expr,
    b: &Expr,
    batch: &Batch,
    column: &dyn Fn(usize) -> Option<usize>,
    allow_literal_like: bool,
    combine: MaskCombine,
) -> Option<Vec<Option<bool>>> {
    let left = evaluate_mask(a, batch, column, allow_literal_like)?;
    let right = evaluate_mask(b, batch, column, allow_literal_like)?;
    Some(combine(&left, &right))
}

fn cmp_column_mask(
    a: &Expr,
    op: CmpOp,
    b: &Expr,
    batch: &Batch,
    column: &dyn Fn(usize) -> Option<usize>,
) -> Option<Vec<Option<bool>>> {
    let (pos, op, value) = column_const(a, op, b)?;
    batch.data[column(pos)?].cmp_mask(op, value)
}

fn column_position(a: &Expr, column: &dyn Fn(usize) -> Option<usize>) -> Option<usize> {
    let Expr::Column(pos) = a else {
        return None;
    };
    column(*pos)
}

fn literal_like_mask(
    value: &Expr,
    pattern: &Expr,
    escape: Option<char>,
    negated: bool,
    batch: &Batch,
    column: &dyn Fn(usize) -> Option<usize>,
) -> Option<Vec<Option<bool>>> {
    let Expr::Literal(Value::Str(pattern)) = pattern else {
        return None;
    };
    let literal = LiteralLike::parse(pattern, escape.unwrap_or('\\'))?;
    let ColumnData::Utf8 { text, valid } = &batch.data[column_position(value, column)?] else {
        return None;
    };
    debug_assert_eq!(text.len(), batch.row_count);
    Some(
        (0..text.len())
            .map(|row| {
                valid
                    .get(row)
                    .then(|| literal.matches(text.get(row)) != negated)
            })
            .collect(),
    )
}

fn is_null_mask(
    a: &Expr,
    neg: bool,
    batch: &Batch,
    column: &dyn Fn(usize) -> Option<usize>,
) -> Option<Vec<Option<bool>>> {
    let nulls = batch.data[column_position(a, column)?].null_mask();
    Some(
        nulls
            .into_iter()
            .map(|is_null| Some(is_null != neg))
            .collect(),
    )
}

fn in_list_mask(
    a: &Expr,
    values: &[Expr],
    negated: bool,
    batch: &Batch,
    column: &dyn Fn(usize) -> Option<usize>,
) -> Option<Vec<Option<bool>>> {
    let data = &batch.data[column_position(a, column)?];
    let nulls = data.null_mask();
    let has_null_literal = values
        .iter()
        .any(|v| matches!(v, Expr::Literal(Value::Null)));
    let mut matched = vec![false; batch.row_count];
    let members = match data {
        ColumnData::Utf8 { text, .. } => string_literal_set(values).map(|set| (text, set)),
        _ => None,
    };
    if let Some((text, set)) = members {
        // A document-ID scope carries thousands of members: one lookup per row,
        // not one column comparison per member.
        for (row, hit) in matched.iter_mut().enumerate() {
            *hit = !nulls[row] && set.contains(text.get(row));
        }
    } else {
        for value in values {
            let Expr::Literal(value) = value else {
                return None;
            };
            if matches!(value, Value::Null) {
                continue;
            }
            // A pairing `cmp_mask` does not evaluate (e.g. text vs number)
            // falls back to the row path, which applies the implicit coercion.
            let equal = data.cmp_mask(CmpOp::Eq, value)?;
            for (hit, bit) in matched.iter_mut().zip(equal) {
                *hit |= bit == Some(true);
            }
        }
    }
    // Same three-valued rules as `Expr::eval`: a NULL cell is unknown, a
    // match decides regardless of NULLs in the list, and no match with a
    // NULL in the list is unknown.
    Some(
        (0..batch.row_count)
            .map(|row| {
                if nulls[row] {
                    None
                } else if matched[row] {
                    Some(!negated)
                } else if has_null_literal {
                    None
                } else {
                    Some(negated)
                }
            })
            .collect(),
    )
}

/// Up to this many members, comparing the column with each one costs no more
/// than hashing every row.
const MAX_COMPARED_MEMBERS: usize = 3;

/// The members of an `IN` list made only of string literals and `NULL`s.
/// `None` for a short list or any other shape, which keeps the per-member
/// comparison.
fn string_literal_set(values: &[Expr]) -> Option<std::collections::HashSet<&str>> {
    if values.len() <= MAX_COMPARED_MEMBERS {
        return None;
    }
    let mut set = std::collections::HashSet::with_capacity(values.len());
    for value in values {
        match value {
            Expr::Literal(Value::Str(text)) => {
                set.insert(text.as_str());
            }
            Expr::Literal(Value::Null) => {}
            _ => return None,
        }
    }
    Some(set)
}

/// The rows kept by a three-valued mask: `Some(true)` only.
pub(crate) fn matches(mask: &[Option<bool>]) -> Vec<bool> {
    mask.iter().map(|k| *k == Some(true)).collect()
}

/// `col <op> literal` from `a <op> b`, flipping the operator when the literal is
/// on the left (`1 < c` is `c > 1`).
fn column_const<'a>(a: &'a Expr, op: CmpOp, b: &'a Expr) -> Option<(usize, CmpOp, &'a Value)> {
    match (a, b) {
        (Expr::Column(pos), Expr::Literal(value)) => Some((*pos, op, value)),
        (Expr::Literal(value), Expr::Column(pos)) => Some((*pos, flip(op), value)),
        _ => None,
    }
}

fn flip(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
}

fn combine_mask(
    a: &[Option<bool>],
    b: &[Option<bool>],
    absorbing: bool,
    both: bool,
) -> Vec<Option<bool>> {
    a.iter()
        .zip(b)
        .map(|(x, y)| match (x, y) {
            (Some(v), _) | (_, Some(v)) if *v == absorbing => Some(absorbing),
            (Some(_), Some(_)) => Some(both),
            _ => None,
        })
        .collect()
}

/// `a AND b`: `false` absorbs, `true AND true` is `true`, everything else unknown.
fn and_mask(a: &[Option<bool>], b: &[Option<bool>]) -> Vec<Option<bool>> {
    combine_mask(a, b, false, true)
}

/// `a OR b`: `true` absorbs, `false OR false` is `false`, everything else unknown.
fn or_mask(a: &[Option<bool>], b: &[Option<bool>]) -> Vec<Option<bool>> {
    combine_mask(a, b, true, false)
}

/// `NOT a`: unknown stays unknown.
fn not_mask(a: &[Option<bool>]) -> Vec<Option<bool>> {
    a.iter().map(|x| x.map(|v| !v)).collect()
}

#[cfg(test)]
#[path = "columnar_filter_tests_ut.rs"]
mod tests;
