use super::*;

struct Increment(Arc<AtomicUsize>);

impl BgTask for Increment {
    fn name(&self) -> &str {
        "Increment"
    }

    fn run(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
        })
    }
}

/// C++: `background_process_ut.cpp:37` (`BGProcessTest.test1`) — start,
/// submit a real task, drain and stop.
#[tokio::test]
async fn start_submit_drain_stop() {
    let processor = Arc::new(BGTaskProcessor::new(2));
    processor.start().await;

    let counter = Arc::new(AtomicUsize::new(0));
    for _ in 0..8 {
        // `submit` is `try_send` now: a bounded queue of 1024 takes eight
        // tasks without any of them being refused.
        assert!(processor.submit(Box::new(Increment(Arc::clone(&counter)))));
    }
    processor.drain().await;
    assert_eq!(counter.load(Ordering::SeqCst), 8);
    assert_eq!(processor.running_task_count(), 0);

    processor.stop().await;
    assert_eq!(processor.running_task_count(), 0);
}

/// A task submitted before `start` is queued, so a pool that is dropped
/// without ever starting must not wait for a worker that does not exist:
/// without dropping that queue, `stop`'s `drain` parks on a task nothing can
/// consume.
#[tokio::test]
async fn drop_before_start_does_not_hang() {
    let counter = Arc::new(AtomicUsize::new(0));
    let processor = BGTaskProcessor::new(1);
    assert!(processor.submit(Box::new(Increment(Arc::clone(&counter)))));
    assert_eq!(processor.running_task_count(), 1);
    processor.stop().await;
    assert_eq!(processor.running_task_count(), 0);
    // The task never ran: it was cancelled with the queue.
    assert_eq!(counter.load(Ordering::SeqCst), 0);
}
