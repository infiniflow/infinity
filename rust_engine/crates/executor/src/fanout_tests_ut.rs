use super::*;
use std::sync::Mutex;

/// A fan-out builds **no** runtime of its own.
///
/// It spawns on the calling thread's runtime (or, when the thread has none,
/// on the engine's `task-scheduler`) - the deleted fallback used to build a
/// separate `fan-out` pool, and a body carrying that name means a second
/// runtime came back. The check is the absence of that pool, not the exact
/// worker name: any runtime the caller brings is a legitimate home.
#[tokio::test]
async fn a_fan_out_never_builds_a_pool_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let _engine = crate::Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    let seen: std::sync::Arc<Mutex<Vec<String>>> = Default::default();
    let record = std::sync::Arc::clone(&seen);
    map_cpu_bound((0..8).collect(), 4, move |item| {
        record.lock().unwrap().push(
            std::thread::current()
                .name()
                .unwrap_or("<unnamed>")
                .to_string(),
        );
        Ok(item)
    })
    .await
    .unwrap();
    let names = seen.lock().unwrap().clone();
    assert_eq!(names.len(), 8, "every item runs");
    for name in &names {
        assert!(
            !name.starts_with("fan-out"),
            "a fan-out body ran on '{name}', i.e. a pool of its own: {names:?}"
        );
    }
}
