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

//! Restart / checkpoint ("compaction") invariants (plan §6 Gate C).
//!
//! A checkpoint truncates the WAL once every mutation is durable in the KV
//! base. Recovery must then still reconstruct the full state, and mutations
//! made after recovery must themselves survive a further restart.

// The restart test drives concurrent writers on the test's own runtime.
#![allow(clippy::disallowed_methods)]

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;

use executor::{Engine, QueryResult};
use storage::WalManager;

async fn count(e: &Engine) -> i64 {
    let rs = e.execute("SELECT COUNT(*) FROM t;").await.unwrap();
    match &rs[0] {
        QueryResult::Rows { rows, .. } => rows.row(0).unwrap()[0].to_slt_string().parse().unwrap(),
        other => panic!("expected rows, got {other:?}"),
    }
}

async fn open(dir: &std::path::Path) -> Engine {
    Engine::open_async(dir, executor::EngineOptions::default())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_table_creation_preserves_ids_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut ids = std::collections::HashSet::new();
    {
        let engine = Arc::new(open(dir.path()).await);
        let mut tasks = Vec::new();
        for index in 0..64 {
            let engine = Arc::clone(&engine);
            tasks.push(tokio::spawn(async move {
                engine
                    .execute(&format!("CREATE TABLE tab_{index} (id INT)"))
                    .await
                    .unwrap()
            }));
        }
        for task in tasks {
            let results = task.await.unwrap();
            let QueryResult::CreatedTable { id, .. } = &results[0] else {
                panic!("expected a created table");
            };
            assert!(ids.insert(*id), "duplicate table id {id}");
        }
        let mut duplicates = Vec::new();
        for _ in 0..8 {
            let engine = Arc::clone(&engine);
            duplicates.push(tokio::spawn(async move {
                engine.execute("CREATE TABLE shared (id INT)").await
            }));
        }
        let mut succeeded = 0;
        for task in duplicates {
            succeeded += usize::from(task.await.unwrap().is_ok());
        }
        assert_eq!(succeeded, 1);
        engine.flush().await.unwrap();
    }
    let engine = open(dir.path()).await;
    for index in 0..64 {
        assert!(engine.table_exists(&format!("tab_{index}")));
    }
    let results = engine
        .execute("CREATE TABLE after_restart (id INT)")
        .await
        .unwrap();
    let QueryResult::CreatedTable { id, .. } = &results[0] else {
        panic!("expected a created table");
    };
    assert!(!ids.contains(id), "table id {id} was reused after restart");
}

#[tokio::test]
async fn state_survives_restart_after_wal_truncation() {
    let dir = tempfile::tempdir().unwrap();
    {
        let e = open(dir.path()).await;
        e.execute("CREATE TABLE t (id INTEGER);").await.unwrap();
        e.execute("INSERT INTO t VALUES (1), (2);").await.unwrap();
        e.flush().await.unwrap();
    }
    // checkpoint: drop every WAL record (all durable in the KV base already)
    WalManager::truncate_up_to_ts(dir.path().join("wal").join("wal.log"), u64::MAX)
        .await
        .unwrap();

    // restart 1: the KV base alone reconstructs the state
    {
        let e = open(dir.path()).await;
        assert_eq!(count(&e).await, 2, "state lost after WAL truncation");
        // a mutation after recovery ...
        e.execute("INSERT INTO t VALUES (3);").await.unwrap();
        e.flush().await.unwrap();
    }
    // ... survives another restart
    {
        let e = open(dir.path()).await;
        assert_eq!(count(&e).await, 3, "post-recovery mutation lost");
    }
}

#[tokio::test]
async fn copy_replays_without_a_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("rows.csv");
    let jsonl = dir.path().join("rows.jsonl");
    std::fs::write(&csv, "1,alpha\n2,beta\n").unwrap();
    std::fs::write(&jsonl, "{\"id\":3,\"name\":\"gamma\"}\n").unwrap();
    {
        let e = open(dir.path()).await;
        e.execute("CREATE TABLE t (id INTEGER, name VARCHAR);")
            .await
            .unwrap();
        e.execute(&format!(
            "COPY t FROM '{}' WITH (FORMAT CSV);",
            csv.display()
        ))
        .await
        .unwrap();
        e.execute(&format!(
            "COPY t FROM '{}' WITH (FORMAT JSONL);",
            jsonl.display()
        ))
        .await
        .unwrap();
    }
    let e = open(dir.path()).await;
    assert_eq!(count(&e).await, 3);
    let result = e.execute("SELECT name FROM t ORDER BY id;").await.unwrap();
    let QueryResult::Rows { rows, .. } = &result[0] else {
        panic!("expected imported rows");
    };
    for (i, name) in ["alpha", "beta", "gamma"].into_iter().enumerate() {
        assert_eq!(rows.row(i).unwrap()[0].to_slt_string(), name);
    }
}

#[tokio::test]
async fn copy_with_a_block_write_error_keeps_the_import_out_of_the_wal() {
    let dir = tempfile::tempdir().unwrap();
    let e = open(dir.path()).await;
    e.execute("CREATE TABLE t (id INTEGER);").await.unwrap();
    let blocked = dir.path().join("data/db_1/tbl_0");
    std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    std::fs::write(&blocked, b"not a table directory").unwrap();

    let csv = dir.path().join("rows.csv");
    std::fs::write(&csv, "1\n").unwrap();
    let result = e
        .execute(&format!(
            "COPY t FROM '{}' WITH (FORMAT CSV);",
            csv.display()
        ))
        .await;
    assert!(
        matches!(result, Err(common::Error::Io { .. })),
        "{result:?}"
    );
    let wal = WalManager::read_all(dir.path().join("wal/wal.log"))
        .await
        .unwrap();
    assert!(wal.iter().any(|entry| entry
        .cmds
        .iter()
        .any(|cmd| { matches!(cmd, storage::WalCmd::CreateTable { .. }) })));
    assert!(wal.iter().all(|entry| entry
        .cmds
        .iter()
        .all(|cmd| { !matches!(cmd, storage::WalCmd::Import { .. }) })));
    std::fs::remove_file(&blocked).unwrap();
    assert_eq!(count(&e).await, 0);
    e.execute(&format!(
        "COPY t FROM '{}' WITH (FORMAT CSV);",
        csv.display()
    ))
    .await
    .unwrap();
    assert_eq!(count(&e).await, 1);
}

#[tokio::test]
async fn compaction_survives_wal_replay() {
    // Compaction renumbers rows. The renumbering must be WAL-visible: replay
    // used to re-create the old positions and resurrect rows deleted before
    // the compact.
    let dir = tempfile::tempdir().unwrap();
    {
        let e = open(dir.path()).await;
        e.execute("CREATE TABLE t (id INTEGER);").await.unwrap();
        e.execute("INSERT INTO t VALUES (1),(2),(3),(4),(5),(6),(7),(8),(9),(10);")
            .await
            .unwrap();
        e.execute("DELETE FROM t WHERE id = 2;").await.unwrap();
        e.execute("DELETE FROM t WHERE id = 7;").await.unwrap();
        e.execute("COMPACT TABLE t;").await.unwrap();
        e.flush().await.unwrap();
        assert_eq!(count(&e).await, 8);
    }
    let e = open(dir.path()).await;
    assert_eq!(count(&e).await, 8, "replay resurrected rows compacted away");
}

#[tokio::test]
async fn deleting_the_wal_file_after_checkpoint_keeps_state() {
    let dir = tempfile::tempdir().unwrap();
    {
        let e = open(dir.path()).await;
        e.execute("CREATE TABLE t (id INTEGER);").await.unwrap();
        e.execute("INSERT INTO t VALUES (7);").await.unwrap();
        e.flush().await.unwrap();
    }
    std::fs::remove_file(dir.path().join("wal").join("wal.log")).unwrap();
    let e = open(dir.path()).await;
    assert_eq!(
        count(&e).await,
        1,
        "state lost when the compacted WAL is gone"
    );
}

/// A checkpoint taken **after a replay** must write the replayed rows into the
/// block files, not just the window the files already held.
///
/// The rows a crash leaves in the log are replayed into the append buffer at
/// open, so `count(*)` answers with them before any mirror runs. The mirror
/// still sizes its window from the segment map, which a directory loaded from
/// disk fills from the block `version` files - the rows *below* the replay. A
/// write bounded by that window leaves the replayed rows in the buffer while
/// the checkpoint claims their timestamp (`Engine::mirrored_ts`), and the next
/// `CLEANUP` prunes the segments that were their only copy.
#[tokio::test]
async fn a_checkpoint_after_a_replay_mirrors_the_replayed_rows() {
    let dir = tempfile::tempdir().unwrap();
    {
        let e = open(dir.path()).await;
        e.execute("CREATE TABLE t (id INTEGER);").await.unwrap();
        e.execute("INSERT INTO t VALUES (0), (1), (2);")
            .await
            .unwrap();
        e.flush().await.unwrap();
        // Five more rows, and no checkpoint: the state a `kill -9` leaves.
        e.execute("INSERT INTO t VALUES (3), (4), (5), (6), (7);")
            .await
            .unwrap();
    }
    {
        // The reopen replays the five rows into the buffer.
        let e = open(dir.path()).await;
        assert_eq!(count(&e).await, 8, "the replay itself lost a row");
        e.flush().await.unwrap();
        assert_eq!(
            e.segment_row_counts("t"),
            vec![(0u32, 8u64)],
            "the segment map stopped below the rows the replay put back"
        );
        e.cleanup().await.unwrap();
    }
    let e = open(dir.path()).await;
    assert_eq!(
        count(&e).await,
        8,
        "a cleanup pruned rows the checkpoint never mirrored"
    );
}

/// The `restart_test` shape: one directory, iteration after iteration. Each
/// round inserts 8192 rows per statement on one connection while a checkpoint
/// runs under it, then the process is "killed" (dropped without `close`), and
/// the next round must see every row a committed `INSERT` returned.
///
/// The two floors a reopen derives are not the same: the checkpoint frame
/// covers what the KV store holds (`synced`), the block mirror covers the rows
/// of a **bounded** range. A commit that lands while the mirror runs is in the
/// first and in no block, so its rows are only in the WAL - and a replay that
/// skips the segment because the frame covers it loses them. This is
/// `test_insert.py::test_insert_checkpoint`'s failure: `count(*)` one 8192-row
/// batch short after a restart (`163840 == 172032`).
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_after_a_racing_checkpoint_keeps_every_committed_row() {
    let dir = tempfile::tempdir().unwrap();
    {
        let e = open(dir.path()).await;
        e.execute("CREATE TABLE t (c1 INTEGER);").await.unwrap();
    }
    let mut total = 0i64;
    for round in 0..6u64 {
        let e = Arc::new(open(dir.path()).await);
        assert_eq!(
            count(&e).await,
            total,
            "round {round}: rows lost across the restart"
        );
        // A `CLEANUP` right after a replay, before the next mirror writes the
        // buffered rows anywhere: pruning the sealed segments by the checkpoint
        // frame alone loses the batch the crash left in the log.
        e.cleanup().await.unwrap();
        drop(e);
        let e = Arc::new(open(dir.path()).await);
        assert_eq!(
            count(&e).await,
            total,
            "round {round}: a cleanup pruned WAL the replay still needed"
        );
        let inserted = Arc::new(AtomicI64::new(0));
        {
            let stop = Arc::new(AtomicBool::new(false));
            let writer = {
                let e = Arc::clone(&e);
                let inserted = Arc::clone(&inserted);
                let stop = Arc::clone(&stop);
                tokio::spawn(async move {
                    let mut next = 0i64;
                    while !stop.load(Ordering::Relaxed) {
                        let values: Vec<String> =
                            (next..next + 8192).map(|i| format!("({i})")).collect();
                        if e.execute(&format!("INSERT INTO t VALUES {};", values.join(",")))
                            .await
                            .is_ok()
                        {
                            next += 8192;
                            inserted.fetch_add(8192, Ordering::Relaxed);
                        } else {
                            break;
                        }
                    }
                })
            };
            // Let a few batches land, then checkpoint underneath the writer -
            // `flush_data()` on the harness's second connection. The delay walks
            // so the checkpoint lands at a different point of a batch in every
            // round.
            tokio::time::sleep(std::time::Duration::from_millis(150 + 7 * round)).await;
            e.flush().await.unwrap();
            stop.store(true, Ordering::Relaxed);
            writer.await.unwrap();
        }
        let inserted = inserted.load(Ordering::Relaxed);
        assert_eq!(
            count(&e).await,
            total + inserted,
            "round {round}: rows lost by the checkpoint itself"
        );
        total += inserted;
        drop(e); // the kill: no checkpoint, no drain
    }
}
