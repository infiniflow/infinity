use super::*;

/// The reference's `BaseTableRef`: one BF16 embedding column, dimension 128.
fn table() -> Vec<Column> {
    vec![Column::embedding(
        "col_ivf",
        EmbeddingDataType::BFloat16,
        128,
    )]
}

fn make(params: &[(&str, &str)]) -> Result<IndexIvf> {
    IndexIvf::make(
        "tmp_index_name",
        "test comment",
        "tmp_file_name",
        vec!["col_ivf".to_string()],
        params,
    )
}

/// C++: `IndexIVFTest.testplain` (`index_ivf_def_ut.cpp`).
#[test]
fn testplain() {
    let index = make(&[("meTric", "cos"), ("plain_storage_data_type", "f32")]).unwrap();
    index.validate_column(&table(), "col_ivf").unwrap();
    assert_eq!(index.option.metric, Metric::Cos);
    assert_eq!(
        index.option.storage_option.plain_storage_data_type,
        EmbeddingDataType::Float
    );
    assert!(index.build_other_params_string().contains("metric: cos"));

    let index = make(&[("meTric", "cos"), ("plain_storage_data_type", "bf16")]).unwrap();
    index.validate_column(&table(), "col_ivf").unwrap();
    assert_eq!(
        index.option.storage_option.plain_storage_data_type,
        EmbeddingDataType::BFloat16
    );

    // float-only column may not use an int8 plain store
    let index = make(&[("meTric", "cos"), ("plain_storage_data_type", "i8")]).unwrap();
    assert!(index.validate_column(&table(), "col_ivf").is_err());

    // unknown parameter
    let err = make(&[
        ("meTric", "cos"),
        ("plain_storage_data_type", "i8"),
        ("unused_param", "xxx"),
    ])
    .unwrap_err();
    assert!(err.to_string().contains("unused"), "{err}");
}

/// C++: `IndexIVFTest.testsq` (`index_ivf_def_ut.cpp`).
#[test]
fn testsq() {
    let index = make(&[
        ("metrIc", "L2"),
        ("centroids_num_ratio", "0.33"),
        ("storage_type", "Scalar_Quantization"),
        ("scalar_quantization_bits", "4"),
    ])
    .unwrap();
    index.validate_column(&table(), "col_ivf").unwrap();
    assert_eq!(index.option.metric, Metric::L2);
    assert_eq!(
        index.option.storage_option.storage_type,
        StorageType::ScalarQuantization
    );

    let index = make(&[
        ("metrIc", "L2"),
        ("centroids_num_ratio", "-0.33"),
        ("storage_type", "Scalar_Quantization"),
        ("scalar_quantization_bits", "4"),
    ])
    .unwrap();
    assert!(index.validate_column(&table(), "col_ivf").is_err());

    // parameter names collide case-insensitively
    let err = make(&[
        ("metrIc", "L2"),
        ("centroids_num_ratio", "0.33"),
        ("Centroids_num_ratio", "0.33"),
        ("storage_type", "Scalar_Quantization"),
        ("scalar_quantization_bits", "4"),
    ])
    .unwrap_err();
    assert!(err.to_string().contains("Duplicate"), "{err}");
}

/// C++: `IndexIVFTest.testpq` (`index_ivf_def_ut.cpp`).
#[test]
fn testpq() {
    let index = make(&[
        ("Metric", "ip"),
        ("storage_type", "product_quAntization"),
        ("product_quantization_subspace_num", "32"),
        ("product_quanTization_subspace_bits", "12"),
    ])
    .unwrap();
    index.validate_column(&table(), "col_ivf").unwrap();
    assert_eq!(index.option.metric, Metric::Ip);
    assert_eq!(
        index.option.storage_option.storage_type,
        StorageType::ProductQuantization
    );
    assert_eq!(
        index
            .option
            .storage_option
            .product_quantization_subspace_num,
        32
    );
    assert_eq!(
        index
            .option
            .storage_option
            .product_quantization_subspace_bits,
        12
    );

    // metric is mandatory
    let err = make(&[
        ("storage_type", "product_quAntization"),
        ("product_quantization_subspace_num", "32"),
        ("product_quanTization_subspace_bits", "12"),
    ])
    .unwrap_err();
    assert!(
        err.to_string().contains("Missing parameter 'metric'"),
        "{err}"
    );
}
