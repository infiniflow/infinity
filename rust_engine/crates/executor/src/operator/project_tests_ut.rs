use super::*;

fn expr_column(i: usize) -> Expr {
    Expr::Column(i)
}

fn run(
    projection: Projection,
    blocks: Vec<DataChunk>,
    empty_source: bool,
) -> (Vec<Vec<Value>>, bool) {
    let operators: Vec<Box<dyn PhysicalOperator>> = vec![Box::new(projection)];
    let mut ctx = OperatorContext::default();
    let mut states = OperatorStates::new(&operators);
    states.source.data_blocks = blocks;
    states.source.complete = true;
    states.source.empty_source = empty_source;
    let mut progressed = true;
    while !states.is_complete() && progressed {
        progressed = super::super::execute_task(&operators, &mut ctx, &mut states).unwrap();
    }
    let rows = std::mem::take(&mut states.state_mut(0).data_blocks)
        .into_iter()
        .flat_map(DataChunk::into_rows)
        .collect();
    (rows, states.state(0).empty_source)
}

#[test]
fn projects_one_row_per_input_row() {
    let blocks = DataChunk::from_rows(
        2,
        vec![
            vec![Value::Int(1), Value::Int(10)],
            vec![Value::Int(2), Value::Int(20)],
        ],
    )
    .unwrap();
    let projection = Projection::new(
        vec![Expr::Binary(
            Box::new(expr_column(0)),
            parser::BinOp::Add,
            Box::new(expr_column(1)),
        )],
        vec!["sum".into()],
    );
    let (rows, _) = run(projection, blocks, false);
    assert_eq!(rows, vec![vec![Value::Int(11)], vec![Value::Int(22)]]);
}

#[test]
fn an_empty_source_still_publishes_the_column_names() {
    let projection = Projection::new(vec![expr_column(0)], vec!["c1".into()]);
    let (rows, empty) = run(projection, Vec::new(), true);
    assert!(rows.is_empty());
    assert!(empty);
}

#[test]
fn the_identity_projection_hands_the_chunk_on() {
    let blocks = DataChunk::from_rows(2, vec![vec![Value::Int(1), Value::Int(2)]]).unwrap();
    let projection = Projection::new(
        vec![expr_column(0), expr_column(1)],
        vec!["a".into(), "b".into()],
    );
    let (rows, _) = run(projection, blocks, false);
    assert_eq!(rows, vec![vec![Value::Int(1), Value::Int(2)]]);
}
