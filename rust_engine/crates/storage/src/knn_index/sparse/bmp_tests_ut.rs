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

fn brute_force_topk(
    docs: &[SparseDoc],
    query: &[(i32, f32)],
    topk: usize,
    allow: impl Fn(usize) -> bool,
) -> Vec<(usize, f32)> {
    let mut all: Vec<(usize, f32)> = docs
        .iter()
        .enumerate()
        .filter(|(idx, _)| allow(*idx))
        .map(|(idx, (_, entries))| {
            let s: f32 = query
                .iter()
                .map(|&(t, qv)| {
                    entries
                        .iter()
                        .find(|(dt, _)| *dt == t)
                        .map(|(_, v)| qv * v)
                        .unwrap_or(0.0)
                })
                .sum();
            (idx, s)
        })
        .collect();
    all.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    all.truncate(topk.min(all.len()));
    all
}

#[test]
fn reference_mapped_is_zero_copy_and_matches_flat_and_brute_force() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ref_mapped.bmp");
    let mut state = 12345u64;
    let mut next_u64 = || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state >> 11
    };
    let docs: Vec<SparseDoc> = (0..517u64)
        .map(|i| {
            let mut entries: Vec<(i32, f32)> = Vec::new();
            for _ in 0..(3 + (next_u64() % 30)) {
                let t = (next_u64() % 300) as i32;
                let v = ((next_u64() % 1000) as f32) / 32.0;
                entries.push((t, v));
            }
            entries.sort_by_key(|e| e.0);
            entries.dedup_by_key(|e| e.0);
            (i, entries)
        })
        .collect();
    let bytes = encode_bmp_reference(16, IdxWidth::I32, &docs, 300);
    std::fs::write(&path, &bytes).unwrap();
    let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
    assert!(mapped.is_mapped());
    assert!(mapped.ref_mapped.is_some());
    assert_eq!(mapped.doc_count(), docs.len());
    assert_eq!(mapped.doc_id_bounds(), Some((0, docs.len() as u32 - 1)));
    let flat = BmpReader::from_bytes(&bytes, IdxWidth::I32).unwrap();
    assert!(!flat.is_mapped());
    assert_eq!(
        mapped.decode_sparse_docs(),
        docs.iter()
            .map(|(r, e)| (*r, e.clone()))
            .collect::<Vec<_>>()
    );
    let mut streamed = Vec::new();
    mapped.for_each_sparse_doc(|row, entries| streamed.push((row, entries)));
    assert_eq!(streamed, mapped.decode_sparse_docs());

    let queries = [
        vec![(1i32, 1.0f32), (5, 0.5), (7, 2.0)],
        vec![(2i32, 0.25), (100, 1.5), (199, 3.0)],
        vec![(5i32, -1.0), (9, 2.0)],
        vec![(-1i32, 1.0), (299, 0.5)],
        vec![],
    ];
    for q in &queries {
        for topk in [1usize, 5, 16, 64, 600] {
            for opts in [
                BmpSearchOptions::default(),
                BmpSearchOptions {
                    beta: 0.6,
                    ..BmpSearchOptions::default()
                },
            ] {
                let m = mapped.search(q, topk, opts);
                let f = flat.search(q, topk, opts);
                assert_eq!(m, f, "mapped vs flat query {q:?} topk {topk} opts {opts:?}");
                if opts.beta == 1.0 && q.iter().all(|(_, v)| *v >= 0.0) {
                    let exact = brute_force_topk(&docs, q, topk, |_| true);
                    // BMP skips ub==0 blocks and back-fills zero-score rows
                    // in block order, so ties at 0.0 can name different rows
                    // than a global (score, id) sort; scores and per-row
                    // exact scores must still agree.
                    assert_eq!(m.len(), exact.len());
                    for (i, &(row, score)) in m.iter().enumerate() {
                        assert!(
                            (score - exact[i].1).abs() < 1e-5,
                            "query {q:?} topk {topk}: {m:?} vs {exact:?}"
                        );
                        let (_, entries) = &docs[row];
                        let true_s: f32 = q
                            .iter()
                            .map(|&(t, qv)| {
                                entries
                                    .iter()
                                    .find(|(dt, _)| *dt == t)
                                    .map(|(_, v)| qv * v)
                                    .unwrap_or(0.0)
                            })
                            .sum();
                        assert!((true_s - score).abs() < 1e-5);
                    }
                }
            }
            let mf = mapped.search_filtered(q, topk, BmpSearchOptions::default(), |d| d % 3 == 0);
            let ff = flat.search_filtered(q, topk, BmpSearchOptions::default(), |d| d % 3 == 0);
            assert_eq!(mf, ff);
            assert!(mf.iter().all(|&(r, _)| r % 3 == 0));
        }
    }
    let _ = mapped.search(&queries[0], 10, BmpSearchOptions::default());
    assert!(
        mapped.heap_bytes() <= bytes.len() / 4 + 8192,
        "reference mapped heap {} vs image {}",
        mapped.heap_bytes(),
        bytes.len()
    );
}

#[test]
fn reference_mapped_signed_values_match_brute_force() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ref_signed.bmp");
    let docs: Vec<SparseDoc> = (0..200u64)
        .map(|i| {
            let mut e = vec![((i % 13) as i32, ((i % 7) as f32) - 3.0)];
            if i % 5 == 0 {
                e.push((20, -5.0));
            }
            (i, e)
        })
        .collect();
    let bytes = encode_bmp_reference(8, IdxWidth::I16, &docs, 32);
    std::fs::write(&path, &bytes).unwrap();
    let mapped = BmpReader::open(&path, IdxWidth::I16).unwrap();
    assert!(mapped.is_mapped());
    for q in [
        vec![(0i32, 1.0f32), (3, -2.0)],
        vec![(2i32, -1.5), (20, 1.0)],
        vec![(20i32, -3.0)],
    ] {
        for topk in [1usize, 10, 50] {
            let got = mapped.search(&q, topk, BmpSearchOptions::default());
            let exact = brute_force_topk(&docs, &q, topk, |_| true);
            for (g, e) in got.iter().zip(&exact) {
                assert!((g.1 - e.1).abs() < 1e-4, "{got:?} vs {exact:?}");
            }
        }
    }
}

#[test]
fn reference_mapped_at_embedded_offset_works_like_cold_smve_loader() {
    let dir = tempfile::tempdir().unwrap();
    let docs: Vec<SparseDoc> = (0..70u64)
        .map(|i| {
            (
                i * 3,
                vec![((i % 9) as i32, 1.0 + (i % 4) as f32), (11, 0.5)],
            )
        })
        .collect();
    let bmp = encode_bmp_reference(16, IdxWidth::I32, &docs, 16);
    for prefix_len in [16usize, 20, 37, 100] {
        let mut image = vec![0u8; prefix_len];
        image.extend_from_slice(&bmp);
        let path = dir.path().join(format!("smve_like_{prefix_len}.bin"));
        std::fs::write(&path, &image).unwrap();
        let map = crate::format::open_mapped_file(&path).unwrap();
        let r = BmpReader::open_mapped_at(map, prefix_len, IdxWidth::I32).unwrap();
        assert!(r.is_mapped());
        assert_eq!(r.doc_count(), docs.len());
        assert_eq!(
            r.decode_sparse_docs(),
            docs.iter()
                .map(|(id, e)| (*id, e.clone()))
                .collect::<Vec<_>>()
        );
        let q = vec![(2i32, 1.0), (11, 1.0)];
        assert_eq!(
            r.search(&q, 5, BmpSearchOptions::default()),
            BmpReader::from_bytes(&bmp, IdxWidth::I32).unwrap().search(
                &q,
                5,
                BmpSearchOptions::default()
            )
        );
    }
}

#[test]
fn reference_threshold_from_block_maxima_and_file_kth_are_safe() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ref_kth.bmp");
    // 100 blocks: term 1 heavy in block 0, decaying elsewhere; plus random terms.
    let mut docs: Vec<SparseDoc> = Vec::new();
    for i in 0..1600u64 {
        let b = i / 16;
        let v = if b < 3 { 50.0 - (b as f32) } else { 0.1 };
        let mut e = vec![(1i32, v)];
        if i % 3 == 0 {
            e.push((((i % 20) + 5) as i32, 0.5 + (i % 7) as f32));
        }
        docs.push((i, e));
    }
    let bytes = encode_bmp_reference(16, IdxWidth::I32, &docs, 32);
    std::fs::write(&path, &bytes).unwrap();
    let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
    assert!(mapped.is_mapped());

    // Patch file-level kth (as C++ `Optimize(topk=10)` does) for term 1.
    // kth_at = 8 (u64 term_num at 0), kth_score_at aligned 4 after kths.
    let mut patched = bytes.clone();
    let term_num = u64::from_le_bytes(patched[0..8].try_into().unwrap()) as usize;
    let kth_score_at = (8 + term_num * 4 + 3) & !3;
    // 10th largest value of term 1: blocks 0..3 contribute 16 docs of 50,49,48
    // and block 3+ have 0.1. So 10th largest posting is 50.0.
    patched[8..12].copy_from_slice(&10i32.to_le_bytes());
    patched[kth_score_at..kth_score_at + 4].copy_from_slice(&50.0f32.to_le_bytes());
    std::fs::write(&path, &patched).unwrap();
    let mapped_k = BmpReader::open(&path, IdxWidth::I32).unwrap();

    for r in [&mapped, &mapped_k] {
        for topk in [1usize, 5, 10, 30, 120] {
            for q in [vec![(1i32, 1.0f32)], vec![(1i32, 0.5), (7, 1.0)]] {
                let got = r.search(&q, topk, BmpSearchOptions::default());
                let exact = brute_force_topk(&docs, &q, topk, |_| true);
                assert_eq!(
                    got.iter().map(|&(row, _)| row).collect::<Vec<_>>(),
                    exact.iter().map(|&(row, _)| row).collect::<Vec<_>>(),
                    "topk {topk} q {q:?}: {got:?} vs {exact:?}"
                );
            }
            // Filtered queries must NOT use the global threshold (doc 0..47
            // dominate it) and still find the best allowed rows.
            let gf = r.search_filtered(&[(1, 1.0)], topk, BmpSearchOptions::default(), |d| d >= 64);
            let ef = brute_force_topk(&docs, &[(1, 1.0)], topk, |d| d >= 64);
            assert_eq!(
                gf.iter().map(|&(row, _)| row).collect::<Vec<_>>(),
                ef.iter().map(|&(row, _)| row).collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn rbmpq_mixed_block_widths_roundtrip_and_preserve_u8_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed.bmp");
    let mut docs: Vec<SparseDoc> = Vec::new();
    for i in 0..256u64 {
        let b = i / 16;
        let v = if b % 3 == 1 {
            // Non-decimal-grid float: fails exact u8 and u16 grids -> u16 lossy.
            1.2345679 + (i % 5) as f32 * 0.12345679
        } else {
            // Exact u8 grid: multiples of 0.25.
            1.0 + ((i % 4) as f32) * 0.25
        };
        docs.push((i, vec![(1, v), (2, 0.5)]));
    }
    let bytes = encode_bmp(16, IdxWidth::I32, &docs, 8);
    assert_ne!(bytes[31] & 4, 0, "expected per-block score width flag");
    let flat = BmpReader::from_bytes(&bytes, IdxWidth::I32).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
    assert!(mapped.is_mapped());
    for topk in [1usize, 7, 50] {
        assert_eq!(
            mapped.search(&[(1, 1.0), (2, 0.5)], topk, BmpSearchOptions::default()),
            flat.search(&[(1, 1.0), (2, 0.5)], topk, BmpSearchOptions::default()),
            "mapped vs flat on mixed-width RBMPQ"
        );
    }
    assert_eq!(mapped.doc_id_bounds(), Some((0, 255)));
}

#[test]
fn query_cut_bounds_only_keep_subset_but_block_scoring_uses_full_query() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("qcut.bmp");
    let docs: Vec<SparseDoc> = vec![(0, vec![(1, 10.0), (2, 1.0)]), (1, vec![(1, 5.0)])];
    let bytes = encode_bmp_reference(16, IdxWidth::I32, &docs, 8);
    std::fs::write(&path, &bytes).unwrap();
    let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
    let q = vec![(1i32, 10.0f32), (2, 1.0)];
    // beta = 0.5 drops term 2 from scoring -> doc 0 scores 100.
    let b_hits = mapped.search(
        &q,
        2,
        BmpSearchOptions {
            beta: 0.5,
            ..BmpSearchOptions::default()
        },
    );
    assert!((b_hits.iter().find(|(r, _)| *r == 0).unwrap().1 - 100.0).abs() < 1e-5);
    // query_cut = 1 restricts IVT bounds to term 1, but doc 0's block is
    // scored with the full query -> 10*10 + 1*1 = 101.
    let qc_hits = mapped.search(
        &q,
        2,
        BmpSearchOptions {
            query_cut: 1,
            ..BmpSearchOptions::default()
        },
    );
    assert!((qc_hits.iter().find(|(r, _)| *r == 0).unwrap().1 - 101.0).abs() < 1e-5);
}

#[test]
fn query_cut_zero_bound_fallback_uses_full_query_scores() {
    let dir = tempfile::tempdir().unwrap();
    // Reviewer case: block_size = 1, docs [(1,1.0)] and [(2,10.0)],
    // query [(1,2.0), (2,1.0)], topk = 2, query_cut = 1.
    let docs: Vec<SparseDoc> = vec![(0, vec![(1, 1.0)]), (1, vec![(2, 10.0)])];
    let opts = BmpSearchOptions {
        query_cut: 1,
        ..BmpSearchOptions::default()
    };
    let q = vec![(1i32, 2.0f32), (2, 1.0)];

    let ref_bytes = encode_bmp_reference(1, IdxWidth::I32, &docs, 8);
    let ref_path = dir.path().join("qc_ref.idx");
    std::fs::write(&ref_path, &ref_bytes).unwrap();
    let ref_mapped = BmpReader::open(&ref_path, IdxWidth::I32).unwrap();
    assert!(ref_mapped.is_mapped());
    let ref_flat = BmpReader::from_bytes(&ref_bytes, IdxWidth::I32).unwrap();

    let rbmp_bytes = encode_bmp(1, IdxWidth::I32, &docs, 8);
    let rbmp_path = dir.path().join("qc_rbmp.idx");
    std::fs::write(&rbmp_path, &rbmp_bytes).unwrap();
    let rbmp_mapped = BmpReader::open(&rbmp_path, IdxWidth::I32).unwrap();
    let rbmp_flat = BmpReader::from_bytes(&rbmp_bytes, IdxWidth::I32).unwrap();

    for reader in [&ref_mapped, &ref_flat, &rbmp_mapped, &rbmp_flat] {
        let hits = reader.search(&q, 2, opts);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, 1);
        assert!(
            (hits[0].1 - 10.0).abs() < 1e-5,
            "expected full-query score 10.0 for doc 1, got {hits:?}"
        );
        assert!((hits[1].1 - 2.0).abs() < 1e-5);

        let f_hits = reader.search_filtered(&q, 2, opts, |_| true);
        assert_eq!(
            f_hits, hits,
            "filtered fallback must also score with full query"
        );
    }
}

#[test]
fn derived_kth_threshold_disabled_above_supported_rank() {
    let dir = tempfile::tempdir().unwrap();
    let mut docs: Vec<SparseDoc> = Vec::new();
    for i in 0..2000u64 {
        let v = if i < 1100 {
            100.0
        } else if i < 1300 {
            1.0
        } else {
            0.01
        };
        docs.push((i, vec![(1, v)]));
    }
    // topk = 1200 (> 1024): the 1024-th block maximum is 100.0, which is NOT a
    // valid cutoff for the 1200-th score (true top-1200 needs 100 docs of 1.0).
    for (name, reader) in {
        let bytes = encode_bmp_reference(1, IdxWidth::I32, &docs, 8);
        let path = dir.path().join("topk1200.idx");
        std::fs::write(&path, &bytes).unwrap();
        let mapped = BmpReader::open(&path, IdxWidth::I32).unwrap();
        assert!(mapped.is_mapped());
        let flat = BmpReader::from_bytes(&bytes, IdxWidth::I32).unwrap();
        [("mapped", mapped), ("flat", flat)]
    } {
        let hits = reader.search(&[(1, 1.0)], 1200, BmpSearchOptions::default());
        assert_eq!(hits.len(), 1200, "{name}: expected 1200 results");
        let n100 = hits
            .iter()
            .filter(|(_, s)| (*s - 100.0).abs() < 1e-4)
            .count();
        let n1 = hits.iter().filter(|(_, s)| (*s - 1.0).abs() < 1e-4).count();
        assert_eq!(n100, 1100, "{name}: all 1100 high-score docs must survive");
        assert_eq!(
            n1, 100,
            "{name}: 100 docs scoring 1.0 must complete top-1200"
        );
        assert!(
            hits.iter().all(|(row, _)| *row < 1300),
            "{name}: no low-score doc leaked into top-1200"
        );
    }
}
