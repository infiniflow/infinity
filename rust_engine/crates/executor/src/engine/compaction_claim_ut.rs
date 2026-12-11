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

fn tempdir() -> std::io::Result<tempfile::TempDir> {
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    std::fs::create_dir_all(&scratch)?;
    tempfile::tempdir_in(scratch)
}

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
    table: &'static str,
    at_claim: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl Drop for Parked {
    fn drop(&mut self) {
        crate::engine::statements::set_compaction_park_hook(self.table, None);
    }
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
        Self {
            table,
            at_claim: reached,
            release,
        }
    }

    /// Waits until the compaction is parked at its claim.
    async fn reached(&self) {
        bounded("the compaction's claim", self.at_claim.notified()).await;
    }
}

/// Waits for `signal`, and fails the test if it never comes: a test whose
/// compaction never got where it parks proves nothing.
async fn bounded(what: &str, signal: impl std::future::Future<Output = ()>) {
    if tokio::time::timeout(std::time::Duration::from_secs(20), signal)
        .await
        .is_err()
    {
        panic!("never reached: {what}");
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

/// Waits until `reached` holds: a statement spawned while something is parked
/// got as far as the test needs. The manager's counts say how far: the
/// committed count moves once a commit's WAL record is appended, the active
/// count once a transaction begins.
async fn wait_for(e: &Engine, what: &str, reached: impl Fn(&Engine) -> bool) {
    for _ in 0..2000 {
        if reached(e) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("never reached: {what}");
}

/// Copies a directory the engine still has open: what a crash at this point
/// leaves on disk.
fn crash_copy(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    let entries = match std::fs::read_dir(from) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => panic!("crash_copy read_dir {from:?}: {err}"),
    };
    for entry in entries {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => panic!("crash_copy file_type {:?}: {err}", entry.path()),
        };
        if file_type.is_dir() {
            crash_copy(&entry.path(), &target);
        } else if let Err(err) = std::fs::copy(entry.path(), &target) {
            if err.kind() != std::io::ErrorKind::NotFound {
                panic!("crash_copy {:?} -> {:?}: {err}", entry.path(), target);
            }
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
    parked.reached().await;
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
    wait_for(&e, "the INSERT's commit", |e| {
        e.txn.total_committed_txn_count() > committed
    })
    .await;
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
    parked.reached().await;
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
    parked.reached().await;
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
    parked.reached().await;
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
    table: &'static str,
    points: Vec<StopPoint>,
    /// How many times a compaction of the table passed each point.
    hits: Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
}

impl Drop for Stops {
    fn drop(&mut self) {
        crate::engine::statements::set_compaction_park_hook(self.table, None);
    }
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
        let hits: Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>> =
            Default::default();
        let counted = Arc::clone(&hits);
        crate::engine::statements::set_compaction_park_hook(
            table,
            Some(Box::new(move |at: &str| {
                *counted.lock().unwrap().entry(at.to_string()).or_default() += 1;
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
        Self {
            table,
            points,
            hits,
        }
    }

    /// How many times a compaction passed `at` so far.
    fn hits(&self, at: &str) -> usize {
        self.hits.lock().unwrap().get(at).copied().unwrap_or(0)
    }

    fn point(&self, at: &str) -> &StopPoint {
        self.points.iter().find(|(p, ..)| *p == at).unwrap()
    }

    async fn reached(&self, at: &str) {
        bounded(at, self.point(at).1.notified()).await;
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
/// How far the statement gets before the copy follows from where the
/// compaction is parked, so the copy waits for that point instead of guessing
/// it from a poll. While the compaction reads (`claimed`, `read`) it holds the
/// table's gates, which these statements take only after their commit, if at
/// all: the statement commits, and the copy waits for it. From the
/// compaction's commit on, the statement cannot commit until the compaction
/// goes on - inside the commit (`blocks`) the compaction holds the commit turn
/// every commit needs, and once its record is in the WAL (`committed`) the
/// statement waits for it to be published - so the copy waits for the
/// statement to begin: that fixes which side of the compaction's WAL record
/// the statement began on.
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
    let (before, active) = (e.txn.total_committed_txn_count(), e.txn.active_txn_count());
    let case = format!("{stmt} at {at}");
    let changing = {
        let e = Arc::clone(e);
        tokio::spawn(async move { e.execute(&stmt).await.map(|_| ()) })
    };
    let in_copy = matches!(at, "claimed" | "read");
    if in_copy {
        wait_for(e, "the statement's commit", |e| {
            e.txn.total_committed_txn_count() > before
        })
        .await;
    } else {
        // Or its commit: a statement that does not wait for the compaction
        // commits at once, and the assert below says so.
        wait_for(e, "the statement's begin", |e| {
            e.txn.active_txn_count() > active || e.txn.total_committed_txn_count() > before
        })
        .await;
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
/// `compact_table` reads again, and one that starts during the commit, or
/// after it but before it is published, applies to the merged rows. Checked
/// running, after a restart, and in a copy of the directory taken while both
/// were in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_to_the_sources_during_a_compaction_keep_their_effect() {
    let cases: [(&str, &str, &str); 10] = [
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
        // Started once the compaction's record is in the WAL, before it is
        // published: the compaction is history to the statement, which has to
        // read the merged rows. It read below the compaction and wrote by the
        // ids the merge had retired: the rows stayed.
        (
            "committed",
            "UPDATE {t} SET body = 'updated' WHERE title = 'source2';",
            "update",
        ),
        (
            "committed",
            "DELETE FROM {t} WHERE title = 'source1';",
            "delete",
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
        let e = Engine::open_async(crashed.path(), Default::default())
            .await
            .unwrap();
        if let Some(problem) = check(e, "crash copy", changed.is_ok() && in_copy).await {
            wrong.push(format!("{case}: {problem}"));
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
        let compact_lock = e.compact_lock(TABLE);
        let holders = Arc::strong_count(&compact_lock);
        let sql = sql.replace("{t}", TABLE);
        let compaction = sql.is_empty();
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
        // A change commits while the compaction reads; another compaction
        // waits for the table's compaction lock.
        wait_for(&e, kind, |e| {
            if compaction {
                Arc::strong_count(&compact_lock) > holders
            } else {
                e.txn.total_committed_txn_count() > before
            }
        })
        .await;
        drop(compact_lock);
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
            // Picked while the first one is inside its commit: its sources are
            // gone from the layout, and it queues on the table's compaction lock.
            let compact_lock = e.compact_lock(TABLE);
            let holders = Arc::strong_count(&compact_lock);
            let second = {
                let e = Arc::clone(&e);
                tokio::spawn(async move { e.compact_table(TABLE).await })
            };
            wait_for(&e, "the second compaction at the lock", |_| {
                Arc::strong_count(&compact_lock) > holders
            })
            .await;
            drop(compact_lock);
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
        let passes = stops.hits("begun");
        crate::engine::statements::set_compaction_park_hook(TABLE, None);
        let case = format!("{kind} at {at}");
        if compacted.is_err() || second.is_err() {
            wrong.push(format!(
                "{case}: compaction {compacted:?}, the other {second:?}"
            ));
        }
        // The optimize names one of the segments the pass read, so that pass
        // must lose its commit and a second one must pick and read again.
        if kind == "optimize" && passes < 2 {
            wrong.push(format!(
                "{case}: the optimize cost the compaction no pass ({passes} begun)"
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
/// queue. Both begin before either commits (a `DELETE` that begins after
/// another one's record is in the WAL waits for it to be published): they
/// queue behind a compaction of another table held inside its commit. The conflict rules count both as history, so the compaction reads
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
    const OTHER: &str = "claim_history_other";
    e.execute(&format!(
        "CREATE TABLE {OTHER} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    for k in 0..4 {
        e.execute(&copy_sql(files.path(), OTHER, &format!("source{k}")))
            .await
            .unwrap();
    }
    let stops = Stops::install(OTHER, &["blocks"]);
    let other = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(OTHER).await })
    };
    stops.reached("blocks").await;
    let gate = e.bottom_gate(TABLE);
    let held = gate.lock().await;
    let (before, active) = (e.txn.total_committed_txn_count(), e.txn.active_txn_count());
    let mut deleting = Vec::new();
    for title in ["source0", "source1"] {
        let e2 = Arc::clone(&e);
        deleting.push(tokio::spawn(async move {
            e2.execute(&format!("DELETE FROM {TABLE} WHERE title = '{title}';"))
                .await
                .map(|_| ())
        }));
    }
    wait_for(&e, "both deletes' begin", |e| {
        e.txn.active_txn_count() >= active + 2
    })
    .await;
    stops.release("blocks");
    other.await.unwrap().expect("the other table's compaction");
    crate::engine::statements::set_compaction_park_hook(OTHER, None);
    wait_for(&e, "both deletes' commit", |e| {
        e.txn.total_committed_txn_count() >= before + 3
    })
    .await;
    // Both deletes are committed and neither is published: their bottom
    // halves wait for the gate this test holds.
    let deleted = e.txn.wal_appended_ts();
    assert!(
        e.txn.current_ts() < deleted,
        "the deletes are published already"
    );
    // What a reader sees once the pass has begun and waited for its history.
    let seen = Arc::new(std::sync::atomic::AtomicU64::new(0));
    {
        let (e, seen) = (Arc::clone(&e), Arc::clone(&seen));
        crate::engine::statements::set_compaction_park_hook(
            TABLE,
            Some(Box::new(move |at: &str| {
                if at == "begun" {
                    seen.store(e.txn.current_ts(), std::sync::atomic::Ordering::SeqCst);
                }
                None
            })),
        );
    }
    let active = e.txn.active_txn_count();
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    // The pass begins with both deletes in its history and unpublished.
    wait_for(&e, "the compaction's begin", |e| {
        e.txn.active_txn_count() > active
    })
    .await;
    drop(held);
    compacting.await.unwrap().expect("the compaction");
    crate::engine::statements::set_compaction_park_hook(TABLE, None);
    for task in deleting {
        task.await.unwrap().expect("the delete");
    }
    let seen = seen.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        seen >= deleted,
        "the pass went on at ts {seen}, before the deletes it counts as history (ts {deleted}) were published"
    );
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
    parked.reached().await;
    // The claim is listed, with no row, and no pick takes it: three written
    // segments are one short of a pick.
    let layout = e.segment_row_counts(TABLE);
    assert!(layout.contains(&(3, 0)), "the claim is listed: {layout:?}");
    assert_eq!(
        e.compaction_candidates(TABLE),
        Vec::<u32>::new(),
        "picked from {layout:?}"
    );
    // So a compaction that picks now has nothing to wait for.
    let second = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    let second = tokio::time::timeout(std::time::Duration::from_secs(20), second)
        .await
        .expect("the second compaction waited for the first");
    second.unwrap().expect("the second compaction");
    parked.release.notify_one();
    assert!(first.await.unwrap().is_err(), "the first compaction fails");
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
    parked.reached().await;
    let compact_lock = e.compact_lock(TABLE);
    let holders = Arc::strong_count(&compact_lock);
    let periodic = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.notify_compact().await })
    };
    wait_for(&e, "the periodic pass at the lock", |_| {
        Arc::strong_count(&compact_lock) > holders
    })
    .await;
    drop(compact_lock);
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
    wait_for(&e, "the allocator's hold", |e| {
        e.allocator_jobs.load(std::sync::atomic::Ordering::SeqCst) != started
    })
    .await;
    let parked = Parked::install(TABLE, false);
    let at_claim = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (reached, at_claim) = (Arc::clone(&parked.at_claim), Arc::clone(&at_claim));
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
    wait_for(&e, "the claim, or a claim queued", |_| {
        at_claim.load(std::sync::atomic::Ordering::SeqCst) || allocator.jobs.capacity() != idle
    })
    .await;
    compacting.abort();
    assert!(compacting.await.unwrap_err().is_cancelled());
    unblock.send(()).unwrap();
    // The queue runs its jobs in order: once a job sent now has run, every
    // job sent before it has finished.
    let (ran, marker) = tokio::sync::oneshot::channel::<()>();
    allocator
        .jobs
        .send(Box::new(move |_| {
            let _ = ran.send(());
        }))
        .await
        .unwrap();
    bounded("the allocator's queue", async {
        marker.await.unwrap();
    })
    .await;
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
    parked.reached().await;
    let compact_lock = e.compact_lock(TABLE);
    let holders = Arc::strong_count(&compact_lock);
    let all = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_all_segments(TABLE).await })
    };
    wait_for(&e, "the merge of every segment at the lock", |_| {
        Arc::strong_count(&compact_lock) > holders
    })
    .await;
    drop(compact_lock);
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

/// A `RENAME` waits for a compaction of the table that holds its claim, and
/// the renamed table keeps no empty segment. The compaction lets its claim go
/// by the name it began with: renamed under it, it failed, its claim stayed
/// listed under the new name, and a merge of every segment picked that empty
/// segment, found no row in it, and merged nothing - on every call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_waits_for_a_compaction_that_holds_its_claim() {
    const TABLE: &str = "claim_renamed";
    const RENAMED: &str = "claim_renamed_to";
    for fail in [false, true] {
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
        let parked = Parked::install(TABLE, fail);
        let compacting = {
            let e = Arc::clone(&e);
            tokio::spawn(async move { e.compact_table(TABLE).await })
        };
        parked.reached().await;
        // Every holder of the table's compaction lock holds a handle to it: the
        // map's, the compaction's and this one, so one more is the `RENAME`
        // waiting for it.
        let gate = e.compact_lock(TABLE);
        let holders = Arc::strong_count(&gate);
        let renaming = {
            let e = Arc::clone(&e);
            tokio::spawn(async move {
                e.execute(&format!("ALTER TABLE {TABLE} RENAME TO {RENAMED};"))
                    .await
                    .map(|_| ())
            })
        };
        wait_for(&e, "the rename at the table's compaction lock", |_| {
            Arc::strong_count(&gate) > holders || renaming.is_finished()
        })
        .await;
        drop(gate);
        parked.release.notify_one();
        let compacted = compacting.await.unwrap();
        assert_eq!(
            compacted.is_err(),
            fail,
            "fail={fail}: unexpected compaction result {compacted:?}"
        );
        renaming.await.unwrap().expect("the rename");
        drop(parked);
        let layout = e.segment_row_counts(RENAMED);
        assert!(
            layout.iter().all(|(_, rows)| *rows > 0),
            "fail={fail}: an empty segment on the renamed table: {layout:?}"
        );
        e.compact_all_segments(RENAMED).await.unwrap();
        let written: Vec<(u32, u64)> = e
            .segment_row_counts(RENAMED)
            .into_iter()
            .filter(|(_, rows)| *rows > 0)
            .collect();
        assert_eq!(
            written.iter().map(|(_, rows)| *rows).collect::<Vec<_>>(),
            vec![4 * ROWS as u64],
            "fail={fail}: one merged segment: {written:?}"
        );
        assert_eq!(
            rows_by_title(&e, RENAMED, &titles).await,
            (4 * ROWS, vec![ROWS; 4]),
            "fail={fail}"
        );
    }
}

/// An append that reserved rows below a compaction's claim and has not
/// published them yet - its bottom half waits for the table's batch gate
/// while the compaction claims the merged segment - is drained by
/// `begin_after_history` before the pass reads its sources, so the merge
/// keeps every row on the first pass. In the unsealed segment as a source of
/// a merge of every segment, retiring without draining dropped those rows even
/// after a clean restart. In the unsealed segment below the merged one, the
/// table's blocks, written as a committed prefix, stopped at those rows: the
/// merged segment never reached the files, and a crash lost every merged row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_append_still_publishing_below_the_claim_keeps_every_row() {
    const TABLE: &str = "claim_publishing";
    let mut wrong = Vec::new();
    for (case, every_segment, copies) in [
        ("below the merged segment", false, 4),
        ("in a source", true, 3),
    ] {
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
        let mut titles: Vec<String> = (0..copies).map(|k| format!("source{k}")).collect();
        for title in &titles {
            e.execute(&copy_sql(files.path(), TABLE, title))
                .await
                .unwrap();
        }
        // The segment an `INSERT` appends to: unsealed, so a pick of
        // `compaction_candidates` leaves it out and a merge of every segment
        // takes it.
        e.execute(&format!("INSERT INTO {TABLE} VALUES ('early', 'one row');"))
            .await
            .unwrap();
        let stops = Stops::install(TABLE, &["pre_claim"]);
        let compacting = {
            let e = Arc::clone(&e);
            tokio::spawn(async move {
                if every_segment {
                    e.compact_all_segments(TABLE).await
                } else {
                    e.compact_table(TABLE).await
                }
            })
        };
        stops.reached("pre_claim").await;
        let before = e.txn.total_committed_txn_count();
        let inserting = {
            let e = Arc::clone(&e);
            tokio::spawn(async move { e.execute(&insert_sql(TABLE, "late")).await.map(|_| ()) })
        };
        // Committed, its rows reserved in the unsealed segment below the
        // claim, and NOT yet published: its bottom half waits for the batch
        // gate held during Phase 1.
        wait_for(&e, "the insert's commit", |e| {
            e.txn.total_committed_txn_count() > before
        })
        .await;
        let reserved = e.append_totals(TABLE).last().copied().unwrap_or(0);
        let published = e.committed_rows(TABLE, u64::MAX) as u64;
        if published >= reserved {
            wrong.push(format!(
                "{case}: expected unpublished append before claim (published={published}, reserved={reserved})"
            ));
        }
        stops.release("pre_claim");
        let compacted = compacting.await.unwrap();
        let inserted = inserting.await.unwrap();
        crate::engine::statements::set_compaction_park_hook(TABLE, None);
        if compacted.is_err() || inserted.is_err() {
            wrong.push(format!(
                "{case}: compaction {compacted:?}, insert {inserted:?}"
            ));
        }
        titles.extend(["early".to_string(), "late".to_string()]);
        let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
        let mut per_title = vec![ROWS; copies];
        per_title.extend([1, ROWS]);
        let want = (copies * ROWS + 1 + ROWS, per_title);
        let rows = rows_by_title(&e, TABLE, &titles).await;
        if rows != want {
            wrong.push(format!("{case}: running: {rows:?}"));
        }
        crash_copy(dir.path(), crashed.path());
        let reopened = Engine::open_async(crashed.path(), Default::default())
            .await
            .unwrap();
        let rows = rows_by_title(&reopened, TABLE, &titles).await;
        if rows != want {
            wrong.push(format!("{case}: crash copy: {rows:?}"));
        }
        drop(reopened);
        e.flush().await.unwrap();
        let e = Arc::try_unwrap(e).ok().expect("one engine handle");
        drop(e);
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        let rows = rows_by_title(&e, TABLE, &titles).await;
        if rows != want {
            wrong.push(format!("{case}: after a restart: {rows:?}"));
        }
    }
    // Also pin the defensive safety check: an uncommitted direct reservation
    // (`EngineTxn::append` / `reserve_rows`) below the claim fails the pass
    // instead of retiring an unsealed segment without its rows.
    {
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
        for k in 0..3 {
            e.execute(&copy_sql(files.path(), TABLE, &format!("source{k}")))
                .await
                .unwrap();
        }
        e.execute(&format!("INSERT INTO {TABLE} VALUES ('early', 'one row');"))
            .await
            .unwrap();
        let _uncommitted = e.reserve_rows(TABLE, 5, false).await.unwrap();
        let merged = e.compact_segments(TABLE, &[0, 1, 2, 3]).await;
        if !matches!(merged, Err(Error::TxnConflict(_))) {
            wrong.push(format!(
                "uncommitted direct reservation below claim: expected TxnConflict, got {merged:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A checkpoint whose bound falls between an `INSERT` that committed after a
/// compaction's claim (`insert_ts`) and the compaction's own commit
/// (`compact_ts > insert_ts`) still writes the `INSERT`'s segment. Rebased,
/// `append_ts` is `[compact_ts, insert_ts]` (non-monotonic): stopping at the
/// first `stamp > bound` returned `0`, so the checkpoint skipped the `INSERT`
/// while advancing the replay floor past `insert_ts` and losing its rows on a
/// crash.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checkpoint_writes_an_insert_rebased_after_a_newer_compaction() {
    const TABLE: &str = "claim_rebased_cp";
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
    let sources = ["source0", "source1", "source2", "source3"];
    for title in sources {
        e.execute(&copy_sql(files.path(), TABLE, title))
            .await
            .unwrap();
    }
    let stops = Stops::install(TABLE, &["claimed"]);
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    stops.reached("claimed").await;
    // Commit an INSERT after the claim (segment 5 > claim 4), while compaction
    // still holds `batch_gate`: its `insert_ts` will be smaller than the
    // compaction's `compact_ts`.
    let before = e.txn.total_committed_txn_count();
    let inserting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move {
            e.execute(&insert_sql(TABLE, "after_claim"))
                .await
                .map(|_| ())
        })
    };
    wait_for(&e, "the insert's commit", |e| {
        e.txn.total_committed_txn_count() > before
    })
    .await;
    let insert_ts = e.txn.wal_appended_ts();
    // Hold an unpublished commit between `insert_ts` and `compact_ts` so
    // `checkpoint_ts()` (`current_ts()`) stops at `insert_ts` once the insert
    // finishes its bottom half, even after the compaction commits at a higher
    // timestamp.
    let turn = e.txn.reserve_commit_ts();
    let blocker_ts = turn.ts();
    let blocker_txn = e.txn.begin();
    let blocker_ts = e
        .txn
        .commit_at_deferred(blocker_txn, blocker_ts)
        .await
        .unwrap();
    drop(turn);
    let blocker_guard = BottomGuard::new(&e.txn, blocker_ts);
    // Commit a second INSERT into segment 5 between `blocker_ts` and
    // `compact_ts` (`insert_ts < blocker_ts < insert2_ts < compact_ts`):
    // - before checkpoint, neither insert has a block on disk while segment 4
    //   is on disk at `compact_ts`;
    // - after checkpoint at `bound_ts = insert_ts`, segment 4 is on disk at
    //   `compact_ts`, segment 5 is on disk at `insert_ts` (covering
    //   `after_claim` only), and `after_bound` (`insert2_ts < compact_ts`)
    //   lives only in the WAL.
    let before2 = e.txn.total_committed_txn_count();
    let inserting2 = {
        let e = Arc::clone(&e);
        tokio::spawn(async move {
            e.execute(&insert_sql(TABLE, "after_bound"))
                .await
                .map(|_| ())
        })
    };
    wait_for(&e, "second insert commit", |e| {
        e.txn.total_committed_txn_count() > before2
    })
    .await;
    let insert2_ts = e.txn.wal_appended_ts();
    stops.release("claimed");
    // Compaction's `compact_table` finishes cleanly; `inserting` completes its
    // bottom half and returns (its `wait_visible(insert_ts)` is satisfied);
    // `inserting2` finishes its bottom half into `pending_rows` and waits on
    // `wait_visible(insert2_ts)` until `blocker_guard` drops.
    compacting.await.unwrap().expect("the compaction");
    inserting.await.unwrap().expect("the insert");
    wait_for(&e, "second insert buffered", |e| {
        e.committed_rows(TABLE, u64::MAX) >= 6 * ROWS
    })
    .await;
    drop(stops);
    let ts = e.append_ts(TABLE);
    assert_eq!(
        ts.len(),
        3,
        "merged segment then two concurrent inserts: {ts:?}"
    );
    assert!(
        ts[0] > insert2_ts && insert2_ts > blocker_ts && ts[1] == insert_ts && ts[2] == insert2_ts,
        "expected [compact_ts > insert2_ts > blocker_ts > insert_ts], got {ts:?} \
         (insert_ts={insert_ts}, blocker_ts={blocker_ts}, insert2_ts={insert2_ts})"
    );
    assert_eq!(
        e.checkpoint_ts(),
        insert_ts,
        "checkpoint bound must sit at insert_ts (< insert2_ts < compact_ts)"
    );
    assert_eq!(
        e.committed_rows(TABLE, insert_ts),
        5 * ROWS,
        "committed_rows must cover the rebased insert at insert_ts without the newer insert2_ts"
    );
    let titles6 = [
        "source0",
        "source1",
        "source2",
        "source3",
        "after_claim",
        "after_bound",
    ];
    let want6 = (6 * ROWS, vec![ROWS; 6]);
    // Crash BEFORE checkpoint: segment 4 is on disk at compact_ts, while
    // segment 5 (`after_claim` at insert_ts, `after_bound` at insert2_ts)
    // lives only in the WAL. A scalar table floor (= compact_ts) skipped both
    // WAL appends and permanently lost all 198 acknowledged rows.
    let pre_cp_crashed = tempdir().unwrap();
    crash_copy(dir.path(), pre_cp_crashed.path());
    {
        let reopened = Engine::open_async(pre_cp_crashed.path(), Default::default())
            .await
            .unwrap();
        assert_eq!(
            rows_by_title(&reopened, TABLE, &titles6).await,
            want6,
            "crash copy BEFORE checkpoint (insert_ts < insert2_ts < compact_ts on disk)"
        );
    }
    // Bounded checkpoint at `insert_ts`: writes segment 4 (`compact_ts`) and
    // segment 5 (`insert_ts`, `after_claim` only), leaving `after_bound`
    // (`insert2_ts < compact_ts`) in the WAL only.
    e.checkpoint().await.unwrap();
    // What the bounded checkpoint wrote for segment 5: `after_claim` at
    // `insert_ts`, and nothing of `after_bound` (`insert2_ts` is above the bound).
    {
        let qualified = e.qualified_table(TABLE);
        let meta = e
            .storage
            .catalog
            .get_table_by_name(&qualified)
            .unwrap()
            .unwrap();
        let version = e
            .read_block_version(storage::definition::format::BlockId {
                db_id: e.database_id_of(&qualified),
                table_id: meta.id,
                segment_id: 5,
                block_id: 0,
            })
            .expect("the bounded checkpoint wrote segment 5's block");
        let creates: Vec<(u64, i64)> = version
            .created
            .iter()
            .map(|c| (c.create_ts, c.cumulative_row_count))
            .collect();
        assert_eq!(
            creates,
            vec![(insert_ts, ROWS as i64)],
            "segment 5 must hold after_claim at insert_ts only (insert2_ts={insert2_ts})"
        );
    }
    crash_copy(dir.path(), crashed.path());
    drop(blocker_guard);
    inserting2.await.unwrap().expect("the second insert");
    let reopened = Engine::open_async(crashed.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        rows_by_title(&reopened, TABLE, &titles6).await,
        want6,
        "crash copy after bounded checkpoint at insert_ts (must keep after_claim and replay after_bound)"
    );
    drop(reopened);
    e.flush().await.unwrap();
    let e = Arc::try_unwrap(e).ok().expect("one engine handle");
    drop(e);
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        rows_by_title(&e, TABLE, &titles6).await,
        want6,
        "after a clean restart"
    );
}

/// Cleaning up a compacted segment removes its `drop|seg|` catalog marker
/// while the original `INSERT`'s `WalCmd::Append` still sits in the active
/// `wal.log`. On restart, per-segment recovery must derive a missing lower
/// segment's floor from the merged higher segment on disk rather than `0`, so
/// the retired `INSERT` rows are never resurrected alongside the merged copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleanup_after_compaction_does_not_resurrect_retired_rows_on_restart() {
    const TABLE: &str = "claim_cleanup_restart";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!(
        "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    e.execute(&insert_sql(TABLE, "source0")).await.unwrap();
    e.compact_all_segments(TABLE).await.unwrap();
    e.flush().await.unwrap();
    e.cleanup().await.unwrap();
    e.flush().await.unwrap();
    drop(e);

    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        snapshot(&e, TABLE, &["source0"]).await,
        (ROWS, vec![ROWS], vec![(1, ROWS as u64)]),
        "retired segment 0 rows must not be resurrected after CLEANUP + restart"
    );
}

/// A merge of every segment whose passes all find a segment they picked
/// merged by another compaction reports a retryable conflict: the segments it
/// was asked to merge are not one segment. It returned `Ok`, and its caller
/// could not tell. Here every pass meets another merge of the table, run after
/// the pass has begun and before it takes the table's gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_of_every_segment_that_every_pass_finds_merged_reports_a_conflict() {
    const TABLE: &str = "claim_overtaken";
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
    let inside = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let others = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let (e, inside, others) = (Arc::clone(&e), Arc::clone(&inside), Arc::clone(&others));
        crate::engine::statements::set_compaction_park_hook(
            TABLE,
            Some(Box::new(move |at: &str| {
                // The other merge passes the same point; it runs straight on.
                if at != "picked" || inside.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return None;
                }
                let (e, inside, others) =
                    (Arc::clone(&e), Arc::clone(&inside), Arc::clone(&others));
                Some(Box::pin(async move {
                    let merged = e.compact_all_segments(TABLE).await;
                    others.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    inside.store(false, std::sync::atomic::Ordering::SeqCst);
                    merged
                }))
            })),
        );
    }
    let merged = e.compact_all_segments(TABLE).await;
    crate::engine::statements::set_compaction_park_hook(TABLE, None);
    assert!(
        matches!(merged, Err(Error::TxnConflict(_))),
        "the merge of every segment: {merged:?}"
    );
    assert_eq!(
        others.load(std::sync::atomic::Ordering::SeqCst),
        Engine::COMPACT_ATTEMPTS,
        "one other merge per pass"
    );
    assert_eq!(
        rows_by_title(&e, TABLE, &titles).await,
        (4 * ROWS, vec![ROWS; 4])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_checkpoint_of_multi_block_insert_above_claim_replays_tail() {
    const TABLE: &str = "claim_partial_blk_cp";
    const BIG_ROWS: usize = 9000;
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
    let sources = ["source0", "source1", "source2", "source3"];
    for title in sources {
        e.execute(&copy_sql(files.path(), TABLE, title))
            .await
            .unwrap();
    }
    let stops = Stops::install(TABLE, &["claimed"]);
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    stops.reached("claimed").await;

    let values: Vec<String> = (0..BIG_ROWS)
        .map(|i| format!("('after_claim', 'row-{i}')"))
        .collect();
    let big_sql = format!("INSERT INTO {TABLE} VALUES {};", values.join(", "));
    let before = e.txn.total_committed_txn_count();
    let inserting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.execute(&big_sql).await.map(|_| ()) })
    };
    wait_for(&e, "the 9,000-row insert's commit", |e| {
        e.txn.total_committed_txn_count() > before
    })
    .await;
    let insert_ts = e.txn.wal_appended_ts();
    stops.release("claimed");
    compacting.await.unwrap().expect("the compaction");
    inserting.await.unwrap().expect("the 9,000-row insert");
    drop(stops);

    e.write_blocks_bounded_locked(TABLE, insert_ts).unwrap();
    crash_copy(dir.path(), crashed.path());
    let qualified = e.qualified_table(TABLE);
    let db_id = e.database_id_of(&qualified);
    let table_id = e
        .storage
        .catalog
        .get_table_by_name(&qualified)
        .unwrap()
        .unwrap()
        .id;
    let blk0 = crashed
        .path()
        .join("data")
        .join(storage::definition::format::block_dir(
            db_id, table_id, 5, 0,
        ));
    let blk1 = crashed
        .path()
        .join("data")
        .join(storage::definition::format::block_dir(
            db_id, table_id, 5, 1,
        ));
    assert!(
        blk0.join(storage::definition::format::VERSION_FILE)
            .exists(),
        "block 0 should be on disk in the crash copy"
    );
    assert!(
        blk1.join(storage::definition::format::VERSION_FILE)
            .exists(),
        "block 1 should exist before simulating the interrupted checkpoint"
    );
    std::fs::remove_dir_all(&blk1).unwrap();

    let reopened = Engine::open_async(crashed.path(), Default::default())
        .await
        .unwrap();
    let titles5 = ["source0", "source1", "source2", "source3", "after_claim"];
    assert_eq!(
        rows_by_title(&reopened, TABLE, &titles5).await,
        (4 * ROWS + BIG_ROWS, vec![ROWS, ROWS, ROWS, ROWS, BIG_ROWS])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn select_snapshot_pins_retired_blocks_through_compaction_flush_cleanup() {
    const TABLE: &str = "claim_snapshot_lifecycle";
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
    for title in ["source0", "source1", "source2", "source3"] {
        e.execute(&copy_sql(files.path(), TABLE, title))
            .await
            .unwrap();
    }

    // Park after execute_stmt has pinned its READ_TS but before run_select
    // reaches storage. Compaction and reclamation can now finish while this
    // reader still owns its old snapshot.
    let stops = Stops::install(TABLE, &["select_pinned"]);
    let selected = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.execute(&format!("SELECT title FROM {TABLE};")).await })
    };
    stops.reached("select_pinned").await;
    e.compact_table(TABLE).await.unwrap();
    e.flush().await.unwrap();
    e.cleanup().await.unwrap();
    let qualified = e.qualified_table(TABLE);
    let db_id = e.database_id_of(&qualified);
    let table_id = e
        .storage
        .catalog
        .get_table_by_name(&qualified)
        .unwrap()
        .unwrap()
        .id;
    let source_block = dir
        .path()
        .join("data")
        .join(storage::definition::format::block_dir(
            db_id, table_id, 0, 0,
        ));
    assert!(
        source_block.exists(),
        "pinned SELECT must retain retired source blocks"
    );
    stops.release("select_pinned");
    let selected = selected.await.unwrap().unwrap();
    let rows = selected
        .iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .unwrap()
        .rows_text();
    assert_eq!(rows.len(), 4 * ROWS);
    e.cleanup().await.unwrap();
    assert!(
        !source_block.exists(),
        "retired source blocks should reclaim after reader exits"
    );
    drop(stops);
}

/// `INSERT ... SELECT` must keep its source snapshot alive while DELETE,
/// compaction and cleanup retire the blocks the SELECT still needs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn insert_select_snapshot_pins_source_through_compaction_flush_cleanup() {
    const SOURCE: &str = "claim_insert_select_snapshot";
    let dir = tempdir().unwrap();
    let files = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute(&format!(
        "CREATE TABLE {SOURCE} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    for title in ["source0", "source1", "source2", "source3"] {
        e.execute(&copy_sql(files.path(), SOURCE, title))
            .await
            .unwrap();
    }
    e.execute("CREATE TABLE insert_select_dst (value INT);")
        .await
        .unwrap();

    // Park the statement at its source read, delete the matching source rows,
    // then compact and clean up before the SELECT fetches those rows.
    let stops = Stops::install(SOURCE, &["select_pinned"]);
    let inserting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move {
            e.execute(&format!(
                "INSERT INTO insert_select_dst SELECT 7 FROM {SOURCE} WHERE title = 'source0';"
            ))
            .await
        })
    };
    stops.reached("select_pinned").await;
    e.execute(&format!("DELETE FROM {SOURCE} WHERE title = 'source0';"))
        .await
        .unwrap();
    e.compact_table(SOURCE).await.unwrap();
    e.flush().await.unwrap();
    e.cleanup().await.unwrap();
    stops.release("select_pinned");
    assert_eq!(
        inserting.await.unwrap().unwrap(),
        vec![QueryResult::Inserted { count: ROWS }]
    );
    assert_eq!(
        count(&e, "SELECT COUNT(*) FROM insert_select_dst;").await,
        ROWS
    );
    assert_eq!(
        count(
            &e,
            &format!("SELECT COUNT(*) FROM {SOURCE} WHERE title = 'source0';")
        )
        .await,
        0
    );
    drop(stops);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drop_create_waits_for_compaction_owner_of_old_table() {
    const TABLE: &str = "claim_drop_create_owner";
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
    for title in ["source0", "source1", "source2", "source3"] {
        e.execute(&copy_sql(files.path(), TABLE, title))
            .await
            .unwrap();
    }
    let stops = Stops::install(TABLE, &["claimed"]);
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    stops.reached("claimed").await;
    // The catalog and compaction hold the lock; another strong reference
    // proves DROP reached the lock wait before compaction is released.
    let compact_lock = e.compact_lock(TABLE);
    let holders = Arc::strong_count(&compact_lock);
    let replacing = {
        let e = Arc::clone(&e);
        tokio::spawn(async move {
            e.execute(&format!("DROP TABLE {TABLE};")).await.unwrap();
            e.execute(&format!(
                "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
            ))
            .await
            .unwrap();
        })
    };
    wait_for(&e, "DROP at the compaction lock", |_| {
        Arc::strong_count(&compact_lock) > holders || replacing.is_finished()
    })
    .await;
    assert!(
        !replacing.is_finished(),
        "DROP/CREATE should wait for the compaction owner"
    );
    drop(compact_lock);
    stops.release("claimed");
    compacting.await.unwrap().unwrap();
    replacing.await.unwrap();
    assert_eq!(
        count(&e, &format!("SELECT COUNT(*) FROM {TABLE};")).await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_binds_assignments_after_prior_column_drop() {
    const TABLE: &str = "update_drop_history";
    let dir = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute("CREATE TABLE update_drop_history (id INT, obsolete INT, target INT, keep INT);")
        .await
        .unwrap();
    e.execute("INSERT INTO update_drop_history VALUES (1, 20, 30, 40);")
        .await
        .unwrap();
    let stops = Stops::install(TABLE, &["before_history"]);
    let writer = Arc::clone(&e);
    let update = tokio::spawn(async move {
        writer
            .execute("UPDATE update_drop_history SET target = target + 1 WHERE id = 1;")
            .await
    });
    stops.reached("before_history").await;
    e.execute("ALTER TABLE update_drop_history DROP COLUMN obsolete;")
        .await
        .unwrap();
    stops.release("before_history");
    let result = update.await.unwrap().unwrap();
    assert!(matches!(
        result.as_slice(),
        [QueryResult::Updated { count: 1 }]
    ));
    let result = e
        .execute("SELECT target, keep FROM update_drop_history;")
        .await
        .unwrap();
    assert_eq!(result[0].rows_text(), vec![vec!["31", "40"]]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn historical_row_count_scan_does_not_replace_current_live_row_cache() {
    let dir = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute("CREATE TABLE live_count_snapshot (id INT);")
        .await
        .unwrap();
    e.execute("INSERT INTO live_count_snapshot VALUES (1);")
        .await
        .unwrap();
    let old_read_ts = e.txn.current_ts() + 1;
    e.execute("INSERT INTO live_count_snapshot VALUES (2);")
        .await
        .unwrap();
    assert_eq!(e.live_row_count("live_count_snapshot").unwrap(), 2);

    let historical = crate::engine::state::with_read_ts_override_sync(old_read_ts, || {
        e.row_count("live_count_snapshot").unwrap()
    });
    assert_eq!(historical, 1);
    assert_eq!(e.live_row_count("live_count_snapshot").unwrap(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn row_count_scan_does_not_cache_published_rows_before_writer_delta() {
    const TABLE: &str = "live_count_publish_window";
    let dir = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute(&format!("CREATE TABLE {TABLE} (id INT);"))
        .await
        .unwrap();
    e.execute(&format!("INSERT INTO {TABLE} VALUES (1);"))
        .await
        .unwrap();
    assert_eq!(e.live_row_count(TABLE).unwrap(), 1);

    let stops = Stops::install(TABLE, &["after_publish_before_live_rows"]);
    let writer = Arc::clone(&e);
    let insert = tokio::spawn(async move {
        writer
            .execute(&format!("INSERT INTO {TABLE} VALUES (2);"))
            .await
    });
    stops.reached("after_publish_before_live_rows").await;
    // The row is already in the shared pending buffer, but the writer has not
    // applied its incremental live-row delta yet. This scan must not seed 2;
    // doing so would make the writer's following +1 leave a cached count of 3.
    assert_eq!(e.row_count(TABLE).unwrap(), 2);
    assert_eq!(e.live_row_count(TABLE).unwrap(), 1);
    stops.release("after_publish_before_live_rows");
    insert.await.unwrap().unwrap();
    assert_eq!(e.live_row_count(TABLE).unwrap(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_and_update_subquery_and_scan_share_one_snapshot() {
    for is_delete in [true, false] {
        let table = if is_delete {
            "subq_snap_delete"
        } else {
            "subq_snap_update"
        };
        let dir = tempdir().unwrap();
        let e = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        e.execute(&format!("CREATE TABLE {table} (id INT, v INT);"))
            .await
            .unwrap();
        e.execute(&format!("INSERT INTO {table} VALUES (1, 10);"))
            .await
            .unwrap();

        let stops = Stops::install(table, &["subquery"]);
        let sql = if is_delete {
            format!("DELETE FROM {table} WHERE id = (SELECT MAX(id) FROM {table});")
        } else {
            format!("UPDATE {table} SET v = 99 WHERE id = (SELECT MAX(id) FROM {table});")
        };
        let runner = {
            let e = Arc::clone(&e);
            tokio::spawn(async move { e.execute(&sql).await })
        };
        stops.reached("subquery").await;
        e.execute(&format!("UPDATE {table} SET id = 2 WHERE id = 1;"))
            .await
            .unwrap();
        stops.release("subquery");

        let res = runner.await.unwrap().unwrap();
        if is_delete {
            assert!(
                matches!(res.as_slice(), [QueryResult::Deleted { count: 1 }]),
                "DELETE with scalar subquery should delete 1 row, got {res:?}"
            );
            assert_eq!(
                count(&e, &format!("SELECT COUNT(*) FROM {table};")).await,
                0
            );
        } else {
            assert!(
                matches!(res.as_slice(), [QueryResult::Updated { count: 1 }]),
                "UPDATE with scalar subquery should update 1 row, got {res:?}"
            );
            assert_eq!(
                count(
                    &e,
                    &format!("SELECT COUNT(*) FROM {table} WHERE id = 2 AND v = 99;")
                )
                .await,
                1
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_and_update_survive_concurrent_update_and_checkpoint() {
    for (is_delete, indexed, table) in [
        (true, false, "mvcc_cp_del_scan"),
        (true, true, "mvcc_cp_del_idx"),
        (false, false, "mvcc_cp_upd_scan"),
        (false, true, "mvcc_cp_upd_idx"),
    ] {
        let dir = tempdir().unwrap();
        let e = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        e.execute(&format!("CREATE TABLE {table} (id INT, v INT);"))
            .await
            .unwrap();
        if indexed {
            e.execute(&format!("CREATE INDEX idx_{table} ON {table} (id);"))
                .await
                .unwrap();
        }
        e.execute(&format!("INSERT INTO {table} VALUES (1, 10);"))
            .await
            .unwrap();
        e.flush().await.unwrap();

        let stops = Stops::install(table, &["subquery"]);
        let sql = if is_delete {
            format!("DELETE FROM {table} WHERE id = (SELECT MAX(id) FROM {table});")
        } else {
            format!("UPDATE {table} SET v = 99 WHERE id = (SELECT MAX(id) FROM {table});")
        };
        let runner = {
            let e = Arc::clone(&e);
            tokio::spawn(async move { e.execute(&sql).await })
        };
        stops.reached("subquery").await;
        e.execute(&format!("UPDATE {table} SET id = 2 WHERE id = 1;"))
            .await
            .unwrap();
        e.flush().await.unwrap();
        stops.release("subquery");

        let res = runner.await.unwrap().unwrap();
        if is_delete {
            assert!(
                matches!(res.as_slice(), [QueryResult::Deleted { count: 1 }]),
                "{table}: expected Deleted(1), got {res:?}"
            );
            assert_eq!(
                count(&e, &format!("SELECT COUNT(*) FROM {table};")).await,
                0,
                "{table}: row should be deleted"
            );
        } else {
            assert!(
                matches!(res.as_slice(), [QueryResult::Updated { count: 1 }]),
                "{table}: expected Updated(1), got {res:?}"
            );
            assert_eq!(
                count(
                    &e,
                    &format!("SELECT COUNT(*) FROM {table} WHERE id = 2 AND v = 99;")
                )
                .await,
                1,
                "{table}: updated row should carry v = 99"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_and_update_do_not_mutate_future_insert_past_snapshot() {
    let cases = [
        (
            true,
            false,
            false,
            "WHERE id >= (SELECT MIN(id) FROM {t}) AND v = 10",
            "mvcc_fut_del_scan_buf",
        ),
        (
            true,
            false,
            true,
            "WHERE id >= (SELECT MIN(id) FROM {t}) AND v = 10",
            "mvcc_fut_del_scan_flushed",
        ),
        (
            true,
            true,
            false,
            "WHERE id = (SELECT MIN(id) FROM {t})",
            "mvcc_fut_del_idx_buf",
        ),
        (
            true,
            true,
            true,
            "WHERE id = (SELECT MIN(id) FROM {t})",
            "mvcc_fut_del_idx_flushed",
        ),
        (
            false,
            false,
            false,
            "WHERE id >= (SELECT MIN(id) FROM {t}) AND v = 10",
            "mvcc_fut_upd_scan_buf",
        ),
        (
            false,
            false,
            true,
            "WHERE id >= (SELECT MIN(id) FROM {t}) AND v = 10",
            "mvcc_fut_upd_scan_flushed",
        ),
        (
            false,
            true,
            false,
            "WHERE id = (SELECT MIN(id) FROM {t})",
            "mvcc_fut_upd_idx_buf",
        ),
        (
            false,
            true,
            true,
            "WHERE id = (SELECT MIN(id) FROM {t})",
            "mvcc_fut_upd_idx_flushed",
        ),
    ];
    for (is_delete, indexed, flush_future, pred_tpl, table) in cases {
        let dir = tempdir().unwrap();
        let e = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        e.execute(&format!("CREATE TABLE {table} (id INT, v INT);"))
            .await
            .unwrap();
        if indexed {
            e.execute(&format!("CREATE INDEX idx_{table} ON {table} (id);"))
                .await
                .unwrap();
        }
        e.execute(&format!("INSERT INTO {table} VALUES (1, 10);"))
            .await
            .unwrap();

        let stops = Stops::install(table, &["subquery"]);
        let pred = pred_tpl.replace("{t}", table);
        let sql = if is_delete {
            format!("DELETE FROM {table} {pred};")
        } else {
            format!("UPDATE {table} SET v = 99 {pred};")
        };
        let runner = {
            let e = Arc::clone(&e);
            tokio::spawn(async move { e.execute(&sql).await })
        };
        stops.reached("subquery").await;
        // Insert a matching future row (id = 1, v = 10) for `=` and (id = 2, v = 10)
        // for `>= AND v = 10` so any MVCC leak would actually mutate it.
        let future_id = if indexed { 1 } else { 2 };
        e.execute(&format!("INSERT INTO {table} VALUES ({future_id}, 10);"))
            .await
            .unwrap();
        if flush_future {
            e.flush().await.unwrap();
        }
        stops.release("subquery");

        let res = runner.await.unwrap().unwrap();
        if is_delete {
            assert!(
                matches!(res.as_slice(), [QueryResult::Deleted { count: 1 }]),
                "{table}: expected Deleted(1), got {res:?}"
            );
            assert_eq!(
                count(&e, &format!("SELECT COUNT(*) FROM {table};")).await,
                1,
                "{table}: future row must survive"
            );
        } else {
            assert!(
                matches!(res.as_slice(), [QueryResult::Updated { count: 1 }]),
                "{table}: expected Updated(1), got {res:?}"
            );
            assert_eq!(
                count(
                    &e,
                    &format!("SELECT COUNT(*) FROM {table} WHERE id = 1 AND v = 99;")
                )
                .await,
                1,
                "{table}: snapshot row must be updated"
            );
        }
        assert_eq!(
            count(
                &e,
                &format!("SELECT COUNT(*) FROM {table} WHERE id = {future_id} AND v = 10;")
            )
            .await,
            1,
            "{table}: future inserted row must remain untouched"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn append_view_hides_unsettled_open_appends_and_out_of_range_rows() {
    const TABLE: &str = "mvcc_open_append_view";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!("CREATE TABLE {TABLE} (id INT);"))
        .await
        .unwrap();

    // Empty table snapshot must not cover a row inserted later.
    let ts_empty = e.txn.current_ts();
    let view_empty = e.append_view(TABLE, ts_empty).unwrap();
    assert!(!view_empty.covers(0, ts_empty));

    e.execute(&format!("INSERT INTO {TABLE} VALUES (1);"))
        .await
        .unwrap();
    let ts1 = e.txn.current_ts();
    let view_before = e.append_view(TABLE, ts1).unwrap();
    assert!(view_before.covers(0, ts1));
    assert!(!view_before.covers(1, ts1));

    // Reserve a future append (unsettled: append_ts == 0, tracked in open_appends).
    let future_ts = ts1 + 2;
    let range = e.reserve_rows_at(TABLE, 1, false, future_ts).unwrap();
    let view_unsettled = e.append_view(TABLE, ts1).unwrap();
    assert!(view_unsettled.covers(0, ts1));
    assert!(
        !view_unsettled.covers(range.base, ts1),
        "unsettled future append in open_appends must not be visible at ts1"
    );
    e.abandon_append_at(TABLE, range, future_ts);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rebase_appends_preserves_segment_spanning_batch_on_partial_compaction() {
    const TABLE: &str = "claim_rebase_span";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!("CREATE TABLE {TABLE} (id INT);"))
        .await
        .unwrap();
    e.note_append(TABLE, 8292, false, Some(10));
    let layout = vec![(0u32, 8192u64), (1u32, 100u64)];

    let keep_seg0 = e.rebase_appends(
        TABLE,
        &layout,
        &std::collections::HashSet::from([1]),
        100,
        20,
    );
    assert_eq!(keep_seg0.totals, vec![8192, 8292]);
    assert_eq!(keep_seg0.ts, vec![10, 20]);

    let keep_seg1 = e.rebase_appends(
        TABLE,
        &layout,
        &std::collections::HashSet::from([0]),
        8192,
        20,
    );
    assert_eq!(keep_seg1.totals, vec![100, 8292]);
    assert_eq!(keep_seg1.ts, vec![10, 20]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_compaction_rebases_appends_for_reservations_and_checkpoints() {
    const TABLE: &str = "claim_empty_compact";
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
    e.execute(&format!("DELETE FROM {TABLE};")).await.unwrap();
    e.compact_table(TABLE).await.unwrap();
    assert!(
        e.append_totals(TABLE).is_empty(),
        "empty compaction must rebase and drop retired source append totals"
    );

    e.execute(&format!("INSERT INTO {TABLE} VALUES ('r1', 'b1');"))
        .await
        .unwrap();
    let ts1 = e.txn.current_ts();
    e.execute(&format!("INSERT INTO {TABLE} VALUES ('r2', 'b2');"))
        .await
        .unwrap();
    let ts2 = e.txn.current_ts();
    assert!(ts2 > ts1);

    e.write_blocks_bounded_locked(TABLE, ts1).unwrap();
    let qualified = e.qualified_table(TABLE);
    let db_id = e.database_id_of(&qualified);
    let table_id = e
        .storage
        .catalog
        .get_table_by_name(&qualified)
        .unwrap()
        .unwrap()
        .id;
    let seg_id = e.segment_row_counts(TABLE)[0].0;
    let version_path = dir
        .path()
        .join("data")
        .join(storage::definition::format::block_dir(
            db_id, table_id, seg_id, 0,
        ))
        .join(storage::definition::format::VERSION_FILE);
    let version = storage::definition::format::BlockVersionFile::decode(
        &std::fs::read(&version_path).unwrap(),
    )
    .unwrap();
    assert_eq!(
        version.created.len(),
        1,
        "bounded checkpoint at ts1 should write exactly one create batch"
    );
    assert_eq!(
        version.created.get(0).unwrap().create_ts,
        ts1,
        "create_ts must equal ts1, not 0 from stale source append totals"
    );
    assert_eq!(
        version.created.get(0).unwrap().cumulative_row_count,
        1,
        "bounded checkpoint at ts1 should only include r1"
    );
}

async fn setup_four_segments(
    dir: &std::path::Path,
    object_dir: Option<std::path::PathBuf>,
    table: &str,
    titles: &[&str],
) -> Arc<Engine> {
    let files = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(
            dir,
            EngineOptions {
                object_dir,
                ..Default::default()
            },
        )
        .await
        .unwrap(),
    );
    e.execute(&format!(
        "CREATE TABLE {table} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    for title in titles {
        e.execute(&copy_sql(files.path(), table, title))
            .await
            .unwrap();
    }
    e.flush().await.unwrap();
    e
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocks_crash_after_catalog_flush_prunes_uncommitted_state() {
    const TABLE: &str = "claim_blocks_crash";
    let titles = ["source0", "source1", "source2", "source3"];

    for use_object_dir in [false, true] {
        let dir = tempdir().unwrap();
        let objects = tempdir().unwrap();
        let crashed = tempdir().unwrap();
        let crashed_objects = tempdir().unwrap();
        let e = setup_four_segments(
            dir.path(),
            use_object_dir.then(|| objects.path().to_path_buf()),
            TABLE,
            &titles,
        )
        .await;

        let stops = Stops::install(TABLE, &["blocks"]);
        let compacting = {
            let e = Arc::clone(&e);
            tokio::spawn(async move { e.compact_table(TABLE).await })
        };
        stops.reached("blocks").await;
        // Flush RocksDB while parked at "blocks" so uncommitted drop|seg| and
        // catalog|seg| / catalog|blk| entries are durable in the crash copy.
        e.storage.catalog.flush().unwrap();
        crash_copy(dir.path(), crashed.path());
        if use_object_dir {
            crash_copy(objects.path(), crashed_objects.path());
        }
        stops.release("blocks");
        compacting.await.unwrap().expect("live compaction");
        drop(stops);

        let reopened = Engine::open_async(
            crashed.path(),
            EngineOptions {
                object_dir: use_object_dir.then(|| crashed_objects.path().to_path_buf()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            rows_by_title(&reopened, TABLE, &titles).await,
            (4 * ROWS, vec![ROWS; 4]),
            "use_object_dir={use_object_dir}: reopened crash copy must preserve all 4 source segments"
        );
        assert_eq!(
            visible_per_segment(&reopened, TABLE).await,
            vec![
                (0, ROWS as u64),
                (1, ROWS as u64),
                (2, ROWS as u64),
                (3, ROWS as u64)
            ],
            "use_object_dir={use_object_dir}: uncommitted merged segment must be pruned"
        );
        let qualified = reopened.qualified_table(TABLE);
        let db_id = reopened.database_id_of(&qualified);
        let table_id = reopened
            .storage
            .catalog
            .get_table_by_name(&qualified)
            .unwrap()
            .unwrap()
            .id;
        let seg4_del_tag = storage::catalog::catalog_format::catalog_segment_tag_key(
            &db_id.to_string(),
            &table_id.to_string(),
            4,
            "first_delete_ts",
        );
        assert!(
            reopened
                .storage
                .catalog
                .store()
                .get(seg4_del_tag.as_bytes())
                .unwrap()
                .is_none(),
            "use_object_dir={use_object_dir}: uncommitted seg 4 first_delete_ts tag must be pruned"
        );

        reopened
            .execute(&format!(
                "INSERT INTO {TABLE} VALUES ('after_reopen', 'row');"
            ))
            .await
            .unwrap();
        reopened.flush().await.unwrap();
        let crashed2 = tempdir().unwrap();
        let crashed2_objects = tempdir().unwrap();
        crash_copy(crashed.path(), crashed2.path());
        if use_object_dir {
            crash_copy(crashed_objects.path(), crashed2_objects.path());
        }
        drop(reopened);
        let reopened2 = Engine::open_async(
            crashed2.path(),
            EngineOptions {
                object_dir: use_object_dir.then(|| crashed2_objects.path().to_path_buf()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            count(&reopened2, &format!("SELECT COUNT(*) FROM {TABLE};")).await,
            4 * ROWS + 1,
            "use_object_dir={use_object_dir}: post-reopen insert + flush must keep all rows"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_compaction_rollback_restores_live_state_and_indexes() {
    const TABLE: &str = "claim_live_rollback";
    let titles = ["source0", "source1", "source2", "source3"];
    let dir = tempdir().unwrap();
    let e = setup_four_segments(dir.path(), None, TABLE, &titles).await;
    e.execute(&format!("CREATE INDEX idx_{TABLE} ON {TABLE} (title);"))
        .await
        .unwrap();
    e.flush().await.unwrap();
    let before_totals = e.append_totals(TABLE);
    let before_segments = e.segment_row_counts(TABLE);
    let before_idx_segs = e.storage.catalog.store().scan_prefix(b"idx_seg|").unwrap();

    let err_path = dir.path().to_path_buf();
    crate::engine::statements::set_compaction_park_hook(
        TABLE,
        Some(Box::new(move |point: &str| {
            (point == "blocks").then(|| {
                let err_path = err_path.clone();
                Box::pin(async move {
                    Err(Error::io(
                        err_path,
                        std::io::Error::other("injected pre-wal compaction failure"),
                    ))
                }) as crate::engine::statements::ParkedCompaction
            })
        })),
    );
    let err = e.compact_table(TABLE).await;
    crate::engine::statements::set_compaction_park_hook(TABLE, None);
    assert!(err.is_err(), "injected failure at blocks must return Err");

    let qualified = e.qualified_table(TABLE);
    let db_id = e.database_id_of(&qualified);
    let table_id = e
        .storage
        .catalog
        .get_table_by_name(&qualified)
        .unwrap()
        .unwrap()
        .id;
    let seg4 = dir
        .path()
        .join("data")
        .join(format!("db_{db_id}/tbl_{table_id}/seg_4"));
    assert!(
        !seg4.exists(),
        "live compaction rollback must remove uncommitted seg_4 directory"
    );
    assert!(
        e.storage
            .catalog
            .store()
            .scan_prefix(b"drop|seg|")
            .unwrap()
            .is_empty(),
        "live compaction rollback must remove uncommitted drop|seg| entries"
    );
    assert_eq!(
        e.storage.catalog.store().scan_prefix(b"idx_seg|").unwrap(),
        before_idx_segs,
        "live compaction rollback must restore deleted idx_seg| catalog entries"
    );
    assert_eq!(e.append_totals(TABLE), before_totals);
    assert_eq!(e.segment_row_counts(TABLE), before_segments);
    assert_eq!(
        rows_by_title(&e, TABLE, &titles).await,
        (4 * ROWS, vec![ROWS; 4]),
        "live queries after pre-WAL compaction rollback must keep all rows and index answers"
    );
    e.flush().await.unwrap();
    assert_eq!(
        rows_by_title(&e, TABLE, &titles).await,
        (4 * ROWS, vec![ROWS; 4]),
        "subsequent flush after rollback must keep all rows intact"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn later_wal_commit_still_prunes_absent_uncommitted_compaction() {
    const TABLE: &str = "claim_later_wal_prune";
    let titles = ["source0", "source1", "source2", "source3"];
    let dir = tempdir().unwrap();
    let crashed = tempdir().unwrap();
    let e = setup_four_segments(dir.path(), None, TABLE, &titles).await;

    let stops = Stops::install(TABLE, &["blocks"]);
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    stops.reached("blocks").await;
    e.storage.catalog.flush().unwrap();
    let later_ts = e.txn.current_ts() + 50;
    crash_copy(dir.path(), crashed.path());
    stops.release("blocks");
    compacting.await.unwrap().expect("live compaction");
    drop(stops);

    // Append a higher-ts committed WAL entry (e.g. a subsequent Cleanup)
    // directly to the crash copy's WAL so current_ts == later_ts > compact_ts
    // while compact_ts itself is NOT present in the WAL.
    let mut wal = storage::wal::WalManager::open(crashed.path().join("wal").join("wal.log"))
        .await
        .unwrap();
    let entry = storage::WalEntry::new(
        999,
        later_ts,
        vec![storage::WalCmd::Cleanup {
            timestamp: later_ts,
        }],
    );
    wal.append(&entry).await.unwrap();
    wal.sync().await.unwrap();
    drop(wal);

    let reopened = Engine::open_async(crashed.path(), Default::default())
        .await
        .unwrap();
    assert!(
        reopened.txn.current_ts() >= later_ts,
        "later WAL commit should advance current_ts past compact_ts"
    );
    assert_eq!(
        rows_by_title(&reopened, TABLE, &titles).await,
        (4 * ROWS, vec![ROWS; 4]),
        "uncommitted seg_4/drop|seg| below a later WAL commit must still be pruned"
    );
    assert_eq!(
        visible_per_segment(&reopened, TABLE).await,
        vec![
            (0, ROWS as u64),
            (1, ROWS as u64),
            (2, ROWS as u64),
            (3, ROWS as u64)
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_append_reservation_is_released_for_compaction() {
    const TABLE: &str = "claim_abandon_append";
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
    let titles = ["source0", "source1", "source2", "source3"];
    for title in titles {
        e.execute(&copy_sql(files.path(), TABLE, title))
            .await
            .unwrap();
    }
    let before_totals = e.append_totals(TABLE);
    let before_segments = e.segment_row_counts(TABLE);

    let fake_ts1 = e.txn.current_ts() + 10;
    let range1 = e.reserve_rows_at(TABLE, 5, false, fake_ts1).unwrap();
    e.abandon_append_at(TABLE, range1, fake_ts1);
    let fake_ts2 = fake_ts1 + 1;
    let range2 = e.reserve_rows_at(TABLE, 3, true, fake_ts2).unwrap();
    e.abandon_append_at(TABLE, range2, fake_ts2);

    let tkey = e.table_key(TABLE);
    {
        let tables = e.tables.lock().unwrap();
        let entry = tables.get(&tkey).unwrap();
        assert!(
            entry.open_appends.is_empty(),
            "abandoned reservations must not leak in open_appends"
        );
    }
    assert_eq!(e.append_totals(TABLE), before_totals);
    assert_eq!(e.segment_row_counts(TABLE), before_segments);
    assert_eq!(
        e.committed_rows(TABLE, u64::MAX) as u64,
        before_totals.last().copied().unwrap_or(0)
    );

    e.compact_table(TABLE).await.unwrap();
    assert_eq!(
        rows_by_title(&e, TABLE, &titles).await,
        (4 * ROWS, vec![ROWS; 4])
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prune_uncommitted_blocks_propagates_non_notfound_read_errors() {
    use std::os::unix::fs::PermissionsExt;

    const TABLE: &str = "claim_prune_io_err";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!("CREATE TABLE {TABLE} (id INT);"))
        .await
        .unwrap();
    e.execute(&format!("INSERT INTO {TABLE} VALUES (1);"))
        .await
        .unwrap();
    e.flush().await.unwrap();

    let qualified = e.qualified_table(TABLE);
    let db_id = e.database_id_of(&qualified);
    let table_id = e
        .storage
        .catalog
        .get_table_by_name(&qualified)
        .unwrap()
        .unwrap()
        .id;
    let blk_dir = dir
        .path()
        .join("data")
        .join(storage::definition::format::block_dir(
            db_id, table_id, 0, 0,
        ));
    let version_path = blk_dir.join(storage::definition::format::VERSION_FILE);
    assert!(version_path.exists());

    let seg_dir = blk_dir.parent().unwrap();
    let committed = std::collections::HashSet::from([e.txn.current_ts()]);

    // The permission sub-cases need a runner that `chmod 000` actually stops:
    // a privileged one (root in a container) still reads the file, and the
    // probe then says nothing about error propagation, so it is skipped.
    std::fs::set_permissions(&version_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let file_enforced = std::fs::read(&version_path).is_err();
    let res = file_enforced
        .then(|| e.prune_uncommitted_blocks(e.txn.current_ts(), e.txn.current_ts(), &committed));
    std::fs::set_permissions(&version_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    if let Some(res) = res {
        assert!(
            matches!(res, Err(Error::Io { .. })),
            "non-NotFound read error must propagate instead of deleting committed block, got {res:?}"
        );
        assert!(
            blk_dir.exists() && version_path.exists(),
            "committed block must not be deleted on unreadable version file"
        );
    } else {
        eprintln!("skipping the unreadable-file case: the runner bypasses file permissions");
    }

    std::fs::set_permissions(seg_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let dir_enforced = std::fs::read_dir(seg_dir).is_err();
    let dir_res = dir_enforced
        .then(|| e.prune_uncommitted_blocks(e.txn.current_ts(), e.txn.current_ts(), &committed));
    std::fs::set_permissions(seg_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    if let Some(dir_res) = dir_res {
        assert!(
            matches!(dir_res, Err(Error::Io { .. })),
            "non-NotFound read_dir error must propagate, got {dir_res:?}"
        );
    } else {
        eprintln!("skipping the unlistable-directory case: the runner bypasses file permissions");
    }

    // Independent of the runner's privileges: always checked.
    let orig_version = std::fs::read(&version_path).unwrap();
    std::fs::write(&version_path, b"corrupt-version").unwrap();
    let corrupt_res =
        e.prune_uncommitted_blocks(e.txn.current_ts(), e.txn.current_ts(), &committed);
    std::fs::write(&version_path, orig_version).unwrap();
    assert!(
        matches!(corrupt_res, Err(Error::Storage(_))),
        "corrupt block version file must error instead of deleting committed block, got {corrupt_res:?}"
    );
    assert!(
        blk_dir.exists() && version_path.exists(),
        "committed block must survive a corrupt-version decode error"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_block_compaction_stamps_all_blocks_with_compact_ts_and_prunes_on_crash() {
    const TABLE: &str = "claim_multi_blk_compact";
    const PER_SEG: usize = 2200;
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
    let titles = ["seg0", "seg1", "seg2", "seg3"];
    for title in titles {
        let path = files.path().join(format!("{title}.csv"));
        let mut csv = String::with_capacity(PER_SEG * 20);
        for i in 0..PER_SEG {
            csv.push_str(&format!("{title},row-{i}\n"));
        }
        std::fs::write(&path, csv).unwrap();
        e.execute(&format!(
            "COPY {TABLE} FROM '{}' WITH (FORMAT CSV);",
            path.display()
        ))
        .await
        .unwrap();
    }
    e.flush().await.unwrap();

    let stops = Stops::install(TABLE, &["blocks"]);
    let compacting = {
        let e = Arc::clone(&e);
        tokio::spawn(async move { e.compact_table(TABLE).await })
    };
    stops.reached("blocks").await;
    e.storage.catalog.flush().unwrap();

    let qualified = e.qualified_table(TABLE);
    let db_id = e.database_id_of(&qualified);
    let table_id = e
        .storage
        .catalog
        .get_table_by_name(&qualified)
        .unwrap()
        .unwrap()
        .id;
    let blk0_ver = dir
        .path()
        .join("data")
        .join(storage::definition::format::block_dir(
            db_id, table_id, 4, 0,
        ))
        .join(storage::definition::format::VERSION_FILE);
    let blk1_ver = dir
        .path()
        .join("data")
        .join(storage::definition::format::block_dir(
            db_id, table_id, 4, 1,
        ))
        .join(storage::definition::format::VERSION_FILE);
    let v0 =
        storage::definition::format::BlockVersionFile::decode(&std::fs::read(&blk0_ver).unwrap())
            .unwrap();
    let v1 =
        storage::definition::format::BlockVersionFile::decode(&std::fs::read(&blk1_ver).unwrap())
            .unwrap();
    let ts0 = v0.created.get(0).unwrap().create_ts;
    let ts1 = v1.created.get(0).unwrap().create_ts;
    assert!(
        ts0 > 0,
        "blk_0 must carry compact_ts, not CPP_MIRROR_TS (0)"
    );
    assert_eq!(
        ts0, ts1,
        "blk_0 and blk_1 of merged segment must share compact_ts"
    );

    crash_copy(dir.path(), crashed.path());
    stops.release("blocks");
    compacting
        .await
        .unwrap()
        .expect("live multi-block compaction");
    drop(stops);

    let reopened = Engine::open_async(crashed.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        count(&reopened, &format!("SELECT COUNT(*) FROM {TABLE};")).await,
        4 * PER_SEG,
        "crash at blocks on >8192-row compaction must prune blk_0 and blk_1 without duplicating rows"
    );
    let crashed_seg4 = crashed
        .path()
        .join("data")
        .join(format!("db_{db_id}/tbl_{table_id}/seg_4"));
    assert!(
        !crashed_seg4.exists(),
        "uncommitted multi-block seg_4 must be pruned on reopen"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn append_view_handles_out_of_order_copy_and_insert_segments() {
    const TABLE: &str = "mvcc_copy_insert_seg_order";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!("CREATE TABLE {TABLE} (id INT);"))
        .await
        .unwrap();
    e.execute(&format!("INSERT INTO {TABLE} VALUES (1);"))
        .await
        .unwrap();
    let ts0 = e.txn.current_ts();

    // Stage a COPY claiming seg_1 (uncommitted) while a concurrent INSERT allocates seg_2.
    let cursor = e.begin_import(TABLE).await.unwrap();
    assert_eq!(cursor.segment, 1);
    let (_copy_range, _cursor) = e.reserve_import_rows(TABLE, 99, cursor);

    e.execute(&format!("INSERT INTO {TABLE} VALUES (2);"))
        .await
        .unwrap();
    let ts_insert = e.txn.current_ts();
    assert!(ts_insert > ts0);

    let seg2_row = 2usize << 32;
    let seg1_row = 1usize << 32;
    let view = e.append_view(TABLE, ts_insert).unwrap();
    assert!(
        view.covers(seg2_row, ts_insert),
        "committed INSERT in seg_2 must stay visible while COPY stages seg_1"
    );
    assert!(
        !view.covers(seg1_row, ts_insert),
        "uncommitted staged COPY segment seg_1 must not be visible"
    );

    // Simulate COPY committing at a later timestamp ts_copy > ts_insert.
    let ts_copy = ts_insert + 2;
    {
        let tkey = e.table_key(TABLE);
        let mut tables = e.tables.lock().unwrap();
        std::sync::Arc::make_mut(&mut tables.entry(tkey).or_default().seg_appends)
            .insert(1, vec![(0, 99, ts_copy)]);
    }
    let view_after = e.append_view(TABLE, ts_insert).unwrap();
    assert!(
        view_after.covers(seg2_row, ts_insert),
        "reader at ts_insert must still see seg_2 after COPY commits seg_1 at ts_copy"
    );
    assert!(
        !view_after.covers(seg1_row, ts_insert),
        "reader at ts_insert must not see future COPY rows in seg_1"
    );
    let view_latest = e.append_view(TABLE, ts_copy).unwrap();
    assert!(view_latest.covers(seg1_row, ts_copy));
    assert!(view_latest.covers(seg2_row, ts_copy));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_import_segments_clears_aborted_import_so_checkpoints_succeed() {
    const TABLE: &str = "claim_abort_import_seg";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!("CREATE TABLE {TABLE} (id INT);"))
        .await
        .unwrap();
    e.execute(&format!("INSERT INTO {TABLE} VALUES (1);"))
        .await
        .unwrap();
    let before_segments = e.segment_row_counts(TABLE);

    let opened = e.begin_import(TABLE).await.unwrap();
    let seg = opened.segment;
    let _ = e.reserve_import_rows(TABLE, 50, opened);
    e.rollback_import_segments(TABLE, &[seg]);

    assert_eq!(e.segment_row_counts(TABLE), before_segments);
    let next_opened = e.begin_import(TABLE).await.unwrap();
    assert!(
        next_opened.segment > seg,
        "next COPY must not reuse rolled-back segment {seg}, got {}",
        next_opened.segment
    );
    e.rollback_import_segments(TABLE, &[next_opened.segment]);
    e.flush().await.unwrap();
    e.execute(&format!("INSERT INTO {TABLE} VALUES (2);"))
        .await
        .unwrap();
    e.flush().await.unwrap();
    assert_eq!(
        count(&e, &format!("SELECT COUNT(*) FROM {TABLE};")).await,
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prune_catalog_entries_for_ts_deletes_orphaned_frf_without_catalog_blk() {
    const TABLE: &str = "claim_orphan_frf";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!("CREATE TABLE {TABLE} (id INT);"))
        .await
        .unwrap();
    let qualified = e.qualified_table(TABLE);
    let db_id = e.database_id_of(&qualified);
    let table_id = e
        .storage
        .catalog
        .get_table_by_name(&qualified)
        .unwrap()
        .unwrap()
        .id;
    let store = e.storage.catalog.store();
    let blk_frf = format!("blk|{db_id}|{table_id}|4|0|fast_rough_filter");
    let seg_frf = storage::catalog::catalog_format::catalog_segment_tag_key(
        &db_id.to_string(),
        &table_id.to_string(),
        4,
        "fast_rough_filter",
    );
    store.put(blk_frf.as_bytes(), b"stale-frf").unwrap();
    store.put(seg_frf.as_bytes(), b"stale-seg-frf").unwrap();

    e.prune_catalog_entries_for_ts(Some((db_id, table_id, 4)), |ts| ts == 999)
        .unwrap();

    assert!(store.get(blk_frf.as_bytes()).unwrap().is_none());
    assert!(store.get(seg_frf.as_bytes()).unwrap().is_none());
}

/// A statement that reads below a compaction that has not published yet gets
/// merged ids from the full-text cache (it is moved onto them in place), so a
/// fetch must resolve those rows as the source rows it saw - and still hide
/// the ones its snapshot predates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_below_an_unpublished_compaction_fetches_the_moved_rows() {
    const TABLE: &str = "claim_moved_fetch";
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
    e.execute(&format!(
        "CREATE INDEX {TABLE}_body ON {TABLE} (body) USING FULLTEXT;"
    ))
    .await
    .unwrap();
    let titles = ["source0", "source1", "source2", "source3"];
    let mut before_last = 0;
    for title in titles {
        before_last = e.txn.current_ts();
        e.execute(&copy_sql(files.path(), TABLE, title))
            .await
            .unwrap();
    }
    let top3 = format!("SELECT title FROM {TABLE} SEARCH MATCH TEXT (body, 'row', 3);");
    let last = format!("SELECT title FROM {TABLE} SEARCH MATCH TEXT (body, 'source3', 200);");
    let earlier = format!("SELECT title FROM {TABLE} SEARCH MATCH TEXT (body, 'source2', 200);");
    let rows = |results: Vec<QueryResult>| -> usize {
        results
            .iter()
            .find(|r| matches!(r, QueryResult::Rows { .. }))
            .map(|r| r.rows_text().len())
            .unwrap_or(0)
    };
    // The cache exists before the merge, so the merge moves it.
    assert_eq!(rows(e.execute(&top3).await.unwrap()), 3);
    let seen: Arc<std::sync::Mutex<Option<(usize, usize, usize)>>> = Default::default();
    {
        let (e, seen) = (Arc::clone(&e), Arc::clone(&seen));
        let (top3, last, earlier) = (top3.clone(), last.clone(), earlier.clone());
        crate::engine::statements::set_compaction_park_hook(
            TABLE,
            Some(Box::new(move |at: &str| {
                if at != "committed" {
                    return None;
                }
                let (e, seen) = (Arc::clone(&e), Arc::clone(&seen));
                let (top3, last, earlier) = (top3.clone(), last.clone(), earlier.clone());
                Some(Box::pin(async move {
                    // A reader at the current snapshot sees every source row.
                    let now = rows(e.execute(&top3).await?);
                    // A reader whose snapshot predates the last COPY must not
                    // see its rows through the merged ids.
                    let old_last = crate::engine::state::with_read_ts_override_async(
                        before_last,
                        e.execute(&last),
                    )
                    .await?;
                    let old_earlier = crate::engine::state::with_read_ts_override_async(
                        before_last,
                        e.execute(&earlier),
                    )
                    .await?;
                    *seen.lock().unwrap() = Some((now, rows(old_last), rows(old_earlier)));
                    Ok(())
                }))
            })),
        );
    }
    let merged = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        e.compact_all_segments(TABLE),
    )
    .await
    .expect("the compaction finished");
    crate::engine::statements::set_compaction_park_hook(TABLE, None);
    merged.unwrap();
    let (now, old_last, old_earlier) = seen.lock().unwrap().expect("the hook ran");
    assert_eq!(
        now, 3,
        "the top-3 below the compaction were rows the merge moved"
    );
    assert_eq!(old_last, 0, "a snapshot before the last COPY saw its rows");
    assert_eq!(
        old_earlier, ROWS,
        "a snapshot before the last COPY lost older rows"
    );
    assert_eq!(rows(e.execute(&top3).await.unwrap()), 3, "after the merge");
}

/// A committed `INSERT` whose rows only reached the WAL sits in a segment with
/// no block on disk, below a segment a later `COPY` (or compaction) wrote at a
/// newer ts. Recovery must replay it: only a retirement record says a missing
/// segment's rows moved, and the higher segment's floor is not one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wal_only_insert_below_a_newer_segment_is_replayed_after_a_crash() {
    const TABLE: &str = "claim_absent_lower";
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
    // Two segments on disk.
    e.execute(&copy_sql(files.path(), TABLE, "source0"))
        .await
        .unwrap();
    e.execute(&copy_sql(files.path(), TABLE, "source1"))
        .await
        .unwrap();
    e.flush().await.unwrap();
    // The WAL-only write: below every segment the next statements open.
    e.execute(&insert_sql(TABLE, "inserted")).await.unwrap();
    let inserted_segments: Vec<u32> = e
        .segment_row_counts(TABLE)
        .into_iter()
        .map(|(segment, _)| segment)
        .collect();
    e.execute(&copy_sql(files.path(), TABLE, "source2"))
        .await
        .unwrap();
    let crashed = tempdir().unwrap();
    crash_copy(dir.path(), crashed.path());
    let titles = ["source0", "source1", "inserted", "source2"];
    let want = (4 * ROWS, vec![ROWS; 4]);
    assert_eq!(
        rows_by_title(&e, TABLE, &titles).await,
        want,
        "before the crash"
    );
    drop(e);
    let reopened = Engine::open_async(crashed.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        rows_by_title(&reopened, TABLE, &titles).await,
        want,
        "the crash copy lost the WAL-only insert (segments {inserted_segments:?})"
    );
}

/// The other half of the rule: `Cleanup` removes a retired segment's marker,
/// and the record it keeps instead is what stops a restart from replaying the
/// original `INSERT` next to its merged copy - even when no checkpoint follows
/// the cleanup and the record is the only evidence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleanup_keeps_a_retirement_record_for_the_segments_it_removes() {
    const TABLE: &str = "claim_retired_record";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!(
        "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    e.execute(&insert_sql(TABLE, "source0")).await.unwrap();
    e.compact_all_segments(TABLE).await.unwrap();
    e.flush().await.unwrap();
    e.cleanup().await.unwrap();
    let meta = e
        .storage
        .catalog
        .get_table_by_name(&e.qualified_table(TABLE))
        .unwrap()
        .unwrap();
    let db_id = e.database_id_of(&e.qualified_table(TABLE)).to_string();
    let table_id = meta.id.to_string();
    assert!(
        e.storage
            .catalog
            .dropped_segments(&db_id, &table_id)
            .unwrap()
            .is_empty(),
        "cleanup removed the marker"
    );
    assert_eq!(
        e.retired_segments(&db_id, &table_id).unwrap(),
        vec![0],
        "cleanup kept the retirement record"
    );
    // A new segment never reuses the retired id.
    assert!(e.next_segment_id(TABLE) > 1);
    let crashed = tempdir().unwrap();
    crash_copy(dir.path(), crashed.path());
    drop(e);
    let e = Engine::open_async(crashed.path(), Default::default())
        .await
        .unwrap();
    // Prove the `retired|seg|` record itself survived the crash in SST (not
    // merely a stale pre-cleanup `drop|seg|` marker).
    assert!(
        e.storage
            .catalog
            .dropped_segments(&db_id, &table_id)
            .unwrap()
            .is_empty(),
        "reopened crash copy must not still carry the deleted drop|seg| marker"
    );
    assert_eq!(
        e.retired_segments(&db_id, &table_id).unwrap(),
        vec![0],
        "reopened crash copy must retain the flushed retired|seg| record"
    );
    assert_eq!(
        snapshot(&e, TABLE, &["source0"]).await,
        (ROWS, vec![ROWS], vec![(1, ROWS as u64)]),
        "the retired rows came back next to their merged copy"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_columns_batch_for_rows_skips_future_and_dead_hits() {
    const TABLE: &str = "claim_batch_rows_mvcc";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!("CREATE TABLE {TABLE} (id INT, body VARCHAR);"))
        .await
        .unwrap();
    e.execute(&format!(
        "INSERT INTO {TABLE} VALUES (1, 'one'), (2, 'two');"
    ))
    .await
    .unwrap();
    e.flush().await.unwrap();
    e.execute(&format!("DELETE FROM {TABLE} WHERE id = 2;"))
        .await
        .unwrap();
    let read_ts = e.txn.current_ts();
    // Insert a future row (seq 2) after `read_ts`.
    e.execute(&format!("INSERT INTO {TABLE} VALUES (3, 'three');"))
        .await
        .unwrap();
    crate::engine::state::with_read_ts_override_async(read_ts, async {
        // Ask for visible row 0, deleted row 1, and future row 2.
        let batch = e
            .read_columns_batch_for_rows(TABLE, &[0, 1], &[0, 1, 2])
            .expect("batch returned");
        assert_eq!(
            batch.len(),
            1,
            "dead and future index hits must be skipped instead of emitting NULL phantom rows"
        );
        assert_eq!(batch.data[0].value_at(0), expression::Value::Int(1));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_import_preserves_concurrent_settled_stamp() {
    const TABLE: &str = "claim_undo_import_stamp";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!(
        "CREATE TABLE {TABLE} (title VARCHAR, body VARCHAR);"
    ))
    .await
    .unwrap();
    e.execute(&insert_sql(TABLE, "base")).await.unwrap();
    let tkey = e.table_key(TABLE);
    // Simulate a concurrent UPDATE that reserved an unsettled append record
    // before the COPY snapshotted its undo state, then settled its stamp
    // while the COPY's WAL write was in flight.
    let update_rec = e.note_append(TABLE, 5, false, None);
    let undo = {
        let tables = e.tables.lock().unwrap();
        tables.get(&tkey).unwrap().import_undo(&[7])
    };
    let copy_rec = e.note_append(TABLE, 10, true, None);
    {
        let mut tables = e.tables.lock().unwrap();
        let entry = tables.entry(tkey.clone()).or_default();
        Arc::make_mut(&mut entry.seg_appends).insert(7, vec![(0, 10, 99)]);
    }
    let update_ts = e.txn.current_ts() + 10;
    e.settle_append_at(TABLE, update_rec, update_ts);
    {
        let mut tables = e.tables.lock().unwrap();
        tables
            .get_mut(&tkey)
            .unwrap()
            .undo_import(undo, &[copy_rec]);
    }
    let stamps = e.append_ts(TABLE);
    assert_eq!(
        stamps.get(update_rec).copied(),
        Some(update_ts),
        "COPY rollback must not revert a concurrent UPDATE's settled stamp"
    );
    assert_eq!(stamps.len(), update_rec + 1);
    let tables = e.tables.lock().unwrap();
    assert!(!tables.get(&tkey).unwrap().seg_appends.contains_key(&7));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn block_cursor_refreshes_on_slot_past_cached_extent() {
    const TABLE: &str = "claim_cursor_extent";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute(&format!("CREATE TABLE {TABLE} (id INT, body VARCHAR);"))
        .await
        .unwrap();
    let mut sql = format!("INSERT INTO {TABLE} VALUES ");
    for i in 0..64 {
        if i > 0 {
            sql.push(',');
        }
        sql.push_str(&format!("({i}, 'row-{i}')"));
    }
    sql.push(';');
    e.execute(&sql).await.unwrap();
    e.flush().await.unwrap();
    // Insert slot 64 (buffered) and read at a snapshot that includes it.
    e.execute(&format!("INSERT INTO {TABLE} VALUES (64, 'row-64');"))
        .await
        .unwrap();
    let read_ts = e.txn.current_ts();
    // Insert slot 65 AFTER `read_ts` so we also verify future slots stay hidden.
    e.execute(&format!("INSERT INTO {TABLE} VALUES (65, 'row-65');"))
        .await
        .unwrap();
    crate::engine::state::with_read_ts_override_async(read_ts, async {
        // First batch caches block (0, 0) while its on-disk extent is only 64.
        let mut cursor = e.block_cursor(TABLE).unwrap();
        let batch1 = cursor.rows(&[0, 1]).unwrap();
        assert_eq!(batch1.len(), 2);
        // Checkpoint extends block (0, 0) on disk to 66 rows and clears the buffer.
        e.flush().await.unwrap();
        // Second batch asks for slot 64 (committed at `read_ts`, past the
        // cached 64-row extent) and slot 65 (committed after `read_ts`).
        let batch2 = cursor.rows(&[64, 65]).unwrap();
        assert_eq!(
            batch2.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            vec![64],
            "cursor must refresh to see slot 64 while still hiding future slot 65"
        );
        // Point lookup on a fresh cursor with a stale block mapping also refreshes.
        let mut cursor2 = e.block_cursor(TABLE).unwrap();
        assert!(cursor2.row(64).unwrap().is_some());
        assert!(cursor2.row(65).unwrap().is_none());
    })
    .await;
}

/// Upgrade regression: older engines removed `drop|seg|` on `CLEANUP` without
/// writing `retired|seg|`. Reopening a directory whose checkpoint covers the
/// compaction and whose retained WAL still carries the original `Append` and
/// `Compact` records must recover retirement evidence from `Compact` instead of
/// replaying the retired segment alongside the merged segment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_cleanup_without_retired_marker_does_not_replay_compacted_segment() {
    const TABLE: &str = "legacy_cleanup_upgrade";
    let dir = tempdir().unwrap();
    {
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.execute(&format!("CREATE TABLE {TABLE} (id INT, body VARCHAR);"))
            .await
            .unwrap();
        // Put id=100 in seg 0, then create three more sealed segments so
        // `COMPACT` merges segments 0..=3 into segment 4.
        e.execute(&format!("INSERT INTO {TABLE} VALUES (100, 's0');"))
            .await
            .unwrap();
        e.flush().await.unwrap();
        for (i, seg) in [(200, 1u32), (300, 2u32), (400, 3u32)] {
            let csv = dir.path().join(format!("seg_{seg}.csv"));
            std::fs::write(&csv, format!("{i},s{seg}\n")).unwrap();
            e.execute(&format!(
                "COPY {TABLE} FROM '{}' WITH (DELIMITER ',');",
                csv.display()
            ))
            .await
            .unwrap();
        }
        e.compact_all_segments(TABLE).await.unwrap();
        assert_eq!(
            visible_per_segment(&e, TABLE).await,
            vec![(4, 4)],
            "compaction must merge segments 0..=3 into segment 4"
        );
        e.flush().await.unwrap();
    }
    // Reopen before `CLEANUP` so `mirrored_ts` resets to 0 and `CLEANUP`
    // retains the sealed WAL segments containing both the original `Append`
    // (seg 0) and `Compact` (deprecating seg 0 -> merged seg 4), matching the
    // real upgrade scenario (`restart -> CLEANUP + checkpoint`).
    {
        let e = Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap();
        e.cleanup().await.unwrap();
        e.flush().await.unwrap();

        // Simulate the older binary's `CLEANUP`: remove both `drop|seg|` and
        // `retired|seg|` markers from the catalog KV store while leaving the
        // merged segment on disk and the retained WAL intact.
        let store = e.storage.catalog.store();
        for prefix in ["drop|seg|", "retired|seg|"] {
            for (k, _) in store.scan_prefix(prefix.as_bytes()).unwrap() {
                store.delete(&k).unwrap();
            }
        }
        store.flush().unwrap();
        let meta = e
            .storage
            .catalog
            .get_table_by_name(&e.qualified_table(TABLE))
            .unwrap()
            .unwrap();
        let db_id = e.database_id_of(&e.qualified_table(TABLE)).to_string();
        assert!(e
            .storage
            .catalog
            .dropped_segments(&db_id, &meta.id.to_string())
            .unwrap()
            .is_empty());
        assert!(e
            .retired_segments(&db_id, &meta.id.to_string())
            .unwrap()
            .is_empty());
    }

    // Prove the retained WAL genuinely still holds both `Append` on seg 0 and
    // `Compact` deprecating seg 0 — otherwise reopening could pass trivially.
    let wal_dir = dir.path().join("wal");
    let mut saw_seg0_append = false;
    let mut saw_seg0_compact = false;
    for entry in std::fs::read_dir(&wal_dir).unwrap() {
        let path = entry.unwrap().path();
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("wal.log"))
        {
            continue;
        }
        let mut iter = storage::wal::wal_entry::WalEntryIterator::make(&path, false)
            .await
            .unwrap();
        while iter.has_next() {
            let Some(we) = iter.next() else {
                break;
            };
            for cmd in &we.cmds {
                match cmd {
                    storage::WalCmd::Append {
                        table_name,
                        row_ranges,
                        ..
                    } if table_name == TABLE
                        && row_ranges.iter().any(|(r, _)| r.segment_id == 0) =>
                    {
                        saw_seg0_append = true;
                    }
                    storage::WalCmd::Compact {
                        table_name,
                        deprecated_segment_ids,
                        ..
                    } if table_name == TABLE && deprecated_segment_ids.contains(&0) => {
                        saw_seg0_compact = true;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(
        saw_seg0_append && saw_seg0_compact,
        "retained WAL must contain both seg 0 Append ({saw_seg0_append}) and Compact ({saw_seg0_compact})"
    );

    let reopened = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    assert_eq!(
        visible_per_segment(&reopened, TABLE).await,
        vec![(4, 4)],
        "only merged seg 4 must be visible after reopening legacy CLEANUP state"
    );
    let count = reopened
        .execute(&format!("SELECT COUNT(*) FROM {TABLE};"))
        .await
        .unwrap()
        .into_iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .map(|r| r.rows_text()[0][0].clone())
        .unwrap();
    assert_eq!(
        count, "4",
        "retired seg 0 must not replay beside merged seg 4"
    );
    let id100_count = reopened
        .execute(&format!("SELECT COUNT(*) FROM {TABLE} WHERE id = 100;"))
        .await
        .unwrap()
        .into_iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .map(|r| r.rows_text()[0][0].clone())
        .unwrap();
    assert_eq!(
        id100_count, "1",
        "id=100 must appear once (only in the merged segment)"
    );
}

/// Cancelling `RENAME TABLE` after `apply_split` has applied the catalog rename
/// but while `flush_after_commit` is still awaiting WAL fsync must keep the
/// moved `TableEntry` (and its buffered rows) under the new table name.
#[cfg(debug_assertions)] // The txn dependency's WAL pause hook is debug-only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_table_cancelled_during_wal_fsync_keeps_buffered_rows() {
    let dir = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.txn.set_wal_flush(txn::WalFlush::FlushAtOnce);
    e.execute("CREATE TABLE ren_src (id INT, body VARCHAR);")
        .await
        .unwrap();
    // Buffered rows only (no flush), so they live solely in `TableEntry::pending_rows`.
    e.execute("INSERT INTO ren_src VALUES (1, 'a'), (2, 'b'), (3, 'c');")
        .await
        .unwrap();

    // Pause WAL fsync so `RENAME TABLE` commits its catalog batch via
    // `apply_split` and then suspends inside `flush_after_commit`.
    let pause = e.txn.pause_wal_sync_for_test();
    let e_task = Arc::clone(&e);
    let rename_task = tokio::spawn(async move {
        e_task
            .execute("ALTER TABLE ren_src RENAME TO ren_dst;")
            .await
    });

    // Wait until the catalog already resolves `ren_dst` (meaning `apply_split`
    // ran while `flush_after_commit` is blocked by `pause`).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if e.storage
            .catalog
            .get_table_by_name("default_db.ren_dst")
            .unwrap()
            .is_some()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for rename catalog commit"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        !rename_task.is_finished(),
        "rename must still be suspended awaiting WAL fsync"
    );

    // Cancel the future in the post-apply_split / pre-fsync window, then release sync.
    rename_task.abort();
    let _ = rename_task.await;
    drop(pause);

    // All three buffered rows must remain readable under `ren_dst`.
    let count = e
        .execute("SELECT COUNT(*) FROM ren_dst;")
        .await
        .unwrap()
        .into_iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .map(|r| r.rows_text()[0][0].clone())
        .unwrap();
    assert_eq!(
        count, "3",
        "buffered rows must not vanish after fsync cancellation"
    );
    assert!(e
        .storage
        .catalog
        .get_table_by_name("default_db.ren_src")
        .unwrap()
        .is_none());
}

/// Concurrent `RENAME A TO target` and `RENAME B TO target` must serialize
/// under `ddl_lock`: exactly one succeeds, and the loser must not overwrite or
/// remove the winner's moved `TableEntry`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_renames_to_same_target_do_not_overwrite_buffered_entry() {
    let dir = tempdir().unwrap();
    let e = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute("CREATE TABLE ren_a (id INT);").await.unwrap();
    e.execute("CREATE TABLE ren_b (id INT);").await.unwrap();
    e.execute("INSERT INTO ren_a VALUES (1), (2), (3);")
        .await
        .unwrap();
    e.execute("INSERT INTO ren_b VALUES (10), (20);")
        .await
        .unwrap();

    let (r_a, r_b) = tokio::join!(
        e.execute("ALTER TABLE ren_a RENAME TO ren_target;"),
        e.execute("ALTER TABLE ren_b RENAME TO ren_target;"),
    );
    assert!(
        r_a.is_ok() ^ r_b.is_ok(),
        "exactly one concurrent rename must succeed: r_a={r_a:?}, r_b={r_b:?}"
    );
    let (expected_target, survivor, expected_survivor) = if r_a.is_ok() {
        ("3", "ren_b", "2")
    } else {
        ("2", "ren_a", "3")
    };
    let target_count = e
        .execute("SELECT COUNT(*) FROM ren_target;")
        .await
        .unwrap()
        .into_iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .map(|r| r.rows_text()[0][0].clone())
        .unwrap();
    assert_eq!(target_count, expected_target);
    let survivor_count = e
        .execute(&format!("SELECT COUNT(*) FROM {survivor};"))
        .await
        .unwrap()
        .into_iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .map(|r| r.rows_text()[0][0].clone())
        .unwrap();
    assert_eq!(survivor_count, expected_survivor);
}

/// Reloading the shared PLAID index cache (`multivector_index_by_id`) under a
/// caller's older `READ_TS` after a capacity dump invalidated `entry.mv` must
/// still index newer published rows rather than caching a partial index with
/// `scanned_rows = live_rows`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plaid_reload_under_older_read_ts_preserves_newer_published_batch() {
    const TABLE: &str = "plaid_stale_read_ts";
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.set_memindex_capacity(48);
    e.execute(&format!(
        "CREATE TABLE {TABLE} (id INT, tb TENSOR(FLOAT, 4));"
    ))
    .await
    .unwrap();
    e.execute(&format!(
        "CREATE INDEX idx_plaid ON {TABLE} (tb) USING PLAID WITH (nbits = 2);"
    ))
    .await
    .unwrap();

    let make_vec = |id: usize| -> (f32, f32, f32, f32) {
        let a = ((id % 17) as f32 + 1.0) / 17.0;
        let b = (((id / 17) % 17) as f32 + 1.0) / 17.0;
        let c = (((id * 3) % 19) as f32 + 1.0) / 19.0;
        let d = (((id * 7) % 23) as f32 + 1.0) / 23.0;
        let norm = (a * a + b * b + c * c + d * d).sqrt();
        (a / norm, b / norm, c / norm, d / norm)
    };
    let make_insert = |start: usize, count: usize| {
        let mut sql = format!("INSERT INTO {TABLE} VALUES ");
        for k in 0..count {
            if k > 0 {
                sql.push(',');
            }
            let id = start + k;
            let (a, b, c, d) = make_vec(id);
            sql.push_str(&format!(
                "({id}, [[{a:.4}, {b:.4}, {c:.4}, {d:.4}], [{d:.4}, {c:.4}, {b:.4}, {a:.4}]])"
            ));
        }
        sql.push(';');
        sql
    };

    // Batch 1 triggers the first PLAID dump (`chunk_0` covers rows 0..48).
    e.execute(&make_insert(0, 48)).await.unwrap();
    let stale_read_ts = e.txn.current_ts();

    // Batch 2 commits above `stale_read_ts`. Invalidate `entry.mv` and reload
    // the shared cache under `stale_read_ts` (the concurrent writer window).
    e.set_memindex_capacity(0);
    e.execute(&make_insert(48, 48)).await.unwrap();
    e.invalidate_multivector_index_for_test(TABLE, "idx_plaid");
    let index_id = e
        .storage
        .catalog
        .indexes_of_table(&e.qualified_table(TABLE))
        .unwrap()
        .into_iter()
        .find(|im| im.name == "idx_plaid")
        .unwrap()
        .id;
    let reloaded = crate::engine::state::with_read_ts_override_async(stale_read_ts, async {
        e.multivector_index_by_id(TABLE, "tb", index_id, 4)
            .await
            .unwrap()
    })
    .await;
    // Verify the cached index covers all 96 rows across chunks + tail (not just 0..48).
    {
        let guard = reloaded.read().unwrap();
        let mut covered: std::collections::HashSet<u64> = guard
            .plaid_chunks
            .iter()
            .flat_map(|c| c.row_ids.iter().copied())
            .collect();
        assert_eq!(
            covered,
            (0..48).collect(),
            "only the first batch was dumped"
        );
        covered.extend(guard.tail.keys().copied());
        assert_eq!(
            covered.len(),
            96,
            "reloaded PLAID cache must cover all 96 rows (batch 1 + batch 2), got {}",
            covered.len()
        );
    }

    // A self-query for row 60 (from batch 2) must find row 60 in the cached index.
    let (a, b, c, d) = make_vec(60);
    let q = format!(
        "SELECT id FROM {TABLE} SEARCH MATCH TENSOR (tb, [[{a:.4}, {b:.4}, {c:.4}, {d:.4}], [{d:.4}, {c:.4}, {b:.4}, {a:.4}]], 'float', 'maxsim', 'topn=50');"
    );
    let ids: Vec<String> = e
        .execute(&q)
        .await
        .unwrap()
        .into_iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .map(|r| {
            r.rows_text()
                .into_iter()
                .map(|row| row[0].clone())
                .collect()
        })
        .unwrap();
    assert!(
        ids.iter().any(|v| v == "60"),
        "row 60 from batch 2 must survive PLAID reload under older READ_TS; got {ids:?}"
    );
}

/// Rebuilding secondary indexes inside `stmt_rename_table::after_commit` must
/// not inherit the caller's pre-lock `READ_TS`: rows committed while `RENAME`
/// waited on locks must still be indexed under the renamed table.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_table_under_older_read_ts_keeps_secondary_index_for_newer_rows() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE ren_sec_old (id INT, k INT);")
        .await
        .unwrap();
    e.execute("CREATE INDEX idx_k ON ren_sec_old (k);")
        .await
        .unwrap();
    e.execute("INSERT INTO ren_sec_old VALUES (1, 100);")
        .await
        .unwrap();
    let stale_read_ts = e.txn.current_ts();
    // Commit a newer row above `stale_read_ts`, then rename under `stale_read_ts`
    // (the exact state when an INSERT or COMPACT committed while RENAME waited).
    e.execute("INSERT INTO ren_sec_old VALUES (2, 200);")
        .await
        .unwrap();
    crate::engine::state::with_read_ts_override_async(stale_read_ts, async {
        e.execute("ALTER TABLE ren_sec_old RENAME TO ren_sec_new;")
            .await
            .unwrap();
    })
    .await;

    let rows = e
        .execute("SELECT id FROM ren_sec_new WHERE k = 200;")
        .await
        .unwrap()
        .into_iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .map(|r| r.rows_text())
        .unwrap();
    assert_eq!(
        rows,
        vec![vec!["2".to_string()]],
        "secondary index on renamed table must include rows committed after caller's initial READ_TS"
    );
}

/// A row that wins the live top-N but is newer than the query snapshot must
/// not consume a slot and hide the older visible full-text hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fulltext_topn_filters_newer_winner_before_truncating_old_snapshot() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE snap_ft (id INT, body VARCHAR);")
        .await
        .unwrap();
    e.execute("CREATE INDEX snap_ft_body ON snap_ft (body) USING FULLTEXT;")
        .await
        .unwrap();
    e.execute("INSERT INTO snap_ft VALUES (1, 'needle');")
        .await
        .unwrap();
    let old_ts = e.txn.current_ts();
    e.execute("INSERT INTO snap_ft VALUES (2, 'needle needle needle needle needle');")
        .await
        .unwrap();
    let query = "SELECT id FROM snap_ft SEARCH MATCH TEXT (body, 'needle', 1);";
    let live = e
        .execute(query)
        .await
        .unwrap()
        .into_iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .unwrap()
        .rows_text();
    assert_eq!(live, vec![vec!["2".to_string()]]);

    let rows = crate::engine::state::with_read_ts_override_async(old_ts, async {
        e.execute(query).await.unwrap()
    })
    .await
    .into_iter()
    .find(|r| matches!(r, QueryResult::Rows { .. }))
    .unwrap()
    .rows_text();
    assert_eq!(rows, vec![vec!["1".to_string()]]);
}

/// BMP top-N is evaluated against the statement snapshot before its candidate
/// list is truncated, so a newer exact match cannot replace an older hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bmp_topn_filters_newer_winner_before_truncating_old_snapshot() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE snap_bmp (id INT, v SPARSE(FLOAT,100));")
        .await
        .unwrap();
    e.execute("CREATE INDEX snap_bmp_v ON snap_bmp (v) USING BMP;")
        .await
        .unwrap();
    e.execute("INSERT INTO snap_bmp VALUES (1, [1:1.0]);")
        .await
        .unwrap();
    let old_ts = e.txn.current_ts();
    e.execute("INSERT INTO snap_bmp VALUES (2, [1:100.0]);")
        .await
        .unwrap();
    let query = "SELECT id FROM snap_bmp SEARCH MATCH SPARSE (v, [1:1.0], 'ip', 1);";
    let live = e
        .execute(query)
        .await
        .unwrap()
        .into_iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .unwrap()
        .rows_text();
    assert_eq!(live, vec![vec!["2".to_string()]]);

    let rows = crate::engine::state::with_read_ts_override_async(old_ts, async {
        e.execute(query).await.unwrap()
    })
    .await
    .into_iter()
    .find(|r| matches!(r, QueryResult::Rows { .. }))
    .unwrap()
    .rows_text();
    assert_eq!(rows, vec![vec!["1".to_string()]]);
}

/// Tensor search must likewise apply visibility before top-N selection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tensor_topn_filters_newer_winner_before_truncating_old_snapshot() {
    let dir = tempdir().unwrap();
    let e = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    e.execute("CREATE TABLE snap_tensor (id INT, v TENSOR(FLOAT,2));")
        .await
        .unwrap();
    e.execute("INSERT INTO snap_tensor VALUES (1, [[0.5,0.0]]);")
        .await
        .unwrap();
    let old_ts = e.txn.current_ts();
    e.execute("INSERT INTO snap_tensor VALUES (2, [[1.0,0.0]]);")
        .await
        .unwrap();
    e.execute("CREATE INDEX snap_tensor_v ON snap_tensor (v) USING PLAID WITH (n_centroids = 8);")
        .await
        .unwrap();
    let query = "SELECT id FROM snap_tensor SEARCH MATCH TENSOR (v, [[1.0,0.0]], 'float', 'maxsim', 'topn=1;plaid_centroid_score_threshold=0;plaid_n_full_scores=2');";
    let live = e
        .execute(query)
        .await
        .unwrap()
        .into_iter()
        .find(|r| matches!(r, QueryResult::Rows { .. }))
        .unwrap()
        .rows_text();
    assert_eq!(live, vec![vec!["2".to_string()]]);

    let rows = crate::engine::state::with_read_ts_override_async(old_ts, async {
        e.execute(query).await.unwrap()
    })
    .await
    .into_iter()
    .find(|r| matches!(r, QueryResult::Rows { .. }))
    .unwrap()
    .rows_text();
    assert_eq!(rows, vec![vec!["1".to_string()]]);
}

/// If `begin_import` is canceled after the allocator has reserved its initial
/// segment but before the future consumes the reply, dropping that reply must
/// release the empty segment claim.
#[tokio::test(flavor = "current_thread")]
async fn a_canceled_queued_copy_initial_claim_releases_its_segment() {
    const TABLE: &str = "copy_claim_cancel";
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

    // Hold the allocator's FIFO queue so the unpolled caller future can queue
    // its claim. The marker later proves the claim job has replied before we
    // drop the future that owns the oneshot receiver.
    let allocator = e.allocator().expect("an allocator");
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let started_in_job = Arc::clone(&started);
    let (unblock, blocked) = std::sync::mpsc::channel::<()>();
    allocator
        .jobs
        .send(Box::new(move |_| {
            started_in_job.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = blocked.recv();
        }))
        .await
        .unwrap();
    wait_for(&e, "the allocator hold", |_| {
        started.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;

    // Poll exactly once: it queues the allocator job, then waits for its reply.
    // Keep this future local and never poll it again after the allocator runs.
    let mut begin = Box::pin(e.begin_import(TABLE));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(matches!(
        std::future::Future::poll(begin.as_mut(), &mut cx),
        std::task::Poll::Pending
    ));

    unblock.send(()).unwrap();
    let (ran, marker) = tokio::sync::oneshot::channel::<()>();
    allocator
        .jobs
        .send(Box::new(move |_| {
            let _ = ran.send(());
        }))
        .await
        .unwrap();
    bounded("the allocator's FIFO queue", async {
        marker.await.unwrap();
    })
    .await;

    // The reply was sent, but `begin` has not consumed it; dropping the future
    // drops the reply payload and its SegmentClaim guard.
    drop(begin);
    assert!(
        e.segment_row_counts(TABLE).is_empty(),
        "a canceled initial COPY claim left an empty segment: {:?}",
        e.segment_row_counts(TABLE)
    );

    // The allocator counter may retain the canceled id, but subsequent writes
    // must allocate fresh ids and publish their rows normally.
    e.execute(&format!(
        "INSERT INTO {TABLE} VALUES ('inserted', 'inserted row');"
    ))
    .await
    .unwrap();
    e.execute(&copy_sql(files.path(), TABLE, "copied"))
        .await
        .unwrap();
    let (total, by_title, layout) = snapshot(&e, TABLE, &["inserted", "copied"]).await;
    assert_eq!(total, ROWS + 1);
    assert_eq!(by_title, vec![1, ROWS]);
    assert!(layout.iter().all(|(_, rows)| *rows > 0), "{layout:?}");
}
