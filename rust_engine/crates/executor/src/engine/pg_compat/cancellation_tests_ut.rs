#[tokio::test]
async fn cancellation_reaches_the_columnar_scan_on_the_blocking_pool() {
    use super::*;
    use crate::{engine::pg_compat::materialization::Materialization, Engine};

    let scratch =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
    std::fs::create_dir_all(&scratch).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("scan-cancel-")
        .tempdir_in(scratch)
        .unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine
        .execute("CREATE TABLE sample (id INT); INSERT INTO sample VALUES (1), (2); FLUSH DATA")
        .await
        .unwrap();
    let cancellation = Cancellation::default();
    let result = with_cancellation(cancellation.clone(), async {
        crate::scheduler()
            .spawn_blocking(move || {
                cancellation.cancel();
                engine.read_columns_batch_bounded(
                    "default_db.sample",
                    &[0],
                    None,
                    &mut Materialization::new(16 * 1024),
                    None,
                )
            })
            .await
    })
    .await;
    assert!(matches!(result, Err(Error::Cancelled)));
}
