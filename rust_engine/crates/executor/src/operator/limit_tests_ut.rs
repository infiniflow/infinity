use super::*;
use expression::Value;

fn rows(range: std::ops::Range<i64>) -> Vec<Vec<Value>> {
    range.map(|i| vec![Value::Int(i)]).collect()
}

async fn run(limit: Limit, input: Vec<Vec<Value>>, batch: usize) -> (Vec<Vec<Value>>, usize) {
    let total = input.len();
    let operators: Vec<Box<dyn PhysicalOperator>> = vec![Box::new(limit)];
    let mut ctx = OperatorContext {
        block_capacity: batch,
    };
    let mut states = OperatorStates::new(&operators);
    let mut source = super::super::RowsSource::new(input, 1, batch);
    let mut operators = operators;
    { super::super::run_fragment(&mut operators, &mut ctx, &mut states, &mut source) }
        .await
        .unwrap();
    let pulled = total - source.remaining();
    let out = std::mem::take(&mut states.state_mut(0).data_blocks)
        .into_iter()
        .flat_map(DataChunk::into_rows)
        .collect();
    (out, pulled)
}

#[tokio::test]
async fn limit_stops_pulling_the_source_once_it_is_done() {
    let (out, pulled) = run(Limit::new(0, 10), rows(0..100), 8).await;
    assert_eq!(out, rows(0..10));
    // Two batches of 8 rows answer LIMIT 10; the remaining 84 rows are
    // never converted into chunks.
    assert_eq!(pulled, 16);
}

#[tokio::test]
async fn offset_skips_whole_blocks_and_then_limits() {
    let (out, _) = run(Limit::new(10, 5), rows(0..100), 8).await;
    assert_eq!(out, rows(10..15));
}

#[tokio::test]
async fn offset_only_keeps_the_tail() {
    let (out, _) = run(Limit::new(95, u64::MAX), rows(0..100), 8).await;
    assert_eq!(out, rows(95..100));
}

#[tokio::test]
async fn a_limit_past_the_end_emits_everything() {
    let (out, pulled) = run(Limit::new(0, 1000), rows(0..13), 8).await;
    assert_eq!(out, rows(0..13));
    assert_eq!(pulled, 13);
}

#[tokio::test]
async fn counting_hits_does_not_stop_early() {
    // OFFSET 10 skips the entire first batch, which must still count.
    for (offset, limit, expected) in [(0, 10, 0..10), (10, 5, 10..15)] {
        let mut operators: Vec<Box<dyn PhysicalOperator>> =
            vec![Box::new(Limit::counting_hits(offset, limit))];
        let mut ctx = OperatorContext { block_capacity: 8 };
        let mut states = OperatorStates::new(&operators);
        let mut source = super::super::RowsSource::new(rows(0..100), 1, 8);
        { super::super::run_fragment(&mut operators, &mut ctx, &mut states, &mut source) }
            .await
            .unwrap();
        let out: Vec<Vec<Value>> = std::mem::take(&mut states.state_mut(0).data_blocks)
            .into_iter()
            .flat_map(DataChunk::into_rows)
            .collect();
        assert_eq!(out, rows(expected));
        assert_eq!(source.remaining(), 0);
        assert!(states.state(0).total_hits_count_flag);
        assert_eq!(states.state(0).total_hits_count, 100);
    }
}

#[test]
fn the_counter_budgets_shrink_block_by_block() {
    let mut counter = UnSyncCounter::new(10, 5);
    assert_eq!(counter.offset(4), 4);
    assert_eq!(counter.offset(4), 4);
    assert_eq!(counter.offset(4), 2);
    assert_eq!(counter.limit(3), 3);
    assert_eq!(counter.limit(3), 2);
    assert!(counter.is_limit_over());
}
