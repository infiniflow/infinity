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
        .map(|(pos, _)| sort_key(&Expr::Column(*pos), &batch, &column).expect("a plain column key"))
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
