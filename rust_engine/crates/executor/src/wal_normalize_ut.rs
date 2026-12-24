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

//! Typed-WAL canonicalization: legal implicit conversions must commit,
//! persist and replay from the same values, and an encoder failure must not
//! leave a partial DELETE-only / empty WAL frame.

use crate::new_catalog_ut as h;
use crate::Engine;
use expression::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use storage::wal_entry::{WalCmd, WalEntry, WalEntryIterator};
use tempfile::tempdir;

async fn wal_entries(dir: &Path) -> Vec<WalEntry> {
    let wal_dir = dir.join("wal");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&wal_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with("wal.log"))
                .unwrap_or(false)
        })
        .collect();
    files.sort_by_key(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.rsplit('.').next())
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(u64::MAX)
    });
    let mut out = Vec::new();
    for file in files {
        let Ok(mut it) = WalEntryIterator::make(&file, false).await else {
            continue;
        };
        while it.has_next() {
            let Some(entry) = it.next() else { break };
            out.push(entry);
        }
    }
    out
}

fn sorted_rows(rows: &[(usize, Vec<Value>)]) -> Vec<Vec<Value>> {
    let mut out: Vec<Vec<Value>> = rows.iter().map(|(_, row)| row.clone()).collect();
    out.sort_by_key(|row| match row.first() {
        Some(Value::Int(v)) => *v,
        _ => i64::MIN,
    });
    out
}

async fn rows_of(e: &Engine) -> Vec<Vec<Value>> {
    let rows = e
        .try_rows("default_db.t")
        .await
        .unwrap()
        .expect("table rows");
    sorted_rows(&rows)
}

async fn assert_expected(e: &Engine, expected: &[Vec<Value>]) {
    assert_eq!(rows_of(e).await, expected);
}

/// Runs setup + target write on two separate directories:
/// one goes through a normal checkpoint (Block persistence), the other only
/// syncs WAL and reopens without any checkpoint (simulated crash recovery).
async fn check_memory_block_wal(setup: &[&str], target: &str, expected: &[Vec<Value>]) {
    // Normal Block persistence path.
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    for sql in setup {
        h::ok(&e, sql).await;
    }
    e.flush().await.unwrap();
    h::ok(&e, target).await;
    assert_expected(&e, expected).await; // memory visible
    e.flush().await.unwrap();
    assert_expected(&e, expected).await; // normal Block persistence

    // WAL-only crash path (no Checkpoint after target write).
    let dir2 = tempdir().unwrap();
    let e2 = Engine::open_async(dir2.path(), Default::default())
        .await
        .unwrap();
    for sql in setup {
        h::ok(&e2, sql).await;
    }
    e2.flush().await.unwrap();
    h::ok(&e2, target).await;
    e2.txn.sync_wal().await.unwrap();
    assert_expected(&e2, expected).await; // memory visible before crash
    drop(e2);
    let e2 = Engine::open_async(dir2.path(), Default::default())
        .await
        .unwrap();
    assert_expected(&e2, expected).await; // recovered from WAL only
}

#[tokio::test]
async fn implicit_int_and_double_string_insert_paths_agree() {
    check_memory_block_wal(
        &[
            "CREATE TABLE t (id INT, score DOUBLE, content VARCHAR);",
            "INSERT INTO t VALUES (1, 1.5, 'seed');",
        ],
        "INSERT INTO t (id, score, content) VALUES ('7', '2.5', 'target');",
        &[
            vec![Value::Int(1), Value::Float(1.5), Value::Str("seed".into())],
            vec![
                Value::Int(7),
                Value::Float(2.5),
                Value::Str("target".into()),
            ],
        ],
    )
    .await;
}

#[tokio::test]
async fn implicit_double_string_insert_paths_agree() {
    check_memory_block_wal(
        &[
            "CREATE TABLE t (id INT, score DOUBLE);",
            "INSERT INTO t VALUES (1, 1.25);",
        ],
        "INSERT INTO t (id, score) VALUES (7, '0.12345678901234568');",
        &[
            vec![Value::Int(1), Value::Float(1.25)],
            vec![Value::Int(7), Value::Float(0.12345678901234568)],
        ],
    )
    .await;
}

#[tokio::test]
async fn update_to_string_value_keeps_memory_block_and_wal_consistent() {
    check_memory_block_wal(
        &[
            "CREATE TABLE t (id INT, content VARCHAR);",
            "INSERT INTO t VALUES (1, 'seed');",
        ],
        "UPDATE t SET id = '7', content = 'updated' WHERE id = 1;",
        &[vec![Value::Int(7), Value::Str("updated".into())]],
    )
    .await;
}

#[tokio::test]
async fn varchar_null_and_literal_null_stay_distinct() {
    let expected = vec![
        vec![Value::Int(1), Value::Null],
        vec![Value::Int(2), Value::Str("null".into())],
    ];
    check_memory_block_wal(
        &["CREATE TABLE t (id INT, content VARCHAR);"],
        "INSERT INTO t VALUES (1, NULL), (2, 'null');",
        &expected,
    )
    .await;

    // Also verify UPDATE assignments keep the distinction in memory, Block and WAL.
    let updated = vec![
        vec![Value::Int(1), Value::Str("null".into())],
        vec![Value::Int(2), Value::Null],
    ];
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE t (id INT, content VARCHAR);").await;
    h::ok(&e, "INSERT INTO t VALUES (1, 'x'), (2, 'y');").await;
    e.flush().await.unwrap();
    h::ok(&e, "UPDATE t SET content = 'null' WHERE id = 1;").await;
    h::ok(&e, "UPDATE t SET content = NULL WHERE id = 2;").await;
    assert_expected(&e, &updated).await;
    e.flush().await.unwrap();
    assert_expected(&e, &updated).await;

    let dir2 = tempdir().unwrap();
    let e2 = Engine::open_async(dir2.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e2, "CREATE TABLE t (id INT, content VARCHAR);").await;
    h::ok(&e2, "INSERT INTO t VALUES (1, 'x'), (2, 'y');").await;
    e2.flush().await.unwrap();
    h::ok(&e2, "UPDATE t SET content = 'null' WHERE id = 1;").await;
    h::ok(&e2, "UPDATE t SET content = NULL WHERE id = 2;").await;
    e2.txn.sync_wal().await.unwrap();
    drop(e2);
    let e2 = Engine::open_async(dir2.path(), Default::default())
        .await
        .unwrap();
    assert_expected(&e2, &updated).await;
}

#[tokio::test]
async fn narrow_integer_boundaries_are_preserved() {
    check_memory_block_wal(
        &["CREATE TABLE t (id TINYINT, s SMALLINT, i INT, b BIGINT);"],
        "INSERT INTO t VALUES ('-128', '-32768', '-2147483648', '-9223372036854775808'), \
         ('127', '32767', '2147483647', '9223372036854775807');",
        &[
            vec![
                Value::Int(-128),
                Value::Int(-32768),
                Value::Int(-2147483648),
                Value::Int(i64::MIN),
            ],
            vec![
                Value::Int(127),
                Value::Int(32767),
                Value::Int(2147483647),
                Value::Int(i64::MAX),
            ],
        ],
    )
    .await;
}

#[tokio::test]
async fn double_precision_survives_string_insert_and_recovery() {
    let exact = 0.12345678901234568_f64;
    assert_ne!(exact, f64::from(exact as f32));
    check_memory_block_wal(
        &["CREATE TABLE t (id INT, score DOUBLE);"],
        "INSERT INTO t VALUES (1, '0.12345678901234568');",
        &[vec![Value::Int(1), Value::Float(exact)]],
    )
    .await;
}

#[tokio::test]
async fn insert_wal_frame_has_table_id_range_and_exact_rows() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(
        &e,
        "CREATE TABLE t (id INT, score DOUBLE, content VARCHAR);",
    )
    .await;
    h::ok(&e, "INSERT INTO t VALUES (1, 1.5, 'seed');").await;
    e.flush().await.unwrap();
    h::ok(&e, "INSERT INTO t VALUES ('7', '2.5', 'wal row');").await;
    e.txn.sync_wal().await.unwrap();
    let table_id = e.table_ident("default_db.t").unwrap().unwrap().1;
    let rows = e.try_rows("default_db.t").await.unwrap().unwrap();
    let new_seq = rows
        .iter()
        .find(|(_, row)| row[0] == Value::Int(7))
        .map(|(seq, _)| *seq as u64)
        .expect("new row");
    let entries = wal_entries(dir.path()).await;
    let append = entries
        .iter()
        .rev()
        .flat_map(|entry| entry.cmds.iter().rev())
        .find_map(|cmd| match cmd {
            WalCmd::Append {
                db_name,
                table_name,
                table_id: id,
                row_ranges,
                block,
                ..
            } if table_name == "t" => Some((db_name, id, row_ranges, block)),
            _ => None,
        })
        .expect("typed Append frame");
    assert_eq!(append.0, "default_db");
    assert_eq!(append.1, &table_id);
    assert_eq!(append.2.len(), 1);
    assert_eq!(append.2[0].0.to_u64(), new_seq);
    assert_eq!(append.2[0].1, 1);
    assert_eq!(append.3.len(), 3);
    let data = storage::wal::block::to_data_block(append.3).expect("decode WAL rows");
    assert_eq!(data.row_count(), 1);
    assert_eq!(
        data.get_value(0, 0),
        Some(storage::data_block::BlockValue::Int32(7))
    );
    assert_eq!(
        data.get_value(1, 0),
        Some(storage::data_block::BlockValue::Double(2.5))
    );
    assert_eq!(
        data.get_value(2, 0),
        Some(storage::data_block::BlockValue::Str("wal row".into()))
    );
}

#[tokio::test]
async fn update_wal_frame_is_atomic_delete_plus_append() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE t (id INT, content VARCHAR);").await;
    h::ok(&e, "INSERT INTO t VALUES (1, 'old');").await;
    e.flush().await.unwrap();
    let old_seq = e.try_rows("default_db.t").await.unwrap().unwrap()[0].0 as u64;
    h::ok(&e, "UPDATE t SET id = '7', content = 'new' WHERE id = 1;").await;
    e.txn.sync_wal().await.unwrap();
    let table_id = e.table_ident("default_db.t").unwrap().unwrap().1;
    let rows = e.try_rows("default_db.t").await.unwrap().unwrap();
    assert_eq!(rows.len(), 1);
    let new_seq = rows[0].0 as u64;
    assert_eq!(rows[0].1, vec![Value::Int(7), Value::Str("new".into())]);
    let entries = wal_entries(dir.path()).await;
    let frame = entries
        .iter()
        .rev()
        .find(|entry| {
            entry
                .cmds
                .iter()
                .any(|cmd| matches!(cmd, WalCmd::Delete { .. }))
        })
        .expect("update frame");
    assert_eq!(
        frame.cmds.len(),
        2,
        "update frame must hold delete + append"
    );
    let WalCmd::Delete {
        row_ids,
        table_id: del_tid,
        ..
    } = &frame.cmds[0]
    else {
        panic!("expected DeleteV2 first");
    };
    assert_eq!(del_tid, &table_id);
    assert_eq!(
        row_ids.iter().map(|id| id.to_u64()).collect::<Vec<_>>(),
        vec![old_seq]
    );
    let WalCmd::Append {
        table_id: app_tid,
        row_ranges,
        block,
        ..
    } = &frame.cmds[1]
    else {
        panic!("expected AppendV2 second");
    };
    assert_eq!(app_tid, &table_id);
    assert_eq!(row_ranges[0].0.to_u64(), new_seq);
    assert_eq!(row_ranges[0].1, 1);
    let data = storage::wal::block::to_data_block(block).expect("decode WAL rows");
    assert_eq!(data.row_count(), 1);
    assert_eq!(
        data.get_value(0, 0),
        Some(storage::data_block::BlockValue::Int32(7))
    );
    assert_eq!(
        data.get_value(1, 0),
        Some(storage::data_block::BlockValue::Str("new".into()))
    );

    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_expected(&e, &[vec![Value::Int(7), Value::Str("new".into())]]).await;
}

#[tokio::test]
async fn typed_encoder_failure_rejects_before_commit_and_preserves_rows() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE t (id INT, content VARCHAR);").await;
    h::ok(&e, "INSERT INTO t VALUES (1, 'old'), (2, 'keep');").await;
    e.flush().await.unwrap();
    let before_rows = rows_of(&e).await;
    let before_wal = wal_entries(dir.path()).await.len();

    // Inject failure in UPDATE: reject before commit_rewritten_rows, so the
    // old row is not deleted and no delete/append frame is written.
    e.force_typed_wal_failure.store(true, Ordering::SeqCst);
    let err = e
        .execute("UPDATE t SET content = 'should-not-commit' WHERE id = 1;")
        .await
        .expect_err("injected typed WAL failure must reject UPDATE");
    assert!(err.to_string().contains("typed WAL encoder"), "{err}");
    assert!(!e.force_typed_wal_failure.load(Ordering::SeqCst));
    assert_eq!(rows_of(&e).await, before_rows);
    assert_eq!(wal_entries(dir.path()).await.len(), before_wal);

    // Inject failure in INSERT: reject before row-id allocation / WAL commit.
    e.force_typed_wal_failure.store(true, Ordering::SeqCst);
    let err = e
        .execute("INSERT INTO t VALUES (3, 'should-not-commit');")
        .await
        .expect_err("injected typed WAL failure must reject INSERT");
    assert!(err.to_string().contains("typed WAL encoder"), "{err}");
    assert!(!e.force_typed_wal_failure.load(Ordering::SeqCst));
    assert_eq!(rows_of(&e).await, before_rows);
    assert_eq!(wal_entries(dir.path()).await.len(), before_wal);

    // The engine remains usable and the next write commits normally.
    h::ok(&e, "UPDATE t SET content = 'committed' WHERE id = 1;").await;
    assert_eq!(
        rows_of(&e).await,
        vec![
            vec![Value::Int(1), Value::Str("committed".into())],
            vec![Value::Int(2), Value::Str("keep".into())],
        ]
    );

    // Crash recovery preserves the old rows after the rejected attempts.
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        rows_of(&e).await,
        vec![
            vec![Value::Int(1), Value::Str("committed".into())],
            vec![Value::Int(2), Value::Str("keep".into())],
        ]
    );
}

#[tokio::test]
async fn out_of_range_integer_wrap_matches_existing_rule() {
    check_memory_block_wal(
        &["CREATE TABLE t (id INT, t TINYINT, s SMALLINT, i INT);"],
        "INSERT INTO t (id, t, s, i) VALUES \
         (1, '128', '-32769', '2147483648'), \
         (2, '255', '32768', '4294967296');",
        &[
            vec![
                Value::Int(1),
                Value::Int(-128),
                Value::Int(32767),
                Value::Int(-2147483648),
            ],
            vec![
                Value::Int(2),
                Value::Int(-1),
                Value::Int(-32768),
                Value::Int(0),
            ],
        ],
    )
    .await;
}

#[tokio::test]
async fn numeric_text_with_whitespace_is_trimmed_for_scalar_columns() {
    check_memory_block_wal(
        &[
            "CREATE TABLE t (id INT, score DOUBLE, content VARCHAR);",
            "INSERT INTO t VALUES (1, 1.5, 'seed');",
        ],
        "INSERT INTO t VALUES (' 7 ', ' 2.5 ', ' keep ');",
        &[
            vec![Value::Int(1), Value::Float(1.5), Value::Str("seed".into())],
            vec![
                Value::Int(7),
                Value::Float(2.5),
                Value::Str(" keep ".into()),
            ],
        ],
    )
    .await;

    // UPDATE goes through the same normalization and keeps VARCHAR whitespace.
    check_memory_block_wal(
        &[
            "CREATE TABLE t (id INT, content VARCHAR);",
            "INSERT INTO t VALUES (1, 'seed');",
        ],
        "UPDATE t SET id = ' 7 ', content = '  updated  ' WHERE id = 1;",
        &[vec![Value::Int(7), Value::Str("  updated  ".into())]],
    )
    .await;
}

#[tokio::test]
async fn json_scalar_text_is_preserved_across_memory_block_and_wal() {
    let json = "JSON".to_string();
    assert_eq!(
        crate::engine::state::literal_cell_value(
            &parser::Literal::Str("123".into()),
            "123",
            Some(&json),
        )
        .unwrap(),
        Value::Str("123".into())
    );
    assert_eq!(
        crate::engine::state::literal_cell_value(
            &parser::Literal::Str("null".into()),
            "null",
            Some(&json),
        )
        .unwrap(),
        Value::Str("null".into())
    );
    assert_eq!(
        crate::engine::state::literal_cell_value(&parser::Literal::Null, "null", Some(&json))
            .unwrap(),
        Value::Null
    );

    check_memory_block_wal(
        &["CREATE TABLE t (id INT, doc JSON);"],
        "INSERT INTO t VALUES (1, '123'), (2, 'null'), (3, 'true'), (4, NULL);",
        &[
            vec![Value::Int(1), Value::Str("123".into())],
            vec![Value::Int(2), Value::Str("null".into())],
            vec![Value::Int(3), Value::Str("true".into())],
            vec![Value::Int(4), Value::Null],
        ],
    )
    .await;

    check_memory_block_wal(
        &[
            "CREATE TABLE t (id INT, doc JSON);",
            "INSERT INTO t VALUES (1, '{}'), (2, NULL);",
        ],
        "UPDATE t SET doc = '123' WHERE id = 1;",
        &[
            vec![Value::Int(1), Value::Str("123".into())],
            vec![Value::Int(2), Value::Null],
        ],
    )
    .await;

    check_memory_block_wal(
        &[
            "CREATE TABLE t (id INT, doc JSON);",
            "INSERT INTO t VALUES (1, '{}'), (2, NULL);",
        ],
        "UPDATE t SET doc = 'null' WHERE id = 1;",
        &[
            vec![Value::Int(1), Value::Str("null".into())],
            vec![Value::Int(2), Value::Null],
        ],
    )
    .await;
}

#[tokio::test]
async fn float_text_narrow_integer_matches_block_and_wal() {
    check_memory_block_wal(
        &["CREATE TABLE t (id INT, t TINYINT, s SMALLINT, i INT);"],
        "INSERT INTO t (id, t, s, i) VALUES (1, '128.0', '32768.0', '2147483648.0'), (2, '127.0', '32767.0', '2147483647.0');",
        &[
            vec![
                Value::Int(1),
                Value::Int(-128),
                Value::Int(-32768),
                Value::Int(-2147483648),
            ],
            vec![
                Value::Int(2),
                Value::Int(127),
                Value::Int(32767),
                Value::Int(2147483647),
            ],
        ],
    )
    .await;
}

#[tokio::test]
async fn legacy_schema_secondary_index_still_sees_indexed_columns() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE t (id INT, v EMBEDDING(DOUBLE,2));").await;
    h::ok(&e, "CREATE INDEX idx_id ON t (id);").await;
    h::ok(&e, "INSERT INTO t VALUES (1, [1.0,2.0]), (2, [3.0,4.0]);").await;
    assert_eq!(
        h::rows(&e, "SELECT id FROM t WHERE id = 2 ORDER BY id;").await,
        vec![vec!["2".to_string()]]
    );
}

#[tokio::test]
async fn exponent_form_json_numbers_survive_memory_block_and_wal() {
    let compact = |text: &str| common::json::parse(text).unwrap().compact();
    check_memory_block_wal(
        &["CREATE TABLE t (id INT, doc JSON);"],
        "INSERT INTO t VALUES (1, '1e19'), (2, '-1e19'), (3, '1e100');",
        &[
            vec![Value::Int(1), Value::Str(compact("1e19"))],
            vec![Value::Int(2), Value::Str(compact("-1e19"))],
            vec![Value::Int(3), Value::Str(compact("1e100"))],
        ],
    )
    .await;
}

#[tokio::test]
async fn json_null_is_not_sql_null_in_filters() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE t (id INT, doc JSON);").await;
    h::ok(
        &e,
        "INSERT INTO t VALUES (1, 'null'), (2, NULL), (3, '{}');",
    )
    .await;

    let is_not_null = "SELECT id FROM t WHERE doc IS NOT NULL ORDER BY id;";
    let is_null = "SELECT id FROM t WHERE doc IS NULL ORDER BY id;";
    assert_eq!(
        h::rows(&e, is_not_null).await,
        vec![vec!["1".to_string()], vec!["3".to_string()]]
    );
    assert_eq!(h::rows(&e, is_null).await, vec![vec!["2".to_string()]]);

    // A clean table reads blocks instead of the dirty row-set path.
    e.flush().await.unwrap();
    assert_eq!(
        h::rows(&e, is_not_null).await,
        vec![vec!["1".to_string()], vec!["3".to_string()]]
    );
    assert_eq!(h::rows(&e, is_null).await, vec![vec!["2".to_string()]]);

    // The WAL-only tail after the checkpoint must keep the distinction too.
    h::ok(&e, "INSERT INTO t VALUES (4, 'null'), (5, NULL);").await;
    e.txn.sync_wal().await.unwrap();
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        h::rows(&e, is_not_null).await,
        vec![
            vec!["1".to_string()],
            vec!["3".to_string()],
            vec!["4".to_string()],
        ]
    );
    assert_eq!(
        h::rows(&e, is_null).await,
        vec![vec!["2".to_string()], vec!["5".to_string()]]
    );
}

async fn batched_encoder_failure_reports_progress(retry_entry: bool) {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE t (id INT, doc JSON);").await;
    let total = Engine::MAX_APPEND_ROWS + 1;
    let mut rows: Vec<Vec<parser::Literal>> = (0..total)
        .map(|i| {
            vec![
                parser::Literal::Int(i as i64),
                parser::Literal::Str("1".to_string()),
            ]
        })
        .collect();
    rows[total - 1][1] = parser::Literal::Str("18446744073709551615".to_string());
    let result = if retry_entry {
        e.insert_literals_retrying("default_db.t", None, rows).await
    } else {
        e.insert_literals("default_db.t", None, rows).await
    };
    let err = result
        .expect_err("the later batch cannot be encoded")
        .to_string();
    assert!(
        err.contains(&format!(
            "{} of {total} request rows completed successfully",
            Engine::MAX_APPEND_ROWS
        )),
        "{err}"
    );
    assert_eq!(e.row_count("t").unwrap(), Engine::MAX_APPEND_ROWS);
}

#[tokio::test]
async fn later_batch_encoder_failure_reports_committed_prefix() {
    batched_encoder_failure_reports_progress(false).await;
}

#[tokio::test]
async fn retrying_batch_encoder_failure_reports_committed_prefix() {
    batched_encoder_failure_reports_progress(true).await;
}

#[tokio::test]
async fn later_batch_post_commit_error_does_not_advise_duplicate_resubmission() {
    let scratch = std::path::Path::new(".scratch/wal-write-progress");
    std::fs::create_dir_all(scratch).unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE t (id INT);").await;
    let total = Engine::MAX_APPEND_ROWS + 1;
    let rows = (0..total)
        .map(|i| vec![parser::Literal::Int(i as i64)])
        .collect();
    e.fail_insert_after_publish.store(2, Ordering::SeqCst);
    let error = e
        .insert_literals_retrying("default_db.t", None, rows)
        .await
        .expect_err("second batch reports failure after publication");
    assert_eq!(e.row_count("t").unwrap(), total);
    assert_eq!(
        error.status_code(),
        common::Error::Txn(String::new()).status_code()
    );
    let message = error.to_string();
    assert!(message.contains("may also have applied rows"), "{message}");
    assert!(!message.contains("resubmit from row"), "{message}");
}

#[tokio::test]
async fn bigint_insert_float_and_numeric_text_agree_across_memory_block_and_wal() {
    check_memory_block_wal(
        &["CREATE TABLE t (id INT, b BIGINT);"],
        "INSERT INTO t VALUES (1,7.5), (2,'7.5'), (3,-7.5), (4,' -7.5 '),          (5,'9007199254740993'), (6,'9223372036854775807'),          (7,'-9223372036854775808'), (8,NULL);",
        &[
            vec![Value::Int(1), Value::Int(7)],
            vec![Value::Int(2), Value::Int(7)],
            vec![Value::Int(3), Value::Int(-7)],
            vec![Value::Int(4), Value::Int(-7)],
            vec![Value::Int(5), Value::Int(9_007_199_254_740_993)],
            vec![Value::Int(6), Value::Int(i64::MAX)],
            vec![Value::Int(7), Value::Int(i64::MIN)],
            vec![Value::Int(8), Value::Null],
        ],
    ).await;
}

#[tokio::test]
async fn bigint_update_float_and_numeric_text_agree_across_memory_block_and_wal() {
    for (expression, value) in [
        ("7.0", Value::Int(7)),
        ("7.5", Value::Int(7)),
        ("'7.5'", Value::Int(7)),
        ("-7.5", Value::Int(-7)),
        ("' -7.5 '", Value::Int(-7)),
        ("'9007199254740993'", Value::Int(9_007_199_254_740_993)),
        ("'9223372036854775807'", Value::Int(i64::MAX)),
        ("'-9223372036854775808'", Value::Int(i64::MIN)),
        ("NULL", Value::Null),
    ] {
        check_memory_block_wal(
            &[
                "CREATE TABLE t (id INT, b BIGINT);",
                "INSERT INTO t VALUES (1,0);",
            ],
            &format!("UPDATE t SET b={expression} WHERE id=1;"),
            &[vec![Value::Int(1), value]],
        )
        .await;
    }
}
