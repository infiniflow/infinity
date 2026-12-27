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

//! CRC-32/ISO-HDLC (the `crc32fast` API, without SIMD).
//!
//! This crate stands in for `crc32fast` through `[patch.crates-io]`. The real
//! one compiles an AVX-512 path behind `#[target_feature(enable = "avx512f")]`,
//! which lands in the binary whatever `target-cpu` says: measured, 52 `zmm`
//! instructions when building for `x86-64-v3` and 26 for `x86-64-v2`. Some CI
//! runners advertise `avx512f` in CPUID and reject the instructions, so the
//! engine died with SIGILL before it could log a line.
//!
//! It reaches us through `parquet -> flate2` (Parquet import) as well as
//! directly, so the patch is the only way to keep AVX2 in the rest of the build
//! without carrying that path. Only the surface those two use is provided:
//! `hash` and `Hasher` (`new`, `update`, `finalize`, `reset`, `combine`), plus
//! the trait impls `flate2` needs (`Clone`, `Default`).
//!
//! The algorithm is slicing-by-8, shared with `storage` through `common`.

/// Incremental CRC-32/ISO-HDLC, the same interface `crc32fast::Hasher` has.
pub use common::crc32::Hasher;

/// CRC-32/ISO-HDLC over `bytes`.
#[inline]
pub fn hash(bytes: &[u8]) -> u32 {
    common::crc32::crc32_ieee(bytes)
}

#[cfg(test)]
#[path = "lib_tests_ut.rs"]
mod tests;
