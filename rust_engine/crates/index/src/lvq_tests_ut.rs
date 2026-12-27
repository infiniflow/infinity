use super::*;

struct Rng(u64);
impl Rng {
    fn next_f32(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        let bits = (self.0 >> 33) as u32;
        bits as f32 / u32::MAX as f32
    }
    fn vector(&mut self, dim: usize, lo: f32, hi: f32) -> Vec<f32> {
        (0..dim).map(|_| lo + (hi - lo) * self.next_f32()).collect()
    }
}

fn plain_l2(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum()
}

/// Port of `test_lvq_ut.cpp`: the reconstruction error after the batch
/// mean and after a recenter is below 2% per element.
#[test]
fn reconstruction_error_is_below_two_percent() {
    let dim = 16;
    let mut rng = Rng(42);
    let vectors: Vec<Vec<f32>> = (0..32).map(|_| rng.vector(dim, 100.0, 200.0)).collect();
    let mut store = LvqStore::new(dim, Metric::L2, false);
    store.build(&vectors);
    for (i, v) in vectors.iter().enumerate() {
        let d = store.decompress(i).unwrap();
        for (j, x) in v.iter().enumerate() {
            let error = ((d[j] as f32 - x) / x).abs();
            assert!(error <= 2e-2, "vector {i} dim {j}: error {error}");
        }
    }
}

/// `AddVec` after a first batch keeps the mean; the distances stay within
/// the quantization error of the plain metric.
#[test]
fn distances_track_the_plain_metric() {
    let dim = 16;
    let mut rng = Rng(7);
    let vectors: Vec<Vec<f32>> = (0..64).map(|_| rng.vector(dim, -1.0, 1.0)).collect();
    let mut store = LvqStore::new(dim, Metric::L2, false);
    store.build(&vectors);
    for _ in 0..8 {
        let q = rng.vector(dim, -1.0, 1.0);
        let query = store.make_query(&q);
        for (i, v) in vectors.iter().enumerate() {
            let truth = plain_l2(&q, v);
            let estimate = store.distance(&query, i).unwrap();
            let tolerance = truth.abs().max(1.0) * 0.15;
            assert!(
                (estimate - truth).abs() <= tolerance,
                "i {i}: truth {truth}, estimate {estimate}"
            );
        }
    }
}

/// The borrowed two-record distance is exactly the `LvqQuery` one.
///
/// `distance_between` is the graph builder's path: it is what
/// `Store::distance_nodes` calls for every candidate comparison, so it must
/// agree with `distance(&query_at(a))` without materialising the clone
/// that `query_at` performs.
#[test]
fn borrowed_distance_matches_the_query_path() {
    let dim = 16;
    let mut rng = Rng(21);
    let vectors: Vec<Vec<f32>> = (0..32).map(|_| rng.vector(dim, -1.0, 1.0)).collect();
    for metric in [Metric::L2, Metric::Ip, Metric::Cos] {
        let mut store = LvqStore::new(dim, metric, metric == Metric::Cos);
        store.build(&vectors);
        for a in 0..store.len() {
            let q = store.query_at(a).expect("record a");
            for b in 0..store.len() {
                let via_query = store.distance(&q, b).expect("record b");
                let borrowed = store.distance_between(&q.data, &store.record(b).unwrap());
                assert_eq!(via_query, borrowed, "{metric:?} a={a} b={b}");
            }
        }
    }
}

/// Save/load round-trips the meta and every record.
#[test]
fn save_and_load_roundtrip() {
    let dim = 8;
    let mut rng = Rng(3);
    let vectors: Vec<Vec<f32>> = (0..10).map(|_| rng.vector(dim, 1.0, 2.0)).collect();
    for metric in [Metric::L2, Metric::Ip, Metric::Cos] {
        let mut store = LvqStore::new(dim, metric, metric == Metric::Cos);
        store.build(&vectors);
        let bytes = store.to_bytes();
        let (loaded, at) =
            LvqStore::from_bytes(metric, store.normalize, &bytes, store.len()).unwrap();
        assert_eq!(at, bytes.len());
        assert_eq!(loaded.mean, store.mean);
        assert_eq!(loaded.data, store.data);
        // The cosine global cache is stored as `pair<float,float>` in C++.
        if let (Some(a), Some(b)) = (store.global, loaded.global) {
            assert!((a.0 - b.0).abs() <= a.0.abs().max(1.0) * 1e-6);
            assert!((a.1 - b.1).abs() <= a.1.abs().max(1.0) * 1e-6);
        }
    }
}

/// C++: `DistFuncTest.test1` (`test_dist_func_ut.cpp`): the i8 residual
/// kernel equals the scalar int32 dot product over random vectors.
#[test]
fn i8_ip_residual_matches_the_scalar_dot_product() {
    let dim = 200;
    let vec_n = 10_000;
    let mut rng = Rng(11);
    for _ in 0..vec_n {
        let mut a = vec![0i8; dim];
        let mut b = vec![0i8; dim];
        for j in 0..dim {
            // `uniform_int_distribution<int8_t>(-128, 127)`.
            a[j] = ((rng.next_f32() * 255.0).floor() as i32 - 128) as i8;
            b[j] = ((rng.next_f32() * 255.0).floor() as i32 - 128) as i8;
        }
        let mut expected = 0i64;
        for j in 0..dim {
            expected += i64::from(a[j]) * i64::from(b[j]);
        }
        assert_eq!(i64::from(i8_ip_residual(&a, &b)), expected);
    }
}

/// Loading with a backing mapping must produce the same distances as
/// loading without one.
///
/// The mapped path is what a loaded index takes and the copying path is what
/// the builder and every existing test take, so a divergence between them
/// would mean the codes read out of a chunk are not the codes written into
/// it - silently, since a distance is still a number.
#[test]
fn mapped_codes_match_the_copied_ones() {
    let dim = 64;
    let vec_n = 256;
    let mut rng = Rng(7);
    let stored: Vec<Vec<f32>> = (0..vec_n).map(|_| rng.vector(dim, 0.0, 1.0)).collect();
    let mut built = LvqStore::new(dim, Metric::L2, false);
    for v in &stored {
        built.compress(v);
    }
    let meta = built.meta_bytes();
    let records = built.records_bytes();

    let copied =
        LvqStore::from_parts(Metric::L2, false, &meta, &records, None, vec_n).expect("copied");
    let owner: std::sync::Arc<dyn AsRef<[u8]> + Send + Sync> = std::sync::Arc::new(records.clone());
    // The window must point into the same bytes the mapping holds, so the
    // test hands `from_parts` the `Arc`'s own buffer.
    let mapped = LvqStore::from_parts(
        Metric::L2,
        false,
        &meta,
        owner.as_ref().as_ref(),
        Some(std::sync::Arc::clone(&owner)),
        vec_n,
    )
    .expect("mapped");

    assert_eq!(copied.len(), mapped.len());
    for (i, vector) in stored.iter().enumerate().take(vec_n) {
        assert_eq!(
            copied.record(i).unwrap().code.as_slice(),
            mapped.record(i).unwrap().code.as_slice(),
            "vector {i} codes differ"
        );
        // All four fields, not just the two that happen to be compared by
        // the distance: `local_0`/`local_1` are at offsets 8 and 12, which
        // is exactly where a wrong record stride would show up.
        assert_eq!(
            *copied.record(i).unwrap().header,
            *mapped.record(i).unwrap().header,
            "vector {i} header differs"
        );
        let q = mapped.make_query(vector);
        assert_eq!(
            copied.distance(&q, i).unwrap(),
            mapped.distance(&q, i).unwrap(),
            "vector {i} distance differs"
        );
    }
}

/// Reconstructs the LVQ vector a compressed record represents.
fn decode(data: &LvqData, mean: &[f64]) -> Vec<f32> {
    data.code
        .as_slice()
        .iter()
        .enumerate()
        .map(|(j, c)| data.header.scale * f32::from(*c) + data.header.bias + mean[j] as f32)
        .collect()
}

/// C++: `DistFuncTest.test2` (`test_dist_func_ut.cpp`): the LVQ L2 distance
/// equals the plain L2 of the two decompressed vectors (relative error
/// below 1e-5).
#[test]
fn lvq_l2_distance_matches_decompressed_vectors() {
    let dim = 200;
    let vec_n = 8192;
    let mut rng = Rng(5);
    let stored: Vec<Vec<f32>> = (0..vec_n).map(|_| rng.vector(dim, 0.0, 1.0)).collect();
    let queries: Vec<Vec<f32>> = (0..vec_n).map(|_| rng.vector(dim, 0.0, 1.0)).collect();
    let mut store = LvqStore::new(dim, Metric::L2, false);
    for v in &stored {
        store.compress(v);
    }
    for (i, query) in queries.iter().enumerate() {
        let q = store.make_query(query);
        let dist1 = store.distance(&q, i).unwrap();
        let qv1 = decode(q.data(), &store.mean);
        let qv2 = decode(&store.record(i).unwrap(), &store.mean);
        let dist2 = plain_l2(&qv1, &qv2);
        let err = ((dist1 - dist2) / dist1).abs();
        assert!(
            err < 1e-5,
            "vector {i}: dist1 {dist1}, dist2 {dist2}, err {err}"
        );
    }
}

/// C++: `DistFuncTest2.test2` (`test_dist_func2_ut.cpp`): the LVQ inner
/// product distance equals `-dot` of the decompressed vectors.
#[test]
fn lvq_ip_distance_matches_decompressed_vectors() {
    let dim = 128;
    let vec_n = 8192;
    let mut rng = Rng(6);
    let stored: Vec<Vec<f32>> = (0..vec_n).map(|_| rng.vector(dim, 0.0, 1.0)).collect();
    let queries: Vec<Vec<f32>> = (0..vec_n).map(|_| rng.vector(dim, 0.0, 1.0)).collect();
    let mut store = LvqStore::new(dim, Metric::Ip, false);
    for v in &stored {
        store.compress(v);
    }
    for (i, query) in queries.iter().enumerate() {
        let q = store.make_query(query);
        let dist1 = store.distance(&q, i).unwrap();
        let qv1 = decode(q.data(), &store.mean);
        let qv2 = decode(&store.record(i).unwrap(), &store.mean);
        let dist2: f32 = -qv1.iter().zip(&qv2).map(|(a, b)| a * b).sum::<f32>();
        let err = ((dist1 - dist2) / dist1).abs();
        assert!(
            err < 1e-5,
            "vector {i}: dist1 {dist1}, dist2 {dist2}, err {err}"
        );
    }
}
