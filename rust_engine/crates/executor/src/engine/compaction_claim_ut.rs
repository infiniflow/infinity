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
        crate::engine::statements::set_compaction_park_hook(
            table,
            Some(Box::new(move |at: &str| {
                if at != "claimed" || once.swap(true, std::sync::atomic::Ordering::SeqCst) {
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
            })),
        );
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

/// Waits until a transaction commits after `before` (the manager's count of
/// commits): the count moves once the commit's WAL record is appended.
async fn wait_committed(e: &Engine, before: u64) {
    for _ in 0..2000 {
        if e.txn.total_committed_txn_count() > before {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("no commit after the {before} before it");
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
    let committed = e.txn.total_committed_txn_count();
    let inserting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move {
            e.execute(&insert_sql("claim_ins", "inserted"))
                .await
                .map(|_| ())
        })
    };
    // The `INSERT` allocates its ids inside its commit, before the WAL record
    // is appended: both have happened before the copy below.
    wait_for_rows(&e, "claim_ins", 5 * ROWS as u64).await;
    wait_committed(&e, committed).await;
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
    crate::engine::statements::set_compaction_park_hook("claim_ins", None);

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
    crate::engine::statements::set_compaction_park_hook("claim_fail", None);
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
    crate::engine::statements::set_compaction_park_hook("claim_fail", None);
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
    crate::engine::statements::set_compaction_park_hook("claim_fail", None);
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

/// A compaction of one table parked at several named points, each once: the
/// test waits until a point is reached, does its work there, and releases it.
struct Stops {
    points: Vec<StopPoint>,
}

type StopPoint = (
    &'static str,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
);

impl Stops {
    fn install(table: &'static str, at: &[&'static str]) -> Self {
        let points: Vec<StopPoint> = at
            .iter()
            .map(|point| {
                (
                    *point,
                    Arc::new(tokio::sync::Notify::new()),
                    Arc::new(tokio::sync::Notify::new()),
                )
            })
            .collect();
        let hooked = points.clone();
        let fired = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        crate::engine::statements::set_compaction_park_hook(
            table,
            Some(Box::new(move |at: &str| {
                let (point, reached, release) = hooked.iter().find(|(p, ..)| *p == at)?;
                if !fired.lock().unwrap().insert(*point) {
                    return None;
                }
                let (reached, release) = (Arc::clone(reached), Arc::clone(release));
                Some(Box::pin(async move {
                    reached.notify_one();
                    release.notified().await;
                    Ok(())
                }))
            })),
        );
        Self { points }
    }

    fn point(&self, at: &str) -> &StopPoint {
        self.points.iter().find(|(p, ..)| *p == at).unwrap()
    }

    async fn reached(&self, at: &str) {
        self.point(at).1.notified().await;
    }

    fn release(&self, at: &str) {
        self.point(at).2.notify_one();
    }
}

/// The table's row count and its rows per title, without the layout check of
/// [`snapshot`]: a table with deleted rows lists them in its segments.
async fn rows_by_title(e: &Engine, table: &str, titles: &[&str]) -> (usize, Vec<usize>) {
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
    (total, by_title)
}

/// A statement that changes the compaction's sources - `stmt` - runs while the
/// compaction is parked at `at`, and the directory is copied before the
/// compaction goes on. Returns the compaction's result, the statement's, and
/// whether the statement had committed when the copy was taken.
///
/// Which side of its WAL append the statement is on at the copy follows from
/// where the compaction is parked, so the copy waits for that side instead of
/// guessing it from a poll. While the compaction reads (`claimed`, `read`) it
/// holds the table's gates, which these statements take only after their
/// commit, if at all: the statement commits, and the copy waits for it. Inside
/// its commit (`blocks`) it holds the commit turn every commit needs: the
/// statement cannot commit until the compaction goes on.
async fn change_inside_compaction(
    e: &Arc<Engine>,
    table: &'static str,
    at: &'static str,
    stmt: String,
    (dir, crashed): (&std::path::Path, &std::path::Path),
) -> (Result<()>, Result<()>, bool) {
    let stops = Stops::install(table, &[at]);
    let compacting = {
        let e = Arc::clone(e);
        tokio::spawn(async move { e.compact_table(table).await })
    };
    stops.reached(at).await;
    let before = e.txn.total_committed_txn_count();
    let case = format!("{stmt} at {at}");
    let changing = {
        let e = Arc::clone(e);
        tokio::spawn(async move { e.execute(&stmt).await.map(|_| ()) })
    };
    let in_copy = at != "blocks";
    if in_copy {
        wait_committed(e, before).await;
    }
    crash_copy(dir, crashed);
    assert_eq!(
        e.txn.total_committed_txn_count() > before,
        in_copy,
        "{case}: the statement's commit is not where the copy expects it"
    );
    stops.release(at);
    let compacted = compacting.await.unwrap();
    let changed = changing.await.unwrap();
    crate::engine::statements::set_compaction_park_hook(table, None);
    (compacted, changed, in_copy)
}

/// `UPDATE`, `DELETE` and `ALTER` that run while a compaction reads its
/// sources, or while it commits, never lose their effect, and both statements
/// return `Ok`: one that commits during the read fails that pass of the
/// compaction (`Compact` against `Update`/`Delete`/`AddColumn`), which
/// `compact_table` reads again, and one that starts during the commit applies
/// to the merged rows. Checked running, after a restart, and in a copy of the
/// directory taken while both were in flight, before the compaction's commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_to_the_sources_during_a_compaction_keep_their_effect() {
    let cases: [(&str, &str, &str); 8] = [
        (
            "claimed",
            "UPDATE {t} SET body = 'updated' WHERE title = 'source2';",
            "update",
        ),
        (
            "read",
            "UPDATE {t} SET body = 'updated' WHERE title = 'source2';",
            "update",
        ),
        (
            "claimed",
            "DELETE FROM {t} WHERE title = 'source1';",
            "delete",
        ),
        ("read", "DELETE FROM {t} WHERE title = 'source1';", "delete"),
        (
            "claimed",
            "ALTER TABLE {t} ADD COLUMN (extra VARCHAR DEFAULT 'filled');",
            "alter",
        ),
        // Started while the compaction is inside its commit: the statement
        // reads the sources and commits after the merge.
        (
            "blocks",
            "UPDATE {t} SET body = 'updated' WHERE title = 'source2';",
            "update",
        ),
        (
            "blocks",
            "DELETE FROM {t} WHERE title = 'source1';",
            "delete",
        ),
        (
            "blocks",
            "ALTER TABLE {t} ADD COLUMN (extra VARCHAR DEFAULT 'filled');",
            "alter",
        ),
    ];
    let mut wrong = Vec::new();
    for (at, sql, kind) in cases {
        const TABLE: &str = "claim_change";
        let dir = tempdir().unwrap();
        let files = tempdir().unwrap();
        let crashed = tempdir().unwrap();
        let e = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        e.execute(&format!(
            "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
        ))
        .await
        .unwrap();
        for k in 0..4 {
            e.execute(&copy_sql(files.path(), TABLE, &format!("source{k}")))
                .await
                .unwrap();
        }
        let (compacted, changed, in_copy) = change_inside_compaction(
            &e,
            TABLE,
            at,
            sql.replace("{t}", TABLE),
            (dir.path(), crashed.path()),
        )
        .await;
        let case = format!("{kind} at {at}");
        if compacted.is_err() || changed.is_err() {
            wrong.push(format!(
                "{case}: compaction {compacted:?}, statement {changed:?}"
            ));
        }
        let titles = ["source0", "source1", "source2", "source3"];
        let check = |e: Engine, when: &'static str, changed: bool| async move {
            let (total, by_title) = rows_by_title(&e, TABLE, &titles).await;
            let (want_total, want_titles, extra) = match (kind, changed) {
                ("delete", true) => (3 * ROWS, vec![ROWS, 0, ROWS, ROWS], 0),
                ("update", true) => (4 * ROWS, vec![ROWS; 4], ROWS),
                ("alter", true) => (4 * ROWS, vec![ROWS; 4], 4 * ROWS),
                _ => (4 * ROWS, vec![ROWS; 4], 0),
            };
            let got_extra = match kind {
                "update" => {
                    count(
                        &e,
                        &format!("SELECT COUNT(*) FROM {TABLE} WHERE body = 'updated';"),
                    )
                    .await
                }
                "alter" if changed => {
                    count(
                        &e,
                        &format!("SELECT COUNT(*) FROM {TABLE} WHERE extra = 'filled';"),
                    )
                    .await
                }
                _ => 0,
            };
            if (total, by_title.clone(), got_extra) != (want_total, want_titles.clone(), extra) {
                Some(format!(
                    "{when}: got {:?}, want {:?}",
                    (total, by_title, got_extra),
                    (want_total, want_titles, extra)
                ))
            } else {
                None
            }
        };
        let e = Arc::try_unwrap(e).ok().expect("one engine handle");
        if let Some(problem) = check(e, "running", changed.is_ok()).await {
            wrong.push(format!("{case}: {problem}"));
        }
        // A restart after a checkpoint.
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.flush().await.unwrap();
        drop(e);
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        if let Some(problem) = check(e, "after a restart", changed.is_ok()).await {
            wrong.push(format!("{case}: {problem}"));
        }
        // The copy taken while both were in flight. A crash inside the
        // compaction's commit (`blocks`) leaves the merged blocks next to their
        // sources whether or not a statement ran, which is a recovery bug of
        // its own.
        if at != "blocks" {
            let e = Engine::open_async(crashed.path(), Default::default())
                .await
                .unwrap();
            if let Some(problem) = check(e, "crash copy", changed.is_ok() && in_copy).await {
                wrong.push(format!("{case}: {problem}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A client's compaction returns `Ok` when an index change, a column drop or
/// another compaction of the table commits while it reads: the first is a
/// reason to read again, the last means the table is already compacted. Both
/// statements return `Ok`, and the rows and the change are there, running and
/// after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_compaction_returns_ok_around_a_concurrent_change() {
    const TABLE: &str = "claim_client";
    let cases: [(&str, &str); 4] = [
        ("create index", "CREATE INDEX {t}_title ON {t} (title);"),
        ("drop index", "DROP INDEX {t}_body ON {t};"),
        ("drop column", "ALTER TABLE {t} DROP COLUMN (extra);"),
        ("compaction", ""),
    ];
    let mut wrong = Vec::new();
    for (kind, sql) in cases {
        let dir = tempdir().unwrap();
        let files = tempdir().unwrap();
        let e = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        e.execute(&format!(
            "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
        ))
        .await
        .unwrap();
        for k in 0..4 {
            e.execute(&copy_sql(files.path(), TABLE, &format!("source{k}")))
                .await
                .unwrap();
        }
        e.execute(&format!(
            "ALTER TABLE {TABLE} ADD COLUMN (extra INT DEFAULT 1);"
        ))
        .await
        .unwrap();
        e.execute(&format!("CREATE INDEX {TABLE}_body ON {TABLE} (body);"))
            .await
            .unwrap();
        let stops = Stops::install(TABLE, &["claimed"]);
        let compacting = {
            let e = Arc::clone(&e);
            tokio::spawn(async move { e.compact_table(TABLE).await })
        };
        stops.reached("claimed").await;
        let before = e.txn.total_committed_txn_count();
        let sql = sql.replace("{t}", TABLE);
        let changing = {
            let e = Arc::clone(&e);
            tokio::spawn(async move {
                if sql.is_empty() {
                    e.compact_table(TABLE).await
                } else {
                    e.execute(&sql).await.map(|_| ())
                }
            })
        };
        for _ in 0..200 {
            if e.txn.total_committed_txn_count() > before || changing.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        stops.release("claimed");
        let compacted = compacting.await.unwrap();
        let changed = changing.await.unwrap();
        crate::engine::statements::set_compaction_park_hook(TABLE, None);
        if compacted.is_err() || changed.is_err() {
            wrong.push(format!(
                "{kind}: compaction {compacted:?}, statement {changed:?}"
            ));
        }
        let check = |e: Engine, when: &'static str| async move {
            let titles = ["source0", "source1", "source2", "source3"];
            let rows = rows_by_title(&e, TABLE, &titles).await;
            let segments = visible_per_segment(&e, TABLE).await.len();
            let qualified = e.qualified_table(TABLE);
            let indexes: Vec<String> = e
                .storage
                .catalog
                .indexes_of_table(&qualified)
                .unwrap()
                .into_iter()
                .map(|index| index.name)
                .collect();
            let columns = e.table_schema(&qualified).unwrap();
            let has_index = |name: &str| indexes.iter().any(|i| i == &format!("{TABLE}_{name}"));
            let changed = match kind {
                "create index" => has_index("title") && has_index("body"),
                "drop index" => !has_index("body"),
                "drop column" => !columns.iter().any(|c| c == "extra"),
                _ => true,
            };
            let want = (4 * ROWS, vec![ROWS; 4]);
            (rows != want || segments != 1 || !changed).then(|| {
                format!(
                    "{when}: rows {rows:?} in {segments} segment(s), indexes {indexes:?}, \
                     columns {columns:?}"
                )
            })
        };
        let e = Arc::try_unwrap(e).ok().expect("one engine handle");
        if let Some(problem) = check(e, "running").await {
            wrong.push(format!("{kind}: {problem}"));
        }
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        if let Some(problem) = check(e, "after a restart").await {
            wrong.push(format!("{kind}: {problem}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A client's compaction returns `Ok` when another compaction of the table
/// commits after it began, on segments it did not pick, and when an optimize
/// that rewrote an index chunk of one of its segments commits while it reads.
/// Both lose it a pass, which picks and reads its segments again. The optimize
/// is its transaction alone: the conflict reads nothing else, and an index
/// chunk to merge takes a vector index.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_compaction_returns_ok_around_another_compaction_or_an_optimize() {
    const TABLE: &str = "claim_rival";
    let mut wrong = Vec::new();
    for (kind, at) in [
        ("compaction", "blocks"),
        ("optimize", "claimed"),
        ("optimize", "read"),
    ] {
        let dir = tempdir().unwrap();
        let files = tempdir().unwrap();
        let e = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        e.execute(&format!(
            "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
        ))
        .await
        .unwrap();
        // Seven segments: the first compaction merges four of them into an
        // eighth, and the second one picks the other four.
        let sources = if kind == "compaction" { 7 } else { 4 };
        let titles: Vec<String> = (0..sources).map(|k| format!("source{k}")).collect();
        for title in &titles {
            e.execute(&copy_sql(files.path(), TABLE, title))
                .await
                .unwrap();
        }
        let stops = Stops::install(TABLE, &[at]);
        let compacting = {
            let e = Arc::clone(&e);
            tokio::spawn(async move { e.compact_table(TABLE).await })
        };
        stops.reached(at).await;
        let rival = if kind == "compaction" {
            // Begun while the first one is inside its commit: its sources are
            // gone from the layout, its log entry is not written yet.
            let active = e.txn.active_txn_count();
            let second = {
                let e = Arc::clone(&e);
                tokio::spawn(async move { e.compact_table(TABLE).await })
            };
            for _ in 0..200 {
                if e.txn.active_txn_count() > active || second.is_finished() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            Some(second)
        } else {
            // As `optimize_index_chunks` commits it: at a reserved ts, which
            // an entry without commands needs.
            let turn = e.txn.reserve_commit_ts();
            let ts = turn.ts();
            let mut optimize = e.txn.begin();
            optimize.set_op(TxnOp::OptimizeIndex {
                entries: vec![txn::OptimizeEntry {
                    table: e.qualified_table(TABLE),
                    index: "vectors".into(),
                    segment: 0,
                    chunk_infos: Vec::new(),
                    deprecate_ids: Vec::new(),
                }],
            });
            e.txn.commit_at(optimize, ts).await.expect("the optimize");
            drop(turn);
            None
        };
        stops.release(at);
        let compacted = compacting.await.unwrap();
        let second = match rival {
            Some(second) => second.await.unwrap(),
            None => Ok(()),
        };
        crate::engine::statements::set_compaction_park_hook(TABLE, None);
        let case = format!("{kind} at {at}");
        if compacted.is_err() || second.is_err() {
            wrong.push(format!(
                "{case}: compaction {compacted:?}, the other {second:?}"
            ));
        }
        let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
        let want = (sources * ROWS, vec![ROWS; sources]);
        let e = Arc::try_unwrap(e).ok().expect("one engine handle");
        let rows = rows_by_title(&e, TABLE, &titles).await;
        let segments = visible_per_segment(&e, TABLE).await;
        if rows != want || segments.len() != 1 {
            wrong.push(format!("{case}: running: {rows:?} in {segments:?}"));
        }
        drop(e);
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        let rows = rows_by_title(&e, TABLE, &titles).await;
        let segments = visible_per_segment(&e, TABLE).await;
        if rows != want || segments.len() != 1 {
            wrong.push(format!("{case}: after a restart: {rows:?} in {segments:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A compaction handed segments that another compaction merged after they
/// were picked - the pick comes before the table's gate - does nothing: no
/// commit, and the merge records keep the ts of the compaction that merged
/// them. Going on wrote them again at its own ts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_compaction_of_segments_already_merged_does_nothing() {
    const TABLE: &str = "claim_stale";
    let dir = tempdir().unwrap();
    let files = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!(
        "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    for k in 0..4 {
        e.execute(&copy_sql(files.path(), TABLE, &format!("source{k}")))
            .await
            .unwrap();
    }
    e.compact_table(TABLE).await.unwrap();
    let merged = |e: &Engine| {
        let meta = e
            .storage
            .catalog
            .get_table_by_name(&e.qualified_table(TABLE))
            .unwrap()
            .unwrap();
        e.storage
            .catalog
            .dropped_segments_with_ts(&e.database_id_of(TABLE).to_string(), &meta.id.to_string())
            .unwrap()
    };
    let before = (merged(&e), e.txn.total_committed_txn_count());
    e.compact_segments(TABLE, &[0, 1, 2, 3]).await.unwrap();
    assert_eq!((merged(&e), e.txn.total_committed_txn_count()), before);
    assert_eq!(
        rows_by_title(&e, TABLE, &["source0", "source1", "source2", "source3"]).await,
        (4 * ROWS, vec![ROWS; 4])
    );
}

/// A table restored from a snapshot keeps its rows through a compaction, and
/// through an `INSERT`, a checkpoint and a restart. The restore left the
/// allocator's map empty, and the first allocation made its own segment the
/// whole layout: the compaction's claim, which then read none of the sources
/// and retired them all, or the `INSERT`'s segment, which was then the only
/// one a checkpoint wrote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restored_table_keeps_its_rows_through_a_compaction_and_an_insert() {
    const TABLE: &str = "claim_restore";
    let sources = ["source0", "source1", "source2", "source3"];
    for compact in [true, false] {
        let dir = tempdir().unwrap();
        let snapshots = tempdir().unwrap();
        let files = tempdir().unwrap();
        let options = || EngineOptions {
            snapshot_dir: Some(snapshots.path().to_path_buf()),
            ..Default::default()
        };
        let e = Engine::open_async(dir.path(), options()).await.unwrap();
        e.execute(&format!(
            "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
        ))
        .await
        .unwrap();
        for title in sources {
            e.execute(&copy_sql(files.path(), TABLE, title))
                .await
                .unwrap();
        }
        e.execute(&format!("CREATE SNAPSHOT {TABLE}_saved ON TABLE {TABLE};"))
            .await
            .unwrap();
        e.execute(&format!("DROP TABLE {TABLE};")).await.unwrap();
        e.execute(&format!("RESTORE TABLE SNAPSHOT {TABLE}_saved;"))
            .await
            .unwrap();
        let mut titles = sources.to_vec();
        let want = if compact {
            e.compact_table(TABLE).await.unwrap();
            (4 * ROWS, vec![ROWS; 4], vec![(4, 4 * ROWS as u64)])
        } else {
            // A restore seals what it brings back: the `INSERT` opens a
            // segment of its own.
            e.execute(&insert_sql(TABLE, "inserted")).await.unwrap();
            titles.push("inserted");
            let mut layout: Vec<(u32, u64)> = (0..4).map(|k| (k, ROWS as u64)).collect();
            layout.push((4, ROWS as u64));
            (5 * ROWS, vec![ROWS; 5], layout)
        };
        let case = if compact { "compacted" } else { "inserted" };
        assert_eq!(snapshot(&e, TABLE, &titles).await, want, "{case}");
        e.flush().await.unwrap();
        drop(e);
        let e = Engine::open_async(dir.path(), options()).await.unwrap();
        assert_eq!(
            snapshot(&e, TABLE, &titles).await,
            want,
            "{case}, after a restart"
        );
    }
}

/// Two `DELETE`s whose WAL records were appended before a compaction began,
/// and whose bottom halves - where the tombstones go - still wait: the first
/// on the table's bottom gate, held here, the second behind it in the table's
/// queue. The conflict rules count both as history, so the compaction reads
/// only once they are published. It used to go straight to the gates and read
/// between the two bottom halves: the second `DELETE`'s rows were merged, its
/// tombstones hit the retired ids, and the rows came back. A pass after a
/// conflict is the same case, the statement it lost to being history to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_compaction_reads_after_the_deletes_before_it_are_published() {
    const TABLE: &str = "claim_history";
    let dir = tempdir().unwrap();
    let files = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    // Bottom halves run on the table's queue, as in a server.
    e.attach_bottom_pool();
    e.execute(&format!(
        "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    for k in 0..4 {
        e.execute(&copy_sql(files.path(), TABLE, &format!("source{k}")))
            .await
            .unwrap();
    }
    let gate = e.bottom_gate(TABLE);
    let held = gate.lock().await;
    let mut deleting = Vec::new();
    for title in ["source0", "source1"] {
        let before = e.txn.total_committed_txn_count();
        let e2 = Arc::clone(&e);
        deleting.push(tokio::spawn(async move {
            e2.execute(&format!("DELETE FROM {TABLE} WHERE title = '{title}';"))
                .await
                .map(|_| ())
        }));
        wait_committed(&e, before).await;
    }
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    // Without the wait for that history, the compaction takes the batch gate
    // at once and queues on the bottom gate ahead of the second bottom half;
    // with it, it takes neither until both are published, which needs the
    // gate given back.
    let batch = e.batch_gate(TABLE);
    for _ in 0..200 {
        if batch.try_lock().is_err() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    drop(held);
    compacting.await.unwrap().expect("the compaction");
    for task in deleting {
        task.await.unwrap().expect("the delete");
    }
    let titles = ["source0", "source1", "source2", "source3"];
    let want = (2 * ROWS, vec![0, 0, ROWS, ROWS]);
    assert_eq!(rows_by_title(&e, TABLE, &titles).await, want, "running");
    e.flush().await.unwrap();
    let e = Arc::try_unwrap(e).ok().expect("one engine handle");
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        rows_by_title(&e, TABLE, &titles).await,
        want,
        "after a restart"
    );
}

/// A compaction that picks while another one holds its claim never picks the
/// claim: a segment with no row has nothing to merge. Picked, the claim was
/// let go when the first compaction failed, the second one's own claim got
/// the same id from the allocator, and its commit retired the segment it had
/// just merged into: the rows of every source were gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_compaction_never_merges_another_ones_claim() {
    const TABLE: &str = "claim_source";
    let dir = tempdir().unwrap();
    let files = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute(&format!(
        "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    let titles = ["source0", "source1", "source2"];
    for title in titles {
        e.execute(&copy_sql(files.path(), TABLE, title))
            .await
            .unwrap();
    }
    // Three segments: the claim would be the fourth a pick needs.
    let parked = Parked::install(TABLE, true);
    let first = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_segments(TABLE, &[0, 1, 2]).await })
    };
    parked.reached.notified().await;
    let active = e.txn.active_txn_count();
    let second = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    for _ in 0..400 {
        if e.txn.active_txn_count() > active || second.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    parked.release.notify_one();
    assert!(first.await.unwrap().is_err(), "the first compaction fails");
    second.await.unwrap().expect("the second compaction");
    crate::engine::statements::set_compaction_park_hook(TABLE, None);
    let want = (3 * ROWS, vec![ROWS; 3]);
    assert_eq!(rows_by_title(&e, TABLE, &titles).await, want, "running");
    e.flush().await.unwrap();
    let e = Arc::try_unwrap(e).ok().expect("one engine handle");
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        rows_by_title(&e, TABLE, &titles).await,
        want,
        "after a restart"
    );
}

/// The periodic task counts a table only when its pass merged something. A
/// pass that waited while a client's compaction merged its segments commits
/// nothing, and is not counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_periodic_task_counts_only_a_pass_that_merged() {
    const TABLE: &str = "claim_count";
    let dir = tempdir().unwrap();
    let files = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute(&format!(
        "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    for k in 0..4 {
        e.execute(&copy_sql(files.path(), TABLE, &format!("source{k}")))
            .await
            .unwrap();
    }
    let parked = Parked::install(TABLE, false);
    let client = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    parked.reached.notified().await;
    let active = e.txn.active_txn_count();
    let periodic = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.notify_compact().await })
    };
    for _ in 0..400 {
        if e.txn.active_txn_count() > active || periodic.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let committed = e.txn.total_committed_txn_count();
    parked.release.notify_one();
    client.await.unwrap().expect("the client's compaction");
    let counted = periodic.await.unwrap();
    crate::engine::statements::set_compaction_park_hook(TABLE, None);
    assert_eq!(
        (counted, e.txn.total_committed_txn_count() - committed),
        (0, 1),
        "the periodic pass, and the commits: the client's alone"
    );
}

/// A compaction dropped while it claims its segment leaves no empty segment
/// listed. The claim went through the allocator's queue: dropped while its
/// job waited there, the compaction left the job to list the segment, and no
/// guard was there to take it back. Here the allocator is held up by a job of
/// the test's own, so a queued claim would wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_compaction_dropped_while_it_claims_leaves_no_segment() {
    const TABLE: &str = "claim_queue";
    let dir = tempdir().unwrap();
    let files = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.install_engine_handle();
    e.execute(&format!(
        "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    for k in 0..4 {
        e.execute(&copy_sql(files.path(), TABLE, &format!("source{k}")))
            .await
            .unwrap();
    }
    let allocator = e.allocator().expect("an allocator");
    let idle = crate::engine::state::ALLOC_QUEUE_CAPACITY;
    let started = e.allocator_jobs.load(std::sync::atomic::Ordering::SeqCst);
    let (unblock, blocked) = std::sync::mpsc::channel::<()>();
    allocator
        .jobs
        .send(Box::new(move |_| {
            let _ = blocked.recv();
        }))
        .await
        .unwrap();
    while e.allocator_jobs.load(std::sync::atomic::Ordering::SeqCst) == started {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let parked = Parked::install(TABLE, false);
    let at_claim = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (reached, at_claim) = (Arc::clone(&parked.reached), Arc::clone(&at_claim));
        tokio::spawn(async move {
            reached.notified().await;
            at_claim.store(true, std::sync::atomic::Ordering::SeqCst);
        });
    }
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    // Dropped either right after its claim, or while the claim waits in the
    // queue.
    while !at_claim.load(std::sync::atomic::Ordering::SeqCst) && allocator.jobs.capacity() == idle {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    compacting.abort();
    assert!(compacting.await.unwrap_err().is_cancelled());
    unblock.send(()).unwrap();
    while allocator.jobs.capacity() < idle {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // The last job has been taken off the queue; let it finish.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    crate::engine::statements::set_compaction_park_hook(TABLE, None);
    let layout = e.segment_row_counts(TABLE);
    assert!(
        layout.iter().all(|(_, rows)| *rows > 0),
        "a dropped compaction left its claim: {layout:?}"
    );
}

/// A merge of every segment that waited while another compaction merged some
/// of them picks again and merges the rest. It used to find a merged segment
/// in its pick and stop: the segments outside the other compaction's pick
/// stayed as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_of_every_segment_picks_again_after_another_compaction() {
    const TABLE: &str = "claim_overlap";
    let dir = tempdir().unwrap();
    let files = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute(&format!(
        "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    let titles: Vec<String> = (0..6).map(|k| format!("source{k}")).collect();
    for title in &titles {
        e.execute(&copy_sql(files.path(), TABLE, title))
            .await
            .unwrap();
    }
    let parked = Parked::install(TABLE, false);
    let first = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_segments(TABLE, &[0, 1, 2, 3]).await })
    };
    parked.reached.notified().await;
    let active = e.txn.active_txn_count();
    let all = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_all_segments(TABLE).await })
    };
    for _ in 0..400 {
        if e.txn.active_txn_count() > active || all.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    parked.release.notify_one();
    assert!(first.await.unwrap().expect("the first compaction"));
    all.await.unwrap().expect("the merge of every segment");
    crate::engine::statements::set_compaction_park_hook(TABLE, None);
    let layout = e.segment_row_counts(TABLE);
    assert!(
        layout.iter().all(|(segment, _)| *segment > 5),
        "segments the first compaction did not pick were left: {layout:?}"
    );
    let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
    assert_eq!(
        rows_by_title(&e, TABLE, &titles).await,
        (6 * ROWS, vec![ROWS; 6])
    );
}

/// A merge of every segment ignores an empty segment and merges the rest. A
/// compaction whose table was renamed while it held its claim fails, and its
/// claim is left listed under the new name; the merge used to pick that
/// empty segment, find it held no row, and merge nothing - on every call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_of_every_segment_skips_an_empty_one() {
    const TABLE: &str = "claim_renamed";
    const RENAMED: &str = "claim_renamed_to";
    let dir = tempdir().unwrap();
    let files = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute(&format!(
        "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    let titles = ["source0", "source1", "source2", "source3"];
    for title in titles {
        e.execute(&copy_sql(files.path(), TABLE, title))
            .await
            .unwrap();
    }
    let parked = Parked::install(TABLE, false);
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    parked.reached.notified().await;
    e.execute(&format!("ALTER TABLE {TABLE} RENAME TO {RENAMED};"))
        .await
        .unwrap();
    parked.release.notify_one();
    let _ = compacting.await.unwrap();
    crate::engine::statements::set_compaction_park_hook(TABLE, None);
    e.compact_all_segments(RENAMED).await.unwrap();
    let written: Vec<(u32, u64)> = e
        .segment_row_counts(RENAMED)
        .into_iter()
        .filter(|(_, rows)| *rows > 0)
        .collect();
    assert_eq!(
        written.iter().map(|(_, rows)| *rows).collect::<Vec<_>>(),
        vec![4 * ROWS as u64],
        "one merged segment: {written:?}"
    );
    assert_eq!(
        rows_by_title(&e, RENAMED, &titles).await,
        (4 * ROWS, vec![ROWS; 4])
    );
}
