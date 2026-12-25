use super::*;

const ROW_COUNT: usize = 8192;

/// C++: `AddFunctionsTest.add_func` (`add_functions_ut.cpp:56`).
#[test]
#[allow(clippy::approx_constant)]
fn add_func() {
    let set = ScalarFunctionSet::add_function_set();
    assert_eq!(set.name, "+");

    // `GetMostMatchFunction(inputs).ToString()` for every overload the
    // reference asserts.
    let resolve = |args: &[ScalarType]| {
        set.most_match_function(args)
            .unwrap_or_else(|| panic!("no overload for {args:?}"))
            .to_string()
    };
    assert_eq!(
        resolve(&[ScalarType::TinyInt, ScalarType::TinyInt]),
        "+(TinyInt, TinyInt)->TinyInt"
    );
    assert_eq!(
        resolve(&[ScalarType::SmallInt, ScalarType::SmallInt]),
        "+(SmallInt, SmallInt)->SmallInt"
    );
    assert_eq!(
        resolve(&[ScalarType::Integer, ScalarType::Integer]),
        "+(Integer, Integer)->Integer"
    );
    assert_eq!(
        resolve(&[ScalarType::BigInt, ScalarType::BigInt]),
        "+(BigInt, BigInt)->BigInt"
    );
    assert_eq!(
        resolve(&[ScalarType::Float, ScalarType::Float]),
        "+(Float, Float)->Float"
    );
    assert_eq!(
        resolve(&[ScalarType::Double, ScalarType::Double]),
        "+(Double, Double)->Double"
    );
    assert_eq!(
        resolve(&[ScalarType::Decimal, ScalarType::Decimal]),
        "+(Decimal, Decimal)->Decimal"
    );
    assert_eq!(
        resolve(&[ScalarType::DateTime, ScalarType::Interval]),
        "+(DateTime, Interval)->DateTime"
    );
    assert_eq!(
        resolve(&[ScalarType::Interval, ScalarType::DateTime]),
        "+(Interval, DateTime)->DateTime"
    );
    assert_eq!(
        resolve(&[ScalarType::Timestamp, ScalarType::Interval]),
        "+(Timestamp, Interval)->Timestamp"
    );
    assert_eq!(
        resolve(&[ScalarType::Interval, ScalarType::Timestamp]),
        "+(Interval, Timestamp)->Timestamp"
    );
    assert_eq!(
        resolve(&[ScalarType::Mixed, ScalarType::BigInt]),
        "+(Heterogeneous, BigInt)->Heterogeneous"
    );
    assert_eq!(
        resolve(&[ScalarType::BigInt, ScalarType::Mixed]),
        "+(BigInt, Heterogeneous)->Heterogeneous"
    );
    assert_eq!(
        resolve(&[ScalarType::Mixed, ScalarType::Double]),
        "+(Heterogeneous, Double)->Heterogeneous"
    );
    assert_eq!(
        resolve(&[ScalarType::Double, ScalarType::Mixed]),
        "+(Double, Heterogeneous)->Heterogeneous"
    );

    // TinyInt: the reference appends `(i8)i`, then expects NULL exactly
    // when `(i16)(i8)i * 2` does not fit in i8.
    let tiny_values: Vec<Option<i8>> = (0..ROW_COUNT).map(|i| Some(i as i8)).collect();
    for (i, value) in tiny_values.iter().enumerate() {
        assert_eq!(*value, Some(i as i8), "TinyInt input row {i}");
    }
    let input = TypedColumn::TinyInt(tiny_values);
    assert_eq!(input.scalar_type(), ScalarType::TinyInt);
    let result = add(&input, &input).unwrap();
    assert_eq!(result.scalar_type(), ScalarType::TinyInt);
    let TypedColumn::TinyInt(out) = &result else {
        unreachable!()
    };
    for (i, got) in out.iter().enumerate() {
        let res = i16::from(i as i8) * 2;
        if res < i16::from(i8::MIN) || res > i16::from(i8::MAX) {
            assert_eq!(*got, None, "TinyInt row {i} must be NULL");
        } else {
            assert_eq!(*got, Some(res as i8), "TinyInt row {i}");
        }
    }

    // SmallInt.
    let small_values: Vec<Option<i16>> = (0..ROW_COUNT).map(|i| Some(i as i16)).collect();
    for (i, value) in small_values.iter().enumerate() {
        assert_eq!(*value, Some(i as i16), "SmallInt input row {i}");
    }
    let input = TypedColumn::SmallInt(small_values);
    let result = add(&input, &input).unwrap();
    assert_eq!(result.scalar_type(), ScalarType::SmallInt);
    let TypedColumn::SmallInt(out) = &result else {
        unreachable!()
    };
    for (i, got) in out.iter().enumerate() {
        let res = i32::from(i as i16) * 2;
        if res < i32::from(i16::MIN) || res > i32::from(i16::MAX) {
            assert_eq!(*got, None, "SmallInt row {i} must be NULL");
        } else {
            assert_eq!(*got, Some(res as i16), "SmallInt row {i}");
        }
    }

    // Integer.
    let int_values: Vec<Option<i32>> = (0..ROW_COUNT).map(|i| Some(i as i32)).collect();
    for (i, value) in int_values.iter().enumerate() {
        assert_eq!(*value, Some(i as i32), "Integer input row {i}");
    }
    let input = TypedColumn::Integer(int_values);
    let result = add(&input, &input).unwrap();
    assert_eq!(result.scalar_type(), ScalarType::Integer);
    let TypedColumn::Integer(out) = &result else {
        unreachable!()
    };
    for (i, got) in out.iter().enumerate() {
        let res = i64::from(i as i32) * 2;
        if res < i64::from(i32::MIN) || res > i64::from(i32::MAX) {
            assert_eq!(*got, None, "Integer row {i} must be NULL");
        } else {
            assert_eq!(*got, Some(res as i32), "Integer row {i}");
        }
    }

    // BigInt.
    let big_values: Vec<Option<i64>> = (0..ROW_COUNT).map(|i| Some(i as i64)).collect();
    for (i, value) in big_values.iter().enumerate() {
        assert_eq!(*value, Some(i as i64), "BigInt input row {i}");
    }
    let input = TypedColumn::BigInt(big_values);
    let result = add(&input, &input).unwrap();
    assert_eq!(result.scalar_type(), ScalarType::BigInt);
    let TypedColumn::BigInt(out) = &result else {
        unreachable!()
    };
    for (i, got) in out.iter().enumerate() {
        let res = (i as i64).checked_mul(2);
        assert_eq!(*got, res, "BigInt row {i}");
    }

    // Float: `std::isinf(res) || std::isnan(res)` -> NULL.
    let float_values: Vec<Option<f32>> = (0..ROW_COUNT).map(|i| Some(i as f32)).collect();
    for (i, value) in float_values.iter().enumerate() {
        assert_eq!(*value, Some(i as f32), "Float input row {i}");
    }
    let input = TypedColumn::Float(float_values);
    let result = add(&input, &input).unwrap();
    assert_eq!(result.scalar_type(), ScalarType::Float);
    let TypedColumn::Float(out) = &result else {
        unreachable!()
    };
    for (i, got) in out.iter().enumerate() {
        let res = i as f32 * 2.0;
        if res.is_infinite() || res.is_nan() {
            assert_eq!(*got, None, "Float row {i} must be NULL");
        } else {
            assert_eq!(*got, Some(res), "Float row {i}");
        }
    }

    // Double.
    let double_values: Vec<Option<f64>> = (0..ROW_COUNT).map(|i| Some(i as f64)).collect();
    for (i, value) in double_values.iter().enumerate() {
        assert_eq!(*value, Some(i as f64), "Double input row {i}");
    }
    let input = TypedColumn::Double(double_values);
    let result = add(&input, &input).unwrap();
    assert_eq!(result.scalar_type(), ScalarType::Double);
    let TypedColumn::Double(out) = &result else {
        unreachable!()
    };
    for (i, got) in out.iter().enumerate() {
        let res = i as f64 * 2.0;
        if res.is_infinite() || res.is_nan() {
            assert_eq!(*got, None, "Double row {i} must be NULL");
        } else {
            assert_eq!(*got, Some(res), "Double row {i}");
        }
    }

    // The cast wraparound is explicit at the boundaries the reference
    // exercises: row 128 stores i8::MIN and row 255 stores -1.
    let TypedColumn::TinyInt(tiny) =
        TypedColumn::TinyInt((0..ROW_COUNT).map(|i| Some(i as i8)).collect())
    else {
        unreachable!()
    };
    assert_eq!(tiny[127], Some(127));
    assert_eq!(tiny[128], Some(-128));
    assert_eq!(tiny[255], Some(-1));
    assert_eq!(tiny.len(), ROW_COUNT);
}

// C++: src/unit_test/function/scalar/current_date_functions_ut.cpp
#[test]
fn current_date_func() {
    let set = ScalarFunctionSet::current_date_function_set();
    assert_eq!(set.name, "current_date");
    let function = set
        .most_match_function(&[])
        .expect("current_date() has no arguments");
    assert_eq!(function.to_string(), "current_date()");
    assert_eq!(function.return_type, ScalarType::Date);
}

// C++: src/unit_test/function/scalar/current_time_functions_ut.cpp
#[test]
fn current_time_func() {
    let set = ScalarFunctionSet::current_time_function_set();
    let function = set
        .most_match_function(&[])
        .expect("current_time() has no arguments");
    assert_eq!(function.to_string(), "current_time()");
    assert_eq!(function.return_type, ScalarType::Time);
}

// C++: src/unit_test/function/scalar/current_timestamp_functions_ut.cpp
#[test]
fn current_timestamp_func() {
    let set = ScalarFunctionSet::current_timestamp_function_set();
    let function = set
        .most_match_function(&[])
        .expect("current_timestamp() has no arguments");
    assert_eq!(function.to_string(), "current_timestamp()");
    assert_eq!(function.return_type, ScalarType::Timestamp);
}

// C++: src/unit_test/function/scalar/epoch_functions_ut.cpp
#[test]
fn epoch_func() {
    let set = ScalarFunctionSet::epoch_function_set();
    assert_eq!(set.name, "epoch");
    for (argument, signature) in [
        (ScalarType::Date, "epoch(Date)->BigInt"),
        (ScalarType::DateTime, "epoch(DateTime)->BigInt"),
        (ScalarType::Timestamp, "epoch(Timestamp)->BigInt"),
    ] {
        let function = set
            .most_match_function(&[argument])
            .unwrap_or_else(|| panic!("no epoch overload for {argument:?}"));
        assert_eq!(function.to_string(), signature);
        assert_eq!(function.return_type, ScalarType::BigInt);
    }
}
