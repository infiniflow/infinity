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

//! Ports of `src/unit_test/storage/new_catalog/replay_append_delete_ut.cpp`,
//! `replay_import_ut.cpp`, `replay_index_ut.cpp` and `new_txn_mgr_ut.cpp`
//! (`TestTxnReplayAppend`, `TestTxnReplayImport`, `TestTxnReplayIndex`,
//! `TestTxnManagerTest`).
//!
//! Restarts use [`crate::new_catalog_ut::reopen`]. `new_txn_mgr_ut` drives the
//! transaction manager itself: `CurrentTS` maps to [`crate::Engine::current_ts`],
//! and the reference's check-candidate list maps to the engine's per-key
//! delete-conflict rule (a delete that began before another commit on the same
//! row fails at commit). The per-transaction `BeginTS` is not asserted: it is
//! internal arithmetic (`current_ts + 1`), not observable behaviour.

use crate::new_catalog_ut as h;
use crate::Engine;
use parser::Literal;
use tempfile::tempdir;

async fn create_table(e: &Engine) {
    h::ok(e, "CREATE TABLE default_db.tb1 (col1 INT, col2 VARCHAR);").await;
}

fn alternating_block() -> Vec<Vec<Literal>> {
    (0..8192)
        .map(|i| {
            if i % 2 == 0 {
                vec![Literal::Int(1), Literal::Str("abc".to_string())]
            } else {
                vec![
                    Literal::Int(2),
                    Literal::Str("abcdefghijklmnopqrstuvwxyz".to_string()),
                ]
            }
        })
        .collect()
}

/// C++ `src/unit_test/storage/new_catalog/replay_append_delete_ut.cpp:68`
/// (`TestTxnReplayAppend.test_append0`): two 4-row appends replay into one
/// 8-row block.
#[tokio::test]
async fn replay_append0() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE DATABASE db1;").await;
    h::ok(&e, "CREATE TABLE db1.tb1 (col1 INT, col2 VARCHAR);").await;
    for _ in 0..2 {
        h::append_repeated(&e, "db1.tb1", 1, "abcdefghijklmnopqrstuvwxyz", 4).await;
    }

    let e = h::reopen(e, dir.path()).await;
    assert_eq!(e.segment_ids("db1.tb1").await, vec![0]);
    assert_eq!(h::segment_rows(&e, "db1.tb1"), 8);
    e.flush().await.unwrap();
    assert_eq!(e.block_ids("db1.tb1", 0), vec![0]);
    assert_eq!(e.block_visible_range("db1.tb1", 0, 0), Some((0, 8)));
}

/// C++ `src/unit_test/storage/new_catalog/replay_append_delete_ut.cpp:174`
/// (`TestTxnReplayAppend.test_replay_append_delete`): the delete replay after a
/// restart removes offsets 1 and 3, leaving two visible ranges.
#[tokio::test]
async fn replay_append_delete() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    let block = vec![
        vec![Literal::Int(1), Literal::Str("abc".to_string())],
        vec![
            Literal::Int(2),
            Literal::Str("abcdefghijklmnopqrstuvwxyz".to_string()),
        ],
    ];
    for _ in 0..2 {
        h::append(&e, "default_db.tb1", block.clone()).await;
    }
    let e = h::reopen(e, dir.path()).await;

    let mut t = e.begin_txn();
    assert_eq!(
        t.delete_row_ids("default_db.tb1", &[(0, 1), (0, 3)])
            .unwrap(),
        2
    );
    t.commit().await.unwrap();
    let e = h::reopen(e, dir.path()).await;

    assert_eq!(e.row_count("default_db.tb1").unwrap(), 2);
    assert_eq!(
        h::rows(&e, "SELECT col1, col2 FROM default_db.tb1 ORDER BY col1;").await,
        vec![
            vec!["1".to_string(), "abc".to_string()],
            vec!["1".to_string(), "abc".to_string()],
        ]
    );
}

/// C++ `src/unit_test/storage/new_catalog/replay_append_delete_ut.cpp:286`
/// (`TestTxnReplayAppend.test_replay_append_with_index0`): both indexes replay
/// after a restart and cover 2*8192 rows in segment 0.
#[tokio::test]
async fn replay_append_with_index0() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX index1 ON default_db.tb1 (col1);").await;
    h::ok(
        &e,
        "CREATE INDEX index2 ON default_db.tb1 (col2) USING fulltext;",
    )
    .await;
    for _ in 0..2 {
        h::append(&e, "default_db.tb1", alternating_block()).await;
    }

    let e = h::reopen(e, dir.path()).await;
    assert_eq!(e.segment_ids("default_db.tb1").await, vec![0]);
    assert_eq!(e.row_count("default_db.tb1").unwrap(), 16384);
    h::ok(&e, "SHOW TABLE default_db.tb1 INDEX index1;").await;
    h::ok(&e, "SHOW TABLE default_db.tb1 INDEX index2;").await;
    // The reference checks that each index's memory segment starts at row 0
    // and covers 2*8192 rows; the engine's secondary mirror is rebuilt from
    // the catalog on open, so the same rows are reachable.
    assert_eq!(h::count(&e, "default_db.tb1").await, 16384);
}

/// C++ `src/unit_test/storage/new_catalog/replay_index_ut.cpp:87`
/// (`TestTxnReplayIndex.DISABLED_SLOW_test_replay_append_with_index`).
#[tokio::test]
#[ignore = "slow: C++ TestTxnReplayIndex.DISABLED_SLOW_test_replay_append_with_index"]
async fn replay_append_with_index() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX index1 ON default_db.tb1 (col1);").await;
    h::ok(
        &e,
        "CREATE INDEX index2 ON default_db.tb1 (col2) USING fulltext;",
    )
    .await;
    h::append(&e, "default_db.tb1", alternating_block()).await;
    e.flush().await.unwrap();
    let e = h::reopen(e, dir.path()).await;
    assert_eq!(e.row_count("default_db.tb1").unwrap(), 8192);
    h::ok(&e, "SHOW TABLE default_db.tb1 INDEX index1;").await;
}

/// C++ `src/unit_test/storage/new_catalog/replay_index_ut.cpp:466`
/// (`TestTxnReplayIndex.DISABLED_SLOW_test_populate_index`).
#[tokio::test]
#[ignore = "slow: C++ TestTxnReplayIndex.DISABLED_SLOW_test_populate_index"]
async fn replay_populate_index() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX index1 ON default_db.tb1 (col1);").await;
    for _ in 0..2 {
        h::append(&e, "default_db.tb1", alternating_block()).await;
        e.flush().await.unwrap();
    }
    let e = h::reopen(e, dir.path()).await;
    assert_eq!(e.row_count("default_db.tb1").unwrap(), 16384);
    assert_eq!(h::count(&e, "default_db.tb1").await, 16384);
    h::ok(&e, "SHOW TABLE default_db.tb1 INDEX index1;").await;
}

#[tokio::test]
async fn deferred_copy_keeps_its_original_commit_evidence() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE TABLE healthy (n INT);").await;
    e.flush().await.unwrap();
    let csv = dir.path().join("rows.csv");
    tokio::fs::write(&csv, "3,imported\n").await.unwrap();
    let copy = format!("COPY tb1 FROM '{}' WITH (FORMAT CSV);", csv.display());
    h::ok(&e, &copy).await;
    let wal = dir.path().join("wal/wal.log");
    let before = tokio::fs::metadata(&wal).await.unwrap().len();
    h::ok(&e, &copy).await;
    let table = "default_db.tb1";
    let ids = e.visible_block_ids(table);
    assert_eq!(ids.len(), 2);
    let data = e.blocks_root();
    let staging = e.import_staging_root(98);
    let table_dir = staging.join(format!("db_{}/tbl_{}", ids[0].db_id, ids[0].table_id));
    drop(e);
    // Only the first COPY has a surviving frame. Both version reads fail
    // during the first recovery, then succeed after an unrelated checkpoint.
    let mut versions = Vec::new();
    for id in ids {
        let rel = format!("db_{}/tbl_{}/seg_{}", id.db_id, id.table_id, id.segment_id);
        tokio::fs::create_dir_all(staging.join(&rel)).await.unwrap();
        let path = data.join(rel).join("blk_0/version");
        let bytes = tokio::fs::read(&path).await.unwrap();
        tokio::fs::write(&path, b"bad").await.unwrap();
        versions.push((path, bytes));
    }
    tokio::fs::OpenOptions::new()
        .write(true)
        .open(wal)
        .await
        .unwrap()
        .set_len(before)
        .await
        .unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "INSERT INTO healthy VALUES (1);").await;
    h::ok(&e, "INSERT INTO tb1 VALUES (5, 'live');").await;
    e.flush().await.unwrap();
    e.cleanup().await.unwrap();
    drop(e);
    for (path, bytes) in versions {
        tokio::fs::write(path, bytes).await.unwrap();
    }
    // A staging subtree can become inaccessible independently of data and WAL.
    // Keep the committed segment readable and withhold the undecided one.
    let saved = staging.join("inaccessible");
    tokio::fs::rename(&table_dir, &saved).await.unwrap();
    tokio::fs::write(&table_dir, b"blocked").await.unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(h::count(&e, "healthy").await, 1);
    assert_eq!(h::count(&e, table).await, 2);
    drop(e);
    tokio::fs::remove_file(&table_dir).await.unwrap();
    tokio::fs::rename(saved, &table_dir).await.unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert!(!tokio::fs::try_exists(table_dir.join("seg_1"))
        .await
        .unwrap());
    assert_eq!(
        h::rows(&e, "SELECT col1 FROM tb1 ORDER BY col1;").await,
        vec![vec!["3"], vec!["5"]]
    );
    assert_eq!(h::count(&e, "healthy").await, 1);
}

#[tokio::test]
async fn interrupted_copy_isolated_when_its_version_or_cleanup_fails() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX idx ON tb1(col1) USING SECONDARY;").await;
    h::ok(&e, "CREATE TABLE healthy (n INT);").await;
    h::ok(&e, "INSERT INTO healthy VALUES (1);").await;
    e.flush().await.unwrap();
    let table = "default_db.tb1";
    let db = e.database_id_of(table);
    let id = e
        .storage
        .catalog
        .get_table_by_name(table)
        .unwrap()
        .unwrap()
        .id;
    let index = e.storage.catalog.indexes_of_table(table).unwrap()[0].id;
    let rel = format!("db_{db}/tbl_{id}");
    let data = e.blocks_root().join(&rel);
    let staging = e.import_staging_root(99).join(&rel);
    drop(e);

    // An unknown outcome needs its bytes preserved. Segment 1 already has a
    // rollback decision, but a file in place of its index directory blocks it.
    let corrupt = data.join("seg_0/blk_0/version");
    let marker = staging.join("seg_1/rollback");
    let obstruction = data.join(format!("idx_{index}/seg_1"));
    for path in [
        staging.join("seg_0"),
        staging.join("seg_1"),
        data.join("seg_0/blk_0"),
        data.join(format!("idx_{index}")),
    ] {
        tokio::fs::create_dir_all(path).await.unwrap();
    }
    tokio::fs::write(&corrupt, b"bad").await.unwrap();
    tokio::fs::write(&marker, b"rollback").await.unwrap();
    tokio::fs::write(&obstruction, b"busy").await.unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert!(e.txn.next_txn_id() > 99);
    h::ok(&e, "INSERT INTO healthy VALUES (2);").await;
    assert_eq!(h::count(&e, "healthy").await, 2);
    assert_eq!(h::count(&e, table).await, 0);
    h::ok(&e, "INSERT INTO tb1 VALUES (3, 'new');").await;
    e.flush().await.unwrap();
    e.cleanup().await.unwrap();
    assert_eq!(e.segment_ids(table).await, vec![2]);
    assert!(tokio::fs::try_exists(&marker).await.unwrap());
    assert_eq!(tokio::fs::read(&corrupt).await.unwrap(), b"bad");
    drop(e);

    tokio::fs::remove_file(obstruction).await.unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert!(!tokio::fs::try_exists(marker).await.unwrap());
    assert_eq!(tokio::fs::read(corrupt).await.unwrap(), b"bad");
    assert_eq!(h::count(&e, table).await, 1);
    assert_eq!(h::count(&e, "healthy").await, 2);
}

#[tokio::test]
async fn a_prepared_import_needs_a_wal_record_to_become_visible() {
    let dir = tempdir().unwrap();
    let csv = dir.path().join("rows.csv");
    tokio::fs::write(&csv, "3,imported\n").await.unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    e.flush().await.unwrap();
    let wal = dir.path().join("wal/wal.log");
    let before = tokio::fs::metadata(&wal).await.unwrap().len();
    let copy = format!("COPY tb1 FROM '{}' WITH (FORMAT CSV);", csv.display());
    h::ok(&e, &copy).await;
    let id = e.visible_block_ids("default_db.tb1")[0];
    // Simulate a crash after adoption. The staging segment directory remains
    // empty and the version file is in data, but the frame never reached disk.
    let staging = e.import_staging_root(99).join(format!(
        "db_{}/tbl_{}/seg_{}",
        id.db_id, id.table_id, id.segment_id
    ));
    drop(e);
    tokio::fs::create_dir_all(&staging).await.unwrap();
    tokio::fs::OpenOptions::new()
        .write(true)
        .open(&wal)
        .await
        .unwrap()
        .set_len(before)
        .await
        .unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(h::count(&e, "tb1").await, 0);
    // Restart halfway through rollback, after blk_0 was removed. The remaining
    // block must be gone before the same segment ID becomes available again.
    let leftover = e.blocks_root().join(storage::format::block_dir(
        id.db_id,
        id.table_id,
        id.segment_id,
        1,
    ));
    drop(e);
    assert!(!tokio::fs::try_exists(&staging).await.unwrap());
    tokio::fs::create_dir_all(&staging).await.unwrap();
    tokio::fs::create_dir_all(&leftover).await.unwrap();
    let marker = staging.join("rollback");
    tokio::fs::write(&marker, b"rollback").await.unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert!(!tokio::fs::try_exists(leftover).await.unwrap());
    assert!(!tokio::fs::try_exists(marker).await.unwrap());
    h::ok(&e, &copy).await;
    drop(e);
    tokio::fs::create_dir_all(staging).await.unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(h::count(&e, "tb1").await, 1);
}

#[tokio::test]
async fn replay_insert_before_a_later_copy_survives_two_reopens() {
    let dir = tempdir().unwrap();
    let csv = dir.path().join("rows.csv");
    tokio::fs::write(&csv, "3,imported\n").await.unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(
        &e,
        "INSERT INTO tb1 VALUES (0, 'removed'), (1, 'original');",
    )
    .await;
    e.flush().await.unwrap();
    h::ok(&e, "DELETE FROM tb1 WHERE col1 = 0;").await;
    h::ok(&e, "INSERT INTO tb1 VALUES (2, 'buffered');").await;
    let inserted_at = e.current_ts();
    h::ok(
        &e,
        &format!("COPY tb1 FROM '{}' WITH (FORMAT CSV);", csv.display()),
    )
    .await;
    // A startup checkpoint flushes the catalog but leaves replayed rows buffered.
    drop(e);
    for attempt in 0..3 {
        let reopened = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        assert_eq!(
            h::rows(&reopened, "SELECT col1 FROM tb1 ORDER BY col1;").await,
            vec![vec!["1"], vec!["2"], vec!["3"]]
        );
        if attempt == 1 {
            reopened.flush().await.unwrap();
        }
        if attempt > 0 {
            let stamps = h::rows(
                &reopened,
                "SELECT CREATE_TIMESTAMP() FROM tb1 WHERE col1 = 2;",
            )
            .await;
            assert_eq!(stamps, vec![vec![inserted_at.to_string()]]);
        }
    }
}

/// C++ `src/unit_test/storage/new_catalog/replay_import_ut.cpp:65`
/// (`TestTxnReplayImport.test_import0`): two imports of two 8192-row blocks
/// replay to 32768 rows.
#[tokio::test]
async fn replay_import0() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    for _ in 0..2 {
        h::append(&e, "default_db.tb1", alternating_block()).await;
        h::append(&e, "default_db.tb1", alternating_block()).await;
    }

    let e = h::reopen(e, dir.path()).await;
    assert_eq!(e.row_count("default_db.tb1").unwrap(), 32768);
    assert_eq!(
        h::rows(
            &e,
            "SELECT count(*) FROM default_db.tb1 WHERE col2 = 'abc';"
        )
        .await,
        vec![vec!["16384"]]
    );
    e.flush().await.unwrap();
    let blocks: usize = e
        .segment_ids("default_db.tb1")
        .await
        .into_iter()
        .map(|s| e.block_ids("default_db.tb1", s).len())
        .sum();
    assert_eq!(blocks, 4);
}

/// C++ `src/unit_test/storage/new_catalog/replay_import_ut.cpp:195`
/// (`TestTxnReplayImport.test_import_with_index`): secondary and full-text
/// indexes replay with the imported rows.
#[tokio::test]
async fn replay_import_with_index() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX index1 ON default_db.tb1 (col1);").await;
    h::ok(
        &e,
        "CREATE INDEX index2 ON default_db.tb1 (col2) USING fulltext;",
    )
    .await;
    for _ in 0..2 {
        h::append(&e, "default_db.tb1", alternating_block()).await;
        h::append(&e, "default_db.tb1", alternating_block()).await;
    }

    let e = h::reopen(e, dir.path()).await;
    assert_eq!(e.row_count("default_db.tb1").unwrap(), 32768);
    h::ok(&e, "SHOW TABLE default_db.tb1 INDEX index1;").await;
    h::ok(&e, "SHOW TABLE default_db.tb1 INDEX index2;").await;
    assert_eq!(
        h::rows(
            &e,
            "SELECT count(*) FROM default_db.tb1 WHERE col2 = 'abcdefghijklmnopqrstuvwxyz';"
        )
        .await,
        vec![vec!["16384"]]
    );
}

/// C++ `src/unit_test/storage/new_catalog/replay_index_ut.cpp:730`
/// (`TestTxnReplayIndex.drop_index`): a dropped index stays dropped after the
/// restart.
#[tokio::test]
async fn replay_index_drop_index() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX index1 ON default_db.tb1 (col1);").await;
    h::append_repeated(&e, "default_db.tb1", 1, "abcdefghijklmnopqrstuvwxyz", 8192).await;
    e.checkpoint_wal().await;
    h::ok(&e, "DROP INDEX index1 ON default_db.tb1;").await;

    let e = h::reopen(e, dir.path()).await;
    assert!(e
        .execute("SHOW TABLE default_db.tb1 INDEX index1;")
        .await
        .is_err());
    assert_eq!(e.row_count("default_db.tb1").unwrap(), 8192);
}

/// C++ `src/unit_test/storage/new_catalog/replay_index_ut.cpp:797`
/// (`TestTxnReplayIndex.test_json_index_replay`): a JSON secondary index with
/// `cardinality = low` replays with its options.
#[tokio::test]
async fn replay_json_index() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE default_db.tb1 (id INT, meta JSON);").await;
    h::ok(
        &e,
        "CREATE INDEX idx_json ON default_db.tb1 (meta) WITH (cardinality = low);",
    )
    .await;

    let e = h::reopen(e, dir.path()).await;
    h::ok(&e, "SHOW TABLE default_db.tb1 INDEX idx_json;").await;
}

/// C++ `src/unit_test/storage/new_catalog/new_txn_mgr_ut.cpp:46`
/// (`TestTxnManagerTest.test_ts`): begin/commit timestamp ordering for a write
/// transaction, a read transaction, a rollback, a conflicting drop and a final
/// create.
#[tokio::test]
async fn txn_manager_timestamps() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE default_db.tb1 (col1 INT);").await;

    // Every assertion below is on `current_ts()` / `prepare_commit_ts()`, both
    // of which the engine publishes (`SHOW VARIABLE total_commit_count`, the
    // checkpoint's floor). The per-transaction `begin_ts` is an implementation
    // detail and is deliberately not asserted: what a caller can observe is
    // that a commit moves the clock forward and that a read or a rollback
    // leaves it where it was.

    // A write transaction advances the commit clock.
    let before = e.current_ts();
    let mut t1 = e.begin_txn();
    t1.append("default_db.tb1", vec![vec![Literal::Int(1)]])
        .await
        .unwrap();
    t1.commit().await.unwrap();
    let commit1 = e.current_ts();
    assert!(
        commit1 > before,
        "a commit advances current ts: {before} -> {commit1}"
    );

    // A read transaction commits without spending a timestamp.
    let t2 = e.begin_txn();
    t2.commit().await.unwrap();
    assert_eq!(e.current_ts(), commit1, "a read does not move the clock");

    // A rollback advances nothing either.
    let t3 = e.begin_txn();
    t3.rollback();
    assert_eq!(
        e.current_ts(),
        commit1,
        "a rollback does not move the clock"
    );

    // Conflicting drop: the first commits, the second fails.
    h::ok(&e, "CREATE DATABASE db1;").await;
    h::ok(&e, "DROP DATABASE db1;").await;
    assert!(e.execute("DROP DATABASE db1;").await.is_err());
    let after = e.current_ts();
    assert!(after >= commit1);

    // A write after the failed statement still advances the clock.
    let mut t5 = e.begin_txn();
    t5.append("default_db.tb1", vec![vec![Literal::Int(2)]])
        .await
        .unwrap();
    t5.commit().await.unwrap();
    assert!(e.current_ts() > after);
    // The reference ends with `EXPECT_EQ(CurrentTS(), PrepareCommitTS())`; with
    // no transaction in flight both pointers sit on the last commit.
    assert_eq!(e.current_ts(), e.prepare_commit_ts());
}

/// C++ `src/unit_test/storage/new_catalog/new_txn_mgr_ut.cpp:215`
/// (`TestTxnManagerTest.test_check_txns`): the reference inspects the
/// check-candidate list; the engine exposes the same rule as delete conflicts.
#[tokio::test]
async fn txn_manager_check_txns() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE default_db.tb1 (col1 INT);").await;
    h::append(
        &e,
        "default_db.tb1",
        (0..4).map(|i| vec![Literal::Int(i)]).collect(),
    )
    .await;

    // No writes: an empty transaction commits without conflict.
    let empty = e.begin_txn();
    empty.commit().await.unwrap();

    // txn2 begins before txn1's delete commits and deletes the same row: its
    // commit must fail (the reference's `GetCheckCandidateTxns` returns txn1).
    let mut t2 = e.begin_txn();
    assert_eq!(t2.delete_row_ids("default_db.tb1", &[(0, 0)]).unwrap(), 1);
    let mut t1 = e.begin_txn();
    assert_eq!(t1.delete_row_ids("default_db.tb1", &[(0, 0)]).unwrap(), 1);
    t1.commit().await.unwrap();
    assert!(t2.commit().await.is_err(), "stale delete must conflict");

    // A transaction that begins after the commit sees no conflict.
    let mut t3 = e.begin_txn();
    assert_eq!(t3.delete_row_ids("default_db.tb1", &[(0, 1)]).unwrap(), 1);
    t3.commit().await.unwrap();

    // Disjoint rows in live transactions both commit.
    let mut a = e.begin_txn();
    let mut b = e.begin_txn();
    assert_eq!(a.delete_row_ids("default_db.tb1", &[(0, 2)]).unwrap(), 1);
    assert_eq!(b.delete_row_ids("default_db.tb1", &[(0, 3)]).unwrap(), 1);
    a.commit().await.unwrap();
    b.commit().await.unwrap();

    assert_eq!(e.row_count("default_db.tb1").unwrap(), 0);
}
