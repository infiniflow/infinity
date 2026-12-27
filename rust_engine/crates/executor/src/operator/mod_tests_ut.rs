use super::*;

/// An operator that forwards its input unchanged and completes with it;
/// used to exercise the driver.
struct Forward {
    kind: PhysicalOperatorType,
}

impl PhysicalOperator for Forward {
    fn operator_type(&self) -> PhysicalOperatorType {
        self.kind
    }

    fn output_names(&self) -> Vec<String> {
        Vec::new()
    }

    fn execute(
        &self,
        _ctx: &mut OperatorContext,
        states: &mut OperatorStates,
        id: usize,
    ) -> Result<bool> {
        let blocks = states.take_prev(id);
        let complete = states.prev_complete(id);
        let state = states.state_mut(id);
        state.data_blocks.extend(blocks);
        if complete {
            state.set_complete();
        }
        Ok(true)
    }
}

fn rows(n: usize) -> Vec<Vec<Value>> {
    (0..n).map(|i| vec![Value::Int(i as i64)]).collect()
}

async fn run(operators: Vec<Box<dyn PhysicalOperator>>, rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    let mut ctx = OperatorContext { block_capacity: 4 };
    let mut states = OperatorStates::new(&operators);
    let mut source = RowsSource::new(rows, 1, 4);
    let mut operators = operators;
    { run_fragment(&mut operators, &mut ctx, &mut states, &mut source) }
        .await
        .unwrap();
    let head = states.len() - 1;
    // Nothing consumes the head's output, so it is still in its own state.
    std::mem::take(&mut states.state_mut(head).data_blocks)
        .into_iter()
        .flat_map(DataChunk::into_rows)
        .collect()
}

/// `PhysicalOperator::TaskletCount` per operator, resolved over the chain:
/// the row-wise operators pass the scan's block count through, a blocking
/// one drops to a single tasklet.
#[test]
fn tasklet_count_follows_the_operator_rules() {
    use super::aggregate::Aggregate;
    use super::filter::Filter;
    use super::limit::Limit;
    use super::project::Projection;
    use super::sort::Sort;

    let row_wise: Vec<Box<dyn PhysicalOperator>> = vec![
        Box::new(Filter::new(expression::Expr::Literal(Value::Bool(true)))),
        Box::new(Projection::new(Vec::new(), Vec::new())),
        Box::new(Limit::new(0, 5)),
        Box::new(Sort::new(Vec::new())),
    ];
    assert_eq!(tasklet_count(&row_wise, 12), 12);
    let aggregate: Vec<Box<dyn PhysicalOperator>> =
        vec![Box::new(Aggregate::new(Vec::new(), Vec::new(), Vec::new()))];
    assert_eq!(tasklet_count(&aggregate, 12), 1);
}

/// Tasklets read disjoint contiguous ranges and their output is joined in
/// tasklet order, so the rows come back exactly as the serial run returns
/// them.
#[tokio::test]
async fn tasklets_join_their_output_in_tasklet_order() {
    use super::filter::Filter;
    use super::project::Projection;

    let operators: Vec<Box<dyn PhysicalOperator>> = vec![
        Box::new(Filter::new(expression::Expr::Cmp(
            Box::new(expression::Expr::Column(0)),
            parser::CmpOp::Gt,
            Box::new(expression::Expr::Literal(Value::Int(10))),
        ))),
        Box::new(Projection::new(
            vec![expression::Expr::Column(0)],
            vec!["a".into()],
        )),
    ];
    let input = rows(41);
    let mut serial_source = RowsSource::new(input.clone(), 1, 4);
    let chains: Vec<Box<dyn PhysicalOperator>> =
        operators.iter().map(|op| op.fork().unwrap()).collect();
    let expected = { run_serial(chains, Vec::new(), &mut serial_source) }
        .await
        .unwrap()
        .1;
    assert_eq!(expected.len(), 30);
    // Tasklet counts that divide the rows evenly and ones that do not, down
    // to one row per tasklet.
    for tasks in [2, 3, 5, 41] {
        // A fresh chain per iteration: `run_tasklets` takes ownership of it
        // (the tasklets need `'static` copies), and an operator cannot be
        // cloned - `fork` is how the fragment itself makes the copies.
        let chains: Vec<Box<dyn PhysicalOperator>> =
            operators.iter().map(|op| op.fork().unwrap()).collect();
        let (_, out, _) =
            { run_tasklets(chains, Vec::new(), Vec::new(), input.clone(), 1, 1, tasks) }
                .await
                .unwrap();
        assert_eq!(out, expected, "tasks = {tasks}");
    }
}

/// The merge task pulls through the exchange queue, tasklet by tasklet, and
/// stops the tasklets once it has what it needs: a `LIMIT` above the split
/// returns at once instead of waiting for every tasklet to finish.
#[tokio::test]
async fn the_merge_task_reads_the_tasklets_through_the_exchange_queue() {
    use super::filter::Filter;
    use super::limit::Limit;
    use super::project::Projection;

    let operators: Vec<Box<dyn PhysicalOperator>> = vec![
        Box::new(Filter::new(expression::Expr::Cmp(
            Box::new(expression::Expr::Column(0)),
            parser::CmpOp::Gt,
            Box::new(expression::Expr::Literal(Value::Int(100))),
        ))),
        Box::new(Projection::new(
            vec![expression::Expr::Column(0)],
            vec!["a".into()],
        )),
    ];
    let merge: Vec<Box<dyn PhysicalOperator>> = vec![Box::new(Limit::new(0, 10))];
    let (_, out, _) = { run_tasklets(operators, merge, vec!["a".into()], rows(20_000), 1, 1, 4) }
        .await
        .unwrap();
    assert_eq!(out.len(), 10);
    assert_eq!(out[0], vec![Value::Int(101)]);
    assert_eq!(out[9], vec![Value::Int(110)]);
}

/// A tasklet's failure travels through the exchange instead of ending the
/// statement with a short result.
#[tokio::test]
async fn a_tasklet_error_fails_the_statement() {
    /// Forwarding operator that fails on its first pass.
    struct Boom;

    impl PhysicalOperator for Boom {
        fn operator_type(&self) -> PhysicalOperatorType {
            PhysicalOperatorType::Filter
        }

        fn output_names(&self) -> Vec<String> {
            Vec::new()
        }

        fn fork(&self) -> Option<Box<dyn PhysicalOperator>> {
            Some(Box::new(Boom))
        }

        fn execute(
            &self,
            _ctx: &mut OperatorContext,
            _states: &mut OperatorStates,
            _id: usize,
        ) -> Result<bool> {
            Err(Error::Invalid("boom".into()))
        }
    }

    let operators: Vec<Box<dyn PhysicalOperator>> = vec![Box::new(Boom)];
    let result = { run_tasklets(operators, Vec::new(), Vec::new(), rows(8), 1, 1, 2) }.await;
    assert!(result.is_err(), "{result:?}");
}

/// The entry point takes the same split: a row-wise chain over more than one
/// block runs in tasklets, and a LIMIT above it still sees the rows in
/// order.
#[tokio::test]
async fn run_operators_splits_a_row_wise_chain_and_limits_after_the_merge() {
    use super::filter::Filter;
    use super::limit::Limit;
    use super::project::Projection;

    let chain = || -> Vec<Box<dyn PhysicalOperator>> {
        vec![
            Box::new(Filter::new(expression::Expr::Cmp(
                Box::new(expression::Expr::Column(0)),
                parser::CmpOp::Gt,
                Box::new(expression::Expr::Literal(Value::Int(100))),
            ))),
            Box::new(Projection::new(
                vec![expression::Expr::Column(0)],
                vec!["a".into()],
            )),
        ]
    };
    // 20_000 rows is more than two blocks, so a two-cpu machine already
    // runs two tasklets.
    let input = rows(20_000);
    let mut source = RowsSource::new(input.clone(), 1, crate::chunk::DEFAULT_VECTOR_SIZE);
    let (names, out, _total) = { run_operators(chain(), vec!["a".into()], &mut source) }
        .await
        .unwrap();
    assert_eq!(names, vec!["a".to_string()]);
    assert_eq!(out.len(), 20_000 - 101);
    assert_eq!(out[0], vec![Value::Int(101)]);
    assert_eq!(out[out.len() - 1], vec![Value::Int(19_999)]);

    // LIMIT is the merge point: the filter runs in tasklets, the limit takes
    // the first rows of their concatenation.
    let mut operators = chain();
    operators.push(Box::new(Limit::new(0, 10)));
    let mut source = RowsSource::new(input, 1, crate::chunk::DEFAULT_VECTOR_SIZE);
    let (_, out, _total) = { run_operators(operators, vec!["a".into()], &mut source) }
        .await
        .unwrap();
    assert_eq!(out.len(), 10);
    assert_eq!(out[0], vec![Value::Int(101)]);
    assert_eq!(out[9], vec![Value::Int(110)]);
}

#[tokio::test]
async fn a_chain_forwards_every_row_in_chunks() {
    let operators: Vec<Box<dyn PhysicalOperator>> = vec![
        Box::new(Forward {
            kind: PhysicalOperatorType::Filter,
        }),
        Box::new(Forward {
            kind: PhysicalOperatorType::Projection,
        }),
    ];
    let out = run(operators, rows(10)).await;
    assert_eq!(out, rows(10));
}

#[tokio::test]
async fn take_prev_clears_the_predecessor() {
    let operators: Vec<Box<dyn PhysicalOperator>> = vec![Box::new(Forward {
        kind: PhysicalOperatorType::Filter,
    })];
    let mut states = OperatorStates::new(&operators);
    states.source.data_blocks = crate::chunk::DataChunk::from_rows(1, rows(3)).unwrap();
    let taken = states.take_prev(0);
    assert_eq!(taken.len(), 1);
    assert!(states.source.data_blocks.is_empty());
}

/// LIMIT 10 over 100k rows must not evaluate the projection 100k times:
/// the reference stops as soon as the limit budget is spent
/// (`physical_limit_impl.cpp:209`).
#[tokio::test]
async fn a_limit_stops_the_projection_after_one_chunk() {
    use super::limit::Limit;
    use super::project::Projection;

    let total = 100_000;
    let rows: Vec<Vec<Value>> = (0..total).map(|i| vec![Value::Int(i as i64)]).collect();
    // The optimizer pushes a LIMIT below the projection (`SELECT a + 1 FROM
    // t LIMIT 10`), so this is the chain a real query runs.
    let operators: Vec<Box<dyn PhysicalOperator>> = vec![
        Box::new(Limit::new(0, 10)),
        Box::new(Projection::new(
            vec![expression::Expr::Binary(
                Box::new(expression::Expr::Column(0)),
                parser::BinOp::Add,
                Box::new(expression::Expr::Literal(Value::Int(1))),
            )],
            vec!["a".into()],
        )),
    ];
    let mut ctx = OperatorContext::default();
    let mut states = OperatorStates::new(&operators);
    let mut source = RowsSource::new(rows, 1, crate::chunk::DEFAULT_VECTOR_SIZE);
    let mut operators = operators;
    { run_fragment(&mut operators, &mut ctx, &mut states, &mut source) }
        .await
        .unwrap();

    let head = operators.len() - 1;
    let out: Vec<Vec<Value>> = std::mem::take(&mut states.state_mut(head).data_blocks)
        .into_iter()
        .flat_map(DataChunk::into_rows)
        .collect();
    assert_eq!(out.len(), 10);
    assert_eq!(out[0], vec![Value::Int(1)]);
    assert_eq!(super::project::projected_rows(), 10);
    // Only one chunk was ever converted; the rest of the table is untouched.
    assert_eq!(
        source.remaining(),
        total - crate::chunk::DEFAULT_VECTOR_SIZE
    );
}

#[tokio::test]
async fn an_empty_source_still_runs_one_pass() {
    let operators: Vec<Box<dyn PhysicalOperator>> = vec![Box::new(Forward {
        kind: PhysicalOperatorType::Projection,
    })];
    let out = run(operators, Vec::new()).await;
    assert!(out.is_empty());
}
