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

fn sql_quote(s: &str) -> String {
    s.replace('\'', "''")
}

fn sql_path(path: &Path) -> String {
    sql_quote(&path.display().to_string())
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
    let quoted = sql_quote(path);
    e.execute(&format!(
        "COPY idx_t FROM '{quoted}' WITH (DELIMITER ',', FORMAT CSV);"
    ))
    .await
    .unwrap();
    e.execute(&format!(
        "COPY plain_t FROM '{quoted}' WITH (DELIMITER ',', FORMAT CSV);"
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
                    sql_path(&csv_path)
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
            "COPY idx_t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
            sql_quote(&first_csv)
        ))
        .await
        .unwrap();
        e.execute(&format!(
            "COPY plain_t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
            sql_quote(&first_csv)
        ))
        .await
        .unwrap();
        e.execute(&format!(
            "COPY idx_t FROM '{}' WITH (FORMAT JSONL);",
            sql_path(&null_jsonl)
        ))
        .await
        .unwrap();
        e.execute(&format!(
            "COPY plain_t FROM '{}' WITH (FORMAT JSONL);",
            sql_path(&null_jsonl)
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
        "COPY idx_t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
        sql_quote(&csv1)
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
        "COPY idx_t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
        sql_quote(&csv2)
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

#[tokio::test]
async fn copy_keeps_imported_segment_tail_when_chunk_write_fails() {
    for low_card in [true, false] {
        let layout = if low_card { "low" } else { "default" };
        let dir = scratch_dir().await;
        let csvs = scratch_dir().await;
        let csv1 = write_int_csv(csvs.path(), "batch1.csv", 0, 10);
        let csv2 = write_int_csv(csvs.path(), "batch2.csv", 10, 10);

        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
        let create_idx = if low_card {
            "CREATE INDEX a ON t (v) WITH (cardinality = 'low');"
        } else {
            "CREATE INDEX a ON t (v);"
        };
        e.execute(create_idx).await.unwrap();

        e.execute(&format!(
            "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
            sql_quote(&csv1)
        ))
        .await
        .unwrap();
        assert_eq!(
            query_ids(&e, "SELECT id FROM t WHERE v = 2;").await,
            vec![2, 7],
            "[{layout}] predicate before second COPY"
        );

        let files = e.index_files("t", "a");
        assert_eq!(files.len(), 1, "[{layout}] first COPY should write 1 chunk");
        let idx_dir = files[0].parent().unwrap().parent().unwrap().to_path_buf();
        let blocked_seg = idx_dir.join("seg_1");
        std::fs::write(&blocked_seg, b"obstruction").unwrap();

        e.execute(&format!(
            "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
            sql_quote(&csv2)
        ))
        .await
        .unwrap();
        // Even while the obstruction is still in place, the retained tail must
        // keep segment 1 rows visible alongside segment 0's chunk.
        assert_eq!(
            query_ids(&e, "SELECT id FROM t WHERE v = 2;").await,
            vec![2, 7, 12, 17],
            "[{layout}] predicate while obstruction is still present"
        );
        std::fs::remove_file(&blocked_seg).unwrap();

        assert_eq!(
            query_ids(&e, "SELECT id, v FROM t;").await,
            (0..20).collect::<Vec<i64>>(),
            "[{layout}] full scan must see all 20 rows"
        );
        assert_eq!(
            query_ids(&e, "SELECT id FROM t WHERE v = 2;").await,
            vec![2, 7, 12, 17],
            "[{layout}] failed chunk write must retain imported segment rows in tail"
        );
        assert_eq!(
            query_ids(&e, "SELECT id FROM t WHERE v >= 3;").await,
            vec![3, 4, 8, 9, 13, 14, 18, 19],
            "[{layout}] range lookup must see both segment 0 chunk and segment 1 tail"
        );

        e.dump_index("t", "a").await.unwrap();
        assert_eq!(
            e.index_files("t", "a").len(),
            2,
            "[{layout}] DUMP INDEX should persist the retained segment 1 tail"
        );
        assert_eq!(
            query_ids(&e, "SELECT id FROM t WHERE v = 2;").await,
            vec![2, 7, 12, 17],
            "[{layout}] predicate after DUMP INDEX"
        );

        e.flush().await.unwrap();
        drop(e);
        let reopened = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 2;").await,
            vec![2, 7, 12, 17],
            "[{layout}] predicate after restart"
        );
    }
}

#[tokio::test]
async fn copy_preserves_existing_readers_and_new_tail_when_both_fail() {
    for low_card in [true, false] {
        let layout = if low_card { "low" } else { "default" };
        let dir = scratch_dir().await;
        let csvs = scratch_dir().await;
        let csv1 = write_int_csv(csvs.path(), "batch1.csv", 0, 10);
        let csv2 = write_int_csv(csvs.path(), "batch2.csv", 10, 10);

        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
        let create_idx = if low_card {
            "CREATE INDEX a ON t (v) WITH (cardinality = 'low');"
        } else {
            "CREATE INDEX a ON t (v);"
        };
        e.execute(create_idx).await.unwrap();

        e.execute(&format!(
            "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
            sql_quote(&csv1)
        ))
        .await
        .unwrap();
        let files = e.index_files("t", "a");
        assert_eq!(files.len(), 1);
        let chunk_path = files[0].clone();
        let hidden_path = chunk_path.with_extension("idx.hidden");
        let idx_dir = chunk_path.parent().unwrap().parent().unwrap().to_path_buf();
        let blocked_seg = idx_dir.join("seg_1");

        std::fs::rename(&chunk_path, &hidden_path).unwrap();
        std::fs::write(&blocked_seg, b"obstruction").unwrap();

        e.execute(&format!(
            "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
            sql_quote(&csv2)
        ))
        .await
        .unwrap();

        assert_eq!(
            query_ids(&e, "SELECT id FROM t WHERE v = 2;").await,
            vec![2, 7, 12, 17],
            "[{layout}] live query must keep both existing seg_0 reader and seg_1 tail"
        );

        std::fs::remove_file(&blocked_seg).unwrap();
        std::fs::rename(&hidden_path, &chunk_path).unwrap();
        e.dump_index("t", "a").await.unwrap();
        assert_eq!(e.index_files("t", "a").len(), 2);

        e.flush().await.unwrap();
        drop(e);
        let reopened = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 2;").await,
            vec![2, 7, 12, 17],
            "[{layout}] predicate after restore, dump and restart"
        );
    }
}

#[tokio::test]
async fn reopen_legacy_mixed_cardinality_chunks_written_by_previous_engine() {
    for low_first in [true, false] {
        let order = if low_first { "low-first" } else { "high-first" };
        let dir = scratch_dir().await;
        let csvs = scratch_dir().await;
        let csv1 = csvs.path().join("batch1.csv");
        std::fs::write(&csv1, "0,0\n1,1\n2,2\n3,1\n").unwrap();
        let csv2 = csvs.path().join("batch2.csv");
        std::fs::write(&csv2, "10,0\n11,1\n12,2\n13,1\n").unwrap();

        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
        if low_first {
            e.execute("CREATE INDEX a ON t (v) WITH (cardinality = 'low');")
                .await
                .unwrap();
            e.execute("CREATE INDEX b ON t (v);").await.unwrap();
        } else {
            e.execute("CREATE INDEX a ON t (v);").await.unwrap();
            e.execute("CREATE INDEX b ON t (v) WITH (cardinality = 'low');")
                .await
                .unwrap();
        }
        e.execute(&format!(
            "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
            sql_path(&csv1)
        ))
        .await
        .unwrap();
        e.flush().await.unwrap();

        // Simulate the previous engine (`0822f0493`), which picked the first
        // index's cardinality for every index on the column: overwrite `b`'s
        // persisted chunk with `a`'s chunk bytes so both share `a`'s format.
        let a_files = e.index_files("t", "a");
        let b_files = e.index_files("t", "b");
        assert_eq!(a_files.len(), 1);
        assert_eq!(b_files.len(), 1);
        let a_bytes = std::fs::read(&a_files[0]).unwrap();
        let b_path = b_files[0].clone();
        drop(e);
        // Replace via temp + rename so the new file gets a fresh inode.
        let tmp_path = b_path.with_extension("idx.tmp");
        std::fs::write(&tmp_path, &a_bytes).unwrap();
        std::fs::rename(&tmp_path, &b_path).unwrap();

        let reopened = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        assert_eq!(
            reopened.index_files("t", "b").len(),
            1,
            "[{order}] b should start with one persisted chunk"
        );
        reopened.dump_index("t", "b").await.unwrap();
        assert_eq!(
            reopened.index_files("t", "b").len(),
            1,
            "[{order}] dumping b with no new writes must not duplicate its legacy chunk"
        );

        // Drop `a` so predicates execute directly through `b`.
        reopened.execute("DROP INDEX a ON t;").await.unwrap();
        assert_eq!(
            reopened.sorted_secondary_chunks("t", "v"),
            vec![(0, 4)],
            "[{order}] secondary_index_state must report the reopened legacy chunk"
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 1;").await,
            vec![1, 3],
            "[{order}] equality lookup through upgraded index b"
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v >= 1;").await,
            vec![1, 2, 3],
            "[{order}] range lookup through upgraded index b"
        );

        // A new COPY writes segment 1 in `b`'s declared format while keeping
        // segment 0's legacy chunk readable.
        reopened
            .execute(&format!(
                "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
                sql_path(&csv2)
            ))
            .await
            .unwrap();
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 1;").await,
            vec![1, 3, 11, 13],
            "[{order}] equality lookup across legacy seg_0 and new seg_1"
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v >= 1;").await,
            vec![1, 2, 3, 11, 12, 13],
            "[{order}] range lookup across legacy seg_0 and new seg_1"
        );

        // Append into segment 0 (or next unsealed segment), dump, and optimize
        // so mixed legacy + new chunks merge cleanly into `b`'s declared format.
        reopened
            .execute("INSERT INTO t VALUES (20, 1), (21, 2);")
            .await
            .unwrap();
        reopened.dump_index("t", "b").await.unwrap();
        reopened.optimize_indexes_async().await.unwrap();
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 1;").await,
            vec![1, 3, 11, 13, 20],
            "[{order}] equality lookup after dump + optimize"
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v >= 1;").await,
            vec![1, 2, 3, 11, 12, 13, 20, 21],
            "[{order}] range lookup after dump + optimize"
        );

        let chunk_count = reopened.index_files("t", "b").len();
        reopened.flush().await.unwrap();
        drop(reopened);

        let final_open = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        final_open.dump_index("t", "b").await.unwrap();
        assert_eq!(
            final_open.index_files("t", "b").len(),
            chunk_count,
            "[{order}] chunk count must remain stable across final restart + dump"
        );
        assert_eq!(
            query_ids(&final_open, "SELECT id FROM t WHERE v = 1;").await,
            vec![1, 3, 11, 13, 20],
            "[{order}] final equality lookup after restart"
        );
        assert_eq!(
            query_ids(&final_open, "SELECT id FROM t WHERE v >= 1;").await,
            vec![1, 2, 3, 11, 12, 13, 20, 21],
            "[{order}] final range lookup after restart"
        );
    }
}

#[tokio::test]
async fn optimize_merges_legacy_and_declared_chunks_in_same_segment() {
    for low_first in [true, false] {
        let order = if low_first { "low-first" } else { "high-first" };
        let dir = scratch_dir().await;

        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
        if low_first {
            e.execute("CREATE INDEX a ON t (v) WITH (cardinality = 'low');")
                .await
                .unwrap();
            e.execute("CREATE INDEX b ON t (v);").await.unwrap();
        } else {
            e.execute("CREATE INDEX a ON t (v);").await.unwrap();
            e.execute("CREATE INDEX b ON t (v) WITH (cardinality = 'low');")
                .await
                .unwrap();
        }
        e.execute("INSERT INTO t VALUES (0, 0), (1, 1), (2, 2), (3, 1);")
            .await
            .unwrap();
        e.dump_index("t", "a").await.unwrap();
        e.dump_index("t", "b").await.unwrap();
        e.flush().await.unwrap();

        let a_files = e.index_files("t", "a");
        let b_files = e.index_files("t", "b");
        assert_eq!(a_files.len(), 1);
        assert_eq!(b_files.len(), 1);
        let a_bytes = std::fs::read(&a_files[0]).unwrap();
        let b_path = b_files[0].clone();
        drop(e);
        let tmp_path = b_path.with_extension("idx.tmp");
        std::fs::write(&tmp_path, &a_bytes).unwrap();
        std::fs::rename(&tmp_path, &b_path).unwrap();

        let reopened = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        reopened.execute("DROP INDEX a ON t;").await.unwrap();
        // Append into the same unsealed segment 0, then dump so segment 0
        // holds one legacy chunk and one declared-format chunk.
        reopened
            .execute("INSERT INTO t VALUES (4, 1), (5, 2);")
            .await
            .unwrap();
        reopened.dump_index("t", "b").await.unwrap();
        assert_eq!(
            reopened.index_files("t", "b").len(),
            2,
            "[{order}] segment 0 should hold legacy chunk + new chunk before optimize"
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 1;").await,
            vec![1, 3, 4],
            "[{order}] equality lookup across mixed chunks in same segment"
        );

        reopened.optimize_indexes_async().await.unwrap();
        assert_eq!(
            reopened.index_files("t", "b").len(),
            1,
            "[{order}] optimize should fold legacy + declared chunks in segment 0 into one"
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 1;").await,
            vec![1, 3, 4],
            "[{order}] equality lookup after merging mixed chunks"
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v >= 1;").await,
            vec![1, 2, 3, 4, 5],
            "[{order}] range lookup after merging mixed chunks"
        );

        reopened.flush().await.unwrap();
        drop(reopened);
        let final_open = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        assert_eq!(
            query_ids(&final_open, "SELECT id FROM t WHERE v = 1;").await,
            vec![1, 3, 4],
            "[{order}] equality lookup after restart"
        );
        assert_eq!(
            query_ids(&final_open, "SELECT id FROM t WHERE v >= 1;").await,
            vec![1, 2, 3, 4, 5],
            "[{order}] range lookup after restart"
        );
    }
}

#[tokio::test]
async fn create_index_retains_tail_when_chunk_write_fails() {
    for low_card in [true, false] {
        let layout = if low_card { "low" } else { "default" };
        let dir = scratch_dir().await;

        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
        e.execute("INSERT INTO t VALUES (0, 2), (1, NULL), (2, 7), (3, 2), (4, 9);")
            .await
            .unwrap();
        // Discover the table directory and current index id via an unrelated
        // index on `id` so `a` on `v` deterministically receives `probe_id + 1`.
        e.execute("CREATE INDEX probe ON t (id);").await.unwrap();
        let probe_files = e.index_files("t", "probe");
        assert_eq!(probe_files.len(), 1);
        let probe_idx_dir = probe_files[0].parent().unwrap().parent().unwrap();
        let tbl_dir = probe_idx_dir.parent().unwrap().to_path_buf();
        let probe_id: u64 = probe_idx_dir
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("idx_")
            .unwrap()
            .parse()
            .unwrap();

        let next_idx_dir = tbl_dir.join(format!("idx_{}", probe_id + 1));
        std::fs::create_dir_all(&next_idx_dir).unwrap();
        let blocked_seg = next_idx_dir.join("seg_0");
        std::fs::write(&blocked_seg, b"obstruction").unwrap();

        let create_idx = if low_card {
            "CREATE INDEX a ON t (v) WITH (cardinality = 'low');"
        } else {
            "CREATE INDEX a ON t (v);"
        };
        e.execute(create_idx).await.unwrap();
        assert!(
            e.sorted_secondary_chunks("t", "v").is_empty(),
            "[{layout}] obstructed CREATE INDEX should not install any chunk reader"
        );
        assert_eq!(
            e.secondary_index_state("t", "v")
                .and_then(|s| s.tail)
                .map(|t| t.row_count),
            Some(4),
            "[{layout}] obstructed CREATE INDEX should retain all 4 keyed rows in tail"
        );
        assert_eq!(
            query_ids(&e, "SELECT id FROM t WHERE v = 2;").await,
            vec![0, 3],
            "[{layout}] CREATE INDEX must retain rows in tail when chunk write fails"
        );
        assert_eq!(
            query_ids(&e, "SELECT id FROM t WHERE v >= 7;").await,
            vec![2, 4],
            "[{layout}] range query must see failed-build rows in tail"
        );

        std::fs::remove_file(&blocked_seg).unwrap();
        assert!(
            e.index_files("t", "a").is_empty(),
            "[{layout}] obstructed CREATE INDEX should leave no chunk file on disk"
        );
        e.dump_index("t", "a").await.unwrap();
        assert_eq!(
            e.index_files("t", "a").len(),
            1,
            "[{layout}] DUMP INDEX should persist the retained tail once unobstructed"
        );
        assert_eq!(
            query_ids(&e, "SELECT id FROM t WHERE v = 2;").await,
            vec![0, 3]
        );

        e.flush().await.unwrap();
        drop(e);
        let reopened = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 2;").await,
            vec![0, 3]
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v >= 7;").await,
            vec![2, 4]
        );
    }
}

#[tokio::test]
async fn copy_does_not_mount_partial_index_after_failed_startup_load() {
    for low_card in [true, false] {
        let layout = if low_card { "low" } else { "default" };
        let dir = scratch_dir().await;
        let csvs = scratch_dir().await;
        let csv2 = write_int_csv(csvs.path(), "batch2.csv", 10, 10);

        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
        let create_idx = if low_card {
            "CREATE INDEX a ON t (v) WITH (cardinality = 'low');"
        } else {
            "CREATE INDEX a ON t (v);"
        };
        e.execute(create_idx).await.unwrap();
        // Write two chunks in segment 0 so corrupting chunk 0 leaves chunk 1
        // with a non-zero starting offset, causing `chunk_prefix` to fail and
        // `load_secondary_index` to leave the index unmounted.
        e.execute(&int_insert_sql("t", 0, 5)).await.unwrap();
        e.dump_index("t", "a").await.unwrap();
        e.execute(&int_insert_sql("t", 5, 5)).await.unwrap();
        e.dump_index("t", "a").await.unwrap();
        e.flush().await.unwrap();
        let mut files = e.index_files("t", "a");
        files.sort();
        assert_eq!(files.len(), 2);
        let chunk0 = files[0].clone();
        drop(e);

        let tmp = chunk0.with_extension("idx.corrupt");
        std::fs::write(&tmp, b"corrupt-chunk-bytes").unwrap();
        std::fs::rename(&tmp, &chunk0).unwrap();

        let reopened = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        let before_copy = reopened.secondary_index_state("t", "v").unwrap();
        assert!(
            before_copy.tail.is_none() && before_copy.chunks.is_empty(),
            "[{layout}] startup recovery should leave index unmounted when chunk_0 is corrupt"
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 2;").await,
            vec![2, 7],
            "[{layout}] corrupted startup chunk must fall back to exact scan"
        );

        // A subsequent COPY into segment 1 must not mount a partial index
        // covering only segment 1 and hiding segment 0.
        reopened
            .execute(&format!(
                "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
                sql_quote(&csv2)
            ))
            .await
            .unwrap();
        let after_copy = reopened.secondary_index_state("t", "v").unwrap();
        assert!(
            after_copy.tail.is_none() && after_copy.chunks.is_empty(),
            "[{layout}] COPY must keep broken index unmounted rather than publishing seg_1 alone"
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 2;").await,
            vec![2, 7, 12, 17],
            "[{layout}] COPY after failed startup index load must not drop segment 0"
        );
    }
}

#[tokio::test]
async fn copy_with_null_rows_retires_unindexed_bounds_before_dump() {
    for low_card in [true, false] {
        let layout = if low_card { "low" } else { "default" };
        let dir = scratch_dir().await;
        let csvs = scratch_dir().await;
        let jsonl = csvs.path().join("mixed_nulls.jsonl");
        std::fs::write(&jsonl, "{\"id\": 0, \"v\": null}\n{\"id\": 1, \"v\": 10}\n").unwrap();

        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
        let create_idx = if low_card {
            "CREATE INDEX a ON t (v) WITH (cardinality = 'low');"
        } else {
            "CREATE INDEX a ON t (v);"
        };
        e.execute(create_idx).await.unwrap();

        e.execute(&format!(
            "COPY t FROM '{}' WITH (FORMAT JSONL);",
            sql_path(&jsonl)
        ))
        .await
        .unwrap();
        // Subsequent INSERT + DUMP must not reuse segment 0's retired NULL
        // slot as a chunk base_row_id.
        e.execute("INSERT INTO t VALUES (2, 20), (3, 10);")
            .await
            .unwrap();
        e.dump_index("t", "a").await.unwrap();
        e.optimize_indexes_async().await.unwrap();
        e.flush().await.unwrap();
        drop(e);

        let reopened = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        let state = reopened
            .secondary_index_state("t", "v")
            .expect("secondary index must exist after restart");
        assert!(
            !state.chunks.is_empty() && state.tail.is_none(),
            "[{layout}] index must mount chunks cleanly after restart without overlapping chunk spans"
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 10;").await,
            vec![1, 3],
            "[{layout}] equality lookup after COPY with NULL + INSERT + DUMP + restart"
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v >= 10;").await,
            vec![1, 2, 3],
            "[{layout}] range lookup after COPY with NULL + INSERT + DUMP + restart"
        );
    }
}

#[tokio::test]
async fn reopen_legacy_lowcard_collision_chunk_and_other_types() {
    // 1. Exact 26-row / 11-key I32 LowCard chunk (408 bytes) whose key/bitmap
    //    bytes collide with a naive PGM tail length check.
    {
        let dir = scratch_dir().await;
        let csvs = scratch_dir().await;
        let rows: [(i64, i32); 26] = [
            (0, 0),
            (1, 1),
            (2, 0),
            (3, 11),
            (4, 0),
            (5, 20),
            (6, 0),
            (7, 21),
            (8, 0),
            (9, 22),
            (10, 0),
            (11, 23),
            (12, 0),
            (13, 24),
            (14, 0),
            (15, 24),
            (16, 0),
            (17, 25),
            (18, 0),
            (19, 25),
            (20, 0),
            (21, 26),
            (22, 0),
            (23, 26),
            (24, 0),
            (25, 27),
        ];
        let csv_path = csvs.path().join("collision.csv");
        let body: String = rows.iter().map(|(id, v)| format!("{id},{v}\n")).collect();
        std::fs::write(&csv_path, body).unwrap();

        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
        e.execute("CREATE INDEX a ON t (v) WITH (cardinality = 'low');")
            .await
            .unwrap();
        e.execute("CREATE INDEX b ON t (v);").await.unwrap();
        e.execute(&format!(
            "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
            sql_path(&csv_path)
        ))
        .await
        .unwrap();
        e.flush().await.unwrap();

        let a_bytes = std::fs::read(&e.index_files("t", "a")[0]).unwrap();
        assert_eq!(a_bytes.len(), 408);
        let b_path = e.index_files("t", "b")[0].clone();
        drop(e);
        let tmp = b_path.with_extension("idx.tmp");
        std::fs::write(&tmp, &a_bytes).unwrap();
        std::fs::rename(&tmp, &b_path).unwrap();

        let reopened = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        reopened.dump_index("t", "b").await.unwrap();
        assert_eq!(reopened.index_files("t", "b").len(), 1);
        reopened.execute("DROP INDEX a ON t;").await.unwrap();
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 0;").await,
            (0..13).map(|i| i * 2).collect::<Vec<i64>>()
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 1;").await,
            vec![1]
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v = 24;").await,
            vec![13, 15]
        );
        assert_eq!(
            query_ids(&reopened, "SELECT id FROM t WHERE v >= 24;").await,
            vec![13, 15, 17, 19, 21, 23, 25]
        );
    }

    // 2. Non-INT column types in both legacy cardinality orders.
    struct TypeCase {
        name: &'static str,
        col_type: &'static str,
        csv_body: &'static str,
        eq_pred: &'static str,
        want_eq: &'static [i64],
    }
    let cases = [
        TypeCase {
            name: "BIGINT",
            col_type: "BIGINT",
            csv_body: "0,100\n1,200\n2,300\n3,200\n",
            eq_pred: "v = 200",
            want_eq: &[1, 3],
        },
        TypeCase {
            name: "DOUBLE",
            col_type: "DOUBLE",
            csv_body: "0,1.5\n1,2.5\n2,3.5\n3,2.5\n",
            eq_pred: "v = 2.5",
            want_eq: &[1, 3],
        },
        TypeCase {
            name: "VARCHAR",
            col_type: "VARCHAR",
            csv_body: "0,alpha\n1,beta\n2,gamma\n3,beta\n",
            eq_pred: "v = 'beta'",
            want_eq: &[1, 3],
        },
        TypeCase {
            name: "DATE",
            col_type: "DATE",
            csv_body: "0,2026-01-01\n1,2026-01-02\n2,2026-01-03\n3,2026-01-02\n",
            eq_pred: "v = '2026-01-02'",
            want_eq: &[1, 3],
        },
    ];
    for low_first in [true, false] {
        for tc in &cases {
            let dir = scratch_dir().await;
            let csvs = scratch_dir().await;
            let csv_path = csvs.path().join(format!("{}.csv", tc.name));
            std::fs::write(&csv_path, tc.csv_body).unwrap();

            let e = Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap();
            e.execute(&format!("CREATE TABLE t (id INT, v {});", tc.col_type))
                .await
                .unwrap();
            if low_first {
                e.execute("CREATE INDEX a ON t (v) WITH (cardinality = 'low');")
                    .await
                    .unwrap();
                e.execute("CREATE INDEX b ON t (v);").await.unwrap();
            } else {
                e.execute("CREATE INDEX a ON t (v);").await.unwrap();
                e.execute("CREATE INDEX b ON t (v) WITH (cardinality = 'low');")
                    .await
                    .unwrap();
            }
            e.execute(&format!(
                "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
                sql_path(&csv_path)
            ))
            .await
            .unwrap();
            e.flush().await.unwrap();

            let a_bytes = std::fs::read(&e.index_files("t", "a")[0]).unwrap();
            let b_path = e.index_files("t", "b")[0].clone();
            drop(e);
            let tmp = b_path.with_extension("idx.tmp");
            std::fs::write(&tmp, &a_bytes).unwrap();
            std::fs::rename(&tmp, &b_path).unwrap();

            let reopened = Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap();
            reopened.dump_index("t", "b").await.unwrap();
            assert_eq!(
                reopened.index_files("t", "b").len(),
                1,
                "{} (low_first={low_first}): dump must keep 1 chunk",
                tc.name
            );
            reopened.execute("DROP INDEX a ON t;").await.unwrap();
            assert_eq!(
                query_ids(
                    &reopened,
                    &format!("SELECT id FROM t WHERE {};", tc.eq_pred)
                )
                .await,
                tc.want_eq,
                "{} (low_first={low_first}): lookup through upgraded b",
                tc.name
            );
        }
    }
}

#[tokio::test]
async fn optimize_preserves_rows_when_one_chunk_in_segment_is_unreadable() {
    // Reproduces moving chunk_1.idx aside while its reader is still mapped in
    // memory, in a segment holding legacy LowCard chunk_0.idx + new PGM
    // chunk_1.idx. OPTIMIZE must not drop chunk_1 from the catalog or unload
    // its live reader.
    let dir = scratch_dir().await;

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.execute("CREATE INDEX a ON t (v) WITH (cardinality = 'low');")
        .await
        .unwrap();
    e.execute("CREATE INDEX b ON t (v);").await.unwrap();
    e.execute("INSERT INTO t VALUES (0, 0), (1, 1), (2, 2), (3, 1);")
        .await
        .unwrap();
    e.dump_index("t", "a").await.unwrap();
    e.dump_index("t", "b").await.unwrap();
    e.flush().await.unwrap();

    let a_bytes = std::fs::read(&e.index_files("t", "a")[0]).unwrap();
    let b_path = e.index_files("t", "b")[0].clone();
    drop(e);
    let tmp = b_path.with_extension("idx.tmp");
    std::fs::write(&tmp, &a_bytes).unwrap();
    std::fs::rename(&tmp, &b_path).unwrap();

    let reopened = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    reopened.execute("DROP INDEX a ON t;").await.unwrap();
    reopened
        .execute("INSERT INTO t VALUES (4, 1), (5, 2);")
        .await
        .unwrap();
    reopened.dump_index("t", "b").await.unwrap();

    let mut b_files = reopened.index_files("t", "b");
    b_files.sort();
    assert_eq!(b_files.len(), 2);
    assert_eq!(
        query_ids(&reopened, "SELECT id FROM t WHERE v = 1;").await,
        vec![1, 3, 4],
        "lookup before moving chunk_1.idx"
    );

    // Move chunk_1.idx aside while its reader is still mapped.
    let chunk1 = b_files[1].clone();
    let aside = chunk1.with_extension("idx.aside");
    std::fs::rename(&chunk1, &aside).unwrap();

    reopened.optimize_indexes_async().await.unwrap();

    assert_eq!(
        reopened.index_files("t", "b").len(),
        2,
        "catalog must keep both chunks when chunk_1 is unreadable and uncovered"
    );
    assert_eq!(
        query_ids(&reopened, "SELECT id FROM t WHERE v = 1;").await,
        vec![1, 3, 4],
        "OPTIMIZE must not drop rows from still-mapped chunk_1 while it is unreadable"
    );

    // Restore chunk_1.idx; queries stay exact and a subsequent OPTIMIZE merges.
    std::fs::rename(&aside, &chunk1).unwrap();
    assert_eq!(
        query_ids(&reopened, "SELECT id FROM t WHERE v = 1;").await,
        vec![1, 3, 4],
        "lookup after restoring chunk_1.idx"
    );
    reopened.optimize_indexes_async().await.unwrap();
    assert_eq!(
        reopened.index_files("t", "b").len(),
        1,
        "OPTIMIZE merges cleanly once chunk_1.idx is readable again"
    );
    assert_eq!(
        query_ids(&reopened, "SELECT id FROM t WHERE v = 1;").await,
        vec![1, 3, 4],
        "lookup after clean merge"
    );
    reopened.flush().await.unwrap();
    drop(reopened);

    let final_open = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        query_ids(&final_open, "SELECT id FROM t WHERE v = 1;").await,
        vec![1, 3, 4],
        "lookup after restart"
    );
}

#[tokio::test]
async fn reopen_cpp_signed_zero_double_pgm_chunk_keeps_single_chunk() {
    use storage::secondary_segment::{write_secondary_segment_typed, Key, KeyKind};

    let dir = scratch_dir().await;
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v DOUBLE);")
        .await
        .unwrap();
    e.execute("CREATE INDEX b ON t (v);").await.unwrap();
    e.execute("INSERT INTO t VALUES (0, -1.0), (1, 0.0), (2, -0.0), (3, 1.0);")
        .await
        .unwrap();
    e.dump_index("t", "b").await.unwrap();
    e.flush().await.unwrap();

    let b_files = e.index_files("t", "b");
    assert_eq!(b_files.len(), 1);
    let chunk_path = b_files[0].clone();
    drop(e);

    // Overwrite chunk_0.idx with C++ std::multimap order (+0.0 before -0.0).
    let tmp = chunk_path.with_extension("idx.tmp");
    write_secondary_segment_typed(
        &tmp,
        KeyKind::F64,
        &[
            (Key::F64(-1.0), 0),
            (Key::F64(0.0), 1),
            (Key::F64(-0.0), 2),
            (Key::F64(1.0), 3),
        ],
    )
    .unwrap();
    std::fs::rename(&tmp, &chunk_path).unwrap();

    let reopened = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let state = reopened.secondary_index_state("t", "v").unwrap();
    assert_eq!(
        state.chunks.len(),
        1,
        "C++ signed-zero chunk must mount on reopen"
    );
    assert!(
        state.tail.is_none(),
        "C++ signed-zero chunk must not be re-queued into memory tail"
    );
    reopened.dump_index("t", "b").await.unwrap();
    assert_eq!(
        reopened.index_files("t", "b").len(),
        1,
        "DUMP INDEX with no writes must keep chunk count at 1"
    );
    assert_eq!(
        query_ids(&reopened, "SELECT id FROM t WHERE v = 0.0;").await,
        vec![1, 2],
        "equality lookup for 0.0 must return both +0.0 and -0.0 rows"
    );
}

#[tokio::test]
async fn optimize_keeps_unreadable_segment_reader_while_merging_other_segment() {
    // Segment 0 has two chunks with chunk_1 temporarily moved aside while its
    // reader is still mapped; segment 1 has two readable chunks that merge.
    // Reloading after segment 1 merges must reuse segment 0's live reader for
    // chunk_1 instead of failing the reload or dropping segment 0 rows.
    let dir = scratch_dir().await;
    let csvs = scratch_dir().await;
    let csv0 = write_int_csv(csvs.path(), "seg0.csv", 0, 4);

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE t (id INT, v INT);").await.unwrap();
    e.execute("CREATE INDEX a ON t (v);").await.unwrap();

    // Segment 0 (imported sealed chunk_0) + segment 1 (two dumped chunks).
    e.execute(&format!(
        "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
        sql_quote(&csv0)
    ))
    .await
    .unwrap();
    // Create a second chunk in segment 1 (first unsealed INSERT segment).
    e.execute("INSERT INTO t VALUES (10, 1), (11, 2);")
        .await
        .unwrap();
    e.dump_index("t", "a").await.unwrap();
    e.execute("INSERT INTO t VALUES (12, 1), (13, 2);")
        .await
        .unwrap();
    e.dump_index("t", "a").await.unwrap();

    // Create a third segment (segment 2) via COPY, then hide seg_0's chunk_0
    // while segment 1 merges its two chunks.
    let mut files = e.index_files("t", "a");
    files.sort();
    assert_eq!(files.len(), 3);
    let seg0_chunk = files
        .iter()
        .find(|p| p.to_string_lossy().contains("seg_0"))
        .unwrap()
        .clone();
    let aside = seg0_chunk.with_extension("idx.aside");
    std::fs::rename(&seg0_chunk, &aside).unwrap();

    e.optimize_indexes_async().await.unwrap();

    // Segment 1's two chunks merged into 1 (total chunks: 1 in seg_0 + 1 in seg_1 = 2),
    // and segment 0's live reader is still active!
    assert_eq!(e.index_files("t", "a").len(), 2);
    assert_eq!(
        query_ids(&e, "SELECT id FROM t WHERE v = 1;").await,
        vec![1, 10, 12],
        "segment 0 live reader must stay mounted while segment 1 merges"
    );

    std::fs::rename(&aside, &seg0_chunk).unwrap();
    e.flush().await.unwrap();
    drop(e);

    let reopened = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        query_ids(&reopened, "SELECT id FROM t WHERE v = 1;").await,
        vec![1, 10, 12]
    );
}
