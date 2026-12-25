use super::*;

/// A hand-built segment: two coarse centroids, one subspace with two
/// codewords, so every score can be checked by hand.
struct Fixture {
    centroids: Vec<f32>,
    codebook: Vec<f32>,
    codes: Vec<u8>,
    assignments: Vec<u32>,
    doc_lens: Vec<u32>,
    doc_segment_offsets: Vec<u32>,
    centroids_to_docid: Vec<Vec<u32>>,
}

fn fixture() -> Fixture {
    // dims = 2, subspace_num = 1, sub_dim = 2, k = 2.
    let centroids = vec![1.0, 0.0, 0.0, 1.0];
    // Codeword 0 = (0,0); codeword 1 = (0.5, 0.5).
    let codebook = vec![0.0, 0.0, 0.5, 0.5];
    // doc 0: two embeddings, both near centroid 0, residual codes 1 and 0.
    // doc 1: one embedding near centroid 1, residual code 0.
    let codes = vec![1, 0, 0];
    let assignments = vec![0, 0, 1];
    let doc_lens = vec![2, 1];
    let doc_segment_offsets = vec![0, 1];
    let centroids_to_docid = vec![vec![0], vec![1]];
    Fixture {
        centroids,
        codebook,
        codes,
        assignments,
        doc_lens,
        doc_segment_offsets,
        centroids_to_docid,
    }
}

fn view<'a>(f: &'a Fixture) -> EmvbView<'a> {
    EmvbView {
        dims: 2,
        subspace_num: 1,
        sub_dim: 2,
        k: 2,
        centroids: &f.centroids,
        codebook: &f.codebook,
        codes: &f.codes,
        assignments: &f.assignments,
        doc_lens: &f.doc_lens,
        doc_segment_offsets: &f.doc_segment_offsets,
        centroids_to_docid: &f.centroids_to_docid,
        rotation: None,
    }
}

#[test]
fn ranks_the_document_whose_centroid_matches_the_query() {
    let f = fixture();
    let got = view(&f).search(&[vec![1.0, 0.0]], 2, EmvbSearchOptions::for_topk(2));
    assert_eq!(got.len(), 2);
    // Doc 0's embedding 0 sits on centroid 0 with residual code 1, so its
    // score is `1.0 + 0.5 = 1.5`; doc 1 only reaches centroid 1 (0.0).
    assert_eq!(got[0].0, 0);
    assert!((got[0].1 - 1.5).abs() < 1e-6, "score = {}", got[0].1);
    assert_eq!(got[1].0, 1);
}

/// The `Bitmask` of `EMVBSearch::GetQueryResult` is a **candidate** filter
/// (`candidate_docs_filtered`), so a rejected document never occupies a slot
/// in the `top_n` cut. Applied to the answer instead, a cut of one would
/// come back empty here even though two documents are still live.
#[test]
fn a_filtered_search_returns_top_n_kept_documents() {
    // Three documents on centroid 0, residuals `0.5`, `0.2`, `0.0` against
    // the query `(1, 0)`, so the scores are 1.5, 1.2 and 1.0.
    let codebook = vec![0.0f32, 0.0, 0.5, 0.5, 0.2, 0.2];
    let f = Fixture {
        centroids: vec![1.0, 0.0, 0.0, 1.0],
        codebook,
        codes: vec![1, 2, 0],
        assignments: vec![0, 0, 0],
        doc_lens: vec![1, 1, 1],
        doc_segment_offsets: vec![0, 1, 2],
        centroids_to_docid: vec![vec![0, 1, 2], vec![]],
    };
    // Three codewords, so not the two `view()` pins.
    let v = EmvbView {
        dims: 2,
        subspace_num: 1,
        sub_dim: 2,
        k: 3,
        centroids: &f.centroids,
        codebook: &f.codebook,
        codes: &f.codes,
        assignments: &f.assignments,
        doc_lens: &f.doc_lens,
        doc_segment_offsets: &f.doc_segment_offsets,
        centroids_to_docid: &f.centroids_to_docid,
        rotation: None,
    };
    let query = [vec![1.0f32, 0.0]];
    let unfiltered = v.search(&query[..], 1, EmvbSearchOptions::for_topk(1));
    assert_eq!(unfiltered.len(), 1);
    assert_eq!(unfiltered[0].0, 0);

    let filtered = v.search_filtered(&query[..], 1, EmvbSearchOptions::for_topk(1), &|doc| {
        doc != 0
    });
    assert_eq!(filtered.len(), 1, "the cut counted a filtered document");
    assert_eq!(filtered[0].0, 1, "doc 1 is the best kept document");

    // Rejecting the whole segment leaves nothing, and does not panic.
    assert!(v
        .search_filtered(&query[..], 2, EmvbSearchOptions::for_topk(2), &|_| false)
        .is_empty());
}

#[test]
fn empty_query_and_zero_topk_return_nothing() {
    let f = fixture();
    let v = view(&f);
    assert!(v.search(&[], 5, EmvbSearchOptions::default()).is_empty());
    assert!(v
        .search(&[vec![1.0, 0.0]], 0, EmvbSearchOptions::default())
        .is_empty());
}

#[test]
fn threshold_first_falls_back_to_the_closest_centroid() {
    let f = fixture();
    let opts = EmvbSearchOptions {
        threshold_first: 100.0,
        ..EmvbSearchOptions::for_topk(2)
    };
    let got = view(&f).search(&[vec![1.0, 0.0]], 2, opts);
    // Nothing passes the threshold, so the closest centroid is used.
    assert_eq!(got[0].0, 0);
}

/// `ip_table` rotates the query into the PQ space before the residual
/// inner products (`OPQ::matrix_R_`), while the coarse-centroid scores stay
/// unrotated. The fixture makes that exact: the residual codeword is
/// `(0, 0.5)` in the rotated space and `R` turns `(1, 0)` into `(0, 1)`, so
/// the residual term is `0.5` when the query is rotated and `0` when it is
/// not.
#[test]
fn opq_rotation_is_applied_to_the_residual_table() {
    // dims = 2, one subspace with two codewords.
    let centroids = vec![1.0f32, 0.0, 0.0, 1.0];
    let codebook = vec![0.0f32, 0.0, 0.0, 0.5];
    let codes = vec![1u8];
    let assignments = vec![0u32];
    let doc_lens = vec![1u32];
    let doc_segment_offsets = vec![0u32];
    let centroids_to_docid = vec![vec![0u32], vec![]];
    // `mul_row` applies `R^T` (out[col] = sum_row x[row] * R[row][col]),
    // so this quarter turn maps (1,0) to (0,1).
    let rotation: &'static [f32] = &[0.0, 1.0, -1.0, 0.0];
    let view = |rotation: Option<&'static [f32]>| EmvbView {
        dims: 2,
        subspace_num: 1,
        sub_dim: 2,
        k: 2,
        centroids: &centroids,
        codebook: &codebook,
        codes: &codes,
        assignments: &assignments,
        doc_lens: &doc_lens,
        doc_segment_offsets: &doc_segment_offsets,
        centroids_to_docid: &centroids_to_docid,
        rotation,
    };
    let query = vec![vec![1.0f32, 0.0]];
    let options = EmvbSearchOptions {
        centroid_nprobe: 2,
        threshold_first: -1.0,
        n_doc_to_score: 10,
        out_second_stage: 10,
        threshold_final: -1.0,
    };
    let rotated = view(Some(rotation)).search(&query, 1, options);
    assert_eq!(rotated.len(), 1);
    // centroid score 1.0 + residual (0,1)·(0,0.5) = 1.5
    assert!(
        (rotated[0].1 - 1.5).abs() < 1e-6,
        "score with the rotation = {}",
        rotated[0].1
    );
    let unrotated = view(None).search(&query, 1, options);
    // The same codes read with an unrotated query give a residual of 0.
    assert!(
        (unrotated[0].1 - 1.0).abs() < 1e-6,
        "score without the rotation = {}",
        unrotated[0].1
    );
}

/// C++: `EMVBTest.test_fakepq` (`test_emvb_ut.cpp`). A zero PQ distance
/// table (`FakePQ`) reduces the final stage to the coarse-centroid MaxSim,
/// so the ten documents of centroid 3 tie at `32 * 1.0` and come back in
/// document order.
#[test]
fn fake_pq_ranks_the_matching_centroids_documents() {
    const DIM: usize = 128;
    const CENTROID_NUM: usize = 8;
    const DOCS_IN_ONE_CENTROID: usize = 10;
    const N_DOCS: usize = CENTROID_NUM * DOCS_IN_ONE_CENTROID;
    const EMBEDDING_IN_ONE_DOC: usize = 10;
    const QUERY_TOKEN_NUM: usize = 32;

    let doc_lens = vec![EMBEDDING_IN_ONE_DOC as u32; N_DOCS];
    // `doc_offsets` is implied by `doc_lens` in `EmvbView`.
    let mut assignments = vec![0u32; N_DOCS * EMBEDDING_IN_ONE_DOC];
    for doc in 0..N_DOCS {
        for emb in 0..EMBEDDING_IN_ONE_DOC {
            assignments[doc * EMBEDDING_IN_ONE_DOC + emb] = (doc / DOCS_IN_ONE_CENTROID) as u32;
        }
    }
    let mut centroids = vec![0.0f32; CENTROID_NUM * DIM];
    for c in 0..CENTROID_NUM {
        centroids[c * DIM + c] = 1.0;
    }
    let centroids_to_docid: Vec<Vec<u32>> = (0..CENTROID_NUM)
        .map(|c| {
            (0..DOCS_IN_ONE_CENTROID)
                .map(|j| (c * DOCS_IN_ONE_CENTROID + j) as u32)
                .collect()
        })
        .collect();
    let doc_segment_offsets: Vec<u32> = (0..N_DOCS as u32).collect();
    // FakePQ: one subspace whose only codeword is the zero vector, so every
    // residual inner product is zero.
    let codebook = vec![0.0f32; DIM];
    let codes = vec![0u8; N_DOCS * EMBEDDING_IN_ONE_DOC];
    let view = EmvbView {
        dims: DIM,
        subspace_num: 1,
        sub_dim: DIM,
        k: 1,
        centroids: &centroids,
        codebook: &codebook,
        codes: &codes,
        assignments: &assignments,
        doc_lens: &doc_lens,
        doc_segment_offsets: &doc_segment_offsets,
        centroids_to_docid: &centroids_to_docid,
        rotation: None,
    };
    let mut query = vec![vec![0.0f32; DIM]; QUERY_TOKEN_NUM];
    for q in &mut query {
        q[3] = 1.0;
    }
    let options = EmvbSearchOptions {
        centroid_nprobe: 1,
        threshold_first: 0.5,
        n_doc_to_score: 100,
        out_second_stage: 50,
        threshold_final: 0.8,
    };
    let got = view.search(&query, 10, options);
    assert_eq!(got.len(), 10);
    let mut doc_ids: Vec<u32> = got.iter().map(|(doc, _)| *doc).collect();
    doc_ids.sort_unstable();
    for (i, (_, score)) in got.iter().enumerate() {
        assert!((score - 32.0).abs() < 1e-5, "score {i} = {score}");
    }
    assert_eq!(doc_ids, (30..40).collect::<Vec<u32>>());
}

// ---- OPQ (`OPQ::Train` / `EMVBSVDSolve`) --------------------------------

const OPQ_DIMS: usize = 8;
const OPQ_SUBSPACE_NUM: usize = 2;
const OPQ_BITS: u32 = 4;

/// Deterministic pseudo-random in `[-0.5, 0.5)`.
fn rng(state: &mut u64) -> f32 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    ((*state >> 40) as f32) / ((1u64 << 24) as f32) - 0.5
}

/// An orthonormal basis: the normalised 8x8 Hadamard matrix.
fn hadamard8() -> Vec<f32> {
    let mut h = vec![1.0f32; 64];
    let mut step = 1;
    while step < 8 {
        for i in 0..8 {
            for j in 0..8 {
                if (i / step) % 2 == 1 && (j / step) % 2 == 1 {
                    h[i * 8 + j] = -h[i * 8 + j];
                }
            }
        }
        step *= 2;
    }
    let norm = (8.0f32).sqrt();
    h.iter().map(|v| v / norm).collect()
}

/// Residuals whose covariance is anisotropic in a basis that is *not* the
/// coordinate axes: `x = H · diag(scale) · z` with decreasing `scale`.
/// The coordinate split into two 4-dim subspaces therefore cuts across the
/// principal directions, which is what OPQ is meant to fix.
fn anisotropic_residuals(n: usize) -> Vec<Vec<f32>> {
    let h = hadamard8();
    let scale = [4.0f32, 2.5, 1.5, 1.0, 0.7, 0.5, 0.35, 0.25];
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    (0..n)
        .map(|_| {
            let z: Vec<f32> = (0..OPQ_DIMS).map(|_| rng(&mut state)).collect();
            (0..OPQ_DIMS)
                .map(|k| {
                    (0..OPQ_DIMS)
                        .map(|j| h[k * OPQ_DIMS + j] * scale[j] * z[j])
                        .sum()
                })
                .collect()
        })
        .collect()
}

fn residual_pq(rotation: &OpqRotation, data: &[&[f32]]) -> ResidualPqModel {
    let k = 1usize << OPQ_BITS;
    let mut pq = ResidualPqModel::new(OPQ_SUBSPACE_NUM, OPQ_DIMS / OPQ_SUBSPACE_NUM, k);
    let rotated: Vec<Vec<f32>> = data.iter().map(|x| rotation.rotate(x)).collect();
    pq.train(&rotated, 20);
    pq
}

/// Mean squared reconstruction error of the rotated-then-quantised data.
fn reconstruction_error(rotation: &OpqRotation, data: &[Vec<f32>]) -> f32 {
    let refs: Vec<&[f32]> = data.iter().map(|v| v.as_slice()).collect();
    let pq = residual_pq(rotation, &refs);
    let mut code = vec![0u8; OPQ_SUBSPACE_NUM];
    let mut decoded = vec![0.0f32; OPQ_DIMS];
    let mut total = 0.0f64;
    for x in data {
        let rotated = rotation.rotate(x);
        pq.encode(&rotated, &mut code);
        pq.decode(&code, &mut decoded);
        total += rotated
            .iter()
            .zip(&decoded)
            .map(|(a, b)| ((a - b) * (a - b)) as f64)
            .sum::<f64>();
    }
    (total / (data.len() * OPQ_DIMS) as f64) as f32
}

#[test]
fn opq_trains_a_non_identity_rotation_and_beats_the_axis_aligned_baseline() {
    let data = anisotropic_residuals(512);
    let refs: Vec<&[f32]> = data.iter().map(|v| v.as_slice()).collect();
    let rotation = OpqRotation::train(OPQ_DIMS, OPQ_SUBSPACE_NUM, 1usize << OPQ_BITS, &refs, 20);
    assert!(!rotation.is_identity(), "OPQ left the rotation at identity");
    // The rotation the reference stores is orthogonal.
    for i in 0..OPQ_DIMS {
        for j in 0..OPQ_DIMS {
            let dot: f32 = (0..OPQ_DIMS)
                .map(|k| rotation.matrix()[k * OPQ_DIMS + i] * rotation.matrix()[k * OPQ_DIMS + j])
                .sum();
            let expected = if i == j { 1.0 } else { 0.0 };
            assert!(
                (dot - expected).abs() < 1e-3,
                "R^T R[{i}][{j}] = {dot}, expected {expected}"
            );
        }
    }
    let identity = OpqRotation::identity(OPQ_DIMS);
    let err_identity = reconstruction_error(&identity, &data);
    let err_rotated = reconstruction_error(&rotation, &data);
    assert!(
        err_rotated < 0.85 * err_identity,
        "OPQ error {err_rotated} should be clearly below identity error {err_identity}"
    );
}

/// The ported two-sided Jacobi SVD must satisfy `A = U·S·V^T` with
/// non-negative `S`, which is what `EMVBSVDSolve` is used for.
#[test]
fn jacobi_svd_reconstructs_the_matrix() {
    let dim = 5;
    let mut a: Vec<f32> = (0..dim * dim)
        .map(|i| {
            let (r, c) = (i / dim, i % dim);
            // Non-symmetric, well conditioned.
            (r as f32 + 1.0) * 0.3 + (c as f32 + 1.0).powi(2) * 0.7 - if r == c { 3.0 } else { 0.0 }
        })
        .collect();
    let original = a.clone();
    let mut u = vec![0.0f32; dim * dim];
    let mut v = vec![0.0f32; dim * dim];
    jacobi_svd(dim, &mut a, &mut u, &mut v);
    // S = U^T A V must be diagonal and non-negative.
    let mut s = vec![0.0f32; dim * dim];
    for i in 0..dim {
        for j in 0..dim {
            let mut acc = 0.0f32;
            for r in 0..dim {
                for c in 0..dim {
                    acc += u[r * dim + i] * original[r * dim + c] * v[c * dim + j];
                }
            }
            s[i * dim + j] = acc;
        }
    }
    for i in 0..dim {
        assert!(s[i * dim + i] >= -1e-4, "sigma[{i}] = {}", s[i * dim + i]);
        for j in 0..dim {
            if i != j {
                assert!(
                    s[i * dim + j].abs() < 1e-3,
                    "S[{i}][{j}] = {}",
                    s[i * dim + j]
                );
            }
        }
    }
    // A = U·S·V^T
    for r in 0..dim {
        for c in 0..dim {
            let mut acc = 0.0f32;
            for i in 0..dim {
                for j in 0..dim {
                    acc += u[r * dim + i] * s[i * dim + j] * v[c * dim + j];
                }
            }
            assert!(
                (acc - original[r * dim + c]).abs() < 1e-3,
                "A[{r}][{c}] = {} vs reconstruction {acc}",
                original[r * dim + c]
            );
        }
    }
}

#[test]
fn opq_rotation_survives_save_and_load() {
    let data = anisotropic_residuals(256);
    let refs: Vec<&[f32]> = data.iter().map(|v| v.as_slice()).collect();
    let rotation = OpqRotation::train(OPQ_DIMS, OPQ_SUBSPACE_NUM, 1usize << OPQ_BITS, &refs, 20);
    // `OPQ::Save` / `OPQ::Load`: dim*dim raw f32s.
    let bytes = rotation.to_bytes();
    assert_eq!(bytes.len(), OPQ_DIMS * OPQ_DIMS * 4);
    let loaded = OpqRotation::from_bytes(OPQ_DIMS, &bytes).expect("rotation block");
    assert_eq!(loaded, rotation);
    for x in data.iter().take(8) {
        assert_eq!(loaded.rotate(x), rotation.rotate(x));
    }
}

/// The residual-PQ block of an EMVB chunk (`PQ::Save` / `OPQ::Save`):
/// per-subspace codebook, `-0.5*||c||` table, the codes, `next_embedding_id`
/// and the rotation. Only the parts OPQ touches are modelled here.
struct MiniChunk {
    subspace_num: usize,
    codebook: Vec<f32>,
    norms: Vec<f32>,
    codes: Vec<u8>,
    rotations: Vec<u8>,
}

impl MiniChunk {
    fn encode(
        dims: usize,
        subspace_num: usize,
        bits: u32,
        docs: &[Vec<Vec<f32>>],
        r: &OpqRotation,
    ) -> Self {
        let k = 1usize << bits;
        let sub_dim = dims / subspace_num;
        let tokens: Vec<&[f32]> = docs.iter().flatten().map(|t| t.as_slice()).collect();
        let pq = residual_pq(r, &tokens);
        let rotated: Vec<Vec<f32>> = tokens.iter().map(|t| r.rotate(t)).collect();
        let mut norms = Vec::with_capacity(subspace_num * k);
        for sub in 0..subspace_num {
            for c in 0..k {
                let base = (sub * k + c) * sub_dim;
                let norm: f32 = pq.centroids[base..base + sub_dim]
                    .iter()
                    .map(|x| x * x)
                    .sum::<f32>()
                    .sqrt();
                norms.push(-0.5 * norm);
            }
        }
        let mut codes = vec![0u8; tokens.len() * subspace_num];
        for (i, x) in rotated.iter().enumerate() {
            pq.encode(x, &mut codes[i * subspace_num..(i + 1) * subspace_num]);
        }
        Self {
            subspace_num,
            codebook: pq.centroids,
            norms,
            codes,
            rotations: r.to_bytes(),
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for v in self.codebook.iter().chain(&self.norms) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        let n = self.codes.len() / self.subspace_num;
        out.extend_from_slice(&(n as u32).to_le_bytes());
        out.extend_from_slice(&self.codes);
        out.extend_from_slice(&(n as u32).to_le_bytes());
        out.extend_from_slice(&self.rotations);
        out
    }

    fn decode(
        dims: usize,
        subspace_num: usize,
        bits: u32,
        bytes: &[u8],
    ) -> Option<(Vec<f32>, Vec<u8>, OpqRotation)> {
        let k = 1usize << bits;
        let sub_dim = dims / subspace_num;
        let cb_len = subspace_num * k * sub_dim;
        let mut at = 0usize;
        let read = |at: &mut usize, n: usize| -> Option<Vec<f32>> {
            if bytes.len() < *at + n * 4 {
                return None;
            }
            let v = (0..n)
                .map(|i| {
                    f32::from_le_bytes(bytes[*at + i * 4..*at + i * 4 + 4].try_into().unwrap())
                })
                .collect();
            *at += n * 4;
            Some(v)
        };
        let codebook = read(&mut at, cb_len)?;
        let _norms = read(&mut at, subspace_num * k)?;
        if bytes.len() < at + 4 {
            return None;
        }
        let n = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        if bytes.len() < at + n * subspace_num + 4 {
            return None;
        }
        let codes = bytes[at..at + n * subspace_num].to_vec();
        at += n * subspace_num + 4;
        let rotation = OpqRotation::from_bytes(dims, &bytes[at..])?;
        Some((codebook, codes, rotation))
    }
}

/// Splits the documents of the mini chunk into the `EmvbView` arrays. One
/// coarse centroid at the origin keeps every stage below the residual
/// refinements (which is the only part OPQ changes).
struct MiniSegment {
    dims: usize,
    subspace_num: usize,
    sub_dim: usize,
    k: usize,
    centroids: Vec<f32>,
    codebook: Vec<f32>,
    codes: Vec<u8>,
    assignments: Vec<u32>,
    doc_lens: Vec<u32>,
    doc_segment_offsets: Vec<u32>,
    centroids_to_docid: Vec<Vec<u32>>,
    rotation: Vec<f32>,
}

impl MiniSegment {
    fn new(docs: &[Vec<Vec<f32>>], r: &OpqRotation) -> Self {
        let chunk = MiniChunk::encode(OPQ_DIMS, OPQ_SUBSPACE_NUM, OPQ_BITS, docs, r);
        let bytes = chunk.to_bytes();
        let (codebook, codes, rotation) =
            MiniChunk::decode(OPQ_DIMS, OPQ_SUBSPACE_NUM, OPQ_BITS, &bytes).expect("PQ block");
        let n_embeddings = docs.iter().map(|d| d.len()).sum::<usize>();
        Self {
            dims: OPQ_DIMS,
            subspace_num: OPQ_SUBSPACE_NUM,
            sub_dim: OPQ_DIMS / OPQ_SUBSPACE_NUM,
            k: 1usize << OPQ_BITS,
            centroids: vec![0.0f32; OPQ_DIMS],
            codebook,
            codes,
            assignments: vec![0u32; n_embeddings],
            doc_lens: docs.iter().map(|d| d.len() as u32).collect(),
            doc_segment_offsets: (0..docs.len() as u32).collect(),
            centroids_to_docid: vec![(0..docs.len() as u32).collect()],
            rotation: rotation.matrix().to_vec(),
        }
    }

    fn view(&self) -> EmvbView<'_> {
        EmvbView {
            dims: self.dims,
            subspace_num: self.subspace_num,
            sub_dim: self.sub_dim,
            k: self.k,
            centroids: &self.centroids,
            codebook: &self.codebook,
            codes: &self.codes,
            assignments: &self.assignments,
            doc_lens: &self.doc_lens,
            doc_segment_offsets: &self.doc_segment_offsets,
            centroids_to_docid: &self.centroids_to_docid,
            rotation: Some(&self.rotation),
        }
    }
}

/// Exact MaxSim over the raw tokens (`EMVBIndex`'s ground truth).
fn exact_maxsim(docs: &[Vec<Vec<f32>>], query: &[Vec<f32>]) -> usize {
    let mut best = (f32::NEG_INFINITY, 0usize);
    for (doc, tokens) in docs.iter().enumerate() {
        let mut total = 0.0f32;
        for q in query {
            let best_token = tokens
                .iter()
                .map(|t| t.iter().zip(q).map(|(a, b)| a * b).sum::<f32>())
                .fold(f32::NEG_INFINITY, f32::max);
            total += best_token;
        }
        if total > best.0 {
            best = (total, doc);
        }
    }
    best.1
}

#[test]
fn opq_chunk_reranks_the_same_document_as_exact_maxsim() {
    let docs: Vec<Vec<Vec<f32>>> = anisotropic_residuals(12)
        .chunks(4)
        .map(|doc| doc.to_vec())
        .collect();
    let train: Vec<Vec<f32>> = docs.iter().flatten().cloned().collect();
    let refs: Vec<&[f32]> = train.iter().map(|v| v.as_slice()).collect();
    let rotation = OpqRotation::train(OPQ_DIMS, OPQ_SUBSPACE_NUM, 1usize << OPQ_BITS, &refs, 20);
    assert!(!rotation.is_identity());

    let segment = MiniSegment::new(&docs, &rotation);
    // A query token taken from document 2, so the exact path must pick it.
    let query = vec![docs[2][1].clone()];
    let expected = exact_maxsim(&docs, &query);
    assert_eq!(expected, 2);

    let got = segment
        .view()
        .search(&query, 3, EmvbSearchOptions::for_topk(3));
    assert!(!got.is_empty());
    assert_eq!(
        got[0].0 as usize,
        expected,
        "OPQ chunk ranked {:?}, exact MaxSim winner is {expected}",
        got.iter().map(|(d, s)| (*d, *s)).collect::<Vec<_>>()
    );
    // The top score tracks the exact inner product (the query is not
    // rotated with `R^-1`, so the comparison is only approximate).
    assert!(got[0].1 > 0.0, "score {} not positive", got[0].1);
}

#[test]
fn opq_chunk_search_survives_a_save_load_round_trip() {
    let docs: Vec<Vec<Vec<f32>>> = anisotropic_residuals(12)
        .chunks(4)
        .map(|doc| doc.to_vec())
        .collect();
    let train: Vec<Vec<f32>> = docs.iter().flatten().cloned().collect();
    let refs: Vec<&[f32]> = train.iter().map(|v| v.as_slice()).collect();
    let rotation = OpqRotation::train(OPQ_DIMS, OPQ_SUBSPACE_NUM, 1usize << OPQ_BITS, &refs, 20);
    let segment = MiniSegment::new(&docs, &rotation);
    let query = vec![docs[1][0].clone()];
    let before = segment
        .view()
        .search(&query, 4, EmvbSearchOptions::for_topk(4));

    // Re-read the PQ block including `matrix_R_` from its bytes.
    let chunk = MiniChunk::encode(OPQ_DIMS, OPQ_SUBSPACE_NUM, OPQ_BITS, &docs, &rotation);
    let bytes = chunk.to_bytes();
    let (_, _, loaded) =
        MiniChunk::decode(OPQ_DIMS, OPQ_SUBSPACE_NUM, OPQ_BITS, &bytes).expect("PQ block");
    assert_eq!(loaded, rotation);
    let reloaded = MiniSegment {
        rotation: loaded.matrix().to_vec(),
        ..segment
    };
    let after = reloaded
        .view()
        .search(&query, 4, EmvbSearchOptions::for_topk(4));
    assert_eq!(
        before.iter().map(|(d, _)| *d).collect::<Vec<u32>>(),
        after.iter().map(|(d, _)| *d).collect::<Vec<u32>>()
    );
    for (a, b) in before.iter().zip(&after) {
        assert!((a.1 - b.1).abs() < 1e-6, "score drift {} -> {}", a.1, b.1);
    }
}

/// A chunk encoded in the rotated space must not be scoreable without the
/// rotation: this is the audit's "a C++-written chunk cannot be scored with
/// its rotation" failure mode.
#[test]
fn dropping_the_rotation_degrades_the_residual_scores() {
    let docs: Vec<Vec<Vec<f32>>> = anisotropic_residuals(12)
        .chunks(4)
        .map(|doc| doc.to_vec())
        .collect();
    let train: Vec<Vec<f32>> = docs.iter().flatten().cloned().collect();
    let refs: Vec<&[f32]> = train.iter().map(|v| v.as_slice()).collect();
    let rotation = OpqRotation::train(OPQ_DIMS, OPQ_SUBSPACE_NUM, 1usize << OPQ_BITS, &refs, 20);
    let segment = MiniSegment::new(&docs, &rotation);
    let query = vec![docs[2][1].clone()];
    let rotated_scores = segment
        .view()
        .search(&query, 3, EmvbSearchOptions::for_topk(3));
    let unrotated = MiniSegment {
        rotation: OpqRotation::identity(OPQ_DIMS).matrix().to_vec(),
        ..segment
    };
    let identity_scores = unrotated
        .view()
        .search(&query, 3, EmvbSearchOptions::for_topk(3));
    assert!(
        rotated_scores[0].1 > identity_scores[0].1,
        "rotating the query should score the matching document higher: {} vs {}",
        rotated_scores[0].1,
        identity_scores[0].1
    );
}
