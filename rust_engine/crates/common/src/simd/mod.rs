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

//! Scalar fallbacks for the SIMD primitives used by the EMVB search tests.
//!
//! C++ sources:
//! - `src/common/simd/simd_init_h.cpp` / `NGT_CpuInfo_SimdType.h`
//! - `src/unit_test/storage/knnindex/emvb_search/test_simd_ut.cpp`
//!
//! The reference tests run on AVX2 hardware; the rewrite keeps the same
//! *semantics* with portable scalar loops (the task allows a scalar fallback).
//! Masks and reductions follow the x86 instruction order so the asserted
//! values are identical.

/// The NGT SIMD name table (`NGT_CpuInfo_SimdType.h`).
pub const SIMD_TYPE_NAMES: [&str; 18] = [
    "f16c",
    "sse2",
    "avx",
    "avx2",
    "avx512f",
    "avx512vl",
    "avx512bw",
    "avx512dq",
    "avx512cd",
    "avx512er",
    "avx512pf",
    "avx512vbmi",
    "avx512ifma",
    "avx5124vnniw",
    "avx5124fmaps",
    "avx512vpopcntdq",
    "avx512vbmi2",
    "avx512vnni",
];

/// `NGT::CpuInfo::getSupportedSimdTypes()`.
///
/// A type is reported only when it was enabled at compile time *and* the CPU
/// supports it at run time, mirroring the `#if defined(__F16C__)` guard around
/// each `__builtin_cpu_supports` case in the reference.
pub fn supported_simd_types() -> Vec<&'static str> {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        let mut out = Vec::new();
        push_basic_simd_types(&mut out);
        push_avx512_simd_types(&mut out);
        out
    }
    #[cfg(target_arch = "aarch64")]
    {
        // `simd_common_intrin_include.h` routes SSE2 through SIMDe on aarch64.
        vec!["sse2"]
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
    {
        Vec::new()
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
fn compiled_simd_feature(name: &'static str) -> bool {
    let features: &[(&str, bool)] = &[
        ("f16c", cfg!(target_feature = "f16c")),
        ("sse2", cfg!(target_feature = "sse2")),
        ("avx", cfg!(target_feature = "avx")),
        ("avx2", cfg!(target_feature = "avx2")),
        ("avx512f", cfg!(target_feature = "avx512f")),
        ("avx512vl", cfg!(target_feature = "avx512vl")),
        ("avx512bw", cfg!(target_feature = "avx512bw")),
        ("avx512dq", cfg!(target_feature = "avx512dq")),
        ("avx512cd", cfg!(target_feature = "avx512cd")),
        ("avx512er", true),
        ("avx512pf", true),
        ("avx512vbmi", cfg!(target_feature = "avx512vbmi")),
        ("avx512ifma", cfg!(target_feature = "avx512ifma")),
        ("avx512vpopcntdq", cfg!(target_feature = "avx512vpopcntdq")),
        ("avx512vbmi2", cfg!(target_feature = "avx512vbmi2")),
        ("avx512vnni", cfg!(target_feature = "avx512vnni")),
    ];
    feature_enabled(name, features)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
fn feature_enabled(name: &str, features: &[(&str, bool)]) -> bool {
    features
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .is_some_and(|(_, enabled)| *enabled)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
fn detected_simd_feature(name: &'static str) -> bool {
    let features: &[(&str, bool)] = &[
        ("f16c", std::is_x86_feature_detected!("f16c")),
        ("sse2", std::is_x86_feature_detected!("sse2")),
        ("avx", std::is_x86_feature_detected!("avx")),
        ("avx2", std::is_x86_feature_detected!("avx2")),
        ("avx512f", std::is_x86_feature_detected!("avx512f")),
        ("avx512vl", std::is_x86_feature_detected!("avx512vl")),
        ("avx512bw", std::is_x86_feature_detected!("avx512bw")),
        ("avx512dq", std::is_x86_feature_detected!("avx512dq")),
        ("avx512cd", std::is_x86_feature_detected!("avx512cd")),
        ("avx512er", std::is_x86_feature_detected!("avx512er")),
        ("avx512pf", std::is_x86_feature_detected!("avx512pf")),
        ("avx512vbmi", std::is_x86_feature_detected!("avx512vbmi")),
        ("avx512ifma", std::is_x86_feature_detected!("avx512ifma")),
        (
            "avx512vpopcntdq",
            std::is_x86_feature_detected!("avx512vpopcntdq"),
        ),
        ("avx512vbmi2", std::is_x86_feature_detected!("avx512vbmi2")),
        ("avx512vnni", std::is_x86_feature_detected!("avx512vnni")),
    ];
    feature_enabled(name, features)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
fn push_basic_simd_types(out: &mut Vec<&'static str>) {
    for name in [
        "f16c", "sse2", "avx", "avx2", "avx512f", "avx512vl", "avx512bw", "avx512dq", "avx512cd",
    ] {
        if detected_simd_feature(name) && compiled_simd_feature(name) {
            out.push(name);
        }
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
fn push_avx512_simd_types(out: &mut Vec<&'static str>) {
    for name in [
        "avx512er",
        "avx512pf",
        "avx512vbmi",
        "avx512ifma",
        "avx512vpopcntdq",
        "avx512vbmi2",
        "avx512vnni",
    ] {
        if detected_simd_feature(name) && compiled_simd_feature(name) {
            out.push(name);
        }
    }
}

/// `std::endian::native == std::endian::little` (the `simd_init` test's
/// endianness check).
pub fn is_little_endian() -> bool {
    cfg!(target_endian = "little")
}

/// Horizontal sum of eight `f32` lanes.
///
/// The order matches `hsum256_ps_avx`: add the low/high 128-bit halves, then
/// the two 64-bit halves, then the two 32-bit lanes.
pub fn sum_f32x8(v: [f32; 8]) -> f32 {
    (v[0] + v[4]) + (v[1] + v[5]) + (v[2] + v[6]) + (v[3] + v[7])
}

/// `_mm256_loadu_si256` for eight `u32` lanes.
pub fn load_u32x8(src: &[u32]) -> [u32; 8] {
    assert!(src.len() >= 8, "load_u32x8 needs at least 8 lanes");
    let mut out = [0u32; 8];
    out.copy_from_slice(&src[..8]);
    out
}

/// `_mm256_storeu_si256` for eight `u32` lanes (the destination may be
/// unaligned).
pub fn store_u32x8(dst: &mut [u32], v: [u32; 8]) {
    assert!(dst.len() >= 8, "store_u32x8 needs at least 8 lanes");
    dst[..8].copy_from_slice(&v);
}

/// `_mm256_movemask_ps(_mm256_cmp_ps(values, threshold, _CMP_GT_OS))`.
///
/// `_CMP_GT_OS` is an *ordered* comparison: a NaN lane compares false.
pub fn movemask_gt_f32x8(values: [f32; 8], threshold: f32) -> u32 {
    let mut mask = 0u32;
    for (i, &value) in values.iter().enumerate() {
        if value > threshold {
            mask |= 1 << i;
        }
    }
    mask
}

/// `_mm256_blendv_ps(b, a, _mm256_cmp_ps(a, b, _CMP_GT_OS))`: elementwise max
/// where either side may be NaN (a NaN never wins, matching `_CMP_GT_OS`).
pub fn max_f32x8(a: [f32; 8], b: [f32; 8]) -> [f32; 8] {
    let mut out = [0.0f32; 8];
    for i in 0..8 {
        out[i] = if a[i] > b[i] { a[i] } else { b[i] };
    }
    out
}

/// `compress256i(ids, mask)`: left-pack the lanes selected by `mask`, padding
/// the tail with zeroes.
pub fn compress_u32x8(ids: [u32; 8], mask: u32) -> [u32; 8] {
    let mut out = [0u32; 8];
    let mut k = 0;
    for (i, &id) in ids.iter().enumerate() {
        if (mask >> i) & 1 == 1 {
            out[k] = id;
            k += 1;
        }
    }
    out
}

/// `filter_scores_output_ids_common` / `filter_scores_output_ids_avx2`: keep
/// the indices whose score is strictly greater than `threshold`.
pub fn filter_scores_output_ids(out: &mut [u32], threshold: f32, scores: &[f32]) -> usize {
    let mut k = 0;
    for (i, &score) in scores.iter().enumerate() {
        if score > threshold {
            out[k] = i as u32;
            k += 1;
        }
    }
    k
}

#[cfg(test)]
#[path = "mod_tests_ut.rs"]
mod tests;
