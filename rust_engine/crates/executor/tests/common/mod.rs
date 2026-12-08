// Shared fixtures for the executor integration tests that open a real engine
// on a temporary directory.
//
// Each `tests/*.rs` is its own crate, so this module is included per crate with
// `mod common;`. A given test uses only some of these, hence the module-level
// allow.

#![allow(dead_code)]

use executor::Engine;

/// A fresh directory under the repository's `.scratch/`, so test data never
/// lands on `/tmp` (AGENTS.md §4).
pub async fn scratch_dir() -> tempfile::TempDir {
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    tempfile::tempdir_in(scratch).unwrap()
}

/// Opens the engine on `dir` with its default options.
pub async fn open(dir: &tempfile::TempDir) -> Engine {
    Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap()
}

/// Runs every statement in order, panicking on the first failure.
pub async fn run(engine: &Engine, statements: &[&str]) {
    for sql in statements {
        engine.execute(sql).await.unwrap();
    }
}
