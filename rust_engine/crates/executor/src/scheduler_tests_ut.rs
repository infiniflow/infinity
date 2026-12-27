use super::*;

#[tokio::test]
async fn statement_read_reuses_the_rpc_id_and_keeps_it_for_fallback() {
    txn::with_pending_txn_value(Some(42), async {
        let id = scheduler()
            .spawn_statement_read(txn::take_current_pending_txn)
            .await;
        assert_eq!(id, Some(42));
        assert_eq!(txn::take_current_pending_txn(), Some(42));
    })
    .await;
    assert_eq!(
        scheduler()
            .spawn_statement_read(txn::take_current_pending_txn)
            .await,
        None
    );
}

/// The pool is process-wide, so fragments from different statements share
/// it instead of paying for threads of their own.
#[test]
fn the_pool_is_resident() {
    let first = scheduler() as *const TaskScheduler;
    let second = scheduler() as *const TaskScheduler;
    assert_eq!(first, second);
}

/// `parse_cpu_list` reads both the kernel's forms and rejects garbage.
#[test]
#[cfg(target_os = "linux")]
fn cpu_list_parses_ranges_and_singletons() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cpus");
    std::fs::write(&path, "0-7\n").unwrap();
    assert_eq!(
        parse_cpu_list(path.to_str().unwrap()),
        Some((0..=7).collect())
    );
    std::fs::write(&path, "0-3,8,10-11\n").unwrap();
    assert_eq!(
        parse_cpu_list(path.to_str().unwrap()),
        Some(vec![0, 1, 2, 3, 8, 10, 11])
    );
    std::fs::write(&path, "\n").unwrap();
    assert_eq!(parse_cpu_list(path.to_str().unwrap()), None);
    assert_eq!(parse_cpu_list("/nonexistent/cpus"), None);
}

/// Pinning the async workers to the P-cores is the default. A hybrid CPU
/// exposes `cpu_core` as a proper subset; without pinning, one query that
/// lands on an E-core stretches the client's wait and drops the throughput.
#[test]
#[cfg(target_os = "linux")]
fn p_cores_are_pinned_by_default() {
    let hybrid = std::path::Path::new("/sys/devices/cpu_core/cpus").exists()
        && parse_cpu_list("/sys/devices/cpu_core/cpus")
            .is_some_and(|cpus| cpus.len() < std::thread::available_parallelism().unwrap().get());
    if !hybrid {
        // A uniform machine has nothing to pin; the function must say so
        // rather than inventing a subset.
        assert_eq!(p_cores_to_pin(8), None);
        return;
    }
    // The environment is unset here on purpose: `INFINITY_PIN_PCORES` is
    // documented as an off switch, so its absence must mean "pin".
    assert!(
        std::env::var("INFINITY_PIN_PCORES").is_err(),
        "this test asserts the unset default"
    );
    let pinned = p_cores_to_pin(std::thread::available_parallelism().unwrap().get());
    assert!(pinned.is_some(), "P-core pinning must be on by default");
    assert!(
        pinned.unwrap().len() < std::thread::available_parallelism().unwrap().get(),
        "only the P-core subset is pinned"
    );
}

/// `block_on_runtime` must not be reachable from inside the runtime.
///
/// This is the rule the CLI's `serve_from_config` depends on: its last
/// statement parks the thread via `block_on_runtime`, so it must stay a
/// plain `fn`. Turning it into an `async fn` driven by another
/// `block_on_runtime` panicked inside tokio with "Cannot start a runtime
/// from within a runtime" - a crash that only showed up when the server
/// was actually started.
#[test]
#[should_panic(expected = "parks the calling thread in the engine's runtime")]
fn block_on_runtime_is_rejected_from_inside_the_runtime() {
    scheduler().block_on_runtime(async {
        // Now inside the runtime: the same call again is the misuse.
        scheduler().block_on_runtime(async {});
    });
}

/// `Engine::execute` is the async entry a wire handler awaits. It
/// must work on a spawned worker task (where `block_in_place` hands the
/// core away) and on a `current_thread` runtime (where the body goes to
/// `spawn_blocking`) - both shapes drive the statement's tokio channel
/// waits without panicking.
// A plain `#[test]`: the point of this case is the two runtimes it builds
// itself, and `open_blocking` asserts it is called off any runtime - which
// a `#[tokio::test]` would violate before the test body ran.
#[test]
fn execute_works_from_both_runtime_shapes() {
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    // This test's whole point is the two runtime shapes it builds itself,
    // so the engine opens on one of them rather than on a third.
    let engine = Arc::new(crate::Engine::open_blocking(dir.path(), Default::default()).unwrap());

    let sql = "CREATE TABLE t (id INT); INSERT INTO t VALUES (7);";
    let worker = Arc::clone(&engine);
    let multi = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    multi.block_on(async move {
        tokio::spawn(async move { worker.execute(sql).await.unwrap() })
            .await
            .unwrap();
    });

    let current = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    current.block_on(async { engine.execute("INSERT INTO t VALUES (8);").await.unwrap() });

    let mut total = 0;
    for result in current.block_on(async { engine.execute("SELECT id FROM t;").await.unwrap() }) {
        if let crate::QueryResult::Rows { rows, .. } = result {
            total += rows.len();
        }
    }
    assert_eq!(total, 2);
}

/// The shape the server needs: many statements in flight at once on a
/// runtime with **two** worker threads.
///
/// Each statement waits on the WAL writer, the row allocator and a bottom
/// half - a synchronous wait would park a worker per statement, so 64
/// concurrent requests on 2 workers would deadlock. Completing them all is
/// what proves the waits are `.await`s and the in-flight cost is a future,
/// not a thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_statements_in_flight_do_not_need_a_thread_each() {
    use std::sync::Arc;

    const REQUESTS: usize = 64;

    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        crate::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine
        .execute("CREATE TABLE t (id INT, name VARCHAR);")
        .await
        .unwrap();

    let mut tasks = Vec::with_capacity(REQUESTS);
    for i in 0..REQUESTS {
        let engine = Arc::clone(&engine);
        tasks.push(tokio::spawn(async move {
            let sql = format!("INSERT INTO t VALUES ({i}, 'v{i}');");
            engine.execute(&sql).await.unwrap();
            // A read on the same task keeps the scan path in the mix.
            engine.execute("SELECT count(*) FROM t;").await.unwrap();
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }

    assert_eq!(engine.row_count("default_db.t").unwrap(), REQUESTS);
}

/// `INSERT … SELECT` reads its source through the synchronous SELECT path
/// **on the statement's task**, and that path's exchange sink pulls its
/// tasklets' queues with a blocking wait. On a worker the wait must not be
/// `recv` (tokio panics: "Cannot block the current thread from within a
/// runtime"), or every such statement aborts its connection.
///
/// The source is several blocks wide so the projection is split into
/// tasklets and the sink really runs; the projection itself is constant
/// because the reference rejects a column reference in `INSERT … SELECT`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn insert_select_reads_its_source_on_a_worker() {
    use std::sync::Arc;

    const ROWS: usize = 3000;

    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        crate::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let values = (0..ROWS)
        .map(|i| format!("({i}, 'v{i}')"))
        .collect::<Vec<_>>()
        .join(", ");
    engine
        .execute(
            "CREATE TABLE src (id INT, name VARCHAR);\n\
                 CREATE TABLE dst (id INT, name VARCHAR);",
        )
        .await
        .unwrap();
    engine
        .execute(&format!("INSERT INTO src VALUES {values};"))
        .await
        .unwrap();

    let worker = Arc::clone(&engine);
    tokio::spawn(async move {
        worker
            .execute("INSERT INTO dst SELECT 7, 'x' FROM src;")
            .await
            .unwrap();
    })
    .await
    .unwrap();

    assert_eq!(engine.row_count("default_db.dst").unwrap(), ROWS);
}
