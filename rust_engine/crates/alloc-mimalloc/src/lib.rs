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

//! The process allocator: mimalloc, the one every shipped binary uses.
//!
//! # Why this is its own crate
//!
//! `#[global_allocator]` may be declared only once per program, and every target
//! needs one - `infinity`, the `src/bin/` helpers, the examples, every crate's
//! unit-test binary. The declaration therefore belongs in a crate that all of
//! them link, which used to be `common`.
//!
//! It moved out because the allocator has to be **swappable per build** and a
//! cargo feature cannot express that: `default = ["mimalloc"]` on `common` would
//! be re-enabled by every one of the eleven crates that depend on it, and
//! `--no-default-features` on the top-level binary does not reach a dependency's
//! defaults. Two crates with the same declaration avoid the question entirely -
//! a build links exactly one of them, and that is what decides the allocator.
//!
//! # Why mimalloc by default
//!
//! The C++ engine links jemalloc for the same reason (`ENABLE_JEMALLOC`): the
//! insert and checkpoint paths allocate heavily from several threads at once, and
//! glibc's arena locks serialise them. This port uses mimalloc, whose Rust
//! binding builds on every target the workspace ships.
//!
//! [`alloc-jemalloc`] exists for profiling: it is the same role, built with
//! jemalloc's profiler on, so a run can take a heap profile and break live memory
//! down by allocation path. mimalloc cannot do that - v3 keeps size-class counts
//! under `MI_STAT`, which a release build compiles out, and it has no call-path
//! aggregation at all.
//!
//! [`alloc-jemalloc`]: ../alloc_jemalloc/index.html
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// mimalloc's "purge the free pages", registered with `storage` so the reclaim
/// path calls the allocator it actually links.
///
/// `mi_collect(true)` walks the arenas and returns every free page; the same
/// call `free` defers. mimalloc's own purge timer only covers *segments*, not
/// the freed arenas a checkpoint or a memory-index dump leaves behind, so the
/// engine has to ask.
#[allow(unsafe_code)]
fn trim() {
    unsafe extern "C" {
        fn mi_collect(force: bool);
    }
    // SAFETY: `mi_collect` only returns pages mimalloc already owns and has
    // marked free; it cannot touch a live allocation.
    unsafe {
        mi_collect(true);
    }
}

/// Links nothing by itself; the reference from `lib.rs` is what keeps it in.
/// mimalloc cannot answer these, and this says so instead of guessing.
///
/// Its statistics live behind `MI_STAT`, which `types.h` defines as 0 whenever
/// `MI_DEBUG == 0` - and a release build sets `MI_DEBUG=0` (`libmimalloc-sys`'s
/// `build.rs`). So `mi_stats_get` returns a zeroed struct, and there is no
/// `stats.retained` equivalent even if it did: mimalloc keeps free pages in its
/// arenas and purges them on a timer, without a counter for "kept, not given
/// back".
///
/// A zero `AllocatorStats` is the honest answer: a reader can tell "the
/// allocator reports nothing" from a figure, and the reclaim log says which
/// allocator is linked. This is also why a profiling build links
/// `alloc-jemalloc` - not only for the heap profile, but because it can answer
/// this question at all.
fn stats() -> storage::AllocatorStats {
    storage::AllocatorStats::default()
}

#[used]
static TRIM: fn() = trim;
#[used]
static STATS: fn() -> storage::AllocatorStats = stats;

// Registered at load, before any engine call can ask.
#[ctor::ctor]
fn register() {
    storage::set_allocator_trim(TRIM);
    storage::set_allocator_stats(STATS);
}
