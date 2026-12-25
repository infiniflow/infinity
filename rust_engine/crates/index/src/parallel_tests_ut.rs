use super::*;

#[tokio::test]
async fn scoped_fanout_drains_started_jobs_without_admitting_more_after_error() {
    use std::task::Poll;

    let (fail, first_can_fail) = tokio::sync::oneshot::channel();
    let (finish, second_can_finish) = tokio::sync::oneshot::channel();
    let mut first_can_fail = Some(first_can_fail);
    let mut second_can_finish = Some(second_can_finish);
    let mut work = std::pin::pin!(try_for_each_async_scoped(0..3, 2, |item| {
        let wait = match item {
            0 => first_can_fail.take().unwrap(),
            1 => second_can_finish.take().unwrap(),
            _ => panic!("a third job was admitted"),
        };
        async move {
            wait.await.unwrap();
            if item == 0 {
                Err(common::Error::Storage("first job failed".into()))
            } else {
                Ok(())
            }
        }
    }));
    let status = std::future::poll_fn(|cx| Poll::Ready(work.as_mut().poll(cx))).await;
    assert!(status.is_pending());
    fail.send(()).unwrap();
    let status = std::future::poll_fn(|cx| Poll::Ready(work.as_mut().poll(cx))).await;
    assert!(status.is_pending());
    finish.send(()).unwrap();
    assert!(work
        .await
        .unwrap_err()
        .to_string()
        .contains("first job failed"));
}
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test(flavor = "multi_thread")]
async fn map_keeps_input_order() {
    let items: Vec<usize> = (0..32).collect();
    let out = map_async(items.clone(), 4, |item| async move { Ok(item * 10) })
        .await
        .unwrap();
    assert_eq!(out, items.iter().map(|item| item * 10).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bound_is_the_callers() {
    let items: Vec<usize> = (0..16).collect();
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (l, p) = (Arc::clone(&live), Arc::clone(&peak));
    map_cpu_bound(items, 3, move |_| {
        let now = l.fetch_add(1, Ordering::SeqCst) + 1;
        p.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(4));
        l.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    })
    .await
    .unwrap();
    // Both bounds matter: `<= 3` is the callers' limit, and `== 3` is what
    // makes it a *parallel* fan-out. A body that has to run alone would
    // also satisfy the first, and did: the serial-store HNSW build passed
    // this test on one core.
    assert_eq!(
        peak.load(Ordering::SeqCst),
        3,
        "the fan-out must actually reach the caller's bound"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_is_reported_after_every_item_ran() {
    let items: Vec<usize> = (0..16).collect();
    let attempted = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&attempted);
    let result = map_async(items, 4, move |item| {
        let seen = Arc::clone(&seen);
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            if item == 5 {
                return Err(common::Error::Invalid("boom".into()));
            }
            Ok(item)
        }
    })
    .await;
    assert!(result.is_err(), "the failure must reach the caller");
    assert_eq!(attempted.load(Ordering::SeqCst), 16);
}
