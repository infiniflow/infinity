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

//! Column-at-a-time `ORDER BY` keys.
//!
//! The row path builds every sort key by refilling a whole row buffer and
//! evaluating the key expression on it - for `ORDER BY c1, c2` that is
//! `2 x rows` full row materialisations, and for a varchar key one `String`
//! clone per row - and then compares `Value`s with `partial_cmp_value`, which
//! re-parses text as a number when it can.
//!
//! A key that is a plain column needs none of that: the decoded buffers already
//! hold comparable values, so [`sort_key`] only *borrows* them and
//! [`SortKey::compare`] compares in the right domain. No key vector, no `Value`,
//! no per-row allocation.
//!
//! The comparisons are the row path's, deliberately: numbers compare as `f64`
//! (so two `i64`s past 2^53 that round to the same float tie, and the stable
//! index tie-break decides - an "exact" `i64` compare would order rows
//! differently from every existing answer), a NULL ties with everything (`None`,
//! which the caller treats as "look at the next key"), and text orders by bytes.
//! `None` from [`sort_key`] means the key is not a plain column (an expression,
//! a literal) and the caller keeps the row path.

use std::cmp::Ordering;

use expression::Expr;

use crate::columnar::{Batch, Bitmap, ColumnData, Utf8Column};

/// One `ORDER BY` key, borrowing the column's buffers: no per-row allocation,
/// no per-row copy, so sorting 8 M rows does not also allocate 8 M keys.
pub(crate) enum SortKey<'a> {
    /// Every `i32` is exact in `f64`, so comparing them as `i32` is the row
    /// path's ordering without widening a copy.
    Int32 {
        values: &'a [i32],
        valid: &'a Bitmap,
    },
    /// `i64` compares as `f64`, which is what `partial_cmp_value` does.
    Int64 {
        values: &'a [i64],
        valid: &'a Bitmap,
    },
    Float64 {
        values: &'a [f64],
        valid: &'a Bitmap,
    },
    Bool {
        values: &'a [bool],
        valid: &'a Bitmap,
    },
    Utf8 {
        text: &'a Utf8Column,
        valid: &'a Bitmap,
    },
    /// Rendered text per row: the row path compares embeddings by
    /// `to_slt_string`, and pre-rendering avoids re-formatting per comparison.
    Embedding {
        rendered: Vec<String>,
        valid: &'a Bitmap,
    },
}

impl SortKey<'_> {
    /// `a` vs `b` at this key.
    ///
    /// NULL orders before every non-NULL, exactly as the row path's
    /// `compare_rows` does (so ASC is NULLS FIRST and the caller's `reverse`
    /// for DESC makes it NULLS LAST). Returning `None` here used to leave NULL
    /// rows in place, which gave the columnar path a different order from the
    /// row path for the same query.
    pub(crate) fn compare(&self, a: usize, b: usize) -> Ordering {
        // A NULL on either side decides the key on its own.
        let na = !self.valid(a);
        let nb = !self.valid(b);
        if na || nb {
            return match (na, nb) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                (false, false) => unreachable!(),
            };
        }
        match self {
            SortKey::Int32 { values, .. } => values[a].cmp(&values[b]),
            SortKey::Int64 { values, .. } => (values[a] as f64)
                .partial_cmp(&(values[b] as f64))
                .unwrap_or(Ordering::Equal),
            // `compare_rows` falls back to the text form when the numeric
            // comparison is unordered (NaN), so the columnar path does too.
            SortKey::Float64 { values, .. } => values[a]
                .partial_cmp(&values[b])
                .unwrap_or_else(|| values[a].to_string().cmp(&values[b].to_string())),
            SortKey::Bool { values, .. } => values[a].cmp(&values[b]),
            SortKey::Utf8 { text, .. } => text.get(a).cmp(text.get(b)),
            SortKey::Embedding { rendered, .. } => rendered[a].cmp(&rendered[b]),
        }
    }

    /// Whether row `i` holds a value (rather than NULL) for this key.
    fn valid(&self, i: usize) -> bool {
        match self {
            SortKey::Int32 { valid, .. }
            | SortKey::Int64 { valid, .. }
            | SortKey::Float64 { valid, .. }
            | SortKey::Bool { valid, .. }
            | SortKey::Utf8 { valid, .. }
            | SortKey::Embedding { valid, .. } => valid.get(i),
        }
    }
}

/// Reads `expr` as a sort key over `batch`, or `None` when it is not a plain
/// column this module knows how to read.
pub(crate) fn sort_key<'a>(
    expr: &Expr,
    batch: &'a Batch,
    column: &dyn Fn(usize) -> Option<usize>,
) -> Option<SortKey<'a>> {
    let Expr::Column(pos) = expr else {
        return None;
    };
    match &batch.data[column(*pos)?] {
        ColumnData::Int32 { values, valid } => Some(SortKey::Int32 { values, valid }),
        ColumnData::Int64 { values, valid } => Some(SortKey::Int64 { values, valid }),
        ColumnData::Float64 { values, valid } => Some(SortKey::Float64 { values, valid }),
        ColumnData::Bool { values, valid } => Some(SortKey::Bool { values, valid }),
        ColumnData::Utf8 { text, valid } => Some(SortKey::Utf8 { text, valid }),
        ColumnData::Embedding {
            dimension,
            element_type,
            data,
            valid,
        } => {
            let width = crate::columnar::embedding_row_width(*dimension, *element_type);
            let rows = valid.len().max(data.len().checked_div(width).unwrap_or(0));
            let mut rendered = Vec::with_capacity(rows);
            for i in 0..rows {
                let at = i.saturating_mul(width);
                if width == 0 || at + width > data.len() {
                    rendered.push(String::new());
                } else {
                    rendered.push(
                        expression::Value::Embedding {
                            dimension: *dimension,
                            element_type: *element_type,
                            bytes: data[at..at + width].to_vec(),
                        }
                        .to_slt_string(),
                    );
                }
            }
            Some(SortKey::Embedding { rendered, valid })
        }
        // No type yet, so no key: the caller's row path decides (it will answer
        // "everything is NULL").
        ColumnData::Empty { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::columnar::Batch;
    use expression::Value;

    /// The row path this module replaces: the engine's own `compare_rows`,
    /// which orders NULL before non-NULL and reverses that for DESC.
    fn row_path_order(rows: &[Vec<Value>], keys: &[(usize, bool)]) -> Vec<usize> {
        let keys: Vec<(Expr, bool)> = keys.iter().map(|(p, a)| (Expr::Column(*p), *a)).collect();
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by(|a, b| {
            let ord = crate::engine::state::compare_rows(&rows[*a], &rows[*b], &keys);
            if ord != Ordering::Equal {
                return ord;
            }
            a.cmp(b)
        });
        order
    }

    fn columnar_order(rows: &[Vec<Value>], keys: &[(usize, bool)]) -> Vec<usize> {
        let batch = Batch::from_rows(rows.to_vec());
        let column = |pos: usize| (pos < batch.data.len()).then_some(pos);
        let sort_keys: Vec<SortKey> = keys
            .iter()
            .map(|(pos, _)| {
                sort_key(&Expr::Column(*pos), &batch, &column).expect("a plain column key")
            })
            .collect();
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by(|a, b| {
            for (k, (_, asc)) in keys.iter().enumerate() {
                let ord = sort_keys[k].compare(*a, *b);
                if ord != Ordering::Equal {
                    return if *asc { ord } else { ord.reverse() };
                }
            }
            a.cmp(b)
        });
        order
    }

    fn rows() -> Vec<Vec<Value>> {
        vec![
            // id, name, score, flag
            vec![
                Value::Int(3),
                Value::Str("b".into()),
                Value::Float(1.5),
                Value::Bool(true),
            ],
            vec![
                Value::Int(1),
                Value::Null,
                Value::Float(f64::NAN),
                Value::Null,
            ],
            vec![
                Value::Int(2),
                Value::Str("a".into()),
                Value::Null,
                Value::Bool(false),
            ],
            // Past 2^53: the row path compares as `f64`, so 2^53 + 1 and 2^53
            // tie there. An "exact" compare here would reorder these two and
            // this table is what keeps the two paths honest.
            vec![
                Value::Int(9_007_199_254_740_993),
                Value::Str("c".into()),
                Value::Float(2.5),
                Value::Bool(true),
            ],
            vec![
                Value::Int(9_007_199_254_740_992),
                Value::Str("a".into()),
                Value::Float(2.5),
                Value::Bool(false),
            ],
        ]
    }

    /// Every key shape, ascending and descending, single and composite, is the
    /// same permutation as the row path - including the NULL ties and the
    /// `f64`-coerced integers past 2^53.
    #[test]
    fn the_columnar_order_matches_the_row_path() {
        let rows = rows();
        for keys in [
            vec![(0usize, true)],
            vec![(0, false)],
            vec![(1, true)],
            vec![(1, false)],
            vec![(2, true)],
            vec![(3, false)],
            vec![(1, true), (0, false)],
            vec![(0, true), (2, false)],
            vec![(3, true), (1, true), (0, false)],
        ] {
            assert_eq!(
                columnar_order(&rows, &keys),
                row_path_order(&rows, &keys),
                "keys {keys:?}"
            );
        }
    }

    /// The trap the `f64` coercion creates, pinned: `2^53 + 1` and `2^53` tie in
    /// the row path, so the stable index order decides. If someone "fixes" the
    /// integer compare, this test says the answers would change.
    #[test]
    fn integers_past_2_53_keep_the_row_paths_tie() {
        let rows = rows();
        let order = columnar_order(&rows, &[(0, true)]);
        // 1, 2, 3, then 2^53+1 and 2^53 tie and keep their row order (3, 4).
        assert_eq!(order, vec![1, 2, 0, 3, 4]);
        let equal = rows[3][0].partial_cmp_value(&rows[4][0]);
        assert_eq!(equal, Some(Ordering::Equal), "the row path ties them");
    }

    /// Embedding keys order like the row path, including NULL placement.
    #[test]
    fn embedding_key_orders_nulls_like_the_row_path() {
        let emb = |v: [f32; 2]| Value::Embedding {
            dimension: 2,
            element_type: 6,
            bytes: v.iter().flat_map(|x| x.to_le_bytes()).collect(),
        };
        let rows = vec![
            vec![Value::Int(1), emb([1.0, 2.0])],
            vec![Value::Int(2), Value::Null],
            vec![Value::Int(3), emb([0.5, 0.5])],
        ];
        for keys in [vec![(1usize, true)], vec![(1, false)]] {
            assert_eq!(
                columnar_order(&rows, &keys),
                row_path_order(&rows, &keys),
                "keys {keys:?}"
            );
        }
        assert_eq!(columnar_order(&rows, &[(1, true)]), vec![1, 2, 0]);
        assert_eq!(columnar_order(&rows, &[(1, false)]), vec![0, 2, 1]);
    }

    /// An expression key is not read here: the caller keeps the row path.
    #[test]
    fn an_expression_key_is_not_read_here() {
        let rows = rows();
        let batch = Batch::from_rows(rows);
        let column = |pos: usize| (pos < batch.data.len()).then_some(pos);
        let expr = Expr::Binary(
            Box::new(Expr::Column(0)),
            parser::BinOp::Add,
            Box::new(Expr::Literal(Value::Int(1))),
        );
        assert!(sort_key(&expr, &batch, &column).is_none());
    }
}
