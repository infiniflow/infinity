use super::*;

#[test]
fn roundtrips_and_matches_the_in_memory_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_0.bmp");
    // 40 docs, block size 16 (the reference's BMP_BLOCK_SIZE).
    let docs: Vec<SparseDoc> = (0..40u64)
        .map(|i| {
            let entries = vec![
                ((i % 5) as i32, 1.0 + (i % 3) as f32),
                (7, 0.5),
                (9, (i % 4) as f32),
            ];
            (i, entries)
        })
        .collect();
    write_bmp_file(&path, 16, IdxWidth::I32, &docs, 10).unwrap();
    let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
    assert_eq!(reader.doc_count(), 40);
    assert_eq!(reader.block_size, 16);
    let q = vec![(0i32, 1.0f32), (7, 1.0)];
    let hits = reader.search(&q, 5, BmpSearchOptions::default());
    assert!(!hits.is_empty());
    // Every hit must agree with a brute-force dot product.
    for (row, score) in &hits {
        let doc = &docs[*row];
        let exact: f32 = q
            .iter()
            .map(|(t, qv)| {
                doc.1
                    .iter()
                    .find(|(dt, _)| dt == t)
                    .map(|(_, v)| qv * v)
                    .unwrap_or(0.0)
            })
            .sum();
        assert!(
            (exact - score).abs() < 1e-5,
            "row {row}: {exact} vs {score}"
        );
    }
}

#[test]
fn term_ids_respect_the_declared_width() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_i8.bmp");
    let docs: Vec<SparseDoc> = vec![(0, vec![(3, 1.0)]), (1, vec![(3, 2.0)])];
    write_bmp_file(&path, 16, IdxWidth::I8, &docs, 8).unwrap();
    let reader = BmpReader::open(&path, IdxWidth::I8).unwrap();
    let hits = reader.search(&[(3, 1.0)], 2, BmpSearchOptions::default());
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].0, 1);
}

/// `beta` keeps only `ceil(nnz * beta)` of the strongest query terms, so a
/// weak term stops contributing (`bmp_alg.cppm:67-80`).
#[test]
fn beta_keeps_the_strongest_query_terms() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_beta.bmp");
    // Doc 0 matches the strong term, doc 1 the weak one.
    let docs: Vec<SparseDoc> = vec![(0, vec![(1, 1.0)]), (1, vec![(2, 1.0)])];
    write_bmp_file(&path, 16, IdxWidth::I32, &docs, 4).unwrap();
    let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
    let query = vec![(1i32, 10.0f32), (2, 1.0)];
    let all = reader.search(&query, 2, BmpSearchOptions::default());
    assert_eq!(all.iter().map(|(r, _)| *r).collect::<Vec<_>>(), vec![0, 1]);
    assert!((all[0].1 - 10.0).abs() < 1e-6);
    assert!((all[1].1 - 1.0).abs() < 1e-6);

    let strong_only = BmpSearchOptions {
        beta: 0.5,
        ..BmpSearchOptions::default()
    };
    let hits = reader.search(&query, 2, strong_only);
    assert_eq!(hits.len(), 2);
    assert!((hits[0].1 - 10.0).abs() < 1e-6);
    // The weak term no longer scores: doc 1 falls back to 0.
    assert!((hits[1].1 - 0.0).abs() < 1e-6);
}

/// The block threshold is the posting's stored k-th score, which is 0 for
/// an index that was never optimized. A block whose bound is lower than
/// another block's single-term maximum must still be scored, or its rows
/// drop out of the top-k.
#[test]
fn the_kth_threshold_keeps_every_block() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_threshold.bmp");
    // Block 0: doc 0 has term 1 -> 10.0. Block 1 starts at doc 16 and has
    // term 2 -> 100.0 on doc 16.
    let mut docs: Vec<SparseDoc> = (0..16).map(|i| (i, vec![(1, 10.0)])).collect();
    docs.push((16, vec![(2, 100.0)]));
    docs.extend((17..32).map(|i| (i, vec![(1, 1.0)])));
    write_bmp_file(&path, 16, IdxWidth::I32, &docs, 4).unwrap();
    let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
    let hits = reader.search(&[(1, 1.0), (2, 1.0)], 2, BmpSearchOptions::default());
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].0, 16);
    assert!((hits[0].1 - 100.0).abs() < 1e-6);
    // The runner-up lives in the block whose bound (10.0) is below the
    // other block's term maximum (100.0).
    assert_eq!(hits[1].0, 0);
    assert!((hits[1].1 - 10.0).abs() < 1e-6);
}

#[test]
fn search_filtered_excludes_disallowed_docs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_filtered.bmp");
    // Doc 0 has the highest score (100.0), doc 1 has 50.0, doc 2 has 10.0.
    let docs: Vec<SparseDoc> = vec![
        (0, vec![(1, 100.0)]),
        (1, vec![(1, 50.0)]),
        (2, vec![(1, 10.0)]),
    ];
    write_bmp_file(&path, 16, IdxWidth::I32, &docs, 4).unwrap();
    let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();

    // Excluding doc 0 should still return top-2 from the remaining allowed docs.
    let hits = reader.search_filtered(&[(1, 1.0)], 2, BmpSearchOptions::default(), |doc| doc != 0);
    assert_eq!(hits.iter().map(|(r, _)| *r).collect::<Vec<_>>(), vec![1, 2]);
    assert!((hits[0].1 - 50.0).abs() < 1e-6);
    assert!((hits[1].1 - 10.0).abs() < 1e-6);
}

#[test]
fn signed_scores_match_brute_force() {
    // Negative document values and negative query weights are not valid
    // assumptions of the classic BMP max bound; parsing must fall back to
    // an absolute bound and score the signed dot products exactly.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_signed.bmp");
    let docs: Vec<SparseDoc> = vec![
        (0, vec![(0, -10.0), (1, 2.0)]),
        (1, vec![(0, 5.0), (1, -3.0)]),
        (2, vec![(0, -2.0), (1, 4.0)]),
        (3, vec![(0, 1.0), (1, 1.0)]),
        (4, vec![(0, 8.0)]),
        (5, vec![(1, -8.0)]),
    ];
    write_bmp_file(&path, 2, IdxWidth::I32, &docs, 4).unwrap();
    let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
    let queries = [
        vec![(0i32, 1.0f32), (1, 1.0)],
        vec![(0, -1.0), (1, -1.0)],
        vec![(0, 2.0), (1, -0.5)],
        vec![(1, 1.0)],
    ];
    for query in &queries {
        let got = reader.search(query, 4, BmpSearchOptions::default());
        let mut exact: Vec<(usize, f32)> = docs
            .iter()
            .map(|(row, entries)| {
                let score: f32 = query
                    .iter()
                    .map(|&(t, q)| {
                        entries
                            .iter()
                            .find(|(dt, _)| *dt == t)
                            .map(|(_, v)| q * v)
                            .unwrap_or(0.0)
                    })
                    .sum();
                (*row as usize, score)
            })
            .collect();
        exact.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        exact.truncate(4);
        assert_eq!(got.len(), exact.len(), "query {query:?}: {got:?}");
        for (g, e) in got.iter().zip(&exact) {
            assert!(
                (g.1 - e.1).abs() < 1e-5,
                "query {query:?}: {got:?} vs {exact:?}"
            );
            assert_eq!(g.0, e.0, "query {query:?}: {got:?} vs {exact:?}");
        }
    }
}

#[test]
fn filtered_search_keeps_rows_below_the_unfiltered_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_filtered_threshold.bmp");
    let mut docs: Vec<SparseDoc> = (0..16).map(|i| (i, vec![(1, 10.0)])).collect();
    docs.extend((16..32).map(|i| (i, vec![(1, 1.0)])));
    write_bmp_file(&path, 16, IdxWidth::I32, &docs, 4).unwrap();
    let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
    let hits = reader.search_filtered(&[(1, 1.0)], 1, BmpSearchOptions::default(), |doc| doc == 16);
    assert_eq!(hits, vec![(16, 1.0)]);
}

#[test]
fn parsed_reader_heap_is_close_to_the_encoded_image() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_heap.bmp");
    let docs: Vec<SparseDoc> = (0..64u64)
        .map(|i| (i, vec![((i % 8) as i32, 1.0), (8 + (i % 3) as i32, 2.0)]))
        .collect();
    let bytes = encode_bmp(16, IdxWidth::I32, &docs, 16);
    let reader = BmpReader::from_bytes(&bytes, IdxWidth::I32).unwrap();
    assert!(
        reader.heap_bytes() <= bytes.len() + 2048,
        "heap {} vs image {}",
        reader.heap_bytes(),
        bytes.len()
    );
    write_bmp_file(&path, 16, IdxWidth::I32, &docs, 16).unwrap();
    let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
    let _ = mapped.search(&[(0, 1.0)], 5, BmpSearchOptions::default());
    assert!(
        mapped.heap_bytes() <= bytes.len() / 2 + 4096,
        "mapped heap {} vs image {}",
        mapped.heap_bytes(),
        bytes.len()
    );
}

#[test]
fn sparse_threshold_table_does_not_pay_for_the_declared_bound() {
    // A chunk declares the column's sparse bound (e.g. 10,000) but uses
    // only a handful of terms: thresholds must not allocate 12 bytes for
    // every empty term.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_sparse_thresholds.bmp");
    let docs: Vec<SparseDoc> = (0..32u64)
        .map(|i| (i, vec![((i % 4) as i32, 1.0 + (i % 5) as f32)]))
        .collect();
    write_bmp_file(&path, 16, IdxWidth::I32, &docs, 10_000).unwrap();
    let flat = BmpReader::from_bytes(&std::fs::read(&path).unwrap(), IdxWidth::I32).unwrap();
    assert!(
        matches!(flat.term_thresholds, TermThresholds::Sparse(_)),
        "few present terms must use the sparse threshold table"
    );
    assert!(
        flat.term_thresholds.heap_bytes() <= 64 * size_of::<(u32, [f32; 4])>(),
        "thresholds {} bytes",
        flat.term_thresholds.heap_bytes()
    );
    let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
    let _ = mapped.search(&[(0, 1.0)], 4, BmpSearchOptions::default());
    assert!(matches!(
        mapped.mapped.as_ref().unwrap().metadata().term_thresholds,
        TermThresholds::Sparse(_)
    ));
    assert_eq!(
        flat.search(&[(0, 1.0)], 4, BmpSearchOptions::default()),
        mapped.search(&[(0, 1.0)], 4, BmpSearchOptions::default())
    );
}

#[test]
fn mapped_reader_matches_the_flat_reader() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_mapped_eq.bmp");
    let docs: Vec<SparseDoc> = (0..120u64)
        .map(|i| {
            (
                i,
                vec![
                    ((i % 11) as i32, ((i % 7) as f32) - 2.0),
                    (11 + (i % 5) as i32, ((i % 4) as f32) * 0.5),
                ],
            )
        })
        .collect();
    write_bmp_file(&path, 16, IdxWidth::I32, &docs, 16).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let flat = BmpReader::from_bytes(&bytes, IdxWidth::I32).unwrap();
    let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
    let queries = [
        vec![(0, 1.0), (1, 0.5)],
        vec![(3, -1.0), (4, 2.0)],
        vec![(11, 0.25)],
        vec![],
    ];
    for query in &queries {
        for topk in [1, 5, 20] {
            let a = flat.search(query, topk, BmpSearchOptions::default());
            let b = mapped.search(query, topk, BmpSearchOptions::default());
            assert_eq!(a, b, "query {query:?} topk {topk}");
            let a = flat.search_filtered(query, topk, BmpSearchOptions::default(), |d| d % 3 == 0);
            let b =
                mapped.search_filtered(query, topk, BmpSearchOptions::default(), |d| d % 3 == 0);
            assert_eq!(a, b, "filtered query {query:?} topk {topk}");
        }
    }
}
#[test]
fn corrupt_threshold_extent_is_rejected() {
    let docs: Vec<SparseDoc> = (0..16u64).map(|i| (i, vec![(1, 1.0)])).collect();
    let mut bytes = encode_bmp(8, IdxWidth::I32, &docs, 4);
    let sec10 = u64::from_le_bytes(bytes[32 + 10 * 8..40 + 10 * 8].try_into().unwrap()) as usize;
    let count = u32::from_le_bytes(bytes[sec10..sec10 + 4].try_into().unwrap());
    bytes[sec10..sec10 + 4].copy_from_slice(&(count + 1).to_le_bytes());
    assert!(BmpReader::from_bytes(&bytes, IdxWidth::I32).is_err());
}

#[test]
fn corrupt_prefix_returns_error_instead_of_panicking() {
    let docs: Vec<SparseDoc> = (0..16u64).map(|i| (i, vec![(1, 1.0)])).collect();
    let mut bytes = encode_bmp(8, IdxWidth::I32, &docs, 4);
    // Corrupt the first block term-start prefix: make it non-monotone /
    // past the declared term count.
    let sec0 = u64::from_le_bytes(bytes[32..40].try_into().unwrap()) as usize;
    let bad = 9999u32.to_le_bytes();
    bytes[sec0..sec0 + 4].copy_from_slice(&bad);
    assert!(BmpReader::from_bytes(&bytes, IdxWidth::I32).is_err());
    let mut bytes = encode_bmp(8, IdxWidth::I32, &docs, 4);
    let sec6 = u64::from_le_bytes(bytes[32 + 6 * 8..40 + 6 * 8].try_into().unwrap()) as usize;
    let bad = u32::MAX.to_le_bytes();
    bytes[sec6 + 4..sec6 + 8].copy_from_slice(&bad);
    assert!(BmpReader::from_bytes(&bytes, IdxWidth::I32).is_err());
}

#[test]
fn fst_term_dictionary_roundtrips_flat_and_mapped() {
    let docs: Vec<SparseDoc> = vec![(0, vec![(0, 1.0)]), (1, vec![(2, 2.0)])];
    let vocab = vec!["apple".to_string(), String::new(), "banana".to_string()];
    let image = encode_bmp_with_vocab(8, IdxWidth::I32, &docs, 4, &vocab).unwrap();
    let flat = BmpReader::from_bytes(&image, IdxWidth::I32).unwrap();
    assert_eq!(flat.term_id("apple"), Some(0));
    assert_eq!(flat.term_id("banana"), Some(2));
    assert_eq!(flat.term_id("missing"), None);
    assert_eq!(flat.term_name(0).as_deref(), Some("apple"));
    assert_eq!(flat.term_name(2).as_deref(), Some("banana"));
    let path = std::env::temp_dir().join(format!(
        "bmp-fst-dict-{}-{}.idx",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&path, &image).unwrap();
    let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(mapped.term_id("apple"), Some(0));
    assert_eq!(mapped.term_id("banana"), Some(2));
    assert_eq!(mapped.term_id("missing"), None);
}

#[test]
fn fst_term_dictionary_rejects_duplicates_and_corruption() {
    let docs: Vec<SparseDoc> = vec![(0, vec![(0, 1.0)])];
    let dup = vec!["same".to_string(), "same".to_string()];
    assert!(encode_bmp_with_vocab(8, IdxWidth::I32, &docs, 2, &dup).is_err());
    let vocab = vec!["apple".to_string()];
    let mut image = encode_bmp_with_vocab(8, IdxWidth::I32, &docs, 2, &vocab).unwrap();
    let header = parse_bmp_header(&image, 0).unwrap();
    let at = header.sections[12] + 4;
    let end = at + 8.min(image.len() - at);
    for byte in &mut image[at..end] {
        *byte = 0xff;
    }
    assert!(BmpReader::from_bytes(&image, IdxWidth::I32).is_err());
}
