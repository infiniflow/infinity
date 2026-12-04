// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Times PLAID's router — the `n_query_tokens × n_centroids` inner products —
//! under three loop orders, and the two-level routing of MARS §3.
//!
//! `cargo run --release -p index --example plaid_router_bench`
//!
//! The three variants compute the same matrix, so this isolates memory traffic
//! and register reuse, not algorithmic work:
//!
//! 1. `per_token` — what `PlaidIndex::compute_query_centroid_scores` does today
//!    (`index.rs:1039-1053`): one full pass over the centroid table per query
//!    token.
//! 2. `blocked` — the same products with the centroid lane block loaded once and
//!    folded into eight accumulators (MARS §4.2's "reuse the document block"),
//!    so the table is streamed once per eight query tokens instead of once per
//!    token.
//! 3. `two_level` — MARS §3's routing: score a few thousand coarse centroids,
//!    then only the leaves under the probed coarse clusters.

#![feature(portable_simd)]

use std::simd::f32x8;
use std::simd::num::SimdFloat;
use std::time::Instant;

use index::plaid::{Bitmask, PlaidIndex, PlaidQuantizer};
use index::simd::ip;

/// Query tokens per accumulator group in [`blocked`]: also the length of its
/// accumulator array.
const GROUP: usize = 8;

fn synth(rows: usize, dim: usize, seed: u64) -> Vec<f32> {
    let mut state = seed | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 40) as f32 / (1u64 << 24) as f32) - 0.5
    };
    let mut out = Vec::with_capacity(rows * dim);
    for _ in 0..rows * dim {
        out.push(next());
    }
    out
}

/// `PlaidIndex::compute_query_centroid_scores` as it stands: one table pass per
/// query token.
fn per_token(
    query: &[f32],
    centroids: &[f32],
    norms: &[f32],
    k: usize,
    nq: usize,
    dim: usize,
) -> Vec<f32> {
    let mut scores = vec![0f32; nq * k];
    for q in 0..nq {
        let token = &query[q * dim..(q + 1) * dim];
        let row = &mut scores[q * k..(q + 1) * k];
        for ((slot, cent), &norm) in row.iter_mut().zip(centroids.chunks_exact(dim)).zip(norms) {
            *slot = ip(token, cent) + norm;
        }
    }
    scores
}

/// The same products with the centroid block held in registers for [`GROUP`]
/// query tokens: one table pass per group.
fn blocked(
    query: &[f32],
    centroids: &[f32],
    norms: &[f32],
    k: usize,
    nq: usize,
    dim: usize,
) -> Vec<f32> {
    let mut scores = vec![0f32; nq * k];
    let mut g = 0;
    while g < nq {
        let gn = GROUP.min(nq - g);
        let tokens: Vec<&[f32]> = (0..gn)
            .map(|i| &query[(g + i) * dim..(g + i + 1) * dim])
            .collect();
        for (c, cent) in centroids.chunks_exact(dim).enumerate() {
            let mut acc = [f32x8::splat(0.0); GROUP];
            let mut i = 0;
            while i + 8 <= dim {
                let y = f32x8::from_slice(&cent[i..]);
                for (a, token) in acc.iter_mut().zip(&tokens) {
                    *a += f32x8::from_slice(&token[i..]) * y;
                }
                i += 8;
            }
            for (j, (a, token)) in acc.iter().zip(&tokens).enumerate() {
                let mut sum = a.reduce_sum();
                for t in i..dim {
                    sum += token[t] * cent[t];
                }
                scores[(g + j) * k + c] = sum + norms[c];
            }
        }
        g += GROUP;
    }
    scores
}

/// Lower bound on the router: touch every centroid byte `nq` times with one
/// multiply-accumulate, no per-token products. If a variant is close to this, it
/// is streaming the table, not computing.
fn stream(query: &[f32], centroids: &[f32], nq: usize, dim: usize) -> f32 {
    let token = &query[..dim];
    let mut sum = 0.0f32;
    for _ in 0..nq {
        for (i, cent) in centroids.chunks_exact(dim).enumerate() {
            sum += token[i % dim] * cent[i % dim];
        }
    }
    sum
}

fn time<F: FnMut() -> f32>(reps: usize, mut f: F) -> f64 {
    let mut sink = 0.0f32;
    let t = Instant::now();
    for _ in 0..reps {
        sink += f();
    }
    let ms = t.elapsed().as_secs_f64() * 1000.0 / reps as f64;
    std::hint::black_box(sink);
    ms
}

fn main() {
    let dim = 128usize;
    let nq = 32usize;
    let reps = 20usize;

    println!("dim {dim}, {nq} query tokens, {reps} reps");
    println!(
        "{:<38} {:>9} {:>10} {:>10} {:>10} {:>9}",
        "config", "stream ms", "flat ms", "blocked ms", "two-level ms", "GB/s"
    );

    // Flat IVF: k = 2^floor(log2(16*sqrt(N))) forced to a power of two.
    // 1M documents x 32 tokens -> 16384 centroids; the paper's MS MARCO leaf
    // count (597M tokens) is 524288. 4096 is the L2-resident control.
    for &(label, k) in &[
        ("L2 control (k=4096)", 4_096usize),
        ("1M docs (k=16384)", 16_384usize),
        ("MS MARCO leaves (k=524288)", 524_288),
    ] {
        let centroids = synth(k, dim, 0x9E37_79B9_7F4A_7C15);
        let mut query = synth(nq, dim, 0x2545_F491_4F6C_DD1D);
        for token in query.chunks_exact_mut(dim) {
            let norm = token.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in token.iter_mut() {
                *x /= norm;
            }
        }
        let norms = vec![0.0f32; k];

        let strm = time(reps, || stream(&query, &centroids, nq, dim));
        let flat = time(reps, || {
            let s = per_token(&query, &centroids, &norms, k, nq, dim);
            s[..64].iter().sum()
        });
        let blk = time(reps, || {
            let s = blocked(&query, &centroids, &norms, k, nq, dim);
            s[..64].iter().sum()
        });

        // MARS §3: 4096 coarse centroids, the leaf table under them, 8 coarse
        // probed per token and 8 leaves per probed coarse cluster.
        const N_COARSE: usize = 4096;
        let per_coarse = k / N_COARSE;
        let coarse = synth(N_COARSE, dim, 0x1234_5678_9ABC_DEF1);
        let coarse_norms = vec![0.0f32; N_COARSE];
        let probe_coarse = 8usize;
        let probe_leaf = 8usize.min(per_coarse);
        let cs = blocked(&query, &coarse, &coarse_norms, N_COARSE, nq, dim);
        // Per token: the coarse top-8, then the leaves under them. The leaf
        // stage is per token because the eight clusters are scattered.
        let leaf = time(reps, || {
            let cs = blocked(&query, &coarse, &coarse_norms, N_COARSE, nq, dim);
            let mut sink = 0.0f32;
            for q in 0..nq {
                let mut top: Vec<(f32, usize)> =
                    (0..N_COARSE).map(|c| (cs[q * N_COARSE + c], c)).collect();
                top.select_nth_unstable_by(probe_coarse, |a, b| b.0.total_cmp(&a.0));
                let token = &query[q * dim..(q + 1) * dim];
                for &(_, c) in &top[..probe_coarse] {
                    let base = c * per_coarse * dim;
                    for l in 0..probe_leaf {
                        let cent = &centroids[base + l * dim..base + (l + 1) * dim];
                        sink += ip(token, cent);
                    }
                }
            }
            sink
        });
        std::hint::black_box(&cs);

        // Bytes the flat loop streams over the table: one full pass per token.
        let gbs = (k * dim * 4 * nq) as f64 / (flat * 1e-3) / 1e9;
        println!(
            "{:<38} {:>9.3} {:>10.3} {:>10.3} {:>10.3} {:>9.1}   ({}x coarse, {}x{} leaves)",
            label, strm, flat, blk, leaf, gbs, N_COARSE, probe_coarse, probe_leaf
        );
        println!(
            "{:<38} {:>9} {:>10.0} {:>10.0} {:>10.0}",
            "  -> single-core QPS ceiling",
            "",
            1000.0 / flat,
            1000.0 / blk,
            1000.0 / leaf
        );
    }

    // ── End to end on a real dim-128 index ────────────────────────────────
    // The share the router holds of a whole `search_with_bitmask`. A cut to
    // `n_doc_to_score = n_full_scores = 1` leaves routing plus the centoid-id
    // approximation, so the two settings bracket the two stages.
    // `rows x 32` tokens: 32k docs puts k above the 4096 batch boundary (the
    // batched IVF path), 8k docs keeps it below (the flat one).
    let rows: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(32_000);
    let per_row = 32usize;
    let total = rows * per_row;
    let k = PlaidIndex::compute_auto_n_centroids(total as u64);
    // The build is minutes, every measurement after it is milliseconds: keep the
    // serialized index in `.scratch/` so a rerun only loads it.
    let cache = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../.scratch/plaid_router_bench");
    let cache_file = cache.join(format!("idx_{rows}x{per_row}_{dim}.bin"));
    let t = Instant::now();
    let index = if let Ok(bytes) = std::fs::read(&cache_file) {
        let (index, used) = PlaidIndex::from_bytes(0, dim as u32, 4, &bytes).unwrap();
        assert_eq!(used, bytes.len());
        println!(
            "\nloaded {rows} docs x {per_row} tokens, dim {dim}, k {k} in {:.2} s",
            t.elapsed().as_secs_f64()
        );
        index
    } else {
        let mut flat = Vec::with_capacity(total * dim);
        for _ in 0..total {
            flat.extend_from_slice(&synth(1, dim, 0xA5A5_1234_5678_9ABC));
        }
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for x in flat.iter_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *x += ((state >> 40) as f32 / (1u64 << 24) as f32) - 0.5;
        }
        let lens = vec![per_row as u32; rows];
        let mut index = PlaidIndex::new(0, dim as u32, 4, k, false).unwrap();
        index.train(k, &flat, total, 4).unwrap();
        index.add_multiple_docs_embeddings(&flat, &lens).unwrap();
        index.finalize_ivf();
        println!(
            "\nbuilt {rows} docs x {per_row} tokens, dim {dim}, k {k} in {:.1} s",
            t.elapsed().as_secs_f64()
        );
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&cache_file, index.to_bytes()).unwrap();
        index
    };

    let query = synth(per_row, dim, 0x2545_F491_4F6C_DD1D);
    let mask = Bitmask::new_all_true(index.doc_num() as usize);
    let e2e_reps = 10usize;
    // `time(probe)` = fixed (router + IVF setup) + per-probe (candidate
    // collection + scoring every candidate with the centroid approximation).
    // Sweeping the probe count separates the two: the intercept is the router.
    let run = |probe: usize, n_doc: usize, n_full: usize| {
        for _ in 0..2 {
            let _ =
                index.search_with_bitmask(&query, per_row, 10, &mask, probe, -0.1, n_doc, n_full);
        }
        let t = Instant::now();
        for _ in 0..e2e_reps {
            let _ =
                index.search_with_bitmask(&query, per_row, 10, &mask, probe, -0.1, n_doc, n_full);
        }
        t.elapsed().as_secs_f64() * 1000.0 / e2e_reps as f64
    };
    let line = |samples: &[(f64, f64)]| {
        let n = samples.len() as f64;
        let (sx, sy) = samples
            .iter()
            .fold((0.0, 0.0), |(x, y), (p, t)| (x + p, y + t));
        let sxx = samples.iter().map(|(p, _)| p * p).sum::<f64>();
        let sxy = samples.iter().map(|(p, t)| p * t).sum::<f64>();
        let slope = (n * sxy - sx * sy) / (n * sxx - sx * sx);
        ((sy - slope * sx) / n, slope)
    };

    println!("  probe sweep (n_doc_to_score 1000, n_full 1):");
    let mut samples = Vec::new();
    for &probe in &[1usize, 2, 4, 8, 16] {
        let ms = run(probe, 1000, 1);
        samples.push((probe as f64, ms));
        println!("    nprobe {probe:>2}: {ms:>7.3} ms");
    }
    let (fixed, per_probe) = line(&samples);
    println!("    -> fixed {fixed:.3} ms, {per_probe:.3} ms per probe");

    println!("  exact-depth sweep (nprobe 8, n_doc_to_score 1000):");
    let mut samples = Vec::new();
    for &n_full in &[1usize, 10, 25, 50, 100, 200] {
        let ms = run(8, 1000, n_full);
        samples.push((n_full as f64, ms));
        println!("    n_full {n_full:>3}: {ms:>7.3} ms");
    }
    let (rest, per_doc) = line(&samples);
    let full = run(8, 1000, 100);
    println!(
        "  -> full(8, 1000, 100) {full:.3} ms = {rest:.3} ms (router + candidate approx) \
         + {per_doc:.4} ms x 100 reranked docs"
    );
    println!(
        "  -> rerank {:.0}% of the query; router {:.0}%; halving rerank gives {:.2}x QPS",
        100.0 * per_doc * 100.0 / full,
        100.0 * fixed / full,
        full / (full - per_doc * 50.0)
    );

    // ── What the rerank stage spends on each half ─────────────────────────
    // `exact_score_batch` does three things per query: gather each candidate
    // token's f32 centroid, take `query token × that centroid` for every
    // (query token, doc token) pair, and run one 256-entry LUT scan per pair.
    let docs = 100usize;
    let cand: Vec<u32> = (0..docs as u32).collect();
    for _ in 0..2 {
        let _ = index.exact_score_batch(&query, per_row, &cand);
    }
    let t = Instant::now();
    for _ in 0..20 {
        let _ = index.exact_score_batch(&query, per_row, &cand);
    }
    let exact_ms = t.elapsed().as_secs_f64() * 1000.0 / 20.0;
    println!(
        "  exact_score_batch({docs} docs x {per_row} tokens x {per_row} query tokens) \
         {exact_ms:.3} ms = {:.4} ms/doc",
        exact_ms / docs as f64
    );

    let n_pairs = docs * per_row * per_row;
    let mut tot: Vec<f32> = Vec::with_capacity(docs * per_row * dim);
    for _ in 0..docs * per_row {
        tot.extend_from_slice(&synth(1, dim, 0x1357_9BDF_2468_ACE0));
    }
    let scalar = time(5, || {
        let mut sink = 0.0f32;
        for q in 0..per_row {
            let token = &query[q * dim..(q + 1) * dim];
            for t in 0..docs * per_row {
                sink += token
                    .iter()
                    .zip(&tot[t * dim..(t + 1) * dim])
                    .map(|(a, b)| a * b)
                    .sum::<f32>();
            }
        }
        sink
    });
    let simd = time(5, || {
        let mut sink = 0.0f32;
        for q in 0..per_row {
            let token = &query[q * dim..(q + 1) * dim];
            for t in 0..docs * per_row {
                sink += ip(token, &tot[t * dim..(t + 1) * dim]);
            }
        }
        sink
    });
    println!("    centroid term: scalar {scalar:.3} ms, simd::ip {simd:.3} ms ({n_pairs} pairs)");

    let mut qz = PlaidQuantizer::new(4, dim as u32).unwrap();
    let residuals = synth(8 * per_row, dim, 0x0F1E_2D3C_4B5A_6978);
    qz.train(&residuals, 8 * per_row).unwrap();
    let packed = qz.quantize(&residuals, 8 * per_row).unwrap();
    let packed_dim = qz.packed_dim() as usize;
    let mut luts = vec![0f32; per_row * packed_dim * 256];
    for q in 0..per_row {
        let table = qz
            .ip_distance_table(&query[q * dim..(q + 1) * dim])
            .unwrap();
        qz.build_position_lut(
            &table,
            &mut luts[q * packed_dim * 256..(q + 1) * packed_dim * 256],
        )
        .unwrap();
    }
    let lut_ms = time(5, || {
        let mut sink = 0.0f32;
        for i in 0..docs * per_row {
            let emb = i % (8 * per_row);
            for q in 0..per_row {
                let lut = &luts[q * packed_dim * 256..(q + 1) * packed_dim * 256];
                sink += qz.single_ip_distance_from_lut(emb, lut, &packed);
            }
        }
        sink
    });
    println!(
        "    residual LUT term: {lut_ms:.3} ms ({n_pairs} pairs of {packed_dim} lookups, \
         {:.2} ns/pair, LUT {:.1} MB)",
        lut_ms * 1e6 / n_pairs as f64,
        (per_row * packed_dim * 256 * 4) as f64 / 1e6
    );

    // The same work the other way round: unpack each document token into f32
    // once, then MaxSim it against every query token. MARS §4.2's "unpack each
    // document token only once for all query tokens": the LUT scans the same
    // code byte `n_query_tokens` times, this touches it once.
    let mut codes = vec![0u8; docs * per_row * packed_dim];
    for (i, c) in codes.iter_mut().enumerate() {
        let mut s = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        s ^= s << 13;
        s ^= s >> 7;
        *c = (s >> 33) as u8;
    }
    let weights = qz.bucket_weights().to_vec();
    let mut unpacked = vec![0f32; per_row * dim];
    let fused = time(5, || {
        let mut sink = 0.0f32;
        for doc in 0..docs {
            for d in 0..per_row {
                let row =
                    &codes[(doc * per_row + d) * packed_dim..(doc * per_row + d + 1) * packed_dim];
                let out = &mut unpacked[d * dim..(d + 1) * dim];
                for (j, &b) in row.iter().enumerate() {
                    out[2 * j] = weights[(b & 15) as usize];
                    out[2 * j + 1] = weights[(b >> 4) as usize];
                }
            }
            for q in 0..per_row {
                let token = &query[q * dim..(q + 1) * dim];
                let mut best = f32::MIN;
                for d in 0..per_row {
                    best = best.max(ip(token, &unpacked[d * dim..(d + 1) * dim]));
                }
                sink += best;
            }
        }
        sink
    });
    println!(
        "    unpack-once + simd MaxSim: {fused:.3} ms (+1.07 ms centroid term = {:.3} ms total)",
        fused + 1.07
    );

    // Candidate approximation: `max` over the centroid scores of a document's
    // tokens, once per query token. `scores` is `[n_query_tokens][k]`, so the
    // token-outer order (what `approximate_score` does) strides by `k * 4` bytes
    // per query token, while the query-outer order keeps one `k`-row in cache.
    let k = k as usize;
    let n_cand = 4000usize;
    let cids: Vec<u32> = (0..n_cand * per_row)
        .map(|i| ((i as u64 * 2_654_435_761) % k as u64) as u32)
        .collect();
    let scores = synth(per_row * k, 1, 0x1111_2222_3333_4444);
    let token_outer = time(5, || {
        let mut sink = 0.0f32;
        for c in 0..n_cand {
            let ids = &cids[c * per_row..(c + 1) * per_row];
            let mut ms = [f32::MIN; 32];
            for &cid in ids {
                for (q, slot) in ms.iter_mut().enumerate() {
                    *slot = slot.max(scores[q * k + cid as usize]);
                }
            }
            sink += ms.iter().sum::<f32>();
        }
        sink
    });
    let query_outer = time(5, || {
        let mut sink = 0.0f32;
        for c in 0..n_cand {
            let ids = &cids[c * per_row..(c + 1) * per_row];
            let mut total = 0.0f32;
            for q in 0..per_row {
                let row = &scores[q * k..(q + 1) * k];
                let mut best = f32::MIN;
                for &cid in ids {
                    best = best.max(row[cid as usize]);
                }
                total += best;
            }
            sink += total;
        }
        sink
    });
    println!(
        "  candidate approx ({n_cand} docs x {per_row} tokens x {per_row} q): \
         token-outer {token_outer:.3} ms, query-outer {query_outer:.3} ms"
    );

    // Same stage with the scores stored centroid-major: a document token's
    // `n_query_tokens` scores are then one contiguous 128-byte run, so the max
    // over tokens is four vector loads per token instead of 32 strided scalar
    // ones. The router that produces this layout writes each centroid's scores
    // contiguously, which the block-reuse loop order already does.
    let mut scores_t = vec![0f32; k * per_row];
    for q in 0..per_row {
        for c in 0..k {
            scores_t[c * per_row + q] = scores[q * k + c];
        }
    }
    let centroid_major = time(5, || {
        let mut sink = 0.0f32;
        for c in 0..n_cand {
            let ids = &cids[c * per_row..(c + 1) * per_row];
            let mut acc = [f32x8::splat(f32::MIN); 4];
            for &cid in ids {
                let row = &scores_t[cid as usize * per_row..(cid as usize + 1) * per_row];
                for (j, a) in acc.iter_mut().enumerate() {
                    *a = a.simd_max(f32x8::from_slice(&row[j * 8..]));
                }
            }
            sink += acc.iter().map(|a| a.reduce_max()).sum::<f32>();
        }
        sink
    });
    println!("    centroid-major + 4x f32x8 max: {centroid_major:.3} ms");

    // The router writes `[n_query_tokens][k]` and that is the layout the flat
    // path's threshold check and probe ranking also read, so the transposed
    // copy is the alternative to changing the router: 32x32 tiles keep both
    // sides of the copy in cache.
    let together = time(5, || {
        let mut sink = 0.0f32;
        let mut t = vec![0f32; k * per_row];
        const T: usize = 32;
        for c0 in (0..k).step_by(T) {
            for q0 in (0..per_row).step_by(T) {
                for q in q0..(q0 + T).min(per_row) {
                    for c in c0..(c0 + T).min(k) {
                        t[c * per_row + q] = scores[q * k + c];
                    }
                }
            }
        }
        for c in 0..n_cand {
            let ids = &cids[c * per_row..(c + 1) * per_row];
            let mut acc = [f32x8::splat(f32::MIN); 4];
            for &cid in ids {
                let row = &t[cid as usize * per_row..(cid as usize + 1) * per_row];
                for (j, a) in acc.iter_mut().enumerate() {
                    *a = a.simd_max(f32x8::from_slice(&row[j * 8..]));
                }
            }
            sink += acc.iter().map(|a| a.reduce_max()).sum::<f32>();
        }
        sink
    });
    println!("    transpose + centroid-major: {together:.3} ms");
}
