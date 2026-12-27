use super::*;

fn row(i: i64) -> Vec<Value> {
    vec![Value::Int(i), Value::Str(format!("r{i}"))]
}

#[test]
fn splits_8193_rows_at_the_chunk_boundary() {
    let rows: Vec<Vec<Value>> = (0..8193).map(row).collect();
    let chunks = DataChunk::from_rows(2, rows).unwrap();
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].row_count(), DEFAULT_VECTOR_SIZE);
    assert_eq!(chunks[1].row_count(), 1);
    assert_eq!(
        chunks[0].get(8191, 0),
        Some(Value::Int(8191)),
        "the cells are typed in the buffer, not stringified"
    );
    assert_eq!(chunks[1].get(0, 1), Some(Value::Str("r8192".into())));
    assert_eq!(chunks.iter().map(|c| c.row_count()).sum::<usize>(), 8193);
}

#[test]
fn append_with_crosses_the_chunk_boundary() {
    let rows: Vec<Vec<Value>> = (0..8193).map(row).collect();
    let chunks = DataChunk::from_rows(2, rows).unwrap();
    let mut target = DataChunk::new(2);
    // Copy rows 8180..8193, which straddle the two chunks: 8180..8192 come
    // from the first one, the last row from the second.
    target.append_with(&chunks[0], 8180, 13).unwrap();
    assert_eq!(target.row_count(), 12);
    target.append_with(&chunks[1], 0, 13).unwrap();
    assert_eq!(target.row_count(), 13);
    assert_eq!(target.get(11, 0), Some(Value::Int(8191)));
    assert_eq!(target.get(12, 0), Some(Value::Int(8192)));
    // A full chunk refuses the append instead of overflowing.
    let mut full = DataChunk::new(2);
    full.append_with(&chunks[0], 0, 9000).unwrap();
    assert!(full.is_full());
    full.append_with(&chunks[1], 0, 1).unwrap();
    assert_eq!(full.row_count(), DEFAULT_VECTOR_SIZE);
}

#[test]
fn append_with_never_overflows_a_full_chunk() {
    let chunks = DataChunk::from_rows(2, (0..8193).map(row).collect()).unwrap();
    let mut target = DataChunk::new(2);
    target.append_with(&chunks[0], 0, 8180).unwrap();
    assert_eq!(target.row_count(), 8180);
    // 8180 + 13 does not fit into the 8192-row chunk, so only the 12 rows
    // the chunk still has room for are copied.
    target.append_with(&chunks[0], 8180, 13).unwrap();
    assert_eq!(target.row_count(), DEFAULT_VECTOR_SIZE);
    assert!(target.is_full());
    assert_eq!(target.get(8179, 0), Some(Value::Int(8179)));
    assert_eq!(target.get(8180, 0), Some(Value::Int(8180)));
}

#[test]
fn append_with_clamps_to_the_source_remainder() {
    let chunks = DataChunk::from_rows(2, (0..5).map(row).collect()).unwrap();
    let mut target = DataChunk::new(2);
    target.append_with(&chunks[0], 3, 100).unwrap();
    assert_eq!(target.row_count(), 2);
    assert_eq!(
        target.row(0),
        Some(vec![Value::Int(3), Value::Str("r3".into())])
    );
    assert_eq!(target.row(2), None);
}

#[test]
fn push_row_rejects_a_width_mismatch() {
    let mut chunk = DataChunk::new(2);
    assert!(chunk.push_row(&[Value::Int(1), Value::Int(2)]).is_ok());
    assert!(chunk.push_row(&[Value::Int(1)]).is_err());
    assert_eq!(chunk.row_count(), 1);
}

#[test]
fn into_rows_round_trips_from_rows() {
    let rows: Vec<Vec<Value>> = (0..3).map(row).collect();
    let chunks = DataChunk::from_rows(2, rows.clone()).unwrap();
    let back: Vec<Vec<Value>> = chunks.into_iter().flat_map(DataChunk::into_rows).collect();
    assert_eq!(back, rows);
}

#[test]
fn a_chunk_becomes_a_batch_without_touching_the_rows() {
    let rows: Vec<Vec<Value>> = (0..4).map(row).collect();
    let chunk = DataChunk::from_rows(2, rows.clone())
        .unwrap()
        .pop()
        .unwrap();
    let batch = chunk.into_batch(vec!["id".into(), "name".into()]);
    assert_eq!(batch.row_count, 4);
    assert_eq!(batch.rows(), rows);
    assert_eq!(batch.columns, vec!["id".to_string(), "name".to_string()]);
}

#[test]
fn reset_keeps_the_capacity() {
    let mut chunk = DataChunk::new(2);
    for i in 0..10 {
        chunk.push_row(&row(i)).unwrap();
    }
    chunk.reset();
    assert_eq!(chunk.row_count(), 0);
    assert_eq!(chunk.available_capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(chunk.column_count(), 2);
}

#[test]
fn reset_clears_every_column_before_reuse() {
    let mut chunk = DataChunk::new(2);
    chunk.push_row(&row(0)).unwrap();
    chunk.push_row(&row(1)).unwrap();
    chunk.reset();
    chunk
        .push_row(&[Value::Int(9), Value::Str("new".into())])
        .unwrap();
    assert_eq!(chunk.row_count(), 1);
    assert_eq!(
        chunk.row(0),
        Some(vec![Value::Int(9), Value::Str("new".into())]),
        "a reused chunk must not expose the rows it held before"
    );
}

#[test]
fn reset_drops_the_pending_nulls_of_an_untyped_column() {
    let mut chunk = DataChunk::new(1);
    chunk.push_row(&[Value::Null]).unwrap();
    chunk.push_row(&[Value::Null]).unwrap();
    chunk.reset();
    chunk.push_row(&[Value::Str("a".into())]).unwrap();
    assert_eq!(chunk.row_count(), 1);
    assert_eq!(chunk.get(0, 0), Some(Value::Str("a".into())));
}

#[test]
fn a_leading_null_does_not_type_the_column() {
    // Typing from the first row alone read all-NULL as `i64`, and the
    // booleans after it were stored as `1`/`0`.
    let rows = vec![
        vec![Value::Null],
        vec![Value::Bool(true)],
        vec![Value::Bool(false)],
    ];
    let chunk = DataChunk::from_rows(1, rows).unwrap().pop().unwrap();
    assert_eq!(chunk.get(0, 0), Some(Value::Null));
    assert_eq!(chunk.get(1, 0), Some(Value::Bool(true)));
    assert_eq!(chunk.get(2, 0), Some(Value::Bool(false)));
}

#[test]
fn an_empty_input_produces_no_chunk() {
    assert!(DataChunk::from_rows(3, Vec::new()).unwrap().is_empty());
    let empty = DataChunk::new(3);
    assert_eq!(empty.row_count(), 0);
    assert_eq!(empty.column_count(), 3);
    assert_eq!(empty.available_capacity(), DEFAULT_VECTOR_SIZE);
    assert!(!empty.is_full());
}
