use super::*;

#[test]
fn widths() {
    assert_eq!(LogicalType::Integer.fixed_width(), Some(4));
    assert_eq!(LogicalType::BigInt.fixed_width(), Some(8));
    assert_eq!(LogicalType::Embedding(3).fixed_width(), Some(12));
    assert!(LogicalType::Varchar.is_variable_length());
    assert!(LogicalType::Embedding(1).fixed_width().is_some());
}

// C++: src/unit_test/parser/type/data_type_ut.cpp:GetTypeName
#[test]
fn data_type_get_type_name() {
    let cases = [
        (LogicalType::Boolean, "Boolean"),
        (LogicalType::TinyInt, "TinyInt"),
        (LogicalType::SmallInt, "SmallInt"),
        (LogicalType::Integer, "Integer"),
        (LogicalType::BigInt, "BigInt"),
        (LogicalType::HugeInt, "HugeInt"),
        (LogicalType::Float, "Float"),
        (LogicalType::Double, "Double"),
        (LogicalType::Decimal, "Decimal"),
        (LogicalType::Varchar, "Varchar"),
        (LogicalType::Date, "Date"),
        (LogicalType::Time, "Time"),
        (LogicalType::DateTime, "DateTime"),
        (LogicalType::Timestamp, "Timestamp"),
        (LogicalType::Interval, "Interval"),
        (LogicalType::Array, "Array"),
        (LogicalType::Tuple, "Tuple"),
        (LogicalType::Uuid, "UUID"),
        (LogicalType::Embedding(0), "Embedding"),
        (LogicalType::RowID, "RowID"),
        (LogicalType::Null, "Null"),
        (LogicalType::Missing, "Missing"),
        (LogicalType::Invalid, "Invalid"),
    ];
    for (logical_type, name) in cases {
        assert_eq!(DataType::new(logical_type).to_string(), name);
    }
    // Geography (Point/Line/LineSegment/Box/Circle) is excluded by project
    // decision, so those rows are not asserted here.
}

// C++: src/unit_test/parser/type/data_type_ut.cpp:TypeToString
#[test]
fn data_type_type_to_string() {
    assert_eq!(LogicalType::scalar_type_name::<bool>(), "Boolean");
    assert_eq!(LogicalType::scalar_type_name::<i8>(), "TinyInt");
    assert_eq!(LogicalType::scalar_type_name::<i16>(), "SmallInt");
    assert_eq!(LogicalType::scalar_type_name::<i32>(), "Integer");
    assert_eq!(LogicalType::scalar_type_name::<i64>(), "BigInt");
    assert_eq!(LogicalType::scalar_type_name::<HugeIntT>(), "HugeInt");
    assert_eq!(LogicalType::scalar_type_name::<f32>(), "Float");
    assert_eq!(LogicalType::scalar_type_name::<f64>(), "Double");
    assert_eq!(LogicalType::scalar_type_name::<DecimalT>(), "Decimal");
    assert_eq!(LogicalType::scalar_type_name::<String>(), "Varchar");
    assert_eq!(LogicalType::scalar_type_name::<DateT>(), "Date");
    assert_eq!(LogicalType::scalar_type_name::<TimeT>(), "Time");
    assert_eq!(LogicalType::scalar_type_name::<DateTimeT>(), "DateTime");
    assert_eq!(LogicalType::scalar_type_name::<TimestampT>(), "Timestamp");
    assert_eq!(LogicalType::scalar_type_name::<IntervalT>(), "Interval");
    assert_eq!(LogicalType::scalar_type_name::<UuidT>(), "UUID");
}

// C++: src/unit_test/parser/type/null_value_ut.cpp:null_value_test1
#[test]
fn null_value_test1() {
    assert!(!bool::null_value());
    assert_eq!(i8::null_value(), i8::MIN);
    assert_eq!(i16::null_value(), i16::MIN);
    assert_eq!(i32::null_value(), i32::MIN);
    assert_eq!(i64::null_value(), i64::MIN);
    let huge = HugeIntT::null_value();
    assert_eq!(huge.lower, i64::MIN);
    assert_eq!(huge.upper, i64::MIN);
    assert_eq!(f32::null_value(), f32::NEG_INFINITY);
    assert_eq!(f64::null_value(), f64::NEG_INFINITY);
    let decimal = DecimalT::null_value();
    assert_eq!(decimal.value, i128::MIN);
    assert_eq!(DateT::null_value().value, i32::MIN);
    assert_eq!(TimeT::null_value().value, i32::MIN);
    assert_eq!(DateTimeT::null_value().date, i32::MIN);
    assert_eq!(DateTimeT::null_value().time, i32::MIN);
    assert_eq!(TimestampT::null_value().date, i32::MIN);
    assert_eq!(TimestampT::null_value().time, i32::MIN);
    let interval = IntervalT::null_value();
    assert_eq!(interval.unit, TimeUnit::Invalid);
    assert_eq!(interval.value, i32::MIN);
    assert_eq!(MixedT::null_value().value_type(), MixedValueType::Null);
}

// C++: src/unit_test/parser/type/complex/uuid_type_ut.cpp:Uuid
#[test]
fn uuid() {
    let uuid_str = *b"aabbccddeeffgghh";
    let mut uuid1 = UuidT::new();
    uuid1.set(&uuid_str);
    assert_eq!(uuid1.to_string_value(), "aabbccddeeffgghh");

    // Copy construction / assignment.
    let uuid2 = uuid1;
    assert_eq!(uuid2.to_string_value(), "aabbccddeeffgghh");
    let mut uuid3 = UuidT::new();
    assert_eq!(uuid3.to_string_value(), "");
    uuid3 = uuid2;
    assert_eq!(uuid3.to_string_value(), "aabbccddeeffgghh");

    // Rust moves do not reset the source (the C++ move-reset assertions are
    // ownership semantics rather than value semantics).
    let uuid5 = uuid3;
    assert_eq!(uuid5.to_string_value(), "aabbccddeeffgghh");
    assert_eq!(uuid1, uuid5);

    let mut uuid5 = uuid5;
    uuid5.reset();
    assert_eq!(uuid5.to_string_value(), "");
}

// C++: src/unit_test/parser/type/info/decimal_info_ut.cpp:decimal_info_A
#[test]
fn decimal_info_a() {
    assert!(DecimalInfo::make(39, 39).is_err());
    assert!(DecimalInfo::make(38, 39).is_err());
    let info = DecimalInfo::make(38, 38).unwrap();
    assert_eq!(info.scale(), 38);
    assert_eq!(info.precision(), 38);
    assert_eq!(info.size(), 16);
    assert_eq!(
        DataType::with_info(LogicalType::Decimal, TypeInfo::Decimal(info)).to_string(),
        "Decimal(decimal(38, 38))"
    );
}

// C++: src/unit_test/parser/type/info/embedding_info_ut.cpp:embedding_info_A
#[test]
fn embedding_info_a() {
    assert!(EmbeddingInfo::make(EmbeddingDataType::Float, PARSER_EMBEDDING_LIMIT + 1).is_err());
    let info = EmbeddingInfo::make(EmbeddingDataType::Bit, 256).unwrap();
    assert_eq!(info.size(), 32);
    assert_eq!(info.dimension(), 256);
    assert_eq!(info.data_type(), EmbeddingDataType::Bit);

    let info = EmbeddingInfo::make(EmbeddingDataType::Int64, PARSER_EMBEDDING_LIMIT).unwrap();
    assert_eq!(info.size(), PARSER_EMBEDDING_LIMIT * 8);
    assert_eq!(info.dimension(), PARSER_EMBEDDING_LIMIT);
    assert_eq!(info.data_type(), EmbeddingDataType::Int64);
}
/// `src/unit_test/parser/type/heterogeneous/base_mixed_type_ut.cpp::BaseMixedTypeTest/GetTypeName`.
#[test]
fn mixed_value_type_names_match_the_reference() {
    for (ty, name) in [
        (MixedValueType::Invalid, "Invalid"),
        (MixedValueType::Integer, "Integer"),
        (MixedValueType::LongStr, "Long String"),
        (MixedValueType::ShortStr, "Short String"),
        (MixedValueType::Tuple, "Tuple"),
        (MixedValueType::Array, "Array"),
        (MixedValueType::Null, "Null"),
        (MixedValueType::Missing, "Missing"),
        (MixedValueType::Dummy, "Dummy"),
    ] {
        assert_eq!(ty.type_name(), name);
    }
}
/// `src/unit_test/parser/type/heterogeneous/mixed_type_ut.cpp::mixed_integer`.
#[test]
fn mixed_integer_value_and_clone() {
    let mut a = MixedT::make_integer(10);
    assert_eq!(a.value_type(), MixedValueType::Integer);
    assert_eq!(a.as_integer(), Some(10));
    let b = a.clone();
    a.value = MixedValue::Integer(11);
    assert_eq!(a.as_integer(), Some(11));
    assert_eq!(b.as_integer(), Some(10));
}

/// `mixed_type_ut.cpp::mixed_float`.
#[test]
fn mixed_float_value() {
    let v = MixedT::make_float(3.25);
    assert_eq!(v.value_type(), MixedValueType::Float);
    assert_eq!(v.as_float(), Some(3.25));
}

/// `mixed_type_ut.cpp::mixed_short_str`: the 14-byte inline boundary and
/// `Reset`.
#[test]
fn mixed_short_string_boundary() {
    let v = MixedT::make_string("Hello");
    assert_eq!(v.value_type(), MixedValueType::ShortStr);
    assert_eq!(v.as_text(), Some("Hello"));

    let v = MixedT::make_string("Hello a World!");
    assert_eq!(v.as_text().unwrap().len(), 14);
    assert_eq!(v.value_type(), MixedValueType::ShortStr);

    let mut v = v;
    v.reset();
    assert_eq!(v.value_type(), MixedValueType::Invalid);
}

/// `mixed_type_ut.cpp::mixed_long_str`.
#[test]
fn mixed_long_string() {
    let v = MixedT::make_string("Hello the world");
    assert_eq!(v.value_type(), MixedValueType::LongStr);
    assert_eq!(v.as_text(), Some("Hello the world"));
}

/// `mixed_type_ut.cpp::mixed_null` / `mixed_miss`.
#[test]
fn mixed_null_and_missing_tags() {
    assert_eq!(MixedT::make_null().value_type(), MixedValueType::Null);
    assert_eq!(MixedT::make_missing().value_type(), MixedValueType::Missing);
}

/// `mixed_type_ut.cpp::mixed_tuple1` / `mixed_array1`: nesting and rendering.
#[test]
fn mixed_tuple_and_array_nest() {
    let tuple = MixedT::make_tuple(vec![MixedT::make_integer(1), MixedT::make_string("abc")]);
    assert_eq!(tuple.value_type(), MixedValueType::Tuple);
    assert_eq!(tuple.text(), "[1,abc]");

    let array = MixedT::make_array(vec![tuple.clone(), MixedT::make_float(0.5)]);
    assert_eq!(array.value_type(), MixedValueType::Array);
    assert_eq!(array.text(), "[[1,abc],0.5]");
}
/// `mixed_type_ut.cpp::mixed_tuple2`: a 7-slot named tuple with a nested
/// tuple under key6.
#[test]
fn mixed_named_tuple_matches_the_reference() {
    let mut tuple = MixedT::make_tuple_with_count(7).unwrap();
    assert_eq!(tuple.value_type(), MixedValueType::Tuple);
    assert_eq!(tuple.slot_count(), Some(7));
    // Inserting into a tuple through the array API is an error.
    assert!(tuple.insert_into_array(0, MixedT::make_integer(1)).is_err());

    tuple
        .insert_into_tuple("key1", MixedT::make_integer(100))
        .unwrap();
    tuple
        .insert_into_tuple("key2", MixedT::make_float(1.1))
        .unwrap();
    tuple
        .insert_into_tuple("key3", MixedT::make_string("Hello World !!"))
        .unwrap();
    tuple
        .insert_into_tuple("key4", MixedT::make_string("Hello World Hello World"))
        .unwrap();
    tuple
        .insert_into_tuple("key5", MixedT::make_null())
        .unwrap();

    assert_eq!(
        tuple.get_from_tuple("key1").unwrap().as_integer(),
        Some(100)
    );
    assert_eq!(tuple.get_from_tuple("key2").unwrap().as_float(), Some(1.1));
    assert_eq!(
        tuple.get_from_tuple("key3").unwrap().value_type(),
        MixedValueType::ShortStr
    );
    assert_eq!(
        tuple.get_from_tuple("key4").unwrap().value_type(),
        MixedValueType::LongStr
    );
    assert_eq!(
        tuple.get_from_tuple("key5").unwrap().value_type(),
        MixedValueType::Null
    );

    let mut key6 = MixedT::make_tuple_with_count(5).unwrap();
    key6.insert_into_tuple("key61", MixedT::make_integer(200))
        .unwrap();
    key6.insert_into_tuple("key62", MixedT::make_float(2.2))
        .unwrap();
    key6.insert_into_tuple("key63", MixedT::make_string("Hello"))
        .unwrap();
    key6.insert_into_tuple("key64", MixedT::make_missing())
        .unwrap();
    key6.insert_into_tuple("key65", MixedT::make_null())
        .unwrap();
    tuple.insert_into_tuple("key6", key6).unwrap();
    let nested = tuple.get_from_tuple("key6").unwrap();
    assert_eq!(nested.value_type(), MixedValueType::Tuple);
    assert_eq!(
        nested.get_from_tuple("key61").unwrap().as_integer(),
        Some(200)
    );
    // A full tuple rejects further inserts.
    tuple
        .insert_into_tuple("key7", MixedT::make_integer(1))
        .unwrap();
    assert!(tuple
        .insert_into_tuple("key8", MixedT::make_integer(1))
        .is_err());
}

/// `mixed_type_ut.cpp::mixed_tuple3`: duplicate keys, overflow and a
/// zero-capacity tuple are errors.
#[test]
fn mixed_tuple_errors_match_the_reference() {
    assert!(MixedT::make_tuple_with_count(0).is_err());
    let mut tuple = MixedT::make_tuple_with_count(3).unwrap();
    tuple
        .insert_into_tuple("key1key1", MixedT::make_integer(300))
        .unwrap();
    assert!(tuple
        .insert_into_tuple("key1key1", MixedT::make_integer(400))
        .is_err());
    tuple
        .insert_into_tuple("key1key1key1key1key1key2", MixedT::make_string("ABC"))
        .unwrap();
    assert_eq!(
        tuple
            .get_from_tuple("key1key1key1key1key1key2")
            .unwrap()
            .as_text(),
        Some("ABC")
    );
    assert!(tuple
        .insert_into_tuple("key1key1key1key1key1key2", MixedT::make_integer(900))
        .is_err());
    tuple
        .insert_into_tuple(
            "key1key1key1key1key1key3",
            MixedT::make_string("ABCABCABCABCABCABCABCABCABC"),
        )
        .unwrap();
    assert_eq!(
        tuple
            .get_from_tuple("key1key1key1key1key1key3")
            .unwrap()
            .value_type(),
        MixedValueType::LongStr
    );
    assert!(tuple
        .insert_into_tuple("keyX", MixedT::make_string("ABC"))
        .is_err());
}

/// `mixed_type_ut.cpp::mixed_array1`: positional slots and bounds checks.
#[test]
fn mixed_array_matches_the_reference() {
    let mut array = MixedT::make_array_with_count(7).unwrap();
    assert_eq!(array.value_type(), MixedValueType::Array);
    assert_eq!(array.slot_count(), Some(7));
    // Inserting into an array through the tuple API is an error.
    assert!(array
        .insert_into_tuple("key1", MixedT::make_integer(10))
        .is_err());

    array
        .insert_into_array(0, MixedT::make_integer(300))
        .unwrap();
    array.insert_into_array(1, MixedT::make_float(1.5)).unwrap();
    array
        .insert_into_array(2, MixedT::make_string("HappyHalloween"))
        .unwrap();
    array
        .insert_into_array(3, MixedT::make_string("HappyHalloween OK"))
        .unwrap();
    array.insert_into_array(4, MixedT::make_null()).unwrap();

    assert_eq!(array.get_by_index(0).unwrap().as_integer(), Some(300));
    assert_eq!(array.get_by_index(1).unwrap().as_float(), Some(1.5));
    assert_eq!(
        array.get_by_index(2).unwrap().as_text(),
        Some("HappyHalloween")
    );
    assert_eq!(
        array.get_by_index(3).unwrap().value_type(),
        MixedValueType::LongStr
    );
    assert_eq!(
        array.get_by_index(4).unwrap().value_type(),
        MixedValueType::Null
    );
    assert!(array.get_by_index(5).is_none());
    assert!(array.insert_into_array(7, MixedT::make_integer(1)).is_err());
}

/// `mixed_type_ut.cpp::mixed_array2`: slots 5 and 6 hold a nested tuple and
/// a nested array.
#[test]
fn mixed_array_nests_tuple_and_array() {
    let mut array = MixedT::make_array_with_count(7).unwrap();
    array
        .insert_into_array(0, MixedT::make_integer(300))
        .unwrap();

    let mut tuple5 = MixedT::make_tuple_with_count(5).unwrap();
    tuple5
        .insert_into_tuple("key51", MixedT::make_integer(250))
        .unwrap();
    tuple5
        .insert_into_tuple("key52", MixedT::make_float(2.5))
        .unwrap();
    tuple5
        .insert_into_tuple("key53", MixedT::make_string("ABCDEFGHIJ"))
        .unwrap();
    tuple5
        .insert_into_tuple("key54", MixedT::make_string("ABCDEFGHIJKLMNOPQRST"))
        .unwrap();
    tuple5
        .insert_into_tuple("key55", MixedT::make_null())
        .unwrap();
    array.insert_into_array(5, tuple5).unwrap();

    let mut nested = MixedT::make_array_with_count(5).unwrap();
    nested
        .insert_into_array(0, MixedT::make_integer(3000))
        .unwrap();
    nested
        .insert_into_array(1, MixedT::make_float(1.5))
        .unwrap();
    nested
        .insert_into_array(2, MixedT::make_string("MNOPQRSTUVWXYZ"))
        .unwrap();
    nested
        .insert_into_array(3, MixedT::make_string("LMNOPQRSTUVWXYZ"))
        .unwrap();
    nested.insert_into_array(4, MixedT::make_null()).unwrap();
    array.insert_into_array(6, nested).unwrap();

    let t = array.get_by_index(5).unwrap();
    assert_eq!(t.value_type(), MixedValueType::Tuple);
    assert_eq!(t.slot_count(), Some(5));
    assert_eq!(t.get_from_tuple("key51").unwrap().as_integer(), Some(250));
    assert_eq!(
        t.get_from_tuple("key54").unwrap().value_type(),
        MixedValueType::LongStr
    );

    let a = array.get_by_index(6).unwrap();
    assert_eq!(a.value_type(), MixedValueType::Array);
    assert_eq!(a.slot_count(), Some(5));
    assert_eq!(a.get_by_index(0).unwrap().as_integer(), Some(3000));
    assert_eq!(
        a.get_by_index(3).unwrap().value_type(),
        MixedValueType::LongStr
    );
}

/// `mixed_type_ut.cpp::mixed_array3`: inserts overwrite the slot; bad
/// indices and a zero capacity are errors.
#[test]
fn mixed_array_overwrites_and_bounds() {
    let mut array = MixedT::make_array_with_count(2).unwrap();
    array
        .insert_into_array(0, MixedT::make_integer(300))
        .unwrap();
    array
        .insert_into_array(0, MixedT::make_string("XXXXXXXXXXXXXXXXXXXXXXXX"))
        .unwrap();
    assert_eq!(
        array.get_by_index(0).unwrap().value_type(),
        MixedValueType::LongStr
    );
    array.insert_into_array(0, MixedT::make_float(4.3)).unwrap();
    assert_eq!(array.get_by_index(0).unwrap().as_float(), Some(4.3));
    array.insert_into_array(1, MixedT::make_float(1.5)).unwrap();
    assert_eq!(array.get_by_index(1).unwrap().as_float(), Some(1.5));
    assert!(array.insert_into_array(2, MixedT::make_float(1.5)).is_err());
    assert!(MixedT::make_array_with_count(0).is_err());
}
/// `mixed_type_ut.cpp::mixed_tuple1`: the seven-slot tuple with nested
/// tuple and array values copied in.
#[test]
fn mixed_tuple1_matches_the_reference() {
    let mut tuple = MixedT::make_tuple_with_count(7).unwrap();
    tuple
        .insert_into_tuple("key1", MixedT::make_integer(100))
        .unwrap();
    tuple
        .insert_into_tuple("key2", MixedT::make_float(1.1))
        .unwrap();
    tuple
        .insert_into_tuple("key3", MixedT::make_string("Hello World !!"))
        .unwrap();
    tuple
        .insert_into_tuple("key4", MixedT::make_string("Hello World Hello World"))
        .unwrap();
    tuple
        .insert_into_tuple("key5", MixedT::make_null())
        .unwrap();

    let mut key6 = MixedT::make_tuple_with_count(5).unwrap();
    key6.insert_into_tuple("key61", MixedT::make_integer(200))
        .unwrap();
    key6.insert_into_tuple("key62", MixedT::make_float(2.2))
        .unwrap();
    key6.insert_into_tuple("key63", MixedT::make_string("Hello"))
        .unwrap();
    key6.insert_into_tuple("key64", MixedT::make_missing())
        .unwrap();
    key6.insert_into_tuple("key65", MixedT::make_null())
        .unwrap();
    tuple.copy_into_tuple("key6", &key6).unwrap();

    let mut key7 = MixedT::make_array_with_count(5).unwrap();
    key7.insert_into_array(0, MixedT::make_integer(4300))
        .unwrap();
    key7.insert_into_array(1, MixedT::make_float(5.5)).unwrap();
    key7.insert_into_array(2, MixedT::make_string("FunnyHalloween"))
        .unwrap();
    key7.insert_into_array(3, MixedT::make_string("FunnyHalloween OK"))
        .unwrap();
    key7.insert_into_array(4, MixedT::make_null()).unwrap();
    tuple.copy_into_tuple("key7", &key7).unwrap();

    // The copied source is unchanged.
    assert_eq!(key7.value_type(), MixedValueType::Array);
    assert_eq!(key7.slot_count(), Some(5));

    assert_eq!(tuple.slot_count(), Some(7));
    assert_eq!(
        tuple.get_from_tuple("key1").unwrap().as_integer(),
        Some(100)
    );
    assert_eq!(tuple.get_from_tuple("key2").unwrap().as_float(), Some(1.1));
    assert_eq!(
        tuple.get_from_tuple("key3").unwrap().value_type(),
        MixedValueType::ShortStr
    );
    assert_eq!(
        tuple.get_from_tuple("key4").unwrap().value_type(),
        MixedValueType::LongStr
    );
    assert_eq!(
        tuple.get_from_tuple("key5").unwrap().value_type(),
        MixedValueType::Null
    );
    assert_eq!(
        tuple.get_from_tuple("key6").unwrap().value_type(),
        MixedValueType::Tuple
    );
    assert_eq!(
        tuple.get_from_tuple("key7").unwrap().value_type(),
        MixedValueType::Array
    );
    assert_eq!(
        tuple
            .get_from_tuple("key7")
            .unwrap()
            .get_by_index(2)
            .unwrap()
            .as_text(),
        Some("FunnyHalloween")
    );
}

// C++: src/unit_test/parser/type/data_type_ut.cpp:Serialize
#[test]
fn data_type_serialize() {
    let boolean = DataType::new(LogicalType::Boolean);
    let json = boolean.to_json().expect("boolean serializes");
    assert_eq!(json.compact(), r#"{"data_type":0}"#);
    assert_eq!(DataType::from_json(&json), Some(boolean));

    // A truncated/invalid object is rejected.
    assert_eq!(
        DataType::from_json(&crate::json::Json::Obj(Vec::new())),
        None
    );
}

// C++: src/unit_test/parser/type/data_type_ut.cpp:ReadWrite
#[test]
fn data_type_read_write() {
    let decimal = DecimalInfo::make(38, 3).expect("decimal(38,3)");
    let embedding =
        EmbeddingInfo::make(EmbeddingDataType::Float, 256).expect("embedding(float,256)");
    let types = [
        DataType::new(LogicalType::TinyInt),
        DataType::new(LogicalType::Float),
        DataType::new(LogicalType::Tuple),
        DataType::with_info(LogicalType::Decimal, TypeInfo::Decimal(decimal)),
        DataType::with_info(LogicalType::Embedding(256), TypeInfo::Embedding(embedding)),
    ];

    for data_type in types {
        let json = data_type.to_json().expect("data type serializes");
        let bytes = json.compact().into_bytes();
        let text = std::str::from_utf8(&bytes).expect("JSON is UTF-8");
        let parsed = crate::json::parse(text).expect("serialized JSON parses");
        let restored = DataType::from_json(&parsed).expect("data type deserializes");
        assert_eq!(restored, data_type);
    }
}
