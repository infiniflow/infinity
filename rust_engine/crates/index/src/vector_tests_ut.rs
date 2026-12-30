use super::*;

fn dataset(n: usize, dims: usize) -> Vec<Vec<f32>> {
    let mut rng = Rng::new(42);
    (0..n)
        .map(|_| (0..dims).map(|_| (rng.unit() as f32) * 10.0).collect())
        .collect()
}

#[test]
fn flat_exact_top1() {
    let data = dataset(50, 4);
    let mut f = FlatIndex::new(4);
    for v in &data {
        f.add(v);
    }
    let r = f.search(&data[7], 1);
    assert_eq!(r[0].0, 7);
    assert!(r[0].1 < 1e-5);
}

#[test]
fn hnsw_finds_exact_vector() {
    let data = dataset(300, 8);
    let mut h = HnswIndex::new(8, 16, 64, 64);
    for v in &data {
        h.add(v);
    }
    let r = h.search(&data[123], 1);
    assert_eq!(r[0].0, 123);
}

/// `add_batch` must answer the same queries as `add`, including the metric
/// variants: the parallel path samples the levels up front and builds the
/// top vertex first, so a mistake there shows up as a wrong answer rather
/// than a crash.
#[tokio::test]
async fn batch_build_matches_serial_answers() {
    let data = dataset(1200, 8);
    let mut serial = HnswIndex::new(8, 16, 100, 64);
    let mut parallel = HnswIndex::new(8, 16, 100, 64);
    for v in &data {
        serial.add(v);
    }
    // The batch takes the bucket-parallel path, on the blocking pool.
    let built = parallel.add_batch(&data, 4).await;
    assert_eq!(built, data.len());
    assert_eq!(parallel.len(), serial.len());
    let mut rng = Rng::new(11);
    let mut hits = 0usize;
    for _ in 0..40 {
        let q: Vec<f32> = (0..8).map(|_| (rng.unit() as f32) * 10.0).collect();
        let want: Vec<usize> = serial
            .search_with_ef(&q, 5, 100)
            .into_iter()
            .map(|(i, _)| i)
            .collect();
        let got: Vec<usize> = parallel
            .search_with_ef(&q, 5, 100)
            .into_iter()
            .map(|(i, _)| i)
            .collect();
        let want: HashSet<usize> = want.into_iter().collect();
        hits += got.iter().filter(|i| want.contains(i)).count();
    }
    let recall = hits as f64 / (40 * 5) as f64;
    assert!(recall >= 0.9, "parallel graph diverged: recall {recall}");
    parallel.check().expect("parallel graph is well formed");

    // A search can descend through any upper-layer neighbour. Each must
    // exist on that layer and have a path back into the base graph.
    for node in 0..parallel.len() {
        for layer in 1..=parallel.level_of(node) {
            for neighbor in parallel.neighbors(layer, node) {
                assert!(
                    parallel.level_of(neighbor) >= layer,
                    "{node} -> {neighbor} on layer {layer}"
                );
            }
        }
    }
    let reachable = parallel.search_candidates(&data[0], data.len());
    assert_eq!(reachable.len(), data.len(), "unreachable layer-0 vertices");
}

/// A quantized store takes the same bucket-parallel build as the plain one.
///
/// `HnswHandler::InsertVecs` does not branch on the store type: it stores
/// the batch and builds `[start, end)` in buckets. Keeping LVQ/RaBitQ on
/// the serial path made an LVQ index build on one core, so this pins both
/// the parallelism (the batch path is entered, the graph is well formed)
/// and the answers (they match a serial build of the same data).
#[tokio::test]
async fn quantized_batch_build_matches_serial_answers() {
    let data = dataset(1200, 8);
    for encoding in [HnswEncoding::Lvq, HnswEncoding::Rabitq] {
        let mut serial = HnswIndex::with_encoding(8, 16, 100, 64, Metric::L2, encoding);
        serial.train_store(&data, None);
        for v in &data {
            serial.add(v);
        }
        let mut parallel = HnswIndex::with_encoding(8, 16, 100, 64, Metric::L2, encoding);
        parallel.train_store(&data, None);
        let built = parallel.add_batch(&data, 4).await;
        assert_eq!(built, data.len());
        assert_eq!(parallel.len(), serial.len());
        // A serial build must not have been taken: with 1200 vertices and 4
        // threads the batch path splits into buckets, and every one of them
        // is reachable from the entry point.
        parallel.check().expect("parallel graph is well formed");
        let mut rng = Rng::new(11);
        let mut hits = 0usize;
        for _ in 0..40 {
            let q: Vec<f32> = (0..8).map(|_| (rng.unit() as f32) * 10.0).collect();
            let want: HashSet<usize> = serial
                .search_with_ef(&q, 5, 100)
                .into_iter()
                .map(|(i, _)| i)
                .collect();
            hits += parallel
                .search_with_ef(&q, 5, 100)
                .into_iter()
                .filter(|(i, _)| want.contains(i))
                .count();
        }
        let recall = hits as f64 / (40 * 5) as f64;
        assert!(
            recall >= 0.9,
            "{encoding:?} parallel graph diverged: recall {recall}"
        );
    }
}

/// A batch added to a non-empty index must not build the entry vertex
/// twice.
///
/// `add_batch` builds the batch's highest-level vertex first (Phase A) and
/// then runs the buckets. Covering `[base, n)` outright scheduled that
/// vertex a second time, and a second `Build` replaces its neighbour list -
/// so the links Phase A established could disappear, and reverse pruning
/// while rebuilding it could drop other vertices' links to it.
///
/// Asserted on the bucket plan rather than on the finished graph: whether a
/// rebuild actually loses a link depends on the data, so a graph-shaped
/// assertion can pass on a broken plan.
#[test]
fn a_batch_on_a_populated_index_builds_each_vertex_once() {
    // A batch over several buckets where the entry sits in the middle of
    // one of them - the case that used to schedule it twice.
    let (base, n, entry, threads) = (1200, 5000, 2600usize, 2);
    let buckets = crate::parallel_build::build_buckets(base, n, Some(entry), threads);

    // Every bucket is one contiguous run, and the batch is covered exactly
    // once except for the prebuilt vertex. Cutting the entry out (instead
    // of skipping it inside its bucket) would put two adjacent ranges in
    // flight, whose reverse-link writes are what makes a build
    // order-dependent.
    let whole = crate::parallel_build::buckets_of(base, n, threads);
    assert_eq!(
        buckets.iter().map(|(s, e, _)| (*s, *e)).collect::<Vec<_>>(),
        whole,
        "bucket boundaries must be the reference's"
    );
    assert_eq!(
        buckets
            .iter()
            .filter_map(|(_, _, skip)| *skip)
            .collect::<Vec<_>>(),
        vec![entry],
        "the prebuilt entry is skipped by exactly one bucket"
    );
    for (start, end, skip) in &buckets {
        assert!(start < end, "empty bucket {start}..{end}");
        assert!(
            skip.is_none_or(|p| *start <= p && p < *end),
            "a bucket skips a vertex outside its range"
        );
    }

    // An entry from an older batch is below `base`: no bucket skips it.
    let older = crate::parallel_build::build_buckets(base, n, None, threads);
    assert_eq!(
        older.iter().map(|(s, e, _)| (*s, *e)).collect::<Vec<_>>(),
        whole
    );
    assert!(older.iter().all(|(_, _, skip)| skip.is_none()));
}
#[test]
fn hnsw_recall_vs_flat() {
    let data = dataset(400, 8);
    let mut flat = FlatIndex::new(8);
    let mut hnsw = HnswIndex::new(8, 16, 100, 100);
    for v in &data {
        flat.add(v);
        hnsw.add(v);
    }
    let mut rng = Rng::new(7);
    let mut hits = 0;
    let mut total = 0;
    for _ in 0..30 {
        let q: Vec<f32> = (0..8).map(|_| (rng.unit() as f32) * 10.0).collect();
        let exact: HashSet<usize> = flat.search(&q, 5).into_iter().map(|(i, _)| i).collect();
        let approx: HashSet<usize> = hnsw.search(&q, 5).into_iter().map(|(i, _)| i).collect();
        hits += exact.intersection(&approx).count();
        total += 5;
    }
    let recall = hits as f64 / total as f64;
    assert!(recall >= 0.8, "recall too low: {recall}");
}

/// Copies of a few vectors fill each other's neighbour lists at distance zero.
/// Every row must still be found: a search as wide as the graph returns all of
/// them, whichever vector it starts near.
#[tokio::test]
async fn copies_of_a_vector_stay_reachable() {
    const ROWS: usize = 1200;
    let distinct = dataset(4, 8);
    let data: Vec<&[f32]> = (0..ROWS).map(|i| distinct[i % 4].as_slice()).collect();
    for encoding in [HnswEncoding::Plain, HnswEncoding::Lvq] {
        for threads in [1, 4] {
            let mut index = HnswIndex::with_encoding(8, 16, 50, 64, Metric::L2, encoding);
            index.train_store(&data, None);
            index.add_batch(&data, threads).await;
            index.check().expect("the graph is well formed");
            for query in &distinct {
                let found = index.search_candidates(query, ROWS).len();
                assert_eq!(found, ROWS, "{encoding:?}, {threads} threads");
            }
        }
    }
}
