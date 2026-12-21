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

//! Reproductions for the secondary-index cardinality reopen issue.
//!
//! Every committed row must stay queryable after a dump + reopen, and the
//! layout of a chunk must come from the index's own `WITH (cardinality=...)`
//! option / column type, as in C++.

use crate::{Engine, QueryResult};
use parser::Literal;
use storage::{
    secondary_lowcard::LowCardReader,
    secondary_segment::{KeyKind, SecondarySegmentReader},
};
use tempfile::tempdir;

async fn rows(engine: &Engine, sql: &str) -> Vec<Vec<String>> {
    for result in engine.execute(sql).await.unwrap() {
        if let QueryResult::Rows { .. } = result {
            return result.rows_text();
        }
    }
    Vec::new()
}

fn int_rows(n: i64) -> Vec<Vec<Literal>> {
    (0..n)
        .map(|i| vec![Literal::Int(i), Literal::Int(i % 5)])
        .collect()
}

/// The `.idx` chunk files of one index.
fn chunk_files(engine: &Engine, index: &str) -> Vec<std::path::PathBuf> {
    let mut files: Vec<_> = engine
        .index_files("default_db.t", index)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "idx"))
        .collect();
    files.sort();
    files
}

/// What the `INT` chunk actually holds: a low-cardinality bitmap file with
/// 1,000 offsets, a PGM file, or something neither reader accepts.
fn chunk_layout(path: &std::path::Path) -> &'static str {
    let pgm = SecondarySegmentReader::open_with_kind(path, KeyKind::I32)
        .map(|r| r.offsets().len())
        .ok();
    let low = LowCardReader::open_with_kind(path, KeyKind::I32)
        .map(|r| r.offsets().len())
        .ok();
    match (pgm, low) {
        (Some(1000), _) => "pgm",
        (_, Some(1000)) => "low",
        _ => "unknown",
    }
}

async fn reopen(engine: Engine, dir: &std::path::Path) -> Engine {
    crate::new_catalog_ut::reopen(engine, dir).await
}

/// A low-cardinality index must map its chunk on reopen, not index all rows
/// again from the table.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn low_cardinality_int_chunk_is_mapped_on_reopen() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.import_literals("default_db.t", None, int_rows(1000))
        .await
        .unwrap();
    e.execute("CREATE INDEX a ON t (v) WITH (cardinality = low);")
        .await
        .unwrap();
    e.dump_index_transaction("default_db.t", "a").await.unwrap();
    let before = e.secondary_index_state("default_db.t", "v").unwrap();
    let files = chunk_files(&e, "a");
    let layout: Vec<_> = files.iter().map(|p| chunk_layout(p)).collect();
    println!(
        "before reopen: tail={:?} built-in chunks={:?} files={layout:?}",
        before.tail, before.chunks
    );
    assert!(before.tail.is_none(), "the dump emptied the memory tail");
    assert!(!files.is_empty(), "the dump wrote a chunk file");
    assert_eq!(layout, vec!["low"]);
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "200"
    );

    let e = reopen(e, dir.path()).await;
    let after = e.secondary_index_state("default_db.t", "v").unwrap();
    println!(
        "after reopen: tail={:?} built-in chunks={:?}",
        after.tail, after.chunks
    );
    assert!(
        after.tail.is_none(),
        "no row may be indexed again at open (tail={:?})",
        after.tail
    );
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "200"
    );
}

/// The layout must follow the index's own definition, not another index on
/// the same column: `b` asked for `low`, so its chunk must be a bitmap file.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn low_cardinality_layout_follows_the_index_not_its_sibling() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.import_literals("default_db.t", None, int_rows(1000))
        .await
        .unwrap();
    e.execute("CREATE INDEX a ON t (v);").await.unwrap();
    e.execute("CREATE INDEX b ON t (v) WITH (cardinality = low);")
        .await
        .unwrap();
    e.dump_index_transaction("default_db.t", "a").await.unwrap();
    e.dump_index_transaction("default_db.t", "b").await.unwrap();
    let layout_a: Vec<_> = chunk_files(&e, "a")
        .iter()
        .map(|p| chunk_layout(p))
        .collect();
    let layout_b: Vec<_> = chunk_files(&e, "b")
        .iter()
        .map(|p| chunk_layout(p))
        .collect();
    println!("a(high): {layout_a:?}, b(low): {layout_b:?}");
    assert_eq!(layout_a, vec!["pgm"]);
    assert_eq!(layout_b, vec!["low"], "b's own CARDINALITY=low was ignored");
}

/// The mirror case: a high-cardinality index created after a low one must
/// still write a PGM chunk.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn high_cardinality_layout_follows_the_index_not_its_sibling() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.import_literals("default_db.t", None, int_rows(1000))
        .await
        .unwrap();
    e.execute("CREATE INDEX a ON t (v) WITH (cardinality = low);")
        .await
        .unwrap();
    e.execute("CREATE INDEX b ON t (v);").await.unwrap();
    e.dump_index_transaction("default_db.t", "a").await.unwrap();
    e.dump_index_transaction("default_db.t", "b").await.unwrap();
    let layout_a: Vec<_> = chunk_files(&e, "a")
        .iter()
        .map(|p| chunk_layout(p))
        .collect();
    let layout_b: Vec<_> = chunk_files(&e, "b")
        .iter()
        .map(|p| chunk_layout(p))
        .collect();
    println!("a(low): {layout_a:?}, b(high): {layout_b:?}");
    assert_eq!(layout_a, vec!["low"]);
    assert_eq!(
        layout_b,
        vec!["pgm"],
        "b's own default cardinality was ignored"
    );
}

/// A full-text index on the same column must not dictate a secondary index's
/// layout either.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn fulltext_sibling_does_not_change_secondary_layout() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, s VARCHAR);")
        .await
        .unwrap();
    let text_rows: Vec<_> = (0..1000)
        .map(|i| vec![Literal::Int(i), Literal::Str(format!("text{}", i % 5))])
        .collect();
    e.import_literals("default_db.t", None, text_rows)
        .await
        .unwrap();
    e.execute("CREATE INDEX a ON t (s) USING FULLTEXT;")
        .await
        .unwrap();
    e.execute("CREATE INDEX z ON t (s) WITH (cardinality = low);")
        .await
        .unwrap();
    e.dump_index_transaction("default_db.t", "z").await.unwrap();
    // VARCHAR low-cardinality keys are hashed u64, not i32.
    let layout: Vec<_> = chunk_files(&e, "z")
        .iter()
        .map(|p| {
            let pgm = SecondarySegmentReader::open_with_kind(p, KeyKind::U64)
                .map(|r| r.offsets().len())
                .ok();
            let low = LowCardReader::open_with_kind(p, KeyKind::U64)
                .map(|r| r.offsets().len())
                .ok();
            match (pgm, low) {
                (Some(1000), _) => "pgm",
                (_, Some(1000)) => "low",
                _ => "unknown",
            }
        })
        .collect();
    println!("z(varchar low with fulltext sibling): {layout:?}");
    assert_eq!(layout, vec!["low"], "z's own CARDINALITY=low was ignored");
}

/// BOOL is low-cardinality by column type; reopen must map its bitmap chunk.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn bool_low_chunk_is_mapped_on_reopen() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, flag BOOL);")
        .await
        .unwrap();
    let bool_rows: Vec<_> = (0..1000)
        .map(|i| vec![Literal::Int(i), Literal::Int(i32::from(i % 2 == 0) as i64)])
        .collect();
    e.import_literals("default_db.t", None, bool_rows)
        .await
        .unwrap();
    e.execute("CREATE INDEX b ON t (flag);").await.unwrap();
    e.dump_index_transaction("default_db.t", "b").await.unwrap();
    let files = chunk_files(&e, "b");
    let offsets: Vec<_> = files
        .iter()
        .map(|p| {
            LowCardReader::open_with_kind(p, KeyKind::Bool)
                .map(|r| r.offsets().len())
                .ok()
        })
        .collect();
    println!("bool chunk offsets: {offsets:?}");
    assert!(!files.is_empty(), "the dump wrote a BOOL chunk");
    let e = reopen(e, dir.path()).await;
    let after = e.secondary_index_state("default_db.t", "flag").unwrap();
    println!("bool after reopen: tail={:?}", after.tail);
    assert!(after.tail.is_none(), "BOOL rows were indexed again at open");
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE flag = true;").await[0][0],
        "500"
    );
}

/// JSON is low-cardinality by column type; reopen must map its term chunk.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn json_low_chunk_is_mapped_on_reopen() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, doc JSON);")
        .await
        .unwrap();
    let json_rows: Vec<_> = (0..1000)
        .map(|i| {
            vec![
                Literal::Int(i),
                Literal::Str(format!("{{\"k\":{}}}", i % 5)),
            ]
        })
        .collect();
    e.import_literals("default_db.t", None, json_rows)
        .await
        .unwrap();
    e.execute("CREATE INDEX j ON t (doc);").await.unwrap();
    e.dump_index_transaction("default_db.t", "j").await.unwrap();
    let files = chunk_files(&e, "j");
    let offsets: Vec<_> = files
        .iter()
        .map(|p| {
            LowCardReader::open_with_kind(p, KeyKind::Bytes)
                .map(|r| r.offsets().len())
                .ok()
        })
        .collect();
    println!("json chunk offsets: {offsets:?}");
    assert!(!files.is_empty(), "the dump wrote a JSON chunk");
    let e = reopen(e, dir.path()).await;
    let after = e.secondary_index_state("default_db.t", "doc").unwrap();
    println!("json after reopen: tail={:?}", after.tail);
    assert!(
        after.tail.is_none(),
        "JSON terms were indexed again at open"
    );
}

/// A chunk written under the old rule must stay queryable when its layout
/// differs from the index's own definition. `a1`'s PGM bytes copied into `a2`'s
/// chunk simulate an old `a2`; the fallback reader must be published.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn fallback_pgm_chunk_is_published_for_low_index() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.import_literals("default_db.t", None, int_rows(1000))
        .await
        .unwrap();
    e.execute("CREATE INDEX a1 ON t (v);").await.unwrap();
    e.execute("CREATE INDEX a2 ON t (v) WITH (cardinality = low);")
        .await
        .unwrap();
    e.dump_index_transaction("default_db.t", "a1")
        .await
        .unwrap();
    e.dump_index_transaction("default_db.t", "a2")
        .await
        .unwrap();
    let a1_files = chunk_files(&e, "a1");
    let a2_files = chunk_files(&e, "a2");
    assert_eq!(a1_files.len(), 1);
    assert_eq!(a2_files.len(), 1);
    let pgm = std::fs::read(&a1_files[0]).unwrap();
    assert!(SecondarySegmentReader::open_with_kind(&a1_files[0], KeyKind::I32).is_ok());
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "200"
    );
    e.execute("DROP INDEX a1 ON default_db.t;").await.unwrap();
    e.flush().await.unwrap();
    drop(e);
    // Replace the inode: the process-wide mapping cache keys on file identity.
    std::fs::remove_file(&a2_files[0]).unwrap();
    std::fs::write(&a2_files[0], pgm).unwrap();

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let after = e.secondary_index_state("default_db.t", "v").unwrap();
    println!(
        "after reopen: tail={:?} disk={:?}",
        after.tail, after.chunks
    );
    assert!(
        !after.chunks.is_empty(),
        "fallback PGM reader was not published"
    );
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "200"
    );
}

/// Concrete SQL example: `a` is high-cardinality, `b` is low-cardinality.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn sql_example_a_high_then_b_low() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.execute("INSERT INTO t VALUES (1,1),(2,2),(3,3),(4,4),(5,5),(6,3);")
        .await
        .unwrap();
    e.execute("CREATE INDEX a ON t (v);").await.unwrap();
    e.execute("CREATE INDEX b ON t (v) WITH (cardinality = low);")
        .await
        .unwrap();
    e.dump_index_transaction("default_db.t", "a").await.unwrap();
    e.dump_index_transaction("default_db.t", "b").await.unwrap();
    let layout = |index: &str| -> Vec<&'static str> {
        chunk_files(&e, index)
            .iter()
            .map(|p| {
                let pgm = SecondarySegmentReader::open_with_kind(p, KeyKind::I32)
                    .map(|r| r.offsets().len())
                    .ok();
                let low = LowCardReader::open_with_kind(p, KeyKind::I32)
                    .map(|r| r.offsets().len())
                    .ok();
                match (pgm, low) {
                    (Some(6), _) => "pgm",
                    (_, Some(6)) => "low",
                    _ => "unknown",
                }
            })
            .collect()
    };
    println!(
        "SQL example: a(high)={:?}, b(low)={:?}",
        layout("a"),
        layout("b")
    );
    assert_eq!(layout("a"), vec!["pgm"]);
    assert_eq!(layout("b"), vec!["low"]);
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "2"
    );
}

/// The layout of one `.idx` file, whatever number of rows it holds.
fn layout_of(path: &std::path::Path) -> &'static str {
    let pgm = SecondarySegmentReader::open_with_kind(path, KeyKind::I32).is_ok();
    let low = LowCardReader::open_with_kind(path, KeyKind::I32).is_ok();
    match (pgm, low) {
        (true, false) => "pgm",
        (false, true) => "low",
        _ => "unknown",
    }
}

fn insert_sql(start: i64, count: i64) -> String {
    let values: Vec<String> = (start..start + count)
        .map(|i| format!("({i},{})", i % 5))
        .collect();
    format!("INSERT INTO t VALUES {};", values.join(","))
}

/// Optimize folds a high-cardinality index that holds a legacy bitmap chunk
/// beside its new PGM chunks into PGM chunks, without losing rows.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn optimize_merges_legacy_bitmap_into_high_cardinality_index() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.import_literals("default_db.t", None, int_rows(1000))
        .await
        .unwrap();
    // A low index first: the old column-level selector wrote every sibling
    // low, so this is the shape an upgraded database has.
    e.execute("CREATE INDEX lo ON t (v) WITH (cardinality = low);")
        .await
        .unwrap();
    e.execute("CREATE INDEX hi ON t (v);").await.unwrap();
    e.dump_index_transaction("default_db.t", "lo")
        .await
        .unwrap();
    e.dump_index_transaction("default_db.t", "hi")
        .await
        .unwrap();
    let lo_files = chunk_files(&e, "lo");
    let hi_files = chunk_files(&e, "hi");
    assert_eq!(lo_files.len(), 1);
    assert_eq!(hi_files.len(), 1);
    assert_eq!(layout_of(&lo_files[0]), "low");
    assert_eq!(layout_of(&hi_files[0]), "pgm");
    let bitmap = std::fs::read(&lo_files[0]).unwrap();
    e.execute("DROP INDEX lo ON default_db.t;").await.unwrap();
    e.flush().await.unwrap();
    drop(e);
    std::fs::remove_file(&hi_files[0]).unwrap();
    std::fs::write(&hi_files[0], bitmap).unwrap();

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(layout_of(&chunk_files(&e, "hi")[0]), "low");
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "200"
    );
    e.execute(&insert_sql(1000, 10)).await.unwrap();
    e.dump_index_transaction("default_db.t", "hi")
        .await
        .unwrap();
    let files = chunk_files(&e, "hi");
    assert_eq!(files.len(), 2, "expected the legacy and the new chunk");
    let layouts: Vec<_> = files.iter().map(|p| layout_of(p)).collect();
    assert!(layouts.contains(&"low") && layouts.contains(&"pgm"));

    e.optimize_indexes().await.unwrap();
    let files = chunk_files(&e, "hi");
    assert_eq!(files.len(), 1, "optimize did not fold the mixed segment");
    assert_eq!(layout_of(&files[0]), "pgm");
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "202"
    );
    assert!(
        !e.secondary_index_state("default_db.t", "v")
            .unwrap()
            .chunks
            .is_empty(),
        "the folded chunk was not reloaded into the registry"
    );
    let e = reopen(e, dir.path()).await;
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "202"
    );
    let files = chunk_files(&e, "hi");
    assert_eq!(files.len(), 1);
    assert_eq!(layout_of(&files[0]), "pgm");
    assert!(
        !e.secondary_index_state("default_db.t", "v")
            .unwrap()
            .chunks
            .is_empty(),
        "the merged chunk was not published on reopen"
    );
}

/// The mirror: optimize folds a low-cardinality index holding a legacy PGM
/// chunk into a single bitmap chunk.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn optimize_merges_legacy_pgm_into_low_cardinality_index() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.import_literals("default_db.t", None, int_rows(1000))
        .await
        .unwrap();
    e.execute("CREATE INDEX hi ON t (v);").await.unwrap();
    e.execute("CREATE INDEX lo ON t (v) WITH (cardinality = low);")
        .await
        .unwrap();
    e.dump_index_transaction("default_db.t", "hi")
        .await
        .unwrap();
    e.dump_index_transaction("default_db.t", "lo")
        .await
        .unwrap();
    let hi_files = chunk_files(&e, "hi");
    let lo_files = chunk_files(&e, "lo");
    assert_eq!(layout_of(&hi_files[0]), "pgm");
    assert_eq!(layout_of(&lo_files[0]), "low");
    let pgm = std::fs::read(&hi_files[0]).unwrap();
    e.execute("DROP INDEX hi ON default_db.t;").await.unwrap();
    e.flush().await.unwrap();
    drop(e);
    std::fs::remove_file(&lo_files[0]).unwrap();
    std::fs::write(&lo_files[0], pgm).unwrap();

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(layout_of(&chunk_files(&e, "lo")[0]), "pgm");
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "200"
    );
    e.execute(&insert_sql(1000, 10)).await.unwrap();
    e.dump_index_transaction("default_db.t", "lo")
        .await
        .unwrap();
    let files = chunk_files(&e, "lo");
    assert_eq!(files.len(), 2, "expected the legacy and the new chunk");
    let layouts: Vec<_> = files.iter().map(|p| layout_of(p)).collect();
    assert!(layouts.contains(&"low") && layouts.contains(&"pgm"));

    e.optimize_indexes().await.unwrap();
    let files = chunk_files(&e, "lo");
    assert_eq!(files.len(), 1, "optimize did not fold the mixed segment");
    assert_eq!(layout_of(&files[0]), "low");
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "202"
    );
    let e = reopen(e, dir.path()).await;
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "202"
    );
    let files = chunk_files(&e, "lo");
    assert_eq!(files.len(), 1);
    assert_eq!(layout_of(&files[0]), "low");
}

/// A leading unreadable chunk is a gap: the readers that opened stay
/// published, the rows past the gap are reindexed from the blocks, and the
/// index is not withheld.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn leading_unreadable_chunk_is_reindexed_from_rows() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.import_literals("default_db.t", None, int_rows(1000))
        .await
        .unwrap();
    e.execute("CREATE INDEX idx ON t (v);").await.unwrap();
    e.dump_index_transaction("default_db.t", "idx")
        .await
        .unwrap();
    // A reopen makes the new rows continue the same segment, so the segment
    // ends up with two chunks rather than one per segment.
    let e = reopen(e, dir.path()).await;
    e.execute(&insert_sql(1000, 10)).await.unwrap();
    e.dump_index_transaction("default_db.t", "idx")
        .await
        .unwrap();
    let files = chunk_files(&e, "idx");
    assert_eq!(files.len(), 2);
    assert!(
        files.iter().all(|p| p.to_string_lossy().contains("seg_0/")),
        "expected both chunks in one segment: {files:?}"
    );
    e.flush().await.unwrap();
    drop(e);
    std::fs::remove_file(&files[0]).unwrap();

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "202"
    );
    let state = e.secondary_index_state("default_db.t", "v").unwrap();
    assert_eq!(
        state.chunks.len(),
        1,
        "the surviving reader must be published"
    );
    assert!(
        state.tail.is_some(),
        "the rows past the leading gap must be in the tail"
    );
    let e = reopen(e, dir.path()).await;
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "202"
    );
    let state = e.secondary_index_state("default_db.t", "v").unwrap();
    assert_eq!(state.chunks.len(), 1);
    assert!(state.tail.is_some());
}

/// A missing leading source in optimize is rebuilt from the rows into a fresh
/// contiguous chunk instead of leaving a record list that starts nonzero.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn optimize_rebuilds_a_missing_leading_source_from_rows() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.import_literals("default_db.t", None, int_rows(1000))
        .await
        .unwrap();
    e.execute("CREATE INDEX idx ON t (v);").await.unwrap();
    e.dump_index_transaction("default_db.t", "idx")
        .await
        .unwrap();
    let e = reopen(e, dir.path()).await;
    e.execute(&insert_sql(1000, 10)).await.unwrap();
    e.dump_index_transaction("default_db.t", "idx")
        .await
        .unwrap();
    let files = chunk_files(&e, "idx");
    assert_eq!(files.len(), 2);
    assert!(
        files.iter().all(|p| p.to_string_lossy().contains("seg_0/")),
        "expected both chunks in one segment: {files:?}"
    );
    std::fs::remove_file(&files[0]).unwrap();

    e.optimize_indexes().await.unwrap();
    let files = chunk_files(&e, "idx");
    assert_eq!(files.len(), 1, "the segment was not rebuilt into one chunk");
    assert_eq!(layout_of(&files[0]), "pgm");
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "202"
    );
    let e = reopen(e, dir.path()).await;
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "202"
    );
    assert!(
        !e.secondary_index_state("default_db.t", "v")
            .unwrap()
            .chunks
            .is_empty(),
        "the rebuilt chunk was not published on reopen"
    );
}

/// An interior unreadable chunk keeps every readable reader published and
/// reindexes the rows past the gap from the blocks.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn interior_unreadable_chunk_keeps_prefix_and_reindexes_gap() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.import_literals("default_db.t", None, int_rows(1000))
        .await
        .unwrap();
    e.execute("CREATE INDEX idx ON t (v);").await.unwrap();
    e.dump_index_transaction("default_db.t", "idx")
        .await
        .unwrap();
    let e = reopen(e, dir.path()).await;
    e.execute(&insert_sql(1000, 10)).await.unwrap();
    e.dump_index_transaction("default_db.t", "idx")
        .await
        .unwrap();
    let e = reopen(e, dir.path()).await;
    e.execute(&insert_sql(1010, 10)).await.unwrap();
    e.dump_index_transaction("default_db.t", "idx")
        .await
        .unwrap();
    let files = chunk_files(&e, "idx");
    assert_eq!(files.len(), 3);
    assert!(
        files.iter().all(|p| p.to_string_lossy().contains("seg_0/")),
        "expected all chunks in one segment: {files:?}"
    );
    e.flush().await.unwrap();
    drop(e);
    std::fs::remove_file(&files[1]).unwrap();

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "204"
    );
    let state = e.secondary_index_state("default_db.t", "v").unwrap();
    assert_eq!(
        state.chunks.len(),
        2,
        "the readers before and after the gap must both be published"
    );
    assert!(state.tail.is_some(), "the gap rows must be in the tail");
    let e = reopen(e, dir.path()).await;
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "204"
    );
    let state = e.secondary_index_state("default_db.t", "v").unwrap();
    assert_eq!(state.chunks.len(), 2);
}

/// Dumping a tail rebuilt from an interior gap must keep the index published
/// after reopen: the stale record of the missing chunk must not overlap the
/// new chunk in the recovery validation.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serialises the whole test
async fn gap_recovery_then_dump_keeps_index_published() {
    let _serialised = storage::mapped::test_guard();
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.import_literals("default_db.t", None, int_rows(1000))
        .await
        .unwrap();
    e.execute("CREATE INDEX idx ON t (v);").await.unwrap();
    e.dump_index_transaction("default_db.t", "idx")
        .await
        .unwrap();
    let e = reopen(e, dir.path()).await;
    e.execute(&insert_sql(1000, 10)).await.unwrap();
    e.dump_index_transaction("default_db.t", "idx")
        .await
        .unwrap();
    let e = reopen(e, dir.path()).await;
    e.execute(&insert_sql(1010, 10)).await.unwrap();
    e.dump_index_transaction("default_db.t", "idx")
        .await
        .unwrap();
    let files = chunk_files(&e, "idx");
    assert_eq!(files.len(), 3);
    e.flush().await.unwrap();
    drop(e);
    std::fs::remove_file(&files[1]).unwrap();

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "204"
    );
    e.dump_index_transaction("default_db.t", "idx")
        .await
        .unwrap();
    let e = reopen(e, dir.path()).await;
    assert_eq!(
        rows(&e, "SELECT count(*) FROM default_db.t WHERE v = 3;").await[0][0],
        "204"
    );
    let state = e.secondary_index_state("default_db.t", "v").unwrap();
    assert_eq!(state.chunks.len(), 3);
}
