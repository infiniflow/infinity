use super::*;

#[test]
fn index_base_matches_the_cpp_json() {
    let mut v = IndexBaseValue::new(
        index_type::HNSW,
        "idx_vec",
        "idx_vec_0",
        vec!["v".to_string()],
    );
    v.index_comment = "vectors".to_string();
    assert_eq!(
        index_base_json(&v).compact(),
        r#"{"column_names":["v"],"file_name":"idx_vec_0","index_comment":"vectors","index_name":"idx_vec","index_type":"HNSW"}"#
    );
    assert_eq!(index_base_from_bytes(&index_base_bytes(&v)).unwrap(), v);
}

#[test]
fn index_base_tolerates_a_missing_comment() {
    let j = expression::json::parse(
        r#"{"column_names":["c"],"file_name":"f","index_name":"i","index_type":"SECONDARY"}"#,
    )
    .unwrap();
    let v = index_base_from_json(&j).unwrap();
    assert_eq!(v.index_comment, "");
    assert_eq!(v.index_type, "SECONDARY");
    // Required fields really are required.
    let bad = expression::json::parse(r#"{"index_name":"i"}"#).unwrap();
    assert!(index_base_from_json(&bad).is_none());
}

#[test]
fn index_type_names_are_the_cpp_spellings() {
    assert_eq!(index_type_name("hnsw"), Some("HNSW"));
    assert_eq!(index_type_name("FULLTEXT"), Some("FULLTEXT"));
    assert_eq!(
        index_type_name("secondary_functional"),
        Some("SECONDARYFUNCTIONAL")
    );
    assert_eq!(index_type_name("nope"), None);
}

#[test]
fn plain_integer_column_matches_the_cpp_json() {
    let v = ColumnDefValue::new(data_type_json(logical::INTEGER, None), 0, "i");
    // Keys sorted, no spaces - exactly what nlohmann's dump() writes.
    assert_eq!(
        column_def_json(&v).compact(),
        r#"{"column_id":0,"column_name":"i","column_type":{"data_type":3}}"#
    );
}

#[test]
fn embedding_column_carries_its_type_info() {
    let ty = data_type_json(
        logical::EMBEDDING,
        Some(embedding_type_info(element::FLOAT32, 4)),
    );
    let v = ColumnDefValue::new(ty, 2, "vec");
    assert_eq!(
        column_def_json(&v).compact(),
        r#"{"column_id":2,"column_name":"vec","column_type":{"data_type":23,"type_info":{"dimension":4,"embedding_type":5}}}"#
    );
}

#[test]
fn array_column_nests_the_element_type() {
    // `type_info` of an ARRAY column is the element's whole DataType object.
    let ty = data_type_json(
        logical::ARRAY,
        Some(array_type_info(data_type_json(logical::INTEGER, None))),
    );
    assert_eq!(
        ty.compact(),
        r#"{"data_type":15,"type_info":{"data_type":3}}"#
    );
}

#[test]
fn optional_fields_appear_only_when_present() {
    let mut v = ColumnDefValue::new(data_type_json(logical::VARCHAR, None), 1, "s");
    v.constraints = vec![1, 2];
    v.column_comment = Some("note".to_string());
    v.default = Some(Json::Str("x".to_string()));
    let text = column_def_json(&v).compact();
    assert_eq!(
        text,
        r#"{"column_comment":"note","column_id":1,"column_name":"s","column_type":{"data_type":9},"constraints":[1,2],"default":"x"}"#
    );
    // An empty comment is omitted, like the C++ writer does.
    v.column_comment = Some(String::new());
    assert!(!column_def_json(&v).compact().contains("column_comment"));
}

#[test]
fn column_def_roundtrip() {
    let mut v = ColumnDefValue::new(
        data_type_json(logical::DECIMAL, Some(decimal_type_info(18, 2))),
        7,
        "amount",
    );
    v.constraints = vec![0];
    v.column_comment = Some("money".to_string());
    let bytes = column_def_bytes(&v);
    let got = column_def_from_bytes(&bytes).unwrap();
    assert_eq!(got, v);
    // And the JSON parses back field-by-field.
    let back = column_def_from_json(&column_def_json(&v)).unwrap();
    assert_eq!(back, v);
}

#[test]
fn column_def_rejects_missing_required_fields() {
    let bad = expression::json::parse(r#"{"column_name":"x"}"#).unwrap();
    assert!(column_def_from_json(&bad).is_none());
    assert!(column_def_from_bytes(b"not json").is_none());
}

#[test]
fn index_filename_follows_the_cpp_rule() {
    // `fmt::format("{}_{}", table_name, index_name)` (logical_planner_impl.cpp:859).
    assert_eq!(index_file_name("t", "idx_vec"), "t_idx_vec");
}

#[test]
fn hnsw_index_matches_the_cpp_json() {
    // Note the uppercase "M" sorts before the lowercase keys, exactly as
    // nlohmann's std::map does.
    let v = IndexDefValue::hnsw_default("idx_vec", "t", "v", metric_name(metric::L2));
    assert_eq!(
        index_def_json(&v).compact(),
        r#"{"M":16,"block_size":8192,"build_type":"plain","column_names":["v"],"ef_construction":200,"encode_type":"plain","file_name":"t_idx_vec","index_comment":"","index_name":"idx_vec","index_type":"HNSW","metric_type":"l2"}"#
    );
    // And it round-trips: extras survive byte-for-byte.
    let back = index_def_from_bytes(&index_def_bytes(&v)).unwrap();
    assert_eq!(back.base, v.base);
    assert_eq!(back.extra.len(), v.extra.len());
}

#[test]
fn fulltext_index_carries_the_all_flag() {
    let v = IndexDefValue::full_text("idx_ft", "t", "body", "standard");
    assert_eq!(
        index_def_json(&v).compact(),
        r#"{"analyzer":"standard","column_names":["body"],"file_name":"t_idx_ft","flag":63,"index_comment":"","index_name":"idx_ft","index_type":"FULLTEXT"}"#
    );
    assert_eq!(FULLTEXT_OPTION_FLAG_ALL, 63);
}

#[test]
fn secondary_index_records_cardinality_and_json_flag() {
    let low = IndexDefValue::secondary("idx_json", "t", "doc", true, true);
    assert_eq!(
        index_def_json(&low).compact(),
        r#"{"cardinality":"low","column_names":["doc"],"file_name":"t_idx_json","index_comment":"","index_name":"idx_json","index_type":"SECONDARY","is_json_index":true}"#
    );
    let high = IndexDefValue::secondary("idx_i", "t", "i", false, false);
    assert!(index_def_json(&high)
        .compact()
        .contains(r#""cardinality":"high""#));
    assert!(index_def_json(&high)
        .compact()
        .contains(r#""is_json_index":false"#));
}

#[test]
fn ivf_index_nests_its_option() {
    let v = IndexDefValue::ivf_plain("idx_ivf", "t", "v", metric::L2, element::FLOAT32);
    let text = index_def_json(&v).compact();
    assert!(
        text.starts_with(r#"{"column_names":["v"],"file_name":"t_idx_ivf","#),
        "{text}"
    );
    assert!(text.contains(r#""index_type":"IVF""#), "{text}");
    // The nested option keeps every field `to_json` writes.
    assert!(text.contains(r#""metric_":2"#), "{text}");
    assert!(text.contains(r#""centroids_num_ratio_":1.0"#), "{text}");
    assert!(text.contains(r#""min_points_per_centroid_":32"#), "{text}");
    assert!(text.contains(r#""max_points_per_centroid_":256"#), "{text}");
    assert!(text.contains(r#""type_":0"#), "{text}");
    assert!(text.contains(r#""plain_storage_data_type_":5"#), "{text}");
    // `ivf_option` decodes back to the same bytes.
    assert_eq!(
        index_def_from_bytes(&index_def_bytes(&v)).unwrap().base,
        v.base
    );
}

#[test]
fn index_def_keeps_unknown_subtype_fields() {
    let j = expression::json::parse(
            r#"{"colbertsar_mode":true,"column_names":["c"],"file_name":"f","index_comment":"","index_name":"i","index_type":"PLAID","n_centroids":4,"nbits":8}"#,
        )
        .unwrap();
    let v = index_def_from_json(&j).unwrap();
    assert_eq!(v.base.index_type, "PLAID");
    assert_eq!(v.extra.len(), 3);
    assert_eq!(index_def_json(&v).compact(), j.compact());
}

#[test]
fn constant_expr_matches_the_cpp_json() {
    // `{"type":3,"value":7}` - keys sorted, `type` before `value`.
    assert_eq!(constant_expr_int(7).compact(), r#"{"type":3,"value":7}"#);
    assert_eq!(
        constant_expr_string("hi").compact(),
        r#"{"type":2,"value":"hi"}"#
    );
    assert_eq!(
        constant_expr_bool(true).compact(),
        r#"{"type":0,"value":true}"#
    );
    // A NULL writes no `value` key at all (`constant_expr.cpp:472-475`).
    assert_eq!(
        constant_expr_json(literal::NULL, None).compact(),
        r#"{"type":4}"#
    );
    assert_eq!(
        constant_expr_int_array(&[1, 2]).compact(),
        r#"{"type":9,"value":[1,2]}"#
    );
    assert_eq!(
        constant_expr_double_array(&[1.5]).compact(),
        r#"{"type":10,"value":[1.5]}"#
    );
    // Curly-brackets elements recurse.
    assert_eq!(
        constant_expr_curly_array(vec![constant_expr_int(1)]).compact(),
        r#"{"type":16,"value":[{"type":3,"value":1}]}"#
    );
    // Sparse arrays nest `{data, indices}` (sorted).
    assert_eq!(
        constant_expr_sparse_array(literal::DOUBLE_SPARSE_ARRAY, &[0, 5], &[1.0, 2.5]).compact(),
        r#"{"type":14,"value":{"data":[1.0,2.5],"indices":[0,5]}}"#
    );
    assert_eq!(
        constant_expr_sparse_array(literal::LONG_SPARSE_ARRAY, &[3], &[9.0]).compact(),
        r#"{"type":13,"value":{"data":[9],"indices":[3]}}"#
    );
}

#[test]
fn remaining_subtypes_match_the_cpp_json() {
    assert_eq!(
        index_def_json(&IndexDefValue::bmp(
            "i",
            "t",
            "c",
            128,
            bmp_compress::COMPRESSED
        ))
        .compact(),
        r#"{"block_size":128,"column_names":["c"],"compress_type":1,"file_name":"t_i","index_comment":"","index_name":"i","index_type":"BMP"}"#
    );
    assert_eq!(
        index_def_json(&IndexDefValue::smve("i", "t", "c", 2048, 8)).compact(),
        r#"{"column_names":["c"],"file_name":"t_i","index_comment":"","index_name":"i","index_type":"SMVE","topk":8,"width":2048}"#
    );
    assert_eq!(
        index_def_json(&IndexDefValue::plaid("i", "t", "c", 4, 0, false)).compact(),
        r#"{"colbertsar_mode":false,"column_names":["c"],"file_name":"t_i","index_comment":"","index_name":"i","index_type":"PLAID","n_centroids":0,"nbits":4}"#
    );
    assert_eq!(
        index_def_json(&IndexDefValue::emvb("i", "t", "c", 16, 8)).compact(),
        r#"{"column_names":["c"],"file_name":"t_i","index_comment":"","index_name":"i","index_type":"EMVB","pq_subspace_bits":8,"pq_subspace_num":16}"#
    );
    assert_eq!(
        index_def_json(&IndexDefValue::diskann(
            "i", "t", "c", "l2", "plain", 64, 100, 8, 1
        ))
        .compact(),
        r#"{"L":100,"R":64,"column_names":["c"],"encode_type":"plain","file_name":"t_i","index_comment":"","index_name":"i","index_type":"DISKANN","metric_type":"l2","num_parts":1,"num_pq_chunks":8}"#
    );
    // The functional index embeds a DataType object and a JSON object.
    let v = IndexDefValue::secondary_functional(
        "i",
        "t",
        "c",
        "fn(c)",
        data_type_json(logical::INTEGER, None),
        expression::json::parse(r#"{"name":"sqrt"}"#).unwrap(),
        false,
    );
    assert_eq!(
        index_def_json(&v).compact(),
        r#"{"cardinality":"high","column_names":["c"],"file_name":"t_i","func_col_params":"fn(c)","func_return_type":{"data_type":3},"function_expression":{"name":"sqrt"},"index_comment":"","index_name":"i","index_type":"SECONDARYFUNCTIONAL"}"#
    );
}

#[test]
fn sparse_type_info_matches_the_cpp_json() {
    // `{"data_type":5,"dimension":100,"index_type":1,"sort":0}` - the
    // index type is int8 for a bound of 100 (`GetIndexType`).
    assert_eq!(
        sparse_type_info(
            element::FLOAT32,
            sparse_index_type(100),
            100,
            sparse_store::SORT
        )
        .compact(),
        r#"{"data_type":5,"dimension":100,"index_type":1,"sort":0}"#
    );
    // Bound thresholds: 128 -> int8, 129 -> int16, 32768 -> int16,
    // 32769 -> int32, 2^31+1 -> int64 (`sparse_info.cpp:44-58`).
    assert_eq!(sparse_index_type(128), element::INT8);
    assert_eq!(sparse_index_type(129), element::INT16);
    assert_eq!(sparse_index_type(32768), element::INT16);
    assert_eq!(sparse_index_type(32769), element::INT32);
    assert_eq!(sparse_index_type(2_147_483_649), element::INT64);
}

/// `src/unit_test/storage/definition/column_def_ut.cpp::ColumnDefTest/test1`.
#[test]
fn column_def_to_string_renders_constraints_in_set_order() {
    let mut c = ColumnDefValue::new(data_type_json(logical::TINYINT, None), 0, "c1");
    c.constraints = vec![3, 1]; // Unique + Not null
    assert_eq!(c.to_string(), "c1 TinyInt Not nullable Unique default Null");
}

/// `ColumnDefTest/test2`.
#[test]
fn column_def_to_string_renders_a_primary_key() {
    let mut c = ColumnDefValue::new(data_type_json(logical::VARCHAR, None), 3, "c2");
    c.constraints = vec![2];
    assert_eq!(c.to_string(), "c2 Varchar PrimaryKey default Null");
}

/// `src/unit_test/storage/definition/table_def_ut.cpp::TableDefTest/test1`.
#[test]
fn table_def_reports_schema_table_comment_and_columns() {
    let mut c1 = ColumnDefValue::new(data_type_json(logical::TINYINT, None), 0, "c1");
    c1.constraints = vec![3, 1];
    let mut c2 = ColumnDefValue::new(data_type_json(logical::VARCHAR, None), 1, "c2");
    c2.constraints = vec![2];
    let table = TableDef::make("default_db", "t1", "t1_comment", vec![c1, c2]);
    assert_eq!(table.table_name, "t1");
    assert_eq!(table.schema_name, "default_db");
    assert_eq!(table.table_comment, "t1_comment");
    assert_eq!(table.column_count(), 2);
    assert_eq!(table.get_col_id_by_name("c1"), Some(0));
    assert_eq!(table.get_col_id_by_name("c2"), Some(1));
}

/// `TableDefTest/ReadWrite`: the definition survives a serialization round
/// trip with and without a comment.
#[test]
fn table_def_roundtrips_through_its_bytes() {
    for comment in ["", "t1_comment"] {
        let c1 = ColumnDefValue::new(data_type_json(logical::TINYINT, None), 0, "c1");
        let c2 = ColumnDefValue::new(data_type_json(logical::VARCHAR, None), 1, "c2");
        let table = TableDef::make("default_db", "t1", comment, vec![c1, c2]);
        let bytes = table.to_bytes();
        let back = TableDef::from_bytes(&bytes).expect("decode TableDef");
        assert_eq!(back, table);
        assert_eq!(back.to_bytes(), bytes);
    }
}

/// `src/unit_test/storage/definition/index_base_ut.cpp::IndexBaseTest/ivf_readwrite`.
#[test]
fn ivf_index_base_roundtrips_through_its_bytes() {
    let v = IndexDefValue::ivf_plain("idx1", "tbl1_idx1", "col1", metric::L2, element::FLOAT32);
    let bytes = index_def_bytes(&v);
    let back = index_def_from_bytes(&bytes).expect("decode IVF index base");
    assert_eq!(
        index_def_json(&back).compact(),
        index_def_json(&v).compact()
    );
    assert_eq!(index_def_bytes(&back), bytes);
}

/// `IndexBaseTest/hnsw_readwrite` (two columns, `m=16`,
/// `ef_construction=200`, plain encoding, L2).
#[test]
fn hnsw_index_base_roundtrips_through_its_bytes() {
    let mut v = IndexDefValue::hnsw_default("idx1", "tbl1_idx1", "col1", "l2");
    v.base.column_names = vec!["col1".to_string(), "col2".to_string()];
    let bytes = index_def_bytes(&v);
    let back = index_def_from_bytes(&bytes).expect("decode HNSW index base");
    assert_eq!(
        index_def_json(&back).compact(),
        index_def_json(&v).compact()
    );
    assert_eq!(back.base.column_names, vec!["col1", "col2"]);
    assert_eq!(index_def_bytes(&back), bytes);
}

/// `IndexBaseTest/full_text_readwrite` (two columns, default analyzer).
#[test]
fn full_text_index_base_roundtrips_through_its_bytes() {
    let mut v = IndexDefValue::full_text("idx1", "tbl1_idx1", "col1", "standard");
    v.base.column_names = vec!["col1".to_string(), "col2".to_string()];
    let bytes = index_def_bytes(&v);
    let back = index_def_from_bytes(&bytes).expect("decode full-text index base");
    assert_eq!(
        index_def_json(&back).compact(),
        index_def_json(&v).compact()
    );
    assert_eq!(index_def_bytes(&back), bytes);
}
