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

use super::*;

/// Background `CleanupTask` (`src/storage/bg_task/bg_task.cppm:107-114`).
///
/// The trigger submits it once a transaction has committed since the last
/// cleanup ([`Engine::needs_cleanup`]); the task itself runs
/// [`Engine::cleanup`], which records the new timestamp. A failure is reported
/// rather than propagated: the reference calls `UnrecoverableError`, and the
/// port has no process-wide abort for a background task.
pub struct CleanupTask {
    pub(crate) engine: EngineRef,
}

/// Background `NotifyOptimizeTask` (`src/storage/bg_task/bg_task.cppm:136-143`),
/// the periodic index optimizer: `NewNotifyOptimize` runs
/// `txn->OptimizeAllIndexes()` (`optimization_process_impl.cpp:91-145`), which
/// [`Engine::optimize_indexes`] mirrors for the index mirrors it ports.
pub struct OptimizeTask {
    pub(crate) engine: EngineRef,
}

/// A spann segment the checkpoint declined to rebuild on its own thread.
///
/// The checkpoint publishes deltas, which is `O(new rows)`. A rebuild is
/// `O(rows · log(rows/max) · dims)` - minutes on a large segment - so the two
/// states that force one (a chain at the layer cap, or a segment whose
/// published chain is mostly dead rows) are handed here instead: the old chain
/// keeps answering until the new one is installed, and the checkpoint does not
/// stall. `publish_index_chunks_forced` is the rebuild, and it runs on the
/// blocking pool so a query keeps its runtime worker.
pub struct SpannRebuildTask {
    pub(crate) engine: EngineRef,
    pub(crate) table: String,
    pub(crate) table_id: u64,
    pub(crate) index: String,
    /// The dump timestamp the new chunk's records carry.
    pub(crate) ts: u64,
}

/// The reference's `PeriodicTriggerThread::Run`
/// (`periodic_trigger_thread_impl.cpp:49-74`): wake every second and fire each
/// trigger whose interval elapsed.
///
/// This is a **tokio task**, not a thread. Every step it performs is either an
/// `.await` (the checkpoint's WAL swap and block mirror) or a pure enqueue, so
/// the loop costs a future between ticks instead of a parked thread. The one
/// synchronous wait left is `notify_compact`, which walks the tables and takes
/// each one's compaction lock; it is called inside `block_in_place` so the
/// runtime worker it happens to run on hands its core to a replacement first.
///
/// The engine is upgraded per tick and dropped before the sleep, so the task
/// stops as soon as the last `Arc<Engine>` goes away instead of keeping the
/// engine alive through a strong handle.
pub(crate) fn trigger_loop(
    engine: EngineRef,
    checkpoint_interval: std::time::Duration,
    cleanup_interval: std::time::Duration,
    compact_interval: std::time::Duration,
    optimize_interval: std::time::Duration,
) -> Vec<tokio::task::JoinHandle<()>> {
    // **Five chains, not one.** Everything used to run in a single tick, so a
    // checkpoint that took two minutes also stopped the memory governor and the
    // WAL flush for two minutes - and a long reclaim stopped the checkpoint.
    // The steps fall into five groups by which lock they contend on:
    //
    //   storage: checkpoint. Owns `flush_lock` for writing for its publish step.
    //   wal:     `flush_per_second`'s timer. Takes `sync_lock` only, and must
    //            not share a chain with anything that can run for minutes: a
    //            checkpoint that holds `flush_lock` while it rewrites a block
    //            mirror would otherwise keep every commit of that window
    //            unsynced (`flush_wal_if_due` is the whole timer half - the
    //            commit path only syncs the first commit of each second).
    //   dump:    the seal of every table's unsealed data, after a checkpoint.
    //            Takes `flush_lock` for reading, and can take minutes - so it
    //            must share a chain with neither the checkpoint nor the WAL
    //            timer. It waits for a completed checkpoint on its own.
    //   memory:  the ceiling tick. Takes `flush_lock` for reading while dumping,
    //            plus `unsealed_reclaim_lock`.
    //   index:   compaction, which takes each table's gate.
    //
    // Two members of one group still serialise - that is real, they share a
    // lock - but a slow member of one group no longer starves another. Each
    // chain keeps its own cadence, so a chain that overruns its interval simply
    // runs late; it does not delay the others.
    let scheduler = crate::scheduler::scheduler();
    vec![
        scheduler.spawn_task(storage_chain(engine.clone(), checkpoint_interval)),
        scheduler.spawn_task(wal_chain(engine.clone())),
        scheduler.spawn_task(dump_chain(engine.clone())),
        scheduler.spawn_task(memory_chain(engine.clone())),
        scheduler.spawn_task(index_chain(
            engine,
            cleanup_interval,
            compact_interval,
            optimize_interval,
        )),
    ]
}

/// One tick of a chain, in milliseconds. Shared so the three chains stay in
/// step with each other and with the reference's one-second trigger.
const TICK: std::time::Duration = std::time::Duration::from_secs(1);

/// Seconds from a config value.
///
/// The map is seeded from `Config::config_values`, which renders intervals as
/// `"120s"` / `"1m"` (the spelling the file accepts), while `SET CONFIG`
/// stores whatever the client sent. A bare `parse::<u64>()` therefore failed on
/// every seeded value and the chain silently fell back to its `default` - which
/// for `compact_interval` is `0`, i.e. compaction off, while `SHOW CONFIGS`
/// reported the 120 s it could not parse.
pub(crate) fn interval_secs(value: &str) -> Option<u64> {
    let value = value.trim();
    let value = value.strip_prefix('+').unwrap_or(value);
    let (digits, unit) = match value.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((at, _)) => value.split_at(at),
        None => (value, ""),
    };
    let n: u64 = digits.parse().ok()?;
    let secs = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "s" | "sec" | "secs" | "second" | "seconds" => n,
        "m" | "min" | "mins" | "minute" | "minutes" => n.checked_mul(60)?,
        "h" | "hour" | "hours" => n.checked_mul(3600)?,
        _ => return None,
    };
    Some(secs)
}

/// The interval for `key`, from the live config (which a `SET` can change) or
/// the value resolved at start-up.
fn chain_interval(engine: &Engine, key: &str, default: std::time::Duration) -> std::time::Duration {
    engine
        .context
        .config
        .lock()
        .unwrap()
        .get(key)
        .and_then(|value| interval_secs(value))
        .map_or(default, std::time::Duration::from_secs)
}

/// The periodic checkpoint.
///
/// It is the one long step on this side of the engine, so it gets a chain of
/// its own: the WAL timer (`wal_chain`) and the dump (`dump_chain`) both take
/// locks a checkpoint holds, and minutes of block-mirror rewrite must not push
/// either past its deadline.
async fn storage_chain(engine: EngineRef, checkpoint_interval: std::time::Duration) {
    let mut last = std::time::Instant::now();
    loop {
        let Some(engine) = engine.upgrade().filter(|e| !*e.shutdown_requested.borrow()) else {
            return;
        };
        let interval = chain_interval(&engine, "checkpoint_interval", checkpoint_interval);
        if !interval.is_zero() && last.elapsed() >= interval {
            last = std::time::Instant::now();
            engine.checkpoint_wal_async().await;
            if engine.checkpoint().await.is_ok() {
                // Tells `dump_chain` that a checkpoint is ready to be followed.
                engine
                    .context
                    .checkpoints_completed
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        drop(engine);
        tokio::time::sleep(TICK).await;
    }
}

/// `flush_per_second`'s timer half.
///
/// The commit path syncs the first commit of each one-second window and returns
/// without syncing the rest, so a quiet window's last commit reaches the disk
/// only from here. That makes the interval a **durability** bound, not a
/// convenience: it must keep its cadence while a checkpoint rewrites a block
/// mirror or a dump seals a table, which is why it has its own chain. Sharing
/// the checkpoint's chain (the previous shape) left every commit of a
/// two-minute checkpoint unsynced for two minutes - exactly the window a crash
/// eats, and the case `a_wal_flush_is_not_blocked_by_a_checkpoint` pins.
async fn wal_chain(engine: EngineRef) {
    loop {
        let Some(engine) = engine.upgrade().filter(|e| !*e.shutdown_requested.borrow()) else {
            return;
        };
        if let Err(err) = engine.txn.flush_wal_if_due().await {
            common::log_warn!("wal flush_per_second: {err}");
        }
        drop(engine);
        tokio::time::sleep(TICK).await;
    }
}

/// Seals every table's unsealed data, once per completed checkpoint.
///
/// Its own chain for two reasons, both about what it would hold up: it takes
/// `flush_lock` for **reading**, which it cannot do while `storage_chain` holds
/// it for writing, and it can run for minutes, which would keep that chain's
/// `flush_per_second` timer from running - leaving every commit made during the
/// dump unsynced, exactly the window a crash eats.
///
/// It waits on `checkpoints_completed` rather than on an interval of its own, so
/// it follows a checkpoint instead of racing it, and a checkpoint that fails
/// (a read-only node) does not trigger a dump.
///
/// A checkpoint and a dump are independent transactions (blocks vs chunks), so
/// the split costs nothing in correctness. `FLUSH DATA` deliberately does not
/// dump at all: the reference's `PhysicalFlush` only checkpoints, which is why
/// `[storage] flush_dumps_mem_index` remains the sole switch for it and the
/// cross-engine byte tables keep matching.
async fn dump_chain(engine: EngineRef) {
    let mut seen = 0u64;
    loop {
        let Some(engine) = engine.upgrade().filter(|e| !*e.shutdown_requested.borrow()) else {
            return;
        };
        let done = engine
            .context
            .checkpoints_completed
            .load(std::sync::atomic::Ordering::Relaxed);
        if done != seen {
            seen = done;
            engine.dump_unsealed_all().await;
        }
        drop(engine);
        tokio::time::sleep(TICK).await;
    }
}

/// The memory governor: a decision every tick, a pass only when it is due.
///
/// `memory_tick` reclaims when `admit` left a request behind or a **live**
/// reading is over the high watermark, and returns immediately otherwise. A
/// read-only server that never crosses `high` therefore costs one `/proc`
/// read per tick, not a reclaim pass - and a statement that was itself over
/// `high` (but admitted) is what leaves that request.
///
/// The unsealed drain runs only under memory pressure (`reclaim_memory`), and
/// the bound on the restart gap is the periodic checkpoint's job, not this
/// chain's. A drain takes `flush_lock` for reading and writes blocks, so it
/// stays here rather than on the storage chain: a long drain delays neither the
/// WAL flush nor the ceiling check.
async fn memory_chain(engine: EngineRef) {
    loop {
        let Some(engine) = engine.upgrade().filter(|e| !*e.shutdown_requested.borrow()) else {
            return;
        };
        // One call: `memory_tick` runs the whole governor, and the unsealed
        // drain is the last step of that pass.
        engine.memory_tick().await;
        drop(engine);
        tokio::time::sleep(TICK).await;
    }
}

/// Compaction, optimization and cleanup.
///
/// The two that touch a table - compaction and optimizer submission - wait for
/// `Pressure::Ok`, which is the check this chain shares with the memory one
/// through `memory_pressure`'s cached verdict. Cleanup is a pure enqueue.
async fn index_chain(
    engine: EngineRef,
    cleanup_interval: std::time::Duration,
    compact_interval: std::time::Duration,
    optimize_interval: std::time::Duration,
) {
    let mut last_cleanup = std::time::Instant::now();
    let mut last_compact = std::time::Instant::now();
    let mut last_optimize = std::time::Instant::now();
    loop {
        let Some(engine) = engine.upgrade().filter(|e| !*e.shutdown_requested.borrow()) else {
            return;
        };
        let cleanup = chain_interval(&engine, "cleanup_interval", cleanup_interval);
        let compact = chain_interval(&engine, "compact_interval", compact_interval);
        let optimize = chain_interval(&engine, "optimize_interval", optimize_interval);
        if !optimize.is_zero()
            && last_optimize.elapsed() >= optimize
            && engine.memory_pressure() == crate::memory::Pressure::Ok
        {
            last_optimize = std::time::Instant::now();
            engine.submit_optimize_indexes();
        }
        if !compact.is_zero()
            && last_compact.elapsed() >= compact
            && engine.memory_pressure() == crate::memory::Pressure::Ok
        {
            last_compact = std::time::Instant::now();
            let _ = engine.notify_compact().await;
        }
        if !cleanup.is_zero() && last_cleanup.elapsed() >= cleanup && engine.needs_cleanup() {
            last_cleanup = std::time::Instant::now();
            engine.submit_cleanup();
        }
        if engine.has_spann_fixups() {
            let engine = engine.clone_owned();
            // The background chain has no statement and therefore no session or
            // read timestamp to carry: it runs on the engine's runtime but
            // outside any statement's scope, so the raw pool job is the whole
            // requirement.
            #[expect(
                clippy::disallowed_methods,
                reason = "background chain: no statement, so no session or read_ts to carry"
            )]
            let drain = tokio::task::spawn_blocking(move || {
                engine.spann_drain_fixups(crate::spann_mem::BACKGROUND_FIXUP_BUDGET)
            });
            let _ = drain.await;
        }
        drop(engine);
        tokio::time::sleep(TICK).await;
    }
}

#[cfg(test)]
mod tests {
    use super::{interval_secs, wal_chain};
    use crate::engine::state::Engine;

    /// The WAL timer is a chain of its own, so a checkpoint cannot starve it.
    ///
    /// This is the shape the previous layout broke: `flush_per_second` syncs
    /// only the first commit of each window, and the rest wait for
    /// `flush_wal_if_due`. With the timer behind the checkpoint on one chain, a
    /// two-minute checkpoint left two minutes of commits appended-only - the
    /// window a crash eats. Here a "checkpoint" holds `checkpoint_lock` for its
    /// whole duration (which is what `flush_storage` does) while `wal_chain`
    /// runs; the timer must still sync inside a couple of ticks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_wal_timer_runs_while_a_checkpoint_holds_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let e = std::sync::Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        e.execute("CREATE TABLE wq (id INT, body VARCHAR);")
            .await
            .unwrap();
        e.txn.set_wal_flush(txn::WalFlush::FlushPerSecond);
        // A window's first commit syncs, the next one inside it does not.
        e.txn.reset_sync_window();
        e.execute("INSERT INTO wq VALUES (0, 'alpha');")
            .await
            .unwrap();
        let synced_before = e.txn.wal_synced_ts();
        e.execute("INSERT INTO wq VALUES (1, 'beta');")
            .await
            .unwrap();
        assert!(
            e.txn.wal_appended_ts() > synced_before,
            "the commit inside the window is appended past the last sync"
        );

        // A checkpoint in progress: it holds `checkpoint_lock` for its whole
        // run, so anything sharing its chain would not run until it finished.
        let held = e.storage.checkpoint_lock.lock().await;
        let timer = crate::scheduler::scheduler().spawn_task(wal_chain(e.weak_ref()));
        // Two ticks is the timer's cadence plus slack; the point is that it runs
        // at all while the checkpoint is still holding its lock.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while e.txn.wal_synced_ts() < e.txn.wal_appended_ts() {
            assert!(
                std::time::Instant::now() < deadline,
                "the WAL timer did not run while a checkpoint held its lock"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        timer.abort();
        drop(held);
    }

    /// The config map is seeded from `Config::config_values`, which renders
    /// intervals with a unit suffix; `SET CONFIG` may store a bare number.
    /// Both spellings must resolve, or the chain quietly runs with its own
    /// default (compaction's is "off") while `SHOW CONFIGS` reports the value
    /// it failed to parse.
    #[test]
    fn config_intervals_are_read_in_both_spellings() {
        assert_eq!(interval_secs("120s"), Some(120));
        assert_eq!(interval_secs("120"), Some(120));
        assert_eq!(interval_secs("+120"), Some(120));
        assert_eq!(interval_secs("2m"), Some(120));
        assert_eq!(interval_secs("1h"), Some(3600));
        assert_eq!(interval_secs(" 30 "), Some(30));
        assert_eq!(interval_secs("0s"), Some(0));
        assert_eq!(interval_secs("off"), None);
        assert_eq!(interval_secs(""), None);
    }
}
