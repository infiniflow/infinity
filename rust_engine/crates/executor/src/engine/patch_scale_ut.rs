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

//! Large-table checks for in-place column patches: many blocks, a segment
//! compaction, checkpoint folds, WAL replay and a sealed low-cardinality
//! secondary index rebuilt by compaction.

use super::*;

/// Row count for the scale checks: 100k by default, or `PATCH_SCALE_ROWS`
/// (a multiple of 8) for a larger one-off stress run.
fn scale_rows() -> i64 {
    std::env::var("PATCH_SCALE_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n >= 1000 && n % 8 == 0)
        .unwrap_or(100_000)
}

async fn rows(e: &Engine, sql: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for result in e.execute(sql).await.unwrap() {
        if let QueryResult::Rows { .. } = result {
            out.extend(result.rows_text());
        }
    }
    out
}

fn flat(rows: Vec<Vec<String>>) -> Vec<String> {
    rows.into_iter().map(|r| r.join("|")).collect()
}

fn csv_path(dir: &std::path::Path, name: &str, body: impl Fn(i64) -> String) -> std::path::PathBuf {
    let path = dir.join(name);
    let mut text = String::new();
    for i in 0..scale_rows() {
        text.push_str(&format!("{i},{}\n", body(i)));
    }
    std::fs::write(&path, text).unwrap();
    path
}

async fn copy_in(e: &Engine, table: &str, path: &std::path::Path) {
    e.execute(&format!(
        "COPY {table} FROM '{}' WITH ( DELIMITER ',', FORMAT CSV );",
        path.display()
    ))
    .await
    .unwrap();
}

/// Checks every live row's `(id, a, tag)` against a model of the updates.
async fn check_big(
    e: &Engine,
    expected_a: &dyn Fn(i64) -> i64,
    expected_tag: &dyn Fn(i64) -> &'static str,
) {
    let rows = e.fetch_rows("big").await.unwrap();
    assert_eq!(rows.len() as i64, scale_rows(), "row count changed");
    for row in rows {
        let id = match row[0] {
            Value::Int(i) => i,
            ref other => panic!("id {other:?}"),
        };
        let a = match row[1] {
            Value::Int(i) => i,
            ref other => panic!("a {other:?}"),
        };
        let tag = match &row[2] {
            Value::Str(s) => s.as_str(),
            other => panic!("tag {other:?}"),
        };
        assert_eq!(a, expected_a(id), "row id {id}");
        assert_eq!(tag, expected_tag(id), "row id {id}");
    }
}

async fn ids_by_id(e: &Engine, table: &str) -> HashMap<i64, usize> {
    e.fetch_rows_with_ids(table)
        .await
        .unwrap()
        .into_iter()
        .map(|(seq, row)| match row[0] {
            Value::Int(id) => (id, seq),
            ref other => panic!("id {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn large_in_place_update_across_blocks_checkpoint_wal_and_compaction() {
    let n = scale_rows();
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("CREATE TABLE big (id INT, a INT, tag VARCHAR);")
        .await
        .unwrap();
    let csv = csv_path(dir.path(), "big.csv", |i| {
        format!("{},{}", i * 3, if i % 2 == 0 { "even" } else { "odd" })
    });
    copy_in(&e, "big", &csv).await;
    e.flush().await.unwrap();
    let ids = ids_by_id(&e, "big").await;
    assert_eq!(ids.len() as i64, n);
    let segments = e.segment_row_counts("big");
    assert_eq!(segments, vec![(0, n as u64)]);
    let tag = |id: i64| if id % 2 == 0 { "even" } else { "odd" };
    check_big(&e, &|id| id * 3, &tag).await;

    // 1) 50,000 rows patched in place (spanning ~7 blocks).
    e.execute("UPDATE big SET a = a + 100 WHERE id >= 25000 AND id < 75000;")
        .await
        .unwrap();
    assert!(e.patch_cell_count("big") >= 50_000);
    assert!(e.patch_bytes("big") >= 50_000 * 16);
    assert_eq!(ids_by_id(&e, "big").await, ids, "row ids moved");
    assert_eq!(
        e.segment_row_counts("big"),
        segments,
        "in-place update must not allocate rows or segments"
    );
    let stage1 = |id: i64| {
        if (25000..75000).contains(&id) {
            id * 3 + 100
        } else {
            id * 3
        }
    };
    check_big(&e, &stage1, &tag).await;
    assert_eq!(
        flat(rows(&e, "SELECT count(*), sum(a), min(a), max(a) FROM big;").await),
        vec![format!(
            "{}|{}|0|{}",
            n,
            (0..n).map(stage1).sum::<i64>(),
            stage1(n - 1)
        )]
    );
    let hits: Vec<i64> = (0..n).filter(|id| stage1(*id) >= 150_000).collect();
    assert_eq!(
        flat(rows(&e, "SELECT count(*) FROM big WHERE a >= 150000;").await),
        vec![hits.len().to_string()]
    );
    // The columnar fast path over the patched column, with an ORDER BY.
    let batch = e
        .select_columns("SELECT id, a FROM big WHERE a >= 150000 ORDER BY id;")
        .unwrap()
        .expect("columnar select");
    assert_eq!(batch.row_count, hits.len());
    for (k, id) in hits.iter().enumerate().step_by(hits.len() / 50 + 1) {
        assert_eq!(batch.data[0].value_at(k), Value::Int(*id));
        assert_eq!(batch.data[1].value_at(k), Value::Int(stage1(*id)));
    }
    assert_eq!(
        flat(rows(&e, "SELECT id FROM big WHERE a = 90100 ORDER BY id;").await),
        vec!["30000"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM big ORDER BY a DESC, id LIMIT 3;").await),
        vec![
            (n - 1).to_string(),
            (n - 2).to_string(),
            (n - 3).to_string()
        ]
    );

    // 2) A second update whose WHERE reads the already patched column: the raw
    // bounds scan must not choose the rows from stale bytes.
    e.execute("UPDATE big SET a = a + 1000 WHERE a >= 80000 AND id < 30000;")
        .await
        .unwrap();
    let stage2 = |id: i64| {
        let a = stage1(id);
        if id < 30000 && a >= 80000 {
            a + 1000
        } else {
            a
        }
    };
    check_big(&e, &stage2, &tag).await;
    assert_eq!(ids_by_id(&e, "big").await, ids);
    let changed2: i64 = (0..n)
        .filter(|id| *id < 30000 && stage1(*id) >= 80000)
        .count() as i64;
    assert!(changed2 > 0);
    assert_eq!(
        flat(
            rows(
                &e,
                "SELECT count(*) FROM big WHERE a >= 87000 AND id < 30000;"
            )
            .await
        ),
        vec![(0..30000i64)
            .filter(|id| stage2(*id) >= 87000)
            .count()
            .to_string()]
    );

    // 3) Checkpoint folds the cells into the block files.
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("big"), 0, "checkpoint must fold");
    assert_eq!(e.patch_bytes("big"), 0, "fold must release journal bytes");
    check_big(&e, &stage2, &tag).await;
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    check_big(&e, &stage2, &tag).await;
    assert_eq!(ids_by_id(&e, "big").await, ids);
    assert_eq!(e.segment_row_counts("big"), segments);

    // 4) 40,000 rows patched in the WAL only, then crash and replay.
    e.execute("UPDATE big SET a = 777 WHERE id < 40000;")
        .await
        .unwrap();
    let stage3 = |id: i64| if id < 40000 { 777 } else { stage2(id) };
    assert!(e.patch_cell_count("big") >= 40_000);
    assert_eq!(ids_by_id(&e, "big").await, ids);
    check_big(&e, &stage3, &tag).await;
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    check_big(&e, &stage3, &tag).await;
    assert_eq!(ids_by_id(&e, "big").await, ids);

    // 5) Compaction reads all 100,000 rows through the overlay and writes the
    // merged segment with the patched values.
    e.compact_all_segments("big").await.unwrap();
    check_big(&e, &stage3, &tag).await;
    e.flush().await.unwrap();
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    check_big(&e, &stage3, &tag).await;
    assert_eq!(
        flat(rows(&e, "SELECT count(*), min(a), max(a) FROM big;").await),
        vec![format!("{}|{}|{}", n, stage3(0), stage3(n - 1))]
    );
}

#[tokio::test]
async fn large_low_cardinality_index_patch_falls_back_and_rebuilds() {
    let n = scale_rows();
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("CREATE TABLE flags (id INT, flag BOOL, v INT);")
        .await
        .unwrap();
    let csv = csv_path(dir.path(), "flags.csv", |i| {
        format!("{},{}", i % 4 == 0, i * 10)
    });
    copy_in(&e, "flags", &csv).await;
    e.flush().await.unwrap();
    let ids = ids_by_id(&e, "flags").await;
    assert_eq!(ids.len() as i64, n);
    let segments = e.segment_row_counts("flags");
    assert_eq!(segments, vec![(0, n as u64)]);
    e.execute("CREATE INDEX ff ON flags (flag);").await.unwrap();
    e.dump_index_transaction("flags", "ff").await.unwrap();
    let true_before = e
        .index_lookup("flags", "flag", &Literal::Str("true".into()))
        .expect("the sealed chunk answers before any patch");
    assert_eq!(true_before.len(), (n / 4) as usize);

    // Rows at or above N/2 are set to true in place. Before the update the
    // true rows are the multiples of 4.
    let half = n / 2;
    let true_total = n / 8 + half;
    let false_total = n - true_total;
    e.execute(&format!("UPDATE flags SET flag = true WHERE id >= {half};"))
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("flags"), half as usize);
    assert_eq!(ids_by_id(&e, "flags").await, ids, "row ids moved");
    assert_eq!(
        e.segment_row_counts("flags"),
        segments,
        "in-place update must not allocate rows or segments"
    );
    let expected_flag = |id: i64| id % 4 == 0 || id >= half;
    let verify = |rows: Vec<Vec<Value>>| {
        assert_eq!(rows.len() as i64, n);
        for (k, row) in rows.into_iter().enumerate() {
            let id = match row[0] {
                Value::Int(i) => i,
                ref other => panic!("id {other:?}"),
            };
            assert_eq!(id, k as i64);
            assert_eq!(
                row[1].to_slt_string(),
                expected_flag(id).to_string(),
                "id {id}"
            );
            assert_eq!(row[2], Value::Int(id * 10));
        }
    };

    // The dirty index is skipped, both values decode rows instead.
    assert!(e
        .index_lookup("flags", "flag", &Literal::Str("true".into()))
        .is_none());
    assert!(e
        .index_lookup("flags", "flag", &Literal::Str("false".into()))
        .is_none());
    let flag_false = || {
        Expr::Cmp(
            Box::new(Expr::Column(1)),
            parser::CmpOp::Eq,
            Box::new(Expr::Literal(Value::Str("false".into()))),
        )
    };
    assert!(e.indexed_filter_rows("flags", &[&flag_false()]).is_none());
    assert_eq!(
        flat(rows(&e, "SELECT count(*) FROM flags WHERE flag = true;").await),
        vec![true_total.to_string()]
    );
    assert_eq!(
        flat(rows(&e, "SELECT count(*) FROM flags WHERE flag = false;").await),
        vec![false_total.to_string()]
    );
    let batch = e
        .select_columns("SELECT id, flag FROM flags WHERE flag = false AND id < 100 ORDER BY id;")
        .unwrap()
        .expect("columnar select");
    assert_eq!(batch.row_count, 75);
    for k in 0..batch.row_count {
        assert_eq!(batch.data[1].value_at(k).to_slt_string(), "false");
    }
    verify(e.fetch_rows("flags").await.unwrap());

    // Checkpoint folds the cells; the stale mark keeps the old chunks out of
    // lookups, and a reopen must restore both parts.
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("flags"), 0);
    assert!(e
        .index_lookup("flags", "flag", &Literal::Str("true".into()))
        .is_none());
    assert_eq!(
        flat(rows(&e, "SELECT count(*) FROM flags WHERE flag = false;").await),
        vec![false_total.to_string()]
    );
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert!(e
        .index_lookup("flags", "flag", &Literal::Str("true".into()))
        .is_none());
    assert!(e.indexed_filter_rows("flags", &[&flag_false()]).is_none());
    assert_eq!(
        flat(rows(&e, "SELECT count(*) FROM flags WHERE flag = false;").await),
        vec![false_total.to_string()]
    );
    verify(e.fetch_rows("flags").await.unwrap());

    // Compaction rebuilds the merged segment's index from the patched rows
    // and clears the stale mark: lookups and exact masks answer again.
    e.compact_all_segments("flags").await.unwrap();
    let true_after = e
        .index_lookup("flags", "flag", &Literal::Str("true".into()))
        .expect("compaction rebuilds the low-card index");
    assert_eq!(true_after.len() as i64, true_total);
    let false_after = e
        .index_lookup("flags", "flag", &Literal::Str("false".into()))
        .expect("compaction rebuilds the low-card index");
    assert_eq!(false_after.len() as i64, false_total);
    assert_eq!(
        e.indexed_filter_rows("flags", &[&flag_false()])
            .map(|set| set.len() as i64),
        Some(false_total)
    );
    assert_eq!(
        flat(rows(&e, "SELECT count(*) FROM flags WHERE flag = true;").await),
        vec![true_total.to_string()]
    );
    verify(e.fetch_rows("flags").await.unwrap());
    e.flush().await.unwrap();
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        e.index_lookup("flags", "flag", &Literal::Str("true".into()))
            .map(|ids| ids.len() as i64),
        Some(true_total)
    );
    assert_eq!(
        flat(rows(&e, "SELECT count(*) FROM flags WHERE flag = false;").await),
        vec![false_total.to_string()]
    );
    verify(e.fetch_rows("flags").await.unwrap());
}
