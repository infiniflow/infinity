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

//! Secondary indexes on `FLOAT` and `DOUBLE` columns.
//!
//! Every query runs on `t`, which carries the index, and on `u`, an unindexed
//! copy holding the same rows: the two must return the same rows at every
//! stage of the index's life. A direct read of the index must also name every
//! row `u` returns - otherwise a lookup that declined (and so fell back to a
//! scan) would pass for one that answered.

use super::*;
use tempfile::tempdir;

const LAYOUTS: [&str; 2] = ["", " WITH (cardinality = low)"];

async fn ids(e: &Engine, sql: &str) -> Vec<i64> {
    let mut out = Vec::new();
    for result in e.execute(sql).await.unwrap() {
        if let QueryResult::Rows { .. } = result {
            out.extend(
                result
                    .rows_text()
                    .iter()
                    .map(|row| row[0].parse::<i64>().unwrap()),
            );
        }
    }
    out.sort_unstable();
    out
}

/// The `id` of each row of `table`, by row id.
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

/// A read of `t`'s index on `column`, bypassing the planner.
#[derive(Debug)]
enum Probe {
    Eq(Literal),
    Range(Value, Value),
}

fn eq(value: f64) -> Probe {
    Probe::Eq(Literal::Float(value))
}

fn range(lo: Value, hi: Value) -> Probe {
    Probe::Range(lo, hi)
}

const OPEN_LO: Value = Value::Float(f64::NEG_INFINITY);
const OPEN_HI: Value = Value::Float(f64::INFINITY);

/// The `id`s of the rows a direct read of `t`'s index on `column` names.
async fn index_ids(e: &Engine, column: &str, probe: &Probe) -> Vec<i64> {
    let rows = match probe {
        Probe::Eq(value) => e.index_lookup("t", column, value),
        Probe::Range(lo, hi) => e.index_range_lookup("t", column, &[(lo.clone(), hi.clone())]),
    }
    .unwrap_or_else(|| panic!("the index on `{column}` does not answer {probe:?}"));
    let id_of = id_by_row(e, "t").await;
    let mut out: Vec<i64> = rows
        .iter()
        .filter_map(|row| id_of.get(row).copied())
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// `t` and `u` return the same rows for each `(predicate, probe)`, and the
/// probe of `t`'s index on `column` names every one of them.
async fn check(e: &Engine, stage: &str, column: &str, queries: &[(String, Probe)]) {
    for (predicate, probe) in queries {
        let want = ids(e, &format!("SELECT id FROM u WHERE {predicate};")).await;
        let got = ids(e, &format!("SELECT id FROM t WHERE {predicate};")).await;
        assert_eq!(got, want, "{stage}: `{predicate}`, indexed vs. not");
        let named = index_ids(e, column, probe).await;
        let missing: Vec<i64> = want
            .iter()
            .filter(|id| named.binary_search(id).is_err())
            .copied()
            .collect();
        assert!(
            missing.is_empty(),
            "{stage}: the index does not name {missing:?} for `{predicate}`"
        );
    }
}

fn values(rows: impl IntoIterator<Item = (i64, String)>) -> String {
    rows.into_iter()
        .map(|(id, v)| format!("({id}, {v})"))
        .collect::<Vec<_>>()
        .join(", ")
}

async fn reopen(e: Engine, dir: &std::path::Path) -> Engine {
    e.flush().await.unwrap();
    drop(e);
    Engine::open_async(dir, Default::default()).await.unwrap()
}

/// Creates `t` and `u` with `(id INT, v <ty>)`, builds `t`'s index on `v` over
/// `first`, then checks `queries` after the build, after `later` is inserted
/// and dumped, after a reopen, after an optimize, and after a second reopen.
async fn check_every_stage(
    ty: &str,
    layout: &str,
    first: &str,
    later: &str,
    queries: &[(String, Probe)],
) {
    let dir = tempdir().unwrap();
    let mut e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    for table in ["t", "u"] {
        e.execute(&format!("CREATE TABLE {table} (id INT, v {ty});"))
            .await
            .unwrap();
        e.execute(&format!("INSERT INTO {table} VALUES {first};"))
            .await
            .unwrap();
    }
    e.flush().await.unwrap();
    e.execute(&format!("CREATE INDEX i ON t (v){layout};"))
        .await
        .unwrap();
    let what = |stage: &str| format!("{ty}{layout}, {stage}");
    check(&e, &what("built"), "v", queries).await;
    for table in ["t", "u"] {
        e.execute(&format!("INSERT INTO {table} VALUES {later};"))
            .await
            .unwrap();
    }
    check(&e, &what("inserted"), "v", queries).await;
    e.dump_index_transaction("t", "i").await.unwrap();
    check(&e, &what("dumped"), "v", queries).await;
    e = reopen(e, dir.path()).await;
    check(&e, &what("reopened"), "v", queries).await;
    optimize_merging(&e, &what("optimized")).await;
    check(&e, &what("optimized"), "v", queries).await;
    e = reopen(e, dir.path()).await;
    check(&e, &what("optimized and reopened"), "v", queries).await;
}

/// The chunk files of index `i` on `t`.
fn chunk_files(e: &Engine) -> Vec<Vec<u8>> {
    let id = e
        .storage
        .catalog
        .indexes_of_table(&e.qualified_table("t"))
        .unwrap()
        .into_iter()
        .find(|index| index.name == "i")
        .unwrap()
        .id;
    e.catalog_index_files("t", id)
        .into_iter()
        .map(|(_, _, path)| std::fs::read(path).unwrap())
        .collect()
}

/// A chunk stores a float key as its raw little-endian bits.
fn chunk_key_bytes(ty: &str, value: f64) -> Vec<u8> {
    if ty == "FLOAT" {
        (value as f32).to_le_bytes().to_vec()
    } else {
        value.to_le_bytes().to_vec()
    }
}

fn holds(chunk: &[u8], key: &[u8]) -> bool {
    chunk.windows(key.len()).any(|window| window == key)
}

/// Optimizes `t`, and checks that the merge happened: the index had two or
/// more chunks, and has one afterwards. Otherwise an optimize that merged
/// nothing would pass, since the original chunks answer the same queries.
async fn optimize_merging(e: &Engine, what: &str) {
    let before = chunk_files(e).len();
    assert!(before >= 2, "{what}: {before} chunk(s) before the optimize");
    e.optimize_all_secondary_indexes().await.unwrap();
    assert_eq!(chunk_files(e).len(), 1, "{what}: chunks after the optimize");
}

/// The issue's table (infiniflow/infinity#3637): `v = 2.1234567`, a range
/// around it and an integer range, at every stage of both layouts. Before the
/// fix the memory tail keyed a value from its six-decimal text, so the build's
/// chunk held `2.1234567` and a dumped one `2.123457`; each lookup found one of
/// the two.
#[tokio::test]
async fn float_index_answers_like_the_scan_at_every_stage() {
    let rows = |ids: std::ops::Range<i64>| values(ids.map(|i| (i, format!("{}.1234567", i % 4))));
    let queries = || {
        vec![
            ("v = 2.1234567".to_string(), eq(2.1234567)),
            (
                "v > 2.1234566 AND v < 2.1234568".to_string(),
                range(Value::Float(2.1234566), Value::Float(2.1234568)),
            ),
            (
                "v > 2 AND v < 3".to_string(),
                range(Value::Int(2), Value::Int(3)),
            ),
        ]
    };
    for ty in ["DOUBLE", "FLOAT"] {
        for layout in LAYOUTS {
            check_every_stage(ty, layout, &rows(0..40), &rows(40..50), &queries()).await;
        }
    }
    // The ranges are not vacuous, and every chunk the index wrote - the build's,
    // the dump's and the merge's - holds the value's own key, whichever write
    // fed the memory tail: an INSERT and an UPDATE, or a COPY. (The COPY runs
    // on an empty table: one after an INSERT drops that INSERT's rows from the
    // index whatever the column's type.)
    for ty in ["DOUBLE", "FLOAT"] {
        for layout in LAYOUTS {
            for write in ["INSERT", "COPY"] {
                let dir = tempdir().unwrap();
                let e = Engine::open_async(dir.path(), Default::default())
                    .await
                    .unwrap();
                e.execute(&format!("CREATE TABLE t (id INT, v {ty});"))
                    .await
                    .unwrap();
                if write == "INSERT" {
                    e.execute(&format!("INSERT INTO t VALUES {};", rows(0..40)))
                        .await
                        .unwrap();
                    e.execute(&format!("CREATE INDEX i ON t (v){layout};"))
                        .await
                        .unwrap();
                    e.execute(&format!("INSERT INTO t VALUES {};", rows(40..50)))
                        .await
                        .unwrap();
                    e.execute("UPDATE t SET v = 2.1234567 WHERE id = 2;")
                        .await
                        .unwrap();
                } else {
                    e.execute(&format!("CREATE INDEX i ON t (v){layout};"))
                        .await
                        .unwrap();
                    let csv = dir.path().join("rows.csv");
                    let lines: Vec<String> = (0..50)
                        .map(|i| format!("{i},{}.1234567\n", i % 4))
                        .collect();
                    std::fs::write(&csv, lines.concat()).unwrap();
                    e.execute(&format!(
                        "COPY t FROM '{}' WITH ( DELIMITER ',', FORMAT CSV );",
                        csv.display()
                    ))
                    .await
                    .unwrap();
                }
                e.dump_index_transaction("t", "i").await.unwrap();
                // A COPY into an empty table writes one chunk, so an optimize
                // has nothing to merge there.
                let stages: &[&str] = if write == "INSERT" {
                    &["dumped", "optimized"]
                } else {
                    &["dumped"]
                };
                for &stage in stages {
                    let what = format!("{ty}{layout}, {write}, {stage}");
                    if stage == "optimized" {
                        optimize_merging(&e, &what).await;
                    }
                    let chunks = chunk_files(&e);
                    assert!(!chunks.is_empty(), "{what}: no chunk");
                    for chunk in &chunks {
                        assert!(
                            holds(chunk, &chunk_key_bytes(ty, 2.1234567))
                                && !holds(chunk, &chunk_key_bytes(ty, 2.123457)),
                            "{what}: a chunk holds a key rounded to six decimals"
                        );
                    }
                    for predicate in ["v > 2.1234566 AND v < 2.1234568", "v > 2 AND v < 3"] {
                        let got = ids(&e, &format!("SELECT id FROM t WHERE {predicate};")).await;
                        assert_eq!(got.len(), 12, "{what}: `{predicate}`");
                    }
                }
            }
        }
    }
}

/// Rows the WAL replays at open reach the memory tail as the logged
/// literals, and are keyed by value like any other write: no chunk dumped
/// after the replay holds a key rounded to six decimals.
#[tokio::test]
async fn float_index_keys_replayed_rows_by_value() {
    for ty in ["DOUBLE", "FLOAT"] {
        for layout in LAYOUTS {
            let what = format!("{ty}{layout}");
            let dir = tempdir().unwrap();
            let e = Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap();
            e.execute(&format!("CREATE TABLE t (id INT, v {ty});"))
                .await
                .unwrap();
            e.execute(&format!("CREATE INDEX i ON t (v){layout};"))
                .await
                .unwrap();
            let rows = values((0..20).map(|i| (i, format!("{}.1234567", i % 4))));
            e.execute(&format!("INSERT INTO t VALUES {rows};"))
                .await
                .unwrap();
            // No flush: the open replays the INSERT from the WAL.
            drop(e);
            let e = Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap();
            e.dump_index_transaction("t", "i").await.unwrap();
            let chunks = chunk_files(&e);
            assert!(!chunks.is_empty(), "{what}: no chunk");
            for chunk in &chunks {
                assert!(
                    holds(chunk, &chunk_key_bytes(ty, 2.1234567))
                        && !holds(chunk, &chunk_key_bytes(ty, 2.123457)),
                    "{what}: a chunk holds a key rounded to six decimals"
                );
            }
            let got = ids(&e, "SELECT id FROM t WHERE v > 2 AND v < 3;").await;
            assert_eq!(got.len(), 5, "{what}");
        }
    }
}

/// An integer literal compared with a float column is a float: `v > 2` keeps
/// `2.5`. The push-down used to step it as an integer, to `v >= 3`, so
/// `v > 2 AND v < 3` matched nothing.
#[tokio::test]
async fn float_index_takes_integer_bounds() {
    let rows = |ids: std::ops::Range<i64>| {
        values(ids.map(|i| {
            (
                i,
                ["1.5", "2.0", "2.5", "3.0", "3.5"][i as usize % 5].to_string(),
            )
        }))
    };
    let queries = || {
        let int = Value::Int;
        vec![
            ("v > 2 AND v < 3".to_string(), range(int(2), int(3))),
            ("v > 2".to_string(), range(int(2), OPEN_HI)),
            ("v >= 2".to_string(), range(int(2), OPEN_HI)),
            ("v < 3".to_string(), range(OPEN_LO, int(3))),
            ("v <= 3".to_string(), range(OPEN_LO, int(3))),
            ("v >= 2 AND v <= 3".to_string(), range(int(2), int(3))),
            ("v = 2".to_string(), Probe::Eq(Literal::Int(2))),
            ("v = 3".to_string(), Probe::Eq(Literal::Int(3))),
        ]
    };
    for ty in ["DOUBLE", "FLOAT"] {
        for layout in LAYOUTS {
            check_every_stage(ty, layout, &rows(0..20), &rows(20..30), &queries()).await;
        }
    }
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v DOUBLE);")
        .await
        .unwrap();
    e.execute("CREATE INDEX i ON t (v);").await.unwrap();
    e.execute(&format!("INSERT INTO t VALUES {};", rows(0..20)))
        .await
        .unwrap();
    for (predicate, count) in [("v > 2 AND v < 3", 4), ("v > 2", 12), ("v = 2", 4)] {
        let got = ids(&e, &format!("SELECT id FROM t WHERE {predicate};")).await;
        assert_eq!(got.len(), count, "`{predicate}`");
    }
}

/// `CAST(v AS DOUBLE)` on a `BIGINT` column: past 2^53 the cast rounds
/// (`2^54 + 3` casts to `2^54 + 4`), so a bound stepped by a float ulp and
/// mapped back to an integer drops rows whose cast meets it. Each query must
/// return what the unindexed copy returns, at every stage.
#[tokio::test]
async fn bigint_cast_to_double_keeps_rows_past_2_pow_53() {
    let values_text = [
        "2",
        "3",
        "9007199254740992",
        "9007199254740993",
        "18014398509481984",
        "18014398509481987",
        "9223372036854775295",
        "9223372036854775807",
        "-9007199254740993",
        "-9223372036854775807",
    ];
    let rows = |from: usize| {
        values(
            values_text
                .iter()
                .enumerate()
                .map(|(i, v)| ((from + i) as i64, v.to_string())),
        )
    };
    let predicates = [
        "CAST(v AS DOUBLE) < 9223372036854775807",
        "CAST(v AS DOUBLE) >= 9223372036854775807",
        "CAST(v AS DOUBLE) > 18014398509481984",
        "CAST(v AS DOUBLE) <= 9007199254740992",
        "CAST(v AS DOUBLE) = 9007199254740992",
        "CAST(v AS DOUBLE) < -9007199254740992",
        "CAST(v AS DOUBLE) > 2",
        "CAST(v AS DOUBLE) > 2 AND CAST(v AS DOUBLE) < 4",
    ];
    for layout in LAYOUTS {
        let dir = tempdir().unwrap();
        let mut e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        for table in ["t", "u"] {
            e.execute(&format!("CREATE TABLE {table} (id INT, v BIGINT);"))
                .await
                .unwrap();
            e.execute(&format!("INSERT INTO {table} VALUES {};", rows(0)))
                .await
                .unwrap();
        }
        e.execute(&format!("CREATE INDEX i ON t (v){layout};"))
            .await
            .unwrap();
        for stage in ["built", "inserted", "dumped", "reopened"] {
            match stage {
                "inserted" => {
                    for table in ["t", "u"] {
                        e.execute(&format!("INSERT INTO {table} VALUES {};", rows(10)))
                            .await
                            .unwrap();
                    }
                }
                "dumped" => e.dump_index_transaction("t", "i").await.unwrap(),
                "reopened" => e = reopen(e, dir.path()).await,
                _ => {}
            }
            for predicate in predicates {
                let want = ids(&e, &format!("SELECT id FROM u WHERE {predicate};")).await;
                let got = ids(&e, &format!("SELECT id FROM t WHERE {predicate};")).await;
                assert_eq!(got, want, "BIGINT{layout}, {stage}: `{predicate}`");
            }
        }
    }
}

/// `i64::MAX` and `i64::MIN` are values here, not open ends: compared with a
/// float column they name the rows holding `2^63` and `-2^63`.
#[tokio::test]
async fn float_index_takes_the_i64_limits_as_values() {
    const MAX: &str = "9223372036854775807";
    const MIN: &str = "-9223372036854775808";
    let rows = |ids: std::ops::Range<i64>| {
        values(ids.map(|i| {
            let v = [MAX, "-9223372036854775807", "1.5", "9.3e18"][i as usize % 4];
            (i, v.to_string())
        }))
    };
    let queries = || {
        let (max, min) = (Value::Int(i64::MAX), Value::Int(i64::MIN));
        vec![
            (format!("v = {MAX}"), Probe::Eq(Literal::Int(i64::MAX))),
            (format!("v = {MIN}"), Probe::Eq(Literal::Int(i64::MIN))),
            (
                format!("v >= {MAX} AND v <= {MAX}"),
                range(max.clone(), max.clone()),
            ),
            (format!("v >= {MAX}"), range(max.clone(), OPEN_HI)),
            (format!("v <= {MIN}"), range(OPEN_LO, min)),
        ]
    };
    for ty in ["DOUBLE", "FLOAT"] {
        for layout in LAYOUTS {
            check_every_stage(ty, layout, &rows(0..8), &rows(8..12), &queries()).await;
        }
    }
    // The equality shortcut also picks the rows an UPDATE or DELETE touches.
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    for table in ["t", "u"] {
        e.execute(&format!("CREATE TABLE {table} (id INT, v DOUBLE);"))
            .await
            .unwrap();
    }
    e.execute("CREATE INDEX i ON t (v);").await.unwrap();
    for table in ["t", "u"] {
        e.execute(&format!("INSERT INTO {table} VALUES {};", rows(0..8)))
            .await
            .unwrap();
        e.execute(&format!("DELETE FROM {table} WHERE v = {MAX};"))
            .await
            .unwrap();
    }
    let want = ids(&e, "SELECT id FROM u;").await;
    assert_eq!(want, vec![1, 2, 3, 5, 6, 7]);
    assert_eq!(
        ids(&e, "SELECT id FROM t;").await,
        want,
        "DELETE WHERE v = {MAX}"
    );
}

/// Values a six-decimal text turns into `0.000000` or `-0.000000`, signed
/// zeros, negative values and values far from zero.
#[tokio::test]
async fn float_index_keeps_edge_values() {
    let finite = [
        0.0,
        -0.0,
        3e-7,
        -3e-7,
        4.9e-7,
        -4.9e-7,
        5e-7,
        1e-7,
        1e-30,
        -2.1234567,
        2.1234567,
        123456.789012345,
        1e20,
        -1e20,
        3.4e38,
        -3.4e38,
    ];
    for ty in ["DOUBLE", "FLOAT"] {
        for layout in LAYOUTS {
            // A chunk whose last key is `+inf` or `NaN` trips the PGM model's
            // debug assertion, so the default layout keeps to finite keys: a
            // `FLOAT` key of `1e300` is `+inf`.
            let mut stored: Vec<String> = finite.iter().map(|v| format!("{v:?}")).collect();
            if ty == "DOUBLE" || !layout.is_empty() {
                stored.extend(["1e300".to_string(), "-1e300".to_string()]);
            }
            if !layout.is_empty() {
                stored.extend(["'inf'", "'-inf'", "'nan'"].map(String::from));
            }
            let rows = |offset: i64| {
                values(
                    stored
                        .iter()
                        .enumerate()
                        .map(|(i, v)| (offset + i as i64, v.clone())),
                )
            };
            let float = Value::Float;
            let mut queries: Vec<(String, Probe)> = finite
                .iter()
                .map(|v| (format!("v = {v:?}"), eq(*v)))
                .collect();
            queries.extend([
                ("v = 0".to_string(), Probe::Eq(Literal::Int(0))),
                ("v > 0".to_string(), range(Value::Int(0), OPEN_HI)),
                ("v >= 0".to_string(), range(Value::Int(0), OPEN_HI)),
                ("v < 0".to_string(), range(OPEN_LO, Value::Int(0))),
                ("v <= 0".to_string(), range(OPEN_LO, Value::Int(0))),
                (
                    "v > 0.0000001 AND v < 0.0000006".to_string(),
                    range(float(1e-7), float(6e-7)),
                ),
                (
                    "v > -0.0000006 AND v < 0".to_string(),
                    range(float(-6e-7), Value::Int(0)),
                ),
                (
                    "v > -1 AND v < 1".to_string(),
                    range(Value::Int(-1), Value::Int(1)),
                ),
                ("v > 2".to_string(), range(Value::Int(2), OPEN_HI)),
                ("v < -2".to_string(), range(OPEN_LO, Value::Int(-2))),
                ("v >= 1e19".to_string(), range(float(1e19), OPEN_HI)),
                ("v < -1e37".to_string(), range(OPEN_LO, float(-1e37))),
                ("v > 1e299".to_string(), range(float(1e299), OPEN_HI)),
                ("v < -1e299".to_string(), range(OPEN_LO, float(-1e299))),
            ]);
            check_every_stage(ty, layout, &rows(0), &rows(100), &queries).await;
        }
    }
}

/// A functional index returning a `DOUBLE` keys the function's value through
/// the same key function: `round(-0.3)` is `-0.0`, which `round(c) = 0` keeps.
#[tokio::test]
async fn functional_float_index_answers_like_the_scan() {
    let cells = [
        "-0.3", "0.3", "-0.0", "0.0", "-0.7", "0.7", "1.5", "-1.5", "2.4", "2.6", "2.0", "1e-7",
    ];
    let rows = |offset: i64| {
        values(
            cells
                .iter()
                .enumerate()
                .map(|(i, c)| (offset + i as i64, c.to_string())),
        )
    };
    let int = Value::Int;
    let queries = vec![
        ("round(c) = 0".to_string(), range(int(0), int(0))),
        ("round(c) > 0".to_string(), range(int(0), OPEN_HI)),
        ("round(c) < 0".to_string(), range(OPEN_LO, int(0))),
        (
            "round(c) > 1 AND round(c) < 3".to_string(),
            range(int(1), int(3)),
        ),
        ("round(c) = 2".to_string(), range(int(2), int(2))),
        (
            "round(c) >= -1 AND round(c) <= 1".to_string(),
            range(int(-1), int(1)),
        ),
    ];
    for layout in LAYOUTS {
        let dir = tempdir().unwrap();
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        for table in ["t", "u"] {
            e.execute(&format!("CREATE TABLE {table} (id INT, c DOUBLE);"))
                .await
                .unwrap();
            e.execute(&format!("INSERT INTO {table} VALUES {};", rows(0)))
                .await
                .unwrap();
        }
        e.flush().await.unwrap();
        e.execute(&format!("CREATE INDEX i ON t (round(c)){layout};"))
            .await
            .unwrap();
        let column = {
            let tables = e.tables.lock().unwrap();
            let functional = &tables[&e.table_key("t")].secondary.functional;
            functional.keys().next().unwrap().clone()
        };
        let what = |stage: &str| format!("round(c){layout}, {stage}");
        check(&e, &what("built"), &column, &queries).await;
        for table in ["t", "u"] {
            e.execute(&format!("INSERT INTO {table} VALUES {};", rows(100)))
                .await
                .unwrap();
        }
        check(&e, &what("inserted"), &column, &queries).await;
        e.dump_index_transaction("t", "i").await.unwrap();
        check(&e, &what("dumped"), &column, &queries).await;
        optimize_merging(&e, &what("optimized")).await;
        check(&e, &what("optimized"), &column, &queries).await;
    }
}

/// Chunks an earlier build wrote from the memory tail hold keys rounded to six
/// decimals. A lookup still finds their rows.
///
/// The rounded chunk is made the way that build made it: the tail is keyed
/// from each value's `to_slt_string` through `text_to_key`, then dumped.
#[tokio::test]
async fn float_index_reads_chunks_rounded_by_earlier_builds() {
    let cell = |i: i64| match i % 6 {
        4 => "0.0000003".to_string(),
        5 => "-0.0000003".to_string(),
        r => format!("{r}.1234567"),
    };
    let rows = |ids: std::ops::Range<i64>| values(ids.map(|i| (i, cell(i))));
    let queries = || {
        vec![
            ("v = 2.1234567".to_string(), eq(2.1234567)),
            (
                "v > 2.1234566 AND v < 2.1234568".to_string(),
                range(Value::Float(2.1234566), Value::Float(2.1234568)),
            ),
            (
                "v > 2 AND v < 3".to_string(),
                range(Value::Int(2), Value::Int(3)),
            ),
            (
                "v >= 2.1234567".to_string(),
                range(Value::Float(2.1234567), OPEN_HI),
            ),
            (
                "v <= 2.1234567".to_string(),
                range(OPEN_LO, Value::Float(2.1234567)),
            ),
            ("v = 0.0000003".to_string(), eq(3e-7)),
            ("v = -0.0000003".to_string(), eq(-3e-7)),
            (
                "v > 0 AND v < 1".to_string(),
                range(Value::Int(0), Value::Int(1)),
            ),
            ("v < 0".to_string(), range(OPEN_LO, Value::Int(0))),
        ]
    };
    for ty in ["DOUBLE", "FLOAT"] {
        for layout in LAYOUTS {
            let dir = tempdir().unwrap();
            let mut e = Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap();
            for table in ["t", "u"] {
                e.execute(&format!("CREATE TABLE {table} (id INT, v {ty});"))
                    .await
                    .unwrap();
            }
            e.execute(&format!("CREATE INDEX i ON t (v){layout};"))
                .await
                .unwrap();
            for table in ["t", "u"] {
                e.execute(&format!("INSERT INTO {table} VALUES {};", rows(0..60)))
                    .await
                    .unwrap();
            }
            // Re-key the tail the old way, then dump it.
            {
                let id = e
                    .storage
                    .catalog
                    .indexes_of_table(&e.qualified_table("t"))
                    .unwrap()
                    .into_iter()
                    .find(|index| index.name == "i")
                    .unwrap()
                    .id;
                let rounded = SecondaryIndex::new();
                let rows = e.fetch_rows_with_ids("t").await.unwrap();
                let mut tables = e.tables.lock().unwrap();
                let secondary = &mut tables.get_mut(&e.table_key("t")).unwrap().secondary;
                let declared = secondary.declared_types[&id].clone();
                for (seq, row) in rows {
                    let key = text_to_key(&declared, &row[1].to_slt_string()).unwrap();
                    rounded.insert(&key.ordered_bytes(), seq as u64);
                }
                secondary.indexes.insert(id, Arc::new(rounded));
            }
            e.dump_index_transaction("t", "i").await.unwrap();
            let chunks = chunk_files(&e);
            assert!(
                chunks
                    .iter()
                    .any(|chunk| holds(chunk, &chunk_key_bytes(ty, 2.123457))
                        && !holds(chunk, &chunk_key_bytes(ty, 2.1234567))),
                "{ty}{layout}: the fixture did not write a rounded chunk"
            );
            let what = |stage: &str| format!("{ty}{layout} over a rounded chunk, {stage}");
            check(&e, &what("dumped"), "v", &queries()).await;
            for table in ["t", "u"] {
                e.execute(&format!("INSERT INTO {table} VALUES {};", rows(60..72)))
                    .await
                    .unwrap();
            }
            e.dump_index_transaction("t", "i").await.unwrap();
            check(&e, &what("next to an exact chunk"), "v", &queries()).await;
            e = reopen(e, dir.path()).await;
            check(&e, &what("reopened"), "v", &queries()).await;
            optimize_merging(&e, &what("merged")).await;
            check(&e, &what("merged"), "v", &queries()).await;
            e = reopen(e, dir.path()).await;
            check(&e, &what("merged and reopened"), "v", &queries()).await;
        }
    }
}

/// A search's candidate mask takes an index answer without checking a row, so
/// a float lookup - widened to keys within a unit of the sixth decimal - must
/// not be handed to it as the answer: `2.1234571` is not `2.1234567`.
#[tokio::test]
async fn float_index_is_not_a_search_mask_on_its_own() {
    let cells = [
        "2.1234567",
        "2.1234571",
        "2.1234575",
        "2.1234559",
        "2.1234567",
        "0.5",
    ];
    let rows = |offset: i64| {
        values(
            cells
                .iter()
                .enumerate()
                .map(|(i, c)| (offset + i as i64, c.to_string())),
        )
    };
    let cmp = |op: parser::CmpOp, value: f64| {
        Expr::Cmp(
            Box::new(Expr::Column(1)),
            op,
            Box::new(Expr::Literal(Value::Float(value))),
        )
    };
    let filters = [
        cmp(parser::CmpOp::Eq, 2.1234567),
        Expr::And(
            Box::new(cmp(parser::CmpOp::Ge, 2.1234567)),
            Box::new(cmp(parser::CmpOp::Le, 2.1234571)),
        ),
    ];
    for ty in ["DOUBLE", "FLOAT"] {
        for layout in LAYOUTS {
            let dir = tempdir().unwrap();
            let e = Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap();
            for table in ["t", "u"] {
                e.execute(&format!("CREATE TABLE {table} (id INT, v {ty});"))
                    .await
                    .unwrap();
            }
            e.execute(&format!("CREATE INDEX i ON t (v){layout};"))
                .await
                .unwrap();
            for table in ["t", "u"] {
                e.execute(&format!("INSERT INTO {table} VALUES {};", rows(0)))
                    .await
                    .unwrap();
            }
            for stage in ["tail", "dumped"] {
                if stage == "dumped" {
                    e.dump_index_transaction("t", "i").await.unwrap();
                }
                for filter in &filters {
                    let mut admitted = Vec::new();
                    for table in ["t", "u"] {
                        let id_of = id_by_row(&e, table).await;
                        let mask = e
                            .columnar_mask_rows(table, &[filter])
                            .await
                            .unwrap()
                            .expect("a mask");
                        let mut got: Vec<i64> = mask.iter().map(|row| id_of[&row]).collect();
                        got.sort_unstable();
                        admitted.push(got);
                    }
                    assert_eq!(
                        admitted[0], admitted[1],
                        "{ty}{layout}, {stage}: the mask for {filter:?}, indexed vs. not"
                    );
                }
            }
        }
    }
}
