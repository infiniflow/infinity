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

//! Each regular `FULLTEXT` index of a column answers `MATCH TEXT` after a
//! restart with the rows it answered before, and a sparse-gram index next to
//! one leaves the column answering.

use executor::{Engine, QueryResult};

const CREATE_TABLE: &str = "CREATE TABLE t (id INTEGER, doc VARCHAR);";
const ROWS: &str = "INSERT INTO t VALUES (1, 'running families run family'), \
                    (2, 'la maison bleue'), (3, 'les maisons bleues');";
const MORE_ROWS: &str = "INSERT INTO t VALUES (4, 'families again');";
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

/// The `id` of each row `sql` returns, sorted.
async fn select_ids(engine: &Engine, sql: &str) -> Vec<i64> {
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

fn sorted_ids(hits: &[(i64, f64)]) -> Vec<i64> {
    let mut ids: Vec<i64> = hits.iter().map(|(id, _)| *id).collect();
    ids.sort_unstable();
    ids
}

fn assert_same_hits(got: &[(i64, f64)], want: &[(i64, f64)], what: &str) {
    assert_eq!(got.len(), want.len(), "{what}: {got:?} vs {want:?}");
    for ((got_id, a), (want_id, b)) in got.iter().zip(want) {
        assert_eq!(got_id, want_id, "{what}: {got:?} vs {want:?}");
        assert!((a - b).abs() < 1e-5, "{what}: {got:?} vs {want:?}");
    }
}

/// Asks each index to dump its in-memory part into a chunk. A dump may be
/// skipped, and the tests do not check that a chunk was written.
async fn dump(engine: &Engine, indexes: &[&str]) {
    for index in indexes {
        engine.dump_index_transaction("t", index).await.unwrap();
    }
}

// The French stem of `families` is `famil` and the English one `famili`;
// row 1 holds `families`, and row 4, once inserted, does too.

#[tokio::test]
async fn every_fulltext_index_of_a_column_is_loaded_at_open() {
    let queries = [
        ("doc@ft_a", "(famil)", vec![1, 4]),
        ("doc@ft_b", "(famili)", vec![1, 4]),
        ("doc@ft_b", "(famil)", vec![]),
    ];
    // Rows written before the indexes are created, and after; with the
    // indexes asked to dump before every restart, and without; and with the
    // index created second sorting first by name.
    for (setup, dumped) in [
        ([ROWS, FRENCH_ON_DOC, ENGLISH_ON_DOC], false),
        ([ROWS, ENGLISH_ON_DOC, FRENCH_ON_DOC], false),
        ([FRENCH_ON_DOC, ENGLISH_ON_DOC, ROWS], false),
        ([ROWS, FRENCH_ON_DOC, ENGLISH_ON_DOC], true),
        ([FRENCH_ON_DOC, ENGLISH_ON_DOC, ROWS], true),
    ] {
        let case = format!("{setup:?}, dumped: {dumped}");
        let dir = scratch_dir().await;
        let mut before = Vec::new();
        {
            let engine = open(&dir).await;
            run(&engine, &[CREATE_TABLE]).await;
            run(&engine, &setup).await;
            run(&engine, &[MORE_ROWS]).await;
            for (target, query, _) in &queries {
                before.push(search(&engine, target, query).await);
            }
            if dumped {
                dump(&engine, &["ft_a", "ft_b"]).await;
            }
        }
        let engine = open(&dir).await;
        for ((target, query, want), before) in queries.iter().zip(&before) {
            let what = format!("{case}: {target} {query} after a restart");
            let after = search(&engine, target, query).await;
            assert_eq!(sorted_ids(&after), *want, "{what}: {after:?}");
            assert_same_hits(&after, before, &what);
        }

        // A row written after the restart reaches both indexes, and is still
        // there after the next one.
        run(
            &engine,
            &["INSERT INTO t VALUES (5, 'families once more');"],
        )
        .await;
        let written = [("doc@ft_a", "(famil)"), ("doc@ft_b", "(famili)")];
        let mut hits_after_write = Vec::new();
        for (target, query) in written {
            let hits = search(&engine, target, query).await;
            assert_eq!(
                sorted_ids(&hits),
                vec![1, 4, 5],
                "{case}: {target} after a write: {hits:?}"
            );
            hits_after_write.push(hits);
        }
        if dumped {
            dump(&engine, &["ft_a", "ft_b"]).await;
        }
        drop(engine);
        let engine = open(&dir).await;
        for ((target, query), hits) in written.iter().zip(&hits_after_write) {
            let again = search(&engine, target, query).await;
            assert_same_hits(
                &again,
                hits,
                &format!("{case}: {target} {query} after a second restart"),
            );
        }
    }
}

/// With a sparse-gram index next to a regular one, the regular index and
/// `regex()` must answer after a restart as before it. This does not check
/// that the sparse-gram index itself is loaded: `regex()` returns the same
/// rows without it.
#[tokio::test]
async fn a_sparsegram_index_leaves_its_column_answering_after_a_restart() {
    let regex = "SELECT id FROM t WHERE regex(doc, 'maison');";
    // Rows written before the indexes and after, and a sparse-gram index
    // whose name sorts before the regular one's.
    for setup in [
        [ENGLISH_ON_DOC, SPARSEGRAM_ON_DOC, ROWS],
        [ROWS, ENGLISH_ON_DOC, SPARSEGRAM_ON_DOC],
        [ENGLISH_ON_DOC, SPARSEGRAM_FIRST_ON_DOC, ROWS],
    ] {
        let dir = scratch_dir().await;
        let (before, regex_before) = {
            let engine = open(&dir).await;
            run(&engine, &[CREATE_TABLE]).await;
            run(&engine, &setup).await;
            (
                search(&engine, "doc@ft_b", "(famili)").await,
                select_ids(&engine, regex).await,
            )
        };
        assert_eq!(sorted_ids(&before), vec![1], "{setup:?}");
        assert_eq!(regex_before, vec![2, 3], "{setup:?}");
        let engine = open(&dir).await;
        let after = search(&engine, "doc@ft_b", "(famili)").await;
        assert_same_hits(
            &after,
            &before,
            &format!("{setup:?}: doc@ft_b after a restart"),
        );
        assert_eq!(
            select_ids(&engine, regex).await,
            regex_before,
            "{setup:?}: regex after a restart"
        );
    }
}
