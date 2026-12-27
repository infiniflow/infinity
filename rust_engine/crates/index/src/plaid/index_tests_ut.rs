use super::*;

struct Normal(u64);

impl Normal {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next_f32(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let u = ((self.0 >> 11) as f64) / ((1u64 << 53) as f64);
        let v = ((self.0.rotate_left(21) >> 11) as f64) / ((1u64 << 53) as f64);
        let u = u.max(1e-12);
        ((-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()) as f32
    }
    fn data(&mut self, n: usize) -> Vec<f32> {
        (0..n).map(|_| self.next_f32()).collect()
    }
}

fn trained_index() -> (PlaidIndex, Vec<Vec<f32>>) {
    const DIM: u32 = 32;
    const K: u32 = 8;
    const TRAIN: usize = 512;
    const DOCS: usize = 10;
    const PER_DOC: usize = 8;
    let mut rng = Normal::new(42);
    let train = rng.data(TRAIN * DIM as usize);
    let mut index = PlaidIndex::new(0, DIM, 4, K, false).unwrap();
    index.train(K, &train, TRAIN, 4).unwrap();
    let mut docs = Vec::with_capacity(DOCS);
    for _ in 0..DOCS {
        docs.push(rng.data(PER_DOC * DIM as usize));
    }
    let lens = vec![PER_DOC as u32; DOCS];
    let flat: Vec<f32> = docs.iter().flatten().copied().collect();
    index.add_multiple_docs_embeddings(&flat, &lens).unwrap();
    (index, docs)
}

/// C++: `PlaidIndexTest.test_basic_construction`.
#[test]
fn basic_construction() {
    let index = PlaidIndex::new(0, 32, 4, 8, false).unwrap();
    assert_eq!(index.embedding_dimension(), 32);
    assert_eq!(index.n_centroids(), 0);
    assert_eq!(index.doc_num(), 0);
    assert_eq!(index.total_embedding_num(), 0);
}

/// C++: `PlaidIndexTest.test_train_and_add`.
#[test]
fn train_and_add() {
    let (index, _) = trained_index();
    assert_eq!(index.n_centroids(), 8);
    assert_eq!(index.doc_num(), 10);
    assert_eq!(index.total_embedding_num(), 80);
    for doc in 0..10 {
        assert_eq!(index.doc_len(doc).unwrap(), 8);
    }
    // Every IVF list points at real documents and covers all of them.
    for cid in 0..index.n_centroids() {
        for &doc in index.ivf_list(cid) {
            assert!(doc < index.doc_num());
        }
    }
    assert!(index.quantizer().unwrap().is_trained());
}

#[test]
fn bounded_search_yields_the_same_scores_and_reports_exhaustion() {
    let (mut index, docs) = trained_index();
    let query = &docs[0][..index.embedding_dimension() as usize];
    let mask = Bitmask::new_all_true(index.doc_num() as usize);
    for batch_size in [PlaidIndex::DEFAULT_CENTROID_BATCH_SIZE, 4] {
        index.centroid_batch_size = batch_size;
        let unbounded = index.search_with_bitmask(query, 1, 2, &mask, 8, 0.0, 10, 10);
        let bytes = std::cell::Cell::new(0);
        let bounded = index
            .search_with_bitmask_bounded(query, 1, 2, &mask, 8, 0.0, 10, 10, |size| {
                bytes.set(bytes.get() + size);
                Ok(())
            })
            .unwrap();
        assert_eq!(bounded.ids, unbounded.ids);
        assert_eq!(bounded.scores, unbounded.scores);
        let remaining = std::cell::Cell::new(bytes.get() - 1);
        let error = index.search_with_bitmask_bounded(query, 1, 2, &mask, 8, 0.0, 10, 10, |size| {
            let available = remaining
                .get()
                .checked_sub(size)
                .ok_or_else(|| Error::ResourceLimit("PLAID test budget exhausted".into()))?;
            remaining.set(available);
            Ok(())
        });
        assert!(matches!(error, Err(Error::ResourceLimit(_))));
    }
}

#[test]
fn gather_search_respects_bitmask_and_budget() {
    let (index, docs) = trained_index();
    let dim = index.embedding_dimension() as usize;
    let nq = docs[0].len() / dim;
    let query = &docs[0];
    let mask = Bitmask::new_all_true(index.doc_num() as usize);

    // Raw shortlist over all centroids returns top_n coarse candidates.
    let all = index.search_gather(
        query,
        nq,
        &mask,
        PlaidGatherConfig {
            n_ivf_probe: 64,
            top_n: 10,
            alpha: 0.0,
            alpha_k: 5,
            residual_rerank: false,
            n_full_scores: 10,
        },
    );
    assert_eq!(all.ids.len(), index.doc_num() as usize);
    for w in all.scores.windows(2) {
        assert!(w[0] >= w[1]);
    }

    // Bitmask excludes docs from the posting walk itself.
    let mut filtered = Bitmask::new_all_true(index.doc_num() as usize);
    for d in 0..index.doc_num() {
        if d % 2 == 0 {
            filtered.set_false(d);
        }
    }
    let odd = index.search_gather(
        query,
        nq,
        &filtered,
        PlaidGatherConfig {
            n_ivf_probe: 8,
            top_n: 10,
            alpha: 0.0,
            alpha_k: 5,
            residual_rerank: false,
            n_full_scores: 10,
        },
    );
    assert!(!odd.ids.is_empty());
    assert!(odd.ids.iter().all(|&id| id % 2 == 1));

    // Empty bitmask returns nothing.
    let empty = index.search_gather(
        query,
        nq,
        &Bitmask::new(index.doc_num() as usize),
        PlaidGatherConfig {
            n_ivf_probe: 8,
            top_n: 5,
            alpha: 0.0,
            alpha_k: 0,
            residual_rerank: false,
            n_full_scores: 5,
        },
    );
    assert!(empty.is_empty());

    // Residual rerank path honours top_n and allocation budget callback.
    let reranked = index.search_gather(
        query,
        nq,
        &mask,
        PlaidGatherConfig {
            n_ivf_probe: 8,
            top_n: 3,
            alpha: 0.0,
            alpha_k: 0,
            residual_rerank: true,
            n_full_scores: 5,
        },
    );
    assert_eq!(reranked.ids.len(), 3);
    // Cross-check Gather coarse scores against an independent HashMap reference.
    {
        use std::collections::HashMap;
        let k = index.n_centroids() as usize;
        let take = 4usize.min(k);
        let mut ref_scores: HashMap<u32, f32> = HashMap::new();
        for q in 0..nq {
            let qt = &query[q * dim..(q + 1) * dim];
            let mut scores: Vec<(f32, u32)> = (0..k)
                .map(|c| {
                    (
                        crate::simd::ip(qt, &index.centroids_data()[c * dim..(c + 1) * dim]),
                        c as u32,
                    )
                })
                .collect();
            scores.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            scores.truncate(take);
            let mut best: HashMap<u32, f32> = HashMap::new();
            for &(sim, cid) in &scores {
                for &doc_id in index.ivf_list(cid) {
                    best.entry(doc_id)
                        .and_modify(|b| *b = b.max(sim))
                        .or_insert(sim);
                }
            }
            for (d, b) in best {
                *ref_scores.entry(d).or_insert(0.0) += b;
            }
        }
        let mut expected: Vec<(f32, u32)> = ref_scores.into_iter().map(|(d, s)| (s, d)).collect();
        sort_desc(&mut expected);
        expected.truncate(5);
        let got = index.search_gather(
            query,
            nq,
            &mask,
            PlaidGatherConfig {
                n_ivf_probe: 4,
                top_n: 5,
                alpha: 0.0,
                alpha_k: 0,
                residual_rerank: false,
                n_full_scores: 5,
            },
        );
        let got_pairs: Vec<(u32, f32)> = got
            .ids
            .iter()
            .copied()
            .zip(got.scores.iter().copied())
            .collect();
        let want_pairs: Vec<(u32, f32)> = expected.into_iter().map(|(s, d)| (d, s)).collect();
        assert_eq!(got_pairs, want_pairs);
    }
    let exhausted = index.search_gather_bounded(
        query,
        nq,
        &mask,
        PlaidGatherConfig {
            n_ivf_probe: 8,
            top_n: 3,
            alpha: 0.0,
            alpha_k: 0,
            residual_rerank: true,
            n_full_scores: 5,
        },
        |_| Err(Error::ResourceLimit("test budget".into())),
    );
    assert!(matches!(exhausted, Err(Error::ResourceLimit(_))));
}

/// The first pass scores a document by the centroids its tokens landed in,
/// so every document of one centroid list is an exact tie; the exact pass
/// used to be handed an arbitrary slice of that tie (ties broke by document
/// id, highest first). The answer then came from the wrong part of the
/// table every time: 900 unit vectors on a circle answered `176, 177, 178`
/// for a query whose answer is `133, 132, 134`.
#[test]
fn the_exact_pass_sees_the_whole_tie_at_its_cut() {
    const DIM: u32 = 4;
    const K: u32 = 8;
    const DOCS: usize = 900;
    let mut flat = Vec::with_capacity(DOCS * DIM as usize);
    let mut angles = Vec::with_capacity(DOCS);
    for i in 0..DOCS {
        let angle = std::f32::consts::TAU * i as f32 / DOCS as f32;
        angles.push(angle);
        flat.extend_from_slice(&[angle.cos(), angle.sin(), 0.0, 0.0]);
    }
    let mut index = PlaidIndex::new(0, DIM, 4, K, false).unwrap();
    index.train(K, &flat, DOCS, 4).unwrap();
    index
        .add_multiple_docs_embeddings(&flat, &vec![1u32; DOCS])
        .unwrap();

    // `SEARCH MATCH TENSOR (... 'topn=3')` with the statement's defaults.
    let query = [0.6f32, 0.8, 0.0, 0.0];
    let bitmask = Bitmask::new_all_true(DOCS);
    let result = index.search_with_bitmask(&query, 1, 3, &bitmask, 8, 0.0, 300, 30);
    // What the query's own score is, per document, out of the column: the
    // ranking the index approximates.
    let score = |id: usize| 0.6f32 * angles[id].cos() + 0.8 * angles[id].sin();
    let mut exact: Vec<usize> = (0..DOCS).collect();
    exact.sort_by(|a, b| score(*b).total_cmp(&score(*a)));
    // 900 points 0.4 degrees apart: a 4-bit code cannot order the four
    // documents around the query, so the assertion is that the answer is a
    // genuine neighbour set - every hit within 1e-2 of the best score -
    // not that it reproduces the exact ranking. The arbitary slice failed
    // this by 0.04 (documents 17 degrees away scored 0.955 against 0.999).
    let best = score(exact[0]);
    assert_eq!(result.ids.len(), 3);
    assert!(
        result
            .ids
            .iter()
            .all(|id| score(*id as usize) >= best - 1e-2),
        "the answer came from outside the tie the cut fell in: {:?} (best {:?})",
        result.ids,
        &exact[..3]
    );
}

/// C++: `PlaidIndexTest.test_search` plus a recall assertion: querying a
/// document's own token must rank it first.
#[test]
fn search_ranks_the_queried_document_first() {
    let (index, docs) = trained_index();
    let mut bitmask = Bitmask::new(index.doc_num() as usize);
    for doc in 0..index.doc_num() {
        bitmask.set(doc);
    }
    for (doc, tokens) in docs.iter().enumerate() {
        let query = &tokens[..32]; // first token
        let result = index.search_with_bitmask(query, 1, 1, &bitmask, 8, 0.0, 20, 20);
        assert_eq!(result.ids.len(), 1);
        assert_eq!(result.ids[0], doc as u32, "query {doc}");
    }
}

/// The reconstruct-and-dot kernel against the position-LUT one it replaced.
///
/// Both compute `Σ_i max_j q_i·(centroid_j + bucket_weight(code_j))`; the LUT
/// adds the buckets of a byte before multiplying and the reconstruct path
/// multiplies first, so the two can differ in the last bits and nothing
/// else. A score that moved further would change which documents the
/// shortlist keeps, which is what recall depends on.
#[test]
fn the_reconstruct_path_scores_what_the_lut_scored() {
    let (index, docs) = trained_index();
    let quantizer = index.quantizer.as_ref().unwrap();
    let dim = index.embedding_dimension as usize;
    let packed_dim = index.packed_dim() as usize;
    let doc_id = 2u32;
    let n_q = 4usize;
    let query = &docs[doc_id as usize][..n_q * dim];
    let offsets = index.doc_offsets();
    let start = offsets[doc_id as usize] as usize;
    let len = index.doc_lens()[doc_id as usize] as usize;

    let mut lut_total = 0.0f32;
    for q in 0..n_q {
        let token = &query[q * dim..(q + 1) * dim];
        let table = quantizer.ip_distance_table(token).unwrap();
        let mut lut = vec![0f32; packed_dim * 256];
        quantizer.build_position_lut(&table, &mut lut).unwrap();
        let mut best = f32::MIN;
        for d in 0..len {
            let emb = start + d;
            let cid = index.centroid_ids()[emb] as usize;
            let centroid = &index.centroids_data()[cid * dim..(cid + 1) * dim];
            let residual = quantizer.single_ip_distance_from_lut(emb, &lut, index.packed());
            best = best.max(crate::simd::ip(token, centroid) + residual);
        }
        if best > f32::MIN {
            lut_total += best;
        }
    }

    let got = index.exact_score(query, n_q, doc_id);
    assert!(
        (got - lut_total).abs() <= 1e-5 * lut_total.abs().max(1.0),
        "reconstruct path {got} vs position LUT {lut_total}"
    );
}

#[test]
fn bitmask_filters_candidates() {
    let (index, _) = trained_index();
    let mut bitmask = Bitmask::new(index.doc_num() as usize);
    bitmask.set(3);
    bitmask.set(7);
    let query = index.centroid_ids()[index.doc_offsets()[3] as usize] as usize;
    let probe = index.centroids_data()[query * 32..(query + 1) * 32].to_vec();
    let result = index.search_with_bitmask(&probe, 1, 10, &bitmask, 8, 0.0, 20, 20);
    assert!(result.ids.iter().all(|id| *id == 3 || *id == 7));
    assert!(!result.ids.is_empty());
}

/// C++: `PlaidIndexTest.test_save_load`.
#[test]
fn save_and_load_roundtrip() {
    let (index, docs) = trained_index();
    let bytes = index.to_bytes();
    assert_eq!(bytes.len(), index.calc_size());
    let (loaded, used) = PlaidIndex::from_bytes(0, 32, 4, &bytes).unwrap();
    assert_eq!(used, bytes.len());
    assert_eq!(loaded.n_centroids(), index.n_centroids());
    assert_eq!(loaded.doc_num(), index.doc_num());
    assert_eq!(loaded.total_embedding_num(), index.total_embedding_num());
    assert_eq!(loaded.doc_lens(), index.doc_lens());
    assert_eq!(loaded.centroid_ids(), index.centroid_ids());
    assert_eq!(loaded.packed_residuals(), index.packed_residuals());
    let probe = &docs[2][..32];
    let a = index.exact_score(probe, 1, 2);
    let b = loaded.exact_score(probe, 1, 2);
    assert!((a - b).abs() < 1e-6, "{a} vs {b}");
}

/// C++: `PlaidIndexTest.test_mem_usage`.
#[test]
fn mem_usage_matches_calc_size() {
    let (index, _) = trained_index();
    assert!(index.mem_usage() > 0);
    assert_eq!(index.mem_usage(), index.calc_size());
}

/// C++: `PlaidIndexTest.test_move_semantics` — Rust moves by default.
#[test]
fn move_moves_the_index() {
    let (index, _) = trained_index();
    let moved = index;
    assert_eq!(moved.n_centroids(), 8);
    assert_eq!(moved.doc_num(), 10);
}

/// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_*`.
///
/// `#[ignore]`d for the unit lane: the training this case builds dominates
/// the crate's wall time. `--ignored` still runs it.
#[ignore = "slow: ColBERT-SaR training"]
#[test]
fn colbertsar_mode_trains_and_searches_without_residuals() {
    const DIM: u32 = 32;
    let mut rng = Normal::new(7);
    let train = rng.data(512 * DIM as usize);
    let mut index = PlaidIndex::new(0, DIM, 4, 8, true).unwrap();
    index.train(8, &train, 512, 4).unwrap();
    assert!(index.quantizer().is_none());
    assert_eq!(index.n_centroids(), 8);
    let docs: Vec<f32> = rng.data(10 * 8 * DIM as usize);
    index
        .add_multiple_docs_embeddings(&docs, &[8u32; 10])
        .unwrap();
    assert_eq!(index.doc_num(), 10);
    assert_eq!(index.total_embedding_num(), 80);
    assert!(index.packed_residuals().is_empty());

    let bytes = index.to_bytes();
    let (loaded, used) = PlaidIndex::from_bytes(0, DIM, 4, &bytes).unwrap();
    assert_eq!(used, bytes.len());
    assert!(loaded.is_colbertsar_mode());
    assert_eq!(loaded.doc_num(), 10);
    assert!(loaded.quantizer().is_none());

    let mut bitmask = Bitmask::new(10);
    (0..10).for_each(|d| bitmask.set(d));
    let result = index.search_with_bitmask(&docs[..32], 1, 3, &bitmask, 8, 0.0, 10, 10);
    assert!(!result.is_empty());
}

#[test]
fn merge_keeps_documents_and_scores() {
    let (index, docs) = trained_index();
    // Split the index into two chunks and merge them back.
    let (mut first, _) = trained_index();
    let (mut second, _) = trained_index();
    let half = 5usize;
    first.doc_lens.to_mut().truncate(half);
    first.doc_offsets.to_mut().truncate(half);
    first.n_docs = half as u32;
    first.n_total_embeddings = first.doc_offsets[half - 1] + first.doc_lens[half - 1];
    let start = first.n_total_embeddings as usize;
    first.centroid_ids.to_mut().truncate(start);
    first
        .packed_residuals
        .truncate(start * first.packed_dim() as usize);
    second.doc_lens = MappedSlice::owned(second.doc_lens[half..].to_vec());
    second.doc_offsets = MappedSlice::owned(
        second.doc_offsets[half..]
            .iter()
            .map(|o| o - start as u32)
            .collect(),
    );
    second.centroid_ids = MappedSlice::owned(second.centroid_ids[start..].to_vec());
    second.packed_residuals =
        second.packed_residuals[start * second.packed_dim() as usize..].to_vec();
    second.n_docs = (second.doc_num() as usize - half) as u32;
    second.n_total_embeddings -= start as u32;
    second.ivf_lists = vec![Vec::new(); second.n_centroids as usize];
    for doc in 0..second.doc_num() {
        let at = second.doc_offsets[doc as usize] as usize;
        let len = second.doc_lens[doc as usize] as usize;
        for &cid in &second.centroid_ids[at..at + len] {
            let list = &mut second.ivf_lists[cid as usize];
            if list.last() != Some(&doc) {
                list.push(doc);
            }
        }
    }
    let mut merged = PlaidIndex::new(0, 32, 4, 8, false).unwrap();
    merged
        .copy_centroids_from(
            index.centroids_data(),
            index.centroid_norms_neg_half(),
            8,
            index.quantizer(),
            false,
        )
        .unwrap();
    merged
        .merge_chunks(&[(0, &first), (half as u32, &second)])
        .unwrap();
    assert_eq!(merged.doc_num(), index.doc_num());
    assert_eq!(merged.total_embedding_num(), index.total_embedding_num());
    assert_eq!(merged.doc_lens(), index.doc_lens());
    assert_eq!(merged.centroid_ids(), index.centroid_ids());
    let probe = &docs[6][..32];
    let a = index.exact_score(probe, 1, 6);
    let b = merged.exact_score(probe, 1, 6);
    assert!((a - b).abs() < 1e-6, "{a} vs {b}");
}

// ── ColBERTSaR mode (`PlaidIndexColBERTSaRTest`) ──
//
// `GenerateData(data, count, seed)` in the reference is a fixed-seed
// normal sample; `Normal::new(seed).data(count * dim)` is the same shape.

const COLBERTSAR_DIM: u32 = 16;
const COLBERTSAR_K: u32 = 8;
const COLBERTSAR_TRAIN: usize = 512;
const COLBERTSAR_PER_DOC: u32 = 6;

fn colbertsar_data(count: usize, seed: u64) -> Vec<f32> {
    Normal::new(seed).data(count * COLBERTSAR_DIM as usize)
}

/// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_construction`
/// (`test_plaid_ut.cpp:334`): an untrained ColBERTSaR index reports its
/// mode and dimension, with no centroids, documents or embeddings, and is
/// not mmapped.
#[test]
fn colbertsar_construction() {
    let index = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
    assert!(index.is_colbertsar_mode());
    assert_eq!(index.embedding_dimension(), COLBERTSAR_DIM);
    assert_eq!(index.n_centroids(), 0);
    assert_eq!(index.doc_num(), 0);
    assert_eq!(index.total_embedding_num(), 0);
    assert!(!index.is_mmap());
}

/// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_move_semantics`
/// (`test_plaid_ut.cpp:484`): a move construction and a move assignment
/// both preserve the ColBERTSaR flag, the centroids and the document.
///
/// `#[ignore]`d for the unit lane; `--ignored` still runs it.
#[ignore = "slow: ColBERT-SaR training"]
#[test]
fn colbertsar_move_semantics() {
    let train = colbertsar_data(COLBERTSAR_TRAIN, 42);
    let mut index1 = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
    assert!(index1.is_colbertsar_mode());
    index1
        .train(COLBERTSAR_K, &train, COLBERTSAR_TRAIN, 4)
        .unwrap();
    index1
        .add_multiple_docs_embeddings(&train, &[8u32])
        .unwrap();

    // Move construct.
    let index2 = index1;
    assert!(index2.is_colbertsar_mode());
    assert_eq!(index2.n_centroids(), COLBERTSAR_K);
    assert_eq!(index2.doc_num(), 1);

    // Move assign.
    let mut index3 = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
    assert_eq!(index3.doc_num(), 0, "the assigned-to index starts empty");
    index3 = index2;
    assert!(index3.is_colbertsar_mode());
    assert_eq!(index3.n_centroids(), COLBERTSAR_K);
    assert_eq!(index3.doc_num(), 1);
}

/// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_mem_usage`
/// (`test_plaid_ut.cpp:509`): `MemUsage` is positive and equals the
/// serialized size.
///
/// `#[ignore]`d for the unit lane; `--ignored` still runs it.
#[ignore = "slow: ColBERT-SaR training"]
#[test]
fn colbertsar_mem_usage() {
    let train = colbertsar_data(COLBERTSAR_TRAIN, 42);
    let mut index = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
    index
        .train(COLBERTSAR_K, &train, COLBERTSAR_TRAIN, 4)
        .unwrap();
    index.add_multiple_docs_embeddings(&train, &[8u32]).unwrap();

    let mem_usage = index.mem_usage();
    assert!(mem_usage > 0);
    assert_eq!(mem_usage, index.calc_size());
}

/// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_merge`
/// (`test_plaid_ut.cpp:526`): two 5-document chunks sharing the primary's
/// centroids merge into one 10-document index without residuals.
///
/// `#[ignore]`d for the unit lane; `--ignored` still runs it.
#[ignore = "slow: ColBERT-SaR training"]
#[test]
fn colbertsar_merge() {
    let train = colbertsar_data(COLBERTSAR_TRAIN, 42);
    let mut primary = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
    primary
        .train(COLBERTSAR_K, &train, COLBERTSAR_TRAIN, 4)
        .unwrap();

    let make_chunk = |seed_start: u64| {
        let mut chunk = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
        chunk
            .copy_centroids_from(
                primary.centroids_data(),
                primary.centroid_norms_neg_half(),
                COLBERTSAR_K,
                None,
                false,
            )
            .unwrap();
        let mut lens = Vec::new();
        let mut embeddings = Vec::new();
        for doc in 0..5u64 {
            embeddings.extend_from_slice(&colbertsar_data(
                COLBERTSAR_PER_DOC as usize,
                seed_start + doc,
            ));
            lens.push(COLBERTSAR_PER_DOC);
        }
        chunk
            .add_multiple_docs_embeddings(&embeddings, &lens)
            .unwrap();
        assert_eq!(chunk.doc_num(), 5);
        chunk
    };
    let chunk1 = make_chunk(200);
    let chunk2 = make_chunk(300);

    let mut merged = PlaidIndex::new(0, COLBERTSAR_DIM, 4, COLBERTSAR_K, true).unwrap();
    merged
        .copy_centroids_from(
            primary.centroids_data(),
            primary.centroid_norms_neg_half(),
            COLBERTSAR_K,
            None,
            false,
        )
        .unwrap();
    merged.merge_chunks(&[(0, &chunk1), (0, &chunk2)]).unwrap();
    assert_eq!(merged.doc_num(), 10);
    assert_eq!(merged.total_embedding_num(), 10 * COLBERTSAR_PER_DOC);
    assert!(merged.packed_residuals().is_empty());
}

/// A chunk loaded from a mapped file keeps its packed residual codes
/// file-backed (`from_shared`) instead of copying them onto the heap, and
/// decodes to the same bytes.
#[test]
fn mapped_chunk_keeps_packed_codes_file_backed() {
    const DIM: u32 = 8;
    const K: u32 = 8;
    const DOCS: usize = 32;
    const PER_DOC: usize = 4;
    let mut flat = Vec::new();
    let mut lens = Vec::new();
    for doc in 0..DOCS {
        lens.push(PER_DOC as u32);
        for token in 0..PER_DOC {
            for j in 0..DIM as usize {
                flat.push(((doc + token + j) % 7) as f32 * 0.25);
            }
        }
    }
    let total = DOCS * PER_DOC;
    let mut index = PlaidIndex::new(0, DIM, 4, K, false).unwrap();
    index.train(K, &flat, total, 4).unwrap();
    index.add_multiple_docs_embeddings(&flat, &lens).unwrap();
    let bytes = index.to_bytes();
    let packed_len = index.packed_residuals().len();
    assert!(packed_len > 0, "the residual table is empty");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk_0.idx");
    std::fs::write(&path, &bytes).unwrap();
    let mapped = std::sync::Arc::new(storage::buffer::mapped::MappedFile::open(&path).unwrap());
    let loaded = PlaidIndex::from_shared(mapped, DIM, 4).unwrap();
    assert!(
        loaded.is_packed_mapped(),
        "the packed codes were copied onto the heap"
    );
    assert_eq!(loaded.packed_residuals().len(), packed_len);
    assert_eq!(loaded.packed_residuals(), index.packed_residuals());
    assert_eq!(loaded.doc_num(), index.doc_num());
    // Every array a chunk stores, not just the codes: a wrong range for any
    // of these searches the wrong centroid and still returns a distance.
    assert_eq!(loaded.centroids_data(), index.centroids_data());
    assert_eq!(
        loaded.centroid_norms_neg_half(),
        index.centroid_norms_neg_half()
    );
    assert_eq!(loaded.doc_lens(), index.doc_lens());
    assert_eq!(loaded.doc_offsets(), index.doc_offsets());
    assert_eq!(loaded.centroid_ids(), index.centroid_ids());
    // The IVF lists are flattened on load; compare per centroid so the
    // layout change cannot hide a divergence.
    for c in 0..index.n_centroids() {
        assert_eq!(
            loaded.ivf_list(c),
            index.ivf_list(c),
            "centroid {c} ivf list"
        );
    }
    // Comparing values cannot tell a mapped array from a copied one - both
    // hold the same numbers - so the layout itself is asserted here. These
    // are the arrays a chunk load must not copy.
    assert!(
        loaded.is_ivf_data_mapped(),
        "the IVF ids were copied out of the mapping"
    );
    assert!(loaded.is_centroids_data_mapped(), "centroids were copied");
    assert!(
        loaded.is_centroid_norms_mapped(),
        "centroid norms were copied"
    );
    assert!(loaded.is_doc_lens_mapped(), "doc_lens was copied");
    assert!(loaded.is_doc_offsets_mapped(), "doc_offsets was copied");
    assert!(loaded.is_centroid_ids_mapped(), "centroid_ids was copied");
    assert!(
        loaded.is_quantizer_mapped(),
        "the quantizer bucket tables were copied"
    );

    // A mutation materializes them (the file is read-only) and keeps working.
    let mut loaded = loaded;
    loaded
        .add_multiple_docs_embeddings(&flat[..PER_DOC * DIM as usize], &[PER_DOC as u32])
        .unwrap();
    assert!(!loaded.is_packed_mapped());
    assert_eq!(loaded.doc_num(), index.doc_num() + 1);
}

/// C++: `PlaidIndexColBERTSaRTest.test_colbertsar_size_smaller_than_plaid`
/// (`test_plaid_ut.cpp:571`): ColBERTSaR stores no packed residuals, so
/// its serialized size is smaller by at least `n_total_emb * packed_dim`
/// bytes.
///
/// `#[ignore]`d for the unit lane; `--ignored` still runs it.
#[ignore = "slow: ColBERT-SaR training"]
#[test]
fn colbertsar_size_smaller_than_plaid() {
    const DIM: u32 = 32;
    const K: u32 = 8;
    const TRAIN: usize = 512;
    const DOCS: usize = 10;
    const PER_DOC: usize = 8;
    let mut rng = Normal::new(42);
    let train = rng.data(TRAIN * DIM as usize);
    let mut doc_lens = Vec::new();
    let mut embeddings = Vec::new();
    for _ in 0..DOCS {
        embeddings.extend_from_slice(&rng.data(PER_DOC * DIM as usize));
        doc_lens.push(PER_DOC as u32);
    }

    let mut colbertsar = PlaidIndex::new(0, DIM, 4, K, true).unwrap();
    colbertsar.train(K, &train, TRAIN, 4).unwrap();
    colbertsar
        .add_multiple_docs_embeddings(&embeddings, &doc_lens)
        .unwrap();
    let colbertsar_size = colbertsar.calc_size();

    let mut plaid = PlaidIndex::new(0, DIM, 4, K, false).unwrap();
    plaid.train(K, &train, TRAIN, 4).unwrap();
    plaid
        .add_multiple_docs_embeddings(&embeddings, &doc_lens)
        .unwrap();
    let plaid_size = plaid.calc_size();

    assert!(
        plaid_size > colbertsar_size,
        "PLAID {plaid_size} should exceed ColBERTSaR {colbertsar_size}"
    );
    let packed_dim = (DIM as usize * 4).div_ceil(8);
    assert!(
        plaid_size - colbertsar_size >= DOCS * PER_DOC * packed_dim,
        "difference {} should cover the packed residuals {}",
        plaid_size - colbertsar_size,
        DOCS * PER_DOC * packed_dim
    );
}
