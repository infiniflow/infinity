use super::*;

/// C++: `config_test`.
#[test]
fn config_test() {
    let mut config = FixedDimensionalEncodingConfig::default();
    assert_eq!(config.dimension, 0);
    assert_eq!(config.num_repetitions, 1);
    assert_eq!(config.num_simhash_projections, 0);
    assert_eq!(config.seed, 1);
    assert_eq!(config.encoding_type, EncodingType::DefaultSum);
    assert_eq!(config.projection_dimension, 0);
    assert_eq!(config.projection_type, ProjectionType::DefaultIdentity);
    assert!(!config.fill_empty_partitions);
    assert!(!config.has_final_projection_dimension());
    config.final_projection_dimension = Some(128);
    assert!(config.has_final_projection_dimension());
    assert_eq!(config.final_projection_dimension, Some(128));
}

/// C++: `tensor_test`.
#[test]
fn tensor_test() {
    let tensor = Tensor::new(vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 3);
    assert_eq!(tensor.point_count(), 2);
    assert_eq!(tensor.dimension(), 3);
    assert_eq!(tensor.total_size(), 6);
    assert_eq!(tensor.point(0), vec![1.0, 2.0, 3.0]);
    assert_eq!(tensor.point(1), vec![4.0, 5.0, 6.0]);
}

/// C++: `random_generator_test`.
#[test]
fn random_generator_test() {
    let mut a = RandomGenerator::new(42);
    let mut b = RandomGenerator::new(42);
    for _ in 0..10 {
        assert_eq!(a.gaussian(), b.gaussian());
        assert_eq!(a.bernoulli(), b.bernoulli());
        assert_eq!(a.uniform(100), b.uniform(100));
    }
}

/// C++: `hash_partitioner_test`.
#[test]
fn hash_partitioner_test() {
    let mut rng = RandomGenerator::new(123);
    let partitioner = HashPartitioner::new(3, 2, &mut rng);
    let point1 = vec![1.0, 2.0, 3.0];
    let point2 = vec![-1.0, -2.0, -3.0];
    let partition1 = partitioner.compute_partition(&point1);
    let partition2 = partitioner.compute_partition(&point2);
    assert!(partition1 < 4);
    assert!(partition2 < 4);
    assert_eq!(partitioner.compute_distance(&point1, partition1), 0);
    assert_eq!(partitioner.compute_distance(&point2, partition2), 0);
}

/// C++: `sparse_projector_test`.
#[test]
fn sparse_projector_test() {
    let mut rng = RandomGenerator::new(456);
    let projector = SparseProjector::new(5, 3, &mut rng);
    let input = vec![1.0, 2.0, 3.0, 4.0, 5.0];
    let output = projector.project(&input);
    assert_eq!(output.len(), 3);
    assert_eq!(output, projector.project(&input));
}

/// C++: `internal_functions_test`.
#[test]
fn internal_functions_test() {
    let vec = vec![1.0, -2.0, 3.0, -4.0];
    let partition = internal::sim_hash_partition_index(&vec);
    assert!(partition < 16);
    assert_eq!(internal::distance_to_sim_hash_partition(&vec, partition), 0);

    let input = vec![1.0, 2.0, 3.0, 4.0, 5.0];
    let result = internal::apply_count_sketch_to_vector(&input, 10, 42);
    assert_eq!(result.len(), 10);
    assert!(result.iter().any(|v| v.abs() > 1e-6));
    assert_eq!(
        result,
        internal::apply_count_sketch_to_vector(&input, 10, 42)
    );
}

/// C++: `simple_encoding_test`.
#[test]
fn simple_encoding_test() {
    let config = FixedDimensionalEncodingConfig {
        dimension: 2,
        num_repetitions: 1,
        num_simhash_projections: 0,
        projection_type: ProjectionType::DefaultIdentity,
        encoding_type: EncodingType::DefaultSum,
        ..Default::default()
    };
    let encoding = generate_fixed_dimensional_encoding(&[1.0, 2.0, 3.0, 4.0], &config).unwrap();
    assert_eq!(encoding, vec![4.0, 6.0]);
}

/// C++: `invalid_input_test`.
#[test]
fn invalid_input_test() {
    let mut config = FixedDimensionalEncodingConfig {
        dimension: 3,
        ..Default::default()
    };
    assert!(generate_fixed_dimensional_encoding(&[1.0, 2.0], &config).is_none());

    config.num_simhash_projections = 31;
    assert!(generate_fixed_dimensional_encoding(&[1.0, 2.0, 3.0], &config).is_none());

    config.num_simhash_projections = 2;
    config.fill_empty_partitions = true;
    config.encoding_type = EncodingType::DefaultSum;
    assert!(generate_query_fixed_dimensional_encoding(&[1.0, 2.0, 3.0], &config).is_none());
}

/// C++: `document_encoding_test`.
#[test]
fn document_encoding_test() {
    let config = FixedDimensionalEncodingConfig {
        dimension: 2,
        num_repetitions: 1,
        num_simhash_projections: 0,
        encoding_type: EncodingType::Average,
        ..Default::default()
    };
    let encoding =
        generate_document_fixed_dimensional_encoding(&[2.0, 4.0, 6.0, 8.0], &config).unwrap();
    assert_eq!(encoding, vec![4.0, 6.0]);
}

/// C++: `simhash_partitioning_test`.
#[test]
fn simhash_partitioning_test() {
    let config = FixedDimensionalEncodingConfig {
        dimension: 2,
        num_repetitions: 1,
        num_simhash_projections: 2,
        encoding_type: EncodingType::DefaultSum,
        ..Default::default()
    };
    let data = [1.0, 1.0, -1.0, -1.0, 1.0, -1.0, -1.0, 1.0];
    let encoding = generate_fixed_dimensional_encoding(&data, &config).unwrap();
    assert_eq!(encoding.len(), 8);
    assert!(encoding.iter().any(|v| v.abs() > 1e-6));
}

/// C++: `ams_projection_test`.
#[test]
fn ams_projection_test() {
    let config = FixedDimensionalEncodingConfig {
        dimension: 4,
        num_repetitions: 1,
        num_simhash_projections: 0,
        projection_type: ProjectionType::AmsSketch,
        projection_dimension: 2,
        encoding_type: EncodingType::DefaultSum,
        ..Default::default()
    };
    let encoding = generate_fixed_dimensional_encoding(&[1.0, 2.0, 3.0, 4.0], &config).unwrap();
    assert_eq!(encoding.len(), 2);
    assert!(encoding.iter().any(|v| v.abs() > 1e-6));
}

/// C++: `final_projection_test`.
#[test]
fn final_projection_test() {
    let config = FixedDimensionalEncodingConfig {
        dimension: 2,
        num_repetitions: 1,
        num_simhash_projections: 0,
        encoding_type: EncodingType::DefaultSum,
        final_projection_dimension: Some(5),
        ..Default::default()
    };
    let encoding = generate_fixed_dimensional_encoding(&[1.0, 2.0, 3.0, 4.0], &config).unwrap();
    assert_eq!(encoding.len(), 5);
    assert!(encoding.iter().any(|v| v.abs() > 1e-6));
}

/// C++: `multiple_repetitions_test`.
#[test]
fn multiple_repetitions_test() {
    let config = FixedDimensionalEncodingConfig {
        dimension: 2,
        num_repetitions: 3,
        num_simhash_projections: 1,
        encoding_type: EncodingType::DefaultSum,
        ..Default::default()
    };
    let encoding = generate_fixed_dimensional_encoding(&[1.0, 2.0], &config).unwrap();
    assert_eq!(encoding.len(), 12);
    for rep in 0..3 {
        assert!(
            encoding[rep * 4..(rep + 1) * 4]
                .iter()
                .any(|v| v.abs() > 1e-6),
            "repetition {rep}"
        );
    }
}

/// C++: `fill_empty_partitions_test`.
#[test]
fn fill_empty_partitions_test() {
    let config = FixedDimensionalEncodingConfig {
        dimension: 2,
        num_repetitions: 1,
        num_simhash_projections: 3,
        encoding_type: EncodingType::Average,
        fill_empty_partitions: true,
        ..Default::default()
    };
    let encoding =
        generate_document_fixed_dimensional_encoding(&[1.0, 1.0, 1.1, 1.1], &config).unwrap();
    assert_eq!(encoding.len(), 16);
    let zero_partitions = (0..8)
        .filter(|p| encoding[p * 2..p * 2 + 2].iter().all(|v| v.abs() <= 1e-6))
        .count();
    assert!(zero_partitions <= 6, "zero partitions {zero_partitions}");
}
