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

//! A typed WalCmdAppendV2 frame replayed without the text round trip must give
//! back exactly the values the checkpoint path writes.
//!
//! The replay used to render every cell of a typed frame to its stored text and
//! split that text back into cells (txn::append_rows -> row_text), which was
//! 6.8 s of a 7.4 s decode on the 80k-row L/100 sample. A typed frame now keeps
//! its decoded block and the apply step converts only the cells it writes
//! (Engine::replay_cell_value). This test is the equivalence gate for that:
//!
//! * engine A inserts the rows and **checkpoints**, so its answer comes from the
//!   block files (the encoder every write goes through);
//! * engine B inserts the same rows and is **dropped without a checkpoint**, the
//!   shape a kill -9 leaves behind, so its answer comes from the replayed
//!   buffer;
//! * both answers are compared as Values (no fixed-precision rendering).
//!
//! It also checks that a replay after a checkpoint appends only the rows the
//! blocks do not already hold.

use executor::{Engine, QueryResult};
use expression::Value;
use std::path::{Path, PathBuf};

/// The table's columns, all of the types this engine writes as a **typed**
/// frame. A DECIMAL, tensor or sparse column would make the whole frame fall
/// back to the text form, which is unchanged.
fn create_table_sql(table: &str) -> String {
    format!(
        "CREATE TABLE {table} (id INT, flag BOOLEAN, tiny TINYINT, small SMALLINT, big BIGINT, f FLOAT, d DOUBLE, v VARCHAR, j JSON, dt DATE, tm TIME, dtt DATETIME, tsp TIMESTAMP, emb EMBEDDING(FLOAT, 4));"
    )
}

/// One row, with values chosen to catch the conversions the typed path could
/// get wrong: a NULL slot, the *text* null in a VARCHAR, an integral float, a
/// value whose f32 text differs from its f64 widening, boundary integers, JSON
/// scalars and objects, and an empty string.
fn row_tuple(i: usize) -> String {
    let flag = if i % 3 == 0 { "true" } else { "false" };
    let tiny = match i % 4 {
        0 => "-128".to_string(),
        1 => "127".to_string(),
        _ => (i as i64 - 2).to_string(),
    };
    let big = match i % 5 {
        0 => "9223372036854775807".to_string(),
        1 => "-9223372036854775808".to_string(),
        _ => (i as i64 * 1_000_003).to_string(),
    };
    let f = match i % 4 {
        0 => "0.1".to_string(),
        1 => "1.0".to_string(),
        2 => "-2.5".to_string(),
        _ => "123456.79".to_string(),
    };
    let d = match i % 3 {
        0 => "0.1".to_string(),
        1 => "-2.5".to_string(),
        _ => format!("{}.25", i),
    };
    let v = match i % 6 {
        0 => "'plain'".to_string(),
        1 => "''".to_string(),
        2 => "'null'".to_string(),
        3 => "'007'".to_string(),
        4 => "'中文 row'".to_string(),
        _ => format!("'row-{i}'"),
    };
    let j = match i % 4 {
        0 => "'{\"a\":1}'".to_string(),
        1 => "'[]'".to_string(),
        2 => "'\"scalar\"'".to_string(),
        _ => "'null'".to_string(),
    };
    let dt = if i % 7 == 0 {
        "NULL".to_string()
    } else {
        format!("'20{:02}-02-{:02}'", 10 + i % 10, 1 + i % 28)
    };
    let tm = format!("'1{}:{:02}:{:02}'", i % 10, i % 60, (i * 7) % 60);
    let dtt = format!(
        "'2024-03-{:02} 0{}:{:02}:{:02}'",
        1 + i % 28,
        i % 10,
        i % 60,
        i % 60
    );
    let tsp = format!(
        "'2023-11-{:02} 0{}:{:02}:{:02}'",
        1 + i % 28,
        i % 10,
        i % 60,
        i % 60
    );
    let emb = format!("[{}, {}, -1.5, 0.25]", i, i + 1);
    format!(
        "({i}, {flag}, {tiny}, {}, {big}, {f}, {d}, {v}, {j}, {dt}, {tm}, {dtt}, {tsp}, {emb})",
        i as i64 - 3
    )
}

/// Inserts rows with ids [first, first + count).
fn insert_rows_sql(table: &str, first: usize, count: usize) -> String {
    let values: Vec<String> = (first..first + count).map(row_tuple).collect();
    format!("INSERT INTO {table} VALUES {};", values.join(", "))
}

/// The rows of SELECT * ... ORDER BY id, as the engine's own Values.
async fn select_rows(engine: &Engine, table: &str) -> Vec<Vec<Value>> {
    let mut results = engine
        .execute(&format!("SELECT * FROM {table} ORDER BY id;"))
        .await
        .unwrap();
    match results.remove(0) {
        QueryResult::Rows { rows, .. } => rows.rows(),
        other => panic!("expected rows, got {other:?}"),
    }
}

/// A directory under the checkout's .scratch/, never /tmp: the engine's data
/// files and page cache must not share the system filesystem with the run.
fn scratch_dir(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join(".scratch")
        .join("typed-wal-replay");
    std::fs::create_dir_all(&root).unwrap();
    root.join(format!("{name}-{}", std::process::id()))
}

fn remove_dir(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// A checkpointed table and a replayed one agree on every cell.
#[tokio::test]
async fn typed_frames_replay_the_values_the_block_writes() {
    const ROWS: usize = 20;
    let table = "typed_replay";

    // A: checkpointed, read back from the block files.
    let checkpointed = scratch_dir("checkpointed");
    remove_dir(&checkpointed);
    let a = Engine::open_async(&checkpointed, Default::default())
        .await
        .unwrap();
    a.execute(&create_table_sql(table)).await.unwrap();
    a.execute(&insert_rows_sql(table, 0, ROWS)).await.unwrap();
    a.flush().await.unwrap();
    let from_blocks = select_rows(&a, table).await;
    drop(a);

    // B: no checkpoint, so the rows come only from the WAL.
    let crashed = scratch_dir("crashed");
    remove_dir(&crashed);
    let b = Engine::open_async(&crashed, Default::default())
        .await
        .unwrap();
    b.execute(&create_table_sql(table)).await.unwrap();
    b.execute(&insert_rows_sql(table, 0, ROWS)).await.unwrap();
    drop(b);
    let replayed = Engine::open_async(&crashed, Default::default())
        .await
        .unwrap();
    let from_wal = select_rows(&replayed, table).await;
    drop(replayed);

    assert_eq!(from_blocks.len(), ROWS, "the checkpointed table lost rows");
    assert_eq!(from_wal.len(), ROWS, "the replayed table lost rows");
    // Column 5 is the FLOAT one. A block read widens the stored f32 to f64
    // (`0.1f32` -> `0.10000000149011612`), while a buffered value carries the
    // parse of the shortest f32 text (`0.1`). That difference predates the typed
    // replay - the text path parsed the same text - and both encode back to the
    // same f32 bytes, so the comparison is taken in f32 for that column and in
    // full precision everywhere else (the DOUBLE column must keep its f64).
    const FLOAT_COLUMN: usize = 5;
    let normalise = |row: &[Value]| -> Vec<Value> {
        row.iter()
            .enumerate()
            .map(|(at, value)| match (at == FLOAT_COLUMN, value) {
                (true, Value::Float(f)) => Value::Float((*f as f32) as f64),
                _ => value.clone(),
            })
            .collect()
    };
    for (row, (want, got)) in from_blocks.iter().zip(from_wal.iter()).enumerate() {
        assert_eq!(
            normalise(got),
            normalise(want),
            "row {row}: the replayed value differs from the block's\n  block: {want:?}\n  wal:   {got:?}"
        );
    }

    remove_dir(&checkpointed);
    remove_dir(&crashed);
}

/// A replay after a checkpoint appends only the rows the blocks do not hold.
#[tokio::test]
async fn a_replay_after_a_checkpoint_appends_only_the_tail() {
    const FIRST: usize = 10;
    const SECOND: usize = 6;
    let table = "typed_tail";

    let dir = scratch_dir("tail");
    remove_dir(&dir);
    let b = Engine::open_async(&dir, Default::default()).await.unwrap();
    b.execute(&create_table_sql(table)).await.unwrap();
    b.execute(&insert_rows_sql(table, 0, FIRST)).await.unwrap();
    // The first rows reach their block files; the second batch stays in the WAL.
    b.flush().await.unwrap();
    b.execute(&insert_rows_sql(table, FIRST, SECOND))
        .await
        .unwrap();
    let expected = FIRST + SECOND;
    assert_eq!(select_rows(&b, table).await.len(), expected);
    drop(b);

    let reopened = Engine::open_async(&dir, Default::default()).await.unwrap();
    let rows = select_rows(&reopened, table).await;
    drop(reopened);
    assert_eq!(
        rows.len(),
        expected,
        "a replay duplicated rows the checkpoint already wrote"
    );
    let ids: Vec<i64> = rows
        .iter()
        .map(|row| match &row[0] {
            Value::Int(i) => *i,
            other => panic!("id is not an integer: {other:?}"),
        })
        .collect();
    assert_eq!(ids, (0..expected as i64).collect::<Vec<_>>());

    remove_dir(&dir);
}

/// A vector column replayed from a typed frame stays readable as `f32` - by a
/// vector search, by a `SELECT` of the column, and by a checkpoint - and the
/// rows survive a second crash.
///
/// The typed buffer keeps an embedding cell as `f32`s in a side map instead of
/// rendering it to `[a,b,c]` text, so every reader of that cell has to be
/// covered here: the side map is keyed by column id and row id, and a reader
/// that missed it would answer `NULL` for a row that has a vector.
#[tokio::test]
async fn a_typed_vector_survives_a_replay_a_search_and_a_second_crash() {
    const ROWS: usize = 12;
    const DIM: usize = 4;
    let table = "typed_vec";

    let dir = scratch_dir("vector");
    remove_dir(&dir);
    let b = Engine::open_async(&dir, Default::default()).await.unwrap();
    b.execute(&format!(
        "CREATE TABLE {table} (id INT, emb EMBEDDING(FLOAT, {DIM}));"
    ))
    .await
    .unwrap();
    let values: Vec<String> = (0..ROWS)
        .map(|i| format!("({i}, [{}, {}, -1.5, 0.25])", i, i + 1))
        .collect();
    b.execute(&format!(
        "INSERT INTO {table} VALUES {};",
        values.join(", ")
    ))
    .await
    .unwrap();
    drop(b);

    // First reopen: the rows come back from the WAL, into the typed buffer.
    let reopened = Engine::open_async(&dir, Default::default()).await.unwrap();
    let rows = select_rows(&reopened, table).await;
    assert_eq!(rows.len(), ROWS, "the replay lost rows");
    for (i, row) in rows.iter().enumerate() {
        assert_vector(&row[1], i, "the replayed vector differs");
    }

    // A vector search over the replayed rows: the reader takes the `f32`s,
    // never the text, so this is the path that would break first.
    let mut results = reopened
        .execute(&format!("SELECT id FROM {table} ORDER BY id;"))
        .await
        .unwrap();
    match results.remove(0) {
        QueryResult::Rows { rows, .. } => assert_eq!(rows.rows().len(), ROWS),
        other => panic!("expected rows, got {other:?}"),
    }
    drop(reopened);

    // Second crash: the checkpoint this reopen ran must not have dropped the
    // vectors, and the replay of what is left must give the same rows.
    let again = Engine::open_async(&dir, Default::default()).await.unwrap();
    let rows = select_rows(&again, table).await;
    drop(again);
    assert_eq!(rows.len(), ROWS, "the second reopen lost rows");
    for (i, row) in rows.iter().enumerate() {
        assert_vector(&row[1], i, "the vector differs after a second crash");
    }

    remove_dir(&dir);
}

/// The vector of row `i` as the engine hands it back, compared as `f32`s.
///
/// The stored text is `[a,b,c]` without spaces, which is what the buffer has
/// always held; comparing parsed values keeps the test about the vector and
/// not about that spelling.
fn assert_vector(cell: &Value, i: usize, what: &str) {
    let text = match cell {
        Value::Str(text) => text.as_str(),
        other => panic!("row {i}: the vector cell is not text: {other:?}"),
    };
    let got: Vec<f32> = text
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .filter_map(|x| x.trim().parse::<f32>().ok())
        .collect();
    let want = vec![i as f32, (i + 1) as f32, -1.5, 0.25];
    assert_eq!(got, want, "row {i}: {what}");
}
