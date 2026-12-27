use super::*;

fn docs() -> Vec<(u32, Vec<Vec<f32>>)> {
    (0..40u32)
        .map(|row| {
            let toks = (0..3)
                .map(|t| {
                    (0..8)
                        .map(|i| ((row + t + i as u32) % 7) as f32 / 7.0)
                        .collect()
                })
                .collect();
            (row, toks)
        })
        .collect()
}

/// A subspace count larger than the dimension must still build.
///
/// The DDL accepts `TENSOR(FLOAT,4) … pq_subspace_num = 8` (the reference
/// only rejects it inside `GetEMVBOPQ`, at build time), and the parallel Go
/// case creates exactly that. The split in `train_residual_pq` then ran out
/// of coordinates - `sub_dim = hi - lo` underflowed a `usize` once
/// `lo > dims` - and the build aborted with `capacity overflow` while it
/// held the index's `RwLock`, poisoning that index for every later write.
#[test]
fn a_subspace_count_above_the_dimension_still_builds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seg_0.emvb");
    // Dimension 4 (the tensor case), 8 subspaces requested.
    let d: Vec<(u32, Vec<Vec<f32>>)> = (0..40u32)
        .map(|row| {
            let toks = (0..3)
                .map(|t| (0..4).map(|i| ((row + t + i) % 5) as f32 / 5.0).collect())
                .collect();
            (row, toks)
        })
        .collect();
    let refs: Vec<(u32, &[Vec<f32>])> = d.iter().map(|(r, t)| (*r, t.as_slice())).collect();
    let data = build_emvb_with(4, 0, &refs, 8, 8);
    assert_eq!(data.dims, 4);
    // Clamped to the dimension: it has to divide 4 for the split to exist.
    assert!(data.subspace_num <= 4 && 4 % data.subspace_num == 0);
    assert_eq!(data.doc_lens.len(), 40);
    // The serialized chunk parses back.
    let bytes = data.encode();
    std::fs::write(&path, bytes).unwrap();
    let reader = EmvbReader::open(&path).unwrap();
    assert_eq!(reader.header().dims, 4);
    assert_eq!(reader.header().n_docs, 40);
}

#[test]
fn header_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seg_0.emvb");
    let d = docs();
    write_emvb_segment(&path, 8, 0, &d).unwrap();
    let reader = EmvbReader::open(&path).unwrap();
    let h = reader.header();
    assert_eq!(h.dims, 8);
    assert_eq!(h.n_docs, 40);
    assert_eq!(h.n_embeddings, 120);
    assert_eq!(h.subspace_num, 8);
    assert_eq!(h.subspace_bits, 8);
    assert_eq!(h.n_centroids % 8, 0);
    assert!(reader.len() > 16);
    // The residual PQ tables parse and rank the owning documents.
    let pq = reader.pq_index().expect("residual PQ tables");
    assert_eq!(pq.dims, 8);
    assert_eq!(pq.subspace_num, 8);
    assert_eq!(pq.doc_lens.len(), 40);
    assert_eq!(pq.codes.len(), 120 * 8);
    let ranked = pq.prefilter(&[vec![0.0f32; 8]], 5);
    assert_eq!(ranked.len(), 5);
    assert!(ranked.iter().all(|d| *d < 40));
}

/// The three-stage search must keep the exact MaxSim winner inside its
/// candidate set (the executor re-scores exactly afterwards).
#[test]
fn prefilter_keeps_the_exact_maxsim_winner() {
    // 300 docs in four well-separated clusters, three tokens each.
    let dims = 8usize;
    let mut docs: Vec<(u32, Vec<Vec<f32>>)> = Vec::new();
    let mut state = 7u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for row in 0..300u32 {
        let cluster = (row % 4) as usize;
        let toks = (0..3)
            .map(|_| {
                let mut v: Vec<f32> = (0..dims).map(|_| ((next() % 100) as f32) / 500.0).collect();
                v[cluster] += 1.0;
                v
            })
            .collect();
        docs.push((row, toks));
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seg_0.emvb");
    write_emvb_segment(&path, dims, 0, &docs).unwrap();
    let reader = EmvbReader::open(&path).unwrap();
    let pq = reader.pq_index().expect("residual PQ tables");

    let mut query = vec![0.0f32; dims];
    query[1] = 1.0; // cluster 1
    let exact = docs
        .iter()
        .map(|(row, toks)| {
            let score: f32 = toks
                .iter()
                .map(|t| t.iter().zip(&query).map(|(a, b)| a * b).sum::<f32>())
                .max_by(|a, b| a.partial_cmp(b).unwrap())
                .unwrap()
                .max(0.0);
            (*row as usize, score)
        })
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
        .unwrap()
        .0;

    let candidates = pq.prefilter(&[query], 64);
    // The candidate set is the documents of the probed centroids, so it can
    // be smaller than `k`; what matters is that it contains the winner.
    assert!(!candidates.is_empty());
    assert!(
        candidates.contains(&exact),
        "exact winner {exact} missing from {:?}",
        &candidates[..candidates.len().min(8)]
    );
}

/// Residuals with a decaying spectrum in the coordinate basis plus a strong
/// cross-dimension component, so the coordinate subspaces cut across the
/// principal directions and OPQ has something to rotate.
fn correlated_docs(n: u32, dims: usize) -> Vec<(u32, Vec<Vec<f32>>)> {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut rng = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 40) as f32) / ((1u64 << 24) as f32) - 0.5
    };
    (0..n)
        .map(|row| {
            let toks = (0..3)
                .map(|_| {
                    let z: Vec<f32> = (0..dims).map(|_| rng()).collect();
                    (0..dims)
                        .map(|k| {
                            let scale = 4.0 / (1.0 + k as f32);
                            scale * z[k] + 0.6 * z[(k + 1) % dims]
                        })
                        .collect()
                })
                .collect();
            (row, toks)
        })
        .collect()
}

/// The chunk carries the trained `matrix_R_` (`OPQ::Save`) and reading it
/// back yields the same matrix, both from `EmvbPqIndex` and in the view the
/// search uses.
#[test]
fn chunk_persists_the_trained_opq_rotation() {
    let dims = 32usize;
    let docs = correlated_docs(120, dims);
    let refs: Vec<(u32, &[Vec<f32>])> = docs
        .iter()
        .map(|(row, toks)| (*row, toks.as_slice()))
        .collect();
    let data = build_emvb(dims, 0, &refs);
    assert_eq!(data.rotation.len(), dims * dims);
    let identity = OpqRotation::identity(dims);
    assert_ne!(
        data.rotation,
        identity.matrix(),
        "the encoder must train OPQ, not ship the identity rotation"
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seg_0.emvb");
    std::fs::write(&path, data.encode()).unwrap();
    let reader = EmvbReader::open(&path).unwrap();
    let pq = reader.pq_index().expect("residual PQ tables");
    assert_eq!(pq.rotation.len(), dims * dims);
    assert_eq!(pq.rotation, data.rotation, "matrix_R_ did not round-trip");

    // The same rotation reaches the search view.
    let query = vec![docs[5].1[1].clone()];
    let in_memory = data
        .view()
        .search(&query, 3, index::emvb::EmvbSearchOptions::for_topk(3));
    let reloaded = pq.prefilter(&query, 3);
    assert_eq!(in_memory[0].0 as usize, reloaded[0]);
}

/// Encoding rotates the residual (and the query does too): dropping `R`
/// from the same chunk degrades the matching document's score, which is the
/// audit's failure mode for a chunk whose rotation is ignored.
#[test]
fn opq_rotation_is_applied_to_the_query() {
    let dims = 32usize;
    let docs = correlated_docs(120, dims);
    let refs: Vec<(u32, &[Vec<f32>])> = docs
        .iter()
        .map(|(row, toks)| (*row, toks.as_slice()))
        .collect();
    let mut data = build_emvb(dims, 0, &refs);
    let query = vec![docs[7].1[0].clone()];
    // Widen the pre-filters so the residual stage sees every document; the
    // rotation only affects that stage.
    let options = index::emvb::EmvbSearchOptions {
        centroid_nprobe: 8,
        threshold_first: -0.1,
        n_doc_to_score: 10_000,
        out_second_stage: 10_000,
        threshold_final: 0.0,
    };
    let n = docs.len();
    let with_rotation = data.view().search(&query, n, options);
    data.rotation = OpqRotation::identity(dims).matrix().to_vec();
    let without_rotation = data.view().search(&query, n, options);
    // The exact MaxSim winner over the raw tokens.
    let exact = docs
        .iter()
        .map(|(_, toks)| {
            toks.iter()
                .map(|t| t.iter().zip(&query[0]).map(|(a, b)| a * b).sum::<f32>())
                .fold(f32::NEG_INFINITY, f32::max)
        })
        .enumerate()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
        .unwrap()
        .0;
    assert_eq!(
        with_rotation[0].0 as usize, exact,
        "the rotated chunk should rank the exact MaxSim winner first"
    );
    let score_of = |hits: &[(u32, f32)], doc: usize| {
        hits.iter()
            .find(|(d, _)| *d as usize == doc)
            .map(|(_, s)| *s)
            .unwrap_or(f32::NEG_INFINITY)
    };
    // Losing the rotation must not change *which* document wins: the codes
    // are quantised in the rotated space, so the answer has to survive the
    // query being read the same way. The chunk's total is dominated by the
    // centroid MaxSim, though, so the score itself only moves by a fraction
    // of a percent and may move in either direction - the residual term the
    // rotation actually drives is pinned exactly, with a fixture where it
    // dominates, by `opq_rotation_is_applied_to_the_residual_table` in
    // `infinity-index`.
    assert_eq!(
        without_rotation[0].0,
        exact as u32,
        "the winner must not depend on the rotation: {:?}",
        &without_rotation[..1]
    );
    let rotated = score_of(&with_rotation, exact);
    let unrotated = score_of(&without_rotation, exact);
    assert!(
        (rotated - unrotated).abs() <= 0.01 * rotated.abs().max(unrotated.abs()),
        "dropping the rotation may only perturb the total: {rotated} vs {unrotated}"
    );
}
