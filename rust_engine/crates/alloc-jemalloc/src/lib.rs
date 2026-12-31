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

//! Global jemalloc allocator with always-on statistics and optional heap profiling.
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
//! mkdir -p ../.scratch
//! _RJEM_MALLOC_CONF="prof:true,prof_active:true,lg_prof_sample:19,prof_prefix:../.scratch/heap" \
//!   target/release/infinity -f conf/infinity_conf.toml
//!
//! # Send SIGUSR2 for a snapshot without stopping the server. One file per
//! # signal, named `<prof_prefix>.<pid>.<seq>.m<n>.heap`: `<seq>` counts every
//! # dump (the final one included), `m<n>` counts **manual** dumps only, and
//! # `prof.dump` always takes the manual path - so the first two are
//! # `.0.m0.heap` and `.1.m1.heap`. The earlier file is the base for the diff
//! # below.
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
//! jeprof --show_bytes --tree <binary> ../.scratch/heap.<pid>.0.m0.heap
//! # What grew between two snapshots - the question a leak actually asks:
//! jeprof --show_bytes --base=../.scratch/heap.<pid>.0.m0.heap <binary> ../.scratch/heap.<pid>.1.m1.heap
//! ```

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Purge free pages across all jemalloc arenas.
///
/// jemalloc 5 uses arena index 4096 (`MALLCTL_ARENAS_ALL`) for all arenas.
pub fn trim_allocator() {
    mallctl_command(c"arena.4096.purge");
}

#[allow(unsafe_code)]
fn mallctl_command(name: &std::ffi::CStr) {
    // SAFETY: the command name is NUL-terminated and valid for the call.
    // Both purge and prof.dump accept null input and output pointers.
    unsafe {
        tikv_jemalloc_sys::mallctl(
            name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        );
    }
}

/// Heap counters in bytes, refreshed together at the current jemalloc epoch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocatorStats {
    /// Bytes handed out to live objects.
    pub allocated: u64,
    /// Bytes the allocator holds resident.
    pub resident: u64,
    /// Virtual address space retained for reuse.
    pub retained: u64,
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
/// Resident bytes also include allocator metadata and unused pages.
/// A failed read leaves its field at zero rather than guessing.
pub fn allocator_stats() -> AllocatorStats {
    use tikv_jemalloc_ctl::stats;

    // Refresh jemalloc's cache; without it the reads below return a stale
    // snapshot. Failure is not fatal - the reads then answer with whatever was
    // last computed, which is still better than no figure at all.
    let _ = tikv_jemalloc_ctl::epoch::mib().and_then(|epoch| epoch.advance());

    AllocatorStats {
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

/// SIGUSR2 takes a snapshot, **without dumping from the handler**.
///
/// `prof.dump` is not async-signal-safe: it takes jemalloc's per-thread data
/// lock, and SIGUSR2 can interrupt a sampled allocation while that same thread
/// holds it. The interrupted allocation cannot finish until the handler
/// returns, so the dump waits on a lock its own thread owns - a deadlock that
/// hangs the profiling server and loses the snapshot.
///
/// The handler therefore writes **one byte** to a pipe (the only kind of work
/// POSIX allows there) and a dedicated thread does the dump.
#[cfg(all(unix, feature = "profiling"))]
mod dump_signal {
    use std::os::unix::io::RawFd;
    use std::sync::atomic::{AtomicI32, Ordering};

    /// Write end of the self-pipe, or `-1` before it is created.
    static PIPE_W: AtomicI32 = AtomicI32::new(-1);

    fn reader_loop(fd: RawFd) {
        loop {
            let mut byte = 0u8;
            // SAFETY: `fd` is the pipe's read end and stays open for the life of
            // the process; a 1-byte buffer is what the handler writes.
            let n = unsafe { libc::read(fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
            if n != 1 {
                // `EINTR` (another signal) or a closed pipe: either way there is
                // nothing to dump.
                continue;
            }
            super::mallctl_command(c"prof.dump");
        }
    }

    /// Starts the drain thread once, and returns the write end.
    ///
    /// `-1` means the pipeline could not be built. A failed attempt is **not**
    /// cached: `OnceLock` would record it and the process could never ask for a
    /// snapshot again, so a transient failure (a thread limit reached during
    /// start-up) would disable snapshots for the life of the process. The
    /// success flag is what makes the retry safe - a second caller that wins
    /// the race must not create a second pipe and a second thread.
    fn write_end() -> RawFd {
        static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        static ATTEMPT: std::sync::Mutex<()> = std::sync::Mutex::new(());
        if STARTED.load(Ordering::Acquire) {
            return PIPE_W.load(Ordering::Acquire);
        }
        // One attempt at a time. `Mutex` poisoning is irrelevant here: the
        // guarded code touches no shared state that a panic could corrupt.
        let _turn = ATTEMPT.lock().unwrap_or_else(|e| e.into_inner());
        if STARTED.load(Ordering::Acquire) {
            return PIPE_W.load(Ordering::Acquire);
        }
        let mut fds = [0 as RawFd; 2];
        // SAFETY: `fds` is a two-element array, which is what `pipe` fills.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return -1;
        }
        let (read_fd, write_fd) = (fds[0], fds[1]);
        // A `pipe()` is **blocking**, and a signal handler that blocks in
        // `write` is a deadlock: the drain thread may be inside a dump when
        // SIGUSR2 interrupts it, so it cannot consume the byte that would let
        // the handler return. A full pipe is not an error here - the request
        // coalesces - so `EAGAIN` is discarded like any other.
        // SAFETY: `write_fd` is a live descriptor we own and are not closing;
        // `F_SETFL` with `O_NONBLOCK` is the documented use.
        let flags = unsafe { libc::fcntl(write_fd, libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            // Without the flag the handler could block, so do not publish a
            // pipe we cannot use safely.
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
            return -1;
        }
        let started = std::thread::Builder::new()
            .name("jemalloc-prof-dump".into())
            .spawn(move || reader_loop(read_fd));
        if started.is_err() {
            // No reader: publishing the write end would leave the handler
            // filling a pipe nobody drains. Close both ends, leave `PIPE_W` at
            // `-1` (so `install` does not install a handler), and leave
            // `STARTED` false so a later attempt can retry.
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
            return -1;
        }
        // Only now is the pipeline usable: the thread exists, and the handler
        // must not see a write end before that.
        PIPE_W.store(write_fd, Ordering::Release);
        STARTED.store(true, Ordering::Release);
        write_fd
    }

    /// The signal handler: one non-blocking `write`, nothing else.
    pub(super) extern "C" fn on_usr2(_: i32) {
        let fd = PIPE_W.load(Ordering::Acquire);
        if fd < 0 {
            return;
        }
        let byte = 1u8;
        // SAFETY: `fd` is the pipe's write end, created `O_NONBLOCK` above. A
        // 1-byte write to a pipe is atomic, and `EAGAIN` (the pipe is full) is
        // not an error: the earlier request is the one that will be served, so
        // the signals coalesce - which is exactly what a burst of them wants.
        // An error is deliberately discarded; the handler cannot report it.
        unsafe {
            libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }

    /// Installs the handler, if the pipeline could be built.
    ///
    /// No reader means no useful handler: installing one would replace the
    /// default disposition (terminate) with a no-op, so SIGUSR2 would silently
    /// do nothing instead of the operator seeing that snapshots are off.
    pub(super) fn install() {
        if write_end() < 0 {
            return;
        }
        // SAFETY: `on_usr2` only touches the pipe; installing it replaces the
        // default disposition (terminate), and nothing else in the engine
        // handles SIGUSR2.
        unsafe {
            libc::signal(libc::SIGUSR2, on_usr2 as *const () as libc::sighandler_t);
        }
    }
}

/// Enable SIGUSR2 heap snapshots for the profiling CLI.
#[cfg(all(unix, feature = "profiling"))]
pub fn install_dump_signal() {
    dump_signal::install();
}
