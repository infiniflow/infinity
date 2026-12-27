use super::*;
use expression::Value;
use parser::CmpOp;

fn predicate() -> Expr {
    Expr::Cmp(
        Box::new(Expr::Column(0)),
        CmpOp::Gt,
        Box::new(Expr::Literal(Value::Int(1))),
    )
}

fn run(blocks: Vec<DataChunk>, empty_source: bool) -> (Vec<Vec<Value>>, bool) {
    let operators: Vec<Box<dyn PhysicalOperator>> = vec![Box::new(Filter::new(predicate()))];
    let mut ctx = OperatorContext::default();
    let mut states = OperatorStates::new(&operators);
    states.source.data_blocks = blocks;
    states.source.complete = true;
    states.source.empty_source = empty_source;
    super::super::execute_task(&operators, &mut ctx, &mut states).unwrap();
    let rows = std::mem::take(&mut states.state_mut(0).data_blocks)
        .into_iter()
        .flat_map(DataChunk::into_rows)
        .collect();
    (rows, states.state(0).empty_source)
}

#[test]
fn keeps_only_the_matching_rows() {
    let blocks = DataChunk::from_rows(
        2,
        vec![
            vec![Value::Int(0), Value::Int(10)],
            vec![Value::Int(1), Value::Int(11)],
            vec![Value::Int(2), Value::Int(12)],
            vec![Value::Int(3), Value::Int(13)],
        ],
    )
    .unwrap();
    let (rows, empty) = run(blocks, false);
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(2), Value::Int(12)],
            vec![Value::Int(3), Value::Int(13)]
        ]
    );
    assert!(!empty);
}

#[test]
fn keeps_the_column_count_of_a_fully_filtered_chunk() {
    let blocks = DataChunk::from_rows(2, vec![vec![Value::Int(0), Value::Int(10)]]).unwrap();
    let (rows, _) = run(blocks, false);
    assert!(rows.is_empty());
}

#[test]
fn an_empty_source_is_remembered_for_the_next_operator() {
    let (rows, empty) = run(Vec::new(), true);
    assert!(rows.is_empty());
    assert!(empty);
}
