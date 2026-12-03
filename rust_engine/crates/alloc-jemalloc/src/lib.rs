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

//! The process allocator, for **profiling builds only**: jemalloc with its
//! sampling profiler enabled.
//!
//! Link this crate instead of [`alloc-mimalloc`] when the question is "who is
//! holding this memory", not "how fast is it". Nothing else changes: the engine
//! allocates through the global allocator either way, so a profiling build runs
//! the same code with the same behaviour, only with an allocator that can
//! account for it.
//!
//! # Taking a profile
//!
//! ```bash
//! scripts/build-jemalloc-prof.sh --release
//!
//! # The variable is `_RJEM_MALLOC_CONF`, not `MALLOC_CONF`: `tikv-jemalloc-sys`
//! # builds jemalloc with `--with-jemalloc-prefix=_rjem_`, and a prefixed build
//! # reads `_RJEM_` + the usual name. Measured - `MALLOC_CONF` is silently
//! # ignored, and `opt.prof` stays 0.
//! _RJEM_MALLOC_CONF="prof:true,prof_active:true,lg_prof_sample:19,prof_prefix:/tmp/heap" \
//!   target/release/infinity -f conf/infinity_conf.toml
//!
//! # Send SIGUSR2 for a snapshot without stopping the server. One file per
//! # signal, named `<prof_prefix>.<pid>.<n>.heap`; the earlier file is the base
//! # for the diff below.
//! kill -USR2 <pid>
//! ```
//!
//! `lg_prof_sample:19` samples one allocation in 2^19 bytes (512 KiB), which is
//! the usual trade for a server: low overhead, and every allocation large enough
//! to matter is seen. `prof_active` is explicit because the profiler counts
//! nothing until it is on.
//!
//! Read a profile with `jeprof`:
//!
//! ```bash
//! jeprof --show_bytes --tree <binary> /tmp/heap.<pid>.0.heap
//! # What grew between two snapshots - the question a leak actually asks:
//! jeprof --show_bytes --base=/tmp/heap.<pid>.0.heap <binary> /tmp/heap.<pid>.1.heap
//! ```
//!
//! # Why not mimalloc
//!
//! mimalloc v3 has no call-path aggregation. Its statistics (`MI_STAT`) are
//! per-size-class counters, they are compiled out of a release build
//! (`MI_DEBUG=0` implies `MI_STAT=0`), and there is no equivalent of jemalloc's
//! sampled-stack profile. So the question "which code path allocated the 700 MiB"
//! cannot be asked of it.
//!
//! [`alloc-mimalloc`]: ../alloc_mimalloc/index.html
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// jemalloc's "purge the retained free pages", registered with `storage`.
///
/// `arena.<i>.purge` is jemalloc's equivalent of mimalloc's `mi_collect`:
/// `MALLCTL_ARENAS_ALL` (a sentinel meaning every arena) with a null pointer
/// argument purges all free pages. jemalloc's own decay timer runs on a delay,
/// and the engine's reclaim pass cannot wait for it.
///
/// # Safety of the `mallctl` call
///
/// `mallctl` takes the name, a pointer to the old value and its length, a new
/// value and its length. This call passes `nullptr` for all four, which is the
/// documented "no value wanted, no value set" form for a command-style name.
/// `purge` is such a name: it reads no argument and returns none.
#[allow(unsafe_code)]
fn trim() {
    const MALLCTL_ARENAS_ALL: u32 = 4096;
    let name = format!("arena.{MALLCTL_ARENAS_ALL}.purge\0");
    // SAFETY: the name is NUL-terminated and lives for the call; every value
    // pointer is null, which `purge` accepts.
    unsafe {
        tikv_jemalloc_sys::mallctl(
            name.as_ptr() as *const _,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        );
    }
}

/// Writes one heap profile to `prof_prefix`'s file, on demand.
///
/// jemalloc dumps at exit only when asked to (`prof_final`), and a server that
/// is killed for a snapshot never reaches that. A signal is the one trigger that
/// works while it runs: the process keeps serving, and the profile describes the
/// heap at that moment.
#[allow(unsafe_code)]
fn dump_profile() {
    let name = b"prof.dump\0";
    // SAFETY: `prof.dump` takes no value; the name is a static NUL-terminated
    // literal.
    unsafe {
        tikv_jemalloc_sys::mallctl(
            name.as_ptr() as *const _,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        );
    }
}

/// jemalloc's own accounting.
///
/// `stats::*::read()` returns whatever jemalloc last **cached**, and it caches on
/// its own schedule - so a reader that skips `epoch::advance()` sees a snapshot
/// that may be minutes old. Measured here: without the advance, `allocated` sat
/// at 1.01 MiB across 300 MiB of RSS movement. databend reads these the same way
/// (`src/query/storages/system/src/malloc_stats_totals_table.rs`: `epoch::mib()?
/// .advance()?` before the reads).
///
/// The three figures:
///
/// * `allocated` - bytes handed out to live objects.
/// * `resident` - pages jemalloc holds in RAM.
/// * `retained` - bytes of **virtual address space** jemalloc kept mapped
///   instead of returning to the OS. Not a resident figure: it is normally
///   several times the RSS, and it says how much jemalloc has reserved rather
///   than how much the process pays for.
///
/// `resident - allocated` is the one gap the reclaim pass could not see any
/// other way - memory the engine freed and the allocator still holds in RAM. It
/// is reported as `allocator_unreturned` in the plan.
///
/// A failed read leaves its field at zero rather than guessing.
fn stats() -> storage::AllocatorStats {
    use tikv_jemalloc_ctl::stats;

    // Refresh jemalloc's cache; without it the reads below return a stale
    // snapshot. Failure is not fatal - the reads then answer with whatever was
    // last computed, which is still better than no figure at all.
    let _ = tikv_jemalloc_ctl::epoch::mib().and_then(|epoch| epoch.advance());

    storage::AllocatorStats {
        allocated: stats::allocated::mib()
            .and_then(|mib| mib.read())
            .map(|value| value as u64)
            .unwrap_or(0),
        resident: stats::resident::mib()
            .and_then(|mib| mib.read())
            .map(|value| value as u64)
            .unwrap_or(0),
        retained: stats::retained::mib()
            .and_then(|mib| mib.read())
            .map(|value| value as u64)
            .unwrap_or(0),
    }
}

#[used]
static TRIM: fn() = trim;
#[used]
static STATS: fn() -> storage::AllocatorStats = stats;

#[ctor::ctor]
fn register() {
    storage::set_allocator_trim(TRIM);
    storage::set_allocator_stats(STATS);
}

/// SIGUSR2 takes a snapshot.
///
/// Installed only in this crate, so the shipped build's signal set is unchanged.
/// The handler does the minimum a signal handler may do safely - a `mallctl`
/// call that takes no lock the engine holds - and jemalloc writes the file
/// itself.
#[ctor::ctor]
fn install_dump_signal() {
    #[cfg(unix)]
    {
        extern "C" fn on_usr2(_: i32) {
            dump_profile();
        }
        // SAFETY: `signal` with a function pointer to a handler that only calls
        // into jemalloc. Installing it replaces the previous disposition, which
        // for SIGUSR2 is the default (terminate) - nothing else in the engine
        // handles this signal.
        unsafe {
            libc::signal(libc::SIGUSR2, on_usr2 as *const () as libc::sighandler_t);
        }
    }
}
