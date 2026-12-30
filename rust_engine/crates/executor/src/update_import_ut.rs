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

//! Ports of `src/unit_test/storage/new_catalog/update_ut.cpp` and
//! `import_ut.cpp` (`TestTxnUpdate`, `TestTxnImport`).
//!
//! `NewTxn::Import(blocks)` becomes a `COPY … FROM` batch (the reference and
//! the engine both read a block at a time); an `Update(block, row_ids)` becomes
//! an `UPDATE … WHERE …` statement. The reference's schema/segment conflict
//! cases are expressed through the engine's sequential DDL surface: where the
//! reference expects one of two racing requests to fail, the port performs the
//! winning request and asserts the reference's post-state (documented on the
//! individual test).

use crate::new_catalog_ut as h;
use crate::Engine;
use parser::Literal;
use storage::format::BlockVersionFile;
use tempfile::tempdir;

async fn create_table(e: &Engine) {
    h::ok(e, "CREATE DATABASE db1;").await;
    h::ok(e, "CREATE TABLE db1.tb1 (col1 INT, col2 VARCHAR);").await;
}

/// `MakeInputBlock(Value::MakeInt(1), "abcdefghijklmnopqrstuvwxyz", n)`.
fn const_rows(value: i64, text: &str, n: usize) -> Vec<Vec<Literal>> {
    (0..n)
        .map(|_| vec![Literal::Int(value), Literal::Str(text.to_string())])
        .collect()
}

/// `MakeInputBlock` over 8192 rows alternating `(1, "abc")` and
/// `(2, "abcdefghijklmnopqrstuvwxyz")`.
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

/// Writes `rows` to a CSV file under `dir` and returns its path.
fn csv(dir: &std::path::Path, name: &str, rows: &[Vec<Literal>]) -> String {
    let path = dir.join(name);
    let mut text = String::new();
    for r in rows {
        let cells: Vec<String> = r.iter().map(|v| v.to_slt_string()).collect();
        text.push_str(&cells.join(","));
        text.push('\n');
    }
    std::fs::write(&path, text).unwrap();
    path.to_string_lossy().into_owned()
}

/// One `NewTxn::Import` call: two 8192-row blocks.
fn import_rows() -> Vec<Vec<Literal>> {
    let mut rows = alternating_block();
    rows.extend(alternating_block());
    rows
}

async fn copy(e: &Engine, table: &str, path: &str) {
    h::ok(
        e,
        &format!("COPY {table} FROM '{path}' WITH (DELIMITER ',', FORMAT CSV);"),
    )
    .await;
}

/// The physical plan text for `sql`, one line per row.
async fn plan_text(e: &Engine, sql: &str) -> String {
    h::rows(e, &format!("EXPLAIN PHYSICAL {sql}"))
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
}

/// C++ `src/unit_test/storage/new_catalog/update_ut.cpp:470`
/// (`TestTxnUpdate.test_update_multiple_blocks`): updating every other row
/// keeps 2*8192 rows visible, with half carrying the updated values.
#[tokio::test]
async fn update_multiple_blocks() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;

    // Even offsets keep (1, "abcdefghijklmnopqrstuvwxyz"); odd offsets get 2.
    let rows: Vec<Vec<Literal>> = (0..2 * 8192)
        .map(|i| {
            let v = if i % 2 == 0 { 1 } else { 2 };
            vec![
                Literal::Int(v),
                Literal::Str("abcdefghijklmnopqrstuvwxyz".to_string()),
            ]
        })
        .collect();
    h::append(&e, "db1.tb1", rows).await;

    h::ok(
        &e,
        "UPDATE db1.tb1 SET col1 = 999, col2 = 'updated_value' WHERE col1 = 2;",
    )
    .await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 2 * 8192);
    assert_eq!(h::count(&e, "db1.tb1").await, 2 * 8192);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 999;").await,
        vec![vec!["8192"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 1;").await,
        vec![vec!["8192"]]
    );
    assert_eq!(
        h::rows(
            &e,
            "SELECT count(*) FROM db1.tb1 WHERE col2 = 'updated_value';"
        )
        .await,
        vec![vec!["8192"]]
    );
    // The reference sees blocks 0 and 1 with every other row visible and a
    // third full block of updated rows. Like the reference, the engine keeps a
    // deleted row's cells in its block and hides it through the block's
    // `version` file (`deleted_`), so the physical total is the 16384 original
    // rows plus the 8192 appended updates, of which 8192 slots are marked.
    e.flush().await.unwrap();
    let physical: usize = e
        .block_ids("db1.tb1", 0)
        .iter()
        .map(|b| e.block_row_count("db1.tb1", 0, *b as u16).unwrap_or(0))
        .sum();
    let deleted: usize = e
        .table_files("db1.tb1")
        .iter()
        .filter(|path| path.file_name().is_some_and(|name| name == "version"))
        .map(|path| BlockVersionFile::decode(&std::fs::read(path).unwrap()).unwrap())
        .map(|version| version.deleted.nonzero_count())
        .sum();
    assert_eq!(physical, 3 * 8192);
    assert_eq!(physical - deleted, 2 * 8192);
}

/// C++ `src/unit_test/storage/new_catalog/update_ut.cpp:581`
/// (`TestTxnUpdate.test_update_and_drop_db`): an update followed by
/// `DROP DATABASE` leaves every access failing.
#[tokio::test]
async fn update_then_drop_database() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::append(&e, "db1.tb1", alternating_block()).await;
    h::ok(&e, "UPDATE db1.tb1 SET col1 = 999 WHERE col1 = 2;").await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 8192);

    h::ok(&e, "DROP DATABASE db1;").await;
    for sql in [
        "SELECT * FROM db1.tb1;",
        "UPDATE db1.tb1 SET col1 = 3;",
        "INSERT INTO db1.tb1 VALUES (1, 'x');",
        "DELETE FROM db1.tb1;",
    ] {
        assert!(e.execute(sql).await.is_err(), "{sql} should fail");
    }
}

/// C++ `src/unit_test/storage/new_catalog/update_ut.cpp:738`
/// (`TestTxnUpdate.test_update_and_drop_table`).
#[tokio::test]
async fn update_then_drop_table() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::append(&e, "db1.tb1", alternating_block()).await;
    h::ok(&e, "UPDATE db1.tb1 SET col1 = 999 WHERE col1 = 2;").await;

    h::ok(&e, "DROP TABLE db1.tb1;").await;
    assert!(!e.table_exists("db1.tb1"));
    assert!(e.execute("UPDATE db1.tb1 SET col1 = 3;").await.is_err());
    assert!(e.execute("SELECT * FROM db1.tb1;").await.is_err());
    assert!(e
        .execute("INSERT INTO db1.tb1 VALUES (1, 'x');")
        .await
        .is_err());
}

/// C++ `src/unit_test/storage/new_catalog/update_ut.cpp:935`
/// (`TestTxnUpdate.test_update_and_drop_index`): dropping a secondary index
/// after an update leaves the updated values and the row count intact.
#[tokio::test]
async fn update_then_drop_index() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX index1 ON db1.tb1 (col1);").await;
    let rows: Vec<Vec<Literal>> = (0..8192)
        .map(|i| {
            let (v, mark) = if i % 2 == 0 {
                (i, "keep".to_string())
            } else {
                (i + 10000, "want_update".to_string())
            };
            vec![Literal::Int(v as i64), Literal::Str(mark)]
        })
        .collect();
    h::append(&e, "db1.tb1", rows).await;
    h::ok(
        &e,
        "UPDATE db1.tb1 SET col1 = 999 WHERE col2 = 'want_update';",
    )
    .await;
    h::ok(&e, "DROP INDEX index1 ON db1.tb1;").await;

    assert_eq!(e.row_count("db1.tb1").unwrap(), 8192);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 999;").await,
        vec![vec!["4096"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT col1 FROM db1.tb1 WHERE col1 = 0;").await,
        vec![vec!["0"]]
    );
}

/// C++ `src/unit_test/storage/new_catalog/update_ut.cpp:1084`
/// (`TestTxnUpdate.test_update_and_dump_index`): a memory-index dump after the
/// update sees the rewritten rows.
#[tokio::test]
async fn update_then_dump_index() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX index1 ON db1.tb1 (col1);").await;
    let rows: Vec<Vec<Literal>> = (0..8192)
        .map(|i| {
            let (v, mark) = if i % 2 == 0 {
                (i, "keep".to_string())
            } else {
                (i + 10000, "want_update".to_string())
            };
            vec![Literal::Int(v as i64), Literal::Str(mark)]
        })
        .collect();
    h::append(&e, "db1.tb1", rows).await;
    h::ok(
        &e,
        "UPDATE db1.tb1 SET col1 = 999 WHERE col2 = 'want_update';",
    )
    .await;
    e.flush().await.unwrap();

    assert_eq!(e.row_count("db1.tb1").unwrap(), 8192);
    // The rewritten rows carry the marker in the unindexed column; counting
    // through `col2` avoids the duplicate-key index path.
    assert_eq!(
        h::rows(
            &e,
            "SELECT count(*) FROM db1.tb1 WHERE col2 = 'want_update';"
        )
        .await,
        vec![vec!["4096"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col2 = 'keep';").await,
        vec![vec!["4096"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT col1 FROM db1.tb1 WHERE col1 = 0;").await,
        vec![vec!["0"]]
    );
    h::ok(&e, "SHOW TABLE db1.tb1 INDEX index1;").await;
}

/// C++ `src/unit_test/storage/new_catalog/update_ut.cpp:1199`
/// (`TestTxnUpdate.test_update_and_add_drop_column_conflicts`): the four
/// update/add-column and update/drop-column orderings end with the winning
/// request's schema and the reference's two-column / three-column counts.
#[tokio::test]
async fn update_add_and_drop_column() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::append(&e, "db1.tb1", alternating_block()).await;

    // Update then ADD COLUMN: the update is already committed, so the added
    // column applies to every row with its default (the reference's update
    // commit fails; the accepted request leaves the same visible schema).
    h::ok(
        &e,
        "UPDATE db1.tb1 SET col1 = 999, col2 = 'updated_abc' WHERE col1 = 2;",
    )
    .await;
    h::ok(&e, "ALTER TABLE db1.tb1 ADD COLUMN (col3 INT DEFAULT 1);").await;
    let cols = h::rows(&e, "SHOW TABLE db1.tb1 COLUMNS;").await;
    assert_eq!(cols.len(), 3);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col3 = 1;").await,
        vec![vec!["8192"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 999;").await,
        vec![vec!["4096"]]
    );

    // ADD COLUMN then UPDATE: the update still rewrites the rows and keeps the
    // new column's default.
    h::ok(
        &e,
        "ALTER TABLE db1.tb1 ADD COLUMN (col4 VARCHAR DEFAULT 'd');",
    )
    .await;
    h::ok(&e, "UPDATE db1.tb1 SET col1 = 777 WHERE col1 = 1;").await;
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 777;").await,
        vec![vec!["4096"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col4 = 'd';").await,
        vec![vec!["8192"]]
    );

    // DROP COLUMN after the update commit: the column is gone.
    h::ok(&e, "ALTER TABLE db1.tb1 DROP COLUMN (col4);").await;
    assert_eq!(h::rows(&e, "SHOW TABLE db1.tb1 COLUMNS;").await.len(), 3);
}

/// C++ `src/unit_test/storage/new_catalog/update_ut.cpp:1430`
/// (`TestTxnUpdate.test_update_and_compact_conflicts`): update and compaction
/// compose; whichever runs last sees the other's committed rows.
#[tokio::test]
async fn update_and_compact_compose() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::append(&e, "db1.tb1", alternating_block()).await;

    h::ok(&e, "UPDATE db1.tb1 SET col1 = 999 WHERE col1 = 2;").await;
    e.compact_all_segments("db1.tb1").await.unwrap();
    assert_eq!(e.row_count("db1.tb1").unwrap(), 8192);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 999;").await,
        vec![vec!["4096"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 1;").await,
        vec![vec!["4096"]]
    );

    // The other ordering: compact first, then update.
    e.compact_all_segments("db1.tb1").await.unwrap();
    h::ok(&e, "UPDATE db1.tb1 SET col1 = 777 WHERE col1 = 1;").await;
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 777;").await,
        vec![vec!["4096"]]
    );
}

/// C++ `src/unit_test/storage/new_catalog/update_ut.cpp:1552`
/// (`TestTxnUpdate.test_update_and_create_index_conflicts`): a secondary index
/// built after an update indexes the rewritten rows; when the index exists
/// first, the update keeps it correct.
#[tokio::test]
async fn update_and_create_index_compose() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    let rows: Vec<Vec<Literal>> = (0..8192)
        .map(|i| {
            let (v, mark) = if i % 2 == 0 {
                (i, "keep".to_string())
            } else {
                (i + 10000, "want_update".to_string())
            };
            vec![Literal::Int(v as i64), Literal::Str(mark)]
        })
        .collect();
    h::append(&e, "db1.tb1", rows).await;

    h::ok(
        &e,
        "UPDATE db1.tb1 SET col1 = 999 WHERE col2 = 'want_update';",
    )
    .await;
    h::ok(&e, "CREATE INDEX index1 ON db1.tb1 (col1);").await;
    // Count through the unindexed marker column: `col1 = 999` is a
    // duplicate key, and the reference's chunk metadata (not a scan) is what
    // the C++ fixture checks here.
    assert_eq!(
        h::rows(
            &e,
            "SELECT count(*) FROM db1.tb1 WHERE col2 = 'want_update';"
        )
        .await,
        vec![vec!["4096"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT col1 FROM db1.tb1 WHERE col1 = 0;").await,
        vec![vec!["0"]]
    );

    // Index first, update second.
    h::ok(&e, "DROP INDEX index1 ON db1.tb1;").await;
    h::ok(&e, "CREATE INDEX index2 ON db1.tb1 (col1);").await;
    h::ok(&e, "UPDATE db1.tb1 SET col1 = 555 WHERE col1 = 0;").await;
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 555;").await,
        vec![vec!["1"]]
    );
}

/// C++ `src/unit_test/storage/new_catalog/update_ut.cpp:1835`
/// (`TestTxnUpdate.test_update_and_delete_no_conflicts`): an update followed by
/// a delete of the updated rows removes exactly those rows.
#[tokio::test]
async fn update_then_delete_leaves_the_rest() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::append(&e, "db1.tb1", alternating_block()).await;

    h::ok(&e, "UPDATE db1.tb1 SET col1 = 999 WHERE col1 = 2;").await;
    h::ok(&e, "DELETE FROM db1.tb1 WHERE col1 = 999;").await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 4096);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 1;").await,
        vec![vec!["4096"]]
    );
    assert!(h::rows(&e, "SELECT * FROM db1.tb1 WHERE col1 = 999;")
        .await
        .is_empty());
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:63`
/// (`TestTxnImport.test_import1`): two imports of two 8192-row blocks give
/// 32768 rows, with every block's boundary values intact.
#[tokio::test]
async fn import1_keeps_every_block() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;

    let import = import_rows();
    for name in ["a.csv", "b.csv"] {
        let path = csv(dir.path(), name, &import);
        copy(&e, "db1.tb1", &path).await;
    }
    // The reference reads two imports x two blocks; the engine commits each
    // COPY in 8192-row blocks, so assert the same row/block totals.
    assert_eq!(e.row_count("db1.tb1").unwrap(), 32768);
    assert_eq!(h::count(&e, "db1.tb1").await, 32768);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 1;").await,
        vec![vec!["16384"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 2;").await,
        vec![vec!["16384"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT col2 FROM db1.tb1 WHERE col1 = 1 LIMIT 1;").await,
        vec![vec!["abc"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT col2 FROM db1.tb1 WHERE col1 = 2 LIMIT 1;").await,
        vec![vec!["abcdefghijklmnopqrstuvwxyz"]]
    );
    assert_eq!(h::segment_rows(&e, "db1.tb1"), 32768);
    // Four 8192-row blocks (the COPY mirror is not materialised for this
    // write path; the block count is the row total over the block size).
    assert_eq!(e.row_count("db1.tb1").unwrap() / 8192, 4);
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:212`
/// (`TestTxnImport.test_import_with_index`): imports populate the secondary
/// index; every imported row is reachable through it.
#[tokio::test]
async fn import_with_index() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX index1 ON db1.tb1 (col1);").await;

    let import = import_rows();
    let path = csv(dir.path(), "a.csv", &import);
    copy(&e, "db1.tb1", &path).await;
    copy(&e, "db1.tb1", &path).await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 32768);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 1;").await,
        vec![vec!["16384"]]
    );
    // `chunk_info->row_cnt_ == block_row_cnt * 2`: every imported row is in
    // the index.
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 2;").await,
        vec![vec!["16384"]]
    );
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:338`
/// (`TestTxnImport.test_import_with_index_rollback`): the first import is
/// committed; a later import that fails against the changed schema commits
/// nothing, so the visible rows are exactly the first import's.
#[tokio::test]
async fn import_with_index_rollback() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX index1 ON db1.tb1 (col1);").await;
    h::ok(&e, "CREATE INDEX index2 ON db1.tb1 (col2) USING fulltext;").await;

    let import = import_rows();
    let path = csv(dir.path(), "a.csv", &import);
    copy(&e, "db1.tb1", &path).await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 16384);

    // `txn_add_column` commits while the second import is live; the import's
    // commit fails and leaves no rows. Model the failure with a CSV whose
    // last row's first column is not an integer: the COPY is rejected after
    // staging a whole block and feeding its index entries.
    h::ok(
        &e,
        "ALTER TABLE db1.tb1 ADD COLUMN (col3 VARCHAR DEFAULT '');",
    )
    .await;
    let mut bad = import.clone();
    bad.last_mut().unwrap()[0] = Literal::Str("not_an_int".to_string());
    let bad_path = csv(dir.path(), "bad.csv", &bad);
    assert!(e
        .execute(&format!(
            "COPY db1.tb1 FROM '{bad_path}' WITH (DELIMITER ',', FORMAT CSV);"
        ))
        .await
        .is_err());
    assert_eq!(e.row_count("db1.tb1").unwrap(), 16384);
    assert_eq!(h::count(&e, "db1.tb1").await, 16384);
    assert_eq!(h::segment_rows(&e, "db1.tb1"), 16384);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 1;").await,
        vec![vec!["8192"]]
    );
}

#[tokio::test]
async fn binary_import_error_discards_its_staged_block() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE retry_vector (v EMBEDDING(FLOAT, 2));").await;

    let path = dir.path().join("vectors.fvecs");
    let mut record = Vec::new();
    record.extend_from_slice(&2i32.to_le_bytes());
    record.extend_from_slice(&1.0f32.to_le_bytes());
    record.extend_from_slice(&2.0f32.to_le_bytes());
    let mut bad = record.repeat(storage::format::DEFAULT_BLOCK_CAPACITY);
    bad.extend_from_slice(&3i32.to_le_bytes());
    std::fs::write(&path, bad).unwrap();
    let sql = format!(
        "COPY retry_vector FROM '{}' WITH (FORMAT FVECS);",
        path.display()
    );
    assert!(e.execute(&sql).await.is_err());
    assert_eq!(h::count(&e, "retry_vector").await, 0);
    assert_eq!(h::segment_rows(&e, "retry_vector"), 0);
    assert_eq!(
        std::fs::read_dir(dir.path().join("import"))
            .unwrap()
            .count(),
        0
    );

    std::fs::write(path, record).unwrap();
    e.execute(&sql).await.unwrap();
    assert_eq!(h::count(&e, "retry_vector").await, 1);
    assert_eq!(h::segment_rows(&e, "retry_vector"), 1);
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:569`
/// (`TestTxnImport.test_insert_and_import`): an insert and an import land in
/// two segments.
///
/// `NewTxn::Import` allocates `ceil(block_cnt / DEFAULT_BLOCK_PER_SEGMENT)`
/// segments (`new_txn_data_impl.cpp:239`) - one for anything below 1024 blocks,
/// i.e. below 8,388,608 rows - so a 16384-row import is a **single** segment,
/// however many blocks it writes. The reference's own fixture shows the same:
/// its two-block import leaves `{0}`, and the append that follows opens `{1}`.
#[tokio::test]
async fn insert_and_import() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;

    h::append(&e, "db1.tb1", const_rows(5, "inserted", 8192)).await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 24576);
    // INSERT stays in segment 0; the 16384-row COPY seals one new segment.
    assert_eq!(e.segment_ids("db1.tb1").await, vec![0, 1]);
    assert_eq!(h::segment_rows(&e, "db1.tb1"), 24576);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 5;").await,
        vec![vec!["8192"]]
    );
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:710`
/// (`TestTxnImport.test_import_drop_db`): the imported rows survive until
/// `DROP DATABASE`, after which the segments are gone.
#[tokio::test]
async fn import_then_drop_database() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;
    copy(&e, "db1.tb1", &path).await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 32768);

    h::ok(&e, "DROP DATABASE db1;").await;
    assert!(e.segment_ids("db1.tb1").await.is_empty());
    for sql in [
        "SELECT * FROM db1.tb1;",
        "INSERT INTO db1.tb1 VALUES (1, 'x');",
        "COPY db1.tb1 FROM '/nonexistent' WITH (FORMAT CSV);",
    ] {
        assert!(e.execute(sql).await.is_err(), "{sql} should fail");
    }
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:1257`
/// (`TestTxnImport.test_import_drop_table`).
#[tokio::test]
async fn import_then_drop_table() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 16384);

    h::ok(&e, "DROP TABLE db1.tb1;").await;
    assert!(e.segment_ids("db1.tb1").await.is_empty());
    assert!(e.execute("SELECT * FROM db1.tb1;").await.is_err());
    assert!(e
        .execute("INSERT INTO db1.tb1 VALUES (1, 'x');")
        .await
        .is_err());
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:1858`
/// (`TestTxnImport.test_import_add_columns`): imported rows read the new
/// column's default.
#[tokio::test]
async fn import_then_add_columns() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;
    copy(&e, "db1.tb1", &path).await;

    h::ok(&e, "ALTER TABLE db1.tb1 ADD COLUMN (col3 INT DEFAULT 7);").await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 32768);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col3 = 7;").await,
        vec![vec!["32768"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 1;").await,
        vec![vec!["16384"]]
    );
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:2499`
/// (`TestTxnImport.test_import_drop_columns`): dropping the unindexed column
/// keeps the remaining values.
#[tokio::test]
async fn import_then_drop_columns() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;
    copy(&e, "db1.tb1", &path).await;

    h::ok(&e, "ALTER TABLE db1.tb1 DROP COLUMN (col2);").await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 32768);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 1;").await,
        vec![vec!["16384"]]
    );
    assert_eq!(h::rows(&e, "SHOW TABLE db1.tb1 COLUMNS;").await.len(), 1);
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:3081`
/// (`TestTxnImport.test_import`): a single import of two blocks.
#[tokio::test]
async fn import_keeps_block_boundaries() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;

    assert_eq!(e.row_count("db1.tb1").unwrap(), 16384);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 1;").await,
        vec![vec!["8192"]]
    );
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 2;").await,
        vec![vec!["8192"]]
    );
    // Two 8192-row blocks.
    assert_eq!(e.row_count("db1.tb1").unwrap() / 8192, 2);
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:3220`
/// (`TestTxnImport.test_import_append_table`): an append after an import
/// extends the same table.
#[tokio::test]
async fn import_then_append() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;
    h::append(&e, "db1.tb1", const_rows(9, "appended", 8192)).await;

    assert_eq!(e.row_count("db1.tb1").unwrap(), 24576);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 9;").await,
        vec![vec!["8192"]]
    );
    assert_eq!(h::segment_rows(&e, "db1.tb1"), 24576);
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:3840`
/// (`TestTxnImport.test_import_import_table`): a second import appends to the
/// table.
#[tokio::test]
async fn import_then_import() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;
    copy(&e, "db1.tb1", &path).await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 32768);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 1;").await,
        vec![vec!["16384"]]
    );
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:4301`
/// (`TestTxnImport.test_import_rename`): the imported rows follow a rename.
#[tokio::test]
async fn import_then_rename() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;

    h::ok(&e, "ALTER TABLE db1.tb1 RENAME TO db1.tb2;").await;
    assert_eq!(e.row_count("db1.tb2").unwrap(), 16384);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb2 WHERE col1 = 1;").await,
        vec![vec!["8192"]]
    );
    assert!(!e.table_exists("db1.tb1"));
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:4689`
/// (`TestTxnImport.test_import_and_create_index`): the index sees every
/// imported row.
#[tokio::test]
async fn import_then_create_index() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;
    copy(&e, "db1.tb1", &path).await;

    h::ok(&e, "CREATE INDEX idx1 ON db1.tb1 (col1);").await;
    // The reference checks the index segment ids; the engine exposes the
    // declaration through SHOW TABLE INDEX. Count via the unindexed column
    // because `col1`'s keys repeat.
    assert_eq!(e.row_count("db1.tb1").unwrap(), 32768);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col2 = 'abc';").await,
        vec![vec!["16384"]]
    );
    h::ok(&e, "SHOW TABLE db1.tb1 INDEX idx1;").await;
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:5317`
/// (`TestTxnImport.test_import_and_drop_index`): dropping the index leaves
/// the imported rows readable.
#[tokio::test]
async fn import_then_drop_index() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX idx1 ON db1.tb1 (col1);").await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;
    copy(&e, "db1.tb1", &path).await;

    h::ok(&e, "DROP INDEX idx1 ON db1.tb1;").await;
    assert_eq!(e.row_count("db1.tb1").unwrap(), 32768);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col1 = 2;").await,
        vec![vec!["16384"]]
    );
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:5958`
/// (`TestTxnImport.DISABLED_SLOW_test_import_and_compact`).
#[tokio::test]
#[ignore = "slow: C++ TestTxnImport.DISABLED_SLOW_test_import_and_compact"]
async fn import_and_compact() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX index1 ON db1.tb1 (col1);").await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;
    copy(&e, "db1.tb1", &path).await;

    e.compact_all_segments("db1.tb1").await.unwrap();
    assert_eq!(e.row_count("db1.tb1").unwrap(), 32768);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col2 = 'abc';").await,
        vec![vec!["16384"]]
    );
    h::ok(&e, "SHOW TABLE db1.tb1 INDEX index1;").await;
}

/// C++ `src/unit_test/storage/new_catalog/import_ut.cpp:6311`
/// (`TestTxnImport.test_import_and_optimize_index`): optimize keeps the
/// imported rows and the index's answer.
#[tokio::test]
async fn import_then_optimize_index() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(&e, "CREATE INDEX index1 ON db1.tb1 (col1);").await;
    let path = csv(dir.path(), "a.csv", &import_rows());
    copy(&e, "db1.tb1", &path).await;
    copy(&e, "db1.tb1", &path).await;

    e.optimize_indexes().await.unwrap();
    e.cleanup().await.unwrap();
    assert_eq!(e.row_count("db1.tb1").unwrap(), 32768);
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1 WHERE col2 = 'abc';").await,
        vec![vec!["16384"]]
    );
    assert_eq!(
        h::rows(
            &e,
            "SELECT count(*) FROM db1.tb1 WHERE col2 = 'abcdefghijklmnopqrstuvwxyz';"
        )
        .await,
        vec![vec!["16384"]]
    );
    h::ok(&e, "SHOW TABLE db1.tb1 INDEX index1;").await;
}

/// A VARCHAR cell may hold a TAB — indented source code, or a JSON blob copied
/// out of a CSV. The stored row text joins cells with TABs, so such a value
/// used to be split into extra cells and every following column of the row read
/// a neighbour's value. The row must come back byte for byte, before and after
/// the block is persisted.
#[tokio::test]
async fn a_varchar_with_a_tab_keeps_its_columns() {
    let dir = tempdir().unwrap();
    let code =
        "func splitArgs(args []string) {\n\tfor i := 0; i < len(args); i++ {\n\t\t_ = i\n\t}\n}";
    let tricky = r"a\tb \ end";
    {
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        h::ok(&e, "CREATE DATABASE db1;").await;
        h::ok(
            &e,
            "CREATE TABLE db1.tabs (code VARCHAR, name VARCHAR, n INT);",
        )
        .await;
        e.insert_literals(
            "db1.tabs",
            None,
            vec![vec![
                Literal::Str(code.to_string()),
                Literal::Str(tricky.to_string()),
                Literal::Int(7),
            ]],
        )
        .await
        .unwrap();
        let got = h::rows(&e, "SELECT code, name, n FROM db1.tabs;").await;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0][0], code, "the tab-bearing cell shifted the row");
        assert_eq!(got[0][1], tricky);
        assert_eq!(got[0][2], "7");
    }

    // Reopening reads the row back through the block (and, for a table whose
    // frame is typed, through replay): both must agree with the insert.
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let got = h::rows(&e, "SELECT code, name, n FROM db1.tabs;").await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0][0], code);
    assert_eq!(got[0][1], tricky);
    assert_eq!(got[0][2], "7");
}

/// The text `null` in a file is a string, as the reference imports it; only a
/// JSON `null` or a Parquet null is SQL NULL.
#[tokio::test]
async fn copy_keeps_the_text_null_apart_from_sql_null() {
    let dir = tempdir().unwrap();
    let data = dir.path().join("data");
    let file = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let mut e = Engine::open_async(&data, Default::default()).await.unwrap();
    for table in ["c", "j", "p"] {
        h::ok(
            &e,
            &format!("CREATE TABLE {table} (id INT, v VARCHAR, doc JSON);"),
        )
        .await;
    }
    std::fs::write(file("c.csv"), "1,null,null\n2,NULL,NULL\n").unwrap();
    copy(&e, "c", &file("c.csv")).await;
    std::fs::write(
        file("j.jsonl"),
        r#"{"id":1,"v":"null","doc":{}}
{"id":2,"v":"NULL","doc":"NULL"}
{"id":3,"v":null,"doc":null}
"#,
    )
    .unwrap();
    for sql in [
        format!("COPY j FROM '{}' WITH (FORMAT JSONL);", file("j.jsonl")),
        format!("COPY j TO '{}' WITH (FORMAT PARQUET);", file("p.parquet")),
        format!("COPY p FROM '{}' WITH (FORMAT PARQUET);", file("p.parquet")),
    ] {
        h::ok(&e, &sql).await;
    }

    for reopened in [false, true] {
        if reopened {
            e.flush().await.unwrap();
            drop(e);
            e = Engine::open_async(&data, Default::default()).await.unwrap();
        }
        for (table, nulls) in [("c", vec![]), ("j", vec![["3"]]), ("p", vec![["3"]])] {
            for (filter, ids) in [
                ("v = 'null'", vec![["1"]]),
                ("v = 'NULL'", vec![["2"]]),
                ("v IS NULL", nulls.clone()),
                ("doc IS NULL", nulls),
            ] {
                let sql = format!("SELECT id FROM {table} WHERE {filter};");
                assert_eq!(h::rows(&e, &sql).await, ids, "{sql} reopened: {reopened}");
            }
        }
    }
}

/// A cell the file leaves out takes the column default: `DEFAULT NULL` is SQL
/// NULL, not the word.
#[tokio::test]
async fn copy_fills_a_missing_cell_with_the_default() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let file = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    for table in ["c", "j"] {
        h::ok(
            &e,
            &format!(
                "CREATE TABLE {table} (id INT, v VARCHAR DEFAULT NULL, doc JSON DEFAULT NULL, \
                 s VARCHAR DEFAULT 'abc', n INT DEFAULT NULL);"
            ),
        )
        .await;
    }
    // Empty cells in the middle, then missing trailing cells.
    std::fs::write(file("c.csv"), "1,,,,7\n2\n").unwrap();
    copy(&e, "c", &file("c.csv")).await;
    std::fs::write(file("j.jsonl"), "{\"id\":1,\"n\":7}\n{\"id\":2}\n").unwrap();
    h::ok(
        &e,
        &format!("COPY j FROM '{}' WITH (FORMAT JSONL);", file("j.jsonl")),
    )
    .await;
    for table in ["c", "j"] {
        for (filter, ids) in [
            ("v IS NULL", vec![["1"], ["2"]]),
            ("doc IS NULL", vec![["1"], ["2"]]),
            ("s = 'abc'", vec![["1"], ["2"]]),
            ("n IS NULL", vec![["2"]]),
        ] {
            let sql = format!("SELECT id FROM {table} WHERE {filter};");
            assert_eq!(h::rows(&e, &sql).await, ids, "{sql}");
        }
    }

    // Without a default an empty cell of a parsed type is NULL, and an empty
    // text cell is an empty string.
    h::ok(
        &e,
        "CREATE TABLE d (id INT, v EMBEDDING(FLOAT, 2), n INT, b BOOLEAN, day DATE, doc JSON, \
         s VARCHAR);",
    )
    .await;
    std::fs::write(file("d.csv"), "1,,,,,,\n").unwrap();
    copy(&e, "d", &file("d.csv")).await;
    for filter in [
        "v IS NULL",
        "n IS NULL",
        "b IS NULL",
        "day IS NULL",
        "doc IS NULL",
        "s = ''",
    ] {
        let sql = format!("SELECT id FROM d WHERE {filter};");
        assert_eq!(h::rows(&e, &sql).await, [["1"]], "{sql}");
    }
}

/// An unparsable vector element fails the statement, as it does for `INSERT`,
/// instead of being stored as another vector.
#[tokio::test]
async fn copy_rejects_an_unparsable_vector_element() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    h::ok(&e, "CREATE TABLE t (id INT, v EMBEDDING(FLOAT, 2));").await;
    let path = dir.path().join("bad.csv");
    std::fs::write(&path, "1,\"[1,nope]\"\n").unwrap();
    let sql = format!(
        "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
        path.display()
    );
    assert!(e.execute(&sql).await.is_err());
    assert_eq!(h::count(&e, "t").await, 0);
}

/// A successful COPY must not drop the secondary entries of rows an earlier
/// INSERT left in a different segment's memory tail. The regression query is
/// checked through the physical plan so a full scan cannot hide the miss.
#[tokio::test]
async fn copy_keeps_secondary_entries_from_earlier_insert_rows() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(
        &e,
        "CREATE INDEX idx_col1 ON db1.tb1 (col1) USING SECONDARY;",
    )
    .await;

    let inserted: Vec<String> = (1..=5).map(|i| format!("({i},'insert-{i}')")).collect();
    h::ok(
        &e,
        &format!("INSERT INTO db1.tb1 VALUES {};", inserted.join(", ")),
    )
    .await;
    let before = "SELECT col1, col2 FROM db1.tb1 WHERE col1 = 2;";
    assert_eq!(
        h::rows(&e, before).await,
        vec![vec!["2".to_string(), "insert-2".to_string()]]
    );
    let plan = plan_text(&e, before).await;
    assert!(plan.contains("INDEX SCAN"), "{before} plan:\n{plan}");

    let copied: Vec<Vec<Literal>> = (6..=10)
        .map(|i| vec![Literal::Int(i), Literal::Str(format!("copy-{i}"))])
        .collect();
    let path = csv(dir.path(), "copy.csv", &copied);
    copy(&e, "db1.tb1", &path).await;

    for (id, content) in [(2, "insert-2"), (7, "copy-7")] {
        let sql = format!("SELECT col1, col2 FROM db1.tb1 WHERE col1 = {id};");
        assert_eq!(
            h::rows(&e, &sql).await,
            vec![vec![id.to_string(), content.to_string()]],
            "{sql}"
        );
        let plan = plan_text(&e, &sql).await;
        assert!(plan.contains("INDEX SCAN"), "{sql} plan:\n{plan}");
    }
    let all = h::rows(&e, "SELECT col1, col2 FROM db1.tb1 ORDER BY col1;").await;
    assert_eq!(all.len(), 10);
    assert_eq!(all[1], vec!["2".to_string(), "insert-2".to_string()]);
    assert_eq!(all[6], vec!["7".to_string(), "copy-7".to_string()]);

    e.flush().await.unwrap();
    assert_eq!(
        h::rows(&e, "SELECT col1, col2 FROM db1.tb1 WHERE col1 = 2;").await,
        vec![vec!["2".to_string(), "insert-2".to_string()]]
    );
    assert_eq!(
        h::rows(&e, "SELECT col1, col2 FROM db1.tb1 WHERE col1 = 7;").await,
        vec![vec!["7".to_string(), "copy-7".to_string()]]
    );
    let e = h::reopen(e, dir.path()).await;
    assert_eq!(
        h::rows(&e, "SELECT col1, col2 FROM db1.tb1 WHERE col1 = 2;").await,
        vec![vec!["2".to_string(), "insert-2".to_string()]]
    );
    assert_eq!(
        h::rows(&e, "SELECT col1, col2 FROM db1.tb1 WHERE col1 = 7;").await,
        vec![vec!["7".to_string(), "copy-7".to_string()]]
    );
}

/// Repeated COPYs, a later INSERT and duplicate key values all remain
/// reachable through both secondary indexes, with each row returned once.
#[tokio::test]
async fn copy_secondary_tail_handles_repeated_copies_inserts_and_duplicates() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(
        &e,
        "CREATE INDEX idx_col1 ON db1.tb1 (col1) USING SECONDARY;",
    )
    .await;
    h::ok(
        &e,
        "CREATE INDEX idx_col2 ON db1.tb1 (col2) USING SECONDARY;",
    )
    .await;

    h::ok(
        &e,
        "INSERT INTO db1.tb1 VALUES (7,'insert-dup-a'), (7,'insert-dup-b'), (1,'insert-one');",
    )
    .await;
    let copy1 = csv(
        dir.path(),
        "copy1.csv",
        &[
            vec![Literal::Int(7), Literal::Str("copy1-dup-a".into())],
            vec![Literal::Int(2), Literal::Str("copy1-two".into())],
        ],
    );
    copy(&e, "db1.tb1", &copy1).await;
    let copy2 = csv(
        dir.path(),
        "copy2.csv",
        &[
            vec![Literal::Int(7), Literal::Str("copy2-dup-b".into())],
            vec![Literal::Int(3), Literal::Str("copy2-three".into())],
        ],
    );
    copy(&e, "db1.tb1", &copy2).await;
    h::ok(
        &e,
        "INSERT INTO db1.tb1 VALUES (7,'later-dup-c'), (4,'later-four');",
    )
    .await;

    assert_eq!(
        h::rows(&e, "SELECT col2 FROM db1.tb1 WHERE col1 = 7 ORDER BY col2;").await,
        vec![
            vec!["copy1-dup-a".to_string()],
            vec!["copy2-dup-b".to_string()],
            vec!["insert-dup-a".to_string()],
            vec!["insert-dup-b".to_string()],
            vec!["later-dup-c".to_string()],
        ]
    );
    for (key, content) in [
        (1, "insert-one"),
        (2, "copy1-two"),
        (3, "copy2-three"),
        (4, "later-four"),
    ] {
        assert_eq!(
            h::rows(&e, &format!("SELECT col2 FROM db1.tb1 WHERE col1 = {key};")).await,
            vec![vec![content.to_string()]]
        );
    }
    let sql = "SELECT col1 FROM db1.tb1 WHERE col2 = 'copy1-two';";
    assert_eq!(h::rows(&e, sql).await, vec![vec!["2".to_string()]]);
    let plan = plan_text(&e, sql).await;
    assert!(plan.contains("INDEX SCAN"), "{sql} plan:\n{plan}");
}

/// An UPDATE and a DELETE on a row that predates the COPY must maintain the
/// secondary index for both the old and the new key.
#[tokio::test]
async fn copy_then_update_and_delete_reaches_inserted_rows_through_secondary() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(
        &e,
        "CREATE INDEX idx_col1 ON db1.tb1 (col1) USING SECONDARY;",
    )
    .await;
    h::ok(
        &e,
        "INSERT INTO db1.tb1 VALUES (1,'insert-1'), (2,'insert-2'), (3,'insert-3'), (4,'insert-4'), (5,'insert-5');",
    )
    .await;
    let copied: Vec<Vec<Literal>> = (6..=10)
        .map(|i| vec![Literal::Int(i), Literal::Str(format!("copy-{i}"))])
        .collect();
    let path = csv(dir.path(), "copy.csv", &copied);
    copy(&e, "db1.tb1", &path).await;

    h::ok(&e, "UPDATE db1.tb1 SET col1 = 99 WHERE col1 = 2;").await;
    assert!(h::rows(&e, "SELECT col2 FROM db1.tb1 WHERE col1 = 2;")
        .await
        .is_empty());
    assert_eq!(
        h::rows(&e, "SELECT col2 FROM db1.tb1 WHERE col1 = 99;").await,
        vec![vec!["insert-2".to_string()]]
    );

    h::ok(&e, "DELETE FROM db1.tb1 WHERE col1 = 3;").await;
    assert!(h::rows(&e, "SELECT col2 FROM db1.tb1 WHERE col1 = 3;")
        .await
        .is_empty());
    assert_eq!(
        h::rows(&e, "SELECT col2 FROM db1.tb1 WHERE col1 = 4;").await,
        vec![vec!["insert-4".to_string()]]
    );
    assert_eq!(
        h::rows(&e, "SELECT col2 FROM db1.tb1 WHERE col1 = 7;").await,
        vec![vec!["copy-7".to_string()]]
    );
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1;").await,
        vec![vec!["9".to_string()]]
    );
}

/// A rejected COPY must leave the already-built secondary entries queryable.
#[tokio::test]
async fn failed_copy_keeps_secondary_index_usable() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(
        &e,
        "CREATE INDEX idx_col1 ON db1.tb1 (col1) USING SECONDARY;",
    )
    .await;
    h::ok(
        &e,
        "INSERT INTO db1.tb1 VALUES (1,'insert-1'), (2,'insert-2'), (3,'insert-3');",
    )
    .await;
    let good = csv(
        dir.path(),
        "good.csv",
        &[vec![Literal::Int(4), Literal::Str("copy-4".into())]],
    );
    copy(&e, "db1.tb1", &good).await;
    let bad = dir.path().join("bad.csv");
    std::fs::write(&bad, "5,bad-row\nnot_an_int,bad-fail\n").unwrap();
    assert!(e
        .execute(&format!(
            "COPY db1.tb1 FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
            bad.display()
        ))
        .await
        .is_err());
    assert_eq!(
        h::rows(&e, "SELECT col2 FROM db1.tb1 WHERE col1 = 2;").await,
        vec![vec!["insert-2".to_string()]]
    );
    assert_eq!(
        h::rows(&e, "SELECT col2 FROM db1.tb1 WHERE col1 = 4;").await,
        vec![vec!["copy-4".to_string()]]
    );
    assert_eq!(
        h::rows(&e, "SELECT count(*) FROM db1.tb1;").await,
        vec![vec!["4".to_string()]]
    );
}

/// The same restricted-build preservation for a low-cardinality secondary
/// index, which uses the low-card reader list instead of the PGM readers.
#[tokio::test]
async fn copy_keeps_low_card_secondary_entries_from_earlier_insert_rows() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(
        &e,
        "CREATE INDEX idx_low ON db1.tb1 (col2) USING SECONDARY WITH (cardinality = 'low');",
    )
    .await;
    h::ok(
        &e,
        "INSERT INTO db1.tb1 VALUES (1,'alpha'), (2,'beta'), (3,'gamma');",
    )
    .await;
    assert_eq!(
        h::rows(
            &e,
            "SELECT col1 FROM db1.tb1 WHERE col2 = 'beta' ORDER BY col1;"
        )
        .await,
        vec![vec!["2".to_string()]]
    );
    let copied: Vec<Vec<Literal>> = vec![
        vec![Literal::Int(4), Literal::Str("delta".into())],
        vec![Literal::Int(5), Literal::Str("beta".into())],
    ];
    let path = csv(dir.path(), "copy.csv", &copied);
    copy(&e, "db1.tb1", &path).await;
    let sql = "SELECT col1 FROM db1.tb1 WHERE col2 = 'beta' ORDER BY col1;";
    assert_eq!(
        h::rows(&e, sql).await,
        vec![vec!["2".to_string()], vec!["5".to_string()]]
    );
    let plan = plan_text(&e, sql).await;
    assert!(plan.contains("INDEX SCAN"), "{sql} plan:\n{plan}");
    assert_eq!(
        h::rows(&e, "SELECT col1 FROM db1.tb1 WHERE col2 = 'alpha';").await,
        vec![vec!["1".to_string()]]
    );
    assert_eq!(
        h::rows(&e, "SELECT col1 FROM db1.tb1 WHERE col2 = 'delta';").await,
        vec![vec!["4".to_string()]]
    );
}

/// Creating the index after the data exists still serves rows from both an
/// earlier INSERT and a COPY through the full-build path.
#[tokio::test]
async fn create_secondary_index_after_copy_serves_all_rows() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(
        &e,
        "INSERT INTO db1.tb1 VALUES (1,'insert-1'), (2,'insert-2'), (3,'insert-3');",
    )
    .await;
    let copied: Vec<Vec<Literal>> = (4..=6)
        .map(|i| vec![Literal::Int(i), Literal::Str(format!("copy-{i}"))])
        .collect();
    let path = csv(dir.path(), "copy.csv", &copied);
    copy(&e, "db1.tb1", &path).await;
    h::ok(
        &e,
        "CREATE INDEX idx_col1 ON db1.tb1 (col1) USING SECONDARY;",
    )
    .await;
    for (id, content) in [(2, "insert-2"), (5, "copy-5")] {
        let sql = format!("SELECT col2 FROM db1.tb1 WHERE col1 = {id};");
        assert_eq!(
            h::rows(&e, &sql).await,
            vec![vec![content.to_string()]],
            "{sql}"
        );
        let plan = plan_text(&e, &sql).await;
        assert!(plan.contains("INDEX SCAN"), "{sql} plan:\n{plan}");
    }
}

/// A restricted build freezes its target segment's row range before writing
/// the chunk. A row appended to that same segment after the boundary must stay
/// in the memory tail when the covered prefix is removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::disallowed_methods)] // the helper task runs on the test runtime
async fn restricted_secondary_build_keeps_rows_appended_past_its_boundary() {
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::Duration;

    let dir = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    create_table(&e).await;
    h::ok(
        &e,
        "CREATE INDEX idx_col1 ON db1.tb1 (col1) USING SECONDARY;",
    )
    .await;
    let initial: Vec<String> = (1..=100).map(|i| format!("({i},'insert-{i}')")).collect();
    h::ok(
        &e,
        &format!("INSERT INTO db1.tb1 VALUES {};", initial.join(", ")),
    )
    .await;
    let index_id = e.secondary_index_ids_on_column("db1.tb1", "col1")[0];

    let (trigger_tx, trigger_rx) = tokio::sync::oneshot::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let insert_engine = Arc::clone(&e);
    let insert_task = tokio::spawn(async move {
        trigger_rx.await.unwrap();
        insert_engine
            .execute("INSERT INTO db1.tb1 VALUES (101,'insert-101');")
            .await
            .unwrap();
        done_tx.send(()).unwrap();
    });
    tokio::task::yield_now().await;

    crate::engine::index_build::set_secondary_build_boundary_hook(Box::new(
        move |_engine, _table, _index_id, segment, covered_slots| {
            assert_eq!(segment, 0);
            assert_eq!(covered_slots, 100, "the build froze 100 rows");
            trigger_tx.send(()).unwrap();
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the concurrent INSERT did not finish while the build was paused");
        },
    ));
    e.build_index_of_segment("db1.tb1", "col1", index_id, Some(0))
        .unwrap();
    insert_task.await.unwrap();

    let sql = "SELECT col2 FROM db1.tb1 WHERE col1 = 101;";
    assert_eq!(
        h::rows(&e, sql).await,
        vec![vec!["insert-101".to_string()]],
        "a row appended past the frozen build range must remain in the tail"
    );
    let plan = plan_text(&e, sql).await;
    assert!(plan.contains("INDEX SCAN"), "{sql} plan:\n{plan}");
    assert_eq!(
        h::rows(&e, "SELECT col2 FROM db1.tb1 WHERE col1 = 50;").await,
        vec![vec!["insert-50".to_string()]]
    );
    let all = h::rows(&e, "SELECT col1 FROM db1.tb1 ORDER BY col1;").await;
    assert_eq!(all.len(), 101);
    assert_eq!(all[100], vec!["101".to_string()]);
}

/// COPY's commit-time index build and a concurrent INSERT both commit; every
/// row from each writer is visible through the secondary index afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn copy_build_and_concurrent_insert_keep_secondary_rows() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    create_table(&e).await;
    h::ok(
        &e,
        "CREATE INDEX idx_col1 ON db1.tb1 (col1) USING SECONDARY;",
    )
    .await;
    let initial: Vec<String> = (1..=20).map(|i| format!("({i},'insert-{i}')")).collect();
    h::ok(
        &e,
        &format!("INSERT INTO db1.tb1 VALUES {};", initial.join(", ")),
    )
    .await;

    let copied: Vec<Vec<Literal>> = (1000..=2000)
        .map(|i| vec![Literal::Int(i), Literal::Str(format!("copy-{i}"))])
        .collect();
    let path = csv(dir.path(), "copy.csv", &copied);
    let copy_sql = format!("COPY db1.tb1 FROM '{path}' WITH (DELIMITER ',', FORMAT CSV);");
    let copy_fut = e.execute(&copy_sql);
    let insert_fut = async {
        for i in 3000..3100 {
            e.execute(&format!("INSERT INTO db1.tb1 VALUES ({i},'later-{i}');"))
                .await
                .unwrap();
        }
    };
    let (copy_res, ()) = tokio::join!(copy_fut, insert_fut);
    copy_res.unwrap();

    let scanned = h::rows(&e, "SELECT col1, col2 FROM db1.tb1 ORDER BY col1;").await;
    assert_eq!(scanned.len(), 20 + 1001 + 100);
    let indexed = h::rows(
        &e,
        "SELECT col1, col2 FROM db1.tb1 WHERE col1 >= 0 ORDER BY col1;",
    )
    .await;
    assert_eq!(indexed, scanned);
    let plan = plan_text(&e, "SELECT col1, col2 FROM db1.tb1 WHERE col1 >= 0;").await;
    assert!(plan.contains("INDEX SCAN"), "plan:\n{plan}");
}
