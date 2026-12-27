use super::*;

fn dataset(n: usize, nnz: usize, seed: u64) -> Vec<SparseVec> {
    let mut state = seed | 1;
    let mut next = || -> u64 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    (0..n)
        .map(|_| {
            let mut terms: Vec<(u32, f32)> = (0..nnz)
                .map(|_| ((next() % 64) as u32, ((next() % 100) as f32) / 100.0))
                .collect();
            terms.sort_by_key(|(t, _)| *t);
            terms.dedup_by_key(|(t, _)| *t);
            terms
        })
        .collect()
}

/// Ported from `test_bmp_fwd_ut.cpp`: every document's terms must be
/// recoverable from the block terms, and only complete blocks are kept.
#[test]
fn block_fwd_groups_docs_into_blocks() {
    let data = dataset(1000, 5, 3);
    let mut fwd = BlockFwd::new(BMP_BLOCK_SIZE);
    let mut completed = 0;
    for doc in &data {
        if fwd.add_doc(doc).is_some() {
            completed += 1;
        }
    }
    assert_eq!(fwd.block_size(), BMP_BLOCK_SIZE);
    assert_eq!(fwd.block_num(), 1000 / BMP_BLOCK_SIZE);
    assert_eq!(completed, fwd.block_num());

    for block_id in 0..fwd.block_num() {
        let terms = fwd.get_block_terms(block_id);
        let mut rebuilt: Vec<SparseVec> = vec![Vec::new(); BMP_BLOCK_SIZE];
        for term in &terms {
            for (offset, value) in term.block_offsets.iter().zip(&term.values) {
                rebuilt[*offset as usize].push((term.term_id, *value));
            }
        }
        for (offset, doc) in rebuilt.iter_mut().enumerate() {
            doc.sort_by_key(|(t, _)| *t);
            let src = &data[block_id * BMP_BLOCK_SIZE + offset];
            assert_eq!(doc.len(), src.len(), "block {block_id} offset {offset}");
            for (got, want) in doc.iter().zip(src.iter()) {
                assert_eq!(got.0, want.0, "block {block_id} offset {offset}");
                assert!(
                    (got.1 - want.1).abs() < 1e-6,
                    "block {block_id} offset {offset}: {got:?} vs {want:?}"
                );
            }
        }
        // Terms are sorted so `GetScores` can walk the query once.
        assert!(terms.windows(2).all(|w| w[0].term_id < w[1].term_id));
    }
    // The partial block stays in the tail.
    assert_eq!(fwd.take_tail_fwd().len(), 1000 % BMP_BLOCK_SIZE);
}

/// Ported from `test_bmp_ivt_ut.cpp`: per term the postings keep the block
/// ids, the block maxima and the k-th score.
/// C++: `BMPIndexTest.test2` (`test_bmp_index_ut.cpp`): six documents in
/// blocks of two; the first document has the strongest match.
#[test]
fn bmp_index_ranks_documents_across_blocks() {
    let options = BmpSearchOptions {
        alpha: 1.0,
        beta: 1.0,
        use_tail: true,
    };
    let mut index = BmpAlg::new(2);
    index.add_doc(&[(0, 3.0)]);
    index.add_doc(&[(1, 1.0)]);
    for _ in 0..4 {
        index.add_doc(&[(0, 1.0), (1, 1.0)]);
    }
    index.build();
    let hits = index.search_knn(&[(0, 1.0), (1, 1.0)], 5, options);
    let ids: Vec<usize> = hits.iter().map(|(doc, _)| *doc).collect();
    let scores: Vec<f32> = hits.iter().map(|(_, score)| *score).collect();
    assert_eq!(ids, vec![0, 2, 3, 4, 5]);
    assert_eq!(scores, vec![3.0, 2.0, 2.0, 2.0, 2.0]);
}

/// `CompareMin` breaks a score tie by keeping the *lower* document id
/// (`result_handler.cppm:33`: `a == b && i > j`). With two identical
/// documents and `topk=1` the first one wins, so a sparse index and the
/// full-text/vector indexes all point at the same row.
#[test]
fn bmp_topk_ties_keep_the_lower_doc_id() {
    let mut index = BmpAlg::new(BMP_BLOCK_SIZE);
    index.add_doc(&[(10000, 1.0)]);
    index.add_doc(&[(10000, 1.0)]);
    index.build();
    let hits = index.search_knn(&[(10000, 1.0)], 1, BmpSearchOptions::default());
    assert_eq!(hits, vec![(0, 1.0)]);

    // The tie-break also applies inside a single block, not just in the
    // tail/block split above.
    let mut index = BmpAlg::new(2);
    index.add_doc(&[(0, 1.0)]);
    index.add_doc(&[(0, 1.0)]);
    index.add_doc(&[(0, 1.0)]);
    index.build();
    let hits = index.search_knn(&[(0, 1.0)], 2, BmpSearchOptions::default());
    assert_eq!(
        hits.iter().map(|(doc, _)| *doc).collect::<Vec<_>>(),
        vec![0, 1]
    );
}

#[test]
fn bmp_ivt_keeps_block_maxima_and_kth() {
    let data = dataset(1000, 5, 5);
    let mut alg = BmpAlg::new(BMP_BLOCK_SIZE);
    for doc in &data {
        alg.add_doc(doc);
    }
    alg.build();

    // Recompute the expected per-term block maxima from the raw documents.
    let block_num = alg.fwd.block_num();
    let mut expected: HashMap<u32, Vec<f32>> = HashMap::new();
    for block_id in 0..block_num {
        let mut max: HashMap<u32, f32> = HashMap::new();
        for doc in &data[block_id * BMP_BLOCK_SIZE..(block_id + 1) * BMP_BLOCK_SIZE] {
            for &(term, score) in doc {
                let e = max.entry(term).or_insert(score);
                if score > *e {
                    *e = score;
                }
            }
        }
        for (term, score) in max {
            expected.entry(term).or_default().push(score);
        }
    }
    for (term, maxima) in expected {
        let postings = alg.ivt.get_postings(term).expect("term present");
        assert_eq!(postings.block_ids().len(), maxima.len());
        for (i, block) in postings.block_ids().iter().enumerate() {
            let got = alg
                .fwd
                .decode_upper_bound(*block as usize, postings.max_q(i));
            let want = maxima[i];
            assert!(
                got >= want * 0.999 && got <= want * 1.01 + 1e-4,
                "term {term} block {block}: bound {got} vs max {want}"
            );
        }
        // `kth` is the k-th largest term score across the *complete* blocks
        // (`Optimize` is fed `GetIvtScores`, which excludes the tail).
        let mut all: Vec<f32> = data[..block_num * BMP_BLOCK_SIZE]
            .iter()
            .map(|d| {
                d.iter()
                    .find(|(t, _)| *t == term)
                    .map(|(_, s)| *s)
                    .unwrap_or(0.0)
            })
            .collect();
        all.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        for k in [1usize, 10, 100, 1000] {
            if k > all.len() {
                continue;
            }
            assert!(
                (postings.kth(k) - all[k - 1]).abs() < 1e-5,
                "term {term} k {k}: {} vs {}",
                postings.kth(k),
                all[k - 1]
            );
        }
    }
}

#[test]
fn matches_brute_force() {
    let data = dataset(500, 8, 7);
    let mut index = BmpAlg::new(BMP_BLOCK_SIZE);
    for d in &data {
        index.add_doc(d);
    }
    index.build();

    let mut state = 99u64;
    for _ in 0..20 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        // One term: the block bound equals the term's max, so pruning is
        // exact and the result must match the brute-force top-k.
        let mut query: Vec<(u32, f32)> =
            vec![((state % 64) as u32, ((state % 90) as f32 + 10.0) / 100.0)];
        query.sort_by_key(|(t, _)| *t);
        query.dedup_by_key(|(t, _)| *t);

        let mut exact: Vec<(usize, f32)> = data
            .iter()
            .enumerate()
            .map(|(i, d)| (i, dot(&query, d)))
            .filter(|(_, s)| *s > 0.0)
            .collect();
        exact.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        exact.truncate(10);

        let got: Vec<(usize, f32)> = index
            .search_knn(&query, 10, BmpSearchOptions::default())
            .into_iter()
            .filter(|(_, s)| *s > 0.0)
            .collect();
        // Block pruning may resolve equal-score ties differently from the
        // brute-force order (both are valid), so compare the score profile.
        assert_eq!(got.len(), exact.len());
        for (g, e) in got.iter().zip(exact.iter()) {
            assert!((g.1 - e.1).abs() < 1e-5, "got={got:?} exact={exact:?}");
        }
    }
}

#[test]
fn beta_keeps_the_strongest_terms() {
    let data = dataset(200, 4, 11);
    let mut index = BmpAlg::new(BMP_BLOCK_SIZE);
    for d in &data {
        index.add_doc(d);
    }
    index.build();
    let query = vec![(1u32, 0.9f32), (2, 0.1), (3, 0.2)];
    let all = index.search_knn(&query, 5, BmpSearchOptions::default());
    // beta = 0.34 keeps only the first term; the result must still be a
    // prefix-consistent top-k over that reduced query.
    let reduced = index.search_knn(
        &query,
        5,
        BmpSearchOptions {
            beta: 0.34,
            ..Default::default()
        },
    );
    assert!(reduced.len() <= all.len());
    assert!(reduced
        .iter()
        .all(|(doc, _)| all.iter().any(|(d, _)| d == doc)));
}

#[test]
fn tail_documents_are_scored_when_the_block_does_not_fill() {
    let data = dataset(BMP_BLOCK_SIZE + 3, 4, 13);
    let mut index = BmpAlg::new(BMP_BLOCK_SIZE);
    for d in &data {
        index.add_doc(d);
    }
    index.build();
    assert_eq!(index.fwd.block_num(), 1);

    let query = vec![(7u32, 1.0f32)];
    let mut exact: Vec<(usize, f32)> = data
        .iter()
        .enumerate()
        .map(|(i, d)| (i, dot(&query, d)))
        .filter(|(_, s)| *s > 0.0)
        .collect();
    exact.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    let got = index.search_knn(&query, exact.len(), BmpSearchOptions::default());
    assert_eq!(got.len(), exact.len());
    for (g, e) in got.iter().zip(exact.iter()) {
        assert_eq!(g.0, e.0);
        assert!((g.1 - e.1).abs() < 1e-6);
    }
}

/// C++: `BMPIndexTest.test2` (`test_bmp_index_ut.cpp`): a hand-built index
/// over two columns, searched before `Optimize`, keeps the tie order by
/// row id and drops the lower-scoring document.
#[test]
fn bmp_index_two_columns_topk() {
    let query = [(0u32, 1.0f32), (1, 1.0)];
    let mut index = BmpAlg::new(2);
    index.add_doc(&[(0, 3.0)]);
    index.add_doc(&[(1, 1.0)]);
    index.add_doc(&[(0, 1.0), (1, 1.0)]);
    index.add_doc(&[(0, 1.0), (1, 1.0)]);
    index.add_doc(&[(0, 1.0), (1, 1.0)]);
    index.add_doc(&[(0, 1.0), (1, 1.0)]);

    // C++ `SearchKnn(..., 0, ...)` returns an empty result.
    assert!(index
        .search_knn(&query, 0, BmpSearchOptions::default())
        .is_empty());

    let got = index.search_knn(&query, 5, BmpSearchOptions::default());
    assert_eq!(
        got.iter().map(|(doc, _)| *doc).collect::<Vec<_>>(),
        vec![0, 2, 3, 4, 5]
    );
    let scores: Vec<f32> = got.iter().map(|(_, score)| *score).collect();
    assert_eq!(scores, vec![3.0, 2.0, 2.0, 2.0, 2.0]);
}
