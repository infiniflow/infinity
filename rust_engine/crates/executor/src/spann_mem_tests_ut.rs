use super::*;

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A file-backed handle holds one chunk per segment, and the query's answer
/// is the merge of all of them (§6, §19.3).
///
/// Each chunk only covers its own rows, so a handle that looked at one chunk
/// would miss half the table - which is what a segment-scoped dump makes
/// possible in the first place.
#[tokio::test]
async fn a_file_handle_merges_every_segment_chunk() {
    let dir = std::env::temp_dir().join(format!("spann-merge-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let options = options_from(&pairs(&[("max_partition_size", "32")])).unwrap();
    let dim = 8;
    let chunk = |name: &str, segment: u32, sign: f32| {
        // Row ids are `segment << 32 | offset`, and the chunk stores only
        // the offset (§6.2) - `write_to` refuses an id from another segment.
        let rows: Vec<(u64, Vec<f32>)> = (0..40)
            .map(|i| {
                let mut v = vec![0.0f32; dim];
                v[0] = sign * (1.0 + i as f32 * 0.01);
                v[1] = (i % 5) as f32 * 0.1;
                ((u64::from(segment) << 32) | i as u64, v)
            })
            .collect();
        let index = SpannIndex::build(rows, options.clone()).unwrap();
        let path = dir.join(name);
        storage::knn_index::spann::write_to(&index, &path, segment).unwrap();
        let opened = storage::knn_index::spann::FileIndex::open(&path, &options).unwrap();
        Arc::new(FileChain {
            chain: Arc::new(storage::knn_index::spann::ChunkChain::from_layers(
                vec![Arc::new(opened)],
                &options,
            )),
            covered: 40,
        })
    };
    let handle = SpannHandle::File(vec![chunk("seg0.idx", 0, 1.0), chunk("seg1.idx", 1, -1.0)]);
    assert_eq!(handle.len(), 80, "coverage is the sum of the chains");
    // Coverage is the catalog prefix per segment: a larger extent leaves
    // only the rows beyond it uncovered, and an absent segment is uncovered
    // in full.
    assert_eq!(
        handle.uncovered_ranges(&[(0, 40), (1, 40)]),
        Some(Vec::new())
    );
    assert_eq!(
        handle.uncovered_ranges(&[(0, 42), (1, 40)]),
        Some(vec![(40, 42)])
    );
    assert_eq!(
        handle.uncovered_ranges(&[(0, 40), (2, 5)]),
        Some(vec![(2u64 << 32, (2u64 << 32) | 5)])
    );

    // The origin is between the two clusters, so the six nearest rows are
    // three from each side: a merge that stopped at one chunk would answer
    // with a single sign.
    let hits = handle.search(&vec![0.0f32; dim], 6, Some(8)).await;
    assert_eq!(hits.len(), 6);
    let first = hits.iter().filter(|(id, _)| *id >> 32 == 0).count();
    let second = hits.iter().filter(|(id, _)| *id >> 32 == 1).count();
    assert!(
        first > 0 && second > 0,
        "both segments must contribute: {hits:?}"
    );
    assert_eq!(handle.row_ids().len(), 80);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parses_every_documented_option() {
    let opts = options_from(&pairs(&[
        ("metric", "cosine"),
        ("max_partition_size", "64"),
        ("min_partition_size", "16"),
        ("fill_factor", "0.75"),
        ("encode", "rabitq"),
        ("num_centroids", "32"),
        ("kmeans_iterations", "4"),
        ("seed", "42"),
        ("beam", "6"),
    ]))
    .unwrap();
    assert_eq!(opts.metric, Metric::Cos);
    assert_eq!(opts.max_partition_size, 64);
    assert_eq!(opts.min_partition_size, 16);
    assert!((opts.fill_factor - 0.75).abs() < 1e-6);
    assert_eq!(opts.encode, Encode::Rabitq);
    assert_eq!(opts.root_fanout, 32);
    assert_eq!(opts.kmeans_iterations, 4);
    assert_eq!(opts.seed, 42);
    assert_eq!(opts.base_beam, 6);
}

#[test]
fn defaults_are_the_designs_p0_values() {
    let opts = options_from(&[]).unwrap();
    assert_eq!(opts.metric, Metric::L2);
    assert_eq!(opts.max_partition_size, 128);
    assert_eq!(opts.base_beam, 8);
    assert_eq!(opts.encode, Encode::Rabitq);
}

#[test]
fn rejects_unknown_and_out_of_range_options() {
    assert!(options_from(&pairs(&[("M", "16")])).is_err());
    assert!(options_from(&pairs(&[("METRIC", "hamming")])).is_err());
    assert!(options_from(&pairs(&[("BEAM", "0")])).is_err());
    assert!(options_from(&pairs(&[("FILL_FACTOR", "2.0")])).is_err());
    assert!(options_from(&pairs(&[("SEED", "abc")])).is_err());
}

#[test]
fn builds_and_answers() {
    let rows: Vec<(u64, Vec<f32>)> = (0..200)
        .map(|i| {
            (
                i as u64,
                (0..32).map(|d| ((i * 7 + d * 3) % 29) as f32).collect(),
            )
        })
        .collect();
    let options = options_from(&pairs(&[("max_partition_size", "32")])).unwrap();
    let index = SpannIndex::build(rows.clone(), options).unwrap();
    assert_eq!(index.len(), 200);
    let hits = index.search(&rows[0].1, 10, None);
    assert_eq!(hits.len(), 10);
    assert!(
        hits.iter().any(|(id, _)| *id == 0),
        "the row itself is a hit"
    );
}

#[test]
fn empty_input_is_reported_as_invalid() {
    assert!(SpannIndex::build(Vec::new(), Options::default()).is_err());
}

#[test]
fn the_mem_index_row_bound_follows_max_partition_size() {
    let opts = options_from(&pairs(&[("max_partition_size", "32")])).unwrap();
    assert_eq!(mem_dump_threshold(&opts), 32 * MEM_INDEX_DUMP_FACTOR);
    // The default (128) is 8192 rows: small enough that a checkpoint-less
    // import dumps long before the list dominates the query.
    assert_eq!(
        mem_dump_threshold(&Options::default()),
        128 * MEM_INDEX_DUMP_FACTOR
    );
    // Never zero, so the check cannot fire on an empty list forever.
    let mut tiny = opts.clone();
    tiny.max_partition_size = 0;
    assert_eq!(mem_dump_threshold(&tiny), 1);
}

#[test]
fn candidate_budget_follows_the_reference_formula() {
    // k=10, beam=32, multiplier=50: 12 + ⌊5·log2(10)⌋·50 = 812.
    assert_eq!(candidate_budget(10, 32, 50), 812);
    // A narrower beam narrows the pool; multiplier 0 keeps only `results`.
    assert_eq!(candidate_budget(10, 8, 50), 462);
    assert_eq!(candidate_budget(10, 32, 0), 12);
    // Never below the requested top-n, never above the I/O ceiling.
    assert_eq!(candidate_budget(1, 2, 0), 10);
    assert_eq!(candidate_budget(100, 2048, 100), MAX_RERANK_CANDIDATES);
}

fn tail_rows(n: usize, dim: usize, clusters: usize) -> Vec<(u64, Vec<f32>)> {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 40) as f32 / (1u32 << 24) as f32
    };
    let centres: Vec<Vec<f32>> = (0..clusters)
        .map(|_| (0..dim).map(|_| next() * 2.0 - 1.0).collect())
        .collect();
    (0..n)
        .map(|i| {
            let centre = &centres[i % clusters];
            // Spread comparable to the inter-centre distance: a 1-bit code
            // is a *direction* estimate, so a cluster of near-identical
            // points measures the quantizer's noise, not the index.
            let v: Vec<f32> = (0..dim)
                .map(|d| centre[d] + (next() * 2.0 - 1.0) * 0.8)
                .collect();
            (i as u64, v)
        })
        .collect()
}

#[test]
fn a_tail_answers_for_every_row_it_holds() {
    let dim = 64;
    let rows = tail_rows(600, dim, 16);
    let opts = Options::default();
    let tail = SpannTail::new(dim, opts).unwrap();
    for (id, v) in &rows {
        tail.insert(*id, v).unwrap();
    }
    assert_eq!(tail.len(), 600);
    assert_eq!(tail.row_ids().len(), 600);
    // A row inserted a moment ago is *visible*: the tail scans to the end
    // while it is below the dump threshold.
    // What the engine consumes is a *candidate set*: the executor rescores
    // every candidate exactly, so the assertion is that a row is among the
    // candidates its own vector asks for, and that top-1 stays high enough
    // to catch a broken walk.
    let mut top1 = 0;
    let mut found = 0;
    for (id, v) in &rows {
        let hits = tail.search(v, 16, None);
        if hits.first().map(|(got, _)| *got) == Some(*id) {
            top1 += 1;
        }
        if hits.iter().any(|(got, _)| *got == *id) {
            found += 1;
        }
    }
    assert!(top1 >= 510, "top-1 self-query {top1}/600");
    assert_eq!(found, 600, "candidate recall {found}/600");
}

#[test]
fn publishing_a_segment_keeps_other_pending_rows() {
    let tail = SpannTail::new(2, Options::default()).unwrap();
    let next_segment = 1u64 << 32;
    for id in [0, 1, next_segment] {
        tail.insert(id, &[1., 0.]).unwrap();
    }
    let before = tail.mem_usage();
    tail.retire_range(0..1);
    assert!(tail.mem_usage() < before);
    assert_eq!(tail.row_ids(), [1, next_segment]);
    tail.retire_range(next_segment..next_segment + 1);
    assert_eq!(tail.row_ids(), [1]);
    tail.retire_range(1..2);
    assert!(tail.row_ids().is_empty());
}

#[test]
fn a_deleted_row_leaves_the_tail() {
    let dim = 32;
    let rows = tail_rows(200, dim, 8);
    let tail = SpannTail::new(dim, Options::default()).unwrap();
    for (id, v) in &rows {
        tail.insert(*id, v).unwrap();
    }
    let gone: std::collections::HashSet<u64> = rows[..50].iter().map(|(id, _)| *id).collect();
    tail.forget(&gone);
    assert_eq!(tail.len(), 150);
    assert_eq!(tail.row_ids().len(), 150);
    // The deleted rows must not come back through a query either.
    for (id, v) in &rows[..50] {
        let answered = tail
            .search(v, 10, None)
            .into_iter()
            .any(|(got, _)| got == *id);
        assert!(!answered, "row {id} was deleted but a query returned it");
    }
}

#[test]
fn concurrent_inserts_and_queries_keep_every_row() {
    let dim = 48;
    let rows = std::sync::Arc::new(tail_rows(1600, dim, 16));
    let tail = SpannTail::new(
        dim,
        Options {
            kmeans_iterations: 4,
            ..Options::default()
        },
    )
    .unwrap();

    let writers: Vec<_> = (0..4)
        .map(|w| {
            let tail = Arc::clone(&tail);
            let rows = Arc::clone(&rows);
            std::thread::spawn(move || {
                for (i, (id, v)) in rows.iter().enumerate() {
                    if i % 4 == w {
                        tail.insert(*id, v).unwrap();
                    }
                }
            })
        })
        .collect();
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let tail = Arc::clone(&tail);
            let rows = Arc::clone(&rows);
            std::thread::spawn(move || {
                for probe in 0..64 {
                    let (id, v) = &rows[(probe * 7) % rows.len()];
                    let hits = tail.search(v, 3, None);
                    assert!(hits.len() <= 3);
                    // A row either is not inserted yet or must be found;
                    // nothing may be answered with a wrong id, and the
                    // walk must not panic on a concurrent split.
                    if !hits.is_empty() {
                        assert!(hits.iter().all(|(got, _)| *got < rows.len() as u64));
                    }
                    let _ = id;
                }
            })
        })
        .collect();
    for handle in writers {
        handle.join().unwrap();
    }
    for handle in readers {
        handle.join().unwrap();
    }

    assert_eq!(tail.len(), rows.len(), "no insert may be lost");
    assert_eq!(tail.row_ids().len(), rows.len());
    // 1600 rows over 16 clusters at 48d is where a 1-bit code starts to
    // blur inside a cluster; the engine's own budget is wider than 32
    // candidates, so this is a floor, not the operating point.
    let mut found = 0;
    for (id, v) in rows.iter() {
        if tail.search(v, 32, None).iter().any(|(got, _)| *got == *id) {
            found += 1;
        }
    }
    // This test is about concurrency, not the quantizer: it checks that a
    // parallel insert loses nothing and that a query never panics on a
    // split. The recall floor is loose on purpose.
    assert!(
        found >= rows.len() * 9 / 10,
        "candidate recall {found}/{}",
        rows.len()
    );
}
