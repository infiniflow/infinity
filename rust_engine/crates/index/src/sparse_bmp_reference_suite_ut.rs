//! Ports of `BMPIndexTest.test1` (`test_bmp_index_ut.cpp`): search
//! accuracy against the exact ground truth, before and after a disk
//! round trip. The C++ test instantiates four type/compression
//! combinations; the Rust implementation is type-erased, so the two block
//! layouts are exercised instead.

use super::*;
use storage::bmp::{write_bmp_file, BmpReader, IdxWidth};

fn dataset(rows: usize, cols: usize, sparsity: f32) -> Vec<Vec<(u32, f32)>> {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || -> u64 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    (0..rows)
        .map(|_| {
            let count = (cols as f32 * sparsity) as usize;
            let mut seen = std::collections::HashSet::new();
            let mut row = Vec::with_capacity(count);
            while row.len() < count {
                let term = (next() % cols as u64) as u32;
                if seen.insert(term) {
                    let value = (next() % 10_000) as f32 / 1000.0;
                    row.push((term, value));
                }
            }
            row.sort_by_key(|(term, _)| *term);
            row
        })
        .collect()
}

fn groundtruth(
    dataset: &[Vec<(u32, f32)>],
    query: &[(u32, f32)],
    topk: usize,
    cols: usize,
) -> Vec<u32> {
    let mut scores = vec![0.0f32; dataset.len()];
    for &(term, value) in query {
        let _ = cols;
        for (row, doc) in dataset.iter().enumerate() {
            if let Some((_, doc_value)) = doc.iter().find(|(t, _)| *t == term) {
                scores[row] += value * doc_value;
            }
        }
    }
    let mut hits: Vec<(u32, f32)> = scores
        .into_iter()
        .enumerate()
        .map(|(row, score)| (row as u32, score))
        .collect();
    hits.sort_by(|a, b| b.1.total_cmp(&a.1));
    hits.truncate(topk);
    hits.into_iter().map(|(row, _)| row).collect()
}

fn assert_accuracy(hits: &[(usize, f32)], gt: &[u32]) -> (usize, usize) {
    let got: std::collections::HashSet<u32> = hits.iter().map(|(doc, _)| *doc as u32).collect();
    (gt.iter().filter(|row| got.contains(row)).count(), gt.len())
}

/// C++: `BMPIndexTest.test1`.
///
/// The C++ case instantiates four `(DataType, IdxType, BMPCompressType)`
/// combinations; this port is type-erased to `f32` and always uses the
/// compressed block layout, so the two block sizes that change the block
/// layout are exercised. `test_query` runs before and after `Optimize`,
/// rejects `topk == 0`, and every save/load/mmap variant must still answer
/// with the same top-k as the in-memory index.
#[test]
fn bmp_index_accuracy_and_disk_roundtrip() {
    let rows = 1000;
    let cols = 1000;
    let corpus = dataset(rows, cols, 0.05);
    let queries = dataset(100, cols, 0.05);
    let gt: Vec<Vec<u32>> = queries
        .iter()
        .map(|q| groundtruth(&corpus, q, 10, cols))
        .collect();

    let accuracy = |index: &BmpAlg| -> (usize, usize) {
        let mut hit = 0;
        let mut total = 0;
        for (q, gt) in queries.iter().zip(&gt) {
            let hits = index.search_knn(q, 10, BmpSearchOptions::default());
            let (h, t) = assert_accuracy(&hits, gt);
            hit += h;
            total += t;
        }
        (hit, total)
    };

    for block_size in [8usize, 64] {
        let options = BmpSearchOptions {
            alpha: 1.0,
            beta: 1.0,
            use_tail: true,
            query_cut: 0,
        };
        let mut index = BmpAlg::new(block_size);
        for doc in &corpus {
            index.add_doc(doc);
        }
        // C++ `test_query`: an empty top-k asks for nothing.
        assert!(index.search_knn(&queries[0], 0, options).is_empty());

        // C++ runs `test_query` once before `Optimize` (no k-th score
        // table yet, so every block is a candidate).
        let (hit, total) = accuracy(&index);
        assert!(
            hit as f32 >= total as f32 * 0.9,
            "pre-optimize block {block_size}: {hit}/{total}"
        );

        index.build();
        let (hit, total) = accuracy(&index);
        assert!(
            hit as f32 >= total as f32 * 0.9,
            "block {block_size}: {hit}/{total}"
        );

        // Disk round trip: the same corpus through the C++ BMP layout, and
        // every query must return the same top-k as the memory index.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bmp.idx");
        let docs: Vec<storage::bmp::SparseDoc> = corpus
            .iter()
            .enumerate()
            .map(|(row, doc)| {
                (
                    row as u64,
                    doc.iter().map(|(t, v)| (*t as i32, *v)).collect(),
                )
            })
            .collect();
        write_bmp_file(&path, block_size, IdxWidth::I32, &docs, cols).unwrap();
        let reader = BmpReader::open(&path, IdxWidth::I32).unwrap();
        assert_eq!(reader.doc_count(), rows);
        assert!(reader.search(&[], 0, Default::default()).is_empty());

        let mut hit = 0;
        let mut total = 0;
        for (q, gt) in queries.iter().zip(&gt) {
            let mem_hits = index.search_knn(q, 10, options);
            let query: Vec<(i32, f32)> = q.iter().map(|(t, v)| (*t as i32, *v)).collect();
            let disk_hits = reader.search(&query, 10, Default::default());
            assert_eq!(disk_hits.len(), mem_hits.len());
            for (mem, disk) in mem_hits.iter().zip(&disk_hits) {
                assert_eq!(mem.0, disk.0, "doc id differs across the round trip");
                // Scores are quantized to u8/u16 in both backings; the
                // remaining difference is one f32 rounding step from the
                // block accumulation order, not a posting mismatch.
                assert!(
                    (mem.1 - disk.1).abs() < 1e-3,
                    "score differs across the round trip block {block_size} doc {}: {:?} vs {:?}",
                    mem.0,
                    mem.1,
                    disk.1
                );
            }
            let (h, t) = assert_accuracy(&disk_hits, gt);
            hit += h;
            total += t;
        }
        assert!(
            hit as f32 >= total as f32 * 0.9,
            "disk block {block_size}: {hit}/{total}"
        );
    }
}

/// The tail is scored against the query, independently of the block loop.
///
/// The tail's scores never enter `upper_bounds` (accumulated per posting
/// block), so the block loop's early stop carries no information about it.
/// Gating the tail scoring on that flag dropped tail rows that beat every
/// block document. This pins the invariant: the best tail document wins
/// top-1 even though a full block already filled the heap.
#[test]
fn bmp_tail_documents_are_scored_after_a_full_heap() {
    let options = BmpSearchOptions {
        alpha: 1.0,
        beta: 1.0,
        use_tail: true,
        query_cut: 0,
    };
    let mut index = BmpAlg::new(16);
    // The first block fills top-1 at 10. The second block's upper bound
    // is 5, so it triggers the early stop before the tail is scored.
    for _ in 0..16 {
        index.add_doc(&[(0, 10.0)]);
    }
    for _ in 0..16 {
        index.add_doc(&[(0, 5.0)]);
    }
    // The tail's first document scores far higher than any block document.
    index.add_doc(&[(0, 1000.0)]);
    index.add_doc(&[(0, 1.0)]);
    index.add_doc(&[(0, 1.0)]);
    // A live memory index has no precomputed k-th score. Both blocks reach
    // the loop, including the weaker one that stops it.

    let hits = index.search_knn(&[(0, 1.0)], 1, options);
    assert_eq!(
        hits.first().map(|(doc, _)| *doc),
        Some(32),
        "the tail's strongest document must win top-1: {hits:?}"
    );
    // And with `use_tail` off it is not consulted, as the flag says.
    let off = BmpSearchOptions {
        use_tail: false,
        ..options
    };
    let hits = index.search_knn(&[(0, 1.0)], 1, off);
    assert_eq!(hits.first().map(|(doc, _)| *doc), Some(0));
}

#[test]
fn signed_values_and_queries_match_brute_force() {
    // Values and query weights of both signs: the old `max` block bound
    // was not an upper bound, so pruning could drop the true top-k.
    let docs: Vec<SparseVec> = vec![
        vec![(0, -10.0), (1, 2.0)],
        vec![(0, 5.0), (1, -3.0)],
        vec![(0, -2.0), (1, 4.0)],
        vec![(0, 1.0), (1, 1.0)],
        vec![(0, 8.0)],
        vec![(1, -8.0)],
    ];
    let queries = [
        vec![(0u32, 1.0f32), (1, 1.0)],
        vec![(0, -1.0), (1, -1.0)],
        vec![(0, 2.0), (1, -0.5)],
        vec![(1, 1.0)],
    ];
    let mut index = BmpAlg::new(2);
    for doc in &docs {
        index.add_doc(doc);
    }
    index.build();
    for query in &queries {
        let got = index.search_knn(query, 4, BmpSearchOptions::default());
        let mut exact: Vec<(usize, f32)> = docs
            .iter()
            .enumerate()
            .map(|(i, d)| (i, dot(query, d)))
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
fn filtered_search_does_not_prune_pruned_by_all_document_threshold() {
    // Block 0 has the high-score rows that attain the k-th threshold;
    // block 1 holds the only allowed row. Disabling the threshold for
    // filtered searches is required or the answer is empty.
    let mut index = BmpAlg::new(16);
    for _ in 0..16 {
        index.add_doc(&[(0, 10.0)]);
    }
    for _ in 0..16 {
        index.add_doc(&[(0, 1.0)]);
    }
    index.build();
    let mut allowed = vec![false; 32];
    allowed[16] = true;
    let got =
        index.search_knn_filtered(&[(0, 1.0)], 1, BmpSearchOptions::default(), Some(&allowed));
    assert_eq!(got, vec![(16, 1.0)]);

    // Unfiltered top-1 still comes from block 0.
    let got = index.search_knn(&[(0, 1.0)], 1, BmpSearchOptions::default());
    assert_eq!(got.first().map(|(doc, _)| *doc), Some(0));
}

#[test]
fn incremental_appends_after_build_are_searchable() {
    let mut index = BmpAlg::new(4);
    for i in 0..20 {
        index.add_doc(&[(0, i as f32)]);
    }
    index.build();
    // Append enough rows to form new blocks and cross a threshold refresh.
    for i in 20..600 {
        index.add_doc(&[(0, i as f32)]);
    }
    let got = index.search_knn(&[(0, 1.0)], 1, BmpSearchOptions::default());
    assert_eq!(got, vec![(599, 599.0)]);
    assert!(index.heap_bytes() > 0);
}

#[test]
fn large_incremental_appends_match_brute_force() {
    let mut docs = dataset(1024, 64, 0.25);
    let mut index = BmpAlg::new(16);
    for doc in &docs {
        index.add_doc(doc);
    }
    index.build();
    // Cross two threshold-refresh doublings after build.
    let extra = dataset(2048, 64, 0.25);
    for doc in &extra {
        index.add_doc(doc);
    }
    docs.extend(extra);
    assert_eq!(index.len(), docs.len());
    let state_seed: u64 = 0xDEAD_BEEF;
    for qn in 0..8u64 {
        let mut q: SparseVec = (0..4)
            .map(|k| {
                let t = ((state_seed.wrapping_mul(qn + 1).wrapping_add(k * 17)) % 64) as u32;
                (t, 0.5 + (k as f32) * 0.25)
            })
            .collect();
        q.sort_by_key(|(t, _)| *t);
        q.dedup_by_key(|(t, _)| *t);
        let mut exact: Vec<(usize, f32)> = docs
            .iter()
            .enumerate()
            .map(|(i, d)| (i, dot(&q, d)))
            .collect();
        exact.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        exact.truncate(10);
        let got = index.search_knn(&q, 10, BmpSearchOptions::default());
        assert_eq!(got.len(), exact.len(), "query {qn}");
        for (g, e) in got.iter().zip(&exact) {
            assert!((g.1 - e.1).abs() < 1e-5, "query {qn}: {got:?} vs {exact:?}");
            assert_eq!(g.0, e.0, "query {qn}: {got:?} vs {exact:?}");
        }
    }
}
