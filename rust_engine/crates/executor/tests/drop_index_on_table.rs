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

//! `DROP INDEX <name> ON <table>` drops that table's index only. Another
//! table's index of the same name keeps answering right away, after a restart
//! (which replays the drop from the WAL) and after a checkpoint and a restart.

use executor::{Engine, QueryResult};
use storage::wal_entry::WalCmd;
use storage::WalManager;

/// Two tables, each with a `FULLTEXT` index `ft_a` and a secondary index
/// `sec`: the same two names on both.
const SETUP: &[&str] = &[
    "CREATE TABLE t1 (id INTEGER, doc VARCHAR);",
    "CREATE TABLE t2 (id INTEGER, doc VARCHAR);",
    "INSERT INTO t1 VALUES (1, 'red apple');",
    "INSERT INTO t2 VALUES (2, 'green apple');",
    "CREATE INDEX ft_a ON t1 (doc) USING FULLTEXT;",
    "CREATE INDEX ft_a ON t2 (doc) USING FULLTEXT;",
    "CREATE INDEX sec ON t1 (id);",
    "CREATE INDEX sec ON t2 (id);",
];

async fn open(dir: &tempfile::TempDir) -> Engine {
    Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap()
}

async fn run(engine: &Engine, statements: &[&str]) {
    for sql in statements {
        engine.execute(sql).await.unwrap();
    }
}

/// The ids `MATCH TEXT ('doc', 'apple')` returns from `table`, or the error.
async fn apple_ids(engine: &Engine, table: &str) -> Result<Vec<i64>, String> {
    let sql = format!("SELECT id FROM {table} SEARCH MATCH TEXT ('doc', 'apple', 'topn=10');");
    match engine.execute(&sql).await {
        Ok(results) => match &results[0] {
            QueryResult::Rows { rows, .. } => Ok(rows
                .iter()
                .map(|row| row[0].to_slt_string().parse().unwrap())
                .collect()),
            other => panic!("{table}: expected rows, got {other:?}"),
        },
        Err(e) => Err(e.to_string()),
    }
}

fn has_index(engine: &Engine, table: &str, index: &str) -> bool {
    engine
        .show_index_info(&format!("default_db.{table}"), index)
        .is_some()
}

/// Both tables still hold both indexes, and both answer `MATCH TEXT`.
async fn assert_untouched(engine: &Engine, when: &str) {
    for (table, id) in [("t1", 1), ("t2", 2)] {
        assert_eq!(
            apple_ids(engine, table).await,
            Ok(vec![id]),
            "{table} {when}"
        );
        assert!(has_index(engine, table, "ft_a"), "{table}.ft_a {when}");
        assert!(has_index(engine, table, "sec"), "{table}.sec {when}");
    }
}

/// `t2` lost both indexes and `t1` kept its own.
async fn assert_only_t2_dropped(engine: &Engine, when: &str) {
    assert_eq!(apple_ids(engine, "t1").await, Ok(vec![1]), "t1 {when}");
    assert!(has_index(engine, "t1", "ft_a"), "t1.ft_a {when}");
    assert!(has_index(engine, "t1", "sec"), "t1.sec {when}");
    assert!(
        apple_ids(engine, "t2").await.is_err(),
        "t2 has no fulltext index {when}"
    );
    assert!(!has_index(engine, "t2", "ft_a"), "t2.ft_a {when}");
    assert!(!has_index(engine, "t2", "sec"), "t2.sec {when}");
}

async fn drop_from_t2(engine: &Engine) {
    run(engine, &["DROP INDEX ft_a ON t2;", "DROP INDEX sec ON t2;"]).await;
}

/// The restart replays the two drops from the WAL: each must drop from `t2`
/// only, as the statement did.
#[tokio::test]
async fn drop_index_on_a_table_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = open(&dir).await;
        run(&engine, SETUP).await;
        assert_untouched(&engine, "before the drop").await;
        drop_from_t2(&engine).await;
        assert_only_t2_dropped(&engine, "right after the drop").await;
    }
    let engine = open(&dir).await;
    assert_only_t2_dropped(&engine, "after a restart").await;
}

/// A restore gives `t2` a new id, and the restart replays the `DROP TABLE`,
/// the restore and the drops by name: the drops still leave `t1` alone.
#[tokio::test]
async fn drop_index_after_a_restore_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = open(&dir).await;
        run(&engine, SETUP).await;
        run(
            &engine,
            &[
                "CREATE SNAPSHOT s ON TABLE default_db.t2;",
                "DROP TABLE t2;",
                "RESTORE TABLE SNAPSHOT s;",
            ],
        )
        .await;
        assert_untouched(&engine, "after the restore").await;
        drop_from_t2(&engine).await;
    }
    let engine = open(&dir).await;
    assert_only_t2_dropped(&engine, "after a restart").await;
}

/// The WAL entry names the table's own database: replaying the drop of
/// `db2.t2`'s index must not take `default_db.t2`'s.
#[tokio::test]
async fn drop_index_on_another_database_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = open(&dir).await;
        run(
            &engine,
            &[
                "CREATE DATABASE db2;",
                "CREATE TABLE t2 (id INTEGER, doc VARCHAR);",
                "CREATE TABLE db2.t2 (id INTEGER, doc VARCHAR);",
                "INSERT INTO t2 VALUES (1, 'red apple');",
                "INSERT INTO db2.t2 VALUES (2, 'green apple');",
                "CREATE INDEX ft_a ON t2 (doc) USING FULLTEXT;",
                "CREATE INDEX ft_a ON db2.t2 (doc) USING FULLTEXT;",
                "DROP INDEX ft_a ON db2.t2;",
            ],
        )
        .await;
    }
    let engine = open(&dir).await;
    assert_eq!(apple_ids(&engine, "t2").await, Ok(vec![1]));
    assert!(has_index(&engine, "t2", "ft_a"), "default_db.t2.ft_a");
    assert!(engine.show_index_info("db2.t2", "ft_a").is_none());
}

/// Older builds logged `default_db` as the database of every dropped index.
/// The replay takes the database from the entry's id, so after a restart
/// `db2.t`'s index stays dropped even though the replayed `CREATE INDEX` brings
/// it back first, and `default_db.t`'s index of the same name is untouched.
#[tokio::test]
async fn a_logged_drop_naming_default_db_replays_in_the_database_of_its_id() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = open(&dir).await;
        run(
            &engine,
            &[
                "CREATE DATABASE db2;",
                "CREATE TABLE t (id INTEGER, doc VARCHAR);",
                "CREATE TABLE db2.t (id INTEGER, doc VARCHAR);",
                "INSERT INTO t VALUES (1, 'red apple');",
                "INSERT INTO db2.t VALUES (2, 'green apple');",
                "CREATE INDEX ft ON t (doc) USING FULLTEXT;",
                "CREATE INDEX ft ON DB2.T (doc) USING FULLTEXT;",
                "DROP INDEX ft ON DB2.T;",
            ],
        )
        .await;
    }
    // The log as an older build wrote it: same entries, `default_db` in the
    // drop's database name.
    let wal = dir.path().join("wal").join("wal.log");
    let mut entries = WalManager::read_all(&wal).await.unwrap();
    let mut rewritten = 0;
    for cmd in entries.iter_mut().flat_map(|entry| entry.cmds.iter_mut()) {
        if let WalCmd::DropIndex { db_name, .. } = cmd {
            assert_eq!(db_name, "db2");
            *db_name = "default_db".to_string();
            rewritten += 1;
        }
    }
    assert_eq!(rewritten, 1, "one logged drop");
    std::fs::remove_file(&wal).unwrap();
    let mut log = WalManager::open(&wal).await.unwrap();
    for entry in &entries {
        log.append(entry).await.unwrap();
    }
    log.sync().await.unwrap();
    drop(log);

    let engine = open(&dir).await;
    assert!(engine.show_index_info("db2.t", "ft").is_none(), "db2.t.ft");
    assert!(
        apple_ids(&engine, "db2.t").await.is_err(),
        "db2.t has no fulltext index"
    );
    assert!(has_index(&engine, "t", "ft"), "default_db.t.ft");
    assert_eq!(apple_ids(&engine, "t").await, Ok(vec![1]));
}

/// `t1`'s second `ft` is an expression index: it has no `catalog|idx|`
/// record, only a name in the table's tag, while the first `ft` left a dropped
/// record behind. Its drop stays dropped after a restart, and `t2`'s `ft` stays.
#[tokio::test]
async fn dropping_an_expression_index_over_a_dropped_record_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = open(&dir).await;
        run(
            &engine,
            &[
                "CREATE TABLE t1 (id INTEGER, doc VARCHAR);",
                "CREATE TABLE t2 (id INTEGER, doc VARCHAR);",
                "INSERT INTO t1 VALUES (1, 'red apple');",
                "INSERT INTO t2 VALUES (2, 'green apple');",
                "CREATE INDEX ft ON t2 (doc) USING FULLTEXT;",
                "CREATE INDEX ft ON t1 (doc) USING FULLTEXT;",
                "DROP INDEX ft ON t1;",
                "CREATE INDEX ft ON t1 (id + 5);",
                "DROP INDEX ft ON t1;",
            ],
        )
        .await;
    }
    let engine = open(&dir).await;
    let indexes = engine.catalog().list_indexes().unwrap();
    assert!(
        !indexes
            .iter()
            .any(|im| im.table == "default_db.t1" && im.name == "ft"),
        "t1.ft"
    );
    assert!(has_index(&engine, "t2", "ft"), "t2.ft");
    assert_eq!(apple_ids(&engine, "t2").await, Ok(vec![2]));
}

/// A checkpoint persists the catalog the drops left; the restart reads it
/// back.
#[tokio::test]
async fn drop_index_on_a_table_survives_a_checkpoint_and_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = open(&dir).await;
        run(&engine, SETUP).await;
        drop_from_t2(&engine).await;
        engine.flush().await.unwrap();
        assert_only_t2_dropped(&engine, "after the checkpoint").await;
    }
    let engine = open(&dir).await;
    assert_only_t2_dropped(&engine, "after a checkpoint and a restart").await;
}

/// `IF EXISTS` is answered per table: `t2` no longer has `ft_a`, so the
/// statement is a no-op even though `t1` has one, and without `IF EXISTS` it
/// is an error that leaves `t1`'s index in place.
#[tokio::test]
async fn if_exists_is_answered_for_the_named_table() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(&dir).await;
    run(&engine, SETUP).await;
    drop_from_t2(&engine).await;

    let results = engine
        .execute("DROP INDEX IF EXISTS ft_a ON t2;")
        .await
        .unwrap();
    assert!(
        matches!(
            &results[0],
            QueryResult::DroppedIndex { existed: false, .. }
        ),
        "{results:?}"
    );
    let err = engine
        .execute("DROP INDEX ft_a ON t2;")
        .await
        .expect_err("t2 has no ft_a");
    assert!(err.to_string().contains("does not exist"), "{err}");
    assert_only_t2_dropped(&engine, "after the repeated drops").await;
}

/// Without `ON`, a name that two tables use is ambiguous: the statement fails
/// and drops nothing, with or without `IF EXISTS`. Once only one table has
/// the name, the statement drops that table's index.
#[tokio::test]
async fn drop_index_without_on_needs_a_unique_name() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(&dir).await;
    run(&engine, SETUP).await;

    for sql in ["DROP INDEX ft_a;", "DROP INDEX IF EXISTS ft_a;"] {
        let err = engine.execute(sql).await.expect_err("two tables have ft_a");
        let text = err.to_string();
        assert!(
            text.contains("t1") && text.contains("t2") && text.contains("ON"),
            "{sql}: {text}"
        );
    }
    assert_untouched(&engine, "after the ambiguous drops").await;

    drop_from_t2(&engine).await;
    run(&engine, &["DROP INDEX ft_a;", "DROP INDEX sec;"]).await;
    assert!(
        !has_index(&engine, "t1", "ft_a"),
        "the unique ft_a is dropped"
    );
    assert!(
        !has_index(&engine, "t1", "sec"),
        "the unique sec is dropped"
    );
    assert!(apple_ids(&engine, "t1").await.is_err());

    let err = engine
        .execute("DROP INDEX ft_a;")
        .await
        .expect_err("no table has ft_a");
    assert!(err.to_string().contains("does not exist"), "{err}");
    let results = engine.execute("DROP INDEX IF EXISTS ft_a;").await.unwrap();
    assert!(
        matches!(
            &results[0],
            QueryResult::DroppedIndex { existed: false, .. }
        ),
        "{results:?}"
    );
}

/// Without `ON <table>`, `DROP INDEX` resolves the name within the session's
/// active database when any table there carries it, and only falls back to a
/// global search otherwise. Two same-named indexes in different databases are
/// therefore not ambiguous: the one in the active database is dropped.
#[tokio::test]
async fn drop_index_without_on_prefers_the_session_database() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(&dir).await;

    run(
        &engine,
        &[
            "CREATE DATABASE db2;",
            "CREATE TABLE t (id INTEGER, doc VARCHAR);",
            "CREATE TABLE db2.t (id INTEGER, doc VARCHAR);",
            "INSERT INTO t VALUES (1, 'red apple');",
            "INSERT INTO db2.t VALUES (2, 'green apple');",
            "CREATE INDEX ft ON t (doc) USING FULLTEXT;",
            "CREATE INDEX ft ON db2.t (doc) USING FULLTEXT;",
        ],
    )
    .await;

    // The default session lives in `default_db`, so the bare name means `t`.
    engine.execute("DROP INDEX ft;").await.unwrap();
    assert!(
        !has_index(&engine, "t", "ft"),
        "default_db.t's ft is dropped"
    );
    assert!(
        apple_ids(&engine, "t").await.is_err(),
        "default_db.t's index is unusable"
    );
    assert!(
        engine.show_index_info("db2.t", "ft").is_some(),
        "db2.t's ft is left alone"
    );
    assert_eq!(apple_ids(&engine, "db2.t").await, Ok(vec![2]));

    // Recreate the first index, then switch databases: the bare name now
    // means db2.t.
    run(
        &engine,
        &["CREATE INDEX ft ON t (doc) USING FULLTEXT;", "USE db2;"],
    )
    .await;
    engine.execute("DROP INDEX ft;").await.unwrap();
    assert!(
        engine.show_index_info("db2.t", "ft").is_none(),
        "db2.t's ft is dropped"
    );
    assert!(
        apple_ids(&engine, "db2.t").await.is_err(),
        "db2.t's index is unusable"
    );
    assert!(
        has_index(&engine, "t", "ft"),
        "default_db.t's ft is left alone"
    );
    assert_eq!(apple_ids(&engine, "default_db.t").await, Ok(vec![1]));
}

/// `ON <table>` names the target table, so a missing one is reported before
/// `IF EXISTS` can swallow the error: the statement fails either way, with
/// TABLE_NOT_EXIST (3022), qualified the way the catalog resolves the name.
#[tokio::test]
async fn drop_index_on_missing_table_reports_table_not_exist() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(&dir).await;

    run(
        &engine,
        &[
            "CREATE TABLE dropped_t (id INTEGER, doc VARCHAR);",
            "DROP TABLE dropped_t;",
            "CREATE TABLE renamed_old (id INTEGER, doc VARCHAR);",
            "ALTER TABLE renamed_old RENAME TO renamed_new;",
        ],
    )
    .await;

    for (table, sql) in [
        ("no_such_table", "DROP INDEX ft ON no_such_table;"),
        ("no_such_table", "DROP INDEX IF EXISTS ft ON no_such_table;"),
        ("dropped_t", "DROP INDEX ft ON dropped_t;"),
        ("dropped_t", "DROP INDEX IF EXISTS ft ON dropped_t;"),
        ("renamed_old", "DROP INDEX ft ON renamed_old;"),
        ("renamed_old", "DROP INDEX IF EXISTS ft ON renamed_old;"),
    ] {
        let err = engine
            .execute(sql)
            .await
            .expect_err("target table does not exist");
        assert_eq!(err.status_code(), 3022, "{sql}: {err}");
        assert!(
            err.to_string()
                .contains(&format!("table 'default_db.{table}' does not exist")),
            "{sql}: {err}"
        );
    }
}
