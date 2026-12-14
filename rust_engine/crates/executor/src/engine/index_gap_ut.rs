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

//! A row that only the WAL holds must be in the secondary index after a reopen.
//!
//! `rebuild_indexes` fills a secondary index's gap from the stored rows: the
//! blocks hold the checkpointed rows, and the append buffer holds everything
//! replayed above them. A lookup that reads the index (rather than falling back
//! to a scan) has to name those buffered rows too, or a point query on a value
//! written after the last checkpoint returns nothing after a crash.
//!
//! The check reads the index **directly** (`Engine::index_lookup`), not through
//! a query: the planner's rewrite happens at execution and would hide a lookup
//! that declined.

use super::*;

/// The `id` column of each row of `table`, keyed by the row id the index stores.
async fn id_by_row(e: &Engine, table: &str) -> HashMap<u64, i64> {
    e.fetch_rows_with_ids(table)
        .await
        .unwrap()
        .into_iter()
        .map(|(seq, row)| match row[0] {
            Value::Int(id) => (seq as u64, id),
            ref other => panic!("id {other:?}"),
        })
        .collect()
}

/// The first batch is checkpointed into the blocks; the second is only in the
/// WAL when the engine goes away, so reopening replays it into the append
/// buffer and `rebuild_indexes` has to index it as the gap.
#[tokio::test]
async fn a_gap_row_is_in_the_secondary_index_after_a_replay() {
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, k INT);").await.unwrap();
    e.execute("CREATE INDEX i ON t (k);").await.unwrap();
    e.execute("INSERT INTO t VALUES (0,0),(1,1),(2,2),(3,3),(4,4),(5,5),(6,6),(7,7);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    e.execute("INSERT INTO t VALUES (8,8),(9,9),(10,10),(11,11),(12,12),(13,13),(14,14),(15,15);")
        .await
        .unwrap();
    // No flush: rows 8..15 exist only in the WAL.
    drop(e);

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let id_of = id_by_row(&e, "t").await;
    assert_eq!(id_of.len(), 16, "the replay lost rows");

    // 0 and 7 came from the checkpoint's blocks; 8 and 15 only from the WAL.
    for (k, row) in [(0i64, 0i64), (7, 7), (8, 8), (15, 15)] {
        let seqs = e
            .index_lookup("t", "k", &Literal::Int(k))
            .unwrap_or_else(|| panic!("the index on k does not answer k={k}"));
        let mut ids: Vec<i64> = seqs
            .iter()
            .filter_map(|seq| id_of.get(seq).copied())
            .collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            vec![row],
            "k={k} (row id {row}) is not named by the index after the replay"
        );
    }
}
