use super::*;

fn docs(n: usize) -> Vec<(u32, Vec<Vec<f32>>)> {
    let mut state = 7u64;
    (0..n)
        .map(|i| {
            let tokens = (0..4)
                .map(|_| {
                    (0..8)
                        .map(|_| {
                            state ^= state << 13;
                            state ^= state >> 7;
                            state ^= state << 17;
                            ((state >> 40) as f32 / (1u64 << 24) as f32) - 0.5
                        })
                        .collect()
                })
                .collect();
            (i as u32, tokens)
        })
        .collect()
}

#[test]
fn projection_columns_are_unit_vectors() {
    let mat = generate_projection_matrix(8, 4);
    assert_eq!(mat.len(), 32);
    for j in 0..4 {
        let norm: f32 = mat[j * 8..(j + 1) * 8].iter().map(|v| v * v).sum();
        assert!((norm - 1.0).abs() < 1e-5, "{norm}");
    }
    // Deterministic: the same matrix is regenerated for queries.
    assert_eq!(mat, generate_projection_matrix(8, 4));
}

#[test]
fn query_codes_are_sum_pooled_and_docs_averaged() {
    let projection = generate_projection_matrix(4, 8);
    let tokens = [[1.0f32, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0]];
    let flat: Vec<f32> = tokens.iter().flatten().copied().collect();
    let q = smve_transform(&flat, 2, 4, &projection, 8, 4, true).unwrap();
    let d = smve_transform(&flat, 2, 4, &projection, 8, 4, false).unwrap();
    assert!(q.indices.len() <= 8 && !q.indices.is_empty());
    // Averaging divides each per-token non-zero by its count.
    for (idx, value) in d.indices.iter().zip(&d.values) {
        if let Some(pos) = q.indices.iter().position(|x| x == idx) {
            assert!(value.abs() <= q.values[pos].abs() + 1e-5);
        }
    }
}

#[test]
fn search_returns_the_closest_document_and_honours_the_filter() {
    let data = docs(40);
    let mut index = SmveIndex::new(64, 8, 8);
    index.build_from_column(&data).unwrap();
    assert_eq!(index.row_count(), 40);
    let query = data[7].1.clone();
    let (scores, ids) = index.search(&query, 3, 4, None);
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[0], 7);
    assert!(scores[0] >= scores[1]);
    let mut allowed = vec![false; 40];
    allowed[5] = true;
    let (_, ids) = index.search(&query, 3, 4, Some(&allowed));
    assert_eq!(ids, vec![5]);
    assert!(index.size_in_bytes() > 0);
    assert!(index.heap_bytes() > 0);
}

#[test]
fn incremental_adds_after_build_are_searchable_and_keep_candidates() {
    let mut data = docs(40);
    let mut index = SmveIndex::new(64, 8, 8);
    index.build_from_column(&data).unwrap();
    let query = data[7].1.clone();
    let (_, ids) = index.search(&query, 2, 5, None);
    assert_eq!(ids.len(), 2);
    // Candidate retrieval returns the over-fetched set, sorted.
    let (cand_scores, cand_ids) = index.search_candidates(&query, 10, None);
    assert!(cand_ids.len() >= 2 && cand_ids.len() <= 10);
    assert!(cand_scores.windows(2).all(|w| w[0] >= w[1]));
    assert!(cand_ids.contains(&7));

    // Append a document after the build (the incremental insert path):
    // no per-row rebuild, and the new row must be visible immediately.
    let mut new_doc = data[7].1.clone();
    new_doc[0][0] = 5.0;
    data.push((40, new_doc.clone()));
    index.add_document(40, &new_doc).unwrap();
    assert_eq!(index.row_count(), 41);
    let (_, ids) = index.search(&data[40].1, 1, 5, None);
    assert_eq!(ids.first().copied(), Some(40));
}

/// The projection matrix is written into the chunk, so it has to be the
/// reference's sequence: `std::mt19937(42)` through
/// `std::normal_distribution<float>` (polar method, second value cached),
/// with the same `float` arithmetic (`sum_sq += val * val` is contracted to an
/// FMA by the reference compiler). Expected values taken from the reference's
/// own `chunk_0.idx` for a `TENSOR(FLOAT,4)` column.
#[test]
fn the_projection_matrix_matches_the_reference_sequence() {
    let matrix = generate_projection_matrix(4, 2048);
    let expected = [
        0.701_173_9_f32,
        -0.296_649_04,
        0.499_022_33,
        0.413_921_62,
        0.618_849_75,
        0.630_404_65,
        -0.072_897_68,
        -0.462_926_36,
    ];
    for (i, want) in expected.iter().enumerate() {
        assert_eq!(matrix[i], *want, "element {i}");
    }
}
