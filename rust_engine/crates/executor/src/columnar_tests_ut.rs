use super::*;

#[test]
fn bitmap_round_trips_and_survives_retain() {
    let mut bitmap = Bitmap::new();
    for i in 0..70 {
        bitmap.push(i % 3 != 0);
    }
    assert!(bitmap.get(1));
    assert!(!bitmap.get(3));
    assert!(bitmap.get(70), "past the end is valid");
    assert!(!bitmap.all_valid());
    let keep: Vec<bool> = (0..70).map(|i| i % 2 == 0).collect();
    bitmap.retain(&keep);
    assert_eq!(bitmap.len(), 35);
    // The kept cells were the even ones, so bit `k` is the old bit `2k`:
    // `0 % 3 == 0` is absent, `2 % 3` is present.
    assert!(!bitmap.get(0));
    assert!(bitmap.get(1));
    assert!(!bitmap.get(3));
}

#[test]
fn a_text_column_is_one_buffer_plus_offsets() {
    let mut text = Utf8Column::default();
    text.push("ab");
    text.push_owned("cde".into());
    text.push("");
    assert_eq!(text.len(), 3);
    assert_eq!(text.get(0), "ab");
    assert_eq!(text.get(1), "cde");
    assert_eq!(text.get(2), "");
    assert_eq!(text.bytes(), b"abcde");
    assert_eq!(text.ends(), &[2, 5, 5]);
}

#[test]
fn columns_widen_instead_of_truncating() {
    let mut column = ColumnData::empty();
    column.push_value(&Value::Int(1));
    column.push_value(&Value::Null);
    column.push_value(&Value::Float(2.5));
    assert_eq!(column.value_at(0), Value::Float(1.0));
    assert_eq!(column.value_at(1), Value::Null);
    assert_eq!(column.value_at(2), Value::Float(2.5));
    column.push_value(&Value::Str("x".into()));
    assert_eq!(column.value_at(3), Value::Str("x".into()));
    // The earlier cells were floats by then, so they render as floats.
    assert_eq!(column.value_at(0), Value::Str("1.000000".into()));
}

#[test]
fn an_int32_column_widens_to_int64_when_the_value_does_not_fit() {
    let mut column = ColumnData::new("INT");
    column.push_value(&Value::Int(7));
    let big = i64::from(i32::MAX) + 1;
    column.push_value(&Value::Int(big));
    assert_eq!(column.value_at(0), Value::Int(7));
    assert_eq!(column.value_at(1), Value::Int(big));
}

#[test]
fn a_column_born_late_keeps_the_rows_aligned() {
    // A wider row grows the block: the new column has to start with one
    // NULL per row already there, or the cell lands on row 0.
    let mut batch = Batch::empty(1);
    batch.push_row(&[Value::Int(1)]);
    batch.push_row(&[Value::Int(2)]);
    batch.push_row(&[Value::Int(3), Value::Str("c".into())]);
    assert_eq!(batch.row(0).unwrap(), vec![Value::Int(1), Value::Null]);
    assert_eq!(batch.row(1).unwrap(), vec![Value::Int(2), Value::Null]);
    assert_eq!(
        batch.row(2).unwrap(),
        vec![Value::Int(3), Value::Str("c".into())]
    );

    // The same for a wider block appended onto a narrower one.
    let mut wide = Batch::empty(2);
    wide.push_row(&[Value::Int(10), Value::Str("x".into())]);
    let mut narrow = Batch::empty(1);
    narrow.push_row(&[Value::Int(1)]);
    narrow.append(&wide);
    assert_eq!(narrow.row(0).unwrap(), vec![Value::Int(1), Value::Null]);
    assert_eq!(
        narrow.row(1).unwrap(),
        vec![Value::Int(10), Value::Str("x".into())]
    );
}

#[test]
fn an_integer_keeps_its_value_in_a_boolean_column() {
    // `true`/`false` in the buffer, then an integer: the column turns into
    // integers, because `i != 0` would have stored 5 as 1.
    let mut column = ColumnData::new("BOOL");
    column.push_value(&Value::Bool(true));
    column.push_value(&Value::Int(5));
    assert_eq!(column.value_at(0), Value::Int(1));
    assert_eq!(column.value_at(1), Value::Int(5));
}

#[test]
fn a_batch_materialises_the_rows_it_was_built_from() {
    let rows = vec![
        vec![Value::Int(1), Value::Str("a".into())],
        vec![Value::Null, Value::Str("bb".into())],
    ];
    let batch = Batch::from_rows(rows.clone());
    assert_eq!(batch.row_count, 2);
    assert_eq!(batch.rows(), rows);
    assert_eq!(batch, rows);
    assert_eq!(batch.row(2), None);
    assert_eq!(
        batch.text_rows(),
        vec![
            vec!["1".to_string(), "a".to_string()],
            vec!["null".to_string(), "bb".to_string()],
        ]
    );
}

#[test]
fn a_bool_column_keeps_its_values_and_renders_as_text() {
    let rows = vec![vec![
        Value::Bool(false),
        Value::Bool(true),
        Value::Bool(false),
    ]];
    let batch = Batch::from_rows(rows.clone());
    assert!(matches!(batch.data[0], ColumnData::Bool { .. }));
    assert_eq!(batch.rows(), rows);
    assert_eq!(
        batch.text_rows(),
        vec![vec![
            "false".to_string(),
            "true".to_string(),
            "false".to_string()
        ]]
    );
}

#[test]
fn appending_a_batch_keeps_the_types() {
    let mut first = Batch::from_rows(vec![vec![Value::Int(1)]]);
    first.append(&Batch::from_rows(vec![vec![Value::Int(2)]]));
    assert_eq!(first.rows(), vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
    assert!(matches!(first.data[0], ColumnData::Int64 { .. }));
}

#[test]
fn retaining_and_permuting_agree_with_the_rows() {
    let rows = vec![
        vec![Value::Int(1), Value::Str("a".into())],
        vec![Value::Int(2), Value::Str("b".into())],
        vec![Value::Int(3), Value::Str("c".into())],
    ];
    let mut batch = Batch::from_rows(rows.clone());
    batch.retain(&[true, false, true]);
    assert_eq!(batch.rows(), vec![rows[0].clone(), rows[2].clone()]);
    batch.permute(&[1, 0]);
    assert_eq!(batch.rows(), vec![rows[2].clone(), rows[0].clone()]);
}

#[test]
fn embedding_columns_preserve_leading_nulls_and_shape() {
    let mut column = ColumnData::new("EMBEDDING(FLOAT,2)");
    assert!(matches!(column, ColumnData::Embedding { .. }));
    column.push_null();
    let bytes: Vec<u8> = [1.5f32, -2.0]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    column.push_value(&Value::Embedding {
        dimension: 2,
        element_type: 6,
        bytes: bytes.clone(),
    });
    column.push_null();
    assert_eq!(column.len(), 3);
    assert_eq!(column.value_at(0), Value::Null);
    assert_eq!(
        column.value_at(1),
        Value::Embedding {
            dimension: 2,
            element_type: 6,
            bytes,
        }
    );
    assert_eq!(column.value_at(2), Value::Null);

    // A buffer that already holds only NULLs in text shape converts too.
    let mut nulls = ColumnData::empty();
    nulls.push_null();
    let bytes: Vec<u8> = [3.0f32, 4.0].iter().flat_map(|v| v.to_le_bytes()).collect();
    nulls.push_value(&Value::Embedding {
        dimension: 2,
        element_type: 6,
        bytes,
    });
    assert!(matches!(nulls, ColumnData::Embedding { .. }));
    assert_eq!(nulls.len(), 2);
    assert_eq!(nulls.value_at(0), Value::Null);
}

#[test]
fn appending_embedding_columns_with_different_shapes_falls_back_to_text() {
    let mut first = ColumnData::new("EMBEDDING(FLOAT,2)");
    first.push_value(&Value::Embedding {
        dimension: 2,
        element_type: 6,
        bytes: [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect(),
    });
    let mut second = ColumnData::new("EMBEDDING(FLOAT,3)");
    second.push_value(&Value::Embedding {
        dimension: 3,
        element_type: 6,
        bytes: [3.0f32, 4.0, 5.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect(),
    });
    first.append(&second);
    assert!(matches!(first, ColumnData::Utf8 { .. }));
    assert_eq!(first.value_at(0), Value::Str("[1,2]".into()));
    assert_eq!(first.value_at(1), Value::Str("[3,4,5]".into()));
}

#[test]
fn mixed_embedding_and_text_rows_fall_back_to_text() {
    let embedding = Value::Embedding {
        dimension: 2,
        element_type: 6,
        bytes: [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect(),
    };
    let batch = Batch::from_rows(vec![vec![embedding], vec![Value::Str("tail".into())]]);
    assert!(matches!(batch.data[0], ColumnData::Utf8 { .. }));
    assert_eq!(batch.data[0].value_at(0), Value::Str("[1,2]".into()));
    assert_eq!(batch.data[0].value_at(1), Value::Str("tail".into()));
}
