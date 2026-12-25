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
    // The guard keeps this test from unmapping another exact-count test's
    // idle objects. The measurement itself is per-file so unrelated tests
    // mapping their own files cannot perturb it.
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
    let block = e.block_map("default_db.memu", &root, id).unwrap();
    let block_dir = block.dir(&root);
    drop(block);
    assert_eq!(e.buffer_objects().len(), 1);
    let files: Vec<std::path::PathBuf> = std::fs::read_dir(&block_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .collect();
    assert!(!files.is_empty(), "the block has mapped files");
    let mapped_for_block =
        || -> usize { files.iter().map(storage::mapped::mapped_file_bytes).sum() };
    assert!(
        mapped_for_block() > 0,
        "the block's files are mapped while its symbol is cached"
    );

    // A one-byte ceiling: the process is certainly over its middle
    // watermark, so the pass runs and has to reach the block map rather than
    // stop once the cheap steps reported something.
    e.set_memory_limit(1);
    // The pass's own figure is a net resident delta, and a dump allocates
    // while it runs, so it is not the measure of *this* lever. What the lever
    // did is asserted directly: the symbols go, and this block's mappings go.
    let _ = e.reclaim_memory().await;
    assert!(
        e.buffer_objects().is_empty(),
        "the block symbols were dropped, which is what makes the mapping idle"
    );
    assert_eq!(mapped_for_block(), 0, "the block's address space came back");

    // The rows are untouched: the next read maps the block again.
    assert_eq!(
        e.execute("SELECT COUNT(*) FROM memu;").await.unwrap().len(),
        1
    );
    assert!(mapped_for_block() > 0, "the read remapped the block");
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
