use super::*;

#[test]
fn parses_both_option_forms() {
    let o = KnnScanOptions::parse(Some("nprobe = 16; ef=64"), "topn=3;threshold=0.85");
    assert_eq!(o.nprobe, Some(16));
    assert_eq!(o.ef, Some(64));
    assert_eq!(o.threshold, Some(0.85));
    // WITH wins over the legacy string.
    let o = KnnScanOptions::parse(Some("threshold=1.5"), "threshold=0.5");
    assert_eq!(o.threshold, Some(1.5));
    assert_eq!(KnnScanOptions::parse(None, ""), KnnScanOptions::default());
}

#[tokio::test]
async fn dense_query_values_match_string_items() {
    let rows = vec![
        (0usize, vec![Value::Str("[1.0, 0.0]".to_string())]),
        (1usize, vec![Value::Str("[0.0, 1.0]".to_string())]),
    ];
    let keep = |_: &[Value]| true;
    let items: Vec<String> = vec!["0.0".into(), "1.0".into()];
    let values: Vec<f64> = vec![0.0, 1.0];
    let mut scan = PhysicalKnnScan {
        column_index: 0,
        column_type: "EMBEDDING(FLOAT,2)",
        is_sparse: false,
        is_tensor: false,
        is_bit_sparse: false,
        query_items: &items,
        query_values: None,
        query_elem_type: None,
        topn: 2,
        metric: "cosine",
        threshold: None,
        rows: &rows,
        vector_candidates: None,
    };
    let none = HashMap::new();
    let from_items = scan.execute(&keep, &none, &none).await.unwrap().scored;
    scan.query_items = &[];
    scan.query_values = Some(&values);
    let from_values = scan.execute(&keep, &none, &none).await.unwrap().scored;
    assert_eq!(from_items, from_values);
    assert_eq!(from_values.len(), 2);
}

fn scan(metric: &str, threshold: Option<f64>) -> PhysicalKnnScan<'_> {
    PhysicalKnnScan {
        column_index: 0,
        column_type: "EMBEDDING(FLOAT,2)",
        is_sparse: false,
        is_tensor: false,
        is_bit_sparse: false,
        query_items: &[],
        query_values: None,
        query_elem_type: None,
        topn: 2,
        metric,
        threshold,
        rows: &[],
        vector_candidates: None,
    }
}

#[tokio::test]
async fn topn_reserves_before_retaining_a_score() {
    let memory = std::sync::Arc::new(std::sync::Mutex::new(
        materialization::Materialization::new(2 * size_of::<(usize, f64, f64)>()),
    ));
    materialization::scope(memory, async {
        let mut top = scan("l2", None).topn_collector();
        top.push((1, 1.0, 0.0)).unwrap();
        assert!(matches!(
            top.push((2, 0.5, 1.0)),
            Err(crate::Error::ResourceLimit(_))
        ));
        assert_eq!(top.into_rows(), vec![(1, 1.0, 0.0)]);
    })
    .await;
}

/// C++ `PhysicalKnnScan::Execute` finish: similarity metrics rank
/// descending, distance metrics ascending; equal scores keep the lower
/// row id; `threshold` and `topn` apply after ordering.
#[test]
fn finishing_batches_then_merging_equals_finishing_everything() {
    // The streamed rerank (statements.rs) scores the candidate pool one
    // batch at a time and finishes each batch to its own top-n. This is the
    // property that makes it exact: the global top-n is the top-n of the
    // union of the per-batch top-ns, for any monotone ranking key.
    let scored: Vec<(usize, f64, f64)> = (0..40)
        .map(|i| (i, 1.0 / (i as f64 + 1.0), i as f64))
        .collect();
    let scan = scan("l2", None);

    let all = scan.finish(KnnScanOperatorState {
        scored: scored.clone(),
        use_sim: false,
    });

    let mut merged: Vec<(usize, f64, f64)> = Vec::new();
    for batch in scored.chunks(7) {
        let part = scan.finish(KnnScanOperatorState {
            scored: batch.to_vec(),
            use_sim: false,
        });
        merged.extend(part.scored);
    }
    let merged = scan.finish(KnnScanOperatorState {
        scored: merged,
        use_sim: false,
    });
    assert_eq!(merged.scored, all.scored);
}

/// The running collector and the per-block `keep_topn` must agree: it
/// replaced the latter on the exact scan's hot path, and a difference would
/// silently change which rows a query returns.
#[test]
fn the_running_collector_matches_keep_topn() {
    for (metric, threshold) in [
        ("l2", None),
        ("ip", None),
        ("cosine", None),
        ("l2", Some(2.0)),
        ("ip", Some(0.5)),
    ] {
        let scan = scan(metric, threshold);
        // Ties on both the score and the id, so the tie-break rule is
        // exercised too.
        let scored: Vec<(usize, f64, f64)> = (0..50)
            .map(|i| {
                let sim = (i % 5) as f64 / 5.0;
                (i, sim, 1.0 - sim)
            })
            .collect();

        let mut expected = scan.keep_topn(scored.clone());
        let mut got = {
            let mut top = scan.topn_collector();
            for row in scored.iter().copied() {
                top.push(row).unwrap();
            }
            top.into_rows()
        };
        // Both are unordered; the caller's `finish` is what orders them.
        expected.sort_unstable_by_key(|r| r.0);
        got.sort_unstable_by_key(|r| r.0);
        assert_eq!(got, expected, "metric={metric} threshold={threshold:?}");
    }
}

#[test]
fn finish_ranks_by_metric_and_applies_threshold_and_topn() {
    let state = KnnScanOperatorState {
        scored: vec![(3, 0.2, 0.8), (1, 0.9, 0.1), (2, 0.7, 0.3), (4, 0.9, 0.1)],
        use_sim: true,
    };
    let out = scan("cosine", Some(0.5)).finish(state);
    assert_eq!(out.scored, vec![(1, 0.9, 0.1), (4, 0.9, 0.1)]);

    let state = KnnScanOperatorState {
        scored: vec![(3, 0.2, 0.8), (1, 0.9, 0.1), (2, 0.7, 0.3), (4, 0.9, 0.1)],
        use_sim: false,
    };
    let out = scan("l2", Some(0.5)).finish(state);
    assert_eq!(out.scored, vec![(1, 0.9, 0.1), (4, 0.9, 0.1)]);
}

/// A tail the search skipped because a build held it is not covered, even when
/// the build ends before the coverage check: its rows go to the exact scan.
#[tokio::test]
async fn a_tail_that_unlocks_after_the_search_is_not_covered() {
    let options = crate::blocks::index_chunk::HnswOptions::from_options(&[]);
    let tail = |row: u64| {
        let mut tail = crate::hnsw_mem::HnswIndexInMem::new_with(2, &options, 0);
        tail.insert_recovery_batch(vec![(row, vec![1.0, 0.0])]);
        std::sync::Arc::new(tokio::sync::Mutex::new(tail))
    };
    let mems = [tail(1), tail(2)];

    let build = mems[1].lock().await;
    let searched = Engine::lock_idle_tails(&mems);
    drop(build);

    let covered = Engine::knn_hnsw_covered(&[], &searched, 1).unwrap();
    assert_eq!(covered, HashSet::from([1]));
}
