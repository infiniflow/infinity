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

//! Reclaim of unsealed memory (`docs/MEMORY_RECLAIM.md`).
//!
//! Both memory forms - the append buffer and every in-memory index tail - are
//! reclaimed by **one** function, [`Engine::reclaim_unsealed_memory`], from two
//! callers with two different purposes:
//!
//! * **Memory pressure** (`memory.rs::reclaim_memory`): the process is over its
//!   high watermark, so memory has to come back now. Tables are ordered
//!   **largest-first** and dumped until the unsealed total that is left would
//!   fit under the low watermark.
//! * **The periodic checkpoint** (`Engine::checkpoint(true)`): every table
//!   holding unsealed data is dumped, so the gap a restart has to rebuild
//!   (`recover_mem_index`) is bounded by one checkpoint interval rather than by
//!   the process's lifetime.
//!
//! The unit is a **table**: one dump folds that table's buffered rows into its
//! block files and seals all of its index tails, in two phases (the block write
//! under the table's bottom gate, the index seals outside it - the order the
//! checkpoint's own lock discipline requires).
//!
//! Mapping reclamation is **not** here. Dropping a table's block symbols and
//! unmapping the files whose handle count reached zero belongs to the governor
//! (`memory.rs`), which is the only caller that knows how much address space it
//! needs back; a dump only writes.

use std::sync::atomic::Ordering;

use crate::engine::state::Engine;

/// Milliseconds on a clock that never goes backwards, for retry deadlines.
///
/// The ranking's age is in commit ts on purpose (it has to survive a restart),
/// but a *retry gate* must not be: a failed round may not commit anything, so a
/// deadline expressed in commit ts is only reached when an unrelated statement
/// happens to advance the clock. An `Instant`-based deadline fires on time even
/// on an idle, failing server.
pub(crate) fn monotonic_now_ms() -> u64 {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    // Never 0: the value doubles as "an attempt was recorded", so a stamp taken
    // in the first millisecond of the process must not read as "never tried".
    (START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64)
        .max(1)
}

/// A byte count as a short human string: `512 B`, `3 KiB`, `42 MiB`.
///
/// MiB alone would print every sub-megabyte figure as `0 MiB`, and a reclaim
/// plan whose per-table numbers all read zero says nothing.
pub(crate) fn human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// The monotonic deadline `wait` from now.
fn monotonic_deadline(wait: std::time::Duration) -> u64 {
    monotonic_now_ms().saturating_add(wait.as_millis() as u64)
}

/// Hands the allocator's free arenas back to the OS.
///
/// `trim_allocator` is a synchronous walk of every arena (`mi_collect`), so it
/// goes to the blocking pool rather than occupying a runtime worker. Callers run
/// it **once** after their dumps finish, not per table: the walk is
/// process-wide, so a concurrent call per dump would serialise on its lock.
pub(crate) async fn trim_allocator_async() {
    let _ = crate::scheduler::scheduler()
        .spawn_blocking(storage::trim_allocator)
        .await;
}

/// The trigger loop's tick, in milliseconds. A drain only runs on a tick, so a
/// retry deadline shorter than one could not be observed.
const TICK_MS: u64 = 1000;

/// A table holding unsealed memory, as a round sees it.
pub(crate) struct TableStat {
    pub(crate) key: String,
    /// Buffered rows plus index tails: what a dump of this table releases, and
    /// the size the ordering ranks on. Cached index bytes only affect *ordering*,
    /// never the decision to dump.
    ///
    /// The per-table term of the engine-wide `unsealed_bytes` the plan reports,
    /// and the same number `TableEntry::unsealed_bytes()` names - hence the same
    /// name, rather than `unsealed` here and `ledger` there for one quantity.
    pub(crate) unsealed_bytes: u64,
    /// **Resident** bytes of this table's file mappings - the part of `RssFile`
    /// it owns.
    ///
    /// Reported, never used to rank or to decide: a dump does not free a
    /// mapping (`unmap_idle_mappings` does, and only the governor knows when),
    /// so counting it in `unsealed` would make the round stop early on bytes it
    /// cannot return.
    ///
    /// Usually **zero**: a `MAP_SHARED` read-only mapping serves its pages from
    /// the page cache, so reading a table does not raise this process's RSS.
    pub(crate) mapped_resident: u64,
    /// Bytes of address space this table's mappings **cover** - what unmapping
    /// would give back.
    ///
    /// Beside the resident figure because the two diverge: a table can cover
    /// gigabytes and be resident in none of it. Reporting only one of them makes
    /// the other look like a bug.
    pub(crate) mapped_extent: u64,
    /// When the loop last tried and failed, in **monotonic milliseconds**. The
    /// per-table retry gate compares it against the same clock, so a failed dump
    /// becomes due on time even when nothing commits in between.
    pub(crate) last_attempt_ts: u64,
    pub(crate) dump_failures: u32,
}

/// Decrements the test-only dump concurrency counter when the dump ends.
#[cfg(test)]
struct DumpProbeGuard {
    live: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
impl Drop for DumpProbeGuard {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Engine {
    /// Reclaims unsealed memory: the append buffer plus every in-memory index
    /// tail, table by table. Returns how many tables it dumped.
    ///
    /// **Under memory pressure only.** Tables are ordered **largest first** -
    /// the most bytes back per unit of work - and dumped until what is left
    /// would fit under the low watermark. Whether there is pressure is
    /// [`Self::reclaim_memory`]'s call, from the process's own watermarks; this
    /// function only carries it out.
    ///
    /// The bound on the **restart gap** is not here: the periodic checkpoint
    /// dumps every table instead ([`Self::dump_unsealed_all`]), which is a
    /// different question with a different stopping rule.
    ///
    /// **Nothing here drops mappings.** A dump writes; releasing address space
    /// is the governor's job (`memory.rs::release_idle_mappings`), because it is
    /// the only caller that knows how much it needs back.
    ///
    /// **The dumps run in parallel and unbounded.** Each table has its own
    /// bottom gate and takes `flush_lock` for reading, so two dumps do not
    /// exclude each other; the only serial step is choosing the set, which is a
    /// sort plus a subtraction over the stats. Unbounded is deliberate: a dump
    /// that queued behind others would keep its rows in memory for longer, and
    /// what actually bounds the parallelism is the blocking pool the block
    /// writes run on.
    pub(crate) async fn reclaim_unsealed_memory(&self) -> usize {
        let _guard = self.context.unsealed_reclaim_lock.lock().await;
        // A round that released nothing last time waits: without this the next
        // tick walks the same hopeless candidates and pays one `list_indexes()`
        // per table, for ever.
        if monotonic_now_ms() < self.context.unsealed_backoff_until.load(Ordering::Relaxed) {
            return 0;
        }
        let chosen = self.choose_under_low();
        let dumped = self.dump_in_parallel(chosen).await;

        // Progress clears the gate; nothing released arms it for one tick. The
        // stamp is monotonic, not a commit ts: a failed round may not commit
        // anything, so a commit-ts deadline would only expire once an unrelated
        // statement advanced the clock.
        if dumped > 0 {
            self.context
                .unsealed_backoff_until
                .store(0, Ordering::Relaxed);
        } else {
            let wait = std::time::Duration::from_millis(TICK_MS);
            self.context
                .unsealed_backoff_until
                .store(monotonic_deadline(wait), Ordering::Relaxed);
        }
        dumped
    }

    /// The tables this pressure round dumps: largest first, until what the
    /// process would be left holding fits under the low watermark.
    ///
    /// Serial, and the only serial step: a sort plus a subtraction over numbers
    /// already collected, against the parallel `dump_table` calls that follow.
    ///
    /// # Why `remaining` starts from the process, not the ledger
    ///
    /// The stopping point is compared against `memory_low()`, a share of the
    /// **process's** ceiling - and admission (`admit_statement`) refuses writes
    /// from the same process figure. So the round has to answer "how much will
    /// the process hold afterwards", not "how much of the ledger is left".
    ///
    /// It used to add up the ledger instead, and that deadlocks a workload whose
    /// process sits far above its ledger. Measured on the S scenario: the ledger
    /// was 538 MiB against a 717 MiB low watermark while the process held 933
    /// MiB, so the first check `remaining <= low` was true, the round chose
    /// nothing, nothing was ever dumped, the ledger could not fall, and
    /// admission refused every write for ever. "reclaim dump" did not appear
    /// once in 248 rounds.
    ///
    /// The gap between the two figures is memory no dump can reach (allocator
    /// overhead, decoded structures, the result cache). Starting from the process
    /// is still the right direction for this decision: if that residue alone
    /// exceeds the watermark, the round dumps every eligible table and the next
    /// pass reports "nothing left to release", which is the truth.
    ///
    /// # What is subtracted
    ///
    /// Only tables the round may actually visit. A backed-off table's bytes stay
    /// in `remaining` - it is skipped, not freed - so a round with a failing
    /// table selects every healthy one rather than stopping early. That is the
    /// safe direction: it dumps more, not less.
    fn choose_under_low(&self) -> Vec<String> {
        let all = self.unsealed_table_stats();
        if all.is_empty() {
            return Vec::new();
        }
        let mut stats: Vec<TableStat> = all
            .into_iter()
            .filter(|stat| self.reclaim_candidate_eligible(stat))
            .collect();
        if stats.is_empty() {
            return Vec::new();
        }
        stats.sort_by(|a, b| {
            b.unsealed_bytes
                .cmp(&a.unsealed_bytes)
                .then_with(|| a.key.cmp(&b.key))
        });
        self.log_reclaim_plan(&stats);

        let low = self.memory_low();
        // What the process holds now, less what each chosen dump would release.
        //
        // `low == 0` (no ceiling, or a ceiling so small the watermark rounds to
        // zero) selects every eligible table, because `remaining` cannot be
        // below it. That is the previous behaviour and the right one: a round
        // only runs when something asked for it, and "fit under zero" cannot be
        // met by leaving tables behind.
        //
        // A backed-off table's bytes are part of this figure and never leave it:
        // the loop only subtracts the tables it takes, so a skipped table's bytes
        // stay counted and the round keeps selecting healthy ones. That is the
        // direction to err in - it dumps more, not less.
        Self::select_under_low(&stats, self.memory_usage(), low)
    }

    /// The selection loop of [`Self::choose_under_low`], over an explicit
    /// starting figure.
    ///
    /// Split out so the watermark boundary can be tested directly: the engine
    /// entry starts from `memory_usage()`, which is never zero in a live
    /// process, so a `low == 0` case cannot arise there and a guard on it could
    /// not be observed through the public path.
    fn select_under_low(stats: &[TableStat], remaining: u64, low: u64) -> Vec<String> {
        let mut remaining = remaining;
        let mut chosen = Vec::new();
        for stat in stats {
            // `low == 0` must not stop the loop. `remaining` is a `u64` and
            // `saturating_sub` floors it at 0, so a candidate larger than what
            // is left drives it to 0 - and `0 <= 0` would then end the round
            // with eligible tables still unvisited, the opposite of what "fit
            // under zero" means. The bound is only meaningful above zero.
            if low != 0 && remaining <= low {
                break;
            }
            remaining = remaining.saturating_sub(stat.unsealed_bytes);
            chosen.push(stat.key.clone());
        }
        chosen
    }

    /// [`Self::select_under_low`] for a test that drives the loop with an
    /// explicit starting figure.
    #[cfg(test)]
    pub(crate) fn select_under_low_for_test(
        stats: &[TableStat],
        remaining: u64,
        low: u64,
    ) -> Vec<String> {
        Self::select_under_low(stats, remaining, low)
    }

    /// [`Self::choose_under_low`], for a test that asserts the selection directly
    /// instead of inferring it from what ended up dumped.
    #[cfg(test)]
    pub(crate) fn choose_under_low_for_test(&self) -> Vec<String> {
        self.choose_under_low()
    }

    /// Dumps `keys` concurrently, **at most two per runtime worker**, and
    /// returns how many released anything.
    ///
    /// It used to be unbounded. The reason given was that every wait inside
    /// `dump_table` is an `.await`, so a queued table costs a future rather
    /// than a thread. That is true of the *waits*, and not of the work: each
    /// dump hands its block write and its index seal to the blocking pool, and
    /// the task that awaits a pool job still has to be polled for that job's
    /// result to be taken. Past the point where every worker can keep one dump
    /// moving, an extra one does not finish sooner - it holds its table's rows
    /// in memory while it queues.
    ///
    /// Two per worker rather than one: a dump spends part of its life waiting
    /// on its pool job, and during that wait its worker is free to poll another
    /// dump. One per worker would leave that gap unused; two keeps it filled
    /// without letting the queue outrun the pool.
    ///
    /// Measured on the S scenario, the unbounded version peaked at 2082 MiB
    /// against a 1 GiB ceiling while sealing 2950 indexes.
    async fn dump_in_parallel(&self, keys: Vec<String>) -> usize {
        if keys.is_empty() {
            return 0;
        }
        // `map_async`'s body must be `'static`, so it carries an `Arc<Engine>`
        // rather than borrowing `self`. An engine without a self-handle (some
        // embedded and test paths) falls back to a serial loop, the same choice
        // `run_commit_bottom` makes when there is no bottom pool.
        let Some(engine) = self.engine_handle() else {
            let mut dumped = 0;
            for key in &keys {
                if self.dump_table(key).await {
                    dumped += 1;
                }
            }
            return dumped;
        };
        // Two dumps per worker. A dump is not pure CPU: its block write and its
        // index seal go to the blocking pool, so while one dump's job runs the
        // worker that handed it over is free to poll another. Two per worker
        // keeps a worker busy through that hand-off without letting the queue
        // grow past what the pool can drain - each queued dump still holds its
        // table's rows, which is the memory the cap exists to bound.
        let workers = (2 * crate::scheduler::scheduler().workers())
            .min(keys.len())
            .max(1);
        let results = crate::fanout::map_async(keys, workers, move |key: String| {
            let engine = std::sync::Arc::clone(&engine);
            async move { Ok(engine.dump_table(&key).await) }
        })
        .await
        .unwrap_or_default();
        results.into_iter().filter(|released| *released).count()
    }

    /// The tables a checkpoint should dump: every one holding unsealed data.
    ///
    /// Separate from [`Self::reclaim_unsealed_memory`] because the checkpoint has
    /// already taken `flush_lock` for writing by the time its mirror is done, and
    /// must release it before any dump runs (`dump_index_transaction` takes the
    /// same lock for reading, and the guard is not re-entrant).
    pub(crate) fn tables_with_unsealed(&self) -> Vec<String> {
        self.unsealed_table_stats()
            .into_iter()
            .map(|stat| stat.key)
            .collect()
    }

    /// Dumps every table in `keys` concurrently. Used by the checkpoint, which
    /// picks its set differently from a pressure round but dumps it the same way.
    pub(crate) async fn dump_all_in_parallel(&self, keys: Vec<String>) -> usize {
        self.dump_in_parallel(keys).await
    }

    /// Arms the test-only concurrency probe: `(in flight, peak)`.
    #[cfg(test)]
    pub(crate) fn set_dump_probe(
        &self,
        live: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        peak: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        *self.context.dump_probe.lock().unwrap() = Some((live, peak));
    }

    /// Counts one dump in the concurrency probe for as long as the guard lives.
    #[cfg(test)]
    fn dump_probe_guard(&self) -> Option<DumpProbeGuard> {
        let (live, peak) = self.context.dump_probe.lock().unwrap().clone()?;
        let now = live.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        Some(DumpProbeGuard { live })
    }

    /// How long a failed table waits before it is a candidate again.
    ///
    /// Duration, not commit ts: the per-table backoff has the same problem the
    /// round's gate has - a table whose dump keeps failing may never see a
    /// commit, so a commit-ts deadline would only expire when some unrelated
    /// statement advanced the clock, instead of on time.
    fn table_backoff(&self, failures: u32) -> std::time::Duration {
        // One tick is the base; `2^failures` stretches it, and the cap at 2^6
        // keeps the wait finite. The floor is the tick because a drain only runs
        // on one, so a shorter deadline could not be observed anyway.
        let base = TICK_MS;
        std::time::Duration::from_millis(base.saturating_mul(1u64 << failures.min(6)))
    }

    /// Whether a table should enter this round's candidate set.
    pub(crate) fn reclaim_candidate_eligible(&self, stat: &TableStat) -> bool {
        // A staging `IMPORT` is not a reason to skip the table. Its rows are
        // committed (the import commits before it stages), and `dump_table`
        // writes only at or below `reclaim_bound_ts`, so the dump takes the
        // settled part and leaves the tail. What a staging import *does* block
        // is the index seal, and `dump_index_transaction` checks that itself -
        // twice, the second time under `flush_lock`. Excluding the table here
        // only kept its memory resident for the whole import.
        //
        // There is no footprint test to make: `unsealed_table_stats` only
        // returns tables that hold unsealed bytes, so the set is already right.
        if stat.dump_failures == 0 {
            return true;
        }
        // No stamp means no attempt was recorded, so there is nothing to wait
        // for. Only reachable when the counter outlives its stamp (a table entry
        // rebuilt from the catalog); waiting from process start would keep the
        // table in memory for a failure this process never had.
        if stat.last_attempt_ts == 0 {
            return true;
        }
        // The table's own backoff. `last_attempt_ts` is a monotonic millisecond
        // stamp, so this fires on time on a failing server; the commit ts stays
        // in `age_ms`, where its meaning is "how long since the table last
        // changed" and a restart cannot reset it.
        let wait = self.table_backoff(stat.dump_failures).as_millis() as u64;
        monotonic_now_ms().saturating_sub(stat.last_attempt_ts) >= wait
    }

    /// One info line describing the round it is about to run.
    ///
    /// What it reports is what the outcome can be checked against: the process's
    /// resident split **now**, the ordered table list with each table's unsealed
    /// bytes and the ordering key, and the stopping point this order implies.
    /// Without it a reclaim decision is only visible as an RSS curve, which
    /// cannot say which table paid.
    fn log_reclaim_plan(&self, stats: &[TableStat]) {
        let before = crate::engine::state::process_rss_split();
        // What the allocator thinks it holds, beside the process's own figure.
        // `resident - allocated` is memory the engine freed and the allocator
        // kept: neither in our ledgers nor in the mappings, so it is the one
        // part of RSS a reclaim decision could not previously see.
        //
        // All zero under mimalloc, which cannot report it (see
        // `alloc-mimalloc`); a profiling build links `alloc-jemalloc` and gets
        // real numbers here.
        let alloc = storage::allocator_stats();
        // **The ledger has one name.** It used to be `unsealed` on a table,
        // `total_bytes` as the round's sum and `ledger` in the breakdown - three
        // spellings of one quantity, which read as three different figures and
        // made a reader check every one before trusting the comparison against
        // `low_watermark`. `row_buffer` + `index_tails` is its **decomposition**,
        // not a second measurement, so only the parts are reported.
        let unsealed_bytes: u64 = stats.iter().map(|s| s.unsealed_bytes).sum();
        let resident_total: u64 = stats.iter().map(|s| s.mapped_resident).sum();
        let extent_total: u64 = stats.iter().map(|s| s.mapped_extent).sum();
        // **One record per round.** The per-table list used to be a line each,
        // which made a 16-table round 20 log lines and a 10 000-table round
        // unreadable. The same data belongs in one object: `fields.tables` is an
        // array a query can filter (`jq 'select(.fields.planned > 419430400)'`),
        // and the cap is a count rather than a set of omitted lines.
        //
        // Capped because a wide round would otherwise carry a 10 000-element
        // array on every tick; `tables_shown` and `tables_total` say exactly how
        // much was dropped.
        const PLAN_DETAIL: usize = 32;
        let mut table_rows = Vec::with_capacity(stats.len().min(PLAN_DETAIL));
        for stat in stats.iter().take(PLAN_DETAIL) {
            // Both mapping figures, because they diverge and each alone reads
            // as a bug: `mapped_resident` is the part of `RssFile` the table
            // owns (usually zero for a read-only mapping), `mapped_extent` is
            // the address space it covers (what unmapping gives back).
            table_rows.push(common::log::json_object(&[
                ("table", &common::log::json_string(&stat.key)),
                ("unsealed_bytes", &stat.unsealed_bytes.to_string()),
                ("mapped_resident", &stat.mapped_resident.to_string()),
                ("mapped_extent", &stat.mapped_extent.to_string()),
            ]));
        }
        let tables_json = common::log::json_array(&table_rows);
        common::log_info!(
            "reclaim plan: {} table(s) hold unsealed data, total={}; now {}",
            stats.len(),
            human_bytes(unsealed_bytes),
            before;
            tables = common::log::FieldValue::raw(&tables_json),
            tables_total = stats.len() as u64,
            tables_shown = table_rows.len() as u64,
            unsealed_bytes = unsealed_bytes,
            mapped_resident = resident_total,
            mapped_extent = extent_total,
            low_watermark = self.memory_low(),
            vm_rss = before.vm_rss,
            rss_anon = before.rss_anon,
            rss_file = before.rss_file,
            // The ledger's decomposition. Together they sum to `unsealed_bytes`;
            // neither is a separate measurement of it.
            row_buffer = self.row_buffer_bytes(),
            index_tails = self.memindex_bytes() as u64,
            decoded_blocks = self.decoded_block_bytes(),
            decoded_chunks = self.decoded_chunk_bytes(),
            decoded_ivf = self.decoded_ivf_bytes(),
            // The allocator's own account. `allocator_retained` is the part
            // freed by the engine and held for reuse; `allocator_unreturned` is
            // `resident - allocated`, the whole gap between what is live and
            // what the process pays for.
            allocator_allocated = alloc.allocated,
            allocator_resident = alloc.resident,
            allocator_retained = alloc.retained,
            allocator_unreturned = alloc.resident.saturating_sub(alloc.allocated),
        );
    }

    /// Every table holding unsealed memory, as a round sees it.
    ///
    /// One `tables` critical section. Index tails are read through the atomic
    /// marks rather than each index's own lock - see
    /// [`crate::engine::state::TableEntry::unsealed_marks`].
    ///
    /// **Only tables with unsealed bytes.** A table whose rows are all on disk
    /// but whose blocks are still mapped is *not* a candidate: releasing those
    /// mappings belongs to the governor (`memory.rs`), which decides from the
    /// process's watermarks and bounds the work by `want`. Including them here
    /// would make the dump path responsible for a lever it does not pull.
    pub(crate) fn unsealed_table_stats(&self) -> Vec<TableStat> {
        // The mapping snapshot, taken **outside** the `tables` lock: it walks the
        // mapping registry, and the catalog lookups below take their own locks.
        // Holding `tables` through both would put three locks in a chain for a
        // figure that is only ever reported.
        let mapped_resident = storage::mapped::mapped_resident_by_table();
        let mapped_extent = storage::mapped::mapped_extent_by_table();
        struct Snapshot {
            key: String,
            pending: usize,
            patches: crate::blocks::PatchHandle,
            memindex_bytes: usize,
            marks: usize,
            last_attempt_ts: u64,
            dump_failures: u32,
        }
        // Snapshot everything that lives under `tables` and release it before
        // touching journal locks, catalog lookups or mapping tables.
        let snapshots: Vec<Snapshot> = {
            let tables = self.tables.lock().unwrap();
            tables
                .iter()
                .map(|(key, entry)| Snapshot {
                    key: key.clone(),
                    pending: entry.pending_unsealed_bytes(),
                    patches: std::sync::Arc::clone(&entry.patches),
                    memindex_bytes: entry.memindex_bytes,
                    marks: entry
                        .unsealed_marks
                        .values()
                        .map(|mark| mark.load(Ordering::Relaxed) as usize)
                        .sum(),
                    last_attempt_ts: entry.last_attempt_ts,
                    dump_failures: entry.dump_failures,
                })
                .collect()
        };
        snapshots
            .into_iter()
            .filter_map(|s| {
                let patch_bytes = s.patches.read().map(|journal| journal.bytes()).unwrap_or(0);
                let base = s.pending.saturating_add(patch_bytes);
                if base.saturating_add(s.memindex_bytes) == 0 && s.marks == 0 {
                    return None;
                }
                let memindex = if s.marks > 0 {
                    // The cached figure is what ordering uses; fall back to the
                    // mark count when the cache has not caught up (a
                    // `CREATE INDEX` never refreshes it).
                    s.memindex_bytes.max(s.marks)
                } else {
                    s.memindex_bytes
                };
                // The mapping registry keys by catalog table id (`tbl_<id>` in the
                // data path), and the catalog answers from its in-memory table
                // cache, so this is a hash lookup rather than a store read.
                let table_id = self
                    .storage
                    .catalog
                    .get_table_by_name(&s.key)
                    .ok()
                    .flatten()
                    .map(|meta| meta.id);
                let resident = table_id
                    .and_then(|id| mapped_resident.get(&id).copied())
                    .unwrap_or(0);
                let extent = table_id
                    .and_then(|id| mapped_extent.get(&id).copied())
                    .unwrap_or(0);
                Some(TableStat {
                    key: s.key,
                    unsealed_bytes: base.saturating_add(memindex) as u64,
                    mapped_resident: resident,
                    mapped_extent: extent,
                    last_attempt_ts: s.last_attempt_ts,
                    dump_failures: s.dump_failures,
                })
            })
            .collect()
    }

    /// Whether one table has anything the loop could release: buffered rows or a
    /// non-zero index mark.
    pub(crate) fn table_has_unsealed(&self, key: &str) -> bool {
        let (pending, patches, marks_nonempty) = {
            let tables = self.tables.lock().unwrap();
            let Some(entry) = tables.get(key) else {
                return false;
            };
            (
                entry.pending_unsealed_bytes(),
                std::sync::Arc::clone(&entry.patches),
                !entry.unsealed_marks_are_empty(),
            )
        };
        let patch_bytes = patches.read().map(|journal| journal.bytes()).unwrap_or(0);
        pending.saturating_add(patch_bytes) > 0 || marks_nonempty
    }

    /// Dumps one table's unsealed data. Returns whether it released anything.
    ///
    /// **Two phases, and the order matters.** The block write needs the table's
    /// bottom gate and the index dump needs `flush_lock`; the checkpoint takes
    /// `flush_lock` and *then* the gate (`admin.rs` -> `flush_table`). Doing both
    /// in one bottom half would make this thread hold the gate while waiting for
    /// `flush_lock` - the reverse of the checkpoint's order - which parks both
    /// without an error.
    ///
    /// The progress signal is [`Self::unsealed_live_of`] before and after:
    /// buffered rows plus the index bytes computed now. Neither is a cache, which
    /// matters because `memindex_bytes` is never refreshed by `CREATE INDEX` and
    /// would report "nothing released" for a table it just emptied.
    pub(crate) async fn dump_table(&self, key: &str) -> bool {
        // Test-only: count this dump in the concurrency probe. A serial loop and
        // a fan-out produce identical chunks, so this is the only way to assert
        // that the fan-out actually overlaps.
        #[cfg(test)]
        let _probe = self.dump_probe_guard();
        let before = self.unsealed_live_of(key);
        // How many indexes held a non-zero mark. A mark that clears is progress
        // even when the byte ledger does not move (an index `CREATE INDEX`
        // charged nothing), but only the **transition** counts: an index that
        // was already empty goes from zero to zero and proves nothing.
        let marks_before = self.nonzero_marks_of(key);
        // The process's resident split, taken so this table's dump can be
        // attributed: the round-level "before/after" in `reclaim result` is the
        // sum of many dumps and cannot say which one moved what.
        let rss_before = crate::engine::state::process_rss_split();
        // Phase 1: fold the buffered rows into the block files, under the gate.
        //
        // The bound is the table's own newest append ts, not `checkpoint_ts()`.
        // `checkpoint_ts()` is the last **completed** commit's ts, and the write
        // path calls this from inside the very commit that just allocated a
        // larger one - so a checkpoint bound would skip exactly the rows the
        // caller is trying to drain, and every write-triggered round would
        // report "released nothing" and back off. A batch of rows with
        // `ts <= latest append ts` is what this table owns; the gate we hold
        // keeps any later one from arriving while the write runs.
        let bound_ts = self.reclaim_bound_ts(key);
        // The gate is taken by the callee, which then runs the encode-and-write
        // on the blocking pool: the whole call is `.await`-shaped, so an
        // unbounded fan-out over tables (see `dump_in_parallel`) costs futures
        // rather than workers.
        // A failed block write is **not** progress, even when every index is
        // already empty: `drained` would otherwise report success, reset the
        // failure counter and bypass the backoff for a table whose rows are
        // still buffered.
        let wrote = match self.engine_handle() {
            Some(engine) => engine
                .write_blocks_bounded_locked_async(key, bound_ts)
                .await
                .is_ok(),
            // No self-handle (an engine not held in an `Arc`): no pool to hand
            // it to, and no way to build a `'static` job, so the write runs
            // here. It still needs the table's bottom gate - the contract of
            // `write_blocks_bounded_locked` - or an append of the same table
            // could reach the buffer while `bound_ts` is being applied.
            None => {
                let gate = self.bottom_gate(key);
                let _turn = gate.lock().await;
                self.write_blocks_bounded_locked(key, bound_ts).is_ok()
            }
        };
        // Phase 2: seal every index tail, with no gate held.
        self.dump_every_table_index(Some(key)).await;
        // Only this table's charge, not a full reconciliation: a round of many
        // dumps would otherwise walk every key (and read every index's state)
        // that many times. The checkpoint's `recompute_memindex_total` stays the
        // safety net for drift.
        self.refresh_memindex_charge(key);
        // **Reconcile every mark against what the index actually holds.**
        //
        // This cannot be left to the tail of `seal_index_tail` alone.
        // `dump_index_transaction` returns early when the tail is already empty
        // (`TailState::Empty` and nothing frozen/unpublished/uncovered), and
        // that early return is *exactly* the case where the mark has to be
        // cleared - so the one place that clears it is skipped. Measured on the
        // M scenario: 133 tables' first dump was a no-op and their ~23.8 MiB
        // residual stayed resident for the rest of the run, because their HNSW
        // capacity dump had already emptied the graph on a path that does not
        // reconcile.
        //
        // `drained` is "every index this table declares reported `Empty`",
        // recomputed against the live tail. It is no longer part of the
        // progress test (see below), but the reconciliation itself is: an
        // index whose tail is empty but whose mark is still raised must have
        // that mark cleared here, or the table stays a candidate for every
        // later round. Measured on the M scenario: 133 tables' first dump was
        // a no-op and their ~23.8 MiB residual stayed resident for the rest of
        // the run, because their HNSW capacity dump had already emptied the
        // graph on a path that does not reconcile.
        let indexes = self
            .storage
            .catalog
            .indexes_of_table(key)
            .unwrap_or_default();
        for im in &indexes {
            self.sync_unsealed_mark(key, im);
        }
        // **The mark count is the progress `drained` cannot give.** An index
        // that was *already* `Empty` reports `Empty` again, and a successful
        // block write can still return without having moved a row (its
        // "the files are already the newest copy" early return). Either alone
        // proves nothing, and together they used to make an idle table look
        // like a dump that worked: the failure counter reset and the backoff
        // never armed, so a table whose rows were stuck was retried every tick.
        // Only a mark that went from non-zero to zero, or a byte ledger that
        // actually shrank, is progress.
        let marks_after = self.nonzero_marks_of(key);
        let marks_drained = marks_after < marks_before;

        // **No allocator trim here.** It is a synchronous walk of every arena,
        // and it belongs to the caller's serial tail rather than to each
        // concurrent dump: run from here it would enter `mi_collect`'s global
        // lock once per table and serialise the fan-out (`memory.rs` and
        // `checkpoint` each call `trim_allocator_async` once, after their dumps).

        let after = self.unsealed_live_of(key);
        let bytes_released = after < before;
        // Progress is **only** one of two observable changes: the byte ledger
        // shrank, or a mark that was set is now clear **and** phase 1 wrote
        // what it was handed. `drained` alone cannot join the test - an
        // already-empty index reports `Empty` again and the block writer's
        // "already newest" early return still counts as success, so the pair
        // was true for a dump that did nothing at all. That let an idle table
        // reset its failure counter every tick and never back off
        // (`an_idle_dump_is_not_progress`), and a failing write on an
        // already-empty table look healthy (`a_failed_block_write_...`).
        let released = bytes_released || (marks_drained && wrote);
        // What this one table's dump actually did, in the same terms the plan
        // used: its own ledgers and the process's resident split. A dump that
        // reports `released` but leaves RSS unchanged is either the allocator
        // holding the arenas or the pages being page cache rather than heap -
        // and the split tells which, because only `Anon` is the allocator.
        let rss_after = crate::engine::state::process_rss_split();
        common::log_info!(
            "reclaim dump: {key} unsealed {} -> {} (released={released}); \
             RssAnon {} -> {} ({}), RssFile {} -> {}",
            human_bytes(before as u64),
            human_bytes(after as u64),
            human_bytes(rss_before.rss_anon),
            human_bytes(rss_after.rss_anon),
            if rss_after.rss_anon <= rss_before.rss_anon {
                format!("-{}", human_bytes(rss_before.rss_anon - rss_after.rss_anon))
            } else {
                format!("+{}", human_bytes(rss_after.rss_anon - rss_before.rss_anon))
            },
            human_bytes(rss_before.rss_file),
            human_bytes(rss_after.rss_file);
            table = common::log::FieldValue::string(key),
            unsealed_before = before as u64,
            unsealed_after = after as u64,
            released = released,
            rss_anon_before = rss_before.rss_anon,
            rss_anon_after = rss_after.rss_anon,
            rss_file_before = rss_before.rss_file,
            rss_file_after = rss_after.rss_file,
        );
        let still_unsealed = self.table_has_unsealed(key);
        if let Some(entry) = self.tables.lock().unwrap().get_mut(key) {
            if released {
                // Partial success must not be recorded as a failure: the next
                // round should come back to it, not back off from it.
                entry.last_attempt_ts = 0;
                entry.dump_failures = 0;
            } else {
                // A monotonic stamp: the per-table gate compares it against a
                // monotonic clock, so a failed dump retries when its wait is
                // over even if nothing commits in between.
                entry.last_attempt_ts = monotonic_now_ms();
                entry.dump_failures = entry.dump_failures.saturating_add(1);
            }
            let _ = still_unsealed;
        }
        released
    }

    /// The commit ts up to which this table's rows may be written out.
    ///
    /// `max(checkpoint_ts(), newest append ts)`. The first keeps the historical
    /// behaviour when the table has nothing newer; the second is what the write
    /// path needs, since it drains from inside a commit whose ts has not been
    /// published yet and would otherwise be excluded.
    fn reclaim_bound_ts(&self, key: &str) -> u64 {
        let newest = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(key)
                .and_then(|e| e.append_ts.as_ref().and_then(|ts| ts.last().copied()))
                .unwrap_or(0)
        };
        let patches = {
            let tables = self.tables.lock().unwrap();
            tables.get(key).map(|e| std::sync::Arc::clone(&e.patches))
        };
        let newest_patch = patches
            .map(|handle| handle.read().map(|journal| journal.max_ts()).unwrap_or(0))
            .unwrap_or(0);
        self.checkpoint_ts().max(newest).max(newest_patch)
    }

    /// `unsealed_bytes() + memindex_bytes_of(key)`, both read now.
    ///
    /// The plan calls this `unsealed_live`; the suffix is only there to keep it
    /// distinct from the `TableEntry` accessors it composes.
    fn unsealed_live_of(&self, key: &str) -> usize {
        let (pending, patches) = {
            let tables = self.tables.lock().unwrap();
            tables
                .get(key)
                .map(|e| {
                    (
                        e.pending_unsealed_bytes(),
                        std::sync::Arc::clone(&e.patches),
                    )
                })
                .unwrap_or((0, Default::default()))
        };
        let patch_bytes = patches.read().map(|journal| journal.bytes()).unwrap_or(0);
        pending
            .saturating_add(patch_bytes)
            .saturating_add(self.memindex_bytes_of(key))
    }

    /// [`Self::unsealed_live_of`] for a test that asserts the byte figure did
    /// **not** move while the dump still counted as progress.
    #[cfg(test)]
    pub(crate) fn unsealed_live_of_for_test(&self, key: &str) -> usize {
        self.unsealed_live_of(key)
    }

    /// The number of this table's non-zero index marks, read now.
    fn nonzero_marks_of(&self, key: &str) -> usize {
        let tables = self.tables.lock().unwrap();
        tables
            .get(key)
            .map(|e| e.nonzero_unsealed_marks())
            .unwrap_or(0)
    }
}
