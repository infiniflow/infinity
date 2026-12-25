//! PLAID Gather coarse-scoring benchmark on PLAID storage in `rust_engine`.
//! Build & run (release):
//!   cargo run --release -p index --example plaid_gather_bench -- <data_dir>
//! where <data_dir> holds docs.bin and queries.bin exported from rgrep.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use index::plaid::{Bitmask, PlaidIndex, PlaidQuantizer};
use index::simd::ip;
use index::vector::{HnswEncoding, HnswIndex, Metric};

struct Doc {
    path: String,
    name: String,
    len: usize,
    off: usize,
}

struct Query {
    path: String,
    name: String,
    nq: usize,
    off: usize,
}

struct Corpus {
    dim: usize,
    docs: Vec<Doc>,
    tokens: Vec<f32>,
    queries: Vec<Query>,
    qtokens: Vec<f32>,
}

fn read_u32<R: Read>(r: &mut R) -> u32 {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).unwrap();
    u32::from_le_bytes(b)
}

fn read_str<R: Read>(r: &mut R) -> String {
    let n = read_u32(r) as usize;
    let mut b = vec![0u8; n];
    r.read_exact(&mut b).unwrap();
    String::from_utf8_lossy(&b).into_owned()
}

fn read_vec<R: Read>(r: &mut R, count: usize) -> Vec<f32> {
    let mut b = vec![0u8; count * 4];
    r.read_exact(&mut b).unwrap();
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

fn load_corpus(dir: &str) -> Corpus {
    let mut r = BufReader::with_capacity(1 << 20, File::open(format!("{dir}/docs.bin")).unwrap());
    let dim = read_u32(&mut r) as usize;
    let n_docs = read_u32(&mut r) as usize;
    let mut docs = Vec::with_capacity(n_docs);
    let mut tokens = Vec::new();
    for _ in 0..n_docs {
        let path = read_str(&mut r);
        let name = read_str(&mut r);
        let len = read_u32(&mut r) as usize;
        let off = tokens.len() / dim;
        tokens.extend_from_slice(&read_vec(&mut r, len * dim));
        docs.push(Doc {
            path,
            name,
            len,
            off,
        });
    }
    let mut r =
        BufReader::with_capacity(1 << 20, File::open(format!("{dir}/queries.bin")).unwrap());
    let qdim = read_u32(&mut r) as usize;
    assert_eq!(qdim, dim);
    let nq = read_u32(&mut r) as usize;
    let mut queries = Vec::with_capacity(nq);
    let mut qtokens = Vec::new();
    for _ in 0..nq {
        let _set = read_str(&mut r);
        let _text = read_str(&mut r);
        let path = read_str(&mut r);
        let name = read_str(&mut r);
        let ntok = read_u32(&mut r) as usize;
        let off = qtokens.len() / dim;
        qtokens.extend_from_slice(&read_vec(&mut r, ntok * dim));
        queries.push(Query {
            path,
            name,
            nq: ntok,
            off,
        });
    }
    Corpus {
        dim,
        docs,
        tokens,
        queries,
        qtokens,
    }
}

impl Corpus {
    fn doc_lens(&self) -> Vec<u32> {
        self.docs.iter().map(|d| d.len as u32).collect()
    }
    fn qslice(&self, q: &Query) -> &[f32] {
        &self.qtokens[q.off * self.dim..(q.off + q.nq) * self.dim]
    }
}

fn exact_score(query: &[f32], nq: usize, dim: usize, doc: &[f32]) -> f32 {
    let mut maxes = vec![f32::MIN; nq];
    for t in doc.chunks_exact(dim) {
        for (i, m) in maxes.iter_mut().enumerate() {
            let s = ip(&query[i * dim..(i + 1) * dim], t);
            if s > *m {
                *m = s;
            }
        }
    }
    maxes.into_iter().filter(|v| *v > f32::MIN).sum()
}

struct Truth {
    top: Vec<u32>,
}

fn compute_truth(c: &Corpus) -> Vec<Truth> {
    let nq = c.queries.len();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(nq);
    let next = AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<Truth>>> =
        (0..nq).map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..threads {
            let next = &next;
            let results = &results;
            s.spawn(move || loop {
                let qi = next.fetch_add(1, Ordering::Relaxed);
                if qi >= nq {
                    break;
                }
                let q = &c.queries[qi];
                let query = c.qslice(q);
                let mut scores = Vec::with_capacity(c.docs.len());
                for doc in &c.docs {
                    let dt = &c.tokens[doc.off * c.dim..(doc.off + doc.len) * c.dim];
                    scores.push(exact_score(query, q.nq, c.dim, dt));
                }
                let mut order: Vec<usize> = (0..c.docs.len()).collect();
                order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then(a.cmp(&b)));
                let top: Vec<u32> = order.iter().take(10).map(|&i| i as u32).collect();
                *results[qi].lock().unwrap() = Some(Truth { top });
            });
        }
    });
    results
        .into_iter()
        .map(|m| m.into_inner().unwrap().unwrap())
        .collect()
}

fn build_hnsw(centroids: &[f32], k: usize, dim: usize, efc: usize) -> HnswIndex {
    let mut g = HnswIndex::with_encoding(dim, 32, efc, 30, Metric::L2, HnswEncoding::Plain);
    for c in 0..k {
        g.add(&centroids[c * dim..(c + 1) * dim]);
    }
    g
}

struct Storage {
    name: String,
    plaid: PlaidIndex,
    centroids: Vec<f32>,
    k: usize,
    ivf: Vec<Vec<u32>>,
    graph: Option<HnswIndex>,
    graph_links_meta_bytes: usize,
    build_ms: f64,
}

fn build_plaid_storage(
    c: &Corpus,
    k: usize,
    nbits: u32,
    name: &str,
    graph_efc: Option<usize>,
) -> Storage {
    let t0 = Instant::now();
    let mut idx = PlaidIndex::new(0, c.dim as u32, nbits, k as u32, false).unwrap();
    let lens = c.doc_lens();
    idx.train(k as u32, &c.tokens, c.tokens.len() / c.dim, 8)
        .unwrap();
    idx.add_multiple_docs_embeddings(&c.tokens, &lens).unwrap();
    idx.finalize_ivf();
    let centroids = idx.centroids_data().to_vec();
    let k = idx.n_centroids() as usize;
    let ivf: Vec<Vec<u32>> = (0..k).map(|i| idx.ivf_list(i as u32).to_vec()).collect();
    let graph = graph_efc.map(|efc| build_hnsw(&centroids, k, c.dim, efc));
    let graph_links_meta_bytes = graph
        .as_ref()
        .map(|g| g.size_in_bytes().saturating_sub(k * c.dim * 4))
        .unwrap_or(0);
    Storage {
        name: name.to_string(),
        plaid: idx,
        centroids,
        k,
        ivf,
        graph,
        graph_links_meta_bytes,
        build_ms: t0.elapsed().as_secs_f64() * 1000.0,
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn normalize_mean(out: &mut [f32], sum: &[f64], n: usize) {
    let mut norm = 0f64;
    for (d, o) in out.iter_mut().enumerate() {
        let v = (sum[d] / n as f64) as f32;
        *o = v;
        norm += (v as f64) * (v as f64);
    }
    let inv = if norm > 0.0 {
        (1.0 / norm.sqrt()) as f32
    } else {
        0.0
    };
    for o in out.iter_mut() {
        *o *= inv;
    }
}

fn two_meanz(members: &[u32], tokens: &[f32], dim: usize) -> (Vec<u32>, Vec<u32>) {
    let a0 = members[0];
    let mut b0 = members[0];
    let mut best = -1.0f32;
    for &m in members {
        let d = index::simd::l2_sq(
            &tokens[a0 as usize * dim..(a0 as usize + 1) * dim],
            &tokens[m as usize * dim..(m as usize + 1) * dim],
        );
        if d > best {
            best = d;
            b0 = m;
        }
    }
    let mut ca = tokens[a0 as usize * dim..(a0 as usize + 1) * dim].to_vec();
    let mut cb = tokens[b0 as usize * dim..(b0 as usize + 1) * dim].to_vec();
    let mut ga = Vec::new();
    let mut gb = Vec::new();
    for _ in 0..4 {
        ga.clear();
        gb.clear();
        let mut sa = vec![0f64; dim];
        let mut sb = vec![0f64; dim];
        for &m in members {
            let v = &tokens[m as usize * dim..(m as usize + 1) * dim];
            if ip(v, &ca) >= ip(v, &cb) {
                ga.push(m);
                for (d, s) in sa.iter_mut().enumerate() {
                    *s += v[d] as f64;
                }
            } else {
                gb.push(m);
                for (d, s) in sb.iter_mut().enumerate() {
                    *s += v[d] as f64;
                }
            }
        }
        if ga.is_empty() || gb.is_empty() {
            break;
        }
        normalize_mean(&mut ca, &sa, ga.len());
        normalize_mean(&mut cb, &sb, gb.len());
    }
    if ga.is_empty() || gb.is_empty() {
        let mid = members.len() / 2;
        return (members[..mid].to_vec(), members[mid..].to_vec());
    }
    (ga, gb)
}

fn build_fine_plaid_storage(
    c: &Corpus,
    seeds: usize,
    tmax: usize,
    nbits: u32,
    name: &str,
    graph_efc: Option<usize>,
) -> Storage {
    let t0 = Instant::now();
    let dim = c.dim;
    let n_tokens = c.tokens.len() / dim;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut seed_ids = Vec::with_capacity(seeds);
    while seed_ids.len() < seeds {
        let id = (rng.next() % n_tokens as u64) as u32;
        if !seed_ids.contains(&id) {
            seed_ids.push(id);
        }
    }
    let seed_cent: Vec<f32> = seed_ids
        .iter()
        .flat_map(|&id| {
            c.tokens[id as usize * dim..(id as usize + 1) * dim]
                .iter()
                .copied()
        })
        .collect();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let chunk = n_tokens.div_ceil(threads).max(1);
    let partial: Vec<std::sync::Mutex<Vec<u32>>> = (0..threads)
        .map(|_| std::sync::Mutex::new(Vec::new()))
        .collect();
    std::thread::scope(|s| {
        for (ti, slot) in partial.iter().enumerate() {
            let seeds_ref = &seed_cent;
            let start = ti * chunk;
            let end = ((ti + 1) * chunk).min(n_tokens);
            s.spawn(move || {
                if start >= end {
                    return;
                }
                let mut out = Vec::with_capacity(end - start);
                for t in start..end {
                    let tok = &c.tokens[t * dim..(t + 1) * dim];
                    let mut best = 0u32;
                    let mut bv = f32::MIN;
                    for ci in 0..seeds {
                        let v = ip(tok, &seeds_ref[ci * dim..(ci + 1) * dim]);
                        if v > bv {
                            bv = v;
                            best = ci as u32;
                        }
                    }
                    out.push(best);
                }
                *slot.lock().unwrap() = out;
            });
        }
    });
    let mut groups = vec![Vec::new(); seeds];
    for (ti, slot) in partial.into_iter().enumerate() {
        for (j, cid) in slot.into_inner().unwrap().into_iter().enumerate() {
            groups[cid as usize].push((ti * chunk + j) as u32);
        }
    }
    let mut stack = groups;
    let mut final_groups = Vec::new();
    while let Some(g) = stack.pop() {
        if g.len() <= tmax || g.len() <= 1 {
            final_groups.push(g);
        } else {
            let (a, b) = two_meanz(&g, &c.tokens, dim);
            stack.push(a);
            stack.push(b);
        }
    }
    let k = final_groups.len();
    let mut centroids = vec![0f32; k * dim];
    let mut centroid_ids = vec![0u32; n_tokens];
    for (ci, g) in final_groups.iter().enumerate() {
        let mut sum = vec![0f64; dim];
        for &m in g {
            centroid_ids[m as usize] = ci as u32;
            for d in 0..dim {
                sum[d] += c.tokens[m as usize * dim + d] as f64;
            }
        }
        normalize_mean(&mut centroids[ci * dim..(ci + 1) * dim], &sum, g.len());
    }
    let mut residuals = vec![0f32; n_tokens * dim];
    for t in 0..n_tokens {
        let cid = centroid_ids[t] as usize;
        for d in 0..dim {
            residuals[t * dim + d] = c.tokens[t * dim + d] - centroids[cid * dim + d];
        }
    }
    let mut quant = PlaidQuantizer::new(nbits, dim as u32).unwrap();
    let sample_n = 50_000.min(n_tokens);
    let step = (n_tokens / sample_n).max(1);
    let mut sample = Vec::new();
    let mut count = 0;
    let mut tid = 0;
    while tid < n_tokens && count < sample_n {
        sample.extend_from_slice(&residuals[tid * dim..(tid + 1) * dim]);
        tid += step;
        count += 1;
    }
    quant.train(&sample, count).unwrap();
    let packed = quant.quantize(&residuals, n_tokens).unwrap();
    drop(residuals);
    let packed_dim = quant.packed_dim();
    let norms: Vec<f32> = centroids
        .chunks_exact(dim)
        .map(|ch| -0.5 * ch.iter().map(|x| x * x).sum::<f32>())
        .collect();

    let mut idx = PlaidIndex::new(0, dim as u32, nbits, k as u32, false).unwrap();
    idx.copy_centroids_from(&centroids, &norms, k as u32, Some(&quant), false)
        .unwrap();
    idx.add_multiple_docs_embeddings_with_centroids(
        &c.doc_lens(),
        &centroid_ids,
        Some(&packed),
        packed_dim,
    )
    .unwrap();
    idx.finalize_ivf();

    let centroids = idx.centroids_data().to_vec();
    let k = idx.n_centroids() as usize;
    let ivf: Vec<Vec<u32>> = (0..k).map(|i| idx.ivf_list(i as u32).to_vec()).collect();
    let graph = graph_efc.map(|efc| build_hnsw(&centroids, k, dim, efc));
    let graph_links_meta_bytes = graph
        .as_ref()
        .map(|g| g.size_in_bytes().saturating_sub(k * dim * 4))
        .unwrap_or(0);
    Storage {
        name: name.to_string(),
        plaid: idx,
        centroids,
        k,
        ivf,
        graph,
        graph_links_meta_bytes,
        build_ms: t0.elapsed().as_secs_f64() * 1000.0,
    }
}

#[derive(Clone, Copy)]
struct GatherParams {
    k_centroids: usize,
    ef_search: usize, // 0 -> scan all centroids; >0 -> HNSW routing with this ef
    k_docs_to_score: usize,
    alpha: f32,       // <= 0 disables alpha pruning
    beta: usize,      // 0 disables early exit in refine
    raw_refine: bool, // true -> exact raw MaxSim; false -> PLAID residual codes
}

struct GatherScratch {
    best_stamp: Vec<u32>,
    best_val: Vec<f32>,
    in_q_stamp: Vec<u32>,
    doc_score: Vec<f32>,
    t_counter: u32,
    q_counter: u32,
}

impl GatherScratch {
    fn new(n_docs: usize) -> Self {
        Self {
            best_stamp: vec![0; n_docs],
            best_val: vec![0.0; n_docs],
            in_q_stamp: vec![0; n_docs],
            doc_score: vec![0.0; n_docs],
            t_counter: 0,
            q_counter: 0,
        }
    }
}

fn run_gather_query(
    c: &Corpus,
    s: &Storage,
    sc: &mut GatherScratch,
    qi: usize,
    topn: usize,
    p: GatherParams,
) -> (Vec<u32>, [f64; 4], usize, usize) {
    let t0 = Instant::now();
    let q = &c.queries[qi];
    let query = c.qslice(q);
    let dim = c.dim;
    let nq = q.nq;
    let k = s.k;

    let mut probed_per_token: Vec<Vec<(u32, f32)>> = Vec::with_capacity(nq);
    for i in 0..nq {
        let qt = &query[i * dim..(i + 1) * dim];
        if p.ef_search > 0 {
            let g = s.graph.as_ref().unwrap();
            let hits = g.search_with_ef(qt, p.k_centroids, p.ef_search);
            let mut v = Vec::with_capacity(hits.len());
            for (cid, _) in hits {
                v.push((cid as u32, ip(qt, &s.centroids[cid * dim..(cid + 1) * dim])));
            }
            probed_per_token.push(v);
        } else {
            let mut top: Vec<(f32, u32)> = Vec::with_capacity(p.k_centroids);
            for cid in 0..k {
                let sim = ip(qt, &s.centroids[cid * dim..(cid + 1) * dim]);
                if top.len() < p.k_centroids {
                    top.push((sim, cid as u32));
                    if top.len() == p.k_centroids {
                        top.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
                    }
                } else if sim > top.last().unwrap().0 {
                    top.pop();
                    top.push((sim, cid as u32));
                    top.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
                }
            }
            probed_per_token.push(top.into_iter().map(|(s, id)| (id, s)).collect());
        }
    }
    let t_route = t0.elapsed();

    // Gather coarse scoring: inverted-list score accumulation.
    let t1 = Instant::now();
    let mut query_docs: Vec<u32> = Vec::new();
    sc.q_counter = sc.q_counter.wrapping_add(1).max(1);
    let q_tag = sc.q_counter;
    for row in &probed_per_token {
        sc.t_counter = sc.t_counter.wrapping_add(1).max(1);
        let token_tag = sc.t_counter;
        let mut token_docs: Vec<u32> = Vec::new();
        for &(cid, sim) in row {
            for &doc_id in &s.ivf[cid as usize] {
                let d = doc_id as usize;
                if sc.best_stamp[d] != token_tag {
                    sc.best_stamp[d] = token_tag;
                    sc.best_val[d] = sim;
                    token_docs.push(doc_id);
                } else if sim > sc.best_val[d] {
                    sc.best_val[d] = sim;
                }
            }
        }
        for doc_id in token_docs {
            let d = doc_id as usize;
            if sc.in_q_stamp[d] != q_tag {
                sc.in_q_stamp[d] = q_tag;
                sc.doc_score[d] = 0.0;
                query_docs.push(doc_id);
            }
            sc.doc_score[d] += sc.best_val[d];
        }
    }
    let t_gather = t1.elapsed();

    // Candidate selection: hard cap + relative alpha pruning.
    let t2 = Instant::now();
    let mut cands: Vec<(f32, u32)> = query_docs
        .iter()
        .map(|&d| (sc.doc_score[d as usize], d))
        .collect();
    let take_n = p.k_docs_to_score.min(cands.len());
    if cands.len() > take_n && take_n > 0 {
        cands.select_nth_unstable_by(take_n - 1, |a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        cands.truncate(take_n);
    }
    cands.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    if p.alpha > 0.0 && !cands.is_empty() && topn > 0 {
        let kth = topn.min(cands.len()) - 1;
        let ref_s = cands[kth].0;
        let threshold = ref_s - ref_s.abs() * p.alpha;
        cands.retain(|c| c.0 >= threshold);
    }
    let avg_cands = cands.len();
    let t_select = t2.elapsed();

    // Refine with PLAID residual codes (or raw tokens), optional beta early exit.
    let t3 = Instant::now();
    let mut final_top: Vec<(f32, u32)> = Vec::new();
    let mut refined_docs = 0usize;
    let score_batch = |ids: &[u32]| -> Vec<f32> {
        if p.raw_refine {
            ids.iter()
                .map(|&id| {
                    let doc = &c.docs[id as usize];
                    exact_score(
                        query,
                        nq,
                        dim,
                        &c.tokens[doc.off * dim..(doc.off + doc.len) * dim],
                    )
                })
                .collect()
        } else {
            s.plaid.exact_score_batch(query, nq, ids)
        }
    };
    if p.beta == 0 || cands.len() <= topn {
        let ids: Vec<u32> = cands.iter().map(|x| x.1).collect();
        refined_docs = ids.len();
        let scores = score_batch(&ids);
        for (s, &id) in scores.into_iter().zip(ids.iter()) {
            final_top.push((s, id));
        }
        final_top.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        final_top.truncate(topn);
    } else {
        let batch_size = topn.saturating_add(p.beta).clamp(16, 128);
        let mut stalls = 0usize;
        'outer: for batch in cands.chunks(batch_size) {
            let ids: Vec<u32> = batch.iter().map(|x| x.1).collect();
            refined_docs += ids.len();
            let scores = score_batch(&ids);
            for (idx, s) in scores.into_iter().enumerate() {
                let doc_id = ids[idx];
                if final_top.len() < topn {
                    final_top.push((s, doc_id));
                    final_top.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
                    continue;
                }
                let worst = final_top.last().unwrap().0;
                if s > worst {
                    final_top.push((s, doc_id));
                    final_top.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
                    final_top.truncate(topn);
                    stalls = 0;
                } else {
                    stalls += 1;
                    if stalls >= p.beta {
                        break 'outer;
                    }
                }
            }
        }
    }
    let t_refine = t3.elapsed();
    let ids: Vec<u32> = final_top.into_iter().map(|x| x.1).collect();
    (
        ids,
        [
            t_route.as_secs_f64() * 1000.0,
            t_gather.as_secs_f64() * 1000.0,
            t_select.as_secs_f64() * 1000.0,
            t_refine.as_secs_f64() * 1000.0,
        ],
        avg_cands,
        refined_docs,
    )
}

fn summarize_gather(
    c: &Corpus,
    truth: &[Truth],
    tmap: &HashMap<String, u32>,
    s: &Storage,
    p: GatherParams,
    topn: usize,
) -> String {
    let mut sc = GatherScratch::new(c.docs.len());
    for qi in 0..10.min(c.queries.len()) {
        let _ = run_gather_query(c, s, &mut sc, qi, topn, p);
    }
    let mut recall = 0.0;
    let mut mrr = 0.0;
    let mut hit = 0.0;
    let mut cands_sum = 0.0;
    let mut refined_sum = 0.0;
    let mut route_sum = 0.0;
    let mut gather_sum = 0.0;
    let mut select_sum = 0.0;
    let mut refine_sum = 0.0;
    let mut totals = Vec::with_capacity(c.queries.len());
    for qi in 0..c.queries.len() {
        let t0 = Instant::now();
        let (ids, st, nc, nr) = run_gather_query(c, s, &mut sc, qi, topn, p);
        let tot = t0.elapsed().as_secs_f64() * 1000.0;
        totals.push(tot);
        route_sum += st[0];
        gather_sum += st[1];
        select_sum += st[2];
        refine_sum += st[3];
        cands_sum += nc as f64;
        refined_sum += nr as f64;
        recall += ids.iter().filter(|id| truth[qi].top.contains(id)).count() as f64 / 10.0;
        let q = &c.queries[qi];
        if let Some(&tid) = tmap.get(&format!("{}\n{}", q.path, q.name)) {
            if let Some(pos) = ids.iter().position(|&id| id == tid) {
                mrr += 1.0 / (pos as f64 + 1.0);
                hit += 1.0;
            }
        }
    }
    totals.sort_by(|a, b| a.total_cmp(b));
    let n = c.queries.len() as f64;
    let p50 = totals[totals.len() / 2];
    let p95 = totals[(totals.len() as f64 * 0.95) as usize];
    let total_bytes = s.plaid.calc_size()
        + if p.ef_search > 0 {
            s.graph_links_meta_bytes
        } else {
            0
        };
    let routing = if p.ef_search > 0 {
        format!("hnsw_ef{}", p.ef_search)
    } else {
        "scan".to_string()
    };
    format!(
        "{}\t{}\t{}\t{}\t{:.2}\t{:.3}\t{:.2}\t{:.1}\t{:.1}\t{:.4}\t{:.4}\t{:.4}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.2}\t{:.3}",
        s.name, routing, p.k_centroids, p.k_docs_to_score, p.alpha,
        total_bytes as f64 / 1e6, total_bytes as f64 / (c.tokens.len() / c.dim) as f64,
        cands_sum / n, refined_sum / n,
        recall / n, mrr / n, hit / n,
        route_sum / n, gather_sum / n, select_sum / n, refine_sum / n,
        p50, p95,
        s.build_ms / 1000.0,
        s.plaid.calc_size() as f64 / 1e6
    )
}

#[allow(clippy::too_many_arguments)]
fn run_plaid_native(
    c: &Corpus,
    truth: &[Truth],
    tmap: &HashMap<String, u32>,
    s: &Storage,
    label: &str,
    top_n: usize,
    nprobe: usize,
    thresh: f32,
    n_doc: usize,
    n_full: usize,
    raw_rerank: bool,
) -> String {
    let mask = Bitmask::new_all_true(c.docs.len());
    for qi in 0..5.min(c.queries.len()) {
        let q = &c.queries[qi];
        let r = s.plaid.search_with_bitmask(
            c.qslice(q),
            q.nq,
            top_n,
            &mask,
            nprobe,
            thresh,
            n_doc,
            n_full,
        );
        std::hint::black_box(r);
    }
    let mut recall = 0.0;
    let mut mrr = 0.0;
    let mut hit = 0.0;
    let mut totals = Vec::with_capacity(c.queries.len());
    for qi in 0..c.queries.len() {
        let q = &c.queries[qi];
        let t0 = Instant::now();
        let r = s.plaid.search_with_bitmask(
            c.qslice(q),
            q.nq,
            top_n,
            &mask,
            nprobe,
            thresh,
            n_doc,
            n_full,
        );
        let mut ids: Vec<u32> = r.ids;
        if raw_rerank {
            let query = c.qslice(q);
            let mut rs: Vec<(f32, u32)> = ids
                .iter()
                .map(|&id| {
                    let doc = &c.docs[id as usize];
                    (
                        exact_score(
                            query,
                            q.nq,
                            c.dim,
                            &c.tokens[doc.off * c.dim..(doc.off + doc.len) * c.dim],
                        ),
                        id,
                    )
                })
                .collect();
            rs.sort_by(|a, b| b.0.total_cmp(&a.0));
            ids = rs.into_iter().take(10).map(|x| x.1).collect();
        }
        let tot = t0.elapsed().as_secs_f64() * 1000.0;
        totals.push(tot);
        recall += ids.iter().filter(|id| truth[qi].top.contains(id)).count() as f64 / 10.0;
        if let Some(&tid) = tmap.get(&format!("{}\n{}", q.path, q.name)) {
            if let Some(pos) = ids.iter().position(|&id| id == tid) {
                mrr += 1.0 / (pos as f64 + 1.0);
                hit += 1.0;
            }
        }
    }
    totals.sort_by(|a, b| a.total_cmp(b));
    let n = c.queries.len() as f64;
    let p50 = totals[totals.len() / 2];
    let p95 = totals[(totals.len() as f64 * 0.95) as usize];
    let bytes_tok = s.plaid.calc_size() as f64 / (c.tokens.len() / c.dim) as f64;
    format!(
        "{}\tplaid_engine\t-\t{}\t0\t{:.3}\t{:.2}\t-\t-\t{:.4}\t{:.4}\t{:.4}\t-\t-\t-\t-\t{:.3}\t{:.3}\t{:.2}\t{:.3}",
        label, top_n,
        s.plaid.calc_size() as f64 / 1e6, bytes_tok,
        recall / n, mrr / n, hit / n,
        p50, p95,
        s.build_ms / 1000.0,
        s.plaid.calc_size() as f64 / 1e6
    )
}

#[allow(clippy::too_many_arguments)]
fn run_prod_gather(
    c: &Corpus,
    truth: &[Truth],
    tmap: &HashMap<String, u32>,
    s: &Storage,
    nprobe: usize,
    pool: usize,
    alpha: f32,
) -> String {
    use index::plaid::PlaidGatherConfig;
    let mask = Bitmask::new_all_true(c.docs.len());
    let cfg = PlaidGatherConfig {
        n_ivf_probe: nprobe,
        top_n: pool,
        alpha,
        alpha_k: 10,
        residual_rerank: false,
        n_full_scores: pool,
    };
    let mut totals = Vec::with_capacity(c.queries.len());
    let mut recall = 0.0;
    let mut mrr = 0.0;
    let mut hit = 0.0;
    for qi in 0..c.queries.len() {
        let q = &c.queries[qi];
        let query = c.qslice(q);
        let t0 = Instant::now();
        let r = s.plaid.search_gather(query, q.nq, &mask, cfg);
        let mut scored: Vec<(f32, u32)> = r
            .ids
            .iter()
            .map(|&id| {
                let doc = &c.docs[id as usize];
                (
                    exact_score(
                        query,
                        q.nq,
                        c.dim,
                        &c.tokens[doc.off * c.dim..(doc.off + doc.len) * c.dim],
                    ),
                    id,
                )
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        let ids: Vec<u32> = scored.into_iter().take(10).map(|x| x.1).collect();
        totals.push(t0.elapsed().as_secs_f64() * 1000.0);
        recall += ids.iter().filter(|id| truth[qi].top.contains(id)).count() as f64 / 10.0;
        if let Some(&tid) = tmap.get(&format!(
            "{}
{}",
            q.path, q.name
        )) {
            if let Some(pos) = ids.iter().position(|&id| id == tid) {
                mrr += 1.0 / (pos as f64 + 1.0);
                hit += 1.0;
            }
        }
    }
    totals.sort_by(|a, b| a.total_cmp(b));
    let n = c.queries.len() as f64;
    let p50 = totals[totals.len() / 2];
    let p95 = totals[(totals.len() as f64 * 0.95) as usize];
    let bytes_tok = s.plaid.calc_size() as f64 / (c.tokens.len() / c.dim) as f64;
    let label = format!("{}_pool{}", s.name, pool);
    format!(
        "{}	prod_gather	{}	{}	{:.2}	{:.3}	{:.2}	-	-	{:.4}	{:.4}	{:.4}	-	-	-	-	{:.3}	{:.3}	{:.2}	{:.3}",
        label, nprobe, pool, alpha,
        s.plaid.calc_size() as f64 / 1e6, bytes_tok,
        recall / n, mrr / n, hit / n, p50, p95,
        s.build_ms / 1000.0, s.plaid.calc_size() as f64 / 1e6
    )
}

fn main() {
    let dir = std::env::args().nth(1).expect("data dir arg");
    let t0 = Instant::now();
    let c = load_corpus(&dir);
    eprintln!(
        "loaded dim={} docs={} tokens={} queries={}",
        c.dim,
        c.docs.len(),
        c.tokens.len() / c.dim,
        c.queries.len()
    );
    let tmap: HashMap<String, u32> = c
        .docs
        .iter()
        .enumerate()
        .map(|(i, d)| (format!("{}\n{}", d.path, d.name), i as u32))
        .collect();
    let tt = Instant::now();
    let truth = compute_truth(&c);
    eprintln!(
        "truth computed in {:.1}s (load {:.1}s)",
        tt.elapsed().as_secs_f64(),
        t0.elapsed().as_secs_f64()
    );

    let plaid_base = build_plaid_storage(&c, 1024, 2, "plaid_k1024_2b", Some(600));
    let mut fine_pag = build_fine_plaid_storage(&c, 256, 256, 2, "finec_2b", Some(600));
    fine_pag.name = format!("finec_k{}_2b", fine_pag.k);

    println!("storage\trouting\tk_centroids\tk_docs\talpha\tindex_MB\tB_per_tok\tavg_cands\tavg_refined\trecall10_exact\tmrr_target\thit10_target\tmean_route_ms\tmean_gather_ms\tmean_select_ms\tmean_refine_ms\tp50_total_ms\tp95_total_ms\tbuild_s\tplaid_only_MB");
    for s in [&plaid_base, &fine_pag] {
        println!(
            "{}",
            run_plaid_native(
                &c,
                &truth,
                &tmap,
                s,
                &format!("{}_native_t10", s.name),
                10,
                8,
                -0.1,
                1000,
                100,
                false
            )
        );
        println!(
            "{}",
            run_plaid_native(
                &c,
                &truth,
                &tmap,
                s,
                &format!("{}_engine_colrerank", s.name),
                100,
                8,
                0.0,
                1000,
                100,
                true
            )
        );
        let configs = [
            GatherParams {
                k_centroids: 20,
                ef_search: 0,
                k_docs_to_score: 500,
                alpha: 0.0,
                beta: 0,
                raw_refine: false,
            },
            GatherParams {
                k_centroids: 20,
                ef_search: 0,
                k_docs_to_score: 250,
                alpha: 0.45,
                beta: 0,
                raw_refine: false,
            },
            GatherParams {
                k_centroids: 30,
                ef_search: 0,
                k_docs_to_score: 500,
                alpha: 0.35,
                beta: 0,
                raw_refine: false,
            },
            GatherParams {
                k_centroids: 20,
                ef_search: 30,
                k_docs_to_score: 250,
                alpha: 0.45,
                beta: 0,
                raw_refine: false,
            },
            GatherParams {
                k_centroids: 30,
                ef_search: 45,
                k_docs_to_score: 250,
                alpha: 0.35,
                beta: 0,
                raw_refine: false,
            },
            GatherParams {
                k_centroids: 40,
                ef_search: 60,
                k_docs_to_score: 500,
                alpha: 0.35,
                beta: 0,
                raw_refine: false,
            },
            GatherParams {
                k_centroids: 20,
                ef_search: 0,
                k_docs_to_score: 500,
                alpha: 0.35,
                beta: 64,
                raw_refine: false,
            },
            GatherParams {
                k_centroids: 20,
                ef_search: 0,
                k_docs_to_score: 500,
                alpha: 0.0,
                beta: 0,
                raw_refine: true,
            },
            GatherParams {
                k_centroids: 20,
                ef_search: 30,
                k_docs_to_score: 500,
                alpha: 0.0,
                beta: 0,
                raw_refine: true,
            },
            GatherParams {
                k_centroids: 30,
                ef_search: 45,
                k_docs_to_score: 500,
                alpha: 0.15,
                beta: 0,
                raw_refine: true,
            },
            GatherParams {
                k_centroids: 30,
                ef_search: 45,
                k_docs_to_score: 500,
                alpha: 0.35,
                beta: 0,
                raw_refine: true,
            },
            GatherParams {
                k_centroids: 20,
                ef_search: 0,
                k_docs_to_score: 500,
                alpha: 0.1,
                beta: 0,
                raw_refine: true,
            },
        ];
        for p in configs {
            println!("{}", summarize_gather(&c, &truth, &tmap, s, p, 10));
        }
        if s.name.starts_with("plaid_k1024") {
            for (nprobe, pool, alpha) in [
                (8usize, 200usize, 0.0f32),
                (20, 200, 0.0),
                (20, 500, 0.0),
                (32, 500, 0.0),
                (20, 500, 0.15),
                (20, 1000, 0.0),
            ] {
                println!(
                    "{}",
                    run_prod_gather(&c, &truth, &tmap, s, nprobe, pool, alpha)
                );
            }
        }
    }
}
