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

//! Negative 64-bit keys in a secondary index.
//!
//! The memory tail and the bitmap build order keys by `Key::ordered_bytes`.
//! An `i64` key once took the float mapping, which flips every bit of a
//! negative value and so reverses the order of negative keys: a range between
//! two negative values was empty (or panicked inside the tail's map), and a
//! range reaching below zero lost the negative rows. Every query here runs on
//! `t`, which carries the index, and on `u`, an unindexed copy holding the same
//! rows.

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

async fn check(e: &Engine, what: &str, predicates: &[&str]) {
    for predicate in predicates {
        let want = ids(e, &format!("SELECT id FROM u WHERE {predicate};")).await;
        let got = ids(e, &format!("SELECT id FROM t WHERE {predicate};")).await;
        assert_eq!(got, want, "{what}: `{predicate}`, indexed vs. not");
    }
}

/// Rows written after `CREATE INDEX` sit in the memory tail until a dump; the
/// same queries then run against the dumped chunk and after a reopen.
async fn check_tail_dump_reopen(ty: &str, values: &[&str], predicates: &[&str]) {
    for layout in LAYOUTS {
        let what = |stage: &str| format!("{ty}{layout}, {stage}");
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
        let rows: Vec<String> = values
            .iter()
            .enumerate()
            .map(|(id, v)| format!("({id}, {v})"))
            .collect();
        for table in ["t", "u"] {
            e.execute(&format!("INSERT INTO {table} VALUES {};", rows.join(", ")))
                .await
                .unwrap();
        }
        check(&e, &what("in the tail"), predicates).await;
        e.dump_index_transaction("t", "i").await.unwrap();
        check(&e, &what("dumped"), predicates).await;
        e.flush().await.unwrap();
        drop(e);
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        check(&e, &what("reopened"), predicates).await;
    }
}

#[tokio::test]
async fn a_bigint_index_orders_negative_keys() {
    check_tail_dump_reopen(
        "BIGINT",
        &[
            "-5",
            "-2",
            "-1",
            "0",
            "3",
            "-9223372036854775807",
            "9223372036854775807",
        ],
        &[
            "v > -3 AND v < 0",
            "v >= -5 AND v <= -2",
            "v < 3",
            "v <= -1",
            "v >= -2",
            "v = -2",
            "v < -9223372036854775806",
        ],
    )
    .await;
}

#[tokio::test]
async fn a_timestamp_index_orders_dates_before_1970() {
    for ty in ["DATETIME", "TIMESTAMP"] {
        check_tail_dump_reopen(
            ty,
            &[
                "'1950-06-01 00:00:00'",
                "'1960-01-01 12:00:00'",
                "'1969-12-31 23:59:59'",
                "'1970-01-01 00:00:00'",
                "'2001-01-01 00:00:00'",
            ],
            &[
                "v > '1955-01-01 00:00:00' AND v < '1969-12-31 23:59:59'",
                "v < '1970-01-01 00:00:00'",
                "v >= '1960-01-01 12:00:00'",
                "v = '1960-01-01 12:00:00'",
            ],
        )
        .await;
    }
}
