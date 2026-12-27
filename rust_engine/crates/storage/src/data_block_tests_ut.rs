use super::*;

/// C++ `column_vector_ut.cpp`: append values and NULLs, read them back.
#[test]
fn column_vector_keeps_values_and_nulls() {
    let mut c = ColumnVector::with_capacity(4);
    c.push(Some(1i64));
    c.push(None);
    c.push(Some(3));
    assert_eq!(c.len(), 3);
    assert_eq!(c.get(0), Some(&1));
    assert_eq!(c.get(1), None);
    assert_eq!(c.get(2), Some(&3));
    assert_eq!(c.null_count(), 1);
    assert_eq!(c.validity(), &[true, false, true]);
    assert_eq!(c.get(9), None);
}

/// C++ `DataBlock::AppendRow` / `GetValue`: rows span every column and
/// NULLs are per-slot.
#[test]
fn data_block_appends_aligned_rows() {
    let columns = vec![
        Column::Int(ColumnVector::new()),
        Column::Str(ColumnVector::new()),
        Column::Float(ColumnVector::new()),
    ];
    let mut block = DataBlock::new(columns, 4);
    for (i, (id, name, score)) in [
        ("1", Some("alice"), "1.5"),
        ("2", None, "2.5"),
        ("3", Some("carol"), "3.5"),
    ]
    .into_iter()
    .enumerate()
    {
        block.push_slot(0, Some(id));
        block.push_slot(1, name);
        block.push_slot(2, Some(score));
        block.finalize();
        assert_eq!(block.row_count(), i + 1);
    }
    assert_eq!(block.row_count(), 3);
    assert_eq!(block.column_count(), 3);
    assert_eq!(block.value_text(0, 1).as_deref(), Some("2"));
    assert_eq!(block.value_text(1, 1), None);
    assert_eq!(block.value_text(2, 2).as_deref(), Some("3.5"));
    assert!(block.mem_used() > 0);
    block.reset();
    assert_eq!(block.row_count(), 0);
    assert_eq!(block.column(0).unwrap().len(), 0);
}

#[test]
fn block_reports_the_declared_logical_types() {
    let columns = [
        Column::Int(ColumnVector::new()),
        Column::Float(ColumnVector::new()),
        Column::Bool(ColumnVector::new()),
        Column::Str(ColumnVector::new()),
    ];
    let types: Vec<LogicalType> = columns.iter().map(Column::logical_type).collect();
    assert_eq!(
        types,
        vec![
            LogicalType::BigInt,
            LogicalType::Double,
            LogicalType::Boolean,
            LogicalType::Varchar
        ]
    );
}
