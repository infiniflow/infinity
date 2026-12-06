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

//! A column-less field query, `MATCH TEXT ('', 'doc:<word>', …)`, answers as
//! `MATCH TEXT ('doc', '<word>', …)` on a column with two `FULLTEXT` indexes,
//! before and after a restart.
//!
//! Both score against the index a plain `MATCH` resolves to. The field query
//! analyzed the word with the column's entry in the analyzer map instead: the
//! index created last, or after a restart the first by name.

use executor::{Engine, QueryResult};

const ROWS: &str = "INSERT INTO t VALUES (1, 'running families run family'), \
                    (2, 'la maison bleue'), (3, 'les maisons bleues'), \
                    (4, 'harmful chemical reaction');";

fn fulltext(name: &str, analyzer: &str) -> String {
    format!("CREATE INDEX {name} ON t (doc) USING FULLTEXT WITH (analyzer='{analyzer}');")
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

/// Each `(id, score)` row `sql` returns, sorted by id.
async fn hits(engine: &Engine, sql: &str) -> Vec<(i64, f64)> {
    match &engine.execute(sql).await.unwrap()[0] {
        QueryResult::Rows { rows, .. } => {
            let mut hits: Vec<(i64, f64)> = rows
                .iter()
                .map(|row| {
                    (
                        row[0].to_slt_string().parse().unwrap(),
                        row[1].to_slt_string().parse().unwrap(),
                    )
                })
                .collect();
            hits.sort_by_key(|(id, _)| *id);
            hits
        }
        other => panic!("{sql}: expected rows, got {other:?}"),
    }
}

/// The ids of the rows `sql` returns, sorted.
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

/// `(word, rows)` for [`ROWS`] alone.
const ROWS_ANSWERS: [(&str, &[i64]); 3] =
    [("famili", &[1]), ("families", &[1]), ("maison", &[2, 3])];

/// For each `(word, want)`, the field query and the plain one return the same
/// rows with the same scores, and the plain one returns `want`.
async fn assert_field_query_answers(engine: &Engine, what: &str, cases: &[(&str, &[i64])]) {
    for &(word, want) in cases {
        let plain = hits(
            engine,
            &format!("SELECT id, SCORE() FROM t SEARCH MATCH TEXT ('doc', '{word}', 'topn=10');"),
        )
        .await;
        let field = hits(
            engine,
            &format!("SELECT id, SCORE() FROM t SEARCH MATCH TEXT ('', 'doc:{word}', 'topn=10');"),
        )
        .await;
        let ids: Vec<i64> = plain.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, want, "{what}: MATCH TEXT ('doc', '{word}')");
        let same = plain.len() == field.len()
            && plain
                .iter()
                .zip(&field)
                .all(|(a, b)| a.0 == b.0 && (a.1 - b.1).abs() < 1e-4);
        assert!(
            same,
            "{what}: 'doc:{word}' gave {field:?}, 'doc' gave {plain:?}"
        );
    }
}

#[tokio::test]
async fn a_field_query_answers_as_a_plain_match_on_its_column() {
    // The column's entry in the analyzer map is not the one a plain `MATCH`
    // resolves to (the first index by name that is not sparse-gram): before
    // a restart, when another index was created last; after it, when another
    // index's name sorts first.
    for indexes in [
        [
            fulltext("ft_b", "standard"),
            fulltext("ft_0", "sparsegram-3-12"),
        ],
        [
            fulltext("ft_0", "sparsegram-3-12"),
            fulltext("ft_b", "standard"),
        ],
        [fulltext("ft_a", "standard"), fulltext("ft_z", "ngram-3")],
        [
            fulltext("ft_a", "standard-french"),
            fulltext("ft_b", "standard"),
        ],
    ] {
        let dir = scratch_dir().await;
        {
            let engine = open(&dir).await;
            engine
                .execute("CREATE TABLE t (id INTEGER, doc VARCHAR);")
                .await
                .unwrap();
            engine.execute(ROWS).await.unwrap();
            for sql in &indexes {
                engine.execute(sql).await.unwrap();
            }
            assert_field_query_answers(&engine, &format!("{indexes:?}"), &ROWS_ANSWERS).await;
        }
        {
            let engine = open(&dir).await;
            assert_field_query_answers(
                &engine,
                &format!("{indexes:?} after a restart"),
                &ROWS_ANSWERS,
            )
            .await;
            engine.execute("FLUSH DATA;").await.unwrap();
        }
        let engine = open(&dir).await;
        assert_field_query_answers(
            &engine,
            &format!("{indexes:?} after a checkpoint and a restart"),
            &ROWS_ANSWERS,
        )
        .await;
    }
}

/// After `DROP INDEX` of one of a column's two `FULLTEXT` indexes, a query
/// on the column is analyzed as the index that is left, as a table with only
/// that index is.
#[tokio::test]
async fn a_dropped_index_no_longer_analyzes_queries_on_its_column() {
    let dir = scratch_dir().await;
    let engine = open(&dir).await;
    for sql in [
        "CREATE TABLE t (id INTEGER, doc VARCHAR);",
        "INSERT INTO t VALUES (1, 'running families run family'), (2, 'la maison bleue'), \
         (3, 'les maisons bleues'), (5, 'run'), (9, 'families running maisons');",
        &fulltext("ft_a", "standard"),
        &fulltext("ft_z", "keyword"),
        // The index left answers at once: the drop used to leave it reported
        // as not loaded until another statement rebuilt it.
        "DROP INDEX ft_a ON t;",
    ] {
        engine.execute(sql).await.unwrap();
    }
    // `keyword` keeps each word as written: `families` is in rows 1 and 9,
    // and `famili` in none.
    for (word, want) in [
        ("families", vec![1, 9]),
        ("maisons", vec![3, 9]),
        ("famili", vec![]),
    ] {
        let plain = hits(
            &engine,
            &format!("SELECT id, SCORE() FROM t SEARCH MATCH TEXT ('doc', '{word}', 'topn=10');"),
        )
        .await;
        let field = hits(
            &engine,
            &format!("SELECT id, SCORE() FROM t SEARCH MATCH TEXT ('', 'doc:{word}', 'topn=10');"),
        )
        .await;
        let ids = |hits: &[(i64, f64)]| hits.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        assert_eq!(ids(&plain), want, "MATCH TEXT ('doc', '{word}')");
        assert_eq!(ids(&field), want, "MATCH TEXT ('', 'doc:{word}')");
    }
}

/// `regex()` finds its rows after `DROP INDEX` of a column's sparse-gram
/// index, and after the same name is then created again without an analyzer
/// and a row is written, before and after a restart.
///
/// The running process kept the dropped index's analyzer as the column's, so
/// `regex()` was rewritten to read a sparse-gram index that no longer existed
/// and admitted no row.
#[tokio::test]
async fn regex_reads_the_column_after_its_sparse_gram_index_is_dropped() {
    async fn assert_regex_answers(engine: &Engine, what: &str, cases: &[(&str, &[i64])]) {
        for &(pattern, want) in cases {
            let sql = format!("SELECT id FROM t WHERE regex(doc, '{pattern}');");
            assert_eq!(
                ids(engine, &sql).await,
                want,
                "{what}: regex(doc, '{pattern}')"
            );
        }
    }
    let recreate = [
        "CREATE INDEX ft_a ON t (doc) USING FULLTEXT;",
        "INSERT INTO t VALUES (5, 'families of chemicals');",
    ];
    let after_drop_answers: [(&str, &[i64]); 2] = [("famil", &[1]), ("hemic", &[4])];
    let after_recreate_answers: [(&str, &[i64]); 2] = [("famil", &[1, 5]), ("hemic", &[4, 5])];
    // `regex()` is the first statement after the drop in the first run, so
    // nothing else has read the analyzers again before it.
    for (after_drop, cases) in [
        (&[][..], after_drop_answers),
        (&recreate[..], after_recreate_answers),
    ] {
        let dir = scratch_dir().await;
        {
            let engine = open(&dir).await;
            for sql in [
                "CREATE TABLE t (id INTEGER, doc VARCHAR);",
                ROWS,
                &fulltext("ft_z", "standard"),
                &fulltext("ft_a", "sparsegram-3-12"),
                "DROP INDEX ft_a ON t;",
            ]
            .into_iter()
            .chain(after_drop.iter().copied())
            {
                engine.execute(sql).await.unwrap();
            }
            assert_regex_answers(&engine, &format!("{after_drop:?}"), &cases).await;
        }
        let engine = open(&dir).await;
        assert_regex_answers(&engine, &format!("{after_drop:?} after a restart"), &cases).await;
    }
}

/// `DROP INDEX` of a column's `standard` index next to a `keyword` one, then
/// the same name created again without an analyzer: the new index is built,
/// written and queried with `standard`, the analyzer its catalog record names,
/// before and after a restart.
///
/// The running process recorded no analyzer for it, so it took the column's
/// other index's `keyword` until a restart, which read `standard` back.
#[tokio::test]
async fn an_index_recreated_without_an_analyzer_is_standard_next_to_a_keyword_one() {
    // `standard` stems: `famili` and `chemical` match the rows written before
    // and after the index was created again.
    let cases: [(&str, &[i64]); 3] = [
        ("famili", &[1, 5]),
        ("maison", &[2, 3]),
        ("chemical", &[4, 5]),
    ];
    let dir = scratch_dir().await;
    {
        let engine = open(&dir).await;
        for sql in [
            "CREATE TABLE t (id INTEGER, doc VARCHAR);",
            ROWS,
            &fulltext("ft_a", "standard"),
            &fulltext("ft_z", "keyword"),
            "DROP INDEX ft_a ON t;",
            // A query between the two DDLs: the analyzers are read as they
            // are after the drop, so the re-create has to read them again.
            "SELECT id FROM t WHERE filter_fulltext('doc', 'maison');",
            "CREATE INDEX ft_a ON t (doc) USING FULLTEXT;",
            "INSERT INTO t VALUES (5, 'Chemicals of families');",
        ] {
            engine.execute(sql).await.unwrap();
        }
        assert_field_query_answers(&engine, "in the process", &cases).await;
    }
    let engine = open(&dir).await;
    assert_field_query_answers(&engine, "after a restart", &cases).await;
}
