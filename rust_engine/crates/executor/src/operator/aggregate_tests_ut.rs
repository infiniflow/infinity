use super::*;

#[tokio::test]
async fn repeated_group_keys_are_reserved_before_materialization() {
    let chunk = DataChunk::from_rows(1, vec![vec![Value::Str("x".repeat(4096))]])
        .unwrap()
        .pop()
        .unwrap();
    let aggregate = Aggregate::new(vec![Expr::Column(0); 16], Vec::new(), Vec::new());
    let memory = std::sync::Arc::new(std::sync::Mutex::new(
        materialization::Materialization::new(16 * 1024),
    ));
    let rejected = materialization::scope(memory, async { aggregate.consume(&chunk) }).await;
    assert!(matches!(rejected, Err(common::Error::ResourceLimit(_))));
    assert!(aggregate.table.borrow().keys.is_empty());
    aggregate.consume(&chunk).unwrap();
    assert_eq!(aggregate.table.borrow().keys[0].len(), 16);
}
use crate::operator::{ChunkSource, RowsSource};

fn spec(func: AggFunc, columns: Vec<usize>) -> (AggFunc, Vec<usize>, bool, String) {
    (func, columns, false, func.as_str().to_string())
}

async fn run(
    aggregate: Aggregate,
    rows: Vec<Vec<Value>>,
    width: usize,
    batch: usize,
) -> Vec<Vec<Value>> {
    let mut operators: Vec<Box<dyn PhysicalOperator>> = vec![Box::new(aggregate)];
    for operator in &mut operators {
        operator.init().unwrap();
    }
    let mut ctx = OperatorContext {
        block_capacity: batch,
    };
    let mut states = OperatorStates::new(&operators);
    let mut source = RowsSource::new(rows, width, batch);
    { crate::operator::run_fragment(&mut operators, &mut ctx, &mut states, &mut source) }
        .await
        .unwrap();
    std::mem::take(&mut states.state_mut(0).data_blocks)
        .into_iter()
        .flat_map(DataChunk::into_rows)
        .collect()
}

fn referenced(func: AggFunc, columns: Vec<usize>) -> Aggregate {
    Aggregate::new(
        vec![Expr::Column(0)],
        vec!["g".into()],
        vec![spec(func, columns)],
    )
}

#[tokio::test]
async fn groups_in_first_seen_order_across_chunk_boundaries() {
    // "b" first appears in chunk 0, "a" in chunk 1, "b" again in chunk 2:
    // the output order is b, a and "b" is one group.
    let rows = vec![
        vec![Value::Str("b".into()), Value::Int(1)],
        vec![Value::Str("b".into()), Value::Int(2)],
        vec![Value::Str("a".into()), Value::Int(3)],
        vec![Value::Str("b".into()), Value::Int(4)],
        vec![Value::Str("a".into()), Value::Int(5)],
    ];
    let aggregate = referenced(AggFunc::Sum, vec![1]);
    let out = run(aggregate, rows, 2, 2).await;
    assert_eq!(
        out,
        vec![
            vec![Value::Str("b".into()), Value::Int(7)],
            vec![Value::Str("a".into()), Value::Int(8)],
        ]
    );
}

#[tokio::test]
async fn count_star_counts_rows_and_count_of_a_column_skips_nulls() {
    let rows = vec![
        vec![Value::Str("g".into()), Value::Int(1)],
        vec![Value::Str("g".into()), Value::Null],
        vec![Value::Str("g".into()), Value::Int(3)],
    ];
    let out = run(referenced(AggFunc::Count, vec![]), rows.clone(), 2, 2).await;
    assert_eq!(out, vec![vec![Value::Str("g".into()), Value::Int(3)]]);
    let out = run(referenced(AggFunc::Count, vec![1]), rows, 2, 2).await;
    assert_eq!(out, vec![vec![Value::Str("g".into()), Value::Int(2)]]);
}

#[tokio::test]
async fn a_global_aggregate_over_an_empty_relation_is_one_row() {
    let aggregate = Aggregate::new(
        Vec::new(),
        Vec::new(),
        vec![spec(AggFunc::Count, vec![]), spec(AggFunc::Sum, vec![0])],
    );
    let out = run(aggregate, Vec::new(), 1, 4).await;
    assert_eq!(out, vec![vec![Value::Int(0), Value::Null]]);
}

#[tokio::test]
async fn a_global_aggregate_folds_every_chunk() {
    let aggregate = Aggregate::new(
        Vec::new(),
        Vec::new(),
        vec![spec(AggFunc::Sum, vec![0]), spec(AggFunc::Avg, vec![0])],
    );
    let rows: Vec<Vec<Value>> = (1..=6).map(|i| vec![Value::Int(i)]).collect();
    let out = run(aggregate, rows, 1, 2).await;
    assert_eq!(out, vec![vec![Value::Int(21), Value::Float(3.5)]]);
}

#[tokio::test]
async fn sum_of_floats_stays_a_float_and_avg_divides_by_the_value_count() {
    let rows = vec![
        vec![Value::Str("g".into()), Value::Float(1.5)],
        vec![Value::Str("g".into()), Value::Int(2)],
    ];
    let out = run(referenced(AggFunc::Sum, vec![1]), rows.clone(), 2, 4).await;
    assert_eq!(out, vec![vec![Value::Str("g".into()), Value::Float(3.5)]]);
    let out = run(referenced(AggFunc::Avg, vec![1]), rows, 2, 4).await;
    assert_eq!(out, vec![vec![Value::Str("g".into()), Value::Float(1.75)]]);
}

#[tokio::test]
async fn min_and_max_keep_the_first_winner() {
    let rows = vec![
        vec![Value::Str("g".into()), Value::Int(5)],
        vec![Value::Str("g".into()), Value::Int(1)],
        vec![Value::Str("g".into()), Value::Int(9)],
    ];
    let out = run(referenced(AggFunc::Min, vec![1]), rows.clone(), 2, 2).await;
    assert_eq!(out, vec![vec![Value::Str("g".into()), Value::Int(1)]]);
    let out = run(referenced(AggFunc::Max, vec![1]), rows, 2, 2).await;
    assert_eq!(out, vec![vec![Value::Str("g".into()), Value::Int(9)]]);
}

#[tokio::test]
async fn first_and_last_follow_the_input_order() {
    let rows = vec![
        vec![Value::Str("g".into()), Value::Int(7)],
        vec![Value::Str("g".into()), Value::Int(8)],
    ];
    let out = run(referenced(AggFunc::First, vec![1]), rows.clone(), 2, 1).await;
    assert_eq!(out, vec![vec![Value::Str("g".into()), Value::Int(7)]]);
    let out = run(referenced(AggFunc::Last, vec![1]), rows, 2, 1).await;
    assert_eq!(out, vec![vec![Value::Str("g".into()), Value::Int(8)]]);
}

#[tokio::test]
async fn distinct_dedupes_on_the_rendered_tuple() {
    let rows = vec![
        vec![Value::Str("g".into()), Value::Int(1)],
        vec![Value::Str("g".into()), Value::Int(1)],
        vec![Value::Str("g".into()), Value::Int(2)],
    ];
    let aggregate = Aggregate::new(
        vec![Expr::Column(0)],
        vec!["g".into()],
        vec![(AggFunc::Count, vec![1], true, "c".into())],
    );
    let out = run(aggregate, rows, 2, 2).await;
    assert_eq!(out, vec![vec![Value::Str("g".into()), Value::Int(2)]]);
}

#[tokio::test]
async fn the_accumulator_matches_the_reference_aggregate() {
    // Same rows, same answer as `expression::aggregate`, which is
    // what the stage pipeline used.
    let rows: Vec<Vec<Value>> = vec![
        vec![Value::Str("g".into()), Value::Int(3)],
        vec![Value::Str("g".into()), Value::Null],
        vec![Value::Str("g".into()), Value::Int(-4)],
        vec![Value::Str("g".into()), Value::Float(1.5)],
    ];
    for func in [
        AggFunc::Count,
        AggFunc::Sum,
        AggFunc::Avg,
        AggFunc::Min,
        AggFunc::Max,
        AggFunc::First,
        AggFunc::Last,
    ] {
        for distinct in [false, true] {
            for columns in [vec![1usize], vec![1, 0]] {
                let reference = expression::aggregate(func, &columns, distinct, &rows);
                let aggregate = Aggregate::new(
                    vec![Expr::Column(0)],
                    vec!["g".into()],
                    vec![(func, columns.clone(), distinct, "a".into())],
                );
                let out = run(aggregate, rows.clone(), 2, 3).await;
                assert_eq!(
                    out,
                    vec![vec![Value::Str("g".into()), reference.clone()]],
                    "{func:?} distinct={distinct} columns={columns:?}"
                );
            }
        }
    }
}

/// The reason this operator exists: a GROUP BY over 100k rows must hold one
/// entry per group, not one cloned row per input row.
#[tokio::test]
async fn a_group_by_holds_one_entry_per_group_not_per_row() {
    let total = 100_000usize;
    let groups = 1_000usize;
    let mut aggregate = Aggregate::new(
        vec![Expr::Column(0)],
        vec!["g".into()],
        vec![spec(AggFunc::Sum, vec![1])],
    );
    aggregate.init().unwrap();
    let rows: Vec<Vec<Value>> = (0..total)
        .map(|i| vec![Value::Int((i % groups) as i64), Value::Int(1)])
        .collect();

    let operators: Vec<Box<dyn PhysicalOperator>> = vec![Box::new(aggregate)];
    let mut ctx = OperatorContext::default();
    let mut states = OperatorStates::new(&operators);
    let mut source = RowsSource::new(rows, 2, crate::chunk::DEFAULT_VECTOR_SIZE);
    while !states.is_complete() {
        { source.next(&mut states.source) }.await.unwrap();
        crate::operator::execute_task(&operators, &mut ctx, &mut states).unwrap();
        // The operator keeps only its group table; every consumed chunk is
        // dropped before the next pass.
        assert!(states.source.data_blocks.is_empty());
    }
    let out: Vec<Vec<Value>> = std::mem::take(&mut states.state_mut(0).data_blocks)
        .into_iter()
        .flat_map(DataChunk::into_rows)
        .collect();
    assert_eq!(out.len(), groups);
    assert!(out.iter().all(|row| row[1] == Value::Int(100)));
}

/// The group table never grows past the number of distinct keys, however
/// many rows arrive.
#[test]
fn the_group_table_size_is_bounded_by_the_group_count() {
    let rows: Vec<Vec<Value>> = (0..30_000)
        .map(|i| vec![Value::Int((i % 7) as i64), Value::Int(1)])
        .collect();
    let chunks = DataChunk::from_rows(2, rows).unwrap();
    let mut operator = Aggregate::new(
        vec![Expr::Column(0)],
        vec!["g".into()],
        vec![spec(AggFunc::Sum, vec![1])],
    );
    operator.init().unwrap();
    for chunk in chunks {
        operator.consume(&chunk).unwrap();
        assert!(operator.table.borrow().keys.len() <= 7);
        assert!(operator.table.borrow().slots.len() <= 7);
    }
    assert_eq!(operator.table.borrow().keys.len(), 7);
}

#[tokio::test]
async fn groups_split_across_chunks_do_not_duplicate() {
    // Two groups alternating over three chunks.
    let rows: Vec<Vec<Value>> = (0..9)
        .map(|i| {
            vec![
                Value::Str(if i % 2 == 0 { "even" } else { "odd" }.into()),
                Value::Int(1),
            ]
        })
        .collect();
    let out = run(referenced(AggFunc::Sum, vec![1]), rows, 2, 2).await;
    assert_eq!(
        out,
        vec![
            vec![Value::Str("even".into()), Value::Int(5)],
            vec![Value::Str("odd".into()), Value::Int(4)],
        ]
    );
}

/// The key carries a type tag, so values that render the same text are
/// still different keys.
///
/// `to_slt_string` renders `Int(1)`, `Float(1.0)` and `Str("1")` alike, and
/// NULL as `null`; a key built from the text alone merged all of them, which
/// is what `SELECT DISTINCT` used to do.
#[test]
fn the_key_tags_each_cell_with_its_type() {
    assert_ne!(
        group_key(&[Value::Int(1)]),
        group_key(&[Value::Str("1".into())]),
        "an integer and its text form are different values"
    );
    assert_ne!(
        group_key(&[Value::Float(1.0)]),
        group_key(&[Value::Int(1)]),
        "a float and an integer are different values"
    );
    assert_ne!(
        group_key(&[Value::Null]),
        group_key(&[Value::Str("null".into())]),
        "NULL and the text `null` are different values"
    );
    // Equal values of the same type still collide, or DISTINCT could not
    // deduplicate at all.
    assert_eq!(group_key(&[Value::Int(7)]), group_key(&[Value::Int(7)]));
    assert_eq!(group_key(&[Value::Null]), group_key(&[Value::Null]));
}
