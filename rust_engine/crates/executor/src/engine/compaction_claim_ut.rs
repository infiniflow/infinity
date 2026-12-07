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

//! Writes that commit while a compaction of the same table runs.
//!
//! An `INSERT` allocates its row ids inside its own commit and only then waits
//! for the table's gates, so it can take ids while a compaction holds them.
//! The compaction claims its merged segment before it reads a source row
//! (`Engine::claim_compaction_segment`), and the append log keeps the records
//! of the statements that wrote meanwhile (`Engine::rebase_appends`).

// A test owns its runtime: it spawns the statements it interleaves.
#![allow(clippy::disallowed_methods)]

use super::*;
use std::sync::Arc;
use tempfile::tempdir;

const ROWS: usize = 99;

async fn count(e: &Engine, sql: &str) -> usize {
    let results = e
        .execute(sql)
        .await
        .unwrap_or_else(|err| panic!("{sql}: {err}"));
    results
        .iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .map(|r| r.rows_text()[0][0].parse().unwrap())
        .unwrap_or(0)
}

/// Rows visible in each segment, read from the row ids a scan returns.
async fn visible_per_segment(e: &Engine, table: &str) -> Vec<(u32, u64)> {
    let mut seen: std::collections::BTreeMap<u32, u64> = Default::default();
    for r in e
        .execute(&format!("SELECT ROW_ID() FROM {table};"))
        .await
        .unwrap()
    {
        if let QueryResult::Rows { .. } = r {
            for row in r.rows_text() {
                *seen
                    .entry((row[0].parse::<u64>().unwrap() >> 32) as u32)
                    .or_default() += 1;
            }
        }
    }
    seen.into_iter().collect()
}

/// The table's rows by title, plus the segment layout the allocator holds and
/// the one the scan sees: the two layouts must agree, or a row id was handed
/// out twice (or a segment lists rows nobody wrote).
async fn snapshot(
    e: &Engine,
    table: &str,
    titles: &[&str],
) -> (usize, Vec<usize>, Vec<(u32, u64)>) {
    let total = count(e, &format!("SELECT COUNT(*) FROM {table};")).await;
    let mut by_title = Vec::new();
    for title in titles {
        by_title.push(
            count(
                e,
                &format!("SELECT COUNT(*) FROM {table} WHERE title = '{title}';"),
            )
            .await,
        );
    }
    let layout = e.segment_row_counts(table);
    assert_eq!(
        visible_per_segment(e, table).await,
        layout,
        "the rows a scan sees per segment differ from the allocator's layout"
    );
    (total, by_title, layout)
}

fn copy_sql(dir: &std::path::Path, table: &str, title: &str) -> String {
    let csv = dir.join(format!("{title}.csv"));
    let text: String = (0..ROWS)
        .map(|i| format!("{title}\t{title} row {i}\n"))
        .collect();
    std::fs::write(&csv, text).unwrap();
    format!(
        "COPY {table} FROM '{}' WITH (DELIMITER '\\t', FORMAT CSV);",
        csv.display()
    )
}

fn insert_sql(table: &str, title: &str) -> String {
    let values: Vec<String> = (0..ROWS)
        .map(|i| format!("('{title}', '{title} row {i}')"))
        .collect();
    format!("INSERT INTO {table} VALUES {};", values.join(", "))
}

/// A compaction parked right after its claim, until the test lets it go (or
/// fails it there).
struct Parked {
    reached: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl Parked {
    /// Parks the next compaction of `table` at the claim; with `fail`, the
    /// compaction returns an error when it is released.
    fn install(table: &'static str, fail: bool) -> Self {
        let reached = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (r, l) = (Arc::clone(&reached), Arc::clone(&release));
        crate::engine::statements::set_compaction_park_hook(Some(Box::new(
            move |name: &str, at: &str| {
                // The suite runs in one process: another test's compaction must
                // not park here.
                if at != "claimed"
                    || name.rsplit('.').next() != Some(table)
                    || once.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    return None;
                }
                let (r, l) = (Arc::clone(&r), Arc::clone(&l));
                Some(Box::pin(async move {
                    r.notify_one();
                    l.notified().await;
                    if fail {
                        return Err(Error::Invalid("compaction failed after its claim".into()));
                    }
                    Ok(())
                }))
            },
        )));
        Self { reached, release }
    }
}

/// Waits until `table`'s segments hold `rows` rows in all: a statement
/// spawned while a compaction is parked has allocated its ids.
async fn wait_for_rows(e: &Engine, table: &str, rows: u64) {
    for _ in 0..400 {
        if e.segment_row_counts(table)
            .iter()
            .map(|(_, n)| n)
            .sum::<u64>()
            >= rows
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!(
        "never reached {rows} rows: {:?}",
        e.segment_row_counts(table)
    );
}

/// Copies a directory the engine still has open: what a crash at this point
/// leaves on disk.
fn crash_copy(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            crash_copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// An `INSERT` that commits while a compaction reads its sources opens the
/// segment after the merged one, and a `COPY` started then waits for the
/// compaction and opens the next. Before the claim, the `INSERT` took the
/// merged segment's id: both statements returned `Ok`, the compaction's
/// commit overwrote the segment, and 99 merged rows were gone for good.
///
/// The append log has to keep the `INSERT`'s record too: the merge rewrites
/// the log while that record waits to be stamped, and a log that dropped it
/// left a later checkpoint short by that many rows - a restart lost the last
/// `COPY`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_that_commit_inside_a_compaction_keep_every_row() {
    let dir = tempdir().unwrap();
    let files = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute("CREATE TABLE claim_ins (title VARCHAR, body VARCHAR);")
        .await
        .unwrap();
    e.execute("CREATE INDEX claim_ins_body ON claim_ins (body) USING FULLTEXT;")
        .await
        .unwrap();
    for k in 0..4 {
        e.execute(&copy_sql(files.path(), "claim_ins", &format!("source{k}")))
            .await
            .unwrap();
    }
    assert_eq!(e.compaction_candidates("claim_ins"), vec![0, 1, 2, 3]);

    let parked = Parked::install("claim_ins", false);
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table("claim_ins").await })
    };
    parked.reached.notified().await;
    let inserting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move {
            e.execute(&insert_sql("claim_ins", "inserted"))
                .await
                .map(|_| ())
        })
    };
    wait_for_rows(&e, "claim_ins", 5 * ROWS as u64).await;
    let copying = {
        let e = Arc::clone(&e);
        let sql = copy_sql(files.path(), "claim_ins", "copied");
        tokio::spawn(async move { e.execute(&sql).await.map(|_| ()) })
    };
    // The crash point: the claim is only in memory, the `INSERT`'s frame is in
    // the WAL and its rows wait behind the compaction.
    let crashed = tempdir().unwrap();
    crash_copy(dir.path(), crashed.path());
    parked.release.notify_one();
    compacting.await.unwrap().expect("the compaction");
    inserting.await.unwrap().expect("the insert");
    copying.await.unwrap().expect("the copy");
    crate::engine::statements::set_compaction_park_hook(None);

    let titles = [
        "source0", "source1", "source2", "source3", "inserted", "copied",
    ];
    let want = (
        6 * ROWS,
        vec![ROWS; 6],
        vec![(4, 4 * ROWS as u64), (5, 99), (6, 99)],
    );
    assert_eq!(
        snapshot(&e, "claim_ins", &titles).await,
        want,
        "after the compaction"
    );
    assert_eq!(
        count(
            &e,
            "SELECT COUNT(*) FROM claim_ins SEARCH MATCH TEXT ('body', 'row', 'topn=1000');"
        )
        .await,
        6 * ROWS,
        "every row is in the full-text index"
    );
    e.flush().await.unwrap();
    assert_eq!(
        snapshot(&e, "claim_ins", &titles).await,
        want,
        "after a checkpoint"
    );
    // Each later write opens a segment of its own (the `COPY` sealed the
    // counter), and a checkpoint has to write all of them.
    e.execute(&insert_sql("claim_ins", "later")).await.unwrap();
    e.execute(&copy_sql(files.path(), "claim_ins", "last"))
        .await
        .unwrap();
    e.flush().await.unwrap();
    let titles = [
        "source0", "source1", "source2", "source3", "inserted", "copied", "later", "last",
    ];
    let want = (
        8 * ROWS,
        vec![ROWS; 8],
        vec![(4, 4 * ROWS as u64), (5, 99), (6, 99), (7, 99), (8, 99)],
    );
    assert_eq!(
        snapshot(&e, "claim_ins", &titles).await,
        want,
        "after more writes"
    );
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        snapshot(&e, "claim_ins", &titles).await,
        want,
        "after a restart"
    );
    drop(e);

    // The crash copy: the compaction never committed, so the sources are
    // intact; the `INSERT` had, so its rows are back from the WAL - in the
    // segment after the claim, which is just a gap now.
    let e = Engine::open_async(crashed.path(), Default::default())
        .await
        .unwrap();
    let titles = [
        "source0", "source1", "source2", "source3", "inserted", "copied",
    ];
    let want = (
        5 * ROWS,
        vec![ROWS, ROWS, ROWS, ROWS, ROWS, 0],
        vec![(0, 99), (1, 99), (2, 99), (3, 99), (5, 99)],
    );
    assert_eq!(
        snapshot(&e, "claim_ins", &titles).await,
        want,
        "the crash copy"
    );
    // The ids keep moving forward from there: the next compaction merges into
    // the segment past the inserted one, and the next `INSERT` opens another.
    e.compact_table("claim_ins").await.unwrap();
    e.execute(&insert_sql("claim_ins", "copied")).await.unwrap();
    e.flush().await.unwrap();
    let want = (
        6 * ROWS,
        vec![ROWS; 6],
        vec![(5, 99), (6, 4 * ROWS as u64), (7, 99)],
    );
    assert_eq!(
        snapshot(&e, "claim_ins", &titles).await,
        want,
        "the crash copy, compacted"
    );
    drop(e);
    let e = Engine::open_async(crashed.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        snapshot(&e, "claim_ins", &titles).await,
        want,
        "the crash copy, reopened"
    );
}

/// A compaction that fails after its claim, and one whose future is dropped
/// there, leave no trace in the layout: no empty segment stays listed, and no
/// row id is handed out twice by the writes that follow. The compaction after
/// them - with an `INSERT` inside it again - keeps every row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_compaction_that_stops_after_its_claim_releases_it() {
    let dir = tempdir().unwrap();
    let files = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute("CREATE TABLE claim_fail (title VARCHAR, body VARCHAR);")
        .await
        .unwrap();
    for k in 0..4 {
        e.execute(&copy_sql(files.path(), "claim_fail", &format!("source{k}")))
            .await
            .unwrap();
    }
    let mut titles = vec!["source0", "source1", "source2", "source3"];
    let no_empty_segment = |layout: &[(u32, u64)]| layout.iter().all(|(_, rows)| *rows > 0);

    // Fails at the claim, with an `INSERT` committed inside it.
    let parked = Parked::install("claim_fail", true);
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table("claim_fail").await })
    };
    parked.reached.notified().await;
    let inserting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move {
            e.execute(&insert_sql("claim_fail", "inserted"))
                .await
                .map(|_| ())
        })
    };
    wait_for_rows(&e, "claim_fail", 5 * ROWS as u64).await;
    parked.release.notify_one();
    assert!(compacting.await.unwrap().is_err(), "the compaction fails");
    inserting.await.unwrap().expect("the insert");
    crate::engine::statements::set_compaction_park_hook(None);
    titles.push("inserted");
    let (total, by_title, layout) = snapshot(&e, "claim_fail", &titles).await;
    assert_eq!((total, by_title), (5 * ROWS, vec![ROWS; 5]), "{layout:?}");
    assert!(
        no_empty_segment(&layout),
        "a failed compaction left its claim: {layout:?}"
    );

    // Dropped at the claim: the task is aborted while it waits there.
    let parked = Parked::install("claim_fail", false);
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table("claim_fail").await })
    };
    parked.reached.notified().await;
    compacting.abort();
    assert!(compacting.await.unwrap_err().is_cancelled());
    crate::engine::statements::set_compaction_park_hook(None);
    let layout = e.segment_row_counts("claim_fail");
    assert!(
        no_empty_segment(&layout),
        "a dropped compaction left its claim: {layout:?}"
    );

    // The writes that follow may reuse a released id, but only one of them.
    // The `COPY` goes last: it seals the counter, so the `INSERT` below opens a
    // segment of its own - the one the merge would take without the claim.
    e.execute(&insert_sql("claim_fail", "later")).await.unwrap();
    e.execute(&copy_sql(files.path(), "claim_fail", "copied"))
        .await
        .unwrap();
    titles.extend(["later", "copied"]);
    let (total, by_title, layout) = snapshot(&e, "claim_fail", &titles).await;
    assert_eq!((total, by_title), (7 * ROWS, vec![ROWS; 7]), "{layout:?}");

    // A compaction that commits, with an `INSERT` inside it.
    let parked = Parked::install("claim_fail", false);
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table("claim_fail").await })
    };
    parked.reached.notified().await;
    let inserting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move {
            e.execute(&insert_sql("claim_fail", "last"))
                .await
                .map(|_| ())
        })
    };
    wait_for_rows(&e, "claim_fail", 8 * ROWS as u64).await;
    parked.release.notify_one();
    compacting.await.unwrap().expect("the compaction");
    inserting.await.unwrap().expect("the insert");
    crate::engine::statements::set_compaction_park_hook(None);
    titles.push("last");
    let (total, by_title, layout) = snapshot(&e, "claim_fail", &titles).await;
    assert_eq!(
        (total, by_title.clone()),
        (8 * ROWS, vec![ROWS; 8]),
        "{layout:?}"
    );
    // The segment the inserted rows opened stays theirs: the next `INSERT`
    // appends to it, as consecutive `INSERT`s do, instead of opening another.
    e.execute(&insert_sql("claim_fail", "after")).await.unwrap();
    titles.push("after");
    let (total, by_title, layout) = snapshot(&e, "claim_fail", &titles).await;
    assert_eq!(
        (total, by_title.clone()),
        (9 * ROWS, vec![ROWS; 9]),
        "{layout:?}"
    );
    assert_eq!(
        layout.last().map(|(_, rows)| *rows),
        Some(2 * ROWS as u64),
        "{layout:?}"
    );
    e.flush().await.unwrap();
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        snapshot(&e, "claim_fail", &titles).await,
        (total, by_title, layout),
        "after a restart"
    );
}

/// The race itself, unscripted: writers `INSERT` and `COPY` while compactions
/// run back to back. Every statement that returned `Ok` keeps its rows, none
/// returns an error, and the count holds across a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_writes_and_compactions_keep_the_count() {
    const WRITERS: usize = 4;
    const SMALL: usize = 20;
    let dir = tempdir().unwrap();
    let files = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute("CREATE TABLE claim_race (title VARCHAR, body VARCHAR);")
        .await
        .unwrap();
    e.execute("CREATE INDEX claim_race_body ON claim_race (body) USING FULLTEXT;")
        .await
        .unwrap();
    let csv = files.path().join("small.csv");
    let text: String = (0..SMALL)
        .map(|i| format!("copied\tcopied row {i}\n"))
        .collect();
    std::fs::write(&csv, text).unwrap();
    let copy = format!(
        "COPY claim_race FROM '{}' WITH (DELIMITER '\\t', FORMAT CSV);",
        csv.display()
    );
    let insert = format!(
        "INSERT INTO claim_race VALUES {};",
        (0..SMALL)
            .map(|i| format!("('inserted', 'inserted row {i}')"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    let mut writers = Vec::new();
    for w in 0..WRITERS {
        let e = Arc::clone(&e);
        let (copy, insert) = (copy.clone(), insert.clone());
        writers.push(tokio::spawn(async move {
            let (mut rows, mut errors) = (0usize, Vec::new());
            let mut k = w;
            while std::time::Instant::now() < deadline {
                k += 1;
                let sql = if k % 3 == 0 { &copy } else { &insert };
                match e.execute(sql).await {
                    Ok(_) => rows += SMALL,
                    Err(err) => errors.push(err.to_string()),
                }
            }
            (rows, errors)
        }));
    }
    let compactor = {
        let e = Arc::clone(&e);
        tokio::spawn(async move {
            let (mut compactions, mut errors) = (0usize, Vec::new());
            while std::time::Instant::now() < deadline {
                if !e.compaction_candidates("claim_race").is_empty() {
                    match e.compact_table("claim_race").await {
                        Ok(()) => compactions += 1,
                        Err(err) => errors.push(format!("compaction: {err}")),
                    }
                }
                tokio::task::yield_now().await;
            }
            (compactions, errors)
        })
    };
    let mut want = 0usize;
    let mut errors = Vec::new();
    for writer in writers {
        let (rows, errs) = writer.await.unwrap();
        want += rows;
        errors.extend(errs);
    }
    let (compactions, compaction_errors) = compactor.await.unwrap();
    errors.extend(compaction_errors);
    assert!(compactions > 0, "no compaction ran");
    assert!(
        errors.is_empty(),
        "{} statement(s) failed: {:?}",
        errors.len(),
        &errors[..errors.len().min(3)]
    );
    let layout = e.segment_row_counts("claim_race");
    assert_eq!(
        count(&e, "SELECT COUNT(*) FROM claim_race;").await,
        want,
        "{layout:?}"
    );
    assert_eq!(visible_per_segment(&e, "claim_race").await, layout);
    e.flush().await.unwrap();
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        count(&e, "SELECT COUNT(*) FROM claim_race;").await,
        want,
        "after a restart"
    );
    assert_eq!(
        visible_per_segment(&e, "claim_race").await,
        e.segment_row_counts("claim_race")
    );
}
