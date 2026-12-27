use super::*;
use crate::vector::l2_sq;

fn clustered(n: usize, dim: usize, clusters: usize) -> Vec<(u64, Vec<f32>)> {
    (0..n)
        .map(|i| {
            let c = i % clusters;
            let v: Vec<f32> = (0..dim)
                .map(|d| {
                    let base = ((c * 31 + d * 7) % 41) as f32 - 20.0;
                    // Intra-cluster spread comparable to the inter-cluster
                    // distance: a 1-bit code is relative, so a test with
                    // near-identical points inside a cluster measures noise,
                    // not recall.
                    base + ((i * 13 + d * 5) % 17) as f32 * 0.5
                })
                .collect();
            (i as u64, v)
        })
        .collect()
}

/// Independent pseudo-random value per `(row, dim)`: the realistic shape for
/// a recall test (the clustered fixture is a 1-D manifold, which a 1-bit
/// code cannot represent).
fn noise(i: usize, d: usize) -> f32 {
    let mut x = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (d as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    ((x >> 40) as f32 / 16_777_216.0) * 2.0 - 1.0
}

fn random_points(n: usize, dim: usize, clusters: usize) -> Vec<(u64, Vec<f32>)> {
    (0..n)
        .map(|i| {
            let c = i % clusters;
            let v: Vec<f32> = (0..dim)
                .map(|d| noise(c * 7919 + d, 3) * 20.0 + noise(i, d) * 3.0)
                .collect();
            (i as u64, v)
        })
        .collect()
}

fn exact(rows: &[(u64, Vec<f32>)], q: &[f32], k: usize) -> Vec<u64> {
    let mut scored: Vec<(u64, f32)> = rows.iter().map(|(id, v)| (*id, l2_sq(q, v))).collect();
    scored.sort_by(|a, b| a.1.total_cmp(&b.1));
    scored.into_iter().take(k).map(|(id, _)| id).collect()
}

fn opts(max_partition_size: usize, encode: Encode) -> Options {
    Options {
        metric: Metric::L2,
        max_partition_size,
        min_partition_size: 8,
        fill_factor: 0.9,
        encode,
        kmeans_iterations: 8,
        seed: 12345,
        base_beam: 8,
        root_fanout: 64,
        // The tree tests build trees on purpose: the degradation gate lives in
        // the executor's DDL/query path, not here.
        min_rows: 0,
        adaptive_beam: false,
    }
}

/// A partition's member count is a `u16` on disk (`writer::META_ENTRY`), so a
/// wider partition would truncate the count and lose rows on reload.
#[test]
fn validate_rejects_a_partition_too_wide_for_the_on_disk_count() {
    let mut o = opts(64, Encode::Rabitq);
    o.max_partition_size = u16::MAX as usize + 1;
    assert!(o.validate().is_err(), "the count would not fit");
    o.max_partition_size = u16::MAX as usize;
    assert!(o.validate().is_ok(), "the widest partition that fits");
}

#[test]
fn tree_invariants_hold() {
    let rows = clustered(700, 8, 7);
    let index = SpannIndex::build(rows.clone(), opts(64, Encode::Rabitq)).unwrap();
    assert_eq!(index.len(), 700);
    assert!(index.height() >= 2, "height {}", index.height());

    let mut covered = 0usize;
    for p in index.partitions() {
        if p.is_leaf() {
            assert!(p.len() <= 64, "leaf too large: {}", p.len());
            covered += p.len();
        } else {
            assert!(!p.children.is_empty(), "branch without children");
            for child in &p.children {
                let c = index
                    .store()
                    .partition(*child)
                    .unwrap_or_else(|| panic!("dangling child {child}"));
                assert_eq!(p.level, c.level + 1, "level(§3 I3) violated");
            }
        }
    }
    assert_eq!(covered, 700, "every row is in exactly one leaf");
    let root = index.store().partition(ROOT_KEY).unwrap();
    assert_eq!(root.level, index.height());
}

#[test]
fn encode_none_reproduces_the_exact_top_k() {
    let rows = clustered(600, 8, 6);
    let index = SpannIndex::build(rows.clone(), opts(48, Encode::None)).unwrap();
    for query in rows.iter().take(12) {
        let got: Vec<u64> = index
            .search(&query.1, 10, Some(usize::MAX))
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(got, exact(&rows, &query.1, 10), "query row {}", query.0);
    }
}

/// The same exactness check in the *tight* distance regime, where every
/// squared distance is below 1 (normalised embeddings look like this).
///
/// It is a regression guard for the radius prune: that test used to compare
/// the partition's **distance** bound against the **squared** k-th score,
/// which silently dropped partitions whose bound sat between `kth` and
/// `√kth` - the band this fixture fills, and the reason a cosine index lost
/// recall that an L2 fixture never showed.
/// A filtered search answers from the admitted rows only, with the mask
/// tested per slot (§12.5).
///
/// The old path asked for `k / selectivity` candidates and filtered them
/// afterwards, so a 1%-selective filter over 20k rows asked for the whole
/// table and decoded it. Here the answer must equal the exact best among the
/// admitted rows for every mask.
#[test]
fn filtered_search_answers_from_the_admitted_rows() {
    let rows = random_points(400, 8, 6);
    let index = SpannIndex::build(rows.clone(), opts(32, Encode::Rabitq)).unwrap();

    // One admitted row: whatever the beam, that row is the only answer.
    let one = common::RowMask::from_rows([rows[7].0].into_iter().collect());
    let hits = index.search_filtered(&rows[200].1, 5, Some(usize::MAX), &one);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, rows[7].0);

    // A sparse mask: the answer must be the exact best *among the mask*.
    let mask = common::RowMask::from_rows(
        rows.iter()
            .map(|(id, _)| *id)
            .filter(|id| id % 97 == 0)
            .collect(),
    );
    let query = &rows[123].1;
    let mut want: Vec<(u64, f32)> = rows
        .iter()
        .filter(|(id, _)| mask.contains(*id))
        .map(|(id, v)| {
            let d: f32 = v
                .iter()
                .zip(query.iter())
                .map(|(a, b)| (a - b) * (a - b))
                .sum();
            (*id, d)
        })
        .collect();
    want.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    let got = index.search_filtered(query, 3, Some(usize::MAX), &mask);
    assert_eq!(got.len(), 3, "the mask has enough rows: {got:?}");
    assert_eq!(
        got.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        want.iter().take(3).map(|(id, _)| *id).collect::<Vec<_>>()
    );
    assert!(got.iter().all(|(id, _)| mask.contains(*id)));
}

#[test]
fn tight_cluster_reproduces_the_exact_top_k() {
    let rows: Vec<(u64, Vec<f32>)> = random_points(400, 16, 5)
        .into_iter()
        .map(|(id, v)| (id, v.into_iter().map(|x| x / 100.0).collect()))
        .collect();
    let index = SpannIndex::build(rows.clone(), opts(32, Encode::None)).unwrap();
    for query in rows.iter().take(12) {
        let got: Vec<u64> = index
            .search(&query.1, 10, Some(usize::MAX))
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(got, exact(&rows, &query.1, 10), "query row {}", query.0);
    }
}

#[test]
fn rabitq_keeps_recall_high() {
    // 64d: a 1-bit-per-dimension code only becomes accurate once the
    // dimension is high enough for the sign approximation to average out
    // (at 8d the estimator is genuinely noisy — see §11.3's dim thresholds).
    let rows = random_points(600, 64, 8);
    // `max_partition_size = 128` with 600 rows gives ~8 leaves, which the
    // default beam of 8 covers completely: the only loss left is the codec.
    let index = SpannIndex::build(rows.clone(), opts(128, Encode::Rabitq)).unwrap();
    let mut hits = 0usize;
    let mut total = 0usize;
    for query in rows.iter().take(20) {
        let want = exact(&rows, &query.1, 10);
        let candidates = index.search(&query.1, 100, None);
        let got = reranked_top_k(&rows, candidates, &query.1, 10);
        hits += got.iter().filter(|id| want.contains(id)).count();
        total += want.len();
    }
    let recall = hits as f32 / total as f32;
    assert!(recall >= 0.9, "recall@10 after rerank = {recall}");
}

/// The production shape of a query (`D1`): the index returns `ef`
/// candidates ranked by the 1-bit estimate, and the caller re-scores them
/// exactly. A 1-bit code is accurate to ~1% of the cosine, which is far too
/// coarse to order distances that differ by 1%, but it is plenty to pick the
/// right handful of rows.
fn reranked_top_k(
    rows: &[(u64, Vec<f32>)],
    candidates: Vec<(u64, f32)>,
    q: &[f32],
    k: usize,
) -> Vec<u64> {
    let mut scored: Vec<(u64, f32)> = candidates
        .into_iter()
        .map(|(id, _)| (id, l2_sq(q, &rows[id as usize].1)))
        .collect();
    scored.sort_by(|a, b| a.1.total_cmp(&b.1));
    scored.into_iter().take(k).map(|(id, _)| id).collect()
}

#[test]
fn build_is_deterministic() {
    let rows = clustered(300, 6, 5);
    let a = SpannIndex::build(rows.clone(), opts(32, Encode::Rabitq)).unwrap();
    let b = SpannIndex::build(rows, opts(32, Encode::Rabitq)).unwrap();
    let ca: Vec<(u32, Vec<f32>)> = a
        .partitions()
        .iter()
        .map(|p| (p.key, p.centroid.clone()))
        .collect();
    let cb: Vec<(u32, Vec<f32>)> = b
        .partitions()
        .iter()
        .map(|p| (p.key, p.centroid.clone()))
        .collect();
    assert_eq!(ca, cb);
}

/// A tree whose branches end at different levels is still fully searchable.
///
/// The bisection splits by row count, so `2·max + 1` rows leave one side that
/// fits in a partition and a sibling that does not - and the parent then sits
/// two levels above that leaf. The descent used to walk into the leaf's empty
/// child list and drop its rows, and `collapse_top` used to orphan it by
/// re-parenting only the nodes of one level.
#[test]
fn mixed_depth_branches_stay_reachable() {
    let max = 64;
    let rows = random_points(2 * max + 1, 8, 5);
    // `root_fanout = 2` collapses a single level, so the shallow branch stays
    // where the bisection left it instead of being flattened by the new root.
    let mixed = Options {
        root_fanout: 2,
        ..opts(max, Encode::Rabitq)
    };
    let index = SpannIndex::build(rows.clone(), mixed).unwrap();
    let store = index.store();
    let straddles = index.partitions().iter().any(|p| {
        !p.is_leaf()
            && p.children.iter().any(|c| {
                store
                    .partition(*c)
                    .is_some_and(|child| p.level > child.level + 1)
            })
    });
    assert!(
        straddles,
        "the fixture did not produce a mixed-depth branch"
    );
    let mut stack = vec![store.root()];
    let mut covered = 0usize;
    while let Some(key) = stack.pop() {
        let p = store.partition(key).expect("every child is a partition");
        if p.is_leaf() {
            covered += p.len();
        } else {
            stack.extend(p.children.iter().copied());
        }
    }
    assert_eq!(covered, rows.len(), "a leaf is unreachable from the root");
    // A probe wide enough to visit every partition returns every row: the
    // shallow leaves are scanned like any other.
    let got = index.search(&rows[7].1, rows.len(), Some(usize::MAX));
    assert_eq!(got.len(), rows.len(), "the descent skipped a branch");
}

#[test]
fn small_input_stays_a_single_leaf() {
    let rows = clustered(10, 4, 2);
    let index = SpannIndex::build(rows, opts(128, Encode::Rabitq)).unwrap();
    assert_eq!(index.height(), 1);
    assert_eq!(index.partitions().len(), 1);
    assert!(index.search(&[0.0, 0.0, 0.0, 0.0], 3, None).len() == 3);
}

#[test]
fn rejects_bad_input() {
    let err = SpannIndex::build(Vec::new(), Options::default()).unwrap_err();
    assert!(matches!(err, SpannError::Empty));

    let rows = vec![(1u64, vec![1.0f32, 2.0]), (2, vec![1.0])];
    let err = SpannIndex::build(rows, Options::default()).unwrap_err();
    assert!(matches!(err, SpannError::DimensionMismatch { .. }));

    let bad = Options {
        base_beam: 0,
        ..Options::default()
    };
    assert!(matches!(
        SpannIndex::build(vec![(1, vec![1.0])], bad).unwrap_err(),
        SpannError::InvalidOption("beam", _)
    ));
}

#[test]
fn search_tolerates_a_wrong_query_dimension() {
    let rows = clustered(20, 4, 2);
    let index = SpannIndex::build(rows, opts(16, Encode::Rabitq)).unwrap();
    assert!(index.search(&[1.0, 2.0], 5, None).is_empty());
}

/// `beam` bounds the leaf scans of an **unfiltered** query.
///
/// The budget check was gated on `allowed.is_some()`, and `allowed` is
/// `None` when the query carries no mask, so a plain search probed every
/// leaf: `beam` was a no-op and the latency ceiling it exists for was gone.
/// A beam of one has to reach fewer leaves than the whole tree.
#[test]
fn beam_bounds_an_unfiltered_search() {
    let rows = random_points(2_000, 32, 64);
    let index = SpannIndex::build(rows.clone(), opts(32, Encode::None)).unwrap();
    let q = &rows[7].1;

    let wide = index.search(q, 10, None);
    let narrow = index.search(q, 10, Some(1));
    // Both answer, but a single-leaf probe cannot reach the whole tree; the
    // results must differ unless the nearest rows all live in one leaf.
    assert_eq!(wide.len(), 10);
    assert_eq!(narrow.len(), 10);
    let differing = wide
        .iter()
        .filter(|(id, _)| !narrow.iter().any(|(n, _)| n == id))
        .count();
    assert!(
        differing > 0,
        "beam=1 must not scan every leaf; it returned the full-tree answer"
    );
}

/// Cosine trees normalize rows and queries inside the index and rank by
/// `-cosine`; large norm differences must not change the exact answer.
#[test]
fn cosine_normalizes_norm_varying_vectors() {
    let mut o = opts(16, Encode::None);
    o.metric = crate::vector::Metric::Cos;
    // Directions spread over the sphere, norms varying by 10^4.
    let mut rows: Vec<(u64, Vec<f32>)> = Vec::new();
    for i in 0..240usize {
        let s = i as f32;
        let base = [
            (s * 0.73).sin() + 0.5,
            (s * 1.37).cos() - 0.2,
            (s * 0.41).sin() + 0.1,
            (s * 0.93).cos() + 0.3,
        ];
        let norm = 0.01 * 10f32.powf((i % 5) as f32);
        rows.push((i as u64, base.iter().map(|x| x * norm).collect()));
    }
    let index = SpannIndex::build(rows.clone(), o.clone()).unwrap();
    let q = [2.0f32, -1.0, 0.5, 1.5];
    let qn = q.iter().map(|x| x * x).sum::<f32>().sqrt();
    let mut exact: Vec<(f32, u64)> = rows
        .iter()
        .map(|(id, v)| {
            let vn = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            let dot: f32 = v.iter().zip(&q).map(|(a, b)| a * b).sum();
            (-dot / (vn * qn), *id)
        })
        .collect();
    exact.sort_by(|a, b| a.0.total_cmp(&b.0));
    let got = index.search(&q, 8, Some(usize::MAX));
    let got_ids: Vec<u64> = got.iter().map(|(id, _)| *id).collect();
    let exact_ids: Vec<u64> = exact.iter().take(8).map(|(_, id)| *id).collect();
    assert_eq!(got_ids, exact_ids, "cosine top-8 must match brute force");
}

/// Inner-product trees score by `-q·o` (norm-preserving) and match brute
/// force on norm-varying rows.
#[test]
fn inner_product_preserves_norm_and_scores() {
    let mut o = opts(16, Encode::None);
    o.metric = crate::vector::Metric::Ip;
    let rows: Vec<(u64, Vec<f32>)> = (0..240usize)
        .map(|i| {
            let d = i as f32 * 0.17;
            let norm = 0.5 + (i % 7) as f32 * 1.5;
            (
                i as u64,
                vec![d.cos() * norm, d.sin() * norm, (d * 0.5).cos() * norm, 0.3],
            )
        })
        .collect();
    let index = SpannIndex::build(rows.clone(), o).unwrap();
    let q = [1.3f32, -2.1, 0.7, 1.1];
    let mut exact: Vec<(f32, u64)> = rows
        .iter()
        .map(|(id, v)| {
            let dot: f32 = v.iter().zip(&q).map(|(a, b)| a * b).sum();
            (-dot, *id)
        })
        .collect();
    exact.sort_by(|a, b| a.0.total_cmp(&b.0));
    let got = index.search(&q, 8, Some(usize::MAX));
    let got_ids: Vec<u64> = got.iter().map(|(id, _)| *id).collect();
    let exact_ids: Vec<u64> = exact.iter().take(8).map(|(_, id)| *id).collect();
    assert_eq!(got_ids, exact_ids, "IP top-8 must match brute force");
}
