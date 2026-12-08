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

//! A `COPY` into a table with a secondary index must keep every other
//! segment's rows visible to the index — both undumped memory-tail rows and
//! previously dumped/imported chunks — across default (PGM) and low-cardinality
//! layouts, before and after `DUMP INDEX`, `OPTIMIZE`, and restart (#3640).

use executor::{Engine, QueryResult};
use std::path::Path;

async fn scratch_dir() -> tempfile::TempDir {
    let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    tempfile::tempdir_in(scratch).unwrap()
}

async fn query_ids(engine: &Engine, sql: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = engine
        .execute(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .into_iter()
        .find_map(|r| match r {
            QueryResult::Rows { .. } => Some(
                r.rows_text()
                    .into_iter()
                    .map(|row| row[0].parse::<i64>().unwrap())
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .unwrap_or_default();
    ids.sort_unstable();
    ids
}

fn write_int_csv(dir: &Path, name: &str, start: i64, count: i64) -> String {
    let path = dir.join(name);
    let body: String = (start..start + count)
        .map(|id| format!("{id},{}\n", id % 5))
        .collect();
    std::fs::write(&path, body).unwrap();
    path.display().to_string()
}

fn int_insert_sql(table: &str, start: i64, count: i64) -> String {
    let values: Vec<String> = (start..start + count)
        .map(|id| format!("({id}, {})", id % 5))
        .collect();
    format!("INSERT INTO {table} VALUES {};", values.join(", "))
}

async fn assert_matches_plain(engine: &Engine, label: &str, predicates: &[&str]) {
    for pred in predicates {
        let got = query_ids(engine, &format!("SELECT id FROM idx_t WHERE {pred};")).await;
        let want = query_ids(engine, &format!("SELECT id FROM plain_t WHERE {pred};")).await;
        assert_eq!(
            got,
            want,
            "{label} ({pred}): indexed returned {} rows, plain returned {} rows",
            got.len(),
            want.len()
        );
    }
}

#[derive(Clone, Copy)]
enum Sequence {
    InsertThenCopy,
    InsertDumpThenCopy,
    CopyThenCopy,
    CopyThenInsert,
    CopyInsertThenCopy,
}

impl Sequence {
    fn name(self) -> &'static str {
        match self {
            Self::InsertThenCopy => "INSERT 10, COPY 50",
            Self::InsertDumpThenCopy => "INSERT 10, dump, COPY 50",
            Self::CopyThenCopy => "COPY 50, COPY 50",
            Self::CopyThenInsert => "COPY 50, INSERT 10",
            Self::CopyInsertThenCopy => "COPY 50, INSERT 10, COPY 50",
        }
    }
}

async fn copy_both(e: &Engine, path: &str) {
    e.execute(&format!(
        "COPY idx_t FROM '{path}' WITH (DELIMITER ',', FORMAT CSV);"
    ))
    .await
    .unwrap();
    e.execute(&format!(
        "COPY plain_t FROM '{path}' WITH (DELIMITER ',', FORMAT CSV);"
    ))
    .await
    .unwrap();
}

async fn insert_both(e: &Engine, start: i64, count: i64) {
    e.execute(&int_insert_sql("idx_t", start, count))
        .await
        .unwrap();
    e.execute(&int_insert_sql("plain_t", start, count))
        .await
        .unwrap();
}

#[tokio::test]
async fn copy_preserves_other_segments_across_sequences_and_layouts() {
    for low_card in [false, true] {
        let layout = if low_card { "low" } else { "default" };
        for seq in [
            Sequence::InsertThenCopy,
            Sequence::InsertDumpThenCopy,
            Sequence::CopyThenCopy,
            Sequence::CopyThenInsert,
            Sequence::CopyInsertThenCopy,
        ] {
            let dir = scratch_dir().await;
            let csvs = scratch_dir().await;
            let csv1 = write_int_csv(csvs.path(), "batch1.csv", 10, 50);
            let csv2 = write_int_csv(csvs.path(), "batch2.csv", 60, 50);
            let e = Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap();
            e.execute("CREATE TABLE idx_t (id INT, v INT);")
                .await
                .unwrap();
            e.execute("CREATE TABLE plain_t (id INT, v INT);")
                .await
                .unwrap();
            let create_idx = if low_card {
                "CREATE INDEX a ON idx_t (v) WITH (cardinality = 'low');"
            } else {
                "CREATE INDEX a ON idx_t (v);"
            };
            e.execute(create_idx).await.unwrap();

            match seq {
                Sequence::InsertThenCopy => {
                    insert_both(&e, 0, 10).await;
                    copy_both(&e, &csv1).await;
                }
                Sequence::InsertDumpThenCopy => {
                    insert_both(&e, 0, 10).await;
                    e.dump_index("idx_t", "a").await.unwrap();
                    copy_both(&e, &csv1).await;
                }
                Sequence::CopyThenCopy => {
                    copy_both(&e, &csv1).await;
                    copy_both(&e, &csv2).await;
                }
                Sequence::CopyThenInsert => {
                    copy_both(&e, &csv1).await;
                    insert_both(&e, 0, 10).await;
                }
                Sequence::CopyInsertThenCopy => {
                    copy_both(&e, &csv1).await;
                    insert_both(&e, 0, 10).await;
                    copy_both(&e, &csv2).await;
                }
            }

            let preds = ["v = 2", "v >= 3"];
            let case = format!("{} [{layout}]", seq.name());
            assert_matches_plain(&e, &format!("{case} right after"), &preds).await;

            e.dump_index("idx_t", "a").await.unwrap();
            assert_matches_plain(&e, &format!("{case} after dump"), &preds).await;

            e.optimize_indexes_async().await.unwrap();
            assert_matches_plain(&e, &format!("{case} after optimize"), &preds).await;

            e.flush().await.unwrap();
            drop(e);
            let reopened = Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap();
            assert_matches_plain(&reopened, &format!("{case} after restart"), &preds).await;
        }
    }
}

#[tokio::test]
async fn copy_preserves_other_segments_across_column_types() {
    struct TypeCase {
        name: &'static str,
        col_type: &'static str,
        insert_vals: &'static str,
        csv_body: &'static str,
        predicates: &'static [&'static str],
    }

    let cases = [
        TypeCase {
            name: "BIGINT",
            col_type: "BIGINT",
            insert_vals: "(0, 100), (1, 200), (2, 300), (3, 200)",
            csv_body: "10,100\n11,200\n12,300\n13,400\n",
            predicates: &["v = 200", "v >= 300"],
        },
        TypeCase {
            name: "DOUBLE",
            col_type: "DOUBLE",
            insert_vals: "(0, 1.5), (1, 2.5), (2, 3.5), (3, 2.5)",
            csv_body: "10,1.5\n11,2.5\n12,3.5\n13,4.5\n",
            predicates: &["v = 2.5", "v >= 3.5"],
        },
        TypeCase {
            name: "VARCHAR",
            col_type: "VARCHAR",
            insert_vals: "(0, 'alpha'), (1, 'beta'), (2, 'gamma'), (3, 'beta')",
            csv_body: "10,alpha\n11,beta\n12,gamma\n13,delta\n",
            predicates: &["v = 'beta'"],
        },
        TypeCase {
            name: "DATE",
            col_type: "DATE",
            insert_vals:
                "(0, '2026-01-01'), (1, '2026-01-02'), (2, '2026-01-03'), (3, '2026-01-02')",
            csv_body: "10,2026-01-01\n11,2026-01-02\n12,2026-01-03\n13,2026-01-04\n",
            predicates: &["v = '2026-01-02'", "v >= '2026-01-03'"],
        },
        TypeCase {
            name: "BOOL",
            col_type: "BOOLEAN",
            insert_vals: "(0, true), (1, false), (2, true), (3, false)",
            csv_body: "10,true\n11,false\n12,true\n13,false\n",
            predicates: &["v = true", "v = false"],
        },
    ];

    for low_card in [false, true] {
        let layout = if low_card { "low" } else { "default" };
        for tc in &cases {
            let dir = scratch_dir().await;
            let csvs = scratch_dir().await;
            let csv_path = csvs.path().join(format!("{}.csv", tc.name));
            std::fs::write(&csv_path, tc.csv_body).unwrap();
            let e = Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap();
            e.execute(&format!("CREATE TABLE idx_t (id INT, v {});", tc.col_type))
                .await
                .unwrap();
            e.execute(&format!(
                "CREATE TABLE plain_t (id INT, v {});",
                tc.col_type
            ))
            .await
            .unwrap();
            let create_idx = if low_card {
                "CREATE INDEX a ON idx_t (v) WITH (cardinality = 'low');"
            } else {
                "CREATE INDEX a ON idx_t (v);"
            };
            e.execute(create_idx).await.unwrap();

            e.execute(&format!("INSERT INTO idx_t VALUES {};", tc.insert_vals))
                .await
                .unwrap();
            e.execute(&format!("INSERT INTO plain_t VALUES {};", tc.insert_vals))
                .await
                .unwrap();
            let copy_sql = |table: &str| {
                format!(
                    "COPY {table} FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
                    csv_path.display()
                )
            };
            e.execute(&copy_sql("idx_t")).await.unwrap();
            e.execute(&copy_sql("plain_t")).await.unwrap();

            assert_matches_plain(&e, &format!("{} [{layout}]", tc.name), tc.predicates).await;
            e.flush().await.unwrap();
            drop(e);
            let reopened = Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap();
            assert_matches_plain(
                &reopened,
                &format!("{} [{layout}] after restart", tc.name),
                tc.predicates,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn all_null_copy_keeps_existing_indexed_segments() {
    for low_card in [false, true] {
        let layout = if low_card { "low" } else { "default" };
        let dir = scratch_dir().await;
        let csvs = scratch_dir().await;
        let first_csv = write_int_csv(csvs.path(), "first.csv", 10, 10);
        let null_jsonl = csvs.path().join("nulls.jsonl");
        std::fs::write(
            &null_jsonl,
            "{\"id\": 20, \"v\": null}\n{\"id\": 21, \"v\": null}\n{\"id\": 22, \"v\": null}\n",
        )
        .unwrap();

        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE idx_t (id INT, v INT);")
            .await
            .unwrap();
        e.execute("CREATE TABLE plain_t (id INT, v INT);")
            .await
            .unwrap();
        let create_idx = if low_card {
            "CREATE INDEX a ON idx_t (v) WITH (cardinality = 'low');"
        } else {
            "CREATE INDEX a ON idx_t (v);"
        };
        e.execute(create_idx).await.unwrap();

        e.execute(&int_insert_sql("idx_t", 0, 10)).await.unwrap();
        e.execute(&int_insert_sql("plain_t", 0, 10)).await.unwrap();
        e.execute(&format!(
            "COPY idx_t FROM '{first_csv}' WITH (DELIMITER ',', FORMAT CSV);"
        ))
        .await
        .unwrap();
        e.execute(&format!(
            "COPY plain_t FROM '{first_csv}' WITH (DELIMITER ',', FORMAT CSV);"
        ))
        .await
        .unwrap();
        e.execute(&format!(
            "COPY idx_t FROM '{}' WITH (FORMAT JSONL);",
            null_jsonl.display()
        ))
        .await
        .unwrap();
        e.execute(&format!(
            "COPY plain_t FROM '{}' WITH (FORMAT JSONL);",
            null_jsonl.display()
        ))
        .await
        .unwrap();

        assert_matches_plain(
            &e,
            &format!("all-NULL COPY [{layout}]"),
            &["v = 2", "v >= 3"],
        )
        .await;
    }
}

#[tokio::test]
async fn low_card_copy_preserves_live_readers_when_existing_chunk_fails_to_reopen() {
    let dir = scratch_dir().await;
    let csvs = scratch_dir().await;
    let csv1 = write_int_csv(csvs.path(), "batch1.csv", 0, 10);
    let csv2 = write_int_csv(csvs.path(), "batch2.csv", 10, 10);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE idx_t (id INT, v INT);")
        .await
        .unwrap();
    e.execute("CREATE INDEX a ON idx_t (v) WITH (cardinality = 'low');")
        .await
        .unwrap();

    e.execute(&format!(
        "COPY idx_t FROM '{csv1}' WITH (DELIMITER ',', FORMAT CSV);"
    ))
    .await
    .unwrap();
    let files = e.index_files("idx_t", "a");
    assert_eq!(files.len(), 1, "first COPY should write one low-card chunk");
    let chunk_path = &files[0];
    let hidden_path = chunk_path.with_extension("idx.hidden");
    std::fs::rename(chunk_path, &hidden_path).unwrap();

    assert_eq!(
        query_ids(&e, "SELECT id FROM idx_t WHERE v = 2;").await,
        vec![2, 7]
    );

    e.execute(&format!(
        "COPY idx_t FROM '{csv2}' WITH (DELIMITER ',', FORMAT CSV);"
    ))
    .await
    .unwrap();
    std::fs::rename(&hidden_path, chunk_path).unwrap();

    assert_eq!(
        query_ids(&e, "SELECT id FROM idx_t WHERE v = 2;").await,
        vec![2, 7, 12, 17]
    );

    e.flush().await.unwrap();
    drop(e);
    let reopened = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        query_ids(&reopened, "SELECT id FROM idx_t WHERE v = 2;").await,
        vec![2, 7, 12, 17]
    );
}

#[tokio::test]
async fn low_card_copy_after_restart_keeps_chunk_count_on_dump() {
    let dir = scratch_dir().await;
    let csvs = scratch_dir().await;
    let csv1 = write_int_csv(csvs.path(), "batch1.csv", 0, 50);
    let csv2 = write_int_csv(csvs.path(), "batch2.csv", 50, 50);

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE idx_t (id INT, v INT);")
        .await
        .unwrap();
    e.execute("CREATE TABLE plain_t (id INT, v INT);")
        .await
        .unwrap();
    e.execute("CREATE INDEX a ON idx_t (v) WITH (cardinality = 'low');")
        .await
        .unwrap();
    copy_both(&e, &csv1).await;
    assert_eq!(e.index_files("idx_t", "a").len(), 1);
    e.flush().await.unwrap();
    drop(e);

    let reopened = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert!(
        reopened
            .secondary_index_state("idx_t", "v")
            .unwrap()
            .tail
            .is_none(),
        "reopen should map the low-card chunk instead of re-indexing into the tail"
    );
    let preds = ["v = 2", "v >= 3"];
    assert_matches_plain(&reopened, "low-card after restart", &preds).await;

    copy_both(&reopened, &csv2).await;
    assert_matches_plain(&reopened, "low-card after second COPY", &preds).await;

    reopened.dump_index("idx_t", "a").await.unwrap();
    assert_eq!(
        reopened.index_files("idx_t", "a").len(),
        2,
        "DUMP INDEX after restart + COPY should keep two chunks, not duplicate segment 0"
    );
    assert!(reopened
        .secondary_index_state("idx_t", "v")
        .unwrap()
        .tail
        .is_none());
    assert_matches_plain(&reopened, "low-card after dump", &preds).await;

    reopened.flush().await.unwrap();
    drop(reopened);
    let final_open = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_matches_plain(&final_open, "low-card after second restart", &preds).await;
}

#[tokio::test]
async fn multiple_indexes_with_mixed_cardinalities_survive_copy_and_restart() {
    for low_first in [false, true] {
        let dir = scratch_dir().await;
        let csvs = scratch_dir().await;
        let write_signed_csv = |name: &str, start: i64| {
            let path = csvs.path().join(name);
            let body: String = (start..start + 20)
                .map(|id| format!("{id},{}\n", (id % 5) - 2))
                .collect();
            std::fs::write(&path, body).unwrap();
            path.display().to_string()
        };
        let csv1 = write_signed_csv("batch1.csv", 0);
        let csv2 = write_signed_csv("batch2.csv", 20);

        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE idx_t (id INT, v INT);")
            .await
            .unwrap();
        e.execute("CREATE TABLE plain_t (id INT, v INT);")
            .await
            .unwrap();
        if low_first {
            e.execute("CREATE INDEX idx_first ON idx_t (v) WITH (cardinality = 'low');")
                .await
                .unwrap();
            e.execute("CREATE INDEX idx_second ON idx_t (v);")
                .await
                .unwrap();
        } else {
            e.execute("CREATE INDEX idx_first ON idx_t (v);")
                .await
                .unwrap();
            e.execute("CREATE INDEX idx_second ON idx_t (v) WITH (cardinality = 'low');")
                .await
                .unwrap();
        }

        copy_both(&e, &csv1).await;
        e.flush().await.unwrap();
        drop(e);

        let reopened = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        let preds = ["v = -1", "v >= 1"];
        let order = if low_first { "low-first" } else { "high-first" };
        assert_matches_plain(&reopened, &format!("{order} after restart"), &preds).await;

        copy_both(&reopened, &csv2).await;
        reopened.dump_index("idx_t", "idx_first").await.unwrap();
        reopened.dump_index("idx_t", "idx_second").await.unwrap();
        assert_eq!(reopened.index_files("idx_t", "idx_first").len(), 2);
        assert_eq!(reopened.index_files("idx_t", "idx_second").len(), 2);
        assert_matches_plain(&reopened, &format!("{order} after second COPY"), &preds).await;

        reopened.flush().await.unwrap();
        drop(reopened);
        let final_open = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        assert_matches_plain(
            &final_open,
            &format!("{order} after second restart"),
            &preds,
        )
        .await;
    }
}
