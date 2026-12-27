use super::*;

/// The exact bytes the reference writes for a JSON cell: BSON, outside
/// `{"data": …}`, keys sorted, small integers as `int32`. Measured from a
/// block the reference wrote (`col_14_out`, row 0).
#[test]
fn writes_bson_like_the_reference() {
    let json = parse(r#"{"k":0,"n":[1,2,0],"s":"v0"}"#).unwrap();
    let expected: &[u8] = b">\x00\x00\x00\x03data\x003\x00\x00\x00\x10k\x00\x00\x00\x00\x00\
\x04n\x00\x1a\x00\x00\x00\x100\x00\x01\x00\x00\x00\x101\x00\x02\x00\x00\x00\x102\x00\x00\x00\
\x00\x00\x00\x02s\x00\x03\x00\x00\x00v0\x00\x00\x00";
    assert_eq!(json.to_bson().unwrap(), expected);
    assert_eq!(Json::from_bson(expected), Some(json));
}

/// An integer above `i64::MAX` is kept exact rather than rounded through
/// `f64`, and BSON refuses it (nlohmann's `to_bson` throws there) instead
/// of storing a different number.
#[test]
fn unsigned_beyond_i64_is_exact_and_bson_refuses_it() {
    let big = "18446744073709551615";
    let json = parse(big).unwrap();
    assert_eq!(json, Json::Uint(u64::MAX));
    assert_eq!(json.compact(), big);
    assert_eq!(json.to_bson(), None);

    // A second value that still exceeds `i64::MAX` is refused as well.
    assert_eq!(
        parse("18446744073709551614").unwrap(),
        Json::Uint(u64::MAX - 1)
    );

    // Anything that fits `i64` parses as a signed integer and round-trips
    // through BSON (here past `i32::MAX`, so it is written as `int64`).
    let fits = parse("4294967296").unwrap();
    assert_eq!(fits, Json::Int(4_294_967_296));
    assert_eq!(
        Json::from_bson(&fits.to_bson().unwrap()),
        Some(Json::Int(4_294_967_296))
    );
}

#[test]
fn parses_and_compacts_objects() {
    let text = "{\"key\": \"value\", \"number\": 42}";
    let json = parse(text).unwrap();
    assert_eq!(
        json,
        Json::Obj(vec![
            ("key".to_string(), Json::Str("value".to_string())),
            ("number".to_string(), Json::Int(42)),
        ])
    );
    assert_eq!(json.compact(), "{\"key\":\"value\",\"number\":42}");
    assert_eq!(parse("not json"), None);
}

/// Independent binary16 decoder used only for expected values.
fn expected_f16(bits: u16) -> f32 {
    let sign = if bits >> 15 == 1 { -1.0 } else { 1.0 };
    let exp = ((bits >> 10) & 0x1f) as i32;
    let frac = (bits & 0x03ff) as f32 / 1024.0;
    match exp {
        0 => sign * 2f32.powi(-14) * frac,
        0x1f if frac == 0.0 => sign * f32::INFINITY,
        0x1f => f32::NAN,
        _ => sign * 2f32.powi(exp - 15) * (1.0 + frac),
    }
}

fn expected_bf16(bits: u16) -> f32 {
    f32::from_bits(u32::from(bits) << 16)
}

fn write_low_bytes(dst: &mut [u8], value: i64) {
    let bytes = value.to_le_bytes();
    dst.copy_from_slice(&bytes[..dst.len()]);
}

/// C++ `Value2JsonTest.test_embedding`.
#[test]
fn embedding_to_json_matches_reference() {
    const DIM: usize = 16;

    // Bit: 16 true elements => two 0xFF bytes.
    let bit_data = [0xff_u8, 0xff];
    let expected: Vec<Json> = (0..DIM).map(|_| Json::Int(1)).collect();
    assert_eq!(
        embedding_to_json(&bit_data, EmbeddingDataType::Bit, DIM).unwrap(),
        Json::Arr(expected)
    );

    for dtype in [
        EmbeddingDataType::Int8,
        EmbeddingDataType::Int16,
        EmbeddingDataType::Int32,
        EmbeddingDataType::Int64,
        EmbeddingDataType::UInt8,
    ] {
        let width = element_width(dtype).unwrap();
        let mut data = vec![0_u8; DIM * width];
        for j in 0..DIM {
            write_low_bytes(&mut data[j * width..(j + 1) * width], j as i64);
        }
        let expected: Vec<Json> = (0..DIM).map(|j| Json::Int(j as i64)).collect();
        assert_eq!(
            embedding_to_json(&data, dtype, DIM).unwrap(),
            Json::Arr(expected),
            "{dtype:?}"
        );
    }

    let mut float_data = vec![0_u8; DIM * 4];
    for j in 0..DIM {
        let value = (0.1_f64 * j as f64) as f32;
        float_data[j * 4..(j + 1) * 4].copy_from_slice(&value.to_le_bytes());
    }
    let expected: Vec<Json> = (0..DIM)
        .map(|j| Json::Float(((0.1_f64 * j as f64) as f32) as f64))
        .collect();
    assert_eq!(
        embedding_to_json(&float_data, EmbeddingDataType::Float, DIM).unwrap(),
        Json::Arr(expected)
    );

    let mut double_data = vec![0_u8; DIM * 8];
    for j in 0..DIM {
        let value = 0.1_f64 * j as f64;
        double_data[j * 8..(j + 1) * 8].copy_from_slice(&value.to_le_bytes());
    }
    let expected: Vec<Json> = (0..DIM).map(|j| Json::Float(0.1_f64 * j as f64)).collect();
    assert_eq!(
        embedding_to_json(&double_data, EmbeddingDataType::Double, DIM).unwrap(),
        Json::Arr(expected)
    );

    for dtype in [EmbeddingDataType::Float16, EmbeddingDataType::BFloat16] {
        let mut data = vec![0_u8; DIM * 2];
        for j in 0..DIM {
            data[j * 2..(j + 1) * 2].copy_from_slice(&(j as u16).to_le_bytes());
        }
        let expected: Vec<Json> = (0..DIM)
            .map(|j| {
                let bits = j as u16;
                let value = if dtype == EmbeddingDataType::Float16 {
                    expected_f16(bits)
                } else {
                    expected_bf16(bits)
                };
                Json::Float(value as f64)
            })
            .collect();
        assert_eq!(
            embedding_to_json(&data, dtype, DIM).unwrap(),
            Json::Arr(expected),
            "{dtype:?}"
        );
    }
}

/// C++ `Value2JsonTest.test_sparse`.
#[test]
fn sparse_to_json_matches_reference() {
    // float data / int32 index.
    let values: Vec<f32> = vec![1.0, 2.0, 3.0, 4.0];
    let indices: Vec<i32> = vec![100, 1000, 10000, 20000];
    let value_bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    let index_bytes: Vec<u8> = indices.iter().flat_map(|v| v.to_le_bytes()).collect();
    let json = sparse_to_json(
        &index_bytes,
        &value_bytes,
        4,
        EmbeddingDataType::Int32,
        EmbeddingDataType::Float,
    )
    .unwrap();
    assert_eq!(
        json.compact(),
        "{\"100\":1.0,\"1000\":2.0,\"10000\":3.0,\"20000\":4.0}"
    );

    // double data / int64 index, same values.
    let values: Vec<f64> = vec![1.0, 2.0, 3.0, 4.0];
    let indices: Vec<i64> = vec![100, 1000, 10000, 20000];
    let value_bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    let index_bytes: Vec<u8> = indices.iter().flat_map(|v| v.to_le_bytes()).collect();
    let json = sparse_to_json(
        &index_bytes,
        &value_bytes,
        4,
        EmbeddingDataType::Int64,
        EmbeddingDataType::Double,
    )
    .unwrap();
    assert_eq!(
        json.compact(),
        "{\"100\":1.0,\"1000\":2.0,\"10000\":3.0,\"20000\":4.0}"
    );

    // double data / int8, int16, int32, int64 indices.
    let values: Vec<f64> = vec![1.0, 2.0, 3.0, 4.0];
    let value_bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    let cases: [(EmbeddingDataType, Vec<u8>); 4] = [
        (EmbeddingDataType::Int8, vec![1_u8, 2, 3, 4]),
        (
            EmbeddingDataType::Int16,
            [1_i16, 2, 3, 4]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect(),
        ),
        (
            EmbeddingDataType::Int32,
            [1_i32, 2, 3, 4]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect(),
        ),
        (
            EmbeddingDataType::Int64,
            [1_i64, 2, 3, 4]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect(),
        ),
    ];
    for (index_type, index_bytes) in cases {
        let json = sparse_to_json(
            &index_bytes,
            &value_bytes,
            4,
            index_type,
            EmbeddingDataType::Double,
        )
        .unwrap();
        assert_eq!(
            json.compact(),
            "{\"1\":1.0,\"2\":2.0,\"3\":3.0,\"4\":4.0}",
            "{index_type:?}"
        );
    }
}

/// C++ `Value2JsonTest.test_tensor`.
#[test]
fn tensor_to_json_matches_reference() {
    let mut float_data = Vec::new();
    for value in [1.0_f32, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0] {
        float_data.extend_from_slice(&value.to_le_bytes());
    }
    assert_eq!(
        tensor_to_json(&float_data, EmbeddingDataType::Float, 4)
            .unwrap()
            .compact(),
        "[[1.0,2.0,3.0,4.0],[5.0,6.0,7.0,8.0]]"
    );

    let mut double_data = Vec::new();
    for value in [1.0_f64, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0] {
        double_data.extend_from_slice(&value.to_le_bytes());
    }
    assert_eq!(
        tensor_to_json(&double_data, EmbeddingDataType::Double, 4)
            .unwrap()
            .compact(),
        "[[1.0,2.0,3.0,4.0],[5.0,6.0,7.0,8.0]]"
    );
}

/// C++ `Value2JsonTest.test_tensor_array`. The reference appends a 256-byte
/// `new char[256]` buffer (uninitialized) and asserts nothing; the port
/// uses a zero-filled buffer and asserts the complete shape/values.
#[test]
fn tensor_array_to_json_matches_reference() {
    let types = [
        EmbeddingDataType::Bit,
        EmbeddingDataType::Int8,
        EmbeddingDataType::Int16,
        EmbeddingDataType::Int32,
        EmbeddingDataType::Int64,
        EmbeddingDataType::Float,
        EmbeddingDataType::Double,
        EmbeddingDataType::UInt8,
        EmbeddingDataType::Float16,
        EmbeddingDataType::BFloat16,
    ];
    const DIM: usize = 16;
    for dtype in types {
        let row_bytes = crate::types::EmbeddingInfo::make(dtype, DIM)
            .unwrap()
            .size();
        let expected_rows = 256 / row_bytes;
        let data = vec![0_u8; 256];
        let json = tensor_array_to_json(&[&data], dtype, DIM).unwrap();
        let Json::Arr(tensors) = json else {
            panic!("tensor array must be an array");
        };
        assert_eq!(tensors.len(), 1, "{dtype:?}");
        let Json::Arr(rows) = &tensors[0] else {
            panic!("one tensor must be an array");
        };
        assert_eq!(rows.len(), expected_rows, "{dtype:?}");
        let is_integer = matches!(
            dtype,
            EmbeddingDataType::Bit
                | EmbeddingDataType::Int8
                | EmbeddingDataType::Int16
                | EmbeddingDataType::Int32
                | EmbeddingDataType::Int64
                | EmbeddingDataType::UInt8
        );
        for row in rows {
            let Json::Arr(elements) = row else {
                panic!("tensor row must be an array");
            };
            assert_eq!(elements.len(), DIM, "{dtype:?}");
            for element in elements {
                let expected = if is_integer {
                    Json::Int(0)
                } else {
                    Json::Float(0.0)
                };
                assert_eq!(element, &expected, "{dtype:?}");
            }
        }
    }
}

/// C++ `Value2JsonTest.test_basic_type`. The reference asserts
/// `Value::ToFloat/ToDouble` identity; the Rust port has no `Value`, so it
/// asserts the Json tree's numeric/string round-trip.
#[test]
fn basic_type_json_round_trip() {
    let float_value: f32 = 0.01;
    let json = Json::Float(float_value as f64);
    let parsed = parse(&json.compact()).expect("parsed float");
    let Json::Float(got) = parsed else {
        panic!("float must round-trip as a number");
    };
    assert!((got - float_value as f64).abs() < 1e-7);

    let double_value: f64 = 0.01;
    let json = Json::Float(double_value);
    let parsed = parse(&json.compact()).expect("parsed double");
    let Json::Float(got) = parsed else {
        panic!("double must round-trip as a number");
    };
    assert!((got - double_value).abs() < 1e-12);

    let text = "some string".to_string();
    let json = Json::Str(text.clone());
    assert_eq!(parse(&json.compact()), Some(Json::Str(text)));
}

#[test]
fn compact_keeps_float_numbers_as_floats() {
    for value in [1e19_f64, -1e19_f64, 1e100_f64, 1e-20_f64] {
        let json = Json::Float(value);
        let compact = json.compact();
        assert!(
            compact.contains(['.', 'e', 'E']),
            "a float rendering needs a float marker: {compact}"
        );
        match parse(&compact) {
            Some(Json::Float(got)) => assert_eq!(got, value, "roundtrip: {compact}"),
            other => panic!("{compact} reparsed as {other:?}"),
        }
        assert!(json.to_bson().is_some(), "BSON double for {compact}");
    }
}

fn get<'a>(value: &'a Json, key: &str) -> Option<&'a Json> {
    match value {
        Json::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

fn twitter_document() -> Json {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../test/data/json/twitter.json"
    );
    let text = std::fs::read_to_string(path).expect("twitter.json fixture");
    parse(&text).expect("twitter.json parses")
}

/// C++: `JsonTest.nlohmann_test` — parse the twitter fixture and read a
/// nested unsigned value.
#[test]
fn nlohmann_test_parses_twitter_metadata() {
    let doc = twitter_document();
    let metadata = get(&doc, "search_metadata").expect("search_metadata");
    assert_eq!(get(metadata, "count"), Some(&Json::Int(100)));
}

/// C++: `JsonTest.simdjson_test` — the same value through a typed walk,
/// plus the literal document whose fields the reference prints by type.
#[test]
#[allow(clippy::approx_constant)]
fn simdjson_test_walks_documents_by_type() {
    let doc = twitter_document();
    let count = get(
        get(&doc, "search_metadata").expect("search_metadata"),
        "count",
    )
    .expect("count");
    assert!(matches!(count, Json::Int(100)));

    let text = "{\"hello\":\"world\",\"t\":true,\"f\":false,\"n\":null,\"i\":123,\"pi\":3.1416,"
        .to_string()
        + "\"a\":[0,1,2],\"o\":{\"v0\":\"v0\",\"v1\":\"v1\",\"v2\":\"v2\"}}";
    let doc = parse(&text).expect("literal parses");
    assert_eq!(get(&doc, "hello"), Some(&Json::Str("world".to_string())));
    assert_eq!(get(&doc, "t"), Some(&Json::Bool(true)));
    assert_eq!(get(&doc, "f"), Some(&Json::Bool(false)));
    assert_eq!(get(&doc, "n"), Some(&Json::Null));
    assert_eq!(get(&doc, "i"), Some(&Json::Int(123)));
    match get(&doc, "pi") {
        Some(Json::Float(v)) => assert!((v - 3.1416).abs() < 1e-9),
        other => panic!("pi must be a float, got {other:?}"),
    }
    assert_eq!(
        get(&doc, "a"),
        Some(&Json::Arr(vec![Json::Int(0), Json::Int(1), Json::Int(2)]))
    );
    let object = get(&doc, "o").expect("o");
    for key in ["v0", "v1", "v2"] {
        assert_eq!(get(object, key), Some(&Json::Str(key.to_string())));
    }
}
