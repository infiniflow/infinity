use super::*;

/// Two clusters at ±2 with **signed** per-dimension jitter.
///
/// The sign spread matters: 1-bit RaBitQ keeps only the sign of each
/// component relative to the centroid, so an all-positive data set (the
/// first version of this helper) gives every row nearly the same code and
/// no split can separate them. Real embeddings are zero-mean; this mirrors
/// that.
fn points(n: usize, dim: usize) -> Vec<(u64, Vec<f32>)> {
    (0..n)
        .map(|i| {
            let mut v = Vec::with_capacity(dim);
            for d in 0..dim {
                let centre = if i % 2 == 0 { -2.0 } else { 2.0 };
                let jitter = (((i * 131 + d * 17) % 199) as f32 / 199.0 - 0.5) * 2.0;
                v.push(centre + jitter);
            }
            (i as u64, v)
        })
        .collect()
}

/// Zero-mean rows: every dimension changes sign from row to row, which is
/// what a 1-bit code can separate.
///
/// [`points`] cannot answer a `k = 1` self-query: inside a cluster its
/// `±2` centre plus `±1` jitter never crosses zero, so the residual is
/// dominated by a direction every row shares, and `(i − j)·131 ≡ ±1
/// (mod 199)` additionally puts exact near-duplicate rows 0.11 apart. Both
/// make the true nearest neighbour of a row *not* the row itself.
fn noise_points(n: usize, dim: usize) -> Vec<(u64, Vec<f32>)> {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 40) as f32 / (1u64 << 24) as f32
    };
    (0..n)
        .map(|i| {
            // Two uniforms: zero mean, triangular, sign changes per row.
            let v: Vec<f32> = (0..dim).map(|_| next() + next() - 1.0).collect();
            (i as u64, v)
        })
        .collect()
}

/// A clustered fixture: `clusters` centres with `noise` jitter around them,
/// which is what a SPANN tree is for (a leaf is only useful when its
/// centroid says something about where its rows are).
fn clustered_points(n: usize, dim: usize, clusters: usize, noise: f32) -> Vec<(u64, Vec<f32>)> {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 40) as f32 / (1u64 << 24) as f32
    };
    let centres: Vec<Vec<f32>> = (0..clusters)
        .map(|_| (0..dim).map(|_| next() * 2.0 - 1.0).collect())
        .collect();
    (0..n)
        .map(|i| {
            let centre = &centres[i % clusters];
            let v: Vec<f32> = centre.iter().map(|x| x + (next() - 0.5) * noise).collect();
            (i as u64, v)
        })
        .collect()
}

/// Rows on a low-dimensional manifold: `intrinsic` orthonormal directions in
/// a `dim`-dimensional space, plus a little noise off the manifold.
///
/// This is the structure a real embedding has (a 1536d BERT vector does not
/// fill its 1536 dimensions), and it is what makes an inverted tree worth
/// having: the ambient dimension sets the code width, the *intrinsic* one
/// sets how far apart the neighbours are. Isotropic noise at the ambient
/// dimension has no neighbourhoods to find at 128d - every pair of rows is
/// roughly as far apart as the leaf radius, so no code can rank them.
fn manifold_points(n: usize, dim: usize, intrinsic: usize, noise: f32) -> Vec<(u64, Vec<f32>)> {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 40) as f32 / (1u64 << 24) as f32
    };
    let basis: Vec<Vec<f32>> = (0..intrinsic)
        .map(|_| {
            let mut v: Vec<f32> = (0..dim).map(|_| next() * 2.0 - 1.0).collect();
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= norm;
            }
            v
        })
        .collect();
    (0..n)
        .map(|i| {
            let mut v = vec![0.0f32; dim];
            for axis in &basis {
                let c = next() * 2.0 - 1.0;
                for (x, b) in v.iter_mut().zip(axis) {
                    *x += c * b;
                }
            }
            for x in &mut v {
                *x += (next() - 0.5) * noise;
            }
            (i as u64, v)
        })
        .collect()
}

/// Inserts `pts` through `idx`, keeping each insert's latency: the point of
/// a realtime mode is the tail, not the total.
fn timed_inserts(
    idx: &mut IncIndex,
    pts: &[(u64, Vec<f32>)],
    lookup: &dyn Fn(u64) -> Option<Vec<f32>>,
) -> (Vec<u32>, std::time::Duration) {
    let mut micros = Vec::with_capacity(pts.len());
    let mut fixups = std::time::Duration::ZERO;
    for (id, v) in pts {
        let at = std::time::Instant::now();
        idx.insert(*id, v).unwrap();
        micros.push(at.elapsed().as_micros().min(u32::MAX as u128) as u32);
        // The batch boundary: the drain is where the split cost lands, which
        // is why the insert percentiles must not include it.
        if idx.pending_fixups() > 0 {
            let at = std::time::Instant::now();
            idx.run_fixups(Some(lookup));
            fixups += at.elapsed();
        }
    }
    (micros, fixups)
}

/// p50, p95, p99, max of a latency sample.
fn percentiles(mut micros: Vec<u32>) -> (u32, u32, u32, u32) {
    assert!(!micros.is_empty());
    micros.sort_unstable();
    let at = |q: f64| {
        let last = micros.len() - 1;
        micros[((last as f64) * q).round() as usize]
    };
    (at(0.5), at(0.95), at(0.99), *micros.last().unwrap())
}

fn opts() -> Options {
    Options {
        max_partition_size: 64,
        min_partition_size: 8,
        kmeans_iterations: 8,
        encode: Encode::Rabitq,
        ..Options::default()
    }
}

/// A paced drain handles one queued key per call and hands the rest back.
///
/// That is what keeps an insert from paying a whole backlog of splits: the
/// write path calls this with a small budget and a background pass finishes
/// the queue. The tree must stay **exact** in between - a row that is in a
/// leaf before a pass is in some leaf after it.
#[test]
fn a_budgeted_fixup_pass_takes_one_key_and_loses_nothing() {
    let opts = Options {
        max_partition_size: 8,
        min_partition_size: 2,
        ..opts()
    };
    let dim = 14usize;
    let mut index = IncIndex::new(dim, opts).unwrap();
    let row = |id: u64| -> Vec<f32> {
        (0..dim)
            .map(|i| (((id * 7 + i as u64) % 13) as f32) - 6.0)
            .collect()
    };
    // The un-split root absorbs rows without queuing anything (`insert`
    // appends to it), so the tree has to be split first for the queue to
    // have more than one key in it.
    for id in 0..64u64 {
        index.insert(id, &row(id)).unwrap();
    }
    index.run_fixups(None);
    assert!(index.parts().len() > 1, "the root split into leaves");
    for id in 64..400u64 {
        index.insert(id, &row(id)).unwrap();
    }
    let rows = index.len();
    assert_eq!(rows, 400);
    assert!(
        index.pending_fixups() > 1,
        "several leaves were over their bound: {}",
        index.pending_fixups()
    );
    let mut passes = 0usize;
    loop {
        let steps = index.run_fixups_budgeted(None, 1);
        if steps == 0 {
            break;
        }
        assert_eq!(steps, 1, "a budget of one key took more than one");
        passes += 1;
        assert_eq!(index.len(), rows, "a paced pass lost a row");
        assert!(passes < 10_000, "the queue never drained");
    }
    assert!(passes > 1, "the backlog was handled in a single pass");
    assert_eq!(index.pending_fixups(), 0);
    assert_eq!(index.len(), rows);
}

/// Builds an index with a row source, so a split re-encodes the rows and
/// not their 1-bit reconstructions.
fn build_with(
    pts: Vec<(u64, Vec<f32>)>,
    dim: usize,
    opts: Options,
) -> (Vec<(u64, Vec<f32>)>, IncIndex) {
    let by_id: std::collections::HashMap<u64, Vec<f32>> =
        pts.iter().map(|(id, v)| (*id, v.clone())).collect();
    let source = move |id: u64| by_id.get(&id).cloned();
    let mut idx = IncIndex::new(dim, opts).unwrap();
    for (id, v) in &pts {
        idx.insert(*id, v).unwrap();
        if idx.pending_fixups() > 0 {
            idx.run_fixups(Some(&source));
        }
    }
    idx.run_fixups(Some(&source));
    (pts, idx)
}

/// Keys are allocated in creation order and a split never renumbers one -
/// the property the dirty-leaf dump depends on, because a delta chunk names
/// the same nodes the base chunk does.
#[test]
fn keys_are_allocated_in_creation_order_and_never_renumbered() {
    let pts = points(400, 8);
    let mut idx = IncIndex::new(8, opts()).unwrap();
    for (id, v) in &pts {
        idx.insert(*id, v).unwrap();
    }
    idx.run_fixups(None);
    assert!(idx.splits() > 0, "the fixture has to split");

    let keys: Vec<u64> = idx.parts().iter().map(|part| part.key).collect();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(keys, sorted, "a key above every existing one is a push");
    assert_eq!(keys[0], ROOT_KEY, "the root is allocated first");
    assert_eq!(keys, (0..keys.len() as u64).collect::<Vec<_>>());

    // Every child's key is larger than its parent's, and the parent's
    // `children` names exactly the nodes that point back at it.
    for part in idx.parts() {
        for child in &part.children {
            assert!(*child > part.key, "child {child} of {}", part.key);
            let at = idx.find(*child).expect("a child is in the tree");
            assert_eq!(idx.parts()[at].parent, Some(part.key));
        }
        if part.key != ROOT_KEY {
            let parent = idx
                .find(part.parent.expect("a non-root has a parent"))
                .expect("the parent is in the tree");
            assert!(idx.parts()[parent].children.contains(&part.key));
        }
    }

    // Splitting again leaves every existing key where it was.
    let before: Vec<u64> = idx.parts().iter().map(|part| part.key).collect();
    for i in 400..600u64 {
        let (_, v) = &pts[i as usize % pts.len()];
        idx.insert(i, v).unwrap();
    }
    idx.run_fixups(None);
    for key in before {
        assert!(idx.find(key).is_some(), "key {key} disappeared");
    }
}

#[test]
fn every_inserted_row_is_reachable() {
    let pts = points(400, 8);
    let mut idx = IncIndex::new(8, opts()).unwrap();
    for (id, v) in &pts {
        idx.insert(*id, v).unwrap();
    }
    idx.run_fixups(None);
    let ids = idx.row_ids();
    assert_eq!(ids.len(), pts.len());
    assert_eq!(ids.first().copied(), Some(0));
    assert!(idx.splits() > 0, "400 rows at 16 per leaf must split");
}

/// Recall@10 by **distance**, not by id.
///
/// `points()` holds exact near-duplicate pairs (`(i − j)·131 ≡ ±1 (mod 199)`
/// puts two rows 0.11 apart), so the tenth and eleventh neighbour are often
/// the same distance from the query: asking for the same *ids* scores a
/// correct answer as a miss. The k-th true distance is the bar the returned
/// rows have to clear, which is what an ANN benchmark means by recall.
#[test]
fn incremental_recall_matches_the_exact_top_k() {
    let (pts, idx) = build_with(points(600, 128), 128, opts());
    let mut hits = 0usize;
    let queries = 20;
    for qi in 0..queries {
        let q = &pts[qi * 7 % pts.len()].1;
        let got = idx.search(q, 10, 8);
        let mut all: Vec<f32> = pts.iter().map(|(_, v)| l2_sq(q, v)).collect();
        all.sort_by(f32::total_cmp);
        let bar = all[9] * 1.001 + 1e-3;
        hits += got
            .iter()
            .filter(|(id, _)| {
                pts.iter()
                    .find(|(other, _)| other == id)
                    .is_some_and(|(_, v)| l2_sq(q, v) <= bar)
            })
            .count();
    }
    let recall = hits as f32 / (queries * 10) as f32;
    assert!(recall >= 0.9, "recall {recall} too low");
}

/// The chunk writer publishes the bulk tree, so the incremental one has to
/// translate without losing a row: DFS-ordinal keys, levels numbered
/// upward, pending rows folded into their leaf.
#[test]
fn to_spann_publishes_every_row() {
    let (pts, idx) = build_with(noise_points(300, 128), 128, opts());
    assert!(
        idx.splits() > 0,
        "the fixture has to split to be interesting"
    );
    let (len, partitions, height, rows) =
        (idx.len(), idx.parts().len(), idx.height(), idx.row_ids());
    let spann = idx.into_spann().expect("a built index publishes");
    assert_eq!(spann.len(), len);
    assert_eq!(spann.partitions().len(), partitions);
    // The format's height is the root's level, which is not the deepest
    // node's depth: a leaf this tree never split can sit above the bottom.
    assert!(spann.height() <= height);
    let mut ids = spann.row_ids();
    ids.sort_unstable();
    assert_eq!(ids, rows, "the same rows, no duplicates");

    // Keys are the DFS ordinals the format addresses, and a level counts up
    // from the leaf (the chunk's convention, not the incremental `depth`).
    for (at, part) in spann.partitions().iter().enumerate() {
        assert_eq!(part.key, at as PartitionKey, "keys are 0..n");
        if part.is_leaf() {
            assert_eq!(part.level, 1);
        } else {
            for child in &part.children {
                // Strictly fewer levels to a leaf - not exactly one less: a
                // leaf this tree never split can hang directly off a node
                // two levels up (`mixed_depth`).
                assert!(
                    spann.partitions()[*child as usize].level < part.level,
                    "a child is closer to the leaves than its parent"
                );
            }
        }
    }
    assert_eq!(
        spann.partitions()[0].level,
        spann.height(),
        "root is the top"
    );

    // Every row still finds itself through the published tree.
    let mut hit = 0usize;
    for (id, v) in &pts {
        if spann.search(v, 1, Some(64)).first().map(|(g, _)| *g) == Some(*id) {
            hit += 1;
        }
    }
    assert!(hit >= 285, "published self-query {hit}/300");
}

/// No split at all: no descent and exactly one leaf, so a miss can only
/// come from the encoder or the estimator. This is the isolation test for
/// "does a 1-bit code rank the row itself first" — `points()` cannot answer
/// it (see `noise_points`).
#[test]
fn self_query_without_any_split() {
    let (pts, idx) = build_with(
        noise_points(200, 128),
        128,
        Options {
            max_partition_size: 4096,
            ..opts()
        },
    );
    assert_eq!(idx.splits(), 0);
    let mut hit = 0usize;
    for (id, v) in &pts {
        if idx.search(v, 1, 64).first().map(|(g, _)| *g) == Some(*id) {
            hit += 1;
        }
    }
    assert!(hit >= 190, "no-split self-query {hit}/200");
}

/// A row must find itself with a wide beam. This separates "the descent lost
/// the leaf" from "1-bit codes cannot rank nearby rows" — the latter is
/// expected at low dimension, the former is a bug.
///
/// It also pins the split path: without a row source every leaf below the
/// root holds re-encoded *reconstructions* and this drops to 116/300.
#[test]
fn wide_beam_finds_every_row_itself() {
    let (pts, idx) = build_with(noise_points(300, 128), 128, opts());
    let mut hit = 0usize;
    for (id, v) in &pts {
        if idx.search(v, 1, 64).first().map(|(g, _)| *g) == Some(*id) {
            hit += 1;
        }
    }
    assert!(hit >= 285, "self-query only {hit}/300");
}

/// The un-split root neither re-centroids nor re-encodes on insert.
///
/// That is deliberate and it is what the references do: spfresh appends a
/// full-precision record and stops, Cockroach's root partition is the one
/// partition the store encodes with `UnQuantizer`. What the root gives up in
/// centroid honesty it takes back by scanning its rows exactly, so the very
/// first row's vector still ranks first.
#[test]
fn the_cold_start_root_is_scanned_exactly() {
    let mut idx = IncIndex::new(4, opts()).unwrap();
    idx.insert(1, &[0.0, 0.0, 0.0, 0.0]).unwrap();
    idx.insert(2, &[2.0, 2.0, 2.0, 2.0]).unwrap();
    {
        let root = &idx.parts()[0];
        assert!(root.mutable);
        assert_eq!(root.len(), 2, "the root's rows count as rows");
        assert!(
            root.centroid.iter().all(|x| *x == 0.0),
            "the second insert must not move the centroid"
        );
        assert!(
            root.members.is_empty() && root.pending.is_empty(),
            "the root must not have encoded anything yet"
        );
    }
    // Exact scan: each row is still its own nearest neighbour.
    for (id, v) in [(1u64, [0.0f32; 4]), (2, [2.0; 4])] {
        assert_eq!(
            idx.search(&v, 1, 8).first().map(|(got, _)| *got),
            Some(id),
            "row {id} must find itself"
        );
    }
    // And publishing encodes them once, on the way out.
    let spann = idx.to_spann().expect("publishes");
    assert_eq!(spann.len(), 2);
}

#[test]
fn filtered_search_only_returns_allowed_rows() {
    let pts = points(300, 8);
    let mut idx = IncIndex::new(8, opts()).unwrap();
    for (id, v) in &pts {
        idx.insert(*id, v).unwrap();
    }
    idx.run_fixups(None);
    let allowed = common::RowMask::from_rows((0..300u64).filter(|i| i % 5 == 0).collect());
    let q = &pts[3].1;
    let got = idx.search_masked(q, 10, 8, Some(&allowed));
    assert!(!got.is_empty());
    for (id, _) in got {
        assert!(allowed.contains(id), "row {id} is not allowed");
    }
}

#[test]
fn memory_per_row_stays_close_to_the_code_width() {
    let dim = 128;
    let pts = points(2000, dim);
    let mut idx = IncIndex::new(dim, opts()).unwrap();
    for (id, v) in &pts {
        idx.insert(*id, v).unwrap();
    }
    idx.run_fixups(None);
    let per_row = idx.mem_usage() / idx.len().max(1);
    // 128d rabitq: 16 B code + 16 B meta + id, plus centroids amortised.
    assert!(per_row < 200, "per-row {per_row} B is too much for {dim}d");
}

/// A leaf that has run out of depth must not keep growing: the size limit is
/// what bounds a query's scan, and `MAX_DEPTH` alone used to lift it.
///
/// The chain is built by hand because reaching the cap through `insert`
/// takes the skew only tens of thousands of rows produce - that is where it
/// showed up (a 476-row leaf under a 128-row limit, see the load test).
#[test]
fn a_leaf_at_the_depth_cap_splits_sideways() {
    let dim = 8;
    let opts = Options {
        max_partition_size: 8,
        min_partition_size: 2,
        kmeans_iterations: 4,
        encode: Encode::Rabitq,
        ..Options::default()
    };
    let pts = noise_points(400, dim);
    let source = crate::spann::source::Memory::new(pts.clone());
    let lookup = crate::spann::source::row_source(&source);

    let mut idx = IncIndex::new(dim, opts.clone()).unwrap();
    let rot = idx.rot.clone();
    // One child per level, all centred on the origin: every insert follows
    // the chain, which is what a hot region looks like.
    let mut parts = vec![IncPartition::new_leaf(
        ROOT_KEY,
        0,
        None,
        vec![0.0; dim],
        &rot,
        dim,
        false,
    )];
    let mut key = ROOT_KEY;
    for depth in 0..MAX_DEPTH - 1 {
        let child = idx.alloc_key();
        parts.last_mut().unwrap().children.push(child);
        parts.push(IncPartition::new_leaf(
            child,
            depth + 1,
            Some(key),
            vec![0.0; dim],
            &rot,
            dim,
            false,
        ));
        key = child;
    }
    {
        let bottom = parts.last_mut().unwrap();
        for (id, v) in pts.iter().take(8) {
            let code = quantize::encode(&rot, bottom.rot_centroid(&rot), v);
            bottom.push_member(*id, code);
        }
        bottom.fold_pending();
    }
    idx.parts = parts;
    idx.rows = 8;
    assert_eq!(idx.height(), MAX_DEPTH, "the fixture sits at the cap");
    let before = idx.parts.len();

    // The ninth row overflows the bottom leaf, which has no depth left.
    idx.insert(8, &pts[8].1).unwrap();
    assert_eq!(idx.pending_fixups(), 1, "the overflow is queued, not done");
    idx.run_fixups(Some(&lookup));

    assert_eq!(idx.parts.len(), before + 1, "one sibling, no new level");
    assert_eq!(idx.height(), MAX_DEPTH, "the cap still holds");
    let parent = idx
        .parts
        .iter()
        .position(|p| p.depth == MAX_DEPTH - 2 && !p.is_leaf())
        .expect("the level above the bottom");
    assert_eq!(
        idx.parts[parent].children.len(),
        2,
        "the overflowing leaf got a sibling under its parent"
    );
    for child in &idx.parts[parent].children {
        let at = idx.find(*child).expect("child is in the table");
        assert_eq!(idx.parts[at].depth, MAX_DEPTH - 1);
        assert!(idx.parts[at].is_leaf());
        let reach = l2_sq(&idx.parts[parent].centroid, &idx.parts[at].centroid).sqrt()
            + idx.parts[at].radius;
        assert!(idx.parts[parent].radius >= reach);
        assert!(
            idx.parts[at].len() <= opts.max_partition_size,
            "leaf {} rows over the limit",
            idx.parts[at].len()
        );
    }
    let mut ids = idx.row_ids();
    ids.sort_unstable();
    assert_eq!(
        ids,
        (0..9).collect::<Vec<u64>>(),
        "no row lost or duplicated"
    );
    // The rows are still findable, and the tree still translates to a chunk.
    assert_eq!(
        idx.search(&pts[8].1, 1, 8).first().map(|(g, _)| *g),
        Some(8)
    );
    assert!(idx.to_spann().is_some());
}

/// Load test: 50,000 rows x 128d, eight clusters, built row by row through
/// the split path. Ignored by default because a debug build takes minutes;
/// run it with
///
/// ```text
/// cargo test -p index --release spann::incr::tests::large_scale -- --ignored --nocapture
/// ```
///
/// It reports the numbers the recall question turns on:
///
/// * **self-query** - can a row find itself (the ghost-row bug scored 39%);
/// * **candidate recall** - are the true 10 nearest inside the `k + extra`
///   the index returns, which is what the executor's exact rescoring
///   (`TableHeap`/`VectorColumn`) needs (design D1: the index ranks,
///   the engine rescores);
/// * **top-10 recall** - the order the codes alone produce, which is capped
///   by 1-bit precision at this dimension and is *not* what the engine ships;
/// * **bulk vs incremental** - the same rows and options through
///   `SpannIndex::build`, so a gap is the incremental path's fault and a tie
///   is the fixture's.
#[test]
#[ignore = "load test: run with --release --ignored --nocapture"]
fn large_scale_recall_and_self_query() {
    use std::time::Instant;

    let n = 50_000usize;
    let dim = 128usize;
    let clusters = 8usize;
    let pts = clustered_points(n, dim, clusters, 0.6);
    let opts = Options {
        max_partition_size: 128,
        min_partition_size: 32,
        kmeans_iterations: 8,
        encode: Encode::Rabitq,
        ..Options::default()
    };

    let source = crate::spann::source::Memory::new(pts.clone());
    let lookup = crate::spann::source::row_source(&source);
    let mut idx = IncIndex::new(dim, opts.clone()).unwrap();
    let built = Instant::now();
    for (id, v) in &pts {
        idx.insert(*id, v).unwrap();
        if idx.pending_fixups() > 0 {
            idx.run_fixups(Some(&lookup));
        }
    }
    idx.run_fixups(Some(&lookup));
    let build = built.elapsed();
    let per_row = idx.mem_usage() / idx.len().max(1);
    let biggest = idx
        .parts()
        .iter()
        .filter(|p| p.is_leaf())
        .map(|p| p.len())
        .max()
        .unwrap_or(0);
    eprintln!(
            "built {n} x {dim}d in {build:?}: splits {} parts {} height {} leaves {} biggest leaf {biggest} mem {per_row} B/row",
            idx.splits(),
            idx.parts().len(),
            idx.height(),
            idx.parts().iter().filter(|p| p.is_leaf()).count()
        );

    // The beam is a budget per level, and at this leaf size one visited leaf
    // is ~70 rows: `beam 64` scans half the tree, which is why it is not the
    // number to quote. 16 leaves is ~3% of the tree, the design's share.
    let self_query = Instant::now();
    let sample = 10_000usize;
    let mut found = 0usize;
    for (id, v) in pts.iter().take(sample) {
        if idx.search(v, 1, 16).first().map(|(g, _)| *g) == Some(*id) {
            found += 1;
        }
    }
    eprintln!(
        "self-query {found}/{sample} ({:.1}%) at beam 16, {:.2} ms/query",
        100.0 * found as f32 / sample as f32,
        self_query.elapsed().as_secs_f64() * 1000.0 / sample as f64
    );

    let queries: Vec<&Vec<f32>> = (0..200).map(|q| &pts[q * 191 % n].1).collect();
    let exact: Vec<Vec<u64>> = queries
        .iter()
        .map(|q| {
            let mut all: Vec<(u64, f32)> = pts.iter().map(|(id, v)| (*id, l2_sq(q, v))).collect();
            all.sort_by(|a, b| a.1.total_cmp(&b.1));
            all.into_iter().take(10).map(|(id, _)| id).collect()
        })
        .collect();

    let bulk = SpannIndex::build(pts.clone(), opts.clone()).unwrap();
    eprintln!(
        "bulk tree: parts {} height {}",
        bulk.partitions().len(),
        bulk.height()
    );
    for (name, beam) in [
        ("incremental", 8usize),
        ("incremental", 16),
        ("incremental", 32),
    ] {
        let (mut in_candidates, mut top10) = (0usize, 0usize);
        let budget = 100usize;
        let started = Instant::now();
        for (q, want) in queries.iter().zip(&exact) {
            let got: Vec<u64> = idx
                .search(q, budget, beam)
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            in_candidates += want.iter().filter(|id| got.contains(id)).count();
            top10 += got.iter().take(10).filter(|id| want.contains(id)).count();
        }
        let asked = queries.len() as f32;
        eprintln!(
            "{name} beam {beam:2}: candidate recall {:.3}, top-10 recall {:.3}, {:.2} ms/query",
            in_candidates as f32 / (asked * 10.0),
            top10 as f32 / (asked * 10.0),
            started.elapsed().as_secs_f64() * 1000.0 / asked as f64
        );
    }
    for beam in [8usize, 32] {
        let (mut in_candidates, mut top10) = (0usize, 0usize);
        for (q, want) in queries.iter().zip(&exact) {
            let got: Vec<u64> = bulk
                .search(q, 100, Some(beam))
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            in_candidates += want.iter().filter(|id| got.contains(id)).count();
            top10 += got.iter().take(10).filter(|id| want.contains(id)).count();
        }
        let asked = queries.len() as f32;
        eprintln!(
            "bulk        beam {beam:2}: candidate recall {:.3}, top-10 recall {:.3}",
            in_candidates as f32 / (asked * 10.0),
            top10 as f32 / (asked * 10.0)
        );
    }
    assert!(
        found as f32 / sample as f32 >= 0.99,
        "self-query {found}/{sample} at {dim}d"
    );
}

/// The same load, on rows that have neighbours: 100,000 x 128d on a 4-dim
/// manifold. This is the shape of the data the engine actually indexes, and
/// the test that says the tree + codes deliver - the isotropic fixture above
/// measures the ambient-dimension ceiling, not the implementation.
///
/// ```text
/// cargo test -p index --release spann::incr::tests::large_scale_manifold -- --ignored --nocapture
/// ```
#[test]
#[ignore = "load test: run with --release --ignored --nocapture"]
fn large_scale_manifold_recall() {
    use std::time::Instant;

    let n = 100_000usize;
    let dim = 128usize;
    let pts = manifold_points(n, dim, 4, 0.02);
    let opts = Options {
        max_partition_size: 128,
        min_partition_size: 32,
        kmeans_iterations: 8,
        encode: Encode::Rabitq,
        ..Options::default()
    };
    let source = crate::spann::source::Memory::new(pts.clone());
    let lookup = crate::spann::source::row_source(&source);
    let mut idx = IncIndex::new(dim, opts).unwrap();
    let built = Instant::now();
    let (micros, fixup_time) = timed_inserts(&mut idx, &pts, &lookup);
    let build = built.elapsed();
    let (p50, p95, p99, worst) = percentiles(micros.clone());
    eprintln!(
        "insert latency: p50 {p50} us, p95 {p95} us, p99 {p99} us, max {worst} us; \
             {:.0} inserts/s; fixups {:.2} s total ({:.1}% of the build)",
        n as f64 / build.as_secs_f64(),
        fixup_time.as_secs_f64(),
        100.0 * fixup_time.as_secs_f64() / build.as_secs_f64()
    );
    eprintln!(
            "built {n} x {dim}d (4 intrinsic) in {:?}: splits {} parts {} height {} biggest leaf {} mem {} B/row",
            built.elapsed(),
            idx.splits(),
            idx.parts().len(),
            idx.height(),
            idx.parts()
                .iter()
                .filter(|p| p.is_leaf())
                .map(|p| p.len())
                .max()
                .unwrap_or(0),
            idx.mem_usage() / idx.len().max(1)
        );
    let publish = Instant::now();
    let spann = idx.to_spann().expect("publishes");
    eprintln!(
        "publish: to_spann {:?} for {} partitions / {} rows",
        publish.elapsed(),
        spann.partitions().len(),
        spann.len()
    );

    let sample = 10_000usize;
    let mut found = 0usize;
    for (id, v) in pts.iter().take(sample) {
        if idx.search(v, 1, 16).first().map(|(g, _)| *g) == Some(*id) {
            found += 1;
        }
    }
    eprintln!(
        "self-query {found}/{sample} ({:.1}%)",
        100.0 * found as f32 / sample as f32
    );

    let queries: Vec<&Vec<f32>> = (0..200).map(|q| &pts[q * 97 % n].1).collect();
    let exact: Vec<Vec<u64>> = queries
        .iter()
        .map(|q| {
            let mut all: Vec<(u64, f32)> = pts.iter().map(|(id, v)| (*id, l2_sq(q, v))).collect();
            all.sort_by(|a, b| a.1.total_cmp(&b.1));
            all.into_iter().take(10).map(|(id, _)| id).collect()
        })
        .collect();
    let mut best_candidate = 0.0f32;
    for beam in [8usize, 16, 32] {
        let (mut in_candidates, mut top10) = (0usize, 0usize);
        let started = Instant::now();
        for (q, want) in queries.iter().zip(&exact) {
            let got: Vec<u64> = idx
                .search(q, 100, beam)
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            in_candidates += want.iter().filter(|id| got.contains(id)).count();
            top10 += got.iter().take(10).filter(|id| want.contains(id)).count();
        }
        let asked = queries.len() as f32;
        let candidate = in_candidates as f32 / (asked * 10.0);
        best_candidate = best_candidate.max(candidate);
        eprintln!(
            "beam {beam:2}: candidate recall {candidate:.3}, top-10 recall {:.3}, {:.2} ms/query",
            top10 as f32 / (asked * 10.0),
            started.elapsed().as_secs_f64() * 1000.0 / asked as f64
        );
    }
    assert!(
        found as f32 / sample as f32 >= 0.99,
        "self-query {found}/{sample} on the manifold"
    );
    assert!(
        best_candidate >= 0.95,
        "candidate recall {best_candidate} on a 4-dim manifold"
    );
}

/// A hand-built tree: an interior root with one leaf per entry, so a merge
/// can be driven one step at a time instead of waiting for one to be earned
/// by size. Leaves are filled the way a real one is - centroid = mean of the
/// rows, codes relative to it, radius = max distance.
fn tree_of_leaves(dim: usize, opts: Options, leaves: &[Vec<(u64, Vec<f32>)>]) -> IncIndex {
    let mut idx = IncIndex::new(dim, opts).unwrap();
    let rot = idx.rot.clone();
    let mut root = IncPartition::new_leaf(ROOT_KEY, 0, None, vec![0.0; dim], &rot, dim, false);
    let mut total = 0usize;
    for rows in leaves {
        let key = idx.alloc_key();
        let mut centroid = vec![0.0f32; dim];
        for (_, v) in rows {
            for (o, x) in centroid.iter_mut().zip(v) {
                *o += *x;
            }
        }
        for o in &mut centroid {
            *o /= rows.len() as f32;
        }
        let mut leaf =
            IncPartition::new_leaf(key, 1, Some(ROOT_KEY), centroid.clone(), &rot, dim, false);
        for (id, v) in rows {
            let code = quantize::encode(&rot, leaf.rot_centroid(&rot), v);
            leaf.push_member(*id, code);
            leaf.radius = leaf.radius.max(l2_sq(v, &centroid).sqrt());
        }
        leaf.fold_pending();
        total += leaf.len();
        root.children.push(key);
        idx.parts.push(leaf);
    }
    idx.parts.insert(0, root);
    idx.rows = total;
    idx
}

/// `tree_of_leaves` allocates one key per entry, in order, from `ROOT_KEY+1`.
fn leaf_key(slot: u64) -> u64 {
    ROOT_KEY + 1 + slot
}

fn cluster_at(centre: f32, n: usize, dim: usize, id0: u64) -> Vec<(u64, Vec<f32>)> {
    (0..n)
        .map(|i| {
            let v = (0..dim)
                .map(|d| centre + (((i * 31 + d * 7) % 13) as f32 / 13.0 - 0.5) * 0.2)
                .collect();
            (id0 + i as u64, v)
        })
        .collect()
}

#[test]
fn a_bootstrapped_tree_absorbs_every_row_it_is_given() {
    let dim = 32;
    let pts = noise_points(1200, dim);
    let src = super::super::source::Memory::new(pts.clone());
    let opts = Options {
        kmeans_iterations: 4,
        ..opts()
    };
    let mut idx = IncIndex::bootstrap(&src, dim, opts).unwrap();
    assert!(
        idx.parts().len() > 2,
        "the sample has to shape the routing levels"
    );
    assert_eq!(idx.len(), 0, "a bootstrap holds no rows");
    assert!(
        idx.parts().iter().all(|p| !p.is_leaf() || p.is_empty()),
        "bootstrap stops at empty leaves"
    );

    let rows = super::super::source::row_source(&src);
    for (id, v) in &pts {
        idx.insert(*id, v).unwrap();
        if idx.pending_fixups() > 0 {
            idx.run_fixups(Some(&rows));
        }
    }
    idx.run_fixups(Some(&rows));

    assert_eq!(idx.len(), 1200);
    let ids = idx.row_ids();
    let unique: std::collections::HashSet<u64> = ids.iter().copied().collect();
    assert_eq!(unique.len(), 1200, "every row is stored exactly once");
    let hit = pts
        .iter()
        .filter(|(id, v)| idx.search(v, 1, 64).first().map(|(got, _)| *got) == Some(*id))
        .count();
    assert!(
        hit >= 1140,
        "self-query {hit}/1200 through a bootstrapped space"
    );
}

#[test]
fn a_bootstrapped_space_does_not_outgrow_its_sample() {
    let dim = 8;
    let pts = noise_points(BOOTSTRAP_SAMPLE_ROWS * 3, dim);
    let src = super::super::source::Memory::new(pts);
    let idx = IncIndex::bootstrap(&src, dim, opts()).unwrap();
    let leaves = idx.parts().iter().filter(|p| p.is_leaf()).count();
    assert!(leaves >= 2, "the sample has to produce a space");
    assert!(
        leaves <= BOOTSTRAP_SAMPLE_ROWS / BOOTSTRAP_ROWS_PER_CHILD,
        "{leaves} leaves from a {BOOTSTRAP_SAMPLE_ROWS}-row sample"
    );
    assert!(
        idx.height() <= 3,
        "the bootstrap only fixes the upper levels (height {}); splits grow the rest",
        idx.height()
    );
}

#[test]
fn a_tree_publishes_through_into_spann_without_copying() {
    let dim = 32;
    let pts = noise_points(600, dim);
    let rows = super::super::source::Memory::new(pts.clone());
    let mut idx = IncIndex::new(dim, opts()).unwrap();
    let lookup = super::super::source::row_source(&rows);
    for (id, v) in &pts {
        idx.insert(*id, v).unwrap();
        if idx.pending_fixups() > 0 {
            idx.run_fixups(Some(&lookup));
        }
    }
    idx.run_fixups(Some(&lookup));

    let published = idx.into_spann().expect("a non-empty tree publishes");

    assert_eq!(published.len(), 600);
    assert_eq!(published.row_ids().len(), 600);
    assert!(
        published.height() >= 2,
        "600 rows over 64-row partitions needs a real tree"
    );
}

#[test]
fn a_table_smaller_than_one_partition_needs_no_bootstrap() {
    let dim = 8;
    let pts = noise_points(10, dim);
    let src = super::super::source::Memory::new(pts);
    let idx = IncIndex::bootstrap(&src, dim, opts()).unwrap();
    assert!(
        idx.parts().is_empty(),
        "one partition's worth of rows needs no space"
    );
}

#[test]
fn a_merge_moves_every_row_into_a_leaf_sibling() {
    let dim = 8;
    let src = cluster_at(0.0, 4, dim, 0);
    let dst = cluster_at(0.1, 10, dim, 100);
    let mut idx = tree_of_leaves(dim, opts(), &[src.clone(), dst.clone()]);
    let source = {
        let by_id: std::collections::HashMap<u64, Vec<f32>> = src
            .iter()
            .chain(dst.iter())
            .map(|(id, v)| (*id, v.clone()))
            .collect();
        move |id: u64| by_id.get(&id).cloned()
    };
    let key = leaf_key(0);
    let at = idx.find(key).unwrap();
    let rows_before = idx.row_ids().len();
    let parent_children = idx.parts[0].children.len();

    idx.merge(at, Some(&source)).unwrap();

    assert_eq!(idx.merges(), 1, "the merge has to happen");
    assert_eq!(idx.parts[0].children.len(), parent_children - 1);
    assert!(idx.find(key).is_none(), "the source leaf is detached");
    let dst_at = idx.find(leaf_key(1)).unwrap();
    assert_eq!(idx.parts[dst_at].len(), 14, "4 rows landed in the sibling");
    let ids = idx.row_ids();
    assert_eq!(ids.len(), rows_before, "no row may disappear");
    for (id, _) in src.iter().chain(dst.iter()) {
        assert!(ids.contains(id), "row {id} survived the merge");
    }
    assert_eq!(
        idx.len(),
        rows_before,
        "the row counter is not touched by a merge"
    );
}

#[test]
fn a_merge_is_refused_when_every_sibling_is_full() {
    let dim = 8;
    let src = cluster_at(0.0, 4, dim, 0);
    let dst = cluster_at(0.05, opts().max_partition_size, dim, 100);
    let mut idx = tree_of_leaves(dim, opts(), &[src, dst]);
    let at = idx.find(leaf_key(0)).unwrap();
    let before = idx.row_ids().len();

    idx.merge(at, None).unwrap();

    assert_eq!(idx.merges(), 0, "a full sibling must not be filled further");
    assert_eq!(idx.row_ids().len(), before);
    assert!(idx.find(leaf_key(0)).is_some());
}

#[test]
fn a_merge_is_refused_when_the_nearest_sibling_is_too_far() {
    let dim = 8;
    // Two tight balls 20 apart: `d + r_s > 2 * r_t`, so the rows would land
    // far outside the target's ball and their codes would degrade.
    let src = cluster_at(0.0, 4, dim, 0);
    let dst = cluster_at(20.0, 10, dim, 100);
    let mut idx = tree_of_leaves(dim, opts(), &[src, dst]);
    let at = idx.find(leaf_key(0)).unwrap();

    idx.merge(at, None).unwrap();

    assert_eq!(idx.merges(), 0, "the I9c radius gate has to refuse this");
    assert!(idx.find(leaf_key(0)).is_some());
}

#[test]
fn a_merge_splits_the_rows_between_the_siblings_that_are_near_them() {
    let dim = 8;
    // One left heap and two right heaps: the left rows belong to the left
    // sibling, the rest to whichever right sibling is closer. A wholesale
    // merge would put all four into one.
    let src: Vec<(u64, Vec<f32>)> = cluster_at(0.0, 2, dim, 0)
        .into_iter()
        .chain(cluster_at(10.0, 2, dim, 2))
        .collect();
    let left = cluster_at(0.05, 10, dim, 100);
    let right = cluster_at(10.05, 10, dim, 200);
    let mut idx = tree_of_leaves(dim, opts(), &[src, left, right]);
    let at = idx.find(leaf_key(0)).unwrap();

    idx.merge(at, None).unwrap();

    assert_eq!(idx.merges(), 1);
    let left_at = idx.find(leaf_key(1)).unwrap();
    let right_at = idx.find(leaf_key(2)).unwrap();
    assert_eq!(
        (idx.parts[left_at].len(), idx.parts[right_at].len()),
        (12, 12),
        "each heap's rows follow their own centroid"
    );
}

/// A strict tail refuses to split from dequantized codes: re-encoding a
/// lossy estimate invalidates the member's stored error bound (self-query
/// intervals no longer contain 0). Once the raw source is supplied, the
/// split runs and every row's interval again contains its true score.
#[test]
fn strict_raw_source_never_reencodes_a_dequantized_code() {
    let dim = 8;
    let opts = Options {
        max_partition_size: 4,
        min_partition_size: 2,
        kmeans_iterations: 4,
        ..Options::default()
    };
    let mut idx = IncIndex::new(dim, opts).unwrap();
    let vector = |id: u64| -> Vec<f32> {
        (0..dim)
            .map(|d| (id as f32 * 0.7 + d as f32 * 0.31).sin())
            .collect()
    };
    let mut rows: Vec<(u64, Vec<f32>)> = Vec::new();
    for id in 0..8u64 {
        let v = vector(id);
        idx.insert(id, &v).unwrap();
        rows.push((id, v));
    }
    // The first split comes from the raw mutable root and produces coded
    // leaves; later splits have only codes to read.
    idx.run_fixups_budgeted(None, usize::MAX);
    let splits_before = idx.splits();
    assert!(splits_before > 0);
    idx.set_require_raw_source(true);
    for id in 8..40u64 {
        let v = vector(id);
        idx.insert(id, &v).unwrap();
        rows.push((id, v));
    }
    assert!(idx.pending_fixups() > 0);
    let parts_before = idx.parts().len();
    idx.run_fixups_budgeted(None, usize::MAX);
    assert_eq!(
        idx.splits(),
        splits_before,
        "a fixup without raw rows must be refused, not re-encode a dequantized code"
    );
    assert_eq!(idx.parts().len(), parts_before);

    // Queue again with one more insert, then provide every raw row.
    let v = vector(40);
    idx.insert(40, &v).unwrap();
    rows.push((40, v));
    let source: std::collections::HashMap<u64, Vec<f32>> = rows.into_iter().collect();
    let fetch = |id: u64| source.get(&id).cloned();
    idx.run_fixups_budgeted(Some(&fetch), usize::MAX);
    assert!(idx.splits() > splits_before, "raw-source splits must run");
    assert_eq!(idx.len(), source.len());
    for (id, v) in &source {
        let hits = idx.search_intervals(v, source.len(), usize::MAX);
        let (_, lower, upper) = hits
            .iter()
            .copied()
            .find(|(got, _, _)| got == id)
            .unwrap_or_else(|| panic!("row {id} missing from its own query"));
        assert!(
            lower <= 0.0 && upper >= 0.0,
            "row {id} interval [{lower}, {upper}] must contain true distance 0"
        );
    }
}
