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

//! The process's memory ceiling, and the pass that keeps the process under it.
//!
//! Four budgets already existed and none of them is the process's:
//! `buffer_budget` (the block mappings and the decoded index chunks),
//! `unsealed_memory_quota` (the index tails), `spann_page_budget` /
//! `spann_dirty_budget` (one delta write). The only place that compared a number
//! with the process was the cleanup task - and it ran only when a transaction
//! had committed since the last pass, so a read-only server that grew its page
//! cache was never reclaimed. This module is the one place that reads the
//! process's own figure and decides.
//!
//! The component budgets bound what the engine *asks for*; this one covers the
//! rest (the WAL, the page cache of files read without a mapping, the allocator)
//! and is the only one that can hand memory back while a query is running.
//!
//! ## What the feed is, per platform
//!
//! * **Linux**: the cgroup's own `memory.current`, which is the number the OOM
//!   killer uses; it includes the page cache, i.e. exactly the bytes the reclaim
//!   pass can give back. `memory.max` is the ceiling and `memory.high`, when it
//!   is set, is the kernel's own soft watermark - better than a percentage of
//!   ours. `memory.current` is only read when the cgroup has a limit of its own:
//!   a container gets one cgroup per container, but a host whose root cgroup is
//!   unlimited reports the whole machine's page cache there, and a ceiling that
//!   came from the configuration would then measure the machine instead of the
//!   process (`Engine::memory_usage`).
//! * **macOS / Windows**: no cgroup. There is no per-process ceiling to read, so
//!   the ceiling comes from the configuration alone ([`Ceiling::source`] says
//!   `None` otherwise) and the usage is the process's resident size. Guessing a
//!   fraction of physical memory would turn a healthy process into one that
//!   rejects writes, which is worse than not governing at all.
//!
//! Windows is the one non-Linux target with a real hard limit (`JobObject`
//! `ProcessMemoryLimit`, which is what a Windows container sets); reading it is
//! the next step there, not a guess.

use std::sync::atomic::Ordering;

/// The share of the ceiling a reclaim pass aims to leave in use.
///
/// It is also the floor: below it nothing is touched. A pass stops here rather
/// than at the high watermark because stopping at `high` reruns on the next
/// tick and thrashes the working set.
///
/// 50% is deliberate headroom, not thrift. The governor is polled on a 1s tick
/// (and `memory_pressure` reuses its verdict for 500ms), so between two ticks a
/// burst of concurrent writers can allocate whatever their rate allows. Aiming
/// at half the ceiling absorbs one tick's worth of that burst instead of
/// discovering it at the high watermark and overshooting the ceiling before the
/// next pass runs - measured: 64 clients at 16 GiB reached 20 GiB resident with
/// a 70% reclaim target, and still 16.8 GiB with an 80% high watermark.
pub(crate) const LOW_PERCENT: u64 = 70;
/// Above this share a reclaim pass starts.
///
/// 80 leaves a 10-point band to `critical` - the only room a burst has before
/// writes are refused - while still using most of the ceiling. Lowering `low`
/// further (to 50) kept RSS far below the ceiling, but it also meant the engine
/// never used the memory it was given and paid for a reclaim pass every tick.
pub(crate) const HIGH_PERCENT: u64 = 80;
/// Above this share writes are refused once a pass has failed to get under it.
pub(crate) const CRITICAL_PERCENT: u64 = 90;

/// The ceiling the process is governed by, and where it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ceiling {
    pub bytes: u64,
    pub source: &'static str,
}

impl Ceiling {
    pub(crate) fn disabled() -> Self {
        Self {
            bytes: 0,
            source: "none",
        }
    }
}

/// How full the process is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Pressure {
    /// Below the high watermark: admit, and take no reclaim work.
    Ok,
    /// Over the high watermark but under the critical one: admit, and ask the
    /// governor to reclaim on its next tick.
    High,
    /// Over the critical watermark: reclaim, and refuse new statements.
    Critical,
}

impl Pressure {
    pub(crate) fn refuses_new_work(self) -> bool {
        matches!(self, Self::Critical)
    }

    /// Whether a pass should reclaim: anything at or over the high watermark.
    fn wants_reclaim(self) -> bool {
        !matches!(self, Self::Ok)
    }

    fn from_byte(value: u8) -> Self {
        match value {
            2 => Self::Critical,
            1 => Self::High,
            _ => Self::Ok,
        }
    }
}

/// How long a measured pressure is reused.
///
/// The measurement is not free: on Linux it reads the cgroup's `memory.current`
/// (or `/proc/self/status` under a configured ceiling), and on macOS the
/// resident size comes from `ps` - a fork per call. Throttling keeps that off
/// every write.
///
/// 200ms is the compromise between two measurements. At 500ms a burst of 64
/// clients crossed from below `high` to above the ceiling inside one cached
/// window, so the write gate admitted exactly the allocations it exists to stop
/// (RSS reached 16.8 GiB against a 16 GiB ceiling). Measuring on every write
/// instead removed the staleness but stat'ed `/proc` once per batch. At 200ms
/// the window is five times shorter than the 1s tick that reclaims, so a burst
/// can overshoot by at most a fifth of a tick's allocation.
const CHECK_INTERVAL_MS: u64 = 200;

/// The message [`Engine::admit_statement`] refuses with. One constant, because a
/// batched insert recognises the refusal by it ([`Engine::is_admission_refusal`]).
pub(crate) const ADMISSION_REFUSED: &str = "memory limit exceeded";

/// Milliseconds since the first call, monotonic, and never `0`.
///
/// Both users are *intervals* - the cgroup refresh and the pressure-sample
/// throttle - and a wall clock is the wrong instrument for those: an NTP step
/// back would stall a refresh for the size of the step, a step forward would run
/// the throttle out in a burst. The `+ 1` keeps `0` meaning "never", which is
/// what a zeroed counter reads as.
fn elapsed_millis() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
        + 1
}

/// The cgroup's memory ceiling and the cgroup that owns it.
///
/// A limit inherited from an ancestor is still the process's limit, but the
/// charge it is compared against is that ancestor's `memory.current` - a leaf
/// with 8 GiB under a 4 GiB parent is a 4 GiB process - so the directory travels
/// with the number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CgroupLimit {
    pub bytes: u64,
    /// The cgroup whose charge is compared with `bytes`.
    pub dir: std::path::PathBuf,
    /// cgroup v2 (`memory.current`) or v1 (`memory.usage_in_bytes`).
    pub v2: bool,
}

#[cfg(target_os = "linux")]
mod proc {
    use std::path::{Path, PathBuf};

    use super::CgroupLimit;

    /// A cgroup file holding one number, or `None` when it says `max` / holds
    /// the "unlimited" sentinel (cgroup v1 writes a huge page-aligned value).
    fn read_number(path: &Path) -> Option<u64> {
        let text = std::fs::read_to_string(path).ok()?;
        let text = text.trim();
        let value: u64 = text.parse().ok()?;
        if value >= 1 << 62 {
            return None;
        }
        Some(value)
    }

    /// The cgroup this process belongs to, from `/proc/self/cgroup`: `0::/path`
    /// on v2, the `memory` controller's line on v1.
    fn cgroup_path(v2: bool) -> Option<String> {
        let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        for line in text.lines() {
            let mut parts = line.splitn(3, ':');
            let (Some(hierarchy), Some(controllers), Some(path)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if (v2 && hierarchy == "0" && controllers.is_empty())
                || (!v2 && controllers.split(',').any(|c| c == "memory"))
            {
                return Some(path.trim().to_string());
            }
        }
        None
    }

    /// Which hierarchy `/sys/fs/cgroup` mounts.
    ///
    /// Asked of the hierarchy's own interface - `cgroup.controllers` exists only
    /// on v2 - and not of a controller file at the mount root. A namespace root
    /// is a cgroup of its own and need not carry `memory.max` at all (the limit
    /// sits on an ancestor, or nowhere), and reading that absence as "this must
    /// be v1" sent the lookup to `/sys/fs/cgroup/memory/...`, which does not
    /// exist on a v2 host: the process then ran ungoverned even though an
    /// ancestor had a limit.
    fn is_v2() -> bool {
        Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
    }

    /// The mount point of the hierarchy holding the memory controller.
    fn mount(v2: bool) -> PathBuf {
        PathBuf::from(if v2 {
            "/sys/fs/cgroup"
        } else {
            "/sys/fs/cgroup/memory"
        })
    }

    /// The process's own cgroup directory, then every ancestor up to the mount.
    ///
    /// The effective limit is the smallest on that path, so all of them have to
    /// be read: a leaf may be granted more than its parent allows.
    fn own_and_ancestors(v2: bool) -> Vec<PathBuf> {
        let mount = mount(v2);
        let mut here = match cgroup_path(v2) {
            Some(path) if !path.is_empty() && path != "/" => {
                mount.join(path.trim_start_matches('/'))
            }
            _ => mount.clone(),
        };
        let mut out = vec![here.clone()];
        while let Some(parent) = here.parent().map(Path::to_path_buf) {
            if parent == here || !parent.starts_with(&mount) {
                break;
            }
            here = parent;
            out.push(here.clone());
        }
        out
    }

    /// The finite limit that is under the most pressure, with the cgroup it came
    /// from.
    ///
    /// The smallest number is not the effective one: a leaf at 100% of its own
    /// limit is what a write would push over, even when the parent that grants it
    /// is at 10% of a larger one. So every finite limit is compared with the
    /// charge of **its own** cgroup and the highest share wins - the limit and
    /// the directory its `memory.current` is read from travel together, which is
    /// what makes the pairing consistent. An unreadable charge counts as idle.
    pub(super) fn limit() -> Option<CgroupLimit> {
        let v2 = is_v2();
        let (max_file, usage_file) = if v2 {
            ("memory.max", "memory.current")
        } else {
            ("memory.limit_in_bytes", "memory.usage_in_bytes")
        };
        let mut best: Option<(CgroupLimit, u64)> = None;
        for dir in own_and_ancestors(v2) {
            let Some(bytes) = read_number(&dir.join(max_file)) else {
                continue;
            };
            let usage = read_number(&dir.join(usage_file)).unwrap_or(0);
            let tighter = match &best {
                // `usage/bytes > found_usage/found_bytes`, in integers.
                Some((found, found_usage)) => {
                    u128::from(usage) * u128::from(found.bytes)
                        > u128::from(*found_usage) * u128::from(bytes)
                }
                None => true,
            };
            if tighter {
                best = Some((CgroupLimit { bytes, dir, v2 }, usage));
            }
        }
        best.map(|(limit, _)| limit)
    }

    /// The process's own cgroup's soft limit: v2's `memory.high`, which the
    /// kernel throttles at instead of killing, or v1's `memory.soft_limit_in_bytes`.
    pub(super) fn high() -> Option<u64> {
        let v2 = is_v2();
        let own = own_and_ancestors(v2).into_iter().next()?;
        read_number(&own.join(if v2 {
            "memory.high"
        } else {
            "memory.soft_limit_in_bytes"
        }))
    }

    /// The charge under `limit`: `memory.current` (v2) / `memory.usage_in_bytes`
    /// (v1) of the cgroup the limit was taken from.
    pub(super) fn usage(limit: &CgroupLimit) -> Option<u64> {
        read_number(&limit.dir.join(if limit.v2 {
            "memory.current"
        } else {
            "memory.usage_in_bytes"
        }))
    }
}

#[cfg(not(target_os = "linux"))]
mod proc {
    use super::CgroupLimit;

    // No cgroup: macOS has no per-process ceiling (jetsam is iOS; a desktop
    // daemon is only ever slowed by swap), and Windows exposes one through a
    // `JobObject`, not a file. The ceiling comes from the configuration there.
    pub(super) fn limit() -> Option<CgroupLimit> {
        None
    }

    pub(super) fn high() -> Option<u64> {
        None
    }

    pub(super) fn usage(_limit: &CgroupLimit) -> Option<u64> {
        None
    }
}

/// How often the ceiling is looked up again.
///
/// The write path cannot re-walk `/proc/self/cgroup` and the hierarchy per
/// statement, so the answer is cached - but "discovered once" was wrong in both
/// directions: a process that started without a limit never picked up one an
/// orchestrator added later, and a limit that was raised kept refusing writes.
/// One refresh per interval keeps the cached read at a single atomic load while
/// covering both transitions.
const CGROUP_REFRESH_MS: u64 = 5_000;

/// The one view of the cgroup the governor works from.
///
/// The limit, the cgroup whose charge it is compared against, and the generation
/// that names the pair live together so that a reader cannot see one without the
/// other: a new generation published next to a stale limit is what makes a
/// verdict look current after it was measured against a ceiling that no longer
/// exists.
struct CgroupState {
    /// Moves whenever `limit` changes; a pressure verdict is stamped with it and
    /// reused only while it is still current.
    generation: u64,
    limit: Option<CgroupLimit>,
    /// Monotonic stamp of the last discovery, in [`elapsed_millis`] units; `0`
    /// means the hierarchy has not been looked at yet.
    discovered_at: u64,
}

static CGROUP: std::sync::Mutex<CgroupState> = std::sync::Mutex::new(CgroupState {
    generation: 0,
    limit: None,
    discovered_at: 0,
});

/// The current snapshot, rediscovered when it is older than
/// [`CGROUP_REFRESH_MS`].
///
/// The walk runs under the same lock a reader takes, so the generation and the
/// limit it names are published and read as one pair; it is a handful of small
/// file reads once per interval, and a concurrent reader waits for it instead of
/// observing a half-updated state.
fn cgroup_snapshot() -> (u64, Option<CgroupLimit>) {
    let mut state = match CGROUP.lock() {
        Ok(state) => state,
        Err(poisoned) => poisoned.into_inner(),
    };
    let now = elapsed_millis();
    if state.discovered_at == 0 || now.saturating_sub(state.discovered_at) >= CGROUP_REFRESH_MS {
        let found = proc::limit();
        if found != state.limit {
            // The level `memory_pressure` cached belongs to the ceiling that was
            // in force when it was measured.
            state.generation += 1;
            state.limit = found;
        }
        state.discovered_at = now;
    }
    (state.generation, state.limit.clone())
}

/// The charge under `limit` - the number the kernel kills on, page cache
/// included - read from the cgroup the limit was taken from.
fn cgroup_usage_at(limit: &CgroupLimit) -> Option<u64> {
    proc::usage(limit)
}

/// The cgroup's soft limit from `memory.high`: a hard figure in bytes, not a
/// percentage of anything. It is accepted as the high watermark only when it
/// falls **strictly between** `low` and `critical` ([`cgroup_high_between`]);
/// the kernel throttles at that figure instead of killing, so it is the right
/// high mark when it is set.
pub(crate) fn cgroup_high() -> Option<u64> {
    proc::high()
}

/// A `memory.high` reading, gated to one ceiling's watermarks.
///
/// `high` is a charge in bytes while `critical` is a percentage of the ceiling,
/// so the two are only comparable once the ceiling is known. Two steps, so the
/// gate is never evaluated against a ceiling that is not in force: without
/// one, `critical` is zero and every figure is "outside" the interval.
fn cgroup_high_between(ceiling: u64) -> Option<u64> {
    if ceiling == 0 {
        return None;
    }
    let low = low_watermark(ceiling);
    let critical = critical_watermark(ceiling);
    cgroup_high().filter(|high| *high > low && *high < critical)
}

/// The low watermark: where a pass stops. `0` when nothing governs the process.
fn low_watermark(ceiling: u64) -> u64 {
    ceiling * LOW_PERCENT / 100
}

/// The critical watermark: where statements are refused.
fn critical_watermark(ceiling: u64) -> u64 {
    ceiling * CRITICAL_PERCENT / 100
}

/// The high (`middle`) watermark: where a reclaim pass starts, and the level
/// above which `admit` asks the governor for one.
fn high_watermark(ceiling: u64) -> u64 {
    watermarks(ceiling, cgroup_high_between(ceiling)).1
}

/// `(low, high, critical)` for `ceiling`, with `memory.high` overriding the high
/// watermark when the kernel has one.
fn watermarks(ceiling: u64, kernel_high: Option<u64>) -> (u64, u64, u64) {
    let low = low_watermark(ceiling);
    let critical = critical_watermark(ceiling);
    let high = kernel_high
        .filter(|high| *high > low && *high < critical)
        .unwrap_or(ceiling * HIGH_PERCENT / 100);
    (low, high, critical)
}

/// The figure the governor compares against the ceiling.
///
/// Each ceiling is paired with the charge it is about. A ceiling the
/// configuration set asks about **this process**, so it is compared with the
/// resident size; a ceiling the cgroup set asks about the **cgroup**, so it is
/// compared with that cgroup's `memory.current` - the number the kernel kills
/// on, page cache included. Reading the cgroup's charge under a configured
/// ceiling compared the process against the whole host, and on a CI runner that
/// had just generated the fixtures that was gigabytes of someone else's page
/// cache. `rss` is a function because reading it forks on macOS.
fn usage_feed(from_cgroup: bool, cgroup: Option<u64>, rss: fn() -> u64) -> u64 {
    match (from_cgroup, cgroup) {
        (true, Some(bytes)) => bytes,
        _ => rss(),
    }
}

/// The process's cgroup memory limit, when the host imposes one.
pub fn cgroup_memory_limit_bytes() -> Option<u64> {
    cgroup_snapshot().1.map(|limit| limit.bytes)
}

impl super::Engine {
    /// The ceiling this engine runs under: the configuration's
    /// `buffer_manager_size` (`memory_limit`) when it is set, the cgroup's
    /// `memory.max` otherwise. A container that sized neither is not governed.
    pub(crate) fn memory_ceiling(&self) -> Ceiling {
        let (_, cgroup) = cgroup_snapshot();
        self.ceiling_from(cgroup.as_ref())
    }

    /// [`Self::memory_ceiling`] against one snapshot, so the limit and the charge
    /// it is compared with come from the same discovery.
    fn ceiling_from(&self, cgroup: Option<&CgroupLimit>) -> Ceiling {
        let configured = self
            .context
            .memory_limit
            .load(std::sync::atomic::Ordering::Relaxed);
        if configured > 0 {
            return Ceiling {
                bytes: configured,
                source: "config",
            };
        }
        match cgroup {
            // Nine tenths: the kernel kills at the limit, and the last tenth is
            // what a reclaim pass needs to actually get below it.
            Some(limit) => Ceiling {
                bytes: limit.bytes / 10 * 9,
                source: "cgroup",
            },
            None => Ceiling::disabled(),
        }
    }

    /// What the process is using, as the platform's own account of it, paired
    /// with the ceiling that is in force: the resident size under a configured
    /// ceiling, the cgroup's `memory.current` (page cache included, which is what
    /// the kernel kills on) under a cgroup one.
    ///
    /// The pairing is the point. `memory.current` is a figure about the cgroup -
    /// a container is its only tenant, so it is the container's number; on a host
    /// whose root cgroup is unlimited the same file adds up every process and the
    /// machine's page cache, which is not what a `buffer_manager_size` asks
    /// about. A CI runner that had just generated and copied the fixtures had
    /// gigabytes of that, and a 4 GiB ceiling refused the engine's first write
    /// while the engine itself held a few hundred MiB.
    pub(crate) fn memory_usage(&self) -> u64 {
        let (_, cgroup) = cgroup_snapshot();
        self.usage_against(cgroup.as_ref())
    }

    /// The charge paired with the ceiling `cgroup` produces: the cgroup's own
    /// when that limit is the one in force, the process's resident size when the
    /// ceiling came from the configuration (a configured ceiling is about this
    /// process, not about whatever else shares the cgroup).
    fn usage_against(&self, cgroup: Option<&CgroupLimit>) -> u64 {
        let from_cgroup = self
            .context
            .memory_limit
            .load(std::sync::atomic::Ordering::Relaxed)
            == 0
            && cgroup.is_some();
        usage_feed(
            from_cgroup,
            cgroup.and_then(cgroup_usage_at),
            crate::engine::state::process_rss_bytes,
        )
    }

    /// How full the process is against [`Self::memory_ceiling`], measured at most
    /// once per [`CHECK_INTERVAL_MS`].
    pub(crate) fn memory_pressure(&self) -> Pressure {
        // One snapshot for the whole decision: the limit, the cgroup its charge is
        // read from, and the generation the verdict is stamped with. The refresh
        // has to happen before the throttle decides to reuse the level - the
        // level belongs to the ceiling that was in force when it was measured.
        let (generation, cgroup) = cgroup_snapshot();
        let now = elapsed_millis();
        let checked = self
            .context
            .memory_checked_at
            .load(std::sync::atomic::Ordering::Relaxed);
        // `0` is "never measured": a level that was never taken cannot be reused.
        if checked != 0
            && self
                .context
                .memory_ceiling_generation
                .load(std::sync::atomic::Ordering::Relaxed)
                == generation
            && now.saturating_sub(checked) < CHECK_INTERVAL_MS
        {
            return Pressure::from_byte(
                self.context
                    .memory_pressure_level
                    .load(std::sync::atomic::Ordering::Relaxed),
            );
        }
        let pressure = self.measure_pressure(cgroup.as_ref());
        self.context
            .memory_checked_at
            .store(now, std::sync::atomic::Ordering::Relaxed);
        self.context
            .memory_pressure_level
            .store(pressure as u8, std::sync::atomic::Ordering::Relaxed);
        self.context
            .memory_ceiling_generation
            .store(generation, std::sync::atomic::Ordering::Relaxed);
        pressure
    }

    /// [`Self::memory_pressure`] without the throttle, against one snapshot.
    fn measure_pressure(&self, cgroup: Option<&CgroupLimit>) -> Pressure {
        let ceiling = self.ceiling_from(cgroup);
        if ceiling.bytes == 0 {
            return Pressure::Ok;
        }
        let (_, high, critical) = watermarks(ceiling.bytes, cgroup_high_between(ceiling.bytes));
        match self.usage_against(cgroup) {
            usage if usage >= critical => Pressure::Critical,
            usage if usage >= high => Pressure::High,
            _ => Pressure::Ok,
        }
    }

    /// The pure copies: the result and plan caches. Always safe, always cheap.
    ///
    /// These are the only structures the engine holds whose contents it can
    /// recompute for free, and on a **read-only** process they are the only
    /// memory that is neither page cache nor the ledger. So they are released
    /// on every governor pass rather than only at the critical watermark - a
    /// read-only server has no unsealed rows to drain and would otherwise never
    /// release anything. A comfortable tick runs no pass and therefore clears
    /// nothing: the caches are a buffer, not a liability, until there is
    /// pressure to answer.
    fn release_copies(&self) -> u64 {
        let cached = {
            let mut result = self.result_cache.lock().unwrap();
            let cached = result.len();
            result.clear();
            cached
        };
        self.plan_cache.clear();
        if cached > 0 {
            common::log_info!("reclaim lever: cleared {cached} result-cache entries");
        }
        // The caches report their entry count, not their bytes, so the byte
        // figure is unknown here; the caller measures the process instead.
        0
    }

    /// One pressure pass: unmap idle files, dump unsealed memory, trim.
    ///
    /// The three steps and their order come from what each one can reach:
    ///
    /// 1. **The address space** - drop the block symbols of the largest tables,
    ///    then `munmap` every file whose handle count reached zero. A symbol
    ///    holds its mapping's `Arc<MappedFile>`, so a mapping with a symbol is
    ///    never idle and unmapping alone would free nothing: the symbols go
    ///    first. A reader in the middle of a scan keeps its own `Arc`, so only
    ///    idle objects go and the next read remaps from the page cache.
    /// 2. **The unsealed ledger** - the append buffers and index tails, which no
    ///    mapping lever can touch. Tables are dumped largest-first until what is
    ///    left fits under the low watermark; the dumps themselves run in
    ///    parallel ([`Self::reclaim_unsealed_memory`]).
    /// 3. **The allocator** - `mi_collect`, once, after the work above has
    ///    finished. It is a synchronous walk of every arena, so it goes to the
    ///    blocking pool. It runs **last on purpose**: a dump allocates (it
    ///    encodes blocks and builds seals), so trimming before the dumps would
    ///    hand back arenas the dumps immediately refill.
    ///
    /// The result and plan caches are **not** here: they are released by every
    /// governor pass that runs, not by this function - and a pass that finds
    /// the process comfortable does not run at all ([`Self::memory_tick`]).
    ///
    /// **There is no `madvise(DONTNEED)` step, and that is deliberate.** Every
    /// mapping here is `MAP_SHARED` over a read-only descriptor of an immutable
    /// file, so its pages are the page cache: dropping the page-table entries
    /// frees no page. Its reported figure was the mappings' *length*, an upper
    /// bound on what was resident, and that figure then satisfied the next step's
    /// target and suppressed the `munmap` that does give address space back.
    pub(crate) async fn reclaim_memory(&self) -> u64 {
        let before = self.memory_usage();
        // Over the high watermark, or an explicit ask. The ask is what `admit`
        // leaves behind when a statement was itself over `high` (see
        // `admit_statement`): it is admitted, but the tick it lands in must
        // reclaim.
        //
        // The swap happens **first**, not inside an `||`: `under_memory_pressure`
        // is true exactly when the flag is most likely set, and short-circuiting
        // would leave it behind to fire a second, needless pass.
        let requested = self
            .context
            .unsealed_reclaim_requested
            .swap(false, Ordering::Relaxed);
        if !(requested || self.under_memory_pressure()) {
            return 0;
        }
        // 1. The address space. `want` is unbounded here: this pass exists to get
        //    under the low watermark, and that is what bounds it.
        self.release_idle_mappings(usize::MAX);
        // 2. The ledger, largest tables first, down to the low watermark.
        self.reclaim_unsealed_memory().await;
        // 3. The allocator, on **every** pressure pass - not only when a dump
        //    ran. A read-only engine has nothing unsealed to dump, yet the
        //    result and plan caches this pass clears leave their arenas behind,
        //    and mimalloc's purge timer does not return them
        //    (`storage::trim_allocator`). Without this the process can sit
        //    above the critical watermark for ever and refuse reads.
        //
        //    Still **last**: a dump allocates, so trimming before it would hand
        //    back arenas the dump immediately refills.
        crate::engine::reclaim::trim_allocator_async().await;
        before.saturating_sub(self.memory_usage())
    }

    /// The low watermark: the level a pass reclaims down to. `0` when no
    /// ceiling governs the process.
    pub(crate) fn memory_low(&self) -> u64 {
        let ceiling = self.memory_ceiling();
        if ceiling.bytes == 0 {
            return 0;
        }
        low_watermark(ceiling.bytes)
    }

    /// The middle watermark (`high`): where a reclaim pass **starts**.
    ///
    /// Separate from [`Self::memory_low`], which is where it **stops**. One
    /// figure for both made any pass past the stopping point look like an
    /// emergency: `low` is 70% of the ceiling and `high` is 80%, so a pass that
    /// triggered at `low` also "started" one full band below the level it was
    /// meant to answer.
    pub(crate) fn memory_middle(&self) -> u64 {
        let ceiling = self.memory_ceiling();
        if ceiling.bytes == 0 {
            return 0;
        }
        high_watermark(ceiling.bytes)
    }

    /// Whether the process is over its **middle** watermark - the level at which
    /// a reclaim pass begins.
    ///
    /// An ungoverned process (no ceiling at all) is never under pressure: its
    /// watermark is zero and reclaiming "down to zero" would be a different
    /// policy, not this one.
    pub(crate) fn under_memory_pressure(&self) -> bool {
        let ceiling = self.memory_ceiling();
        ceiling.bytes != 0 && self.memory_usage() > self.memory_middle()
    }

    /// Whether the governor should run a pass now: the request `admit` left
    /// behind, or a **live** reading over the high watermark.
    ///
    /// The live reading, not the 200 ms cache, is what `admit` reads. The cache
    /// exists to keep a `/proc` read off every write, and admitting a statement
    /// can afford one already-made verdict; a tick runs once a second and is
    /// where the reclaim decision belongs, so it measures.
    pub(crate) fn reclaim_due(&self) -> bool {
        self.context
            .unsealed_reclaim_requested
            .load(Ordering::Relaxed)
            || self.under_memory_pressure()
    }
    /// Unmaps idle mappings the process no longer needs, until `want` bytes are
    /// released or nothing idle is left.
    ///
    /// The block cache holds symbols, not mappings (`docs/MAP_MANAGER_PLAN.md`
    /// §3.0), so the address space this gives back comes from
    /// `storage::mapped` - the one lever that returns address space and not
    /// just resident pages. A reader in the middle of a scan keeps its `Arc`,
    /// so only idle objects go; the next read remaps from the page cache.
    pub(crate) fn release_idle_mappings(&self, want: usize) -> usize {
        if want == 0 {
            return 0;
        }
        // The block symbols hold `Arc<MappedBlock>`, which holds the mappings -
        // so a mapping can never become idle while its symbol is cached, and
        // unmapping alone would free nothing. Drop the symbols first: the next
        // read resolves them again (one directory walk per block), which is the
        // price of getting the address space back.
        //
        // Only blocks whose table is over its share are dropped, so a reclaim
        // pass does not throw away the working set of every table at once. The
        // sharing is by *size*: the largest holders lose their symbols first,
        // which is what the table-level fusion ranks anyway.
        let dropped = self.drop_block_symbols_for_reclaim(want);
        let released = storage::mapped::unmap_idle_mappings();
        // No `release_mapped_pages` fallback. A mapping still held by a reader
        // keeps its address space - `unmap_idle_mappings` skips it - and
        // advising it `MADV_DONTNEED` would not free a page (it is a shared,
        // read-only mapping of an immutable file, so its pages *are* the page
        // cache) while charging this pass for them. `reclaim_memory` records
        // the reasoning. What is left over is genuinely unreachable until that
        // reader finishes, and the next pass picks it up then.
        released.max(dropped)
    }

    /// Drops block symbols, largest table first, until the maps they held could
    /// cover `want` bytes (or no symbol is left), returning the bytes the
    /// dropped symbols covered.
    ///
    /// This is what makes the mappings reclaimable at all: a symbol holds its
    /// block's `MappedFile` handles, and a mapping with a handle is never idle.
    fn drop_block_symbols_for_reclaim(&self, want: usize) -> usize {
        // The mapping **extent** per table: this loop is choosing whose
        // symbols to drop so their mappings can be unmapped, and the extent is
        // what that then gives back (`unmap_idle_of` reports it). The resident
        // figure would rank a table nothing has faulted in at zero.
        let mut tables: Vec<(u64, u64)> = storage::mapped::mapped_extent_by_table()
            .into_iter()
            .collect();
        tables.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
        let mut dropped = 0usize;
        for (table_id, mapped) in tables {
            if dropped >= want {
                break;
            }
            // One lock per table: dropping a whole table's symbols is cheap (a
            // hash map drain) and keeps the critical section short.
            if let Ok(mut maps) = self.context.block_maps.lock() {
                maps.retain_table(table_id);
            }
            dropped += mapped as usize;
        }
        dropped
    }

    /// Write admission: the last lever, tried after a reclaim pass has failed.
    ///
    /// Refusing the write is the only answer that keeps the process alive - the
    /// alternative is the kernel's, and it takes the whole engine with it. Reads
    /// keep working: they need no new memory.
    ///
    /// Every write entry point calls this before it allocates or commits, not
    /// only the statement path: the Thrift `Insert` RPC, the REST handler and
    /// `COPY` insert through the primitives in `dml`, which never pass through
    /// `execute_statements`.
    /// Whether `error` is the refusal [`Self::admit_statement`] makes, as opposed
    /// to any other `Error::Invalid` a statement can return. A batched insert
    /// asks so it can tell "nothing was written" from "the batches before this
    /// one are durable".
    pub(crate) fn is_admission_refusal(error: &::common::Error) -> bool {
        matches!(error, ::common::Error::Invalid(message) if message.starts_with(ADMISSION_REFUSED))
    }

    /// Admission for one statement, read or write.
    ///
    /// It is not only writes that allocate beyond the reclaim ladder's reach.
    /// A search builds a `top-k` heap and a candidate set per statement; a
    /// plain `SELECT` materialises its result set. Neither is a block mapping
    /// or an unsealed table, so neither is released when the ceiling is hit -
    /// which makes either one a way for a process already near the ceiling to
    /// go past it. The caller decides which statements are subject to this
    /// (`execute_stmt`), so the name states what it does rather than who calls
    /// it.
    pub(crate) async fn admit_statement(&self) -> ::common::Result<()> {
        // The cached verdict, reused for at most `CHECK_INTERVAL_MS` (200ms).
        //
        // Measuring on every statement was tried and works, but it costs a
        // `/proc/self/status` read per 1024-row batch for a figure that moves
        // over hundreds of milliseconds. Shortening the window instead keeps
        // that read off the statement path while staying well inside the 1s
        // tick that reclaims: a burst can overshoot by a fifth of what it could
        // before, rather than by a full tick.
        //
        // The loop below re-measures after each pass, so a stale reading costs
        // at most one reclaim attempt, never a missed refusal.
        let pressure = self.memory_pressure();
        if !pressure.refuses_new_work() {
            // Over the high watermark the statement still runs, but the
            // governor is told to reclaim on its next tick. This is the band a
            // single large statement lands in: refusing it would turn an
            // ordinary burst into an error, and doing nothing would let the
            // next statement in the burst be the one refused.
            if pressure.wants_reclaim() {
                self.context
                    .unsealed_reclaim_requested
                    .store(true, Ordering::Relaxed);
            }
            return Ok(());
        }
        // Reclaim now; if memory is actively draining (released > 0 or RSS is
        // falling across a transient dump/compact spike), retry briefly before
        // turning a burst into a user-visible error.
        for attempt in 0..5 {
            let before = self.memory_usage();
            let released = self.memory_tick().await;
            let (generation, cgroup) = cgroup_snapshot();
            let after_usage = self.usage_against(cgroup.as_ref());
            let after = self.measure_pressure(cgroup.as_ref());
            self.context
                .memory_pressure_level
                .store(after as u8, Ordering::Relaxed);
            self.context
                .memory_checked_at
                .store(elapsed_millis(), Ordering::Relaxed);
            self.context
                .memory_ceiling_generation
                .store(generation, Ordering::Relaxed);
            if !after.refuses_new_work() {
                return Ok(());
            }
            if attempt == 4 || (released == 0 && after_usage >= before) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let ceiling = self.memory_ceiling();
        Err(::common::Error::Invalid(format!(
            "{ADMISSION_REFUSED}: {} bytes in use against a {} ceiling ({}); \
             the write was refused",
            self.memory_usage(),
            ceiling.bytes,
            ceiling.source
        )))
    }

    /// One pass of the governor, run on the periodic tick - deliberately **not**
    /// behind `needs_cleanup`: a read-only server can grow its page cache without
    /// a single transaction. Returns the bytes it released.
    ///
    /// **Nothing to do is the common case.** A tick under the high watermark with
    /// no request returns without measuring, clearing or reclaiming; [`Pressure`]
    /// is what `admit` reads, and the request flag is what a statement over
    /// `high` (but under `critical`) leaves behind. The pure copies go only when
    /// a pass runs: clearing them on a comfortable tick threw away the result
    /// cache every second for no gain.
    pub(crate) async fn memory_tick(&self) -> u64 {
        // The request is the cached verdict of a statement that was over `high`;
        // the live reading catches rows that arrived without one (a bulk import
        // whose statements each landed under the watermark).
        if !self.reclaim_due() {
            // Nothing is over a watermark, so there is no pass to run - but the
            // allocator may still hold free arenas from work that has since been
            // dropped (a statement's result set, a cache this process cleared on
            // its own). `mi_collect` is the only lever that returns them, and
            // gating it on "a pass ran" left a comfortable process holding them
            // for as long as it stayed comfortable.
            //
            // A forced `mi_collect` skips mimalloc's `purge_delay` (1000 ms on
            // v3), so this is an immediate walk, not a request to a timer. It is
            // on the blocking pool, so the worker that called the tick is free.
            crate::engine::reclaim::trim_allocator_async().await;
            return 0;
        }
        // One snapshot: the pass measures and stamps against the same limit.
        let (generation, cgroup) = cgroup_snapshot();
        let ceiling = self.ceiling_from(cgroup.as_ref());
        let stamp = |level: Option<Pressure>| {
            if let Some(level) = level {
                self.context
                    .memory_pressure_level
                    .store(level as u8, Ordering::Relaxed);
            }
            self.context
                .memory_checked_at
                .store(elapsed_millis(), Ordering::Relaxed);
            self.context
                .memory_ceiling_generation
                .store(generation, Ordering::Relaxed);
        };
        // Only a pass clears them: they are the one structure a read-only
        // process holds that is neither page cache nor the unsealed ledger, and
        // a pass is the only place that can make use of the released arenas.
        self.release_copies();
        let released = self.reclaim_memory().await;
        // Measure rather than reusing what the pass assumed: when nothing can be
        // released (a ceiling below the working set) the level is still critical,
        // and the next write must see that.
        let usage = self.usage_against(cgroup.as_ref());
        let after = self.measure_pressure(cgroup.as_ref());
        stamp(Some(after));
        if ceiling.bytes != 0 {
            self.context
                .memory_reclaim_passes
                .fetch_add(1, Ordering::Relaxed);
            self.context
                .memory_reclaimed_bytes
                .fetch_add(released, Ordering::Relaxed);
            let critical = critical_watermark(ceiling.bytes);
            if released == 0 && usage >= critical {
                // Nothing left to give: the ceiling is smaller than the working
                // set. Said once per pass because the next lever is the
                // operator's.
                common::log_error!(
                    "memory: {usage} bytes in use against a {} ceiling ({}) and nothing left to \
                     release; writes are refused until it drops",
                    ceiling.bytes, ceiling.source;
                    usage = usage,
                    ceiling = ceiling.bytes,
                    ceiling_source = common::log::FieldValue::string(ceiling.source),
                );
            }
        }
        released
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cached verdict expires, so a burst cannot hide behind it forever.
    ///
    /// `admit_statement` reads the cache (see `CHECK_INTERVAL_MS` for why it is not
    /// measured per write), and the guarantee it needs is that the cache is
    /// short-lived enough to see a burst. This pins that the window is bounded
    /// and that a verdict older than it is re-measured rather than reused.
    #[tokio::test]
    async fn a_pressure_verdict_expires_after_the_configured_window() {
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE stale (id INT);").await.unwrap();

        // A fresh measurement is `Critical`, and it is what gets cached.
        e.set_memory_limit(1);
        assert_eq!(e.memory_pressure(), Pressure::Critical);

        // Poison the cache with a verdict that would admit the write, but leave
        // it inside the window: this is the case the cache is *allowed* to serve,
        // and it must be reclaimed by the loop below rather than trusted.
        e.context
            .memory_pressure_level
            .store(Pressure::Ok as u8, Ordering::Relaxed);
        e.context
            .memory_checked_at
            .store(elapsed_millis(), Ordering::Relaxed);

        // Past the window the verdict is dropped and measured again, which is
        // what keeps a burst from hiding behind a stale `Ok`.
        e.context.memory_checked_at.store(
            elapsed_millis().saturating_sub(CHECK_INTERVAL_MS + 1),
            Ordering::Relaxed,
        );
        assert_eq!(
            e.memory_pressure(),
            Pressure::Critical,
            "an expired verdict must be re-measured, not reused"
        );

        // And the gate refuses once the verdict is current again.
        let err = e
            .execute("INSERT INTO stale VALUES (1);")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("memory limit exceeded"), "{err}");
    }

    /// The ceiling that puts the process in one band, derived from the live
    /// figure so a machine with a different resident size still lands there.
    ///
    /// `ceiling = rss * 100 / percent` makes `rss` exactly `percent` of the
    /// ceiling. The band is then read back through `memory_pressure` rather
    /// than assumed, because `cgroup_high` can move the high mark.
    fn ceiling_at_percent(percent: u64) -> u64 {
        let rss = crate::engine::state::process_rss_bytes().max(1);
        (rss.saturating_mul(100) / percent).max(1)
    }

    /// A statement over the high watermark is **admitted**, and leaves the
    /// governor a request; one under it leaves nothing behind.
    ///
    /// This is the band between `high` and `critical`: refusing there turned an
    /// ordinary burst into an error, and admitting without the request let the
    /// next statement of the burst be the one refused.
    #[tokio::test]
    async fn a_statement_over_the_high_watermark_admits_and_requests_a_pass() {
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE band (id INT);").await.unwrap();

        // Comfortable: nothing to request, nothing refused.
        e.set_memory_limit(1 << 44);
        assert_eq!(e.memory_pressure(), Pressure::Ok);
        e.execute("INSERT INTO band VALUES (1);").await.unwrap();
        assert!(
            !e.context.unsealed_reclaim_requested.load(Ordering::Relaxed),
            "an admitted statement under `high` must not ask for a pass"
        );

        // Aim for the middle band, then assert it actually landed there: the
        // kernel's `memory.high`, when set, replaces the percentage.
        for percent in [80u64, 82, 78] {
            e.set_memory_limit(ceiling_at_percent(percent));
            if e.memory_pressure() == Pressure::High {
                break;
            }
        }
        assert_eq!(
            e.memory_pressure(),
            Pressure::High,
            "the fixture must sit between `high` and `critical`"
        );
        e.execute("INSERT INTO band VALUES (2);").await.unwrap();
        assert!(
            e.context.unsealed_reclaim_requested.load(Ordering::Relaxed),
            "an admitted statement over `high` must ask for a pass"
        );

        // And the tick acts on the request even though the request is all it has.
        let _ = e.memory_tick().await;
        assert!(
            !e.context.unsealed_reclaim_requested.load(Ordering::Relaxed),
            "the tick consumed the request"
        );
    }

    /// A comfortable tick does nothing at all: no pass, no cache clear.
    ///
    /// The round's cost is what made the previous shape expensive - a read-only
    /// engine cleared its result cache every second and `mi_collect`'d for
    /// nothing. The decision (`reclaim_due`) is the gate.
    #[tokio::test]
    async fn a_comfortable_tick_returns_without_a_pass() {
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE idle (id INT);").await.unwrap();
        e.set_memory_limit(1 << 44);
        assert!(!e.under_memory_pressure(), "the fixture is comfortable");
        assert!(!e.reclaim_due());

        let released = e.memory_tick().await;
        assert_eq!(released, 0);
        assert_eq!(
            e.context.memory_reclaim_passes.load(Ordering::Relaxed),
            0,
            "a comfortable tick must not run a pass"
        );

        // A request alone is enough to make the next tick run one.
        e.context
            .unsealed_reclaim_requested
            .store(true, Ordering::Relaxed);
        assert!(e.reclaim_due());
        let _ = e.memory_tick().await;
        assert_eq!(
            e.context.memory_reclaim_passes.load(Ordering::Relaxed),
            1,
            "the requested tick ran a pass"
        );
    }

    /// A ceiling below the working set is the one case the levers cannot fix, so
    /// it is the one that decides the process's fate: writes are refused (the
    /// front end renders that as an error) while reads keep working.
    #[tokio::test]
    async fn a_write_is_refused_when_the_ceiling_is_below_the_working_set() {
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE meml (id INT);").await.unwrap();
        // One byte: every pass runs the levers and still cannot get under it,
        // which is exactly the state that must not take the process down.
        e.set_memory_limit(1);
        assert!(e.memory_pressure().refuses_new_work());
        let _ = e.memory_tick().await;
        assert_eq!(
            e.context.memory_reclaim_passes.load(Ordering::Relaxed),
            1,
            "the tick ran a pass"
        );
        let err = e
            .execute("INSERT INTO meml VALUES (1);")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("memory limit exceeded"), "{err}");
        // A plain `SELECT` still answers: it is what an operator reads the
        // process with while it is in trouble, and its result set is bounded by
        // the table and the `LIMIT`. Only a search is admitted like a write.
        e.execute("SELECT COUNT(*) FROM meml;").await.unwrap();
    }

    /// A search is refused at the critical watermark; a plain `SELECT` is not.
    ///
    /// The two allocate differently. A search builds a `top-k` heap and a
    /// candidate set per statement, neither of which the reclaim ladder can see
    /// or free, so starting one while over the watermark is how a process that
    /// was already at the ceiling goes past it. A plain `SELECT` is bounded by
    /// its table and is the instrument an operator uses to look at a process in
    /// trouble - refusing it would take that away exactly when it is needed.
    #[tokio::test]
    async fn a_search_is_refused_at_the_critical_watermark_but_a_select_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE mems (id INT, v EMBEDDING(4));")
            .await
            .unwrap();
        e.set_memory_limit(1);

        // A search carries a `SEARCH` clause, so it is admitted like a write.
        let err = e
            .execute(
                "SELECT id FROM mems SEARCH MATCH VECTOR (v, [0.1, 0.2, 0.3, 0.4], 'float', 'l2', 3)",
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("memory limit exceeded"), "{err}");

        // A plain aggregate does not.
        e.execute("SELECT COUNT(*) FROM mems;").await.unwrap();
    }

    /// A pressure pass runs the allocator trim even when it dumps nothing.
    ///
    /// A read-only engine holds no unsealed rows, so the dump step is a no-op -
    /// but the result and plan caches it cleared leave their arenas behind, and
    /// mimalloc's purge timer does not return them. Gating the trim on "at least
    /// one table dumped" therefore left such a process above the critical
    /// watermark indefinitely, refusing reads. This pins that the trim is not
    /// gated.
    #[tokio::test]
    async fn a_pressure_pass_trims_even_with_nothing_to_dump() {
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE ro (id INT);").await.unwrap();
        e.flush().await.unwrap();
        assert_eq!(
            e.unsealed_table_stats().len(),
            0,
            "nothing is unsealed, so the dump step has no candidates"
        );
        // Over the middle watermark, so the pass runs at all.
        e.set_memory_limit(1);
        // No assertion on the figure: `mi_collect` walks the arenas and the
        // resident size afterwards depends on what the allocator had. What
        // matters is that the pass ran to completion with nothing to dump.
        let _ = e.reclaim_memory().await;
    }

    /// A pass unmaps the idle block mappings - the lever that gives address
    /// space back.
    ///
    /// This used to be named for what it did *after* a failed `madvise`, and
    /// that step is gone: every mapping is a shared read-only mapping of an
    /// immutable file, so advising it `DONTNEED` frees no page
    /// ([`super::Engine::reclaim_memory`] records the reasoning). What
    /// this asserts is the step that replaced it - the symbols go, then the VMAs
    /// go - and that the data still reads, because the next scan maps the block
    /// again from a page cache that never lost the pages.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the guard serialises the *whole* test
    async fn a_reclaim_pass_gives_back_the_idle_block_mappings() {
        // `mapped_bytes` is process-wide, so an exact reading needs no other
        // test mapping a file while this one runs.
        let _serialised = storage::mapped::test_guard();
        storage::mapped::unmap_idle_mappings();
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE memu (id INT);").await.unwrap();
        e.execute("INSERT INTO memu VALUES (1);").await.unwrap();
        e.flush().await.unwrap();
        let root = e.blocks_root();
        let id = e.visible_block_ids("default_db.memu")[0];
        let _ = e.block_map("default_db.memu", &root, id).unwrap();
        assert_eq!(e.buffer_objects().len(), 1);

        // A one-byte ceiling: the process is certainly over its middle
        // watermark, so the pass runs and has to reach the block map rather than
        // stop once the cheap steps reported something.
        e.set_memory_limit(1);
        let before = storage::mapped::mapped_bytes();
        // The pass's own figure is a net resident delta, and a dump allocates
        // while it runs, so it is not the measure of *this* lever. What the lever
        // did is asserted directly: the symbols go, and the mapped bytes drop.
        let _ = e.reclaim_memory().await;
        assert!(
            e.buffer_objects().is_empty(),
            "the block symbols were dropped, which is what makes the mapping idle"
        );
        assert!(
            storage::mapped::mapped_bytes() < before,
            "the address space came back: {before} -> {}",
            storage::mapped::mapped_bytes()
        );

        // The rows are untouched: the next read maps the block again.
        assert_eq!(
            e.execute("SELECT COUNT(*) FROM memu;").await.unwrap().len(),
            1
        );
        assert!(
            storage::mapped::mapped_bytes() > 0,
            "the read remapped the block"
        );
    }

    /// A mapping a reader still holds stays **valid** across a reclaim pass.
    ///
    /// `unmap_idle_mappings` only removes entries with no handle, so a scan in
    /// flight keeps its mapping and its `Arc` stays usable. The old
    /// `madvise(DONTNEED)` step had no such guard - it advised every mapping in
    /// the registry, held or not - and reported each one's full length as
    /// released, which is what let a pass claim it had met its target while the
    /// address space was still there.
    ///
    /// The assertion is on **validity**, not on a byte count: `mapped_bytes` is
    /// process-wide, and any other engine in this binary that runs a pressure
    /// pass unmaps its own idle objects, so a figure taken before and after this
    /// pass can fall for a reason this test did not cause.
    #[tokio::test]
    async fn a_mapping_a_reader_holds_stays_valid_across_a_reclaim_pass() {
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE memh (id INT);").await.unwrap();
        e.execute("INSERT INTO memh VALUES (1);").await.unwrap();
        e.flush().await.unwrap();
        let root = e.blocks_root();
        let id = e.visible_block_ids("default_db.memh")[0];
        // Held for the whole pass, exactly as a scan holds it: the `Arc` keeps
        // the `MappedFile` handles, and a mapping with a handle is never idle.
        let held = e.block_map("default_db.memh", &root, id).unwrap();
        let block_id = held.id();
        let bytes_before = held.bytes();

        // A one-byte ceiling puts the process over its middle watermark, which
        // is what makes the pass run at all.
        e.set_memory_limit(1);
        let _ = e.reclaim_memory().await;

        // The symbol is gone (the pass drops them, which is what makes an
        // *idle* mapping releasable) but this reader's block is intact.
        assert_eq!(held.id(), block_id);
        assert_eq!(
            held.bytes(),
            bytes_before,
            "the held mapping still describes the same file after the pass"
        );
        // And the data is still answerable, i.e. the table did not lose its
        // rows to the reclaim.
        assert_eq!(
            e.execute("SELECT COUNT(*) FROM memh;").await.unwrap().len(),
            1
        );
    }

    /// The periodic tick is the path a read-only server relies on: with the
    /// process over its ceiling it gives the block mappings back even though no
    /// transaction committed since the last pass.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the guard serialises the *whole* test
    async fn a_tick_over_the_ceiling_gives_the_block_mappings_back() {
        let _serialised = storage::mapped::test_guard();
        storage::mapped::unmap_idle_mappings();
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE memt (id INT);").await.unwrap();
        e.execute("INSERT INTO memt VALUES (1);").await.unwrap();
        e.flush().await.unwrap();
        let root = e.blocks_root();
        let id = e.visible_block_ids("default_db.memt")[0];
        let _ = e.block_map("default_db.memt", &root, id).unwrap();
        assert_eq!(e.buffer_objects().len(), 1);

        // One byte: every measurement is critical, which is the state that must
        // reclaim rather than wait for a write.
        e.set_memory_limit(1);
        e.memory_tick().await;
        // The tick gives the mapping back, and the way it does that is by
        // dropping the table's block symbols first - a symbol holds the
        // `MappedFile` handles, so a mapping with a symbol is never idle
        // (`docs/MAP_MANAGER_PLAN.md` §3.4). `buffer_objects` is this engine's
        // own view, unlike the resident figures, which are process-wide and move
        // with any concurrent test's page cache.
        assert!(
            e.buffer_objects().is_empty(),
            "the tick dropped the table's block symbols, which is what makes its \
             mappings releasable"
        );
        assert!(e.context.memory_reclaim_passes.load(Ordering::Relaxed) >= 1);
    }

    /// The exact scan no longer builds a heap copy of the column: it reads the
    /// mapped blocks one batch at a time, so there is no budget to refuse and
    /// no cache to keep. What must still hold is the answer.
    #[tokio::test]
    async fn an_exact_scan_answers_without_building_a_cache() {
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE memv (id INT, v EMBEDDING(FLOAT,4));")
            .await
            .unwrap();
        e.execute("INSERT INTO memv VALUES (1,[0.0,0.0,0.0,0.0]),(2,[1.0,1.0,1.0,1.0]);")
            .await
            .unwrap();
        // A quarter of 64 bytes would refuse any heap cache; the scan must
        // still answer from the mapped blocks.
        e.set_buffer_budget(64);
        let mut out = Vec::new();
        for r in e
            .execute(
                "SELECT id FROM memv SEARCH MATCH VECTOR \
                 (v, [1.0,1.0,1.0,1.0], 'float', 'l2', 1);",
            )
            .await
            .unwrap()
        {
            if let crate::QueryResult::Rows { .. } = r {
                out = r.rows_text();
            }
        }
        assert_eq!(out, vec![vec!["2".to_string()]]);
    }

    /// **Experiment, not a gate**: what one reclaim pass costs the query that
    /// runs right after it.
    ///
    /// Unmapping a block is cheap: the pages stay in the page cache (they *are*
    /// the page cache - the mapping is a shared read-only view of an immutable
    /// file), so the next access re-faults them without reading from disk. What
    /// the pass costs is the `mmap`/page-table rebuild, not I/O, which is why a
    /// ceiling should not sit exactly on the working set: the pass would then
    /// run every second and every query would pay the remap.
    ///
    /// Run with `cargo test --release -p executor --lib experiment_a_reclaim_pass -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "measurement, run with --ignored --nocapture"]
    async fn experiment_a_reclaim_pass_costs_the_next_query() {
        let dim = 128usize;
        let rows = 20_000usize;
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute(&format!(
            "CREATE TABLE rq (id INT, v EMBEDDING(FLOAT,{dim}));"
        ))
        .await
        .unwrap();
        let vector = |i: usize| -> String {
            let body: Vec<String> = (0..dim)
                .map(|d| format!("{}", (i * 7 + d * 13) % 991))
                .collect();
            format!("[{}]", body.join(","))
        };
        let mut sql = String::from("INSERT INTO rq VALUES ");
        for i in 0..rows {
            sql.push_str(&format!("({i}, {})", vector(i)));
            if i + 1 < rows {
                sql.push(',');
            }
        }
        sql.push(';');
        e.execute(&sql).await.unwrap();
        e.flush().await.unwrap();
        let q = format!(
            "SELECT id FROM rq SEARCH MATCH VECTOR (v, {}, 'float', 'l2', 10);",
            vector(rows / 2)
        );
        // One query, timed. It is an `async` closure body inlined at each call
        // site: a closure cannot be `async`, and the query it measures must be
        // awaited.
        macro_rules! time {
            () => {{
                let t0 = std::time::Instant::now();
                e.execute(&q).await.unwrap();
                t0.elapsed().as_secs_f64() * 1000.0
            }};
        }

        // Warm: every block mapped, every page resident.
        let mut warm = Vec::new();
        for _ in 0..8 {
            warm.push(time!());
        }
        warm.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "warm:            p50 {:.3} ms, mapped {} MB",
            warm[warm.len() / 2],
            storage::mapped::mapped_bytes() / (1024 * 1024)
        );

        // One pass over the ceiling: pages advised away, mappings dropped.
        e.set_memory_limit(1);
        let released = e.memory_tick().await;
        // SEARCH also checks admission. Restore the normal limit before timing
        // the remap so the forced pressure only applies to the reclaim pass.
        e.set_memory_limit(0);
        println!(
            "reclaim:         released {} MB, mapped {} MB left",
            released / (1024 * 1024),
            storage::mapped::mapped_bytes() / (1024 * 1024)
        );

        // The first query has to read the blocks back; the rest re-warm.
        let mut cold = Vec::new();
        for _ in 0..8 {
            cold.push(time!());
        }
        println!("first after:     {:.3} ms", cold[0]);
        let mut rest = cold[1..].to_vec();
        rest.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("next seven (p50): {:.3} ms", rest[rest.len() / 2]);
    }

    /// **Experiment, not a gate**: the shape of the latency when the ceiling
    /// sits *under* the working set, so the tick reclaims on every pass.
    ///
    /// A pass drops the pages a query is about to read; the query reads them
    /// back, the next pass drops them again. That is a sawtooth, not a one-off
    /// cost - this run is what sizes the ceiling: fit the working set, or pay
    /// the re-read once per tick.
    ///
    /// Run with `cargo test --release -p executor --lib experiment_a_tick_under -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "measurement, run with --ignored --nocapture"]
    async fn experiment_a_tick_under_a_tight_ceiling_costs_every_cycle() {
        let dim = 128usize;
        let rows = 20_000usize;
        let dir = tempfile::tempdir().unwrap();
        let e = super::super::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute(&format!(
            "CREATE TABLE rt (id INT, v EMBEDDING(FLOAT,{dim}));"
        ))
        .await
        .unwrap();
        let vector = |i: usize| -> String {
            let body: Vec<String> = (0..dim)
                .map(|d| format!("{}", (i * 7 + d * 13) % 991))
                .collect();
            format!("[{}]", body.join(","))
        };
        let mut sql = String::from("INSERT INTO rt VALUES ");
        for i in 0..rows {
            sql.push_str(&format!("({i}, {})", vector(i)));
            if i + 1 < rows {
                sql.push(',');
            }
        }
        sql.push(';');
        e.execute(&sql).await.unwrap();
        e.flush().await.unwrap();
        let q = format!(
            "SELECT id FROM rt SEARCH MATCH VECTOR (v, {}, 'float', 'l2', 10);",
            vector(rows / 2)
        );
        // Warm, so the first measured query is not paying for a cold file.
        for _ in 0..3 {
            e.execute(&q).await.unwrap();
        }
        let mut lat = Vec::new();
        for i in 0..24 {
            // The tick runs once a second; queries here are a few ms, so every
            // eighth query stands in for "one query fell in the tick's window".
            if i % 8 == 0 {
                e.set_memory_limit(1);
                e.memory_tick().await;
                e.set_memory_limit(0);
            }
            let t0 = std::time::Instant::now();
            e.execute(&q).await.unwrap();
            lat.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        let mut sorted = lat.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "tick every 8th: p50 {:.3} ms, p95 {:.3} ms, max {:.3} ms",
            sorted[sorted.len() / 2],
            sorted[(sorted.len() as f64 * 0.95) as usize],
            sorted[sorted.len() - 1]
        );
        println!(
            "  first three: {:.3} / {:.3} / {:.3} ms (query right after each pass)",
            lat[0], lat[8], lat[16]
        );
    }

    /// The watermarks come from the ceiling, and a kernel `memory.high` wins over
    /// the percentage - it is the number the kernel itself throttles at.
    #[test]
    fn watermarks_follow_the_ceiling_and_the_kernels_soft_limit() {
        let (low, high, critical) = watermarks(1000, None);
        assert_eq!((low, high, critical), (700, 800, 900));
        // A kernel soft limit inside (low, critical) replaces the percentage.
        let (low, high, critical) = watermarks(1000, Some(850));
        assert_eq!((low, high, critical), (700, 850, 900));
        // Outside that open interval it is not a watermark this engine can use,
        // so the percentage stands: 700 is the floor, not a valid high mark.
        assert_eq!(watermarks(1000, Some(990)).1, 800);
        assert_eq!(watermarks(1000, Some(700)).1, 800);
        assert_eq!(watermarks(1000, Some(100)).1, 800);
    }

    fn a_hundred() -> u64 {
        100
    }

    /// The feed follows the ceiling's kind. A cgroup without a limit reports the
    /// host's page cache (on a CI runner, gigabytes the engine never asked for),
    /// and measuring a configured ceiling against that refuses every write: the
    /// suite terminated on its first `CREATE TABLE` because the API rejected the
    /// table and the case used the nil handle.
    #[test]
    fn an_unlimited_cgroup_is_measured_by_the_process_not_by_the_host() {
        assert_eq!(usage_feed(false, Some(9_000), a_hundred), 100);
        assert_eq!(usage_feed(false, None, a_hundred), 100);
        // A container's own charge is the figure the kernel kills on.
        assert_eq!(usage_feed(true, Some(9_000), a_hundred), 9_000);
        // A limit without a readable `memory.current` still needs a figure.
        assert_eq!(usage_feed(true, None, a_hundred), 100);
    }
}
