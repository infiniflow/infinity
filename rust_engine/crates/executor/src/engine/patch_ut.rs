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

//! In-place `UPDATE` (column patch) tests.
//!
//! `SET CONFIG patch_update on` makes an `UPDATE` whose changed columns no
//! index reads (or only a low-cardinality secondary index reads) rewrite the
//! cells in the patch journal: the row id stays, no row is appended or
//! deleted, and the other indexes are untouched. A checkpoint folds the cells
//! into the block files.

#![allow(clippy::disallowed_methods)] // test-only file owns the runtime its concurrent tasks run on

use super::*;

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

async fn row_ids_by_id(e: &Engine, table: &str) -> (usize, HashMap<i64, usize>) {
    let rows = e.fetch_rows_with_ids(table).await.unwrap();
    let total = rows.len();
    let ids = rows
        .into_iter()
        .map(|(seq, row)| match row[0] {
            Value::Int(id) => (id, seq),
            ref other => panic!("id {other:?}"),
        })
        .collect();
    (total, ids)
}

#[tokio::test]
async fn update_of_an_unindexed_column_is_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT, b INT, s VARCHAR);")
        .await
        .unwrap();
    // An index on a column the UPDATE does not change: it must not be fed by
    // the in-place update, and it keeps answering the unchanged column.
    e.execute("CREATE INDEX tb ON t (b);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10,1,'x'),(2,20,2,'y'),(3,30,3,'z'),(4,40,4,'w');")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let (before_total, before_ids) = row_ids_by_id(&e, "t").await;
    assert_eq!(before_total, 4);

    e.execute("UPDATE t SET a = a + 100 WHERE id >= 3;")
        .await
        .unwrap();
    assert!(e.patch_cell_count("t") > 0, "the update must be in place");

    let (after_total, after_ids) = row_ids_by_id(&e, "t").await;
    assert_eq!(after_total, 4, "no row may be appended or deleted");
    assert_eq!(after_ids, before_ids, "the in-place update keeps row ids");

    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|10", "2|20", "3|130", "4|140"]
    );
    // Filtering, ordering and aggregation all read the patched cells.
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE a = 140;").await),
        vec!["4"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE a >= 130 ORDER BY id;").await),
        vec!["3", "4"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE a < 20;").await),
        vec!["1"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT count(*), min(a), max(a) FROM t;").await),
        vec!["4|10|140"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t ORDER BY a DESC;").await),
        vec!["4", "3", "2", "1"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT a, count(*) FROM t GROUP BY a ORDER BY a;").await),
        vec!["10|1", "20|1", "130|1", "140|1"]
    );
    // The unchanged indexed column still answers through its index.
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE b = 3;").await),
        vec!["3"]
    );
    // A VARCHAR (var-length) column patches in place too, through both the
    // columnar decoder and the row decoder.
    e.execute("UPDATE t SET s = 'patched' WHERE id = 2;")
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, s FROM t ORDER BY id;").await),
        vec!["1|x", "2|patched", "3|z", "4|w"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE s = 'patched';").await),
        vec!["2"]
    );

    // A checkpoint rewrites the block with the patched cells and folds the
    // journal away; the file on disk is the source from then on.
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0, "checkpoint must fold patches");
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|10", "2|20", "3|130", "4|140"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id, s FROM t ORDER BY id;").await),
        vec!["1|x", "2|patched", "3|z", "4|w"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE a >= 130 ORDER BY id;").await),
        vec!["3", "4"]
    );

    // ... and survives a reopen.
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|10", "2|20", "3|130", "4|140"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id, s FROM t ORDER BY id;").await),
        vec!["1|x", "2|patched", "3|z", "4|w"]
    );
    let (total, ids) = row_ids_by_id(&e, "t").await;
    assert_eq!(total, 4);
    assert_eq!(ids, before_ids);
}

#[tokio::test]
async fn update_falls_back_for_a_high_cardinality_indexed_column() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, k INT);").await.unwrap();
    e.execute("CREATE INDEX tk ON t (k);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20),(3,30);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let before = row_ids_by_id(&e, "t").await;

    e.execute("UPDATE t SET k = k + 1 WHERE id = 2;")
        .await
        .unwrap();
    // A column read by a high-cardinality secondary index is not patchable:
    // the old key's posting is not removed from the index, so the row has to
    // move (delete + append) to disappear from it.
    assert_eq!(e.patch_cell_count("t"), 0);
    let after = row_ids_by_id(&e, "t").await;
    assert_eq!(after.0, 3);
    assert_ne!(
        after.1.get(&2),
        before.1.get(&2),
        "the row moved to a new id"
    );
    assert_eq!(
        flat(rows(&e, "SELECT id, k FROM t ORDER BY k;").await),
        vec!["1|10", "2|21", "3|30"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE k = 20;").await),
        Vec::<String>::new()
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE k = 21;").await),
        vec!["2"]
    );
}

#[tokio::test]
async fn update_of_a_low_cardinality_indexed_column_is_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, flag BOOL, v INT);")
        .await
        .unwrap();
    e.execute("CREATE INDEX tf ON t (flag);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,true,10),(2,false,20),(3,true,30),(4,false,40);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let (_, before_ids) = row_ids_by_id(&e, "t").await;

    e.execute("UPDATE t SET flag = false WHERE id = 1;")
        .await
        .unwrap();
    e.execute("UPDATE t SET flag = true WHERE id = 2;")
        .await
        .unwrap();
    assert_eq!(
        e.patch_cell_count("t"),
        2,
        "two cells were changed in place"
    );
    let (total, after_ids) = row_ids_by_id(&e, "t").await;
    assert_eq!(total, 4);
    assert_eq!(after_ids, before_ids, "row ids stay");

    // The index still names the old key (a candidate superset); every query
    // path rechecks the decoded row, so it returns exactly the rows whose
    // current flag matches.
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = false ORDER BY id;").await),
        vec!["1", "4"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = true ORDER BY id;").await),
        vec!["2", "3"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT count(*) FROM t WHERE flag = true;").await),
        vec!["2"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = true AND id = 3;").await),
        vec!["3"]
    );

    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0, "checkpoint folds the cells");
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = true ORDER BY id;").await),
        vec!["2", "3"]
    );

    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, flag FROM t ORDER BY id;").await),
        vec!["1|false", "2|true", "3|true", "4|false"]
    );
}

#[tokio::test]
async fn a_patched_update_replays_from_the_wal() {
    let dir = tempfile::tempdir().unwrap();
    let before_ids = {
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
        e.execute("SET CONFIG patch_update on").await.unwrap();
        e.execute("INSERT INTO t VALUES (1,10),(2,20),(3,30);")
            .await
            .unwrap();
        e.flush().await.unwrap();
        let (_, ids) = row_ids_by_id(&e, "t").await;
        e.execute("UPDATE t SET a = 99 WHERE id = 2;")
            .await
            .unwrap();
        assert_eq!(e.patch_cell_count("t"), 1);
        // No checkpoint before the process goes away: the change lives only
        // in the WAL's Patch frame.
        ids
    };
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|10", "2|99", "3|30"]
    );
    let (total, ids) = row_ids_by_id(&e, "t").await;
    assert_eq!(total, 3);
    assert_eq!(ids, before_ids);
    assert!(
        e.patch_cell_count("t") > 0,
        "the replayed frame restores the cell"
    );
    // The replayed patch folds at the next checkpoint like a live one.
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);
    assert_eq!(
        flat(rows(&e, "SELECT a FROM t WHERE id = 2;").await),
        vec!["99"]
    );
}

#[tokio::test]
async fn compaction_materialises_a_patched_update() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20),(3,30);")
        .await
        .unwrap();
    e.flush().await.unwrap();

    e.execute("UPDATE t SET a = 77 WHERE id = 2;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    // Compaction reads the source rows through the patch overlay, so the
    // merged segment's blocks carry the patched value under the new ids.
    e.compact_all_segments("t").await.unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|10", "2|77", "3|30"]
    );
    // Crash right after compaction (before a checkpoint): the merged segment
    // already holds the patched cells and WAL recovery must not resurrect the
    // retired source rows.
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|10", "2|77", "3|30"]
    );
    e.flush().await.unwrap();
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|10", "2|77", "3|30"]
    );
}

#[tokio::test]
async fn a_pinned_reader_holds_the_fold_until_it_goes_away() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20);")
        .await
        .unwrap();
    e.flush().await.unwrap();

    let pin = e.current_ts();
    let active = e.begin_read(pin);
    let _read = ReadTsGuard::enter(pin);
    e.execute("UPDATE t SET a = 99 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);

    // The pinned reader (read_ts = pin, below the patch's commit ts) still
    // sees the old cell, while a current reader sees the new one.
    let pinned = |rows: Vec<Vec<Value>>| -> Vec<i64> {
        rows.into_iter()
            .map(|r| match r.get(1) {
                Some(Value::Int(a)) => *a,
                other => panic!("a {other:?}"),
            })
            .collect()
    };
    assert_eq!(pinned(e.fetch_rows("t").await.unwrap()), vec![10, 20]);
    // A checkpoint may not fold the cell into the file while that reader is
    // live: the file rewrite would make it see the new value.
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 1, "pinned reader holds the fold");
    assert_eq!(pinned(e.fetch_rows("t").await.unwrap()), vec![10, 20]);

    drop(_read);
    drop(active);
    assert_eq!(pinned(e.fetch_rows("t").await.unwrap()), vec![99, 20]);
    // Once the reader is gone the next checkpoint folds it.
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0, "fold proceeds once unpinned");
    assert_eq!(pinned(e.fetch_rows("t").await.unwrap()), vec![99, 20]);
}

#[tokio::test]
async fn explain_update_reports_the_patched_columns() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT, k INT);")
        .await
        .unwrap();
    e.execute("CREATE INDEX tk ON t (k);").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10,1);").await.unwrap();
    e.flush().await.unwrap();

    // Switch off: nothing is patched.
    let off = flat(rows(&e, "EXPLAIN UPDATE t SET a = 1 WHERE id = 1;").await);
    assert!(off
        .iter()
        .any(|line| line.contains("Patched Columns: (none)")));

    e.execute("SET CONFIG patch_update on").await.unwrap();
    // An unindexed column is reported as patched.
    let on = flat(rows(&e, "EXPLAIN UPDATE t SET a = 1 WHERE id = 1;").await);
    assert!(
        on.iter().any(|line| line.contains("Patched Columns: a")),
        "{on:?}"
    );
    // An indexed (high-cardinality) column is not.
    let indexed = flat(rows(&e, "EXPLAIN UPDATE t SET k = 1 WHERE id = 1;").await);
    assert!(
        indexed
            .iter()
            .any(|line| line.contains("Patched Columns: (none)")),
        "{indexed:?}"
    );

    // A row still in the append buffer takes the delete + append path, so the
    // explain names no patched columns for it; a flushed row of the same table
    // still names the column.
    e.execute("INSERT INTO t VALUES (2,20,2);").await.unwrap();
    let pending = flat(rows(&e, "EXPLAIN UPDATE t SET a = 7 WHERE id = 2;").await);
    assert!(
        pending
            .iter()
            .any(|line| line.contains("Patched Columns: (none)")),
        "{pending:?}"
    );
    e.flush().await.unwrap();
    let flushed = flat(rows(&e, "EXPLAIN UPDATE t SET a = 7 WHERE id = 2;").await);
    assert!(
        flushed
            .iter()
            .any(|line| line.contains("Patched Columns: a")),
        "{flushed:?}"
    );
}

#[tokio::test]
async fn patched_update_can_set_and_clear_null() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT, s VARCHAR);")
        .await
        .unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10,'x'),(2,20,'y');")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let (_, before) = row_ids_by_id(&e, "t").await;

    e.execute("UPDATE t SET a = NULL, s = NULL WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 2);
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE a IS NULL;").await),
        vec!["1"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE a IS NOT NULL ORDER BY id;").await),
        vec!["2"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE s IS NULL;").await),
        vec!["1"]
    );

    // A value placed back over a patched NULL (and over a NULL block cell).
    e.execute("UPDATE t SET a = 30, s = 'back' WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a, s FROM t ORDER BY id;").await),
        vec!["1|30|back", "2|20|y"]
    );
    let (_, after) = row_ids_by_id(&e, "t").await;
    assert_eq!(after, before);

    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);
    assert_eq!(
        flat(rows(&e, "SELECT id, a, s FROM t ORDER BY id;").await),
        vec!["1|30|back", "2|20|y"]
    );
    assert!(rows(&e, "SELECT id FROM t WHERE a IS NULL;")
        .await
        .is_empty());
}

#[tokio::test]
async fn an_index_created_over_a_patched_column_sees_the_new_cells() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, s VARCHAR);")
        .await
        .unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,'a'),(2,'b');")
        .await
        .unwrap();
    e.flush().await.unwrap();
    e.execute("UPDATE t SET s = 'z' WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);

    // The build reads through the block decoder (with the patch overlay), so
    // the chunk it writes already carries the updated key.
    e.execute("CREATE INDEX ts ON t (s) WITH (cardinality='low');")
        .await
        .unwrap();
    assert_eq!(
        e.index_lookup("t", "s", &Literal::Str("z".into()))
            .expect("the low-card index answers the patched key")
            .len(),
        1
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE s = 'z';").await),
        vec!["1"]
    );

    // A later patch of this option-based low-card column is in place too;
    // the index is skipped until a rebuild.
    e.execute("UPDATE t SET s = 'a' WHERE id = 2;")
        .await
        .unwrap();
    assert!(e
        .index_lookup("t", "s", &Literal::Str("a".into()))
        .is_none());
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE s = 'a' ORDER BY id;").await),
        vec!["2"]
    );
}

#[tokio::test]
async fn a_json_column_patches_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, j JSON);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,'{\"a\":1}'),(2,'{\"a\":2}');")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let (_, before) = row_ids_by_id(&e, "t").await;

    e.execute("UPDATE t SET j = '{\"a\":3}' WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    assert_eq!(
        flat(rows(&e, "SELECT id, j FROM t ORDER BY id;").await),
        vec!["1|{\"a\":3}", "2|{\"a\":2}"]
    );
    let (_, after) = row_ids_by_id(&e, "t").await;
    assert_eq!(after, before);
    e.flush().await.unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, j FROM t ORDER BY id;").await),
        vec!["1|{\"a\":3}", "2|{\"a\":2}"]
    );
}

#[tokio::test]
async fn a_stale_json_index_patch_falls_back_to_scan() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, j JSON);").await.unwrap();
    e.execute("CREATE INDEX idx_j ON t (j) USING SECONDARY;")
        .await
        .unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,'{\"a\":1}'),(2,'{\"a\":2}');")
        .await
        .unwrap();
    e.flush().await.unwrap();
    e.execute("UPDATE t SET j = '{\"a\":3}' WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    assert_eq!(
        flat(
            rows(
                &e,
                "SELECT id FROM t WHERE json_extract_int(j, '$.a') = 3 ORDER BY id;"
            )
            .await
        ),
        vec!["1"]
    );
    assert_eq!(
        flat(
            rows(
                &e,
                "SELECT id FROM t WHERE json_extract_int(j, '$.a') = 1 ORDER BY id;"
            )
            .await
        ),
        Vec::<&str>::new()
    );
}

#[tokio::test]
async fn a_where_on_a_patched_column_updates_and_deletes_the_right_rows() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20),(3,30);")
        .await
        .unwrap();
    e.flush().await.unwrap();

    // First update: the WHERE column is not patched yet.
    e.execute("UPDATE t SET a = a + 1 WHERE a >= 20;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 2);
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|10", "2|21", "3|31"]
    );

    // Second update: the WHERE column now has in-place updates, so the raw
    // fixed-width bounds scanner must not choose the rows (it still holds the
    // old bytes). It falls back to decoded rows with the overlay.
    e.execute("UPDATE t SET a = 100 WHERE a = 31;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 3);
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|10", "2|21", "3|100"]
    );

    // A DELETE whose WHERE names the patched column reads decoded rows too.
    e.execute("DELETE FROM t WHERE a = 21;").await.unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|10", "3|100"]
    );
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|10", "3|100"]
    );
}

#[tokio::test]
async fn a_patched_column_survives_add_and_drop_column() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    e.execute("UPDATE t SET a = 100 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);

    e.execute("ALTER TABLE t ADD COLUMN (b INT DEFAULT 5);")
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a, b FROM t ORDER BY id;").await),
        vec!["1|100|5", "2|20|5"]
    );
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);

    // The column position moved with the new schema; another in-place
    // update still finds the column by its stable id.
    e.execute("UPDATE t SET a = 200 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    e.execute("ALTER TABLE t DROP COLUMN a;").await.unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, b FROM t ORDER BY id;").await),
        vec!["1|5", "2|5"]
    );
    e.flush().await.unwrap();
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, b FROM t ORDER BY id;").await),
        vec!["1|5", "2|5"]
    );
}

#[tokio::test]
async fn a_patched_update_coerces_like_the_append_path() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let (_, before) = row_ids_by_id(&e, "t").await;

    // The append path coerces with `coerce_row` when a row enters the block
    // buffer; the in-place path must store the same coerced value.
    e.execute("UPDATE t SET v = 1.9 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    assert_eq!(
        flat(rows(&e, "SELECT id, v FROM t ORDER BY id;").await),
        vec!["1|1", "2|20"]
    );
    let (_, after) = row_ids_by_id(&e, "t").await;
    assert_eq!(after, before);
}

#[tokio::test]
async fn a_low_cardinality_index_patch_is_skipped_until_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, flag BOOL);")
        .await
        .unwrap();
    e.execute("CREATE INDEX tf ON t (flag);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,true),(2,false),(3,true),(4,false);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    // Seal the initial postings into a chunk so a stale entry cannot be
    // removed by an in-memory tail update.
    e.dump_index_transaction("t", "tf").await.unwrap();
    assert_eq!(
        e.index_lookup("t", "flag", &Literal::Str("false".into()))
            .unwrap()
            .len(),
        2
    );

    e.execute("UPDATE t SET flag = false WHERE id = 1;")
        .await
        .unwrap();
    e.execute("UPDATE t SET flag = true WHERE id = 2;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 2);

    // While the column is patched, lookups skip the index and queries decode
    // the rows with the overlay: the stale old-key posting cannot answer.
    assert!(e
        .index_lookup("t", "flag", &Literal::Str("false".into()))
        .is_none());
    let flag_false = || {
        Expr::Cmp(
            Box::new(Expr::Column(1)),
            parser::CmpOp::Eq,
            Box::new(Expr::Literal(Value::Str("false".into()))),
        )
    };
    assert!(e.indexed_filter_rows("t", &[&flag_false()]).is_none());
    let mask = e
        .columnar_mask_rows("t", &[&flag_false()])
        .await
        .unwrap()
        .expect("a stale secondary index falls back to the columnar scan");
    assert_eq!(mask.iter().count(), 2);
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = false ORDER BY id;").await),
        vec!["1", "4"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = true ORDER BY id;").await),
        vec!["2", "3"]
    );

    // After the checkpoint folded the cell into the block the journal is
    // empty, but the index chunks still hold the stale key: the mark must
    // keep lookups off the index until a rebuild.
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);
    assert!(e
        .index_lookup("t", "flag", &Literal::Str("false".into()))
        .is_none());
    assert!(e.indexed_filter_rows("t", &[&flag_false()]).is_none());
    // The columnar mask may answer directly (its bool cells compare against the
    // literal) or decline and let `filter_row_ids` use the exact scan; both
    // paths must agree with the SQL answer below.
    if let Some(mask) = e.columnar_mask_rows("t", &[&flag_false()]).await.unwrap() {
        assert_eq!(mask.iter().count(), 2);
    }
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = true ORDER BY id;").await),
        vec!["2", "3"]
    );

    // A crash (process drop) before the next checkpoint is replayed from the
    // WAL; the durable mark keeps the sealed chunk out of lookups after the
    // reopen, and the replayed journal supplies the new value to the scan.
    e.execute("UPDATE t SET flag = false WHERE id = 3;")
        .await
        .unwrap();
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert!(e
        .index_lookup("t", "flag", &Literal::Str("false".into()))
        .is_none());
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = false ORDER BY id;").await),
        vec!["1", "3", "4"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = true ORDER BY id;").await),
        vec!["2"]
    );

    // Compaction rebuilds the merged segment's secondary chunk from the rows
    // and clears the stale mark, so the index answers exactly again.
    e.compact_all_segments("t").await.unwrap();
    assert!(
        e.index_lookup("t", "flag", &Literal::Str("false".into()))
            .is_some(),
        "compaction must clear the stale mark"
    );
    let ids = e
        .indexed_filter_rows("t", &[&flag_false()])
        .expect("a full rebuild makes the index exact again");
    assert_eq!(ids.len(), 3);
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = false ORDER BY id;").await),
        vec!["1", "3", "4"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_patched_increments_do_not_lose_updates() {
    let dir = tempfile::tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.install_engine_handle();
    e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,0),(2,0);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let (_, before) = row_ids_by_id(&e, "t").await;

    let mut tasks = Vec::new();
    for _ in 0..4 {
        let e = Arc::clone(&e);
        tasks.push(tokio::spawn(async move {
            for _ in 0..10 {
                e.execute("UPDATE t SET a = a + 1 WHERE id = 1;")
                    .await
                    .unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|40", "2|0"]
    );
    // Every increment was a serialised in-place patch: the row kept its id,
    // and the journal holds one version per commit until the checkpoint folds
    // them to the newest value.
    assert_eq!(row_ids_by_id(&e, "t").await.1, before);
    assert_eq!(e.patch_cell_count("t"), 40);
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|40", "2|0"]
    );
}

#[tokio::test]
async fn float_column_trunc_matches_reference_before_and_after_patch() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, c3 FLOAT);")
        .await
        .unwrap();
    e.execute("INSERT INTO t VALUES (1, 2.1),(2, 2.123);")
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT trunc(c3, 2) FROM t ORDER BY id;").await),
        vec!["2.10", "2.12"],
        "unflushed INSERT must not change the Rust engine's trunc behavior"
    );
    e.flush().await.unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT trunc(c3, 2) FROM t ORDER BY id;").await),
        vec!["2.10", "2.12"]
    );
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("UPDATE t SET c3 = 2.1 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    assert_eq!(
        flat(rows(&e, "SELECT trunc(c3, 2) FROM t ORDER BY id;").await),
        vec!["2.10", "2.12"]
    );
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);
    assert_eq!(
        flat(rows(&e, "SELECT trunc(c3, 2) FROM t ORDER BY id;").await),
        vec!["2.10", "2.12"]
    );
}

#[tokio::test]
async fn full_index_build_uses_a_fresh_snapshot_for_patched_rows() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, flag BOOL);")
        .await
        .unwrap();
    e.execute("CREATE INDEX tf ON t (flag);").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,true),(2,false);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let index_id = e.storage.catalog.indexes_of_table("t").unwrap()[0].id;
    let old_read_ts = e.current_ts();
    let _old_snapshot = ReadTsGuard::enter(old_read_ts);
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("UPDATE t SET flag = false WHERE id = 1;")
        .await
        .unwrap();
    assert!(e
        .index_lookup("t", "flag", &Literal::Str("false".into()))
        .is_none());

    // Rebuild while the caller still has a pre-patch read_ts: the full build
    // must sample its own fresh snapshot together with the epoch, so its
    // postings include the settled patch and it may clear stale.
    e.build_secondary_index("t".into(), "flag".into(), index_id)
        .await
        .unwrap();
    assert_eq!(
        e.index_lookup("t", "flag", &Literal::Str("false".into()))
            .expect("fresh build postings")
            .len(),
        2
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = false ORDER BY id;").await),
        vec!["1", "2"]
    );
}

#[tokio::test]
async fn a_rebuild_cannot_clear_a_mark_from_an_uncommitted_patch() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, flag BOOL);")
        .await
        .unwrap();
    e.execute("CREATE INDEX tf ON t (flag);").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,true),(2,false);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let index_id = e.storage.catalog.indexes_of_table("t").unwrap()[0].id;
    // Mark stale (as a pending UPDATE does before its WAL frame) while the
    // update is still uncommitted.
    let pending = e.begin_pending_stale_mark("t");
    e.mark_secondary_indexes_stale_for_columns("t", &["flag".to_string()])
        .unwrap();
    let epoch = e.patch_mark_epoch("t");
    // A rebuild that sampled this epoch still must not clear the mark while
    // the patch is in flight.
    e.clear_secondary_index_stale_if_epoch("t", index_id, epoch);
    assert!(e
        .index_lookup("t", "flag", &Literal::Str("false".into()))
        .is_none());
    // If the transaction aborts, the pending token settling advances the
    // epoch; a rebuild starting afterwards (with the new epoch) can clear it.
    drop(pending);
    let epoch_after = e.patch_mark_epoch("t");
    assert_ne!(epoch, epoch_after);
    e.clear_secondary_index_stale_if_epoch("t", index_id, epoch_after);
    assert!(e
        .index_lookup("t", "flag", &Literal::Str("false".into()))
        .is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_concurrent_patched_increments_apply_both() {
    let dir = tempfile::tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.install_engine_handle();
    e.execute("CREATE TABLE t (id INT, x INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,0);").await.unwrap();
    e.flush().await.unwrap();
    let (_, before) = row_ids_by_id(&e, "t").await;

    let a = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.execute("UPDATE t SET x = x + 1 WHERE id = 1;").await })
    };
    let b = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.execute("UPDATE t SET x = x + 1 WHERE id = 1;").await })
    };
    a.await.unwrap().unwrap();
    b.await.unwrap().unwrap();
    assert_eq!(flat(rows(&e, "SELECT id, x FROM t;").await), vec!["1|2"]);
    assert_eq!(row_ids_by_id(&e, "t").await.1, before);
}

#[tokio::test]
async fn a_patch_journal_over_budget_is_folded_by_a_reclaim_pass() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let (_, before) = row_ids_by_id(&e, "t").await;
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("SET CONFIG patch_memory_budget 0").await.unwrap();

    e.execute("UPDATE t SET a = 100 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    assert!(e.patch_bytes("t") >= 16);
    // A patch-only table is unsealed memory too, and crossing the budget asks
    // the governor for a reclaim pass instead of waiting for a checkpoint.
    let stat = e
        .unsealed_table_stats()
        .into_iter()
        .find(|stat| stat.key == "default_db.t")
        .expect("the table is in the unsealed ledger");
    assert!(stat.unsealed_bytes >= 16);
    assert!(e
        .context
        .unsealed_reclaim_requested
        .load(std::sync::atomic::Ordering::Relaxed));

    e.reclaim_memory().await;
    assert_eq!(e.patch_cell_count("t"), 0, "the dump must fold the journal");
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|100", "2|20"]
    );
    assert_eq!(row_ids_by_id(&e, "t").await.1, before);
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|100", "2|20"]
    );
}

#[tokio::test]
async fn patched_update_keeps_delete_and_other_writes_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20),(3,30);")
        .await
        .unwrap();
    e.flush().await.unwrap();

    e.execute("UPDATE t SET a = 100 WHERE id = 1;")
        .await
        .unwrap();
    // A delete hides the patched row; the overlay entry for it is harmless.
    e.execute("DELETE FROM t WHERE id = 1;").await.unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["2|20", "3|30"]
    );
    // A new insert and another patch keep their own rows.
    e.execute("INSERT INTO t VALUES (4,40);").await.unwrap();
    e.execute("UPDATE t SET a = 300 WHERE id = 3;")
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["2|20", "3|300", "4|40"]
    );
    e.flush().await.unwrap();
    assert_eq!(
        e.patch_cell_count("t"),
        0,
        "checkpoint must also fold cells of deleted patched rows"
    );
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["2|20", "3|300", "4|40"]
    );

    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["2|20", "3|300", "4|40"]
    );
}

async fn rows_by_id_debug(e: &Engine, table: &str) -> Vec<(i64, String)> {
    let mut out: Vec<(i64, String)> = e
        .fetch_rows(table)
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            let id = match row[0] {
                Value::Int(id) => id,
                ref other => panic!("id {other:?}"),
            };
            (id, format!("{row:?}"))
        })
        .collect();
    out.sort_by_key(|(id, _)| *id);
    out
}

#[tokio::test]
async fn patched_values_match_delete_append_across_scalar_types() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let schema = "(id INT, ti TINYINT, si SMALLINT, i INT, bi BIGINT, f FLOAT, d DOUBLE, \
                  s VARCHAR, b BOOL, j JSON, dt DATE, tm TIME, ts DATETIME)";
    e.execute(&format!("CREATE TABLE p {schema};"))
        .await
        .unwrap();
    e.execute(&format!("CREATE TABLE q {schema};"))
        .await
        .unwrap();
    let insert = "INSERT INTO {table} VALUES \
        (1, 1, 2, 3, 4000000000, 1.5, 2.5, 'a', true, '{\"k\":1}', '2024-01-01', '01:02:03', '2024-01-01 01:02:03'), \
        (2, -1, -2, -3, -4000000000, -1.5, -2.5, 'b', false, '{\"k\":2}', '2024-06-30', '23:59:59', '2024-06-30 23:59:59');";
    for table in ["p", "q"] {
        e.execute(&insert.replace("{table}", table)).await.unwrap();
    }
    e.flush().await.unwrap();
    let update = "UPDATE {table} SET ti = 5, si = 300, i = -7, bi = 9000000000, \
        f = 1.25, d = 2.75, s = 'zz', b = true, j = '{\"k\":3}', \
        dt = '2025-02-03', tm = '12:34:56', ts = '2025-02-03 04:05:06' WHERE id = 1;";

    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute(&update.replace("{table}", "p")).await.unwrap();
    assert_eq!(e.patch_cell_count("p"), 12);
    e.execute("SET CONFIG patch_update off").await.unwrap();
    e.execute(&update.replace("{table}", "q")).await.unwrap();
    assert_eq!(e.patch_cell_count("q"), 0);

    assert_eq!(
        rows_by_id_debug(&e, "p").await,
        rows_by_id_debug(&e, "q").await
    );
    let sql = "SELECT id, ti, si, i, bi, f, d, s, b, j, dt, tm, ts FROM {t} ORDER BY id";
    assert_eq!(
        flat(rows(&e, &sql.replace("{t}", "p")).await),
        flat(rows(&e, &sql.replace("{t}", "q")).await)
    );
    // The append twin still holds the values after a checkpoint; so must the
    // patched table.
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("p"), 0);
    assert_eq!(
        rows_by_id_debug(&e, "p").await,
        rows_by_id_debug(&e, "q").await
    );
    assert_eq!(
        flat(rows(&e, &sql.replace("{t}", "p")).await),
        flat(rows(&e, &sql.replace("{t}", "q")).await)
    );
}

#[tokio::test]
async fn a_functional_index_or_a_multi_column_indexed_update_falls_back() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();

    // A functional index names an expression, not a column: the whole table
    // opts out of in-place updates.
    e.execute("CREATE TABLE f (id INT, name VARCHAR, v INT);")
        .await
        .unwrap();
    e.execute("CREATE INDEX fi ON f (lower(name));")
        .await
        .unwrap();
    e.execute("INSERT INTO f VALUES (1,'A',10),(2,'B',20);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let before = row_ids_by_id(&e, "f").await.1;
    e.execute("UPDATE f SET v = 99 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("f"), 0);
    assert_eq!(
        flat(rows(&e, "SELECT id, v FROM f ORDER BY id;").await),
        vec!["1|99", "2|20"]
    );
    assert_ne!(row_ids_by_id(&e, "f").await.1, before);

    // One high-cardinality indexed column in the SET list opts the statement
    // out even when another changed column is unindexed.
    e.execute("CREATE TABLE t (id INT, a INT, k INT);")
        .await
        .unwrap();
    e.execute("CREATE INDEX tk ON t (k);").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10,1),(2,20,2);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let before = row_ids_by_id(&e, "t").await.1;
    e.execute("UPDATE t SET a = 99, k = 2 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);
    assert_eq!(
        flat(rows(&e, "SELECT id, a, k FROM t ORDER BY id;").await),
        vec!["1|99|2", "2|20|2"]
    );
    assert_ne!(row_ids_by_id(&e, "t").await.1, before);
    // The high-cardinality index still answers the new key.
    assert_eq!(e.index_lookup("t", "k", &Literal::Int(2)).unwrap().len(), 2);
}

#[tokio::test]
async fn a_low_cardinality_patch_before_its_index_registry_loads_stays_correct() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE f (id INT, flag BOOL, k INT);")
        .await
        .unwrap();
    e.execute("CREATE INDEX ff ON f (flag);").await.unwrap();
    e.execute("INSERT INTO f VALUES (1,true,10),(2,false,20),(3,true,30),(4,false,40);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    drop(e);

    // Reopen: the index registry is not loaded yet when the update runs.
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("UPDATE f SET flag = false WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("f"), 1);
    assert!(e
        .index_lookup("f", "flag", &Literal::Str("false".into()))
        .is_none());
    assert_eq!(
        flat(rows(&e, "SELECT count(*) FROM f WHERE flag = false;").await),
        vec!["3"]
    );
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("f"), 0);
    assert!(e
        .index_lookup("f", "flag", &Literal::Str("false".into()))
        .is_none());
    e.compact_all_segments("f").await.unwrap();
    assert_eq!(
        e.index_lookup("f", "flag", &Literal::Str("false".into()))
            .expect("compaction rebuild clears the stale mark")
            .len(),
        3
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM f WHERE flag = false ORDER BY id;").await),
        vec!["1", "2", "4"]
    );
}

#[tokio::test]
async fn a_low_cardinality_patch_rewrites_a_missing_durable_marker() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, flag BOOL);")
        .await
        .unwrap();
    e.execute("CREATE INDEX tf ON t (flag);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,true),(2,false);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    e.dump_index_transaction("t", "tf").await.unwrap();

    e.execute("UPDATE t SET flag = false WHERE id = 1;")
        .await
        .unwrap();
    let index_id = e.storage.catalog.indexes_of_table("t").unwrap()[0].id;
    let marker = e.stale_marker_path("t", index_id).unwrap().unwrap();
    assert!(marker.is_file());
    assert_eq!(
        std::fs::read(&marker).unwrap(),
        b"1",
        "marker content must be non-empty so a persistence-backed store retains it"
    );
    assert!(e
        .index_lookup("t", "flag", &Literal::Str("false".into()))
        .is_none());

    // Simulate a failed attempt that set the in-memory flag before its marker
    // write landed: the next patch on the column must restore the file even
    // though the in-memory stale set already contains the index.
    std::fs::remove_file(&marker).unwrap();
    e.execute("UPDATE t SET flag = true WHERE id = 2;")
        .await
        .unwrap();
    assert!(
        marker.is_file(),
        "the retried patch must rewrite the durable stale marker"
    );

    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert!(e
        .index_lookup("t", "flag", &Literal::Str("false".into()))
        .is_none());
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = false ORDER BY id;").await),
        vec!["1"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id FROM t WHERE flag = true ORDER BY id;").await),
        vec!["2"]
    );
}

#[tokio::test]
async fn a_clean_index_is_not_disabled_by_a_stale_low_cardinality_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, flag BOOL, k INT);")
        .await
        .unwrap();
    e.execute("CREATE INDEX tf ON t (flag);").await.unwrap();
    e.execute("CREATE INDEX tk ON t (k);").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,true,10),(2,false,20),(3,false,10),(4,false,30);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("UPDATE t SET flag = false WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);

    // Only the low-cardinality column's index is stale.
    assert!(e
        .index_lookup("t", "flag", &Literal::Str("false".into()))
        .is_none());
    assert_eq!(
        e.index_lookup("t", "k", &Literal::Int(10))
            .expect("the clean indexed column still answers")
            .len(),
        2
    );
    let flag_false = || {
        Expr::Cmp(
            Box::new(Expr::Column(1)),
            parser::CmpOp::Eq,
            Box::new(Expr::Literal(Value::Str("false".into()))),
        )
    };
    let k_10 = || {
        Expr::Cmp(
            Box::new(Expr::Column(2)),
            parser::CmpOp::Eq,
            Box::new(Expr::Literal(Value::Int(10))),
        )
    };
    assert!(e.indexed_filter_rows("t", &[&flag_false()]).is_none());
    assert_eq!(
        e.indexed_filter_rows("t", &[&k_10()])
            .expect("clean index mask is exact")
            .len(),
        2
    );
    let both = Expr::And(Box::new(flag_false()), Box::new(k_10()));
    assert!(e.indexed_filter_rows("t", &[&both]).is_none());
    assert_eq!(
        flat(
            rows(
                &e,
                "SELECT id FROM t WHERE flag = false AND k = 10 ORDER BY id;"
            )
            .await
        ),
        vec!["1", "3"]
    );
}

#[tokio::test]
async fn a_float_patch_keeps_binary32_value_through_journal_and_wal() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, f FLOAT);")
        .await
        .unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,0),(2,0);")
        .await
        .unwrap();
    e.flush().await.unwrap();

    e.execute("UPDATE t SET f = 0.1 WHERE id = 1;")
        .await
        .unwrap();
    e.execute("UPDATE t SET f = 1.5 WHERE id = 2;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 2);
    let rounded = (0.1_f64 as f32) as f64;
    assert_ne!(rounded, 0.1_f64);
    let check = |values: Vec<Vec<Value>>| {
        for row in values {
            let id = match row[0] {
                Value::Int(i) => i,
                ref other => panic!("id {other:?}"),
            };
            let expected = if id == 1 { rounded } else { 1.5 };
            assert_eq!(row[1], Value::Float(expected), "id {id}");
        }
    };
    check(e.fetch_rows("t").await.unwrap());

    // WAL replay restores the journal cell with the same binary32 value.
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    check(e.fetch_rows("t").await.unwrap());
    e.flush().await.unwrap();
    check(e.fetch_rows("t").await.unwrap());
}

#[tokio::test]
async fn bounded_varchar_decode_applies_patch_and_null_overlay() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, s VARCHAR);")
        .await
        .unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,'old'),(2,'keep');")
        .await
        .unwrap();
    e.flush().await.unwrap();

    e.execute("UPDATE t SET s = NULL WHERE id = 1;")
        .await
        .unwrap();
    e.execute("UPDATE t SET s = 'new' WHERE id = 2;")
        .await
        .unwrap();
    let batch = e
        .select_columns("SELECT id, s FROM t ORDER BY id;")
        .unwrap()
        .expect("bounded columnar select");
    assert_eq!(batch.row_count, 2);
    assert!(matches!(batch.data[1].value_at(0), Value::Null));
    assert_eq!(batch.data[1].value_at(1).to_slt_string(), "new");
}

#[tokio::test]
async fn a_pinned_reader_checkpoint_keeps_the_patch_floor_until_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let pin = e.current_ts();
    let active = e.begin_read(pin);
    let _pinned = ReadTsGuard::enter(pin);
    e.execute("UPDATE t SET a = 99 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    // A later append pushes the block file's create floor above the patch ts;
    // the checkpoint below cannot fold the patch because `pin` is older.
    e.execute("INSERT INTO t VALUES (3,30);").await.unwrap();
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    let floor = e
        .min_table_patch_floor()
        .expect("the unfolded patch records a replay floor");
    assert!(e.mirrored_ts.load(std::sync::atomic::Ordering::Relaxed) <= floor);
    drop(_pinned);
    drop(active);

    // WAL cleanup must not drop the patch frame while the floor protects it.
    e.cleanup().await.unwrap();
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|99", "2|20", "3|30"]
    );
    assert_eq!(e.patch_cell_count("t"), 1);
    // With the pinned reader gone the next checkpoint folds and clears the
    // replay floor.
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);
    assert!(e.min_table_patch_floor().is_none());
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|99", "2|20", "3|30"]
    );
    assert_eq!(e.patch_cell_count("t"), 0);
}

#[tokio::test]
async fn a_replayed_patch_finds_its_renamed_table_and_not_a_reused_name() {
    let dir = tempfile::tempdir().unwrap();
    {
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
        e.execute("SET CONFIG patch_update on").await.unwrap();
        e.execute("INSERT INTO t VALUES (1,10),(2,20);")
            .await
            .unwrap();
        e.flush().await.unwrap();
        e.execute("UPDATE t SET a = 77 WHERE id = 1;")
            .await
            .unwrap();
        assert_eq!(e.patch_cell_count("t"), 1);
        e.execute("ALTER TABLE t RENAME TO t2;").await.unwrap();
        // Reuse the old name for a different table id.
        e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
        e.execute("INSERT INTO t VALUES (1,5);").await.unwrap();
    }
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t2 ORDER BY id;").await),
        vec!["1|77", "2|20"]
    );
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|5"]
    );
}

#[tokio::test]
async fn a_rebuild_cannot_clear_a_mark_from_an_older_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, flag BOOL);")
        .await
        .unwrap();
    e.execute("CREATE INDEX tf ON t (flag);").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,true),(2,false);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    let index_id = e.storage.catalog.indexes_of_table("t").unwrap()[0].id;
    let epoch_before = e.patch_mark_epoch("t");
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("UPDATE t SET flag = false WHERE id = 1;")
        .await
        .unwrap();
    let epoch_after = e.patch_mark_epoch("t");
    assert_ne!(epoch_before, epoch_after);
    // A rebuild that sampled the old epoch must leave the stale mark alone.
    e.clear_secondary_index_stale_if_epoch("t", index_id, epoch_before);
    assert!(e
        .index_lookup("t", "flag", &Literal::Str("false".into()))
        .is_none());
}

#[tokio::test]
async fn folded_patch_persists_revision_beside_the_block_and_not_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    e.execute("UPDATE t SET a = 99 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);

    let meta = e.table_meta("t").unwrap();
    let db_id = e.database_id_of("t");
    let table_dir = e.blocks_root().join(format!("db_{db_id}/tbl_{}", meta.id));
    assert!(
        !table_dir.join("row_revisions").exists(),
        "new build must not rewrite a table-level revisions sidecar per patch"
    );
    let block_revisions = e
        .blocks_root()
        .join(storage::definition::format::block_dir(db_id, meta.id, 0, 0))
        .join("row_revisions");
    assert!(
        block_revisions.is_file(),
        "checkpoint fold must persist revisions beside the block"
    );
    let before = std::fs::read(&block_revisions).unwrap();
    assert!(!before.is_empty());
    assert_eq!(before.len() % 16, 0);

    // An unrelated block rewrite (schema change) must preserve the block's
    // existing revision sidecar so old locators stay stale.
    e.execute("ALTER TABLE t ADD COLUMN (b INT DEFAULT 7);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    assert_eq!(
        std::fs::read(&block_revisions).unwrap(),
        before,
        "block rewrite must keep the per-block revision file"
    );

    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        flat(rows(&e, "SELECT id, a, b FROM t ORDER BY id;").await),
        vec!["1|99|7", "2|20|7"]
    );
}

#[tokio::test]
async fn patch_memory_limit_falls_back_to_delete_append() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,10),(2,20);")
        .await
        .unwrap();
    e.flush().await.unwrap();
    e.execute("UPDATE t SET a = 11 WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    // Force the hard cap below the existing journal: the next UPDATE must
    // take delete+append rather than grow the journal without bound.
    e.execute("SET CONFIG patch_memory_limit 1").await.unwrap();
    e.execute("UPDATE t SET a = 22 WHERE id = 2;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    assert_eq!(
        flat(rows(&e, "SELECT id, a FROM t ORDER BY id;").await),
        vec!["1|11", "2|22"]
    );
    e.flush().await.unwrap();
    assert_eq!(e.patch_cell_count("t"), 0);
    e.execute("UPDATE t SET a = 33 WHERE id = 2;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
}

#[tokio::test]
async fn json_scalar_patch_replays_as_json_text() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, j JSON);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,'{\"a\":1}'),(2,'{\"a\":2}');")
        .await
        .unwrap();
    e.flush().await.unwrap();
    e.execute("UPDATE t SET j = '123' WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(e.patch_cell_count("t"), 1);
    let check = |rows: Vec<Vec<Value>>| {
        let row = rows
            .into_iter()
            .find(|r| r[0] == Value::Int(1))
            .expect("id=1 row");
        assert_eq!(row[1], Value::Str("123".into()));
    };
    check(e.fetch_rows("t").await.unwrap());
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    check(e.fetch_rows("t").await.unwrap());
    e.flush().await.unwrap();
    check(e.fetch_rows("t").await.unwrap());
}

#[tokio::test]
async fn debug_json_scalar_types() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, j JSON);").await.unwrap();
    e.execute("SET CONFIG patch_update on").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,'{\"a\":1}'),(2,'123'),(3,'true'),(4,'\"hi\"'),(5,'null');")
        .await
        .unwrap();
    eprintln!("UNFLUSHED {:?}", e.fetch_rows("t").await.unwrap());
    e.flush().await.unwrap();
    eprintln!("FLUSHED {:?}", e.fetch_rows("t").await.unwrap());
    e.execute("UPDATE t SET j = '123' WHERE id = 1;")
        .await
        .unwrap();
    eprintln!(
        "PATCHED {:?} cells={}",
        e.fetch_rows("t").await.unwrap(),
        e.patch_cell_count("t")
    );
    e.flush().await.unwrap();
    eprintln!("FOLDED {:?}", e.fetch_rows("t").await.unwrap());
}
