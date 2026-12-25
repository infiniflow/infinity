//! Ports of `src/unit_test/storage/column_vector/column_vector_integer_ut.cpp`
//! (`ColumnVectorIntegerTest`), generically over the integer widths.

use super::*;
use std::fmt::Debug;

/// Builds a flat column vector from owned values (test helper).
fn cv<T: Clone + Default>(values: Vec<T>) -> ColumnVector<T> {
    let mut v = ColumnVector::new();
    v.initialize_flat();
    for value in values {
        v.push(Some(value));
    }
    v
}

fn flat_suite<T>(conv: impl Fn(i64) -> T)
where
    T: Clone + Default + PartialEq + Debug,
{
    let mut v = ColumnVector::<T>::new();
    v.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
    assert!(v.get_value_by_index(0).is_none());
    assert!(v.set_vector_type(ColumnVectorType::Flat).is_err());
    assert!(v.set_value(3, Some(conv(3))).is_err());

    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        v.append_value(Some(conv(i))).unwrap();
        assert_eq!(v.get_value_by_index(i as usize), Some(&conv(i)));
        assert!(v.get_value_by_index(i as usize + 1).is_none());
    }

    let mut clone = ColumnVector::<T>::new();
    clone.shallow_copy(&v);
    assert_eq!(clone.size(), v.size());
    assert_eq!(clone.capacity(), v.capacity());
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        assert_eq!(clone.get(i as usize), Some(&conv(i)));
    }

    v.reset();
    assert_eq!(v.capacity(), 0);
    assert_eq!(v.size(), 0);
    v.initialize_flat();
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
    assert!(v.get_value_by_index(0).is_none());
}

fn constant_suite<T>(conv: impl Fn(i64) -> T)
where
    T: Clone + Default + PartialEq + Debug,
{
    let mut v = ColumnVector::<T>::new();
    v.initialize(ColumnVectorType::Constant, DEFAULT_VECTOR_SIZE);
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
    assert!(v.get_value_by_index(0).is_none());
    assert!(v.set_vector_type(ColumnVectorType::Constant).is_err());

    v.append_value(Some(conv(0))).unwrap();
    assert!(v.append_value(Some(conv(0))).is_err());
    assert_eq!(v.get_value_by_index(0), Some(&conv(0)));
    assert!(v.get_value_by_index(1).is_none());

    v.reset();
    assert_eq!(v.capacity(), 0);
    assert_eq!(v.size(), 0);
    v.initialize(ColumnVectorType::Constant, DEFAULT_VECTOR_SIZE);
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
}

fn select_suite<T>(conv: impl Fn(i64) -> T)
where
    T: Clone + Default + PartialEq + Debug,
{
    let mut v = ColumnVector::<T>::new();
    v.initialize_flat();
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        v.append_value(Some(conv(i))).unwrap();
    }
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        assert_eq!(v.get(i as usize), Some(&conv(i)));
    }
    let selection: Vec<usize> = (0..DEFAULT_VECTOR_SIZE / 2).map(|i| i * 2).collect();
    let mut target = ColumnVector::<T>::new();
    target.initialize_selection(&v, &selection);
    assert_eq!(target.size(), DEFAULT_VECTOR_SIZE / 2);
    for i in 0..DEFAULT_VECTOR_SIZE as i64 / 2 {
        assert_eq!(target.get(i as usize), Some(&conv(2 * i)));
    }
}

fn slice_suite<T>(conv: impl Fn(i64) -> T)
where
    T: Clone + Default + PartialEq + Debug,
{
    let mut v = ColumnVector::<T>::new();
    v.initialize_flat();
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        v.append_value(Some(conv(i))).unwrap();
    }
    let start = DEFAULT_VECTOR_SIZE / 4;
    let end = 3 * DEFAULT_VECTOR_SIZE / 4;
    let mut target = ColumnVector::<T>::new();
    target.initialize_slice(&v, start, end);
    assert_eq!(target.size(), DEFAULT_VECTOR_SIZE / 2);
    for i in 0..(end - start) as i64 {
        assert_eq!(target.get(i as usize), Some(&conv(start as i64 + i)));
    }
}

// C++: ColumnVectorIntegerTest, tinyint.
#[test]
fn tinyint_flat_constant_select_slice() {
    flat_suite(|i| i as i8);
    constant_suite(|i| i as i8);
    select_suite(|i| i as i8);
    slice_suite(|i| i as i8);
}

// C++: ColumnVectorIntegerTest, smallint.
#[test]
fn smallint_flat_constant_select_slice() {
    flat_suite(|i| i as i16);
    constant_suite(|i| i as i16);
    select_suite(|i| i as i16);
    slice_suite(|i| i as i16);
}

// C++: ColumnVectorIntegerTest, int.
#[test]
fn int_flat_constant_select_slice() {
    flat_suite(|i| i as i32);
    constant_suite(|i| i as i32);
    select_suite(|i| i as i32);
    slice_suite(|i| i as i32);
}

// C++: ColumnVectorIntegerTest, bigint.
#[test]
fn bigint_flat_constant_select_slice() {
    flat_suite(|i| i);
    constant_suite(|i| i);
    select_suite(|i| i);
    slice_suite(|i| i);
}

// C++: `ColumnVectorIntegerTest.flat_hugeint`. The reference stores
// `HugeIntT(0, i)`; the Rust block model represents HugeInt as `i128`, so
// the numeric value is identical.
#[test]
fn flat_hugeint() {
    flat_suite(|i| i as i128);

    // Tail of the reference `flat_hugeint`: for every source row, write it
    // into a constant vector via `SetValueByIndex(0)`, `Finalize(1)`, read
    // it back, then `Reset`.
    let mut source = ColumnVector::<i128>::new();
    source.initialize_flat();
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        source.append_value(Some(i as i128)).unwrap();
    }
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        let mut constant = ColumnVector::<i128>::new();
        constant.initialize(ColumnVectorType::Constant, DEFAULT_VECTOR_SIZE);
        constant
            .set_value(0, source.get(i as usize).cloned())
            .unwrap();
        constant.finalize(1);
        assert_eq!(constant.get(0), Some(&(i as i128)));
        constant.reset();
    }
}

// C++: `ColumnVectorIntegerTest.contant_hugeint` (reference spelling).
#[test]
fn contant_hugeint() {
    constant_suite(|i| i as i128);
}

// C++: `ColumnVectorIntegerTest.hugeint_column_vector_select`.
#[test]
fn hugeint_column_vector_select() {
    select_suite(|i| i as i128);
}

// C++: `ColumnVectorIntegerTest.hugeint_column_slice_init`.
#[test]
fn hugeint_column_slice_init() {
    slice_suite(|i| i as i128);
}

// C++: `column_vector_date_time_ut.cpp`, date.
#[test]
fn date_flat_constant_select_slice() {
    flat_suite(|i| ::common::DateT::new(i as i32));
    constant_suite(|i| ::common::DateT::new(i as i32));
    select_suite(|i| ::common::DateT::new(i as i32));
    slice_suite(|i| ::common::DateT::new(i as i32));
}

// C++: `column_vector_date_time_ut.cpp`, time.
#[test]
fn time_flat_constant_select_slice() {
    flat_suite(|i| ::common::TimeT::new(i as i32));
    constant_suite(|i| ::common::TimeT::new(i as i32));
    select_suite(|i| ::common::TimeT::new(i as i32));
    slice_suite(|i| ::common::TimeT::new(i as i32));
}

// C++: `column_vector_date_time_ut.cpp`, datetime.
#[test]
fn datetime_flat_constant_select_slice() {
    flat_suite(|i| ::common::DateTimeT::new(i as i32, i as i32));
    constant_suite(|i| ::common::DateTimeT::new(i as i32, i as i32));
    select_suite(|i| ::common::DateTimeT::new(i as i32, i as i32));
    slice_suite(|i| ::common::DateTimeT::new(i as i32, i as i32));
}

// C++: `column_vector_date_time_ut.cpp`, timestamp.
#[test]
fn timestamp_flat_constant_select_slice() {
    flat_suite(|i| ::common::TimestampT::new(i as i32, i as i32));
    constant_suite(|i| ::common::TimestampT::new(i as i32, i as i32));
    select_suite(|i| ::common::TimestampT::new(i as i32, i as i32));
    slice_suite(|i| ::common::TimestampT::new(i as i32, i as i32));
}

// C++: `column_vector_date_time_ut.cpp`, interval.
#[test]
fn interval_flat_constant_select_slice() {
    flat_suite(|i| ::common::IntervalT::new(i as i32));
    constant_suite(|i| ::common::IntervalT::new(i as i32));
    select_suite(|i| ::common::IntervalT::new(i as i32));
    slice_suite(|i| ::common::IntervalT::new(i as i32));
}

/// C++: `flat_interval`'s constant tail: `SetValueByIndex(0, …)` then
/// `Finalize(1)` for every source row.
#[test]
fn interval_constant_set_value_before_finalize() {
    let mut source = ColumnVector::<::common::IntervalT>::new();
    source.initialize_flat();
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        source
            .append_value(Some(::common::IntervalT::new(i as i32)))
            .unwrap();
    }
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        let mut c = ColumnVector::new();
        c.initialize(ColumnVectorType::Constant, DEFAULT_VECTOR_SIZE);
        c.set_value(0, source.get(i as usize).cloned()).unwrap();
        c.finalize(1);
        assert_eq!(c.get(0), Some(&::common::IntervalT::new(i as i32)));
        c.reset();
    }
}

// C++: `column_vector_bool_ut.cpp` (flat/constant/select/slice).
#[test]
fn bool_flat_constant_select_slice() {
    let conv = |i: i64| i % 2 == 0;
    flat_suite(conv);
    constant_suite(conv);
    select_suite(conv);
    slice_suite(conv);
}

// C++: `column_vector_float_ut.cpp`, float.
#[test]
fn float_flat_constant_select_slice() {
    flat_suite(|i| i as f32);
    constant_suite(|i| i as f32);
    select_suite(|i| i as f32);
    slice_suite(|i| i as f32);
}

// C++: `column_vector_float_ut.cpp`, double.
#[test]
fn double_flat_constant_select_slice() {
    flat_suite(|i| i as f64);
    constant_suite(|i| i as f64);
    select_suite(|i| i as f64);
    slice_suite(|i| i as f64);
}

// C++: `column_vector_uuid_ut.cpp`.
#[test]
fn uuid_flat_constant_select_slice() {
    let conv = |i: i64| {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&(i as u64).to_le_bytes());
        bytes
    };
    flat_suite(conv);
    constant_suite(conv);
    select_suite(conv);
    slice_suite(conv);
}

// C++: `column_vector_embedding_ut.cpp`.
#[test]
fn embedding_flat_constant_select_slice() {
    let conv = |i: i64| vec![i as f32, (i * 2) as f32, (i * 3) as f32];
    flat_suite(conv);
    constant_suite(conv);
    select_suite(conv);
    slice_suite(conv);
}

// C++: `column_vector_decimal_ut_nimpl.cpp` (flat/constant/select/slice).
#[test]
fn decimal_flat_constant_select_slice() {
    flat_suite(|i| ::common::DecimalT::new(i as i128, 0));
    constant_suite(|i| ::common::DecimalT::new(i as i128, 0));
    select_suite(|i| ::common::DecimalT::new(i as i128, 0));
    slice_suite(|i| ::common::DecimalT::new(i as i128, 0));
}

/// C++: `column_vector_varchar_ut.cpp` — the inline/out-of-line buffer
/// distinction does not exist here (a row owns its `String`), so the four
/// structural cases carry over directly.
#[test]
fn varchar_flat_constant_select_slice() {
    let conv = |i: i64| format!("v{i}");
    flat_suite(conv);
    constant_suite(conv);
    select_suite(conv);
    slice_suite(conv);
}
// C++: `expression_executor_select_ut.cpp::test1` — the selector call is
// `#if 0` in the reference; only the boolean input vector is asserted.
#[test]
fn expression_select_alternating_input() {
    let mut v = ColumnVector::<bool>::new();
    v.initialize_flat();
    for i in 0..DEFAULT_VECTOR_SIZE {
        v.append_value(Some(i % 2 == 0)).unwrap();
    }
    for i in 0..DEFAULT_VECTOR_SIZE {
        assert_eq!(v.get(i), Some(&(i % 2 == 0)));
    }
}

// C++: `expression_executor_select_ut.cpp::test2` (all true).
#[test]
fn expression_select_all_true_input() {
    let mut v = ColumnVector::<bool>::new();
    v.initialize_flat();
    for _ in 0..DEFAULT_VECTOR_SIZE {
        v.append_value(Some(true)).unwrap();
    }
    for i in 0..DEFAULT_VECTOR_SIZE {
        assert_eq!(v.get(i), Some(&true));
    }
}

// C++: `expression_executor_select_ut.cpp::test3` (all false).
#[test]
fn expression_select_all_false_input() {
    let mut v = ColumnVector::<bool>::new();
    v.initialize_flat();
    for _ in 0..DEFAULT_VECTOR_SIZE {
        v.append_value(Some(false)).unwrap();
    }
    for i in 0..DEFAULT_VECTOR_SIZE {
        assert_eq!(v.get(i), Some(&false));
    }
}
/// C++: `column_vector/value_ut.cpp::ValueStringTest/test_tostring` — the
/// scalar value renderings (the JSON case has no `Column` variant; JSON is
/// stored as text and rendered verbatim).
#[test]
#[allow(clippy::approx_constant)]
fn value_to_string_matches_the_reference() {
    let cases: Vec<(Column, &str)> = vec![
        (Column::Bool(cv(vec![true])), "true"),
        (Column::Bool(cv(vec![false])), "false"),
        (Column::TinyInt(cv(vec![127])), "127"),
        (Column::TinyInt(cv(vec![-128])), "-128"),
        (Column::SmallInt(cv(vec![32767])), "32767"),
        (Column::SmallInt(cv(vec![-32768])), "-32768"),
        (Column::Int32(cv(vec![2147483647])), "2147483647"),
        (Column::Int32(cv(vec![-2147483648])), "-2147483648"),
        (Column::Int(cv(vec![i64::MAX])), "9223372036854775807"),
        (Column::Int(cv(vec![i64::MIN])), "-9223372036854775808"),
        (Column::Float32(cv(vec![3.14159f32])), "3.14159"),
        (Column::Float(cv(vec![-2.71828f64])), "-2.71828"),
        (
            Column::Float(cv(vec![3.141592653589793f64])),
            "3.141592653589793",
        ),
        (
            Column::Str(cv(vec!["Hello, World!".to_string()])),
            "Hello, World!",
        ),
        (Column::Str(cv(vec![String::new()])), ""),
    ];
    for (column, want) in cases {
        assert_eq!(column.value_text(0).as_deref(), Some(want));
    }
}

/// C++: `value_ut.cpp::ValueStringTest/test_stringtovalue` — text parses
/// into the declared scalar type, including a parsed JSON document.
#[test]
#[allow(clippy::approx_constant)]
fn string_to_value_roundtrips_the_scalar_types() {
    use ::common::{DateT, DateTimeT, TimeT, TimestampT};

    let parse = |text: &str, ty: LogicalType| {
        BlockValue::parse_text(text, ty).unwrap_or_else(|| panic!("{text} does not parse"))
    };
    assert_eq!(parse("true", LogicalType::Boolean), BlockValue::Bool(true));
    assert_eq!(
        parse("false", LogicalType::Boolean),
        BlockValue::Bool(false)
    );

    assert_eq!(parse("127", LogicalType::TinyInt), BlockValue::TinyInt(127));
    assert_eq!(
        parse("-128", LogicalType::TinyInt),
        BlockValue::TinyInt(-128)
    );
    assert_eq!(
        parse("32767", LogicalType::SmallInt),
        BlockValue::SmallInt(32767)
    );
    assert_eq!(
        parse("-32768", LogicalType::SmallInt),
        BlockValue::SmallInt(-32768)
    );
    assert_eq!(
        parse("2147483647", LogicalType::Integer),
        BlockValue::Int32(2147483647)
    );
    assert_eq!(
        parse("-2147483648", LogicalType::Integer),
        BlockValue::Int32(-2147483648)
    );
    assert_eq!(
        parse("9223372036854775807", LogicalType::BigInt),
        BlockValue::Int(i64::MAX)
    );
    assert_eq!(
        parse("-9223372036854775808", LogicalType::BigInt),
        BlockValue::Int(i64::MIN)
    );

    assert_eq!(
        parse("3.14159", LogicalType::Float),
        BlockValue::Float(3.14159)
    );
    assert_eq!(
        parse("-2.71828", LogicalType::Float),
        BlockValue::Float(-2.71828)
    );
    assert_eq!(
        parse("3.141592653589793", LogicalType::Double),
        BlockValue::Double(3.141592653589793)
    );
    assert_eq!(
        parse("-2.718281828459045", LogicalType::Double),
        BlockValue::Double(-2.718281828459045)
    );

    assert_eq!(
        parse("Hello, World!", LogicalType::Varchar),
        BlockValue::Str("Hello, World!".to_string())
    );
    assert_eq!(
        parse("", LogicalType::Varchar),
        BlockValue::Str(String::new())
    );

    // JSON: the reference compares the parsed value with
    // `Value::MakeJson(JsonManager::to_bson(nlohmann::json::parse(...)))`.
    {
        let text = "{\"key\": \"value\", \"number\": 42}";
        let expected = ::common::json::parse(text).unwrap();
        assert_eq!(
            parse(text, LogicalType::Json),
            BlockValue::Json(expected.clone())
        );
        let mut column = Column::new(LogicalType::Json).unwrap();
        column.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
        column
            .push_block_value(BlockValue::Json(expected.clone()))
            .unwrap();
        assert_eq!(
            column.get_value_by_index(0),
            Some(BlockValue::Json(expected.clone()))
        );
        assert_eq!(column.value_text(0), Some(expected.compact()));
        assert_eq!(
            column.get_value_by_index(1),
            None,
            "unwritten JSON row stays NULL"
        );
    }

    let mut date = DateT::default();
    date.from_string("2023-12-25").unwrap();
    assert_eq!(
        parse("2023-12-25", LogicalType::Date),
        BlockValue::Date(date)
    );

    // `TimeType` keeps seconds since midnight.
    assert_eq!(
        parse("14:30:45", LogicalType::Time),
        BlockValue::Time(TimeT::new(14 * 3600 + 30 * 60 + 45))
    );

    let mut datetime = DateT::default();
    datetime.from_string("2023-12-25").unwrap();
    let time = TimeT::new(14 * 3600 + 30 * 60 + 45);
    assert_eq!(
        parse("2023-12-25 14:30:45", LogicalType::DateTime),
        BlockValue::DateTime(DateTimeT::new(datetime.value, time.value))
    );
    assert_eq!(
        parse("2023-12-25 14:30:45", LogicalType::Timestamp),
        BlockValue::Timestamp(TimestampT::new(datetime.value, time.value))
    );

    // The column decoder path stores the same parsed values.
    let mut column = Column::new(LogicalType::Time).unwrap();
    column.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    column.push_text(Some("14:30:45"));
    assert_eq!(
        column.push_block_value(BlockValue::Null),
        Ok(()),
        "NULL stays appendable"
    );
    assert_eq!(column.value_text(0).as_deref(), Some("52245"));
    assert_eq!(column.value_text(1), None);
}

// ---------------------------------------------------------------------
// `src/unit_test/storage/column_vector/column_vector_row_ut.cpp`
// ---------------------------------------------------------------------

/// C++: `ColumnVectorRowTest.flat_row`.
#[test]
fn row_flat() {
    assert_eq!(std::mem::size_of::<RowIdT>(), 8);
    let mut v = ColumnVector::<RowIdT>::new();
    v.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    assert!(v.set_vector_type(ColumnVectorType::Flat).is_err());
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
    assert!(v.get_value_by_index(0).is_none());
    assert_eq!(v.vector_type(), ColumnVectorType::Flat);
    assert_eq!(
        Column::RowId(ColumnVector::new()).logical_type(),
        LogicalType::RowID
    );
    assert_eq!(v.null_count(), 0);

    for i in 0..DEFAULT_VECTOR_SIZE as u32 {
        v.append_value(Some(RowIdT::new(i, i))).unwrap();
        let vx = v.get_value_by_index(i as usize).unwrap();
        assert_eq!(vx.segment_id, i);
        assert_eq!(vx.segment_offset, i);
        assert!(v.get_value_by_index(i as usize + 1).is_none());
    }

    // C++ `ShallowCopy` shares the buffer; the Rust port copies it.
    let mut clone = ColumnVector::<RowIdT>::new();
    clone.shallow_copy(&v);
    assert_eq!(clone.size(), v.size());
    assert_eq!(clone.capacity(), v.capacity());
    assert_eq!(clone.vector_type(), v.vector_type());
    assert_eq!(clone.null_count(), v.null_count());
    assert_eq!(clone.values(), v.values());
    assert_eq!(clone.validity(), v.validity());
    for i in 0..DEFAULT_VECTOR_SIZE as u32 {
        let vx = v.get_value_by_index(i as usize).unwrap();
        assert_eq!(vx.segment_id, i);
        assert_eq!(vx.segment_offset, i);
    }

    v.reset();
    assert_eq!(v.capacity(), 0);
    assert_eq!(v.size(), 0);
    assert_eq!(v.vector_type(), ColumnVectorType::Invalid);
    assert!(v.values().is_empty());

    // Second half: re-initialize and append through the pointer path
    // (`AppendByPtr` == `push`/`append_value` for a flat vector).
    v.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    assert!(v.set_vector_type(ColumnVectorType::Flat).is_err());
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
    assert!(v.get_value_by_index(0).is_none());
    assert_eq!(v.vector_type(), ColumnVectorType::Flat);
    for i in 0..DEFAULT_VECTOR_SIZE as u32 {
        v.append_value(Some(RowIdT::new(i, i))).unwrap();
        let vx = v.get_value_by_index(i as usize).unwrap();
        assert_eq!(vx.segment_id, i);
        assert_eq!(vx.segment_offset, i);
        assert!(v.get_value_by_index(i as usize + 1).is_none());
    }

    // Constant tail: SetValueByIndex(0, ...) then Finalize(1) per row.
    for i in 0..DEFAULT_VECTOR_SIZE as u32 {
        let mut c = ColumnVector::<RowIdT>::new();
        c.initialize(ColumnVectorType::Constant, DEFAULT_VECTOR_SIZE);
        c.set_value(0, v.get_value_by_index(i as usize).cloned())
            .unwrap();
        c.finalize(1);
        let vx = c.get_value_by_index(0).unwrap();
        assert_eq!(vx.segment_id, i);
        assert_eq!(vx.segment_offset, i);
        c.reset();
    }
}

/// C++: `ColumnVectorRowTest.contant_row`.
#[test]
fn row_constant() {
    let mut v = ColumnVector::<RowIdT>::new();
    v.initialize(ColumnVectorType::Constant, DEFAULT_VECTOR_SIZE);
    assert!(v.set_vector_type(ColumnVectorType::Constant).is_err());
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
    assert!(v.get_value_by_index(0).is_none());
    assert_eq!(v.size(), 0);
    assert_eq!(v.vector_type(), ColumnVectorType::Constant);
    assert_eq!(v.null_count(), 0);

    v.append_value(Some(RowIdT::new(0, 0))).unwrap();
    assert_eq!(v.get_value_by_index(0), Some(&RowIdT::new(0, 0)));
    assert!(v.get_value_by_index(1).is_none());

    v.reset();
    assert_eq!(v.capacity(), 0);
    assert_eq!(v.size(), 0);
    assert_eq!(v.vector_type(), ColumnVectorType::Invalid);

    v.initialize(ColumnVectorType::Constant, DEFAULT_VECTOR_SIZE);
    assert!(v.set_vector_type(ColumnVectorType::Constant).is_err());
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
    assert!(v.get_value_by_index(0).is_none());
    assert_eq!(v.vector_type(), ColumnVectorType::Constant);

    v.append_value(Some(RowIdT::new(0, 0))).unwrap();
    assert_eq!(v.get_value_by_index(0), Some(&RowIdT::new(0, 0)));
    assert!(v.get_value_by_index(1).is_none());
}

/// C++: `ColumnVectorRowTest.row_column_vector_select`.
#[test]
fn row_column_vector_select() {
    let mut v = ColumnVector::<RowIdT>::new();
    v.initialize_flat();
    for i in 0..DEFAULT_VECTOR_SIZE as u32 {
        v.append_value(Some(RowIdT::new(i, i))).unwrap();
    }
    for i in 0..DEFAULT_VECTOR_SIZE as u32 {
        let vx = v.get_value_by_index(i as usize).unwrap();
        assert_eq!(vx.segment_id, i);
        assert_eq!(vx.segment_offset, i);
    }

    let selection: Vec<usize> = (0..DEFAULT_VECTOR_SIZE / 2).map(|i| i * 2).collect();
    let mut target = ColumnVector::<RowIdT>::new();
    target.initialize_selection(&v, &selection);
    assert_eq!(target.size(), DEFAULT_VECTOR_SIZE / 2);
    for i in 0..DEFAULT_VECTOR_SIZE as u32 / 2 {
        let vx = target.get_value_by_index(i as usize).unwrap();
        assert_eq!(vx.segment_id, 2 * i);
        assert_eq!(vx.segment_offset, 2 * i);
    }
}

/// C++: `ColumnVectorRowTest.row_column_slice_init`.
#[test]
fn row_column_slice_init() {
    let mut v = ColumnVector::<RowIdT>::new();
    v.initialize_flat();
    for i in 0..DEFAULT_VECTOR_SIZE as u32 {
        v.append_value(Some(RowIdT::new(i, i))).unwrap();
    }
    for i in 0..DEFAULT_VECTOR_SIZE as u32 {
        let vx = v.get_value_by_index(i as usize).unwrap();
        assert_eq!(vx.segment_id, i);
        assert_eq!(vx.segment_offset, i);
    }

    let start = DEFAULT_VECTOR_SIZE / 4;
    let end = 3 * DEFAULT_VECTOR_SIZE / 4;
    let count = end - start;
    let mut target = ColumnVector::<RowIdT>::new();
    target.initialize_slice(&v, start, end);
    assert_eq!(target.size(), DEFAULT_VECTOR_SIZE / 2);
    assert_eq!(count, DEFAULT_VECTOR_SIZE / 2);
    // The reference test inspects the source vector here; the target is
    // the vector under test, so assert both.
    for i in 0..count as u32 {
        let source = v.get_value_by_index(i as usize).unwrap();
        assert_eq!(source.segment_id, i);
        assert_eq!(source.segment_offset, i);
        let vx = target.get_value_by_index(i as usize).unwrap();
        assert_eq!(vx.segment_id, start as u32 + i);
        assert_eq!(vx.segment_offset, start as u32 + i);
    }
}

// ---------------------------------------------------------------------
// `src/unit_test/storage/column_vector/column_vector_varchar_ut.cpp`
//
// The reference distinguishes an inline (<= 16 byte) payload from an
// out-of-line one; a Rust `String` owns its bytes, so the four structural
// cases reduce to the same API assertions with the reference's payloads.
// ---------------------------------------------------------------------

/// The flat / select / slice / constant body shared by the three varchar
/// cases (`flat_inline_varchar` is covered by
/// `varchar_flat_constant_select_slice`; these use the longer payloads).
fn varchar_flat_suite(payload: impl Fn(i64) -> String) {
    let mut v = ColumnVector::<String>::new();
    v.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    assert!(v.set_vector_type(ColumnVectorType::Flat).is_err());
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
    assert!(v.get_value_by_index(0).is_none());
    assert_eq!(v.vector_type(), ColumnVectorType::Flat);
    assert_eq!(
        Column::Str(ColumnVector::new()).logical_type(),
        LogicalType::Varchar
    );
    assert_eq!(v.null_count(), 0);

    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        let s = payload(i);
        v.append_value(Some(s.clone())).unwrap();
        assert_eq!(v.get_value_by_index(i as usize), Some(&s));
        assert!(v.get_value_by_index(i as usize + 1).is_none());
    }

    // C++ `ShallowCopy` shares the buffer; the Rust port copies it.
    let mut clone = ColumnVector::<String>::new();
    clone.shallow_copy(&v);
    assert_eq!(clone.size(), v.size());
    assert_eq!(clone.capacity(), v.capacity());
    assert_eq!(clone.vector_type(), v.vector_type());
    assert_eq!(clone.null_count(), v.null_count());
    assert_eq!(clone.values(), v.values());
    assert_eq!(clone.validity(), v.validity());
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        assert_eq!(v.get(i as usize), Some(&payload(i)));
    }

    v.reset();
    assert_eq!(v.capacity(), 0);
    assert_eq!(v.size(), 0);
    assert_eq!(v.vector_type(), ColumnVectorType::Invalid);
    assert!(v.values().is_empty());

    // Second half: re-initialize, then append through
    // `AppendByStringView` (the same `push` path).
    v.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    assert!(v.set_vector_type(ColumnVectorType::Flat).is_err());
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
    assert!(v.get_value_by_index(0).is_none());
    assert_eq!(v.vector_type(), ColumnVectorType::Flat);
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        let s = payload(i);
        v.append_value(Some(s.clone())).unwrap();
        assert_eq!(v.get_value_by_index(i as usize), Some(&s));
        assert!(v.get_value_by_index(i as usize + 1).is_none());
    }

    // Constant tail: SetValueByIndex(0, ...) then Finalize(1) per row.
    for i in 0..DEFAULT_VECTOR_SIZE as i64 {
        let s = payload(i);
        let mut c = ColumnVector::<String>::new();
        c.initialize(ColumnVectorType::Constant, DEFAULT_VECTOR_SIZE);
        c.set_value(0, v.get_value_by_index(i as usize).cloned())
            .unwrap();
        c.finalize(1);
        assert_eq!(c.get_value_by_index(0), Some(&s));
        c.reset();
    }
}

/// C++: `ColumnVectorVarcharTest.flat_not_inline_varchar`.
#[test]
fn varchar_flat_not_inline() {
    varchar_flat_suite(|i| format!("hellohellohello{i}"));
}

/// C++: `ColumnVectorVarcharTest.flat_mixed_inline_varchar`.
#[test]
fn varchar_flat_mixed_inline() {
    varchar_flat_suite(|i| format!("Professional{i}"));
}

/// C++: `ColumnVectorVarcharTest.constant_not_inline_varchar`.
#[test]
fn varchar_constant_not_inline() {
    let payload = |i: i64| format!("hellohellohello{i}");
    let mut v = ColumnVector::<String>::new();
    v.initialize(ColumnVectorType::Constant, DEFAULT_VECTOR_SIZE);
    assert!(v.set_vector_type(ColumnVectorType::Constant).is_err());
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
    assert!(v.get_value_by_index(0).is_none());
    assert_eq!(v.vector_type(), ColumnVectorType::Constant);
    assert_eq!(v.null_count(), 0);

    let s = payload(0);
    v.append_value(Some(s.clone())).unwrap();
    assert!(v.append_value(Some(s.clone())).is_err());
    assert_eq!(v.get_value_by_index(0), Some(&s));
    assert!(v.get_value_by_index(1).is_none());
    assert_eq!(v.get_value_by_index(0), Some(&s));

    v.reset();
    assert_eq!(v.capacity(), 0);
    assert_eq!(v.size(), 0);
    assert_eq!(v.vector_type(), ColumnVectorType::Invalid);

    v.initialize(ColumnVectorType::Constant, DEFAULT_VECTOR_SIZE);
    assert!(v.set_vector_type(ColumnVectorType::Constant).is_err());
    assert_eq!(v.capacity(), DEFAULT_VECTOR_SIZE);
    assert_eq!(v.size(), 0);
    assert!(v.get_value_by_index(0).is_none());
    assert_eq!(v.vector_type(), ColumnVectorType::Constant);

    let s = payload(0);
    v.append_value(Some(s.clone())).unwrap();
    assert!(v.append_value(Some(s.clone())).is_err());
    assert_eq!(v.get_value_by_index(0), Some(&s));
    assert!(v.get_value_by_index(1).is_none());
}

// ---------------------------------------------------------------------
// `src/unit_test/storage/column_vector/column_vector_ut.cpp`
// ---------------------------------------------------------------------

/// C++: `ColumnVectorTest.ReadWrite` — every supported flat column
/// serializes to exactly `GetSizeInBytes()` bytes and reads back equal.
#[test]
fn column_vector_read_write_roundtrips() {
    let vector_size = DEFAULT_VECTOR_SIZE / 3;
    let mut columns: Vec<Column> = Vec::new();

    let mut boolean = Column::new(LogicalType::Boolean).unwrap();
    boolean.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    for i in 0..vector_size {
        boolean
            .push_block_value(BlockValue::Bool(i % 2 == 0))
            .unwrap();
    }
    columns.push(boolean);

    let mut tinyint = Column::new(LogicalType::TinyInt).unwrap();
    tinyint.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    for i in 0..vector_size {
        tinyint
            .push_block_value(BlockValue::TinyInt(i as i8))
            .unwrap();
    }
    columns.push(tinyint);

    let mut smallint = Column::new(LogicalType::SmallInt).unwrap();
    smallint.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    for i in 0..vector_size {
        smallint
            .push_block_value(BlockValue::SmallInt(i as i16))
            .unwrap();
    }
    columns.push(smallint);

    let mut integer = Column::new(LogicalType::Integer).unwrap();
    integer.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    for i in 0..vector_size {
        integer
            .push_block_value(BlockValue::Int32(i as i32))
            .unwrap();
    }
    columns.push(integer);

    let mut bigint = Column::new(LogicalType::BigInt).unwrap();
    bigint.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    for i in 0..vector_size {
        bigint.push_block_value(BlockValue::Int(i as i64)).unwrap();
    }
    columns.push(bigint);

    let mut float = Column::new(LogicalType::Float).unwrap();
    float.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    for i in 0..vector_size {
        float
            .push_block_value(BlockValue::Float(i as f32 + 0.5))
            .unwrap();
    }
    columns.push(float);

    let mut double = Column::new(LogicalType::Double).unwrap();
    double.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    for i in 0..vector_size {
        double
            .push_block_value(BlockValue::Double(i as f64 + 0.5))
            .unwrap();
    }
    columns.push(double);

    let mut varchar = Column::new(LogicalType::Varchar).unwrap();
    varchar.initialize(ColumnVectorType::Flat, DEFAULT_VECTOR_SIZE);
    for i in 0..vector_size {
        let ch = (b'a' + (i % 26) as u8) as char;
        varchar
            .push_block_value(BlockValue::Str(ch.to_string().repeat(i)))
            .unwrap();
    }
    columns.push(varchar);

    for column in &columns {
        let expected = column.get_size_in_bytes().unwrap();
        let mut buf = Vec::with_capacity(expected);
        column.write_adv(&mut buf).unwrap();
        assert_eq!(buf.len(), expected);

        let (read, consumed) = Column::read_adv(&buf).unwrap();
        assert_eq!(consumed, expected);
        assert_eq!(&read, column);
    }
}
