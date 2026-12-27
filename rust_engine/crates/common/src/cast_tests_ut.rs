use super::*;
use crate::types::{
    DataType, DecimalT, EmbeddingDataType, EmbeddingInfo, HugeIntT, LogicalType, TypeInfo,
};

/// C++ `DEFAULT_VECTOR_SIZE`.
const VECTOR_SIZE: i64 = 8192;

fn dt(ty: LogicalType) -> DataType {
    DataType::new(ty)
}

fn huge(lower: i64) -> HugeIntT {
    HugeIntT::new(-((lower < 0) as i64), lower)
}

fn cast_int_column<S: IntSource, T: IntTarget>(values: &[S]) -> (bool, Vec<Option<T>>) {
    let mut all = true;
    let out = values
        .iter()
        .map(|&value| match integer_try_cast_to_fixlen::<S, T>(value) {
            Ok(cast) => Some(cast),
            Err(NumericCastError::OutOfRange) => {
                all = false;
                None
            }
            Err(NumericCastError::Unrecoverable) => {
                panic!("unexpected unrecoverable integer cast")
            }
        })
        .collect();
    (all, out)
}

fn cast_float_column<S: FloatSource, T: FloatTarget>(values: &[S]) -> (bool, Vec<Option<T>>) {
    let mut all = true;
    let out = values
        .iter()
        .map(|&value| match float_try_cast_to_fixlen::<S, T>(value) {
            Ok(cast) => Some(cast),
            Err(NumericCastError::OutOfRange) => {
                all = false;
                None
            }
            Err(NumericCastError::Unrecoverable) => {
                panic!("unexpected unrecoverable float cast")
            }
        })
        .collect();
    (all, out)
}

// C++: src/unit_test/function/cast/bool_cast_ut.cpp:bool_cast0
#[test]
fn bool_cast0() {
    // Boolean to Boolean throws.
    let err = bool_try_cast_bool(true).unwrap_err();
    assert!(err.is_recoverable());
}

// C++: src/unit_test/function/cast/bool_cast_ut.cpp:bool_cast1
#[test]
fn bool_cast1() {
    let column: Vec<bool> = (0..VECTOR_SIZE).map(|i| i % 2 == 0).collect();
    for (i, value) in column.iter().enumerate() {
        assert_eq!(*value, i as i64 % 2 == 0);
    }
    assert_eq!(
        bind_bool_cast(LogicalType::Boolean, LogicalType::Varchar),
        Ok(CastOp::Varlen)
    );
    let err = bind_bool_cast(LogicalType::Boolean, LogicalType::Boolean).unwrap_err();
    assert!(err.is_recoverable());
    assert_eq!(bool_try_cast_to_varlen(true), "true");
    assert_eq!(bool_try_cast_to_varlen(false), "false");
}

// C++: src/unit_test/function/cast/integer_cast/tiny_integer_cast_ut.cpp:tiny_integer_cast0
#[test]
fn tiny_integer_cast0() {
    let source: i8 = 0;
    assert!(matches!(
        integer_try_cast_to_fixlen::<i8, i8>(source),
        Err(NumericCastError::Unrecoverable)
    ));

    for value in [i8::MIN, i8::MAX, 0] {
        assert_eq!(
            integer_try_cast_to_fixlen::<i8, i16>(value),
            Ok(i16::from(value))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i8, i32>(value),
            Ok(i32::from(value))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i8, i64>(value),
            Ok(i64::from(value))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i8, HugeIntT>(value),
            Ok(huge(i64::from(value)))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i8, f32>(value),
            Ok(f32::from(value))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i8, f64>(value),
            Ok(f64::from(value))
        );
    }
    assert!(matches!(
        integer_try_cast_to_fixlen::<i8, DecimalT>(i8::MIN),
        Err(NumericCastError::Unrecoverable)
    ));
    for value in [i8::MIN, i8::MAX, 0, 9, 10, 99, -100, 100] {
        let text = integer_try_cast_to_varlen(value).unwrap();
        assert_eq!(text, value.to_string());
    }
}

// C++: src/unit_test/function/cast/integer_cast/tiny_integer_cast_ut.cpp:tiny_integer_cast1
#[test]
fn tiny_integer_cast1() {
    let column: Vec<i8> = (0..VECTOR_SIZE).map(|i| i as i8).collect();
    let (all, out) = cast_int_column::<i8, i16>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(i16::from(column[i])));
    }
    let (all, out) = cast_int_column::<i8, i32>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(i32::from(column[i])));
    }
    let (all, out) = cast_int_column::<i8, i64>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(i64::from(column[i])));
    }
    let (all, out) = cast_int_column::<i8, HugeIntT>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(huge(i64::from(column[i]))));
    }
    let (all, out) = cast_int_column::<i8, f32>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(f32::from(column[i])));
    }
    let (all, out) = cast_int_column::<i8, f64>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(f64::from(column[i])));
    }
    assert!(matches!(
        integer_try_cast_to_fixlen::<i8, DecimalT>(1),
        Err(NumericCastError::Unrecoverable)
    ));
    for value in &column {
        assert_eq!(
            integer_try_cast_to_varlen(*value).unwrap(),
            value.to_string()
        );
    }
    assert!(
        bind_integer_cast(LogicalType::TinyInt, LogicalType::Timestamp)
            .unwrap_err()
            .is_recoverable()
    );
}

// C++: src/unit_test/function/cast/integer_cast/small_integer_cast_ut.cpp:small_integer_cast0
#[test]
fn small_integer_cast0() {
    assert!(matches!(
        integer_try_cast_to_fixlen::<i16, i16>(0),
        Err(NumericCastError::Unrecoverable)
    ));
    // Narrowing range checks.
    assert_eq!(
        integer_try_cast_to_fixlen::<i16, i8>(i16::MIN),
        Err(NumericCastError::OutOfRange)
    );
    assert_eq!(
        integer_try_cast_to_fixlen::<i16, i8>(i16::MAX),
        Err(NumericCastError::OutOfRange)
    );
    assert_eq!(
        integer_try_cast_to_fixlen::<i16, i8>(i16::from(i8::MAX)),
        Ok(i8::MAX)
    );
    for value in [i16::MIN, i16::MAX, 0] {
        assert_eq!(
            integer_try_cast_to_fixlen::<i16, i32>(value),
            Ok(i32::from(value))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i16, i64>(value),
            Ok(i64::from(value))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i16, HugeIntT>(value),
            Ok(huge(i64::from(value)))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i16, f32>(value),
            Ok(f32::from(value))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i16, f64>(value),
            Ok(f64::from(value))
        );
    }
    assert!(matches!(
        integer_try_cast_to_fixlen::<i16, DecimalT>(i16::MIN),
        Err(NumericCastError::Unrecoverable)
    ));
    for value in [i16::MIN, i16::MAX, 0, 9, 10, 99, -100, 100] {
        assert_eq!(
            integer_try_cast_to_varlen(value).unwrap(),
            value.to_string()
        );
    }
}

// C++: src/unit_test/function/cast/integer_cast/small_integer_cast_ut.cpp:small_integer_cast1
#[test]
fn small_integer_cast1() {
    let column: Vec<i16> = (0..VECTOR_SIZE).map(|i| i as i16).collect();
    let (all, out) = cast_int_column::<i16, i8>(&column);
    // Values 0..=127 fit; the rest are out of range.
    assert!(!all);
    for (i, value) in out.iter().enumerate() {
        if column[i] <= i8::MAX as i16 {
            assert_eq!(*value, Some(column[i] as i8));
        } else {
            assert_eq!(*value, None);
        }
    }
    let (all, _) = cast_int_column::<i16, i32>(&column);
    assert!(all);
    let (all, _) = cast_int_column::<i16, i64>(&column);
    assert!(all);
    let (all, _) = cast_int_column::<i16, HugeIntT>(&column);
    assert!(all);
    let (all, _) = cast_int_column::<i16, f32>(&column);
    assert!(all);
    let (all, _) = cast_int_column::<i16, f64>(&column);
    assert!(all);
    assert!(matches!(
        integer_try_cast_to_fixlen::<i16, DecimalT>(1),
        Err(NumericCastError::Unrecoverable)
    ));
    for value in &column {
        assert_eq!(
            integer_try_cast_to_varlen(*value).unwrap(),
            value.to_string()
        );
    }
    assert!(
        bind_integer_cast(LogicalType::SmallInt, LogicalType::Timestamp)
            .unwrap_err()
            .is_recoverable()
    );
}

// C++: src/unit_test/function/cast/integer_cast/integer_cast_ut.cpp:integer_cast0
#[test]
fn integer_cast0() {
    assert!(matches!(
        integer_try_cast_to_fixlen::<i32, i32>(0),
        Err(NumericCastError::Unrecoverable)
    ));
    assert_eq!(
        integer_try_cast_to_fixlen::<i32, i8>(i32::MIN),
        Err(NumericCastError::OutOfRange)
    );
    assert_eq!(
        integer_try_cast_to_fixlen::<i32, i8>(i32::MAX),
        Err(NumericCastError::OutOfRange)
    );
    assert_eq!(
        integer_try_cast_to_fixlen::<i32, i8>(i32::from(i8::MAX)),
        Ok(i8::MAX)
    );
    assert_eq!(
        integer_try_cast_to_fixlen::<i32, i8>(i32::from(i8::MIN)),
        Ok(i8::MIN)
    );
    assert_eq!(
        integer_try_cast_to_fixlen::<i32, i16>(i32::MIN),
        Err(NumericCastError::OutOfRange)
    );
    assert_eq!(
        integer_try_cast_to_fixlen::<i32, i16>(i32::MAX),
        Err(NumericCastError::OutOfRange)
    );
    for value in [i32::MIN, i32::MAX, 0] {
        assert_eq!(
            integer_try_cast_to_fixlen::<i32, i64>(value),
            Ok(i64::from(value))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i32, HugeIntT>(value),
            Ok(huge(i64::from(value)))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i32, f32>(value),
            Ok(value as f32)
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i32, f64>(value),
            Ok(f64::from(value))
        );
    }
    assert!(matches!(
        integer_try_cast_to_fixlen::<i32, DecimalT>(i32::MIN),
        Err(NumericCastError::Unrecoverable)
    ));
    for value in [i32::MIN, i32::MAX, 0, 9, 10, 99, -100, 100] {
        assert_eq!(
            integer_try_cast_to_varlen(value).unwrap(),
            value.to_string()
        );
    }
}

// C++: src/unit_test/function/cast/integer_cast/integer_cast_ut.cpp:integer_cast1
#[test]
fn integer_cast1() {
    let column: Vec<i32> = (0..VECTOR_SIZE).map(|i| i as i32).collect();
    let (all, out) = cast_int_column::<i32, i8>(&column);
    assert!(!all);
    for (i, value) in out.iter().enumerate() {
        if column[i] <= i8::MAX as i32 {
            assert_eq!(*value, Some(column[i] as i8));
        } else {
            assert_eq!(*value, None);
        }
    }
    let (all, out) = cast_int_column::<i32, i16>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(column[i] as i16));
    }
    let (all, _) = cast_int_column::<i32, i64>(&column);
    assert!(all);
    let (all, _) = cast_int_column::<i32, HugeIntT>(&column);
    assert!(all);
    let (all, _) = cast_int_column::<i32, f32>(&column);
    assert!(all);
    let (all, _) = cast_int_column::<i32, f64>(&column);
    assert!(all);
    assert!(matches!(
        integer_try_cast_to_fixlen::<i32, DecimalT>(1),
        Err(NumericCastError::Unrecoverable)
    ));
    for value in &column {
        assert_eq!(
            integer_try_cast_to_varlen(*value).unwrap(),
            value.to_string()
        );
    }
    assert!(
        bind_integer_cast(LogicalType::Integer, LogicalType::Timestamp)
            .unwrap_err()
            .is_recoverable()
    );
}

// C++: src/unit_test/function/cast/integer_cast/bigint_cast_ut.cpp:bigint_cast0
#[test]
fn bigint_cast0() {
    assert!(matches!(
        integer_try_cast_to_fixlen::<i64, i64>(0),
        Err(NumericCastError::Unrecoverable)
    ));
    for (value, expected) in [
        (i64::MIN, Err(NumericCastError::OutOfRange)),
        (i64::MAX, Err(NumericCastError::OutOfRange)),
        (i64::from(i8::MAX), Ok(i8::MAX)),
        (i64::from(i8::MIN), Ok(i8::MIN)),
        (0, Ok(0)),
    ] {
        assert_eq!(integer_try_cast_to_fixlen::<i64, i8>(value), expected);
    }
    for (value, expected) in [
        (i64::MIN, Err(NumericCastError::OutOfRange)),
        (i64::MAX, Err(NumericCastError::OutOfRange)),
        (0, Ok(0)),
        (i64::from(i16::MAX), Ok(i16::MAX)),
        (i64::from(i16::MIN), Ok(i16::MIN)),
    ] {
        assert_eq!(integer_try_cast_to_fixlen::<i64, i16>(value), expected);
    }
    for (value, expected) in [
        (i64::MIN, Err(NumericCastError::OutOfRange)),
        (i64::MAX, Err(NumericCastError::OutOfRange)),
        (0, Ok(0)),
        (i64::from(i32::MAX), Ok(i32::MAX)),
        (i64::from(i32::MIN), Ok(i32::MIN)),
    ] {
        assert_eq!(integer_try_cast_to_fixlen::<i64, i32>(value), expected);
    }
    for value in [i64::MIN, i64::MAX, 0] {
        assert_eq!(
            integer_try_cast_to_fixlen::<i64, HugeIntT>(value),
            Ok(huge(value))
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i64, f32>(value),
            Ok(value as f32)
        );
        assert_eq!(
            integer_try_cast_to_fixlen::<i64, f64>(value),
            Ok(value as f64)
        );
    }
    assert!(matches!(
        integer_try_cast_to_fixlen::<i64, DecimalT>(i64::MIN),
        Err(NumericCastError::Unrecoverable)
    ));
    for value in [i64::MIN, i64::MAX, 0, 9, 10, 99, -100, 100] {
        assert_eq!(
            integer_try_cast_to_varlen(value).unwrap(),
            value.to_string()
        );
    }
}

// C++: src/unit_test/function/cast/integer_cast/bigint_cast_ut.cpp:bigint_cast1
#[test]
fn bigint_cast1() {
    let column: Vec<i64> = (0..VECTOR_SIZE).collect();
    let (all, out) = cast_int_column::<i64, i8>(&column);
    assert!(!all);
    for (i, value) in out.iter().enumerate() {
        if column[i] <= i64::from(i8::MAX) {
            assert_eq!(*value, Some(column[i] as i8));
        } else {
            assert_eq!(*value, None);
        }
    }
    let (all, out) = cast_int_column::<i64, i16>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(column[i] as i16));
    }
    let (all, out) = cast_int_column::<i64, i32>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(column[i] as i32));
    }
    let (all, out) = cast_int_column::<i64, HugeIntT>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(HugeIntT::new(0, column[i])));
    }
    let (all, _) = cast_int_column::<i64, f32>(&column);
    assert!(all);
    let (all, _) = cast_int_column::<i64, f64>(&column);
    assert!(all);
    assert!(matches!(
        integer_try_cast_to_fixlen::<i64, DecimalT>(1),
        Err(NumericCastError::Unrecoverable)
    ));
    for value in &column {
        assert_eq!(
            integer_try_cast_to_varlen(*value).unwrap(),
            value.to_string()
        );
    }
    assert!(
        bind_integer_cast(LogicalType::BigInt, LogicalType::Timestamp)
            .unwrap_err()
            .is_recoverable()
    );
}

// C++: src/unit_test/function/cast/integer_cast/hugeint_cast_ut.cpp:hugeint_cast0
#[test]
fn hugeint_cast0() {
    let source = HugeIntT::new(0, 0);
    assert!(matches!(
        integer_try_cast_to_fixlen::<HugeIntT, HugeIntT>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    let huge_source = HugeIntT::new(i64::MAX, i64::MAX);
    assert!(matches!(
        integer_try_cast_to_fixlen::<HugeIntT, i8>(huge_source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        integer_try_cast_to_fixlen::<HugeIntT, i16>(huge_source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        integer_try_cast_to_fixlen::<HugeIntT, i32>(huge_source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        integer_try_cast_to_fixlen::<HugeIntT, i64>(huge_source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        integer_try_cast_to_fixlen::<HugeIntT, f32>(huge_source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        integer_try_cast_to_fixlen::<HugeIntT, f64>(huge_source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        integer_try_cast_to_fixlen::<HugeIntT, DecimalT>(huge_source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        integer_try_cast_to_varlen(huge_source),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/integer_cast/hugeint_cast_ut.cpp:hugeint_cast1
#[test]
fn hugeint_cast1() {
    let source = HugeIntT::new(0, 0);
    for target in [
        LogicalType::TinyInt,
        LogicalType::SmallInt,
        LogicalType::Integer,
        LogicalType::BigInt,
        LogicalType::Float,
        LogicalType::Double,
        LogicalType::Decimal,
        LogicalType::Varchar,
    ] {
        assert!(bind_integer_cast(LogicalType::HugeInt, target).is_ok());
    }
    assert!(
        bind_integer_cast(LogicalType::BigInt, LogicalType::Timestamp)
            .unwrap_err()
            .is_recoverable()
    );
    // Every element cast throws, exactly like the C++ column function.
    assert!(matches!(
        integer_try_cast_to_fixlen::<HugeIntT, i8>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        integer_try_cast_to_varlen(source),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/float/float_cast_ut.cpp:float_cast0
#[test]
fn float_cast0() {
    assert!(matches!(
        float_try_cast_to_fixlen::<f32, f32>(0.0),
        Err(NumericCastError::Unrecoverable)
    ));
    for (value, expected) in [
        (f32::MIN, None),
        (f32::MAX, None),
        (127.0, Some(127i8)),
        (-128.0, Some(-128i8)),
        (0.0, Some(0)),
        (128.0, None),
    ] {
        assert_eq!(float_try_cast_to_fixlen::<f32, i8>(value).ok(), expected);
    }
    for (value, expected) in [
        (f32::MIN, None),
        (f32::MAX, None),
        (0.0, Some(0i16)),
        (32767.0, Some(i16::MAX)),
        (-32768.0, Some(i16::MIN)),
    ] {
        assert_eq!(float_try_cast_to_fixlen::<f32, i16>(value).ok(), expected);
    }
    for (value, expected) in [
        (f32::MIN, None),
        (f32::MAX, None),
        (0.0, Some(0i32)),
        (i32::MAX as f32, None),
        (i32::MIN as f32, Some(i32::MIN)),
    ] {
        assert_eq!(float_try_cast_to_fixlen::<f32, i32>(value).ok(), expected);
    }
    for (value, expected) in [
        (f32::MIN, None),
        (f32::MAX, None),
        (0.0, Some(0i64)),
        (i64::MAX as f32, Some(i64::MAX)),
        (i64::MIN as f32, Some(i64::MIN)),
    ] {
        assert_eq!(float_try_cast_to_fixlen::<f32, i64>(value).ok(), expected);
    }
    assert!(matches!(
        float_try_cast_to_fixlen::<f32, HugeIntT>(f32::MIN),
        Err(NumericCastError::Unrecoverable)
    ));
    for value in [f32::MIN, i32::MAX as f32, 0.0] {
        assert_eq!(
            float_try_cast_to_fixlen::<f32, f64>(value),
            Ok(f64::from(value))
        );
    }
    assert!(matches!(
        float_try_cast_to_fixlen::<f32, DecimalT>(f32::MIN),
        Err(NumericCastError::Unrecoverable)
    ));
    for value in [f32::MIN, f32::MAX, 0.0, 9.0, 10.0, 99.0, -100.0, 100.0] {
        assert_eq!(
            float_try_cast_to_varlen(value),
            format!("{:.6}", f64::from(value))
        );
    }
}

// C++: src/unit_test/function/cast/float/float_cast_ut.cpp:float_cast1
#[test]
fn float_cast1() {
    let column: Vec<f32> = (0..VECTOR_SIZE).map(|i| i as f32).collect();
    let (all, out) = cast_float_column::<f32, i8>(&column);
    assert!(!all);
    for (i, value) in out.iter().enumerate() {
        if column[i] <= 127.0 {
            assert_eq!(*value, Some(column[i] as i8));
        } else {
            assert_eq!(*value, None);
        }
    }
    let (all, out) = cast_float_column::<f32, i16>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(column[i] as i16));
    }
    let (all, _) = cast_float_column::<f32, i32>(&column);
    assert!(all);
    let (all, _) = cast_float_column::<f32, i64>(&column);
    assert!(all);
    assert!(matches!(
        float_try_cast_to_fixlen::<f32, HugeIntT>(1.0),
        Err(NumericCastError::Unrecoverable)
    ));
    let (all, out) = cast_float_column::<f32, f64>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(f64::from(column[i])));
    }
    for value in &column {
        assert_eq!(
            float_try_cast_to_varlen(*value),
            format!("{:.6}", f64::from(*value))
        );
    }
    assert!(matches!(
        bind_float_cast(LogicalType::Float, LogicalType::Timestamp),
        Err(CastError::Unrecoverable(_))
    ));
}

// C++: src/unit_test/function/cast/float/double_cast_ut.cpp:double_cast0
#[test]
fn double_cast0() {
    assert!(matches!(
        float_try_cast_to_fixlen::<f64, f64>(0.0),
        Err(NumericCastError::Unrecoverable)
    ));
    for (value, expected) in [
        (f64::MIN, None),
        (f64::MAX, None),
        (127.0, Some(127i8)),
        (-128.0, Some(-128i8)),
        (0.0, Some(0i8)),
        (128.0, None),
    ] {
        assert_eq!(float_try_cast_to_fixlen::<f64, i8>(value).ok(), expected);
    }
    for (value, expected) in [
        (f64::MIN, None),
        (f64::MAX, None),
        (0.0, Some(0i16)),
        (32767.0, Some(i16::MAX)),
        (-32768.0, Some(i16::MIN)),
    ] {
        assert_eq!(float_try_cast_to_fixlen::<f64, i16>(value).ok(), expected);
    }
    for (value, expected) in [
        (f64::MIN, None),
        (f64::MAX, None),
        (0.0, Some(0i32)),
        (f64::from(i32::MAX), Some(i32::MAX)),
        (f64::from(i32::MIN), Some(i32::MIN)),
    ] {
        assert_eq!(float_try_cast_to_fixlen::<f64, i32>(value).ok(), expected);
    }
    for (value, expected) in [
        (f64::MIN, None),
        (f64::MAX, None),
        (0.0, Some(0i64)),
        (i64::MAX as f64, None),
        (i64::MIN as f64, Some(i64::MIN)),
    ] {
        assert_eq!(float_try_cast_to_fixlen::<f64, i64>(value).ok(), expected);
    }
    assert!(matches!(
        float_try_cast_to_fixlen::<f64, HugeIntT>(f64::MIN),
        Err(NumericCastError::Unrecoverable)
    ));
    for value in [f64::MIN, f64::from(i32::MAX), 0.0] {
        assert_eq!(
            float_try_cast_to_fixlen::<f64, f32>(value),
            Ok(value as f32)
        );
    }
    assert!(matches!(
        float_try_cast_to_fixlen::<f64, DecimalT>(f64::MIN),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/float/double_cast_ut.cpp:double_cast1
#[test]
fn double_cast1() {
    let column: Vec<f64> = (0..VECTOR_SIZE).map(|i| i as f64).collect();
    let (all, out) = cast_float_column::<f64, i8>(&column);
    assert!(!all);
    for (i, value) in out.iter().enumerate() {
        if column[i] <= 127.0 {
            assert_eq!(*value, Some(column[i] as i8));
        } else {
            assert_eq!(*value, None);
        }
    }
    let (all, out) = cast_float_column::<f64, i16>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(column[i] as i16));
    }
    let (all, out) = cast_float_column::<f64, i32>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(column[i] as i32));
    }
    let (all, out) = cast_float_column::<f64, i64>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(column[i] as i64));
    }
    let (all, out) = cast_float_column::<f64, f32>(&column);
    assert!(all);
    for (i, value) in out.iter().enumerate() {
        assert_eq!(*value, Some(column[i] as f32));
    }
    for value in &column {
        assert_eq!(float_try_cast_to_varlen(*value), format!("{value:.6}"));
    }
    assert!(matches!(
        bind_float_cast(LogicalType::Double, LogicalType::Timestamp),
        Err(CastError::Unrecoverable(_))
    ));
}

// C++: src/unit_test/function/cast/decimal/decimal_cast_ut.cpp:decimal_cast0
#[test]
fn decimal_cast0() {
    let source = DecimalT::default();
    assert!(matches!(
        decimal_try_cast_to_fixlen::<i8>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        decimal_try_cast_to_fixlen::<i16>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        decimal_try_cast_to_fixlen::<i32>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        decimal_try_cast_to_fixlen::<i64>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        decimal_try_cast_to_fixlen::<HugeIntT>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        decimal_try_cast_to_fixlen::<f32>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        decimal_try_cast_to_fixlen::<f64>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        decimal_try_cast_to_fixlen::<DecimalT>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        decimal_try_cast_to_varlen(source),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/decimal/decimal_cast_ut.cpp:decimal_cast1
#[test]
fn decimal_cast1() {
    for target in [
        LogicalType::TinyInt,
        LogicalType::SmallInt,
        LogicalType::Integer,
        LogicalType::BigInt,
        LogicalType::HugeInt,
        LogicalType::Float,
        LogicalType::Double,
        LogicalType::Decimal,
        LogicalType::Varchar,
        LogicalType::Timestamp,
    ] {
        assert!(matches!(
            bind_decimal_cast(LogicalType::Decimal, target),
            Err(CastError::Unrecoverable(_))
        ));
    }
}

// C++: src/unit_test/function/cast/varchar_cast_ut.cpp:varchar_cast0
#[test]
fn varchar_cast0() {
    assert_eq!(varchar_try_cast::<bool>("true"), Some(true));
    assert_eq!(varchar_try_cast::<bool>("false"), Some(false));
    assert_eq!(varchar_try_cast::<bool>("falsk"), None);
    assert_eq!(varchar_try_cast::<i8>("-128"), Some(-128));
    assert_eq!(varchar_try_cast::<i8>("127"), Some(127));
    assert_eq!(varchar_try_cast::<i8>("190"), None);
    assert_eq!(varchar_try_cast::<i8>("abc"), None);
}

// C++: src/unit_test/function/cast/varchar_cast_ut.cpp:varchar_cast1
#[test]
#[allow(clippy::excessive_precision)]
fn varchar_cast1() {
    for (text, expected) in [
        ("100", 100i64),
        ("-100", -100),
        ("1000000000000000", 1_000_000_000_000_000),
        ("-1000000000000000", -1_000_000_000_000_000),
    ] {
        assert_eq!(varchar_try_cast::<i64>(text), Some(expected));
    }
    for (text, expected) in [
        ("100.01", 100.01f32),
        ("-100.02", -100.02),
        ("100000.345", 100000.345),
        ("-1000000000.4565544", -1000000000.4565544),
    ] {
        assert_eq!(varchar_try_cast::<f32>(text), Some(expected));
    }
    for (text, expected) in [
        ("100100100.01", 100100100.01f64),
        ("-100.02", -100.02),
        ("100000345345.345", 100000345345.345),
        ("-1000000000345345.4565544", -1000000000345345.4565544),
    ] {
        assert_eq!(varchar_try_cast::<f64>(text), Some(expected));
    }
}

// C++: src/unit_test/function/cast/datetime/date_cast_ut.cpp:date_cast0
#[test]
fn date_cast0() {
    assert!(matches!(
        datetime_try_cast_fixlen::<i8>(crate::DateT::default()),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_varlen(crate::DateT::default()),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_fixlen::<crate::DateTimeT>(crate::DateT::default()),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_fixlen::<crate::TimestampT>(crate::DateT::default()),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_varlen(crate::DateT::default()),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/datetime/date_cast_ut.cpp:date_cast1
#[test]
fn date_cast1() {
    assert!(bind_date_cast(LogicalType::Decimal)
        .unwrap_err()
        .is_unrecoverable());
    let column: Vec<crate::DateT> = (0..VECTOR_SIZE)
        .map(|i| crate::DateT::new(i as i32))
        .collect();
    for (i, value) in column.iter().enumerate() {
        assert_eq!(value.value, i as i32);
    }
    for target in [LogicalType::DateTime, LogicalType::Timestamp] {
        assert_eq!(bind_date_cast(target), Ok(CastOp::Fixed));
        assert!(matches!(
            datetime_try_cast_fixlen::<crate::DateTimeT>(crate::DateT::default()),
            Err(NumericCastError::Unrecoverable)
        ));
    }
    assert_eq!(bind_date_cast(LogicalType::Varchar), Ok(CastOp::Varlen));
    assert!(matches!(
        datetime_try_cast_varlen(crate::DateT::default()),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/datetime/datetime_cast_ut.cpp:datetime_cast0
#[test]
fn datetime_cast0() {
    let source = crate::DateTimeT::default();
    assert!(matches!(
        datetime_try_cast_fixlen::<i8>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_varlen(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_fixlen::<crate::DateT>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_fixlen::<crate::TimeT>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_fixlen::<crate::TimestampT>(source),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/datetime/datetime_cast_ut.cpp:datetime_cast1
#[test]
fn datetime_cast1() {
    assert!(
        bind_temporal_cast(LogicalType::DateTime, LogicalType::Decimal)
            .unwrap_err()
            .is_unrecoverable()
    );
    for target in [
        LogicalType::Date,
        LogicalType::Time,
        LogicalType::Timestamp,
        LogicalType::Varchar,
    ] {
        assert!(bind_temporal_cast(LogicalType::DateTime, target).is_ok());
    }
}

// C++: src/unit_test/function/cast/datetime/time_cast_ut.cpp:date_cast0
#[test]
fn time_cast0() {
    let source = crate::TimeT::default();
    assert!(matches!(
        datetime_try_cast_varlen(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_varlen(source),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/datetime/time_cast_ut.cpp:date_cast1
#[test]
fn time_cast1() {
    assert!(bind_temporal_cast(LogicalType::Time, LogicalType::Decimal)
        .unwrap_err()
        .is_unrecoverable());
    assert_eq!(
        bind_temporal_cast(LogicalType::Time, LogicalType::Varchar),
        Ok(CastOp::Varlen)
    );
    let column: Vec<crate::TimeT> = (0..VECTOR_SIZE)
        .map(|i| crate::TimeT::new(i as i32))
        .collect();
    for (i, value) in column.iter().enumerate() {
        assert_eq!(value.value, i as i32);
    }
    assert!(matches!(
        datetime_try_cast_varlen(crate::TimeT::default()),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/datetime/timestamp_cast_ut.cpp:datetime_cast0
#[test]
fn timestamp_cast0() {
    let source = crate::TimestampT::default();
    assert!(matches!(
        datetime_try_cast_fixlen::<i8>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_varlen(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_fixlen::<crate::DateT>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_fixlen::<crate::TimeT>(source),
        Err(NumericCastError::Unrecoverable)
    ));
    assert!(matches!(
        datetime_try_cast_fixlen::<crate::DateTimeT>(source),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/datetime/timestamp_cast_ut.cpp:datetime_cast1
#[test]
fn timestamp_cast1() {
    assert!(
        bind_temporal_cast(LogicalType::Timestamp, LogicalType::Decimal)
            .unwrap_err()
            .is_unrecoverable()
    );
    for target in [
        LogicalType::Date,
        LogicalType::Time,
        LogicalType::DateTime,
        LogicalType::Varchar,
    ] {
        assert!(bind_temporal_cast(LogicalType::Timestamp, target).is_ok());
    }
}

// C++: src/unit_test/function/cast/datetime/interval_cast_ut.cpp:date_cast0
#[test]
fn interval_cast0() {
    assert!(matches!(
        datetime_try_cast_varlen(crate::IntervalT::default()),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/datetime/interval_cast_ut.cpp:date_cast1
#[test]
fn interval_cast1() {
    assert!(
        bind_temporal_cast(LogicalType::Interval, LogicalType::Decimal)
            .unwrap_err()
            .is_unrecoverable()
    );
    assert_eq!(
        bind_temporal_cast(LogicalType::Interval, LogicalType::Varchar),
        Ok(CastOp::Varlen)
    );
    let column: Vec<crate::IntervalT> = (0..VECTOR_SIZE)
        .map(|i| crate::IntervalT::new(i as i32))
        .collect();
    for (i, value) in column.iter().enumerate() {
        assert_eq!(value.value, i as i32);
    }
    assert!(matches!(
        datetime_try_cast_varlen(crate::IntervalT::default()),
        Err(NumericCastError::Unrecoverable)
    ));
}

// C++: src/unit_test/function/cast/cast_table_ut.cpp:casttable_boolean
#[test]
fn casttable_boolean() {
    for target in [
        LogicalType::Boolean,
        LogicalType::TinyInt,
        LogicalType::SmallInt,
        LogicalType::Integer,
        LogicalType::BigInt,
        LogicalType::HugeInt,
        LogicalType::Float,
        LogicalType::Double,
        LogicalType::Decimal,
        LogicalType::Varchar,
        LogicalType::Date,
        LogicalType::Time,
        LogicalType::DateTime,
        LogicalType::Timestamp,
        LogicalType::Interval,
        LogicalType::Uuid,
        LogicalType::Array,
        LogicalType::Tuple,
        LogicalType::Mixed,
        LogicalType::Embedding(0),
        LogicalType::RowID,
        LogicalType::Null,
        LogicalType::Missing,
        LogicalType::Invalid,
    ] {
        match target {
            LogicalType::Boolean => assert_eq!(cast_cost(LogicalType::Boolean, target), 0),
            LogicalType::Varchar => assert_eq!(cast_cost(LogicalType::Boolean, target), 100),
            _ => assert_eq!(cast_cost(LogicalType::Boolean, target), -1),
        }
    }
}

// C++: src/unit_test/function/cast/embedding_cast_ut.cpp:embedding_cast1
#[test]
fn embedding_cast1() {
    assert!(matches!(
        bind_embedding_cast(&dt(LogicalType::Decimal), &dt(LogicalType::Decimal)),
        Err(CastError::Recoverable(_))
    ));

    let source_info = EmbeddingInfo::make(EmbeddingDataType::Float, 16).unwrap();
    let source = DataType::with_info(LogicalType::Embedding(16), TypeInfo::Embedding(source_info));
    let rows: Vec<Vec<f32>> = (0..VECTOR_SIZE)
        .map(|i| (0..16).map(|j| i as f32 + j as f32 + 0.5).collect())
        .collect();
    assert_eq!(rows[0], (0..16).map(|j| j as f32 + 0.5).collect::<Vec<_>>());

    let target_info = EmbeddingInfo::make(EmbeddingDataType::Double, 16).unwrap();
    let target = DataType::with_info(LogicalType::Embedding(16), TypeInfo::Embedding(target_info));
    assert_eq!(bind_embedding_cast(&source, &target), Ok(CastOp::Fixed));
    let converted = embedding_try_cast_f32_to_f64(&rows[0]);
    let expected: Vec<f64> = (0..16).map(|j| j as f64 + 0.5).collect();
    assert_eq!(converted, expected);
}
