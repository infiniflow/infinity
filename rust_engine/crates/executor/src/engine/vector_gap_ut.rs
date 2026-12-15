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

//! A row that only the WAL holds must be answered by a **real vector query**
//! after a reopen — and by the same query again after the checkpoint that
//! follows.
//!
//! The HNSW graph lives in memory: a reopen has no chunk to load for rows the
//! recovery has not sealed, so `recover_mem_index` rebuilds the graph from the
//! stored rows and a `SEARCH MATCH VECTOR` must reach those rows directly.
//! This is the acceptance the typed side map needs: the read path must not
//! fall back to rendering the buffered vectors as text, or the graph the
//! recovery built would disagree with the buffer the read path consults.

use super::*;
use tempfile::tempdir;

async fn rows(e: &Engine, sql: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for result in e.execute(sql).await.unwrap() {
        if let QueryResult::Rows { .. } = result {
            for row in result.rows_text() {
                out.push(row);
            }
        }
    }
    out
}

fn hwm_kb(status: impl AsRef<std::path::Path>) -> Option<u64> {
    std::fs::read_to_string(status)
        .ok()?
        .lines()
        .find(|l| l.starts_with("VmHWM:"))
        .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
}

#[test]
fn rss_telemetry_is_optional_without_procfs() {
    let dir = tempdir().unwrap();
    let status = dir.path().join("status");
    assert_eq!(hwm_kb(&status), None);
    std::fs::write(&status, "Name:\texecutor\nVmHWM:\t123 kB\n").unwrap();
    assert_eq!(hwm_kb(&status), Some(123));
}

#[tokio::test]
async fn pg_budget_charges_a_typed_embedding_before_evaluating_is_not_null() {
    use crate::blocks::BoundedPage;
    use crate::engine::pg_compat::materialization::Materialization;

    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE t (id INT, v EMBEDDING(FLOAT,128)); INSERT INTO t VALUES (1, NULL);")
        .await
        .unwrap();
    let col = engine.table_schema_ids("t").unwrap()[1];
    let key = engine.table_key("t");
    {
        let mut tables = engine.tables.lock().unwrap();
        let pending = &mut tables.get_mut(&key).unwrap().pending_rows;
        pending.put_vectors(col, [(pending.row_id(0), vec![0.0; 128])]);
    }

    let predicate = expression::Expr::IsNull(Box::new(expression::Expr::Column(1)), true);
    let page = BoundedPage {
        end: 1,
        predicate: Some(&predicate),
        predicate_columns: &[1],
    };
    let mut budget = Materialization::new(1024);
    let limited = engine.read_columns_batch_bounded("t", &[0], None, &mut budget, Some(&page));
    assert!(matches!(limited, Err(common::Error::ResourceLimit(_))));
    let mut budget = Materialization::new(64 * 1024);
    let batch = engine
        .read_columns_batch_bounded("t", &[0], None, &mut budget, Some(&page))
        .unwrap()
        .unwrap();
    assert_eq!(batch.row_count, 1);
}

#[tokio::test]
async fn pg_budget_charges_projected_pending_text() {
    use crate::engine::pg_compat::materialization::{self, Materialization};

    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let body = "x".repeat(4096);
    engine
        .execute(&format!(
            "CREATE TABLE t (body VARCHAR); INSERT INTO t VALUES ('{body}');"
        ))
        .await
        .unwrap();

    let budget = std::sync::Arc::new(std::sync::Mutex::new(Materialization::new(1024)));
    let result =
        materialization::scope(budget, async { engine.fetch_column_from("t", 0, 0) }).await;
    assert!(matches!(result, Err(common::Error::ResourceLimit(_))));

    let budget = std::sync::Arc::new(std::sync::Mutex::new(Materialization::new(1024)));
    let result = materialization::scope(budget, async {
        engine.pending_columns_from("t", 0..usize::MAX, &[0], &Default::default())
    })
    .await;
    assert!(matches!(result, Err(common::Error::ResourceLimit(_))));
    assert_eq!(
        engine.fetch_column_from("t", 0, 0).unwrap(),
        [(0, expression::Value::Str(body))]
    );
}

/// Batch 0..8 is checkpointed into the blocks; batch 8..15 is only in the WAL
/// when the engine goes away. After the reopen, a nearest-neighbour query on
/// one of the WAL rows must be answered from the graph the recovery rebuilt —
/// and after the checkpoint that follows, the same rows must survive a second
/// reopen from the chunk the checkpoint-side dump wrote.
#[tokio::test]
async fn a_gap_row_is_answered_by_a_vector_query_after_a_replay_and_a_checkpoint() {
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE hv (id INT, v EMBEDDING(FLOAT,4));")
        .await
        .unwrap();
    e.execute("CREATE INDEX hv_i ON hv (v) USING HNSW WITH (metric = l2);")
        .await
        .unwrap();
    let mut sql = String::from("INSERT INTO hv VALUES ");
    for i in 0..8 {
        sql.push_str(&format!("({i}, [{i}.0, 0.0, 0.0, 0.0]),"));
    }
    sql.pop();
    sql.push(';');
    e.execute(&sql).await.unwrap();
    e.flush().await.unwrap();
    let mut sql = String::from("INSERT INTO hv VALUES ");
    for i in 8..16 {
        sql.push_str(&format!("({i}, [{i}.0, 0.0, 0.0, 0.0]),"));
    }
    sql.pop();
    sql.push(';');
    e.execute(&sql).await.unwrap();
    // No flush: rows 8..15 exist only in the WAL.
    drop(e);

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    use crate::blocks::engine::BufferedVectorCell;
    use crate::engine::pg_compat::materialization::{self, Materialization};
    let entry_bytes = std::mem::size_of::<(usize, BufferedVectorCell)>() * 2;
    let budget = std::sync::Arc::new(std::sync::Mutex::new(Materialization::new(entry_bytes)));
    let limited =
        materialization::scope(budget, async { e.pending_vector_cells("hv", 1, None) }).await;
    assert!(matches!(limited, Err(common::Error::ResourceLimit(_))));
    let cells = e.pending_vector_cells("hv", 1, None).unwrap();
    assert_eq!(cells.len(), 8, "expected eight replayed rows in the buffer");
    let mut found = false;
    for (_, cell) in cells {
        let BufferedVectorCell::Typed(vector) = cell else {
            panic!("the WAL tail must use the typed buffer");
        };
        found |= vector == [15.0, 0.0, 0.0, 0.0];
    }
    assert!(found);

    // The first vector query after the recovery: the graph is the one the
    // walk rebuilt, and the read path must serve it without rendering the
    // buffered vectors back to text.
    let t_first = std::time::Instant::now();
    let r = rows(
        &e,
        "SELECT id FROM hv SEARCH MATCH VECTOR (v, [15.0, 0.0, 0.0, 0.0], 'float', 'l2', 1);",
    )
    .await;
    let first_query = t_first.elapsed();
    assert_eq!(
        r,
        vec![vec!["15".to_string()]],
        "the WAL row 15 is not answered by the rebuilt graph"
    );

    // The checkpoint the 20s background task would run: rows into blocks.
    e.flush().await.unwrap();
    drop(e);

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let r = rows(
        &e,
        "SELECT id FROM hv SEARCH MATCH VECTOR (v, [15.0, 0.0, 0.0, 0.0], 'float', 'l2', 1);",
    )
    .await;
    assert_eq!(
        r,
        vec![vec!["15".to_string()]],
        "row 15 is lost across the post-checkpoint reopen"
    );

    println!(
        "vector_gap_ut: first_query_us={} hwm_kb={:?}",
        first_query.as_micros(),
        hwm_kb("/proc/self/status")
    );
}
