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

//! An index built from rows the table already holds sees each `VARCHAR` cell
//! as the text it was stored as.
//!
//! The rows an index build, an import or a reopen reads back used to have
//! their type guessed from the text, so `'007'` came back as the integer 7,
//! `'1e3'` as the float 1000 and `'-0'` as 0. A secondary index keyed the hash
//! of that number's text and a full-text index its token, and a lookup of the
//! cell's own text found nothing. A row the index took from an insert was
//! keyed by its text, so the answer depended on how the row reached the index.

use super::*;
use std::path::Path;
use tempfile::tempdir;

/// Cells that read like a number, a boolean or an empty string - leading
/// zeros, decimals, an exponent, a negative zero, a negative integer, `iNF`,
/// `true`, empty text - and one that does not.
const CELLS: [&str; 10] = [
    "007",
    "1.5",
    "1.50",
    "1e3",
    "-0",
    "-1",
    "iNF",
    "true",
    "",
    "plain text",
];

async fn open(dir: &Path) -> Engine {
    Engine::open_async(dir, Default::default()).await.unwrap()
}

async fn ids(e: &Engine, sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    for result in e.execute(sql).await.unwrap() {
        if let QueryResult::Rows { .. } = result {
            out.extend(result.rows_text().into_iter().map(|row| row[0].clone()));
        }
    }
    out.sort_by_key(|id| id.parse::<i64>().unwrap());
    out
}

/// Rows `from..to` of `table`, row `i` holding `CELLS[i % CELLS.len()]`.
async fn insert(e: &Engine, table: &str, from: usize, to: usize) {
    let values: Vec<String> = (from..to)
        .map(|i| format!("({i}, '{}')", CELLS[i % CELLS.len()]))
        .collect();
    e.execute(&format!(
        "INSERT INTO {table} VALUES {};",
        values.join(", ")
    ))
    .await
    .unwrap();
}

/// `table` answers `v = '<cell>'` for every cell as the unindexed copy `u`
/// does, and `u` answers with the rows that hold the cell.
async fn check(e: &Engine, table: &str, rows: usize, context: &str) {
    for cell in CELLS {
        let want: Vec<String> = (0..rows)
            .filter(|i| CELLS[i % CELLS.len()] == cell)
            .map(|i| i.to_string())
            .collect();
        let scan = ids(e, &format!("SELECT id FROM u WHERE v = '{cell}';")).await;
        assert_eq!(scan, want, "{context}: the unindexed copy, v = '{cell}'");
        let got = ids(e, &format!("SELECT id FROM {table} WHERE v = '{cell}';")).await;
        assert_eq!(got, scan, "{context}: {table}, v = '{cell}'");
    }
}

/// Both layouts a secondary index is written in: its build over rows the
/// table holds (`b`), a dump of the rows its memory tail took from inserts
/// (`d`), and a reopen that maps the chunks or indexes the rows again.
#[tokio::test]
async fn a_varchar_index_finds_a_number_like_cell_by_its_text() {
    for option in ["", " WITH (cardinality = low)"] {
        let dir = tempdir().unwrap();
        let e = open(dir.path()).await;
        for table in ["b", "d", "u"] {
            e.execute(&format!("CREATE TABLE {table} (id INT, v VARCHAR);"))
                .await
                .unwrap();
        }
        insert(&e, "b", 0, 36).await;
        insert(&e, "u", 0, 36).await;
        e.flush().await.unwrap();
        e.execute(&format!("CREATE INDEX i ON b (v){option};"))
            .await
            .unwrap();
        check(&e, "b", 36, &format!("build{option}")).await;

        e.execute(&format!("CREATE INDEX i ON d (v){option};"))
            .await
            .unwrap();
        insert(&e, "d", 0, 36).await;
        e.dump_index_transaction("d", "i").await.unwrap();
        check(&e, "d", 36, &format!("dump{option}")).await;
        e.flush().await.unwrap();
        drop(e);

        let e = open(dir.path()).await;
        check(&e, "b", 36, &format!("build{option}, reopened")).await;
        check(&e, "d", 36, &format!("dump{option}, reopened")).await;
    }
}

/// `MATCH TEXT` on `b` (indexed over rows it held) and `f` (indexed row by
/// row) finds each number-like cell by its own text, not by a number's.
async fn check_fulltext(e: &Engine, context: &str) {
    let rows_of = |cell: &str| -> Vec<String> {
        (0..36usize)
            .filter(|i| CELLS[i % CELLS.len()] == cell)
            .map(|i| i.to_string())
            .collect()
    };
    for table in ["b", "f"] {
        for (term, want) in [
            ("007", rows_of("007")),
            ("1e3", rows_of("1e3")),
            ("7", Vec::new()),
            ("1000", Vec::new()),
        ] {
            let got = ids(
                e,
                &format!("SELECT id FROM {table} SEARCH MATCH TEXT (v, '{term}', 100);"),
            )
            .await;
            assert_eq!(got, want, "{context}: {table}, MATCH '{term}'");
        }
    }
}

/// A full-text index over rows the table holds tokenizes each cell's text,
/// as one fed row by row does: `'007'` is the term `007`, not `7`, and `'1e3'`
/// is `1e3`, not `1000`. A reopen indexes the rows no chunk holds the same way.
#[tokio::test]
async fn a_fulltext_index_built_over_rows_tokenizes_a_number_like_cell_as_text() {
    let dir = tempdir().unwrap();
    let e = open(dir.path()).await;
    for table in ["b", "f"] {
        e.execute(&format!("CREATE TABLE {table} (id INT, v VARCHAR);"))
            .await
            .unwrap();
    }
    insert(&e, "b", 0, 36).await;
    e.flush().await.unwrap();
    e.execute("CREATE INDEX x ON b (v) USING FULLTEXT;")
        .await
        .unwrap();
    e.execute("CREATE INDEX x ON f (v) USING FULLTEXT;")
        .await
        .unwrap();
    insert(&e, "f", 0, 36).await;
    check_fulltext(&e, "in the session").await;
    e.flush().await.unwrap();
    drop(e);

    let e = open(dir.path()).await;
    check_fulltext(&e, "reopened").await;
}

/// `fetch_rows_including_deleted_wanted` resolves column types through the
/// qualified, lower-cased table key (`db2.t`), not the raw argument: a
/// same-named table in `default_db` with an `INT` column (or a mixed-case
/// name) must not make `db2.t`'s `VARCHAR` cell `'007'` decode as `7`.
#[tokio::test]
async fn varchar_readback_uses_qualified_table_schema_in_another_db() {
    let dir = tempdir().unwrap();
    let e = open(dir.path()).await;
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.execute("CREATE DATABASE db2;").await.unwrap();
    e.execute("USE db2;").await.unwrap();
    e.execute("CREATE TABLE t (id INT, v VARCHAR);")
        .await
        .unwrap();
    e.execute("INSERT INTO t VALUES (1, '007'), (2, 'plain text');")
        .await
        .unwrap();
    e.flush().await.unwrap();
    e.execute("CREATE INDEX x ON t (v) USING FULLTEXT;")
        .await
        .unwrap();

    for raw in ["t", "DB2.T"] {
        let rows = e.fetch_rows_including_deleted_wanted(raw, 0, None).unwrap();
        assert_eq!(rows.len(), 2, "{raw}");
        assert_eq!(
            rows[0].1[1],
            Value::Str("007".to_string()),
            "{raw}: db2.t.v must decode as VARCHAR text"
        );
    }

    assert_eq!(
        ids(&e, "SELECT id FROM t SEARCH MATCH TEXT (v, '007', 10);").await,
        vec!["1"]
    );
    assert_eq!(
        ids(&e, "SELECT id FROM t SEARCH MATCH TEXT (v, '7', 10);").await,
        Vec::<String>::new()
    );
}
