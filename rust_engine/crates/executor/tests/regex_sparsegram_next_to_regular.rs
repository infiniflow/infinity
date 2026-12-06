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

//! `regex()` on a column with a sparse-gram `FULLTEXT` index and a regular one
//! returns the rows the pattern matches, before and after a restart.
//!
//! The rewrite narrows `regex()` through the sparse-gram index when the column
//! resolves to it: in-process, when it was created last; after a restart, when
//! its name sorts first.

use executor::{Engine, QueryResult};

const ROWS: &str = "INSERT INTO t VALUES (1, 'harmful chemical reaction'), \
                    (2, 'chemical processes are harmful'), (3, 'nothing here'), \
                    (4, 'abcdefgh famil xyz'), (5, 'medical chemicals'), \
                    (6, 'the chemist'), (7, 'typical local'), (8, 'go to it');";

fn sparsegram(name: &str) -> String {
    format!("CREATE INDEX {name} ON t (doc) USING FULLTEXT WITH (analyzer='sparsegram-3-12');")
}

fn regular(name: &str) -> String {
    format!("CREATE INDEX {name} ON t (doc) USING FULLTEXT WITH (analyzer='standard');")
}

async fn scratch_dir() -> tempfile::TempDir {
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    tempfile::tempdir_in(scratch).unwrap()
}

async fn open(dir: &tempfile::TempDir) -> Engine {
    Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap()
}

/// The `id` of each row `sql` returns, sorted.
async fn ids(engine: &Engine, sql: &str) -> Vec<i64> {
    match &engine.execute(sql).await.unwrap()[0] {
        QueryResult::Rows { rows, .. } => {
            let mut ids: Vec<i64> = rows
                .iter()
                .map(|row| row[0].to_slt_string().parse().unwrap())
                .collect();
            ids.sort_unstable();
            ids
        }
        other => panic!("{sql}: expected rows, got {other:?}"),
    }
}

/// Each statement with the rows it must return.
fn statements(sparsegram: &str) -> Vec<(String, Vec<i64>)> {
    // Substrings inside a word (`hemic`, `armful`, `cdefg`, `ical`), which
    // only the sparse-gram index holds; and whole words, which the regular
    // index holds too.
    let mut statements: Vec<(String, Vec<i64>)> = [
        ("hemic", vec![1, 2, 5]),
        ("armful", vec![1, 2]),
        ("cdefg", vec![4]),
        ("ical", vec![1, 2, 5, 7]),
        ("chemical (reaction|processes)", vec![1, 2]),
        ("abcdefgh", vec![4]),
    ]
    .into_iter()
    .map(|(pattern, want)| {
        (
            format!("SELECT id FROM t WHERE regex(doc, '{pattern}');"),
            want,
        )
    })
    .collect();
    // A hand-written filter that names the sparse-gram index: `chemical` is
    // in rows 1, 2 and 5, and `to`, shorter than the index's grams, in row 8.
    for (text, want) in [("chemical", vec![1, 2, 5]), ("to", vec![8])] {
        statements.push((
            format!(
                "SELECT id FROM t WHERE \
                 filter_fulltext('doc', '{text}', 'index={sparsegram};operator=and');"
            ),
            want,
        ));
    }
    statements
}

#[tokio::test]
async fn regex_answers_next_to_a_regular_fulltext_index() {
    // The sparse-gram index created last, or first; its name sorting first,
    // or last; and the rows written before the indexes, or after. The last
    // setup never narrows through the sparse-gram index: a control.
    for (setup, sparse) in [
        (
            vec![ROWS.to_owned(), regular("ft_b"), sparsegram("ft_s")],
            "ft_s",
        ),
        (
            vec![regular("ft_b"), sparsegram("ft_s"), ROWS.to_owned()],
            "ft_s",
        ),
        (
            vec![ROWS.to_owned(), sparsegram("a_sg"), regular("b_std")],
            "a_sg",
        ),
        (
            vec![ROWS.to_owned(), sparsegram("ft_s"), regular("ft_b")],
            "ft_s",
        ),
    ] {
        let dir = scratch_dir().await;
        {
            let engine = open(&dir).await;
            engine
                .execute("CREATE TABLE t (id INTEGER, doc VARCHAR);")
                .await
                .unwrap();
            for sql in &setup {
                engine.execute(sql).await.unwrap();
            }
            for (sql, want) in statements(sparse) {
                assert_eq!(ids(&engine, &sql).await, want, "{setup:?}: {sql}");
            }
        }
        let engine = open(&dir).await;
        for (sql, want) in statements(sparse) {
            assert_eq!(
                ids(&engine, &sql).await,
                want,
                "{setup:?}: {sql} after a restart"
            );
        }
    }
}

/// Another column's sparse-gram index with the same analyzer is not the one
/// `regex()` on `doc` narrows through.
#[tokio::test]
async fn regex_narrows_through_its_own_columns_sparsegram_index() {
    // The rewrite used to pick the index by analyzer across all columns, in
    // hash order, so each fresh engine had its own chance of naming
    // `title_sg`.
    for _ in 0..8 {
        let dir = scratch_dir().await;
        let engine = open(&dir).await;
        for sql in [
            "CREATE TABLE t (id INTEGER, title VARCHAR, doc VARCHAR);",
            "INSERT INTO t VALUES (1, 'one', 'harmful chemical reaction'), \
             (2, 'two', 'chemical processes are harmful'), (3, 'three', 'nothing here');",
            "CREATE INDEX title_sg ON t (title) USING FULLTEXT \
             WITH (analyzer='sparsegram-3-12');",
            "CREATE INDEX ft_b ON t (doc) USING FULLTEXT WITH (analyzer='standard');",
            "CREATE INDEX doc_sg ON t (doc) USING FULLTEXT \
             WITH (analyzer='sparsegram-3-12');",
        ] {
            engine.execute(sql).await.unwrap();
        }
        assert_eq!(
            ids(&engine, "SELECT id FROM t WHERE regex(doc, 'hemic');").await,
            vec![1, 2]
        );
    }
}
