use super::*;

/// Every name the macro table routes through `dispatch_arm` must be a key
/// that match knows. Empty bytes cannot decode, so each call errors; what
/// matters is that the error is not the "unknown method" fallback, which is
/// what a typo in the table would produce at runtime and nowhere else.
///
/// The three stub rows are excluded by construction: `dispatch_arm` answers
/// `unknown method` for them, the same reply the stub returns.
#[tokio::test]
async fn every_rpc_in_the_table_is_known_to_dispatch_arm() {
    let sessions = std::sync::RwLock::new(std::collections::HashMap::new());
    let next_session = std::sync::atomic::AtomicI64::new(1);
    let peer = crate::peer::PeerManager::new("node", "127.0.0.1", 0);
    assert_eq!(
        Service::DISPATCHABLE_RPC_NAMES.len(),
        46,
        "45 session rows plus Connect"
    );
    assert_eq!(
        Service::DISPATCHABLE_RPC_NAMES
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        46,
        "an RPC name appears twice in the table"
    );
    for name in Service::DISPATCHABLE_RPC_NAMES {
        let out = crate::dispatch_arm(name, &[], None, &sessions, &next_session, &peer).await;
        // Empty bytes either fail to decode or decode into a default arm;
        // both mean the name matched, which is what this test is about.
        if let Err(error) = out {
            let message = error.to_string();
            assert!(
                !message.contains("unknown method"),
                "{name} is in the handler table but dispatch_arm does not know it: {message}"
            );
        }
    }
}

#[tokio::test]
async fn show_table_decodes_the_generated_request_and_returns_catalog_metadata() {
    use vg::InfinityService;

    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
    tokio::fs::create_dir_all(&scratch).await.unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine
        .execute("CREATE TABLE items (id INT, name VARCHAR)")
        .await
        .unwrap();
    let service = Service::new(
        Some(Arc::new(engine)),
        Default::default(),
        Arc::new(AtomicI64::new(1)),
        Arc::new(PeerManager::new("node", "127.0.0.1", 0)),
    );
    let session = service
        .connect(vg::ConnectRequest {
            client_version: Some(crate::CURRENT_VERSION_INDEX),
        })
        .await
        .unwrap();
    assert_eq!(session.error_code, Some(crate::OK));
    let sid = session.session_id.unwrap();
    let response = service
        .show_table(vg::ShowTableRequest {
            db_name: Some("default_db".into()),
            table_name: Some("items".into()),
            session_id: Some(sid),
        })
        .await
        .unwrap();
    assert_eq!(response.error_code, Some(crate::OK));
    assert_eq!(response.database_name.as_deref(), Some("default_db"));
    assert_eq!(response.table_name.as_deref(), Some("items"));
    assert_eq!(response.column_count, Some(2));
}

/// The boundary [`Service::run`] wraps every RPC in: a panicking request
/// comes back as a value, not as an unwind that kills the handler task and
/// drops the client's connection.
#[tokio::test]
async fn a_panicking_request_becomes_an_error_value() {
    let out = executor::panic_guard::guard_async::<(), _>(async {
        if std::hint::black_box(true) {
            panic!("boom in a request");
        }
    })
    .await;
    let payload = out.expect_err("a panic must not unwind the handler task");
    let message = executor::panic_guard::message(payload.as_ref());
    assert!(message.contains("boom in a request"), "{message}");
}

/// A statement that panics deep in the engine answers with an error, and the
/// same instance keeps serving the next statement: the reply changes, the
/// process does not. (Whether it should be restarted afterwards is the
/// deployment's decision, so nothing here exits.)
#[tokio::test]
async fn a_statement_panic_is_answered_and_the_engine_keeps_serving() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open_async(dir.path(), Default::default())
        .await
        .unwrap();
    engine.execute("CREATE TABLE t (id INT);").await.unwrap();
    engine.execute("INSERT INTO t VALUES (1);").await.unwrap();
    assert!(engine.execute("SELECT * FROM t;").await.is_ok());

    engine.arm_injected_panic();
    let failed = engine
        .execute("SELECT * FROM t;")
        .await
        .expect_err("a panicking statement must answer with an error");
    assert!(failed.to_string().contains("injected panic"), "{failed}");

    // The same engine, in the same process: reads still answer, writes still
    // commit.
    assert!(engine.execute("SELECT * FROM t;").await.is_ok());
    assert!(engine.execute("INSERT INTO t VALUES (2);").await.is_ok());
    assert_eq!(
        engine.execute("SELECT * FROM t;").await.unwrap().len(),
        1,
        "one Select response"
    );
}
