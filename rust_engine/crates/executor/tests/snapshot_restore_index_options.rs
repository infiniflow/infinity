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

#[tokio::test]
async fn each_fulltext_index_of_a_column_answers_after_a_restore_as_before() {
    // Rows written before the indexes are created, and after; and a
    // sparse-gram index whose name sorts before the regular one's.
    for (setup, queries) in [
        (
            [ROWS, FRENCH_ON_DOC, ENGLISH_ON_DOC],
            [
                ("doc@ft_a", "(famil)", vec![1]),
                ("doc@ft_b", "(famili)", vec![1]),
                ("doc@ft_b", "(famil)", vec![]),
            ],
        ),
        (
            [FRENCH_ON_DOC, ENGLISH_ON_DOC, ROWS],
            [
                ("doc@ft_a", "(famil)", vec![1]),
                ("doc@ft_b", "(famili)", vec![1]),
                ("doc@ft_b", "(famil)", vec![]),
            ],
        ),
        (
            [ENGLISH_ON_DOC, SPARSEGRAM_ON_DOC, ROWS],
            [
                ("doc@ft_b", "(famil)", vec![]),
                ("doc@ft_s", "(famil)", vec![1]),
                ("doc@ft_s", "(maison)", vec![2, 3]),
            ],
        ),
        (
            [ROWS, ENGLISH_ON_DOC, SPARSEGRAM_FIRST_ON_DOC],
            [
                ("doc@ft_b", "(famil)", vec![]),
                ("doc@ft_0", "(famil)", vec![1]),
                ("doc@ft_0", "(maison)", vec![2, 3]),
            ],
        ),
    ] {
        let dir = scratch_dir().await;
        let mut before = Vec::new();
        {
            let engine = open(&dir).await;
            run(&engine, &[CREATE_TABLE]).await;
            run(&engine, &setup).await;
            for (target, query, want) in &queries {
                let hits = search(&engine, target, query).await;
                assert_eq!(sorted_ids(&hits), *want, "{setup:?}: {target} {query}");
                before.push(hits);
            }
            snapshot_drop_restore(&engine).await;
            for ((target, query, _), before) in queries.iter().zip(&before) {
                let after = search(&engine, target, query).await;
                assert!(
                    same_hits(&after, before),
                    "{setup:?}: {target} {query} after the restore: {after:?} vs {before:?}"
                );
            }
        }
        let engine = open(&dir).await;
        for ((target, query, _), before) in queries.iter().zip(&before) {
            let after = search(&engine, target, query).await;
            assert!(
                same_hits(&after, before),
                "{setup:?}: {target} {query} after a restart: {after:?} vs {before:?}"
            );
        }
    }
}
