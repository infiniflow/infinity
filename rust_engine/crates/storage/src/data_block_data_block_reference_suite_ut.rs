use super::*;
use ::common::{DateT, DateTimeT, DecimalT, IntervalT, MixedT, TimeT, TimestampT};

fn columns() -> Vec<Column> {
    vec![
        Column::Bool(ColumnVector::new()),
        Column::TinyInt(ColumnVector::new()),
        Column::SmallInt(ColumnVector::new()),
        Column::Int32(ColumnVector::new()),
        Column::Int(ColumnVector::new()),
        Column::HugeInt(ColumnVector::new()),
        Column::Float32(ColumnVector::new()),
        Column::Float(ColumnVector::new()),
        Column::Decimal(ColumnVector::new()),
        Column::Str(ColumnVector::new()),
        Column::Date(ColumnVector::new()),
        Column::Time(ColumnVector::new()),
        Column::DateTime(ColumnVector::new()),
        Column::Timestamp(ColumnVector::new()),
        Column::Interval(ColumnVector::new()),
        Column::Array(ColumnVector::new()),
        Column::Uuid(ColumnVector::new()),
        Column::Embedding(ColumnVector::new()),
        Column::Mixed(ColumnVector::new()),
    ]
}

fn row(i: i64) -> Vec<BlockValue> {
    vec![
        BlockValue::Bool(i % 2 == 0),
        BlockValue::TinyInt(i as i8),
        BlockValue::SmallInt(i as i16),
        BlockValue::Int32(i as i32),
        BlockValue::Int(i),
        BlockValue::HugeInt(i as i128),
        BlockValue::Float(i as f32),
        BlockValue::Double(i as f64),
        BlockValue::Decimal(DecimalT::new(i as i128, 0)),
        BlockValue::Str(format!("str_{i}")),
        BlockValue::Date(DateT::new(i as i32)),
        BlockValue::Time(TimeT::new(i as i32)),
        BlockValue::DateTime(DateTimeT::new(i as i32, i as i32)),
        BlockValue::Timestamp(TimestampT::new(i as i32, i as i32)),
        BlockValue::Interval(IntervalT::new(i as i32)),
        BlockValue::Array(vec![i, i + 1]),
        BlockValue::Uuid([i as u8; 16]),
        BlockValue::Embedding(vec![i as f32; 32]),
        BlockValue::Mixed(MixedT::new(format!("mixed_{i}"))),
    ]
}

#[test]
fn all_types_append_and_read_back() {
    let mut block = DataBlock::new(columns(), DEFAULT_VECTOR_SIZE);
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        for (column, value) in row(i).into_iter().enumerate() {
            block.append_value(column, value).unwrap();
        }
        block.finalize();
    }
    assert_eq!(block.row_count(), DEFAULT_VECTOR_SIZE);
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        for (column, value) in row(i).into_iter().enumerate() {
            assert_eq!(
                block.get_value(column, i as usize),
                Some(value),
                "col {column}"
            );
        }
    }
    block.reset();
    assert_eq!(block.row_count(), 0);
    assert!(block.mem_used() == 0);
}

#[test]
fn nulls_and_type_mismatches() {
    let mut block = DataBlock::new(columns(), 4);
    block.append_value(0, BlockValue::Null).unwrap();
    block.append_value(1, BlockValue::Null).unwrap();
    block.finalize();
    assert_eq!(block.get_value(0, 0), None);
    assert_eq!(
        block.append_value(2, BlockValue::Str("bad".into())),
        Err("value type does not match column 2".to_string())
    );
}

/// C++ `DataBlockTest.test2` (`storage/definition/data_block_ut.cpp:150`):
/// an out-of-range column and a full block both reject `AppendValue`;
/// `Finalize` fixes the row count and `FillRowIDVector(block_id = 1)`
/// yields `block_id * DEFAULT_BLOCK_CAPACITY + offset` offsets with an
/// invalid segment id.
#[test]
fn append_rejects_bad_column_and_overflow_then_fills_row_ids() {
    let mut block = DataBlock::new(vec![Column::Bool(ColumnVector::new())], DEFAULT_VECTOR_SIZE);
    for i in 0..DEFAULT_VECTOR_SIZE {
        block.append_value(0, BlockValue::Bool(i % 2 == 0)).unwrap();
    }
    assert!(block.append_value(1, BlockValue::Bool(true)).is_err());
    assert!(block.append_value(0, BlockValue::Bool(true)).is_err());

    assert!(!block.is_finalized());
    block.finalize();
    assert!(block.is_finalized());
    assert_eq!(block.row_count(), DEFAULT_VECTOR_SIZE);

    let mut row_ids = Vec::with_capacity(DEFAULT_VECTOR_SIZE);
    block.fill_row_id_vector(&mut row_ids, 1);
    assert_eq!(row_ids.len(), DEFAULT_VECTOR_SIZE);
    for (row_id, id) in row_ids.iter().enumerate() {
        assert_eq!(
            id.segment_offset as usize,
            row_id + crate::format::DEFAULT_BLOCK_CAPACITY
        );
        assert_eq!(id.segment_id, u32::MAX);
    }
}

/// C++ `DataBlockTest.test3` (`storage/definition/data_block_ut.cpp:183`):
/// `SetValue` on an invalid column, and on a valid column but an
/// unwritten row, is an error; appended TinyInt cells read back.
#[test]
fn set_value_rejects_bad_column_and_row() {
    let mut block = DataBlock::new(
        vec![Column::TinyInt(ColumnVector::new())],
        DEFAULT_VECTOR_SIZE,
    );
    assert!(block.set_value(1, 0, BlockValue::TinyInt(1)).is_err());
    assert!(block.set_value(0, 1, BlockValue::TinyInt(1)).is_err());

    for i in 0..DEFAULT_VECTOR_SIZE {
        block.append_value(0, BlockValue::TinyInt(i as i8)).unwrap();
    }
    block.finalize();
    for i in 0..DEFAULT_VECTOR_SIZE {
        assert_eq!(
            block.get_value(0, i),
            Some(BlockValue::TinyInt(i as i8)),
            "row {i}"
        );
    }
    // An in-range row can be overwritten.
    block.set_value(0, 3, BlockValue::TinyInt(42)).unwrap();
    assert_eq!(block.get_value(0, 3), Some(BlockValue::TinyInt(42)));
}

/// C++ `DataBlockTest.ReadWrite` (`storage/definition/data_block_ut.cpp:226`):
/// a two-column block round-trips through `DataBlock::WriteAdv` /
/// `ReadAdv`, consuming exactly `GetSizeInBytes()` bytes and comparing
/// equal.
#[test]
fn data_block_write_adv_read_adv_roundtrip() {
    let mut block = DataBlock::new(
        vec![
            Column::Bool(ColumnVector::new()),
            Column::TinyInt(ColumnVector::new()),
        ],
        DEFAULT_VECTOR_SIZE,
    );
    for i in 0..DEFAULT_VECTOR_SIZE {
        block.append_value(0, BlockValue::Bool(i % 2 == 0)).unwrap();
        block.append_value(1, BlockValue::TinyInt(i as i8)).unwrap();
    }
    block.finalize();

    let exp_size = block.get_size_in_bytes().unwrap();
    let mut buf = Vec::with_capacity(exp_size);
    block.write_adv(&mut buf).unwrap();
    assert_eq!(buf.len(), exp_size);

    let (copy, consumed) = DataBlock::read_adv(&buf).expect("read back");
    assert_eq!(consumed, exp_size);
    assert_eq!(copy.row_count(), block.row_count());
    assert_eq!(copy.column_count(), block.column_count());
    for (i, (left, right)) in copy.columns().iter().zip(block.columns()).enumerate() {
        assert_eq!(left, right, "column {i}");
    }
}
