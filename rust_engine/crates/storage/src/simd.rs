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

//! Portable-SIMD kernels for the multi-vector `MaxSim` inner loop.
//!
//! `MaxSim` scores a document as `sum_q max_d dot(q, d)`. The dot products
//! dominate a multi-vector search - `nq * nd * dim` multiply-adds per candidate
//! document - and they are the one part of the path where a width-8 kernel
//! pays off on its own.
//!
//! This is written with `std::simd` rather than `std::arch` on purpose: it is
//! safe code, so the crates that `#![forbid(unsafe_code)]` (the executor, which
//! owns the in-memory `MaxSim`) can call it, and there is no per-target
//! `cfg`/runtime-feature-detection matrix to keep correct. The workspace pins a
//! nightly toolchain for exactly this reason (`rust-toolchain.toml`).
//!
//! ## Determinism and accuracy
//!
//! The lanes accumulate independently and are reduced in a fixed tree, so the
//! result is deterministic across runs and machines but differs from a strictly
//! sequential sum in the last bits (relative error ~1e-7 for `f32`). Below one
//! vector the scalar loop runs instead and the result is bit-identical to the
//! sequential form, which keeps small dimensions (and the exact-value tests
//! that use them) unchanged.

use std::simd::{f32x8, num::SimdFloat};

/// Dot product over the shorter of the two slices.
pub fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    if n < 8 {
        return a.iter().zip(b).map(|(x, y)| x * y).sum();
    }
    let mut acc = f32x8::splat(0.0);
    let mut i = 0usize;
    while i + 8 <= n {
        let va = f32x8::from_slice(&a[i..i + 8]);
        let vb = f32x8::from_slice(&b[i..i + 8]);
        acc += va * vb;
        i += 8;
    }
    let mut sum = acc.reduce_sum();
    while i < n {
        sum += a[i] * b[i];
        i += 1;
    }
    sum
}

/// `MaxSim` over one document held as `Vec<f32>` tokens.
///
/// A token whose width differs from the query's is skipped, matching the
/// scalar loop the callers used before (`t.len() != q.len()`).
pub fn maxsim_f32(query: &[Vec<f32>], doc: &[Vec<f32>]) -> f32 {
    let rows: Vec<&[f32]> = doc.iter().map(Vec::as_slice).collect();
    maxsim_f32_rows(query, &rows)
}

/// [`maxsim_f32`] over tokens the caller only borrows — a column's `&[f32]`
/// rows straight out of the map, with no `Vec` per token.
/// [`maxsim_f32_rows`] over tokens packed contiguously as `dim` values each.
pub fn maxsim_f32_flat(query: &[Vec<f32>], tokens: &[f32], dim: usize) -> f32 {
    if dim == 0 {
        return 0.0;
    }
    let mut total = 0.0f32;
    for q in query {
        let mut best = f32::NEG_INFINITY;
        for token in tokens.chunks_exact(dim) {
            if token.len() != q.len() {
                continue;
            }
            let score = dot_f32(q, token);
            if score > best {
                best = score;
            }
        }
        if best != f32::NEG_INFINITY {
            total += best;
        }
    }
    total
}

pub fn maxsim_f32_rows(query: &[Vec<f32>], doc: &[&[f32]]) -> f32 {
    let mut total = 0.0f32;
    for q in query {
        let mut best = f32::NEG_INFINITY;
        for t in doc {
            if t.len() != q.len() {
                continue;
            }
            let score = dot_f32(q, t);
            if score > best {
                best = score;
            }
        }
        if best != f32::NEG_INFINITY {
            total += best;
        }
    }
    total
}

#[cfg(test)]
#[path = "simd_tests_ut.rs"]
mod tests;
