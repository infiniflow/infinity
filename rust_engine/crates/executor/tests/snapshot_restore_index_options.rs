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

//! A table restored from a snapshot keeps each index's `WITH` options, and
//! each `FULLTEXT` index of a column answers `MATCH TEXT` as it did before the
//! snapshot, after the restore and after a restart.

use executor::{Engine, QueryResult};

const CREATE_TABLE: &str = "CREATE TABLE t (id INTEGER, doc VARCHAR);";
const ROWS: &str = "INSERT INTO t VALUES (1, 'running families run family'), \
                    (2, 'la maison bleue'), (3, 'les maisons bleues');";
const FRENCH_ON_DOC: &str =
    "CREATE INDEX ft_a ON t (doc) USING FULLTEXT WITH (analyzer='standard-french');";
const ENGLISH_ON_DOC: &str =
    "CREATE INDEX ft_b ON t (doc) USING FULLTEXT WITH (analyzer='standard');";
const SPARSEGRAM_ON_DOC: &str =
    "CREATE INDEX ft_s ON t (doc) USING FULLTEXT WITH (analyzer='sparsegram-3-12');";
const SPARSEGRAM_FIRST_ON_DOC: &str =
    "CREATE INDEX ft_0 ON t (doc) USING FULLTEXT WITH (analyzer='sparsegram-3-12');";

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

async fn run(engine: &Engine, statements: &[&str]) {
    for sql in statements {
        engine.execute(sql).await.unwrap();
    }
}

/// Snapshots `t`, drops it and restores it from the snapshot.
async fn snapshot_drop_restore(engine: &Engine) {
    run(
        engine,
        &[
            "CREATE SNAPSHOT s ON TABLE default_db.t;",
            "DROP TABLE t;",
            "RESTORE TABLE SNAPSHOT s;",
        ],
    )
    .await;
}

/// `(id, score)` per returned row, in rank order.
async fn search(engine: &Engine, target: &str, query: &str) -> Vec<(i64, f64)> {
    let sql =
        format!("SELECT id, SCORE() FROM t SEARCH MATCH TEXT ('{target}', '{query}', 'topn=10');");
    match &engine.execute(&sql).await.unwrap()[0] {
        QueryResult::Rows { rows, .. } => rows
            .iter()
            .map(|row| {
                let id = row[0].to_slt_string().parse().unwrap();
                let score = row[1].to_slt_string().parse().unwrap();
                (id, score)
            })
            .collect(),
        other => panic!("{target} {query}: expected rows, got {other:?}"),
    }
}

fn sorted_ids(hits: &[(i64, f64)]) -> Vec<i64> {
    let mut ids: Vec<i64> = hits.iter().map(|(id, _)| *id).collect();
    ids.sort_unstable();
    ids
}

fn same_hits(a: &[(i64, f64)], b: &[(i64, f64)]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((x, s), (y, t))| x == y && (s - t).abs() < 1e-5)
}

/// The parameters `SHOW TABLE t INDEX <index>` reports for each index.
fn parameters(engine: &Engine, indexes: &[&str]) -> Vec<String> {
    indexes
        .iter()
        .map(|index| {
            engine
                .show_index_info("default_db.t", index)
                .unwrap_or_else(|| panic!("index {index} is missing"))
                .other_parameters
        })
        .collect()
}

#[tokio::test]
async fn a_restored_index_keeps_its_options() {
    let indexes = ["ft_a", "ft_s", "hv", "sec"];
    let dir = scratch_dir().await;
    let before = {
        let engine = open(&dir).await;
        run(
            &engine,
            &[
                "CREATE TABLE t (id INTEGER, doc VARCHAR, v EMBEDDING(FLOAT, 4));",
                "INSERT INTO t VALUES (1, 'la maison', [1.0, 0.0, 0.0, 0.0]);",
                FRENCH_ON_DOC,
                SPARSEGRAM_ON_DOC,
                "CREATE INDEX hv ON t (v) USING HNSW \
                 WITH (M = 8, ef_construction = 50, metric = cosine);",
                "CREATE INDEX sec ON t (id) WITH (cardinality = low);",
            ],
        )
        .await;
        let before = parameters(&engine, &indexes);
        snapshot_drop_restore(&engine).await;
        assert_eq!(parameters(&engine, &indexes), before, "after the restore");
        before
    };
    let engine = open(&dir).await;
    assert_eq!(
        parameters(&engine, &indexes),
        before,
        "after a restart that followed the restore"
    );
}

// The French stem of `families` is `famil` and the English one `famili`, and
// the sparse-gram index matches `famil` as a substring; row 1 holds
// `families`, rows 2 and 3 `maison` and `maisons`. So in each case the two
// indexes of the column answer one of the queries with different rows.

/// What `t` answers.
#[derive(Debug)]
struct Answers {
    /// Each `MATCH TEXT` query's `(id, score)` rows.
    hits: Vec<Vec<(i64, f64)>>,
    /// The ids each `regex()` pattern keeps.
    kept: Vec<Vec<i64>>,
}

async fn answers(
    engine: &Engine,
    queries: &[(&str, &str, Vec<i64>)],
    patterns: &[(&str, Vec<i64>)],
) -> Answers {
    let mut hits = Vec::new();
    for (target, query, _) in queries {
        hits.push(search(engine, target, query).await);
    }
    let mut kept = Vec::new();
    for (pattern, _) in patterns {
        let sql = format!("SELECT id FROM t WHERE regex(doc, '{pattern}');");
        match &engine.execute(&sql).await.unwrap()[0] {
            QueryResult::Rows { rows, .. } => {
                let mut ids: Vec<i64> = rows
                    .iter()
                    .map(|row| row[0].to_slt_string().parse().unwrap())
                    .collect();
                ids.sort_unstable();
                kept.push(ids);
            }
            other => panic!("{sql}: expected rows, got {other:?}"),
        }
    }
    Answers { hits, kept }
}

fn assert_same_answers(got: &Answers, want: &Answers, what: &str) {
    let same = got.hits.len() == want.hits.len()
        && got
            .hits
            .iter()
            .zip(&want.hits)
            .all(|(a, b)| same_hits(a, b))
        && got.kept == want.kept;
    assert!(same, "{what}: {got:?} vs {want:?}");
}

#[tokio::test]
async fn each_fulltext_index_of_a_column_answers_after_a_restore_as_before() {
    let patterns = [("amil", vec![1]), ("aison", vec![2, 3])];
    // Rows written before the indexes are created, and after; and a
    // sparse-gram index whose name sorts before the regular one's. `doc`
    // alone reads the index a plain `MATCH` resolves to.
    for (setup, queries) in [
        (
            [ROWS, FRENCH_ON_DOC, ENGLISH_ON_DOC],
            [
                ("doc@ft_a", "(famil)", vec![1]),
                ("doc@ft_b", "(famili)", vec![1]),
                ("doc@ft_b", "(famil)", vec![]),
                ("doc", "(famil)", vec![1]),
            ],
        ),
        (
            [FRENCH_ON_DOC, ENGLISH_ON_DOC, ROWS],
            [
                ("doc@ft_a", "(famil)", vec![1]),
                ("doc@ft_b", "(famili)", vec![1]),
                ("doc@ft_b", "(famil)", vec![]),
                ("doc", "(famil)", vec![1]),
            ],
        ),
        (
            [ENGLISH_ON_DOC, SPARSEGRAM_ON_DOC, ROWS],
            [
                ("doc@ft_b", "(famil)", vec![]),
                ("doc@ft_s", "(famil)", vec![1]),
                ("doc@ft_s", "(maison)", vec![2, 3]),
                ("doc", "(famili)", vec![1]),
            ],
        ),
        (
            [ROWS, ENGLISH_ON_DOC, SPARSEGRAM_FIRST_ON_DOC],
            [
                ("doc@ft_b", "(famil)", vec![]),
                ("doc@ft_0", "(famil)", vec![1]),
                ("doc@ft_0", "(maison)", vec![2, 3]),
                ("doc", "(famili)", vec![1]),
            ],
        ),
    ] {
        let dir = scratch_dir().await;
        let before = {
            let engine = open(&dir).await;
            run(&engine, &[CREATE_TABLE]).await;
            run(&engine, &setup).await;
            let before = answers(&engine, &queries, &patterns).await;
            for ((target, query, want), hits) in queries.iter().zip(&before.hits) {
                assert_eq!(sorted_ids(hits), *want, "{setup:?}: {target} {query}");
            }
            for ((pattern, want), kept) in patterns.iter().zip(&before.kept) {
                assert_eq!(kept, want, "{setup:?}: regex(doc, '{pattern}')");
            }
            snapshot_drop_restore(&engine).await;
            let after = answers(&engine, &queries, &patterns).await;
            assert_same_answers(&after, &before, &format!("{setup:?}: after the restore"));
            before
        };
        // The first restart replays the restore from the WAL; the second one,
        // after a checkpoint, reopens the restored table from its catalog
        // records.
        {
            let engine = open(&dir).await;
            let after = answers(&engine, &queries, &patterns).await;
            assert_same_answers(&after, &before, &format!("{setup:?}: after a restart"));
            run(&engine, &["FLUSH DATA;"]).await;
        }
        let engine = open(&dir).await;
        let after = answers(&engine, &queries, &patterns).await;
        assert_same_answers(
            &after,
            &before,
            &format!("{setup:?}: after a checkpoint and a restart"),
        );
    }
}

/// `ids` per row a `filter_fulltext` on `doc` keeps.
async fn filtered(engine: &Engine, query: &str) -> Vec<i64> {
    let sql = format!("SELECT id FROM t WHERE filter_fulltext('doc', '{query}');");
    match &engine.execute(&sql).await.unwrap()[0] {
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

#[tokio::test]
async fn an_index_ddl_after_a_restore_answers_after_the_restart_that_replays_both() {
    // The restart replays the restore, which builds the restored indexes, and
    // then the DDL. Dropping `ft_b` leaves the sparse-gram `ft_s` as the
    // column's only index, so a query on `doc` is analyzed with it; creating
    // `ft_a` makes its French analyzer the column's.
    for (ddl, queries) in [
        (
            "DROP INDEX ft_b ON t;",
            [("doc", "famili", vec![1]), ("doc", "maison", vec![2, 3])],
        ),
        (
            FRENCH_ON_DOC,
            [("doc", "famili", vec![1]), ("doc", "bleue", vec![2, 3])],
        ),
    ] {
        let dir = scratch_dir().await;
        let live = {
            let engine = open(&dir).await;
            run(
                &engine,
                &[CREATE_TABLE, ROWS, ENGLISH_ON_DOC, SPARSEGRAM_ON_DOC],
            )
            .await;
            snapshot_drop_restore(&engine).await;
            run(&engine, &[ddl]).await;
            let mut live = Vec::new();
            for (target, query, want) in &queries {
                let hits = search(&engine, target, query).await;
                assert_eq!(sorted_ids(&hits), *want, "{ddl} {target} {query}");
                live.push((hits, filtered(&engine, query).await));
            }
            live
        };
        let engine = open(&dir).await;
        for ((target, query, _), (hits, kept)) in queries.iter().zip(&live) {
            let after = search(&engine, target, query).await;
            assert!(
                same_hits(&after, hits),
                "{ddl} {target} {query} after a restart: {after:?} vs {hits:?}"
            );
            assert_eq!(
                filtered(&engine, query).await,
                *kept,
                "{ddl} filter_fulltext {query} after a restart"
            );
        }
    }
}
