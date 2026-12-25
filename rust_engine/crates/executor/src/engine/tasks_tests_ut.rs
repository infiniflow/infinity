use super::{interval_secs, wal_chain};
use crate::engine::state::Engine;

/// The WAL timer is a chain of its own, so a checkpoint cannot starve it.
///
/// This is the shape the previous layout broke: `flush_per_second` syncs
/// only the first commit of each window, and the rest wait for
/// `flush_wal_if_due`. With the timer behind the checkpoint on one chain, a
/// two-minute checkpoint left two minutes of commits appended-only - the
/// window a crash eats. Here a "checkpoint" holds `checkpoint_lock` for its
/// whole duration (which is what `flush_storage` does) while `wal_chain`
/// runs; the timer must still sync inside a couple of ticks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wal_timer_runs_while_a_checkpoint_holds_its_lock() {
    let dir = tempfile::tempdir().unwrap();
    let e = std::sync::Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    e.execute("CREATE TABLE wq (id INT, body VARCHAR);")
        .await
        .unwrap();
    e.txn.set_wal_flush(txn::WalFlush::FlushPerSecond);
    // A window's first commit syncs, the next one inside it does not.
    e.txn.reset_sync_window();
    e.execute("INSERT INTO wq VALUES (0, 'alpha');")
        .await
        .unwrap();
    let synced_before = e.txn.wal_synced_ts();
    e.execute("INSERT INTO wq VALUES (1, 'beta');")
        .await
        .unwrap();
    assert!(
        e.txn.wal_appended_ts() > synced_before,
        "the commit inside the window is appended past the last sync"
    );

    // A checkpoint in progress: it holds `checkpoint_lock` for its whole
    // run, so anything sharing its chain would not run until it finished.
    let held = e.storage.checkpoint_lock.lock().await;
    let timer = crate::scheduler::scheduler().spawn_task(wal_chain(e.weak_ref()));
    // Two ticks is the timer's cadence plus slack; the point is that it runs
    // at all while the checkpoint is still holding its lock.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while e.txn.wal_synced_ts() < e.txn.wal_appended_ts() {
        assert!(
            std::time::Instant::now() < deadline,
            "the WAL timer did not run while a checkpoint held its lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    timer.abort();
    drop(held);
}

/// The config map is seeded from `Config::config_values`, which renders
/// intervals with a unit suffix; `SET CONFIG` may store a bare number.
/// Both spellings must resolve, or the chain quietly runs with its own
/// default (compaction's is "off") while `SHOW CONFIGS` reports the value
/// it failed to parse.
#[test]
fn config_intervals_are_read_in_both_spellings() {
    assert_eq!(interval_secs("120s"), Some(120));
    assert_eq!(interval_secs("120"), Some(120));
    assert_eq!(interval_secs("+120"), Some(120));
    assert_eq!(interval_secs("2m"), Some(120));
    assert_eq!(interval_secs("1h"), Some(3600));
    assert_eq!(interval_secs(" 30 "), Some(30));
    assert_eq!(interval_secs("0s"), Some(0));
    assert_eq!(interval_secs("off"), None);
    assert_eq!(interval_secs(""), None);
}
