use super::*;

#[tokio::test]
async fn thrift_insert_group_failure_reports_request_progress() {
    let scratch = std::path::Path::new(".scratch/thrift-write-progress");
    std::fs::create_dir_all(scratch).unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine
        .execute("CREATE TABLE t (id INT, doc JSON);")
        .await
        .unwrap();
    let mut bytes = Vec::new();
    {
        let mut o = TBinaryOutputProtocol::new(&mut bytes, true);
        o.write_struct_begin(&TStructIdentifier::new("Insert_args"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("InsertRequest"))
            .unwrap();
        for (id, value) in [(1i16, "default_db"), (2, "t")] {
            o.write_field_begin(&TFieldIdentifier::new("name", TType::String, id))
                .unwrap();
            o.write_string(value).unwrap();
            o.write_field_end().unwrap();
        }
        o.write_field_begin(&TFieldIdentifier::new("rows", TType::List, 3i16))
            .unwrap();
        o.write_list_begin(&TListIdentifier::new(TType::Struct, 2))
            .unwrap();
        for column in ["id", "doc"] {
            o.write_struct_begin(&TStructIdentifier::new("Field"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("columns", TType::List, 1i16))
                .unwrap();
            o.write_list_begin(&TListIdentifier::new(TType::String, 1))
                .unwrap();
            o.write_string(column).unwrap();
            o.write_list_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_begin(&TFieldIdentifier::new("values", TType::List, 2i16))
                .unwrap();
            o.write_list_begin(&TListIdentifier::new(TType::Struct, 1))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ParsedExpr"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("type", TType::Struct, 1i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ParsedExprType"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("constant", TType::Struct, 1i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ConstantExpr"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("literal_type", TType::I32, 1i16))
                .unwrap();
            o.write_i32(if column == "id" { 3 } else { 2 }).unwrap();
            o.write_field_end().unwrap();
            if column == "id" {
                o.write_field_begin(&TFieldIdentifier::new("integer", TType::I64, 3i16))
                    .unwrap();
                o.write_i64(7).unwrap();
            } else {
                o.write_field_begin(&TFieldIdentifier::new("string", TType::String, 5i16))
                    .unwrap();
                o.write_string("18446744073709551615").unwrap();
            }
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_list_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
        }
        o.write_list_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.flush().unwrap();
    }
    let response = dispatch_write("Insert", &bytes, Some(engine.clone()))
        .await
        .unwrap();
    let ArmResponse::Common(response) = response else {
        panic!("expected common response")
    };
    assert_eq!(response.error_code, 3014);
    assert!(response.error_msg.contains("typed WAL encoder"));
    assert!(
        response
            .error_msg
            .contains("1 of 2 request rows completed successfully"),
        "{}",
        response.error_msg
    );
    assert!(response
        .error_msg
        .contains("reconcile the request before retrying"));
    assert!(!response.error_msg.contains("resubmit from row"));
    assert_eq!(engine.row_count("t").unwrap(), 1);
}

#[tokio::test]
async fn an_unknown_rpc_name_is_rejected() {
    let peer = PeerManager::new("leader", "127.0.0.1", 0);
    let sessions = RwLock::new(HashMap::new());
    let next_session = AtomicI64::new(1);
    match dispatch_arm("NoSuchRpc", &[], None, &sessions, &next_session, &peer).await {
        Err(err) => assert!(err.to_string().contains("unknown method"), "{err}"),
        Ok(_) => panic!("NoSuchRpc was routed"),
    }
}

/// An untyped integer column is announced as the narrowest width that
/// holds its values: `Int32` for a projection of INT columns (which is what
/// the SDK tests compare against), `Int64` for a value beyond `i32` (which
/// the wire writer would otherwise truncate).
#[test]
fn infer_column_type_uses_the_narrowest_fitting_integer() {
    let rows = |v: &[i64]| -> Vec<Vec<Value>> { v.iter().map(|i| vec![Value::Int(*i)]).collect() };
    assert_eq!(infer_column_type(&rows(&[1, 2, 3]), 0), 3, "Int32");
    assert_eq!(
        infer_column_type(&rows(&[1, i64::from(i32::MAX)]), 0),
        3,
        "Int32 at the boundary"
    );
    assert_eq!(
        infer_column_type(&rows(&[1, i64::from(i32::MAX) + 1]), 0),
        4,
        "Int64 just past it"
    );
    assert_eq!(
        infer_column_type(&rows(&[4_294_967_296]), 0),
        4,
        "Int64 for a BIGINT"
    );
    // A NULL contributes no width constraint.
    let mut with_null = rows(&[1, 4_294_967_296]);
    with_null.push(vec![Value::Null]);
    assert_eq!(infer_column_type(&with_null, 0), 4);
    assert_eq!(infer_column_type(&rows(&[1]), 1), 9, "all NULL -> varchar");
}

/// Runs a test body on a thread with the **production** stack size.
///
/// A test that drives the real `serve()` loop nests a statement's
/// `execute` future inside the volo dispatch match; that frame is the
/// ~8 MiB one the CLI's runtime sizes its workers for
/// (`executor::scheduler`, `thread_stack_size(8 MiB)`). The default 2 MiB
/// test thread overflows it, and `cargo test --workspace` -- the command
/// the plan's final verification runs -- would abort without an environment
/// variable. The runtime the body builds inside this thread inherits the
/// stack, so the whole body gets it.
fn with_server_stack<F, Fut>(body: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime")
                .block_on(body());
        })
        .expect("spawn the test thread")
        .join()
        .expect("test thread panicked");
}

/// `thrift/infinity.thrift`'s `IndexType` ordinals are on the wire: a kind
/// appended to the IDL must get its own arm here, and an unknown value must
/// stay empty rather than silently becoming another index's kind - the
/// engine's `validate_index` then rejects the statement.
#[test]
fn every_thrift_index_type_maps_to_its_engine_kind() {
    let expected = [
        (0, "IVF"),
        (1, "HNSW"),
        (2, "FULLTEXT"),
        (3, "BMP"),
        (4, "SECONDARY"),
        (5, "SECONDARY"),
        (6, "EMVB"),
        (7, "DISKANN"),
        (8, "PLAID"),
        (9, "SMVE"),
        (10, "SPANN"),
    ];
    for (code, kind) in expected {
        assert_eq!(index_type_sql(code), kind, "thrift IndexType {code}");
    }
    assert_eq!(index_type_sql(11), "");
    assert_eq!(index_type_sql(-1), "");
}

/// A block is packed straight from its column buffers: an `INT` column stays
/// four bytes per cell (`ColumnField::column_type` 3), a varchar cell is a
/// length prefix plus bytes, a NULL shows up in `bitmasks` at the same row,
/// and a column declared `VARCHAR` whose buffer is numeric is rendered to
/// text rather than sent as raw little-endian integers.
#[test]
fn a_batch_is_packed_column_by_column() {
    let block = Batch::from_rows(vec![
        vec![
            Value::Int(7),
            Value::Str("a".into()),
            Value::Null,
            Value::Int(9),
        ],
        vec![
            Value::Int(8),
            Value::Str("bb".into()),
            Value::Int(1),
            Value::Int(10),
        ],
    ]);
    assert!(matches!(block.data[0], ColumnData::Int64 { .. }));
    let columns = vec![
        "id".to_string(),
        "name".to_string(),
        "ok".to_string(),
        "label".to_string(),
    ];
    let types = vec![
        "INT".to_string(),
        "VARCHAR".to_string(),
        "BOOL".to_string(),
        "VARCHAR".to_string(),
    ];
    assert!(batch_is_scalar(&columns, &types, &block));
    let fields = column_fields_from_batch(&columns, &types, &block);

    assert_eq!(fields[0].column_type, 3);
    assert_eq!(fields[0].column_vectors[0].len(), 8);
    assert_eq!(&fields[0].column_vectors[0][0..4], &7i32.to_le_bytes());
    assert_eq!(&fields[0].column_vectors[0][4..8], &8i32.to_le_bytes());

    // A varchar chunk is a length prefix plus the bytes, per cell.
    let text_chunk = |cells: &[&str]| -> Vec<u8> {
        let mut out = Vec::new();
        for cell in cells {
            out.extend_from_slice(&(cell.len() as u32).to_le_bytes());
            out.extend_from_slice(cell.as_bytes());
        }
        out
    };
    assert_eq!(fields[1].column_type, 9);
    assert_eq!(fields[1].column_vectors[0], text_chunk(&["a", "bb"]));

    // A bool column is one byte per cell, and the NULL row is flagged.
    assert_eq!(fields[2].column_type, 0);
    assert_eq!(fields[2].column_vectors[0], vec![0u8, 1u8]);
    assert_eq!(fields[2].bitmasks, vec![false, true]);

    // `label` is declared VARCHAR but holds integers: they are sent as text.
    assert_eq!(fields[3].column_type, 9);
    assert_eq!(fields[3].column_vectors[0], text_chunk(&["9", "10"]));
}

/// The declared type decides the cell width, so a buffer of another family
/// is converted before packing: an all-NULL `BOOL` column still goes out one
/// byte per cell, an `INT` column holding booleans four, and a `DOUBLE`
/// column holding integers eight as `f64` rather than as `i64`.
#[test]
fn a_batch_packs_across_type_families() {
    let columns = vec!["c".to_string()];
    let bool_types = vec!["BOOL".to_string()];

    // `from_values` inferred `Int64` from two NULLs and wrote eight bytes
    // per cell under a one-byte code.
    let all_null = Batch::from_rows(vec![vec![Value::Null], vec![Value::Null]]);
    let fields = column_fields_from_batch(&columns, &bool_types, &all_null);
    assert_eq!(fields[0].column_type, 0);
    assert_eq!(fields[0].column_vectors[0], vec![0u8, 0u8]);
    assert_eq!(fields[0].bitmasks, vec![false, false]);

    // Integers under a `BOOL` code are truth values, one byte each.
    let ints = Batch::from_rows(vec![vec![Value::Int(0)], vec![Value::Int(5)]]);
    assert!(matches!(ints.data[0], ColumnData::Int64 { .. }));
    let fields = column_fields_from_batch(&columns, &bool_types, &ints);
    assert_eq!(fields[0].column_type, 0);
    assert_eq!(fields[0].column_vectors[0], vec![0u8, 1u8]);

    // Booleans under an `INT` code take the code's four bytes.
    let bools = Batch::from_rows(vec![vec![Value::Bool(true)], vec![Value::Bool(false)]]);
    assert!(matches!(bools.data[0], ColumnData::Bool { .. }));
    let int_types = vec!["INT".to_string()];
    let fields = column_fields_from_batch(&columns, &int_types, &bools);
    assert_eq!(fields[0].column_type, 3);
    let mut expected = Vec::new();
    expected.extend_from_slice(&1i32.to_le_bytes());
    expected.extend_from_slice(&0i32.to_le_bytes());
    assert_eq!(fields[0].column_vectors[0], expected);

    // Integers under a `DOUBLE` code are packed as floats.
    let double_types = vec!["DOUBLE".to_string()];
    let fields = column_fields_from_batch(&columns, &double_types, &ints);
    assert_eq!(fields[0].column_type, 6);
    let mut expected = Vec::new();
    expected.extend_from_slice(&0.0f64.to_le_bytes());
    expected.extend_from_slice(&5.0f64.to_le_bytes());
    assert_eq!(fields[0].column_vectors[0], expected);
}

/// `ARRAY(ARRAY(ARRAY(VARCHAR)))` has three levels and a VARCHAR leaf.
/// Stripping every trailing paren at once collapsed the nesting, so the
/// leaf was packed as a number and the thrift client's unpack failed.
#[test]
fn array_levels_keep_the_nesting_and_the_leaf_type() {
    let cols = |t: &str| -> Vec<i32> { array_level_types(t).into_iter().map(|(c, _)| c).collect() };
    // 21 = ColumnArray, 9 = ColumnVarchar.
    assert_eq!(cols("ARRAY(ARRAY(ARRAY(VARCHAR)))"), vec![21, 21, 9]);
    assert_eq!(cols("ARRAY(INT)"), vec![3]);
    assert_eq!(cols("ARRAY(ARRAY(INT))"), vec![21, 3]);
    assert!(cols("INT").is_empty());
    // The leaf keeps the type text a packer needs for its width.
    let leaf = array_level_types("ARRAY(VECTOR(4,FLOAT))");
    assert_eq!(leaf.last().unwrap().1, "VECTOR(4,FLOAT)");
}

/// An array cell is rendered `[1,2]` by the engine but `{1,2}` in the SLT
/// form. Splitting must respect both bracket kinds: with only braces
/// tracked, `[[1,2],[3,4]]` split at its inner commas and an
/// ARRAY(ARRAY(ARRAY(INT))) column decoded into garbage.
#[test]
fn array_elements_split_at_the_outer_level_in_either_bracket_kind() {
    assert_eq!(parse_array_elements("{1,2}"), vec!["1", "2"]);
    assert_eq!(parse_array_elements("[1,2]"), vec!["1", "2"]);
    assert_eq!(
        parse_array_elements("[[1,2],[3,4]]"),
        vec!["[1,2]", "[3,4]"]
    );
    assert_eq!(
        parse_array_elements("{{{1,2},{3,4}},{{5,6}}}"),
        vec!["{{1,2},{3,4}}", "{{5,6}}"]
    );
    assert_eq!(parse_array_elements("[[[]]]"), vec!["[[]]"]);
    assert!(parse_array_elements("[]").is_empty());
}

/// `RENAME TO` carries a client-supplied name; the text path let the parser
/// reject one that is not a name. `123` tokenises as a number, so it must
/// fail rather than become a table called `123`.
#[test]
fn rename_target_keeps_the_parser_validation() {
    assert_eq!(rename_target("New_Name").unwrap(), "new_name");
    assert!(rename_target("123").is_err());
    // `999abc` lexes as `999` then `abc`; the parser's `RENAME` branch
    // skips to `TO` and takes one name, so the tail must be rejected.
    assert!(rename_target("999abc").is_err());
    assert!(rename_target("a; DROP TABLE victim;").is_err());
    assert!(rename_target("").is_err());
}

/// Building `CreateIndex` as a tree must keep the parser's rejection of an
/// invalid target — a name with stray characters, or a `;` that would have
/// started a second statement.
#[test]
fn index_target_keeps_the_parser_validation() {
    assert_eq!(index_target("c1").unwrap(), "c1");
    assert_eq!(index_target("lower(c1)").unwrap(), "lower(c1)");
    // The functional-index targets the SDK sends are legal expressions.
    assert!(index_target("sqrt(c1)").is_ok());
    assert!(index_target("substring(c2, 0, 5)").is_ok());
    // An unknown function is syntactically fine; the executor rejects it.
    assert!(index_target("abc(c2)").is_ok());
    assert!(index_target("$#%dfva").is_err());
    assert!(index_target("c1; DROP TABLE victim;").is_err());
    // A key that is not an identifier was skipped by the SQL parser.
    assert_eq!(
        index_params(&[
            ("analyzer".into(), "Chinese".into()),
            ("1bad".into(), "x".into())
        ]),
        vec![("ANALYZER".to_string(), "chinese".to_string())]
    );
}

/// A header that never ends must not grow the server's buffer (plan 6.2.1).
#[tokio::test]
async fn an_endless_header_is_rejected() {
    let dir = std::env::temp_dir().join(format!("inf_http_431_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let engine = Engine::open_async(&dir, Default::default()).await.unwrap();
    let server = crate::http::HttpServer::bind("127.0.0.1:0", Arc::new(engine)).unwrap();
    let addr = server.local_addr().unwrap();
    // A task on this test's runtime: it owns the listener, so it is
    // `Send + 'static`, and the test outlives it.
    tokio::spawn(server.serve());
    // The listener is already bound by `bind`, so a connect after the
    // spawn is enough; no sleep to wait for the accept loop.

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // Async, like the server's own serve loop on this runtime: a blocking
    // read here would starve the task that has to answer it.
    let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
    sock.writable().await.unwrap();
    sock.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n")
        .await
        .unwrap();
    // 96 KiB of header bytes with no terminator.
    sock.write_all(&vec![b'a'; 96 * 1024]).await.unwrap();
    let mut buf = [0u8; 128];
    let n = tokio::time::timeout(std::time::Duration::from_secs(5), sock.read(&mut buf))
        .await
        .expect("the server answers 431 instead of waiting for the terminator")
        .unwrap();
    let head = String::from_utf8_lossy(&buf[..n]);
    assert!(
        head.starts_with("HTTP/1.1 431"),
        "expected 431, got {head:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn handshake_policy() {
    assert_eq!(handshake(CURRENT_VERSION_INDEX, 7).session_id, 7);
    assert_eq!(handshake(CURRENT_VERSION_INDEX, 7).error_code, OK);
    let bad = handshake(1, 7);
    assert_eq!(bad.error_code, VERSION_MISMATCH);
    assert_eq!(bad.session_id, 0);
}

#[test]
fn column_fields_roundtrip() {
    let cols = vec!["id".to_string(), "name".to_string()];
    let rows = vec![
        vec!["1".to_string(), "a".to_string()],
        vec!["2".to_string(), "NULL".to_string()],
    ];
    let fields = rows_to_column_fields(&cols, &rows);
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[1].bitmasks, vec![true, false]);
    let mut buf = Vec::new();
    write_column_fields(&mut buf, &fields).unwrap();
    let got = read_column_fields(&mut &buf[..]).unwrap();
    assert_eq!(got, fields);
}

#[test]
fn call_reply_byte_roundtrip() {
    let mut buf = Vec::new();
    write_connect_call(&mut buf, 1, CURRENT_VERSION_INDEX).unwrap();
    let (seq, cv) = read_connect_call(&mut &buf[..]).unwrap();
    assert_eq!(seq, 1);
    assert_eq!(cv, CURRENT_VERSION_INDEX);

    let resp = CommonResponse {
        error_code: OK,
        error_msg: "OK".into(),
        session_id: 42,
    };
    let mut rbuf = Vec::new();
    write_connect_reply(&mut rbuf, 1, &resp).unwrap();
    let got = read_connect_reply(&mut &rbuf[..]).unwrap();
    assert_eq!(got, resp);
}

/// A wildcard bind must not report success while another process owns the
/// loopback: macOS allows both to coexist and sends every `127.0.0.1` client
/// to the *other* socket, so the SDKs (which default to `127.0.0.1`) hang in
/// `Connect` while the engine looks healthy. This is the dev-box failure the
/// check exists for.
#[test]
fn a_wildcard_bind_refuses_a_loopback_owned_by_someone_else() {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let free_port = free.local_addr().unwrap().port();
    drop(free);
    let server =
        Server::bind(&format!("0.0.0.0:{free_port}")).expect("a free loopback is not a conflict");
    assert_eq!(server.local_addr().unwrap(), format!("0.0.0.0:{free_port}"));

    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken_port = taken.local_addr().unwrap().port();
    let Err(err) = Server::bind(&format!("0.0.0.0:{taken_port}")) else {
        panic!("a wildcard bind over another process's loopback must be refused");
    };
    let msg = err.to_string();
    assert!(
        msg.contains(&format!("127.0.0.1:{taken_port}")) && msg.contains("bound by another"),
        "unexpected error: {msg}"
    );
}

#[tokio::test]
async fn tcp_connect_success_and_mismatch() {
    let server = Server::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    // A task on this test's runtime: it owns the listener, so it is
    // `Send + 'static`, and the test outlives it.
    tokio::spawn(server.serve());

    let ok = connect(&addr, CURRENT_VERSION_INDEX).await.unwrap();
    assert_eq!(ok.error_code, OK);
    assert!(ok.session_id >= 1);

    let bad = connect(&addr, 1).await.unwrap();
    assert_eq!(bad.error_code, VERSION_MISMATCH);

    let dc = disconnect(&addr, ok.session_id).await.unwrap();
    assert_eq!(dc.error_code, OK);
    assert_eq!(dc.session_id, ok.session_id);
}

/// The peer manager owns the node `SHOW CURRENT NODE` reports: register,
/// heartbeat and change-role all go through the manager `Server` holds, and
/// every mutation is visible either on the wire or in the registry.
#[tokio::test]
async fn show_current_node_reflects_the_peer_manager() {
    use crate::peer::{NodeRole, NodeStatus};

    let server = Server::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let peer = server.peer();
    // A task on this test's runtime: it owns the listener, so it is
    // `Send + 'static`, and the test outlives it.
    tokio::spawn(server.serve());

    let node = show_current_node(&addr, 1).await.unwrap();
    assert_eq!(node.error_code, OK);
    assert_eq!(node.node_role, "leader");
    assert_eq!(node.server_status, "alive");

    // Register a follower; the local node stays the leader and the
    // registry records the new peer.
    peer.set_now_secs(100);
    peer.register_peer("follower0", NodeRole::Follower, "127.0.0.2", 23818, 10)
        .unwrap();
    assert_eq!(
        peer.node_state(),
        ("leader".to_string(), "alive".to_string())
    );
    let nodes = peer.list_nodes();
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[1].node_name(), "follower0");
    assert_eq!(nodes[1].node_status(), NodeStatus::Alive);

    // A heartbeat advances the follower's replicated timestamp while the
    // leader keeps answering `SHOW CURRENT NODE` from its own `NodeInfo`.
    peer.set_now_secs(101);
    peer.heartbeat_peer("follower0", "127.0.0.2", 23818, 20)
        .unwrap();
    let follower = peer
        .list_nodes()
        .into_iter()
        .find(|node| node.node_name() == "follower0")
        .unwrap();
    assert_eq!(follower.txn_ts(), 20);
    assert_eq!(follower.heartbeat_count(), 1);
    let node = show_current_node(&addr, 1).await.unwrap();
    assert_eq!(node.node_role, "leader");
    assert_eq!(node.server_status, "alive");

    // The role transition reaches the client through the same NodeInfo.
    peer.change_role(NodeRole::Admin).unwrap();
    let node = show_current_node(&addr, 1).await.unwrap();
    assert_eq!(node.node_role, "admin");
    assert_eq!(node.server_status, "alive");
    assert_eq!(
        peer.events(),
        vec![
            "register@follower0, 127.0.0.2:23818, follower".to_string(),
            "heartbeat@follower0, 20".to_string(),
            "change-role@admin".to_string(),
        ]
    );
}

/// The registry history is a real `RingBufferIterator`: it records the
/// register / heartbeat / terminate sequence, keeps only the newest 64
/// records and captures leader-side timeouts.
#[test]
fn peer_registry_records_register_heartbeat_and_terminate_events() {
    use crate::peer::{NodeRole, PEER_EVENT_CAPACITY};

    let server = Server::bind("127.0.0.1:0").unwrap();
    let peer = server.peer();
    peer.set_now_secs(100);

    peer.register_peer("follower0", NodeRole::Follower, "127.0.0.2", 23818, 10)
        .unwrap();
    peer.register_peer("learner0", NodeRole::Learner, "127.0.0.3", 23819, 11)
        .unwrap();
    peer.heartbeat_peer("follower0", "127.0.0.2", 23818, 12)
        .unwrap();
    let follower = peer
        .list_nodes()
        .into_iter()
        .find(|node| node.node_name() == "follower0")
        .unwrap();
    assert_eq!(follower.txn_ts(), 12);
    assert_eq!(follower.heartbeat_count(), 1);

    // A duplicate registration is rejected and leaves the log untouched.
    assert!(peer
        .register_peer("learner0", NodeRole::Learner, "127.0.0.9", 23820, 13)
        .is_err());

    peer.terminate_peer("follower0").unwrap();
    assert!(peer
        .list_nodes()
        .iter()
        .all(|node| node.node_name() != "follower0"));
    assert_eq!(
        peer.events(),
        vec![
            "register@follower0, 127.0.0.2:23818, follower".to_string(),
            "register@learner0, 127.0.0.3:23819, learner".to_string(),
            "heartbeat@follower0, 12".to_string(),
            "terminate@follower0".to_string(),
        ]
    );

    // The ring keeps the newest 64 events. Re-register the peer, then push
    // enough heartbeats to wrap the buffer several times over.
    peer.set_now_secs(100);
    peer.register_peer("follower0", NodeRole::Follower, "127.0.0.2", 23818, 0)
        .unwrap();
    for txn in 0..80 {
        peer.heartbeat_peer("follower0", "127.0.0.2", 23818, txn)
            .unwrap();
    }
    let events = peer.events();
    assert_eq!(events.len(), PEER_EVENT_CAPACITY);
    // 4 earlier records + re-register + 80 heartbeats = 85; the oldest 21
    // are overwritten, so the history starts at heartbeat #16.
    assert_eq!(events.first().unwrap(), "heartbeat@follower0, 16");
    assert_eq!(events.last().unwrap(), "heartbeat@follower0, 79");

    // Four silent seconds mark both silent peers timed out and record it.
    peer.set_now_secs(1000);
    assert_eq!(
        peer.check_heartbeat().unwrap(),
        vec!["follower0".to_string(), "learner0".to_string()]
    );
    assert_eq!(peer.events().last().unwrap(), "timeout@learner0");

    // The client terminates last: after this the task queue is closed.
    peer.shutdown();
    assert_eq!(peer.events().last().unwrap(), "terminate@leader");
}

#[test]
fn tcp_create_table_round_trip_with_engine() {
    with_server_stack(tcp_create_table_round_trip_with_engine_async);
}

async fn tcp_create_table_round_trip_with_engine_async() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let server = Server::bind_with_engine("127.0.0.1:0", engine).unwrap();
    let addr = server.local_addr().unwrap();
    // A task on this test's runtime: it owns the listener, so it is
    // `Send + 'static`, and the test outlives it.
    tokio::spawn(server.serve());

    // A real session: the server rejects an id it never handed out
    // (`SessionNotFound`), so the test connects first like any client.
    let session_id = connect(&addr, CURRENT_VERSION_INDEX)
        .await
        .unwrap()
        .session_id;
    assert!(session_id > 0);
    let req = CreateTableReq {
        db_name: "default_db".into(),
        table_name: "t".into(),
        columns: vec![ColumnDefWire {
            id: 0,
            name: "id".into(),
            default: None,
            not_null: false,
            // `LogicType::Integer`; `HugeInt` (5) is one of the types the
            // reference's column whitelist rejects.
            logic_type: 3,
            physical: PhysicalWire::None,
            comment: String::new(),
        }],
        session_id,
        conflict: 1,
    };
    assert_eq!(create_table(&addr, &req).await.unwrap().error_code, OK);
    // creating the same table again must fail: the engine kept the state
    assert_ne!(create_table(&addr, &req).await.unwrap().error_code, OK);

    // The reference refuses `HugeInt` at DDL time; the RPC reports its
    // `NOT_SUPPORTED` code instead of quietly creating a `VARCHAR`.
    let mut huge = req.clone();
    huge.table_name = "h".into();
    huge.columns[0].logic_type = 5;
    assert_eq!(create_table(&addr, &huge).await.unwrap().error_code, 3032);
}

/// Regression: every `read_*_args` must consume the *enclosing*
/// `<Method>_args` struct's `stop`. Leaving it behind desynchronizes the
/// stream (the next message starts one byte late) — which reset the
/// connection and made the SDK silently reconnect before every later RPC.
#[test]
fn args_readers_consume_the_enclosing_struct() {
    fn frame(method: &str, body: impl FnOnce(&mut TBinaryOutputProtocol<&mut Vec<u8>>)) -> Vec<u8> {
        // `<Method>_args { 1: request{ body } }`
        let mut buf = Vec::new();
        let mut o = TBinaryOutputProtocol::new(&mut buf, true);
        o.write_struct_begin(&TStructIdentifier::new(format!("{method}_args")))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
            .unwrap();
        body(&mut o);
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.flush().unwrap();
        buf
    }
    fn check(buf: &[u8], read: impl FnOnce(&mut TwIn<&mut &[u8]>)) {
        let mut rd = buf;
        {
            let mut ip = TwIn::new(&mut rd, true);
            read(&mut ip);
        }
        assert!(rd.is_empty(), "reader left {} trailing byte(s)", rd.len());
    }

    // ListDatabase { session_id: i64 }
    let buf = frame("ListDatabase", |o| {
        o.write_struct_begin(&TStructIdentifier::new("ListDatabaseRequest"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
            .unwrap();
        o.write_i64(7).unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
    });
    check(&buf, |ip| {
        assert_eq!(read_list_database_args(ip).unwrap(), 7);
    });

    // Delete { db, table, session_id }
    let buf = frame("Delete", |o| {
        o.write_struct_begin(&TStructIdentifier::new("DeleteRequest"))
            .unwrap();
        for (id, name) in [(1i16, "db_name"), (2, "table_name")] {
            o.write_field_begin(&TFieldIdentifier::new(name, TType::String, id))
                .unwrap();
            o.write_string("x").unwrap();
            o.write_field_end().unwrap();
        }
        o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 4i16))
            .unwrap();
        o.write_i64(9).unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
    });
    check(&buf, |ip| {
        let r = read_delete_args(ip).unwrap();
        assert_eq!((r.db_name.as_str(), r.session_id), ("x", 9));
    });

    // ShowTable { db, table, session_id }
    let buf = frame("ShowTable", |o| {
        o.write_struct_begin(&TStructIdentifier::new("ShowTableRequest"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("db_name", TType::String, 1i16))
            .unwrap();
        o.write_string("d").unwrap();
        o.write_field_end().unwrap();
        o.write_field_begin(&TFieldIdentifier::new("table_name", TType::String, 2i16))
            .unwrap();
        o.write_string("t").unwrap();
        o.write_field_end().unwrap();
        o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 3i16))
            .unwrap();
        o.write_i64(11).unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
    });
    check(&buf, |ip| {
        let (db, table, sid) = read_show_table_args(ip).unwrap();
        assert_eq!((db.as_str(), table.as_str(), sid), ("d", "t", 11));
    });

    // `<Method>_args` with string fields (used by DropTable/CreateIndex/…)
    let buf = frame("DropTable", |o| {
        o.write_struct_begin(&TStructIdentifier::new("DropTableRequest"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("db_name", TType::String, 1i16))
            .unwrap();
        o.write_string("d").unwrap();
        o.write_field_end().unwrap();
        o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 3i16))
            .unwrap();
        o.write_i64(13).unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
    });
    check(&buf, |ip| {
        let (sid, strs) = read_string_request(ip).unwrap();
        assert_eq!((sid, strs.get(&1).map(String::as_str)), (13, Some("d")));
    });
}

#[test]
fn embedding_value_packs_raw_bytes_without_text() {
    let cols = vec!["e".to_string()];
    let types = vec!["EMBEDDING(FLOAT,3)".to_string()];
    let row_bytes: Vec<u8> = [1.0f32, 2.0, 3.0]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let mut expected = row_bytes.clone();
    expected.resize(row_bytes.len() * 2, 0);
    let rows = vec![
        vec![Value::Embedding {
            dimension: 3,
            element_type: 6,
            bytes: row_bytes,
        }],
        vec![Value::Null],
    ];

    let fields = rows_to_column_fields_typed(&cols, &types, &rows);
    assert_eq!(fields[0].column_type, 10);
    assert_eq!(fields[0].column_vectors[0], expected);
    assert_eq!(fields[0].bitmasks, vec![true, false]);

    // The columnar writer packs the same bytes straight from the buffer.
    let batch = Batch::from_rows(rows);
    assert!(matches!(batch.data[0], ColumnData::Embedding { .. }));
    assert!(batch_is_directly_packable(&cols, &types, &batch));
    let resp = select_response_from_batch(&cols, &types, &batch);
    assert_eq!(resp.column_fields[0].column_type, 10);
    assert_eq!(resp.column_fields[0].column_vectors[0], expected);
    assert_eq!(resp.column_fields[0].bitmasks, vec![true, false]);
}

#[test]
fn unsupported_embedding_values_are_marked_null() {
    let cols = vec!["e".to_string()];
    let types = vec!["EMBEDDING(FLOAT,3)".to_string()];
    let expected: Vec<u8> = [1.0f32, 2.0, 3.0]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let rows = vec![
        vec![Value::Str("[1,2,3]".into())],
        vec![Value::Int(7)],
        vec![Value::Embedding {
            dimension: 3,
            element_type: 4,
            bytes: vec![9u8; 12],
        }],
        vec![Value::Embedding {
            dimension: 3,
            element_type: 6,
            bytes: expected.clone(),
        }],
        vec![Value::Null],
    ];
    let fields = rows_to_column_fields_typed(&cols, &types, &rows);
    assert_eq!(fields[0].column_type, 10);
    assert_eq!(fields[0].bitmasks, vec![false, false, false, true, false]);
    let mut want = vec![0u8; 36];
    want.extend_from_slice(&expected);
    want.extend_from_slice(&[0u8; 12]);
    assert_eq!(fields[0].column_vectors[0], want);
}

/// `UNNEST` over `ARRAY(EMBEDDING(...))` returns packed embedding bytes
/// through the Thrift `Select` entry point.
#[tokio::test]
async fn unnest_array_of_embeddings_packs_raw_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine
        .execute("CREATE TABLE uenn (id INT, c ARRAY(EMBEDDING(FLOAT, 2)));")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO uenn VALUES (1, [[1.0, 2.0], [3.0, 4.0]]);")
        .await
        .unwrap();
    let mut bytes = Vec::new();
    {
        let mut o = TBinaryOutputProtocol::new(&mut bytes, true);
        o.write_struct_begin(&TStructIdentifier::new("Select_args"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("SelectRequest"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
            .unwrap();
        o.write_i64(1).unwrap();
        o.write_field_end().unwrap();
        for (id, value) in [(2i16, "default_db"), (3, "uenn")] {
            o.write_field_begin(&TFieldIdentifier::new("name", TType::String, id))
                .unwrap();
            o.write_string(value).unwrap();
            o.write_field_end().unwrap();
        }
        // select_list = [ ParsedExpr(FunctionExpr("unnest", [column("c")])) ]
        o.write_field_begin(&TFieldIdentifier::new("select_list", TType::List, 4i16))
            .unwrap();
        o.write_list_begin(&TListIdentifier::new(TType::Struct, 1))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("ParsedExpr"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("type", TType::Struct, 1i16))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("ParsedExprType"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("function_expr", TType::Struct, 3i16))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("FunctionExpr"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("function_name", TType::String, 1i16))
            .unwrap();
        o.write_string("unnest").unwrap();
        o.write_field_end().unwrap();
        o.write_field_begin(&TFieldIdentifier::new("arguments", TType::List, 2i16))
            .unwrap();
        o.write_list_begin(&TListIdentifier::new(TType::Struct, 1))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("ParsedExpr"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("type", TType::Struct, 1i16))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("ParsedExprType"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("column_expr", TType::Struct, 2i16))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("ColumnExpr"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("column_names", TType::List, 1i16))
            .unwrap();
        o.write_list_begin(&TListIdentifier::new(TType::String, 1))
            .unwrap();
        o.write_string("c").unwrap();
        o.write_list_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_list_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_list_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.flush().unwrap();
    }
    let response = dispatch_query("Select", &bytes, Some(engine.clone()))
        .await
        .unwrap();
    let ArmResponse::Select(response) = response else {
        panic!("expected a select response");
    };
    assert_eq!(response.error_code, 0, "{}", response.error_msg);
    let fields = &response.column_fields;
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].column_type, 10);
    let mut want: Vec<u8> = Vec::new();
    for v in [[1.0f32, 2.0], [3.0, 4.0]] {
        for x in v {
            want.extend_from_slice(&x.to_le_bytes());
        }
    }
    assert_eq!(fields[0].column_vectors[0], want);
    assert!(
        fields[0].bitmasks.is_empty() || fields[0].bitmasks == vec![true, true],
        "embedding cells must not be marked NULL: {:?}",
        fields[0].bitmasks
    );
}

/// A scalar wire code never packs an embedding buffer; cells become NULL.
#[test]
fn scalar_wire_code_rejects_embedding_buffer() {
    let cols = vec!["id".to_string()];
    let types = vec!["INT".to_string()];
    let emb = Value::Embedding {
        dimension: 2,
        element_type: 6,
        bytes: [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect(),
    };
    let rows = vec![vec![emb]];
    let batch = Batch::from_rows(rows.clone());
    assert!(!batch_is_directly_packable(&cols, &types, &batch));
    let fields = rows_to_column_fields_typed(&cols, &types, &rows);
    assert_eq!(fields[0].column_type, 3);
    assert_eq!(fields[0].column_vectors[0], vec![0u8; 4]);
    assert_eq!(fields[0].bitmasks, vec![false]);
}

fn select_args_bytes(table: &str, items: &[(&str, Option<&str>)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut o = TBinaryOutputProtocol::new(&mut bytes, true);
        o.write_struct_begin(&TStructIdentifier::new("Select_args"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("SelectRequest"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
            .unwrap();
        o.write_i64(1).unwrap();
        o.write_field_end().unwrap();
        for (id, value) in [(2i16, "default_db"), (3, table)] {
            o.write_field_begin(&TFieldIdentifier::new("name", TType::String, id))
                .unwrap();
            o.write_string(value).unwrap();
            o.write_field_end().unwrap();
        }
        o.write_field_begin(&TFieldIdentifier::new("select_list", TType::List, 4i16))
            .unwrap();
        o.write_list_begin(&TListIdentifier::new(TType::Struct, items.len() as i32))
            .unwrap();
        for (col, alias) in items {
            o.write_struct_begin(&TStructIdentifier::new("ParsedExpr"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("type", TType::Struct, 1i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ParsedExprType"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("column_expr", TType::Struct, 2i16))
                .unwrap();
            o.write_struct_begin(&TStructIdentifier::new("ColumnExpr"))
                .unwrap();
            o.write_field_begin(&TFieldIdentifier::new("column_names", TType::List, 1i16))
                .unwrap();
            o.write_list_begin(&TListIdentifier::new(TType::String, 1))
                .unwrap();
            o.write_string(col).unwrap();
            o.write_list_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
            o.write_field_end().unwrap();
            if let Some(alias) = alias {
                o.write_field_begin(&TFieldIdentifier::new("alias_name", TType::String, 2i16))
                    .unwrap();
                o.write_string(alias).unwrap();
                o.write_field_end().unwrap();
            }
            o.write_field_stop().unwrap();
            o.write_struct_end().unwrap();
        }
        o.write_list_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.flush().unwrap();
    }
    bytes
}

/// `SELECT id AS e` (scalar buffer under an embedding alias) packs as NULL.
#[tokio::test]
async fn scalar_projection_as_embedding_alias_stays_null() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine
        .execute("CREATE TABLE ta (id INT, e EMBEDDING(FLOAT, 2));")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO ta VALUES (1, [1.0, 2.0]);")
        .await
        .unwrap();
    let bytes = select_args_bytes("ta", &[("id", Some("e"))]);
    let response = dispatch_query("Select", &bytes, Some(engine.clone()))
        .await
        .unwrap();
    let ArmResponse::Select(response) = response else {
        panic!("expected a select response");
    };
    assert_eq!(response.error_code, 0, "{}", response.error_msg);
    let fields = &response.column_fields;
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].column_type, 10);
    assert_eq!(fields[0].column_vectors[0], vec![0u8; 8]);
    assert_eq!(fields[0].bitmasks, vec![false]);
}

/// An untyped embedding projection next to a fallback column keeps its
/// embedding bytes.
#[tokio::test]
async fn mixed_fallback_keeps_untyped_embedding_column() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine
        .execute("CREATE TABLE tm (id INT, e EMBEDDING(FLOAT, 2), a ARRAY(INT));")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO tm VALUES (1, [1.0, 2.0], [3, 4]);")
        .await
        .unwrap();
    let bytes = select_args_bytes("tm", &[("e", Some("x")), ("a", None)]);
    let response = dispatch_query("Select", &bytes, Some(engine.clone()))
        .await
        .unwrap();
    let ArmResponse::Select(response) = response else {
        panic!("expected a select response");
    };
    assert_eq!(response.error_code, 0, "{}", response.error_msg);
    let fields = &response.column_fields;
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].column_type, 10);
    let want: Vec<u8> = [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect();
    assert_eq!(fields[0].column_vectors[0], want);
    assert_eq!(response.column_defs[0].logic_type, LOGIC_EMBEDDING);
    assert_eq!(fields[1].column_type, 21);
}

/// An untyped embedding projection keeps its embedding encoding.
#[test]
fn untyped_embedding_projection_stays_embedding_on_the_value_fallback() {
    let cols = vec!["x".to_string()];
    let types = vec![String::new()];
    let bytes: Vec<u8> = [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect();
    let rows = vec![vec![Value::Embedding {
        dimension: 2,
        element_type: 6,
        bytes: bytes.clone(),
    }]];
    let resp = select_response_from_typed(&cols, &types, &rows);
    assert_eq!(resp.column_fields[0].column_type, 10);
    assert_eq!(resp.column_fields[0].column_vectors[0], bytes);
    assert_eq!(resp.column_defs[0].logic_type, LOGIC_EMBEDDING);
}

/// `SELECT e AS id` (alias shadowing the table's `id` column) through the
/// Thrift `Select` entry point answers NULL cells, not misaligned bytes.
#[tokio::test]
async fn select_embedding_as_scalar_alias_marks_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine
        .execute("CREATE TABLE t (id INT, e EMBEDDING(FLOAT, 2));")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO t VALUES (1, [1.0, 2.0]);")
        .await
        .unwrap();
    let mut bytes = Vec::new();
    {
        let mut o = TBinaryOutputProtocol::new(&mut bytes, true);
        o.write_struct_begin(&TStructIdentifier::new("Select_args"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("SelectRequest"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
            .unwrap();
        o.write_i64(1).unwrap();
        o.write_field_end().unwrap();
        for (id, value) in [(2i16, "default_db"), (3, "t")] {
            o.write_field_begin(&TFieldIdentifier::new("name", TType::String, id))
                .unwrap();
            o.write_string(value).unwrap();
            o.write_field_end().unwrap();
        }
        o.write_field_begin(&TFieldIdentifier::new("select_list", TType::List, 4i16))
            .unwrap();
        o.write_list_begin(&TListIdentifier::new(TType::Struct, 1))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("ParsedExpr"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("type", TType::Struct, 1i16))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("ParsedExprType"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("column_expr", TType::Struct, 2i16))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("ColumnExpr"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("column_names", TType::List, 1i16))
            .unwrap();
        o.write_list_begin(&TListIdentifier::new(TType::String, 1))
            .unwrap();
        o.write_string("e").unwrap();
        o.write_list_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_field_end().unwrap();
        // `AS id`
        o.write_field_begin(&TFieldIdentifier::new("alias_name", TType::String, 2i16))
            .unwrap();
        o.write_string("id").unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_list_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.flush().unwrap();
    }
    let response = dispatch_query("Select", &bytes, Some(engine.clone()))
        .await
        .unwrap();
    let ArmResponse::Select(response) = response else {
        panic!("expected a select response");
    };
    assert_eq!(response.error_code, 0, "{}", response.error_msg);
    let fields = &response.column_fields;
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].column_type, 3);
    assert_eq!(fields[0].column_vectors[0], vec![0u8; 4]);
    assert_eq!(fields[0].bitmasks, vec![false]);
}

/// A mismatched embedding dimension is neither padded nor truncated into
/// another vector: the Value fallback marks the cell NULL instead.
#[test]
fn mismatched_embedding_batch_uses_the_value_fallback() {
    let cols = vec!["e".to_string()];
    // Declared dim 3, cell dim 2: used to be padded to [1,2,0].
    let types = vec!["EMBEDDING(FLOAT,3)".to_string()];
    let batch = Batch::from_rows(vec![vec![Value::Embedding {
        dimension: 2,
        element_type: 6,
        bytes: [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect(),
    }]]);
    assert!(!batch_is_directly_packable(&cols, &types, &batch));
    let rows = batch.rows();
    let fields = rows_to_column_fields_typed(&cols, &types, &rows);
    assert_eq!(fields[0].column_type, 10);
    assert_eq!(fields[0].column_vectors[0], vec![0u8; 12]);
    assert_eq!(fields[0].bitmasks, vec![false]);
    // Declared dim 2, cell dim 3: used to be truncated to 8 bytes.
    let types = vec!["EMBEDDING(FLOAT,2)".to_string()];
    let batch = Batch::from_rows(vec![vec![Value::Embedding {
        dimension: 3,
        element_type: 6,
        bytes: [1.0f32, 2.0, 3.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect(),
    }]]);
    assert!(!batch_is_directly_packable(&cols, &types, &batch));
    let rows = batch.rows();
    let fields = rows_to_column_fields_typed(&cols, &types, &rows);
    assert_eq!(fields[0].column_type, 10);
    assert_eq!(fields[0].column_vectors[0], vec![0u8; 8]);
    assert_eq!(fields[0].bitmasks, vec![false]);
    // A matching cell keeps its raw bytes.
    let types = vec!["EMBEDDING(FLOAT,2)".to_string()];
    let bytes: Vec<u8> = [1.0f32, 2.0].iter().flat_map(|v| v.to_le_bytes()).collect();
    let rows = vec![vec![Value::Embedding {
        dimension: 2,
        element_type: 6,
        bytes: bytes.clone(),
    }]];
    let fields = rows_to_column_fields_typed(&cols, &types, &rows);
    assert_eq!(fields[0].column_vectors[0], bytes);
    assert!(fields[0].bitmasks.is_empty() || fields[0].bitmasks == vec![true]);
}

/// `SELECT e2 AS e3` / `e3 AS e2` (embedding aliases of other dimensions)
/// through the Thrift `Select` entry point answer NULL cells.
#[tokio::test]
async fn select_embedding_alias_with_other_dimension_marks_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine
        .execute("CREATE TABLE td (id INT, e2 EMBEDDING(FLOAT,2), e3 EMBEDDING(FLOAT,3));")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO td VALUES (1, [1.0, 2.0], [4.0, 5.0, 6.0]);")
        .await
        .unwrap();
    for (col, alias, row_bytes) in [("e2", "e3", 12), ("e3", "e2", 8)] {
        let bytes = select_args_bytes("td", &[(col, Some(alias))]);
        let response = dispatch_query("Select", &bytes, Some(engine.clone()))
            .await
            .unwrap();
        let ArmResponse::Select(response) = response else {
            panic!("expected a select response");
        };
        assert_eq!(response.error_code, 0, "{}", response.error_msg);
        let fields = &response.column_fields;
        assert_eq!(fields[0].column_type, 10);
        assert_eq!(fields[0].column_vectors[0], vec![0u8; row_bytes]);
        assert_eq!(fields[0].bitmasks, vec![false]);
    }
}

/// Date/Time/Datetime/Json columns are packed the way the SDK's
/// `parse_*_bytes` expects, and announced with the matching `LogicType`.
#[test]
fn non_scalar_column_packing() {
    let cols: Vec<String> = ["d", "tm", "dt", "j"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let types: Vec<String> = ["Date", "Time", "Datetime", "Json"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let rows = vec![vec![
        "2024-01-22".to_string(),
        "00:03:55".to_string(),
        "2024-01-22 00:03:55".to_string(),
        "{\"a\":1}".to_string(),
    ]];

    let fields = rows_to_column_fields_typed(&cols, &types, &text_cells(rows.clone()));
    // ColumnDate: i32 days since the epoch (2024-01-22 -> 19744).
    assert_eq!(fields[0].column_type, 16);
    assert_eq!(
        i32::from_le_bytes(fields[0].column_vectors[0][..4].try_into().unwrap()),
        19744
    );
    // ColumnTime: i32 seconds of day (00:03:55 -> 235).
    assert_eq!(fields[1].column_type, 17);
    assert_eq!(
        i32::from_le_bytes(fields[1].column_vectors[0][..4].try_into().unwrap()),
        235
    );
    // ColumnDateTime: (epoch days, seconds of day).
    assert_eq!(fields[2].column_type, 18);
    let dt = &fields[2].column_vectors[0];
    assert_eq!(i32::from_le_bytes(dt[..4].try_into().unwrap()), 19744);
    assert_eq!(i32::from_le_bytes(dt[4..8].try_into().unwrap()), 235);
    // ColumnJson: same length-prefixed UTF-8 framing as varchar.
    assert_eq!(fields[3].column_type, 22);
    let j = &fields[3].column_vectors[0];
    assert_eq!(
        u32::from_le_bytes(j[..4].try_into().unwrap()) as usize,
        "{\"a\":1}".len()
    );
    assert_eq!(&j[4..], b"{\"a\":1}");

    // ... and the announced LogicType is the matching one.
    let resp = select_response_from_typed(&cols, &types, &text_cells(rows.clone()));
    let logic: Vec<i32> = resp.column_defs.iter().map(|c| c.logic_type).collect();
    assert_eq!(logic, vec![17, 18, 19, 23]); // Date, Time, DateTime, Json
    assert!(resp
        .column_defs
        .iter()
        .all(|c| c.physical == PhysicalWire::None));

    // Sparse: `u32 nnz` + i8 indices (bound 100) + f32 values.
    let scols = vec!["v".to_string()];
    let stypes = vec!["SPARSE(FLOAT,100)".to_string()];
    let srows = vec![vec!["[0:1.5,3:2.5]".to_string()]];
    let sf = rows_to_column_fields_typed(&scols, &stypes, &text_cells(srows.clone()));
    assert_eq!(sf[0].column_type, 13); // ColumnSparse
    let b = &sf[0].column_vectors[0];
    assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 2); // nnz
    assert_eq!(&b[4..6], &[0u8, 3u8]); // indices as i8
    assert_eq!(f32::from_le_bytes(b[6..10].try_into().unwrap()), 1.5);
    assert_eq!(f32::from_le_bytes(b[10..14].try_into().unwrap()), 2.5);
    let sresp = select_response_from_typed(&scols, &stypes, &text_cells(srows.clone()));
    assert_eq!(sresp.column_defs[0].logic_type, 15); // Sparse
    assert_eq!(
        sresp.column_defs[0].physical,
        PhysicalWire::Sparse {
            dimension: 100,
            element_type: 6, // Float32
            index_type: 2,   // Int8
        }
    );

    // An empty sparse vector still emits an `nnz = 0` prefix.
    let erows = vec![vec!["(empty)".to_string()]];
    let ef = rows_to_column_fields_typed(&scols, &stypes, &text_cells(erows.clone()));
    assert_eq!(ef[0].column_vectors[0], vec![0, 0, 0, 0]);

    // Tensor: u32 byte-length + dim*rows little-endian elements per row.
    let tcols = vec!["t".to_string()];
    let ttypes = vec!["TENSOR(FLOAT,3)".to_string()];
    let trows = vec![vec!["[[1,2,3],[4,5,6]]".to_string()]];
    let tf = rows_to_column_fields_typed(&tcols, &ttypes, &text_cells(trows.clone()));
    assert_eq!(tf[0].column_type, 11); // ColumnTensor
    let b = &tf[0].column_vectors[0];
    assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 24); // 2*3*4 bytes
    let vals: Vec<f32> = (0..6)
        .map(|i| f32::from_le_bytes(b[4 + i * 4..8 + i * 4].try_into().unwrap()))
        .collect();
    assert_eq!(vals, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
    let tresp = select_response_from_typed(&tcols, &ttypes, &text_cells(trows.clone()));
    assert_eq!(tresp.column_defs[0].logic_type, 13); // Tensor
    assert_eq!(
        tresp.column_defs[0].physical,
        PhysicalWire::Embedding {
            dimension: 3,
            element_type: 6, // Float32
        }
    );

    // TensorArray: u32 tensor_n, then each tensor length-prefixed.
    let acols = vec!["a".to_string()];
    let atypes = vec!["TENSORARRAY(FLOAT,3)".to_string()];
    let arows = vec![vec!["[[[1,2,3],[5,7,8]],[[9,9,9]]]".to_string()]];
    let af = rows_to_column_fields_typed(&acols, &atypes, &text_cells(arows.clone()));
    assert_eq!(af[0].column_type, 12); // ColumnTensorArray
    let b = &af[0].column_vectors[0];
    assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 2); // tensor_n
    assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 24); // first tensor
    let second = 8 + 24;
    assert_eq!(
        u32::from_le_bytes(b[second..second + 4].try_into().unwrap()),
        12
    );
    let aresp = select_response_from_typed(&acols, &atypes, &text_cells(arows.clone()));
    assert_eq!(aresp.column_defs[0].logic_type, 14); // TensorArray

    // Array: u32 element count + each element packed for its ColumnType.
    let rcols = vec!["r".to_string()];
    let rtypes = vec!["ARRAY(INT)".to_string()];
    let rrows = vec![vec!["{1,2,3}".to_string()]];
    let rf = rows_to_column_fields_typed(&rcols, &rtypes, &text_cells(rrows.clone()));
    assert_eq!(rf[0].column_type, 21); // ColumnArray
    let b = &rf[0].column_vectors[0];
    assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 3);
    assert_eq!(i32::from_le_bytes(b[4..8].try_into().unwrap()), 1);
    assert_eq!(i32::from_le_bytes(b[8..12].try_into().unwrap()), 2);
    assert_eq!(i32::from_le_bytes(b[12..16].try_into().unwrap()), 3);
    let rresp = select_response_from_typed(&rcols, &rtypes, &text_cells(rrows.clone()));
    assert_eq!(rresp.column_defs[0].logic_type, 22); // Array
    assert_eq!(
        rresp.column_defs[0].physical,
        PhysicalWire::Array {
            element_logic_type: 3,                      // Integer
            element: Box::new(PhysicalWire::Scalar(3)), // ColumnInt32
        }
    );

    // Varchar arrays are length-prefixed per element.
    let vcols = vec!["s".to_string()];
    let vtypes = vec!["ARRAY(VARCHAR)".to_string()];
    let vrows = vec![vec!["{ab,cd}".to_string()]];
    let vf = rows_to_column_fields_typed(&vcols, &vtypes, &text_cells(vrows.clone()));
    let b = &vf[0].column_vectors[0];
    assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 2); // "ab"
    assert_eq!(&b[8..10], b"ab");

    // Nested arrays recurse: `{{1,2},{3}}` -> count 2, then each sub-array.
    let ncols = vec!["n".to_string()];
    let ntypes = vec!["ARRAY(ARRAY(INT))".to_string()];
    let nrows = vec![vec!["{{1,2},{3}}".to_string()]];
    let nf = rows_to_column_fields_typed(&ncols, &ntypes, &text_cells(nrows.clone()));
    let b = &nf[0].column_vectors[0];
    assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 2); // outer
    assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 2); // inner #1
    assert_eq!(i32::from_le_bytes(b[8..12].try_into().unwrap()), 1);
    assert_eq!(i32::from_le_bytes(b[12..16].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(b[16..20].try_into().unwrap()), 1); // inner #2
    assert_eq!(i32::from_le_bytes(b[20..24].try_into().unwrap()), 3);
    let nresp = select_response_from_typed(&ncols, &ntypes, &text_cells(nrows.clone()));
    assert_eq!(nresp.column_defs[0].logic_type, 22); // Array
    assert_eq!(
        nresp.column_defs[0].physical,
        PhysicalWire::Array {
            element_logic_type: 22, // Array
            element: Box::new(PhysicalWire::Array {
                element_logic_type: 3, // Integer
                // SDKs need a physical descriptor even for scalar elements.
                element: Box::new(PhysicalWire::Scalar(3)),
            }),
        }
    );
}

// -------- `SHOW SEGMENTS` / `SHOW BLOCKS` over the wire --------

/// Decodes one `ColumnField` inside a `SelectResponse` into its values.
fn read_column_field<R: Read>(ip: &mut TBinaryInputProtocol<R>) -> Result<(String, Vec<String>)> {
    let (mut column_type, mut name) = (0i32, String::new());
    let mut chunk: Vec<u8> = Vec::new();
    ip.read_struct_begin().map_err(tw)?;
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        match f.id {
            Some(1) if f.field_type == TType::I32 => {
                column_type = ip.read_i32().map_err(tw)?;
            }
            Some(2) if f.field_type == TType::List => {
                let list = ip.read_list_begin().map_err(tw)?;
                if list.size > 0 {
                    let first = ip.read_bytes().map_err(tw)?;
                    chunk = first;
                    for _ in 1..list.size {
                        let _ = ip.read_bytes().map_err(tw)?;
                    }
                }
            }
            Some(3) if f.field_type == TType::String => {
                name = ip.read_string().map_err(tw)?;
            }
            _ => ip.skip(f.field_type).map_err(tw)?,
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok((name, decode_column(column_type, &chunk)))
}

/// Unpacks the column chunk for the two types `SHOW SEGMENTS`/`SHOW BLOCKS`
/// declare (BigInt, Varchar).
fn decode_column(column_type: i32, chunk: &[u8]) -> Vec<String> {
    match column_type {
        4 => chunk
            .as_chunks::<8>()
            .0
            .iter()
            .map(|b| i64::from_le_bytes(*b).to_string())
            .collect(),
        9 => {
            let mut out = Vec::new();
            let mut i = 0usize;
            while i + 4 <= chunk.len() {
                let n = u32::from_le_bytes(chunk[i..i + 4].try_into().unwrap()) as usize;
                i += 4;
                if i + n > chunk.len() {
                    break;
                }
                out.push(String::from_utf8_lossy(&chunk[i..i + n]).into_owned());
                i += n;
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Reads a `<Method>_result` REPLY and returns the `SelectResponse`'s
/// column fields as `(name, values)`.
fn read_show_reply<R: Read>(r: &mut R, method: &str) -> Result<Vec<(String, Vec<String>)>> {
    let mut ip = TBinaryInputProtocol::new(r, true);
    let msg = ip.read_message_begin().map_err(tw)?;
    assert_eq!(msg.name, method);
    ip.read_struct_begin().map_err(tw)?;
    let mut out = Vec::new();
    loop {
        let f = ip.read_field_begin().map_err(tw)?;
        if f.field_type == TType::Stop {
            break;
        }
        if f.id == Some(0) && f.field_type == TType::Struct {
            ip.read_struct_begin().map_err(tw)?;
            loop {
                let g = ip.read_field_begin().map_err(tw)?;
                if g.field_type == TType::Stop {
                    break;
                }
                if g.id == Some(4) && g.field_type == TType::List {
                    let list = ip.read_list_begin().map_err(tw)?;
                    for _ in 0..list.size {
                        out.push(read_column_field(&mut ip)?);
                    }
                } else {
                    ip.skip(g.field_type).map_err(tw)?;
                }
                ip.read_field_end().map_err(tw)?;
            }
            ip.read_struct_end().map_err(tw)?;
        } else {
            ip.skip(f.field_type).map_err(tw)?;
        }
        ip.read_field_end().map_err(tw)?;
    }
    ip.read_struct_end().map_err(tw)?;
    Ok(out)
}

/// Writes a `Show*Request { session_id, db_name, table_name, segment_id? }`
/// CALL and returns the decoded reply.
async fn show_call(
    addr: &str,
    method: &str,
    table: &str,
    segment: Option<i64>,
) -> Result<Vec<(String, Vec<String>)>> {
    // A real session: the server rejects an id it never handed out.
    let session_id = connect(addr, CURRENT_VERSION_INDEX).await?.session_id;
    let (addr, method, table) = (addr.to_string(), method.to_string(), table.to_string());
    // The exchange is synchronous - the thrift reply has no length prefix,
    // so it is read up to the message's own end - hence the blocking pool.
    executor::scheduler()
        .spawn_blocking(move || show_call_blocking(&addr, &method, &table, session_id, segment))
        .await
}

fn show_call_blocking(
    addr: &str,
    method: &str,
    table: &str,
    session_id: i64,
    segment: Option<i64>,
) -> Result<Vec<(String, Vec<String>)>> {
    use std::io::Write;
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    let mut buf = Vec::new();
    {
        let mut o = TBinaryOutputProtocol::new(&mut buf, true);
        o.write_message_begin(&TMessageIdentifier::new(method, TMessageType::Call, 7))
            .map_err(tw)?;
        o.write_struct_begin(&TStructIdentifier::new(format!("{method}_args")))
            .map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
            .map_err(tw)?;
        o.write_struct_begin(&TStructIdentifier::new(format!("{method}Request")))
            .map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
            .map_err(tw)?;
        o.write_i64(session_id).map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("db_name", TType::String, 2i16))
            .map_err(tw)?;
        o.write_string("default_db").map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_begin(&TFieldIdentifier::new("table_name", TType::String, 3i16))
            .map_err(tw)?;
        o.write_string(table).map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        if let Some(segment) = segment {
            o.write_field_begin(&TFieldIdentifier::new("segment_id", TType::I64, 4i16))
                .map_err(tw)?;
            o.write_i64(segment).map_err(tw)?;
            o.write_field_end().map_err(tw)?;
        }
        o.write_field_stop().map_err(tw)?;
        o.write_struct_end().map_err(tw)?;
        o.write_field_end().map_err(tw)?;
        o.write_field_stop().map_err(tw)?;
        o.write_struct_end().map_err(tw)?;
        o.flush().map_err(tw)?;
    }
    stream.write_all(&buf).map_err(io)?;
    read_show_reply(&mut stream, method)
}

/// `ShowSegments`/`ShowBlocks` report the real segment and block metadata
/// (`physical_show_segments_impl.cpp`, `physical_show_blocks_impl.cpp`):
/// one row per live segment with its row count, and one row per block of
/// that segment with the block's row count — not `rows / 8192`.
/// `ShowSegments`/`ShowBlocks` report the real segment and block metadata
/// A session id the server never handed out is `SessionNotFound` (3034),
/// and `Disconnect` really removes one - the reference keeps sessions in a
/// static map keyed by id, so a stale id must stop working.
#[tokio::test]
async fn an_unknown_session_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let server = Server::bind_with_engine("127.0.0.1:0", engine).unwrap();
    let addr = server.local_addr().unwrap();
    // A task on this test's runtime: it owns the listener, so it is
    // `Send + 'static`, and the test outlives it.
    tokio::spawn(server.serve());

    // `ListDatabase` is a business RPC: it takes the session id and its
    // reply carries `error_code`, so a rejected session is observable here
    // (unlike `Disconnect`, which is idempotent by design).
    let call_with = async |session_id: i64| -> Result<(i64, String)> {
        // The exchange is synchronous (a thrift reply is read to the
        // message's own end), so it runs on the blocking pool.
        let addr = addr.clone();
        executor::scheduler()
            .spawn_blocking(move || list_database_call(&addr, session_id))
            .await
    };
    #[allow(clippy::items_after_statements)]
    fn list_database_call(addr: &str, session_id: i64) -> Result<(i64, String)> {
        use std::io::Write;
        let mut stream = std::net::TcpStream::connect(addr).map_err(io)?;
        let mut buf = Vec::new();
        {
            let mut o = TBinaryOutputProtocol::new(&mut buf, true);
            o.write_message_begin(&TMessageIdentifier::new(
                "ListDatabase",
                TMessageType::Call,
                9,
            ))
            .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new("ListDatabase_args"))
                .map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
                .map_err(tw)?;
            o.write_struct_begin(&TStructIdentifier::new("ListDatabaseRequest"))
                .map_err(tw)?;
            o.write_field_begin(&TFieldIdentifier::new("session_id", TType::I64, 1i16))
                .map_err(tw)?;
            o.write_i64(session_id).map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
            o.write_field_end().map_err(tw)?;
            o.write_field_stop().map_err(tw)?;
            o.write_struct_end().map_err(tw)?;
        }
        stream.write_all(&buf).map_err(io)?;
        let mut i = TBinaryInputProtocol::new(&mut stream, true);
        i.read_message_begin().map_err(tw)?;
        i.read_struct_begin().map_err(tw)?; // ListDatabase_result
        let success = i.read_field_begin().map_err(tw)?;
        if success.field_type != TType::Struct {
            return Err(Error::Invalid("expected success struct".into()));
        }
        i.read_struct_begin().map_err(tw)?; // ListDatabaseResponse
        let (mut code, mut msg) = (0i64, String::new());
        loop {
            let f = i.read_field_begin().map_err(tw)?;
            if f.field_type == TType::Stop {
                break;
            }
            match f.id {
                Some(1) => code = i.read_i64().map_err(tw)?,
                Some(2) => msg = i.read_string().map_err(tw)?,
                _ => i.skip(f.field_type).map_err(tw)?,
            }
            i.read_field_end().map_err(tw)?;
        }
        Ok((code, msg))
    }

    // An id nobody opened.
    let (code, msg) = call_with(999_999).await.unwrap();
    assert_eq!(code, 3034);
    assert!(msg.contains("isn't found"), "{msg}");

    // A session that exists answers ...
    let session_id = connect(&addr, CURRENT_VERSION_INDEX)
        .await
        .unwrap()
        .session_id;
    assert_ne!(call_with(session_id).await.unwrap().0, 3034);

    // ... and stops answering once it is disconnected.
    let _ = disconnect(&addr, session_id).await;
    assert_eq!(call_with(session_id).await.unwrap().0, 3034);
}

/// `ShowSegments`/`ShowBlocks` report the real segment and block metadata
/// (`physical_show_segments_impl.cpp`, `physical_show_blocks_impl.cpp`):
/// one row per live segment with its row count, and one row per block of
/// that segment with the block's row count — not `rows / 8192`.
#[test]
fn thrift_show_segments_and_blocks_report_real_metadata() {
    with_server_stack(thrift_show_segments_and_blocks_report_real_metadata_async);
}

async fn thrift_show_segments_and_blocks_report_real_metadata_async() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine.execute("CREATE TABLE t (id INT);").await.unwrap();
    // An `INSERT` appends to the open segment; a `COPY` seals the segment
    // it writes, so `INSERT` + `COPY` leaves two segments of one row each
    // (the C++ row-id allocator behaves the same way).
    engine.execute("INSERT INTO t VALUES (1);").await.unwrap();
    let csv = dir.path().join("one_row.csv");
    std::fs::write(&csv, "2\n").unwrap();
    engine
        .execute(&format!(
            "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
            csv.display()
        ))
        .await
        .unwrap();
    let segments = engine.segments("t");
    assert_eq!(segments.len(), 2, "{segments:?}");
    // Blocks are materialised by the C++-format mirror (a flush or
    // checkpoint), as in the reference.
    engine.flush().await.unwrap();
    let segment0 = segments[0].0;
    let blocks = engine.block_ids("t", segment0);
    assert!(!blocks.is_empty(), "flush must create blocks");
    let block_rows = engine.block_row_count("t", segment0, blocks[0] as u16);

    let server = Server::bind_with_engine("127.0.0.1:0", engine.clone()).unwrap();
    let addr = server.local_addr().unwrap();
    // A task on this test's runtime: it owns the listener, so it is
    // `Send + 'static`, and the test outlives it.
    tokio::spawn(server.serve());

    let cols = show_call(&addr, "ShowSegments", "t", None).await.unwrap();
    let names: Vec<&str> = cols.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        SHOW_SEGMENTS_COLUMNS.to_vec(),
        "C++ physical_show_impl.cpp:112 column set"
    );
    let ids = &cols[0].1;
    let status = &cols[1].1;
    let sizes = &cols[2].1;
    let rows = &cols[3].1;
    assert_eq!(ids.len(), 2, "{cols:?}");
    assert_eq!(rows, &vec!["1".to_string(), "1".to_string()], "{cols:?}");
    // Real on-disk size, formatted like `Utility::FormatByteSize`.
    assert!(sizes.iter().all(|s| s.ends_with('B')), "{sizes:?}");
    // The reference's status cell is the removed `SegmentEntry::status_`.
    assert_eq!(status, &vec!["No value".to_string(); 2]);

    let cols = show_call(&addr, "ShowBlocks", "t", Some(i64::from(segment0)))
        .await
        .unwrap();
    let names: Vec<&str> = cols.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        SHOW_BLOCKS_COLUMNS.to_vec(),
        "C++ physical_show_impl.cpp:130 column set"
    );
    let ids = &cols[0].1;
    assert_eq!(ids.len(), blocks.len(), "{cols:?}");
    assert_eq!(ids[0], blocks[0].to_string());
    assert_eq!(
        cols[2].1[0],
        block_rows.unwrap_or(0).to_string(),
        "the block's real row count"
    );
    assert!(cols[1].1[0].ends_with('B'), "{:?}", cols[1].1);
}

/// A float value must reach the engine as a *float*, or the sign of a
/// negative zero is lost: `f.to_string()` renders `-0.0` as `-0`, and the
/// lexer reads `-0` as an **integer** (`Token::Int(0)`). The reference
/// stores the f32 `-0.0` (0x800000); the port stored `+0.0` (0x000000).
#[test]
fn a_negative_zero_stays_a_float() {
    assert_eq!(ValueLit::Float(-0.0).to_sql(), "-0.0");
    // The lexer must read it back as a float, not as the integer 0.
    let tokens = parser::lexer::tokenize("-0.0").unwrap();
    assert!(
        tokens.iter().any(|t| matches!(
            t,
            parser::lexer::Token::Float(f) if f.is_sign_negative() && *f == 0.0
        )),
        "{tokens:?}"
    );
    // A whole float keeps its fractional part too, so it is a float literal.
    assert_eq!(ValueLit::Float(1.0).to_sql(), "1.0");
    assert_eq!(ValueLit::Float(1.5).to_sql(), "1.5");
}

/// A session whose client vanished is reaped; a live one is not.
///
/// `volo` gives the handler no end-of-connection hook, so without this the
/// table grows with every client that ever connected — and each entry also
/// pins the engine-side session.
#[test]
fn idle_sessions_are_reaped() {
    let mut open: HashMap<i64, LiveSession> = HashMap::new();
    open.insert(
        1,
        LiveSession {
            client_version: 1,
            last_active_ms: 1_000,
            in_flight: 0,
        },
    );
    open.insert(
        2,
        LiveSession {
            client_version: 1,
            last_active_ms: 1_000 + SESSION_TTL_MS + 1,
            in_flight: 0,
        },
    );
    // A third session expired too, but has a request in flight: a statement
    // running past the TTL is proof the client is there, so it stays.
    open.insert(
        3,
        LiveSession {
            client_version: 1,
            last_active_ms: 1_000,
            in_flight: 1,
        },
    );
    // At a moment after session 1 expired but while session 2 is fresh.
    let reaped = reap_idle_sessions(&mut open, 1_000 + SESSION_TTL_MS);
    assert!(!open.contains_key(&1), "the silent session must be dropped");
    assert!(open.contains_key(&2), "the live session must stay");
    assert!(
        open.contains_key(&3),
        "a session running a request must not be reaped"
    );
    // The ids are returned so the caller can release the engine's half:
    // without them the engine kept the session (and its database binding)
    // for every client that vanished.
    assert_eq!(reaped, vec![1]);
}

/// `Disconnect` releases both halves of a session, and is idempotent.
#[tokio::test]
async fn disconnect_closes_both_session_maps() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        executor::Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let sid = engine.open_session("default_db");
    let mut map: HashMap<i64, LiveSession> = HashMap::new();
    map.insert(
        sid,
        LiveSession {
            client_version: 1,
            last_active_ms: 0,
            in_flight: 0,
        },
    );
    let sessions = std::sync::RwLock::new(map);
    assert!(engine.session_db(sid).is_some());
    release_session(&sessions, Some(&engine), sid);
    assert!(
        sessions.read().unwrap().is_empty(),
        "server half still holds it"
    );
    assert!(
        engine.session_db(sid).is_none(),
        "engine half still holds it"
    );
    // A second Disconnect for the same id must not fail or panic.
    release_session(&sessions, Some(&engine), sid);
}

/// The `DropIndex` RPC drops the index of the table its request names
/// (`DropIndexRequest.table_name`, which the SDK's `table.drop_index`
/// fills): `t1`'s index of the same name stays.
#[test]
fn thrift_drop_index_drops_from_the_named_table() {
    with_server_stack(thrift_drop_index_drops_from_the_named_table_async);
}

async fn thrift_drop_index_drops_from_the_named_table_async() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    for sql in [
        "CREATE TABLE t1 (id INTEGER, doc VARCHAR);",
        "CREATE TABLE t2 (id INTEGER, doc VARCHAR);",
        "CREATE INDEX ft_a ON t1 (doc) USING FULLTEXT;",
        "CREATE INDEX ft_a ON t2 (doc) USING FULLTEXT;",
    ] {
        engine.execute(sql).await.unwrap();
    }
    // `DropIndex_args { 1: DropIndexRequest { db_name, table_name, index_name } }`
    let mut buf = Vec::new();
    {
        let mut o = TBinaryOutputProtocol::new(&mut buf, true);
        o.write_struct_begin(&TStructIdentifier::new("DropIndex_args"))
            .unwrap();
        o.write_field_begin(&TFieldIdentifier::new("request", TType::Struct, 1i16))
            .unwrap();
        o.write_struct_begin(&TStructIdentifier::new("DropIndexRequest"))
            .unwrap();
        for (field, id, value) in [
            ("db_name", 1i16, "default_db"),
            ("table_name", 2, "t2"),
            ("index_name", 3, "ft_a"),
        ] {
            o.write_field_begin(&TFieldIdentifier::new(field, TType::String, id))
                .unwrap();
            o.write_string(value).unwrap();
            o.write_field_end().unwrap();
        }
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.write_field_end().unwrap();
        o.write_field_stop().unwrap();
        o.write_struct_end().unwrap();
        o.flush().unwrap();
    }
    let sessions = RwLock::new(HashMap::new());
    let next_session = AtomicI64::new(1);
    let peer = PeerManager::new("leader", "127.0.0.1", 0);
    let response = dispatch_arm(
        "DropIndex",
        &buf,
        Some(engine.clone()),
        &sessions,
        &next_session,
        &peer,
    )
    .await
    .unwrap();
    let ArmResponse::Common(response) = response else {
        panic!("DropIndex answers with a CommonResponse");
    };
    assert_eq!(response.error_code, OK, "{}", response.error_msg);
    assert!(engine.show_index_info("default_db.t1", "ft_a").is_some());
    assert!(engine.show_index_info("default_db.t2", "ft_a").is_none());
}

/// `json_contains(col, value)` is a boolean-valued function: the C++ filter
/// grammar accepts it as a predicate on its own (and as an AND/OR operand),
/// so the SDK's `FilterExpression` tree must not be rejected as a
/// non-boolean filter.
#[test]
fn json_contains_is_a_boolean_filter_predicate() {
    assert!(is_boolean_fn("json_contains"));
    assert!(is_boolean_fn("JSON_CONTAINS"));
    assert!(is_boolean_fn("json_exists_path"));
    let expr = PExpr::Call(
        "json_contains".to_string(),
        vec![
            PExpr::Column("compilation_template_ids".to_string()),
            PExpr::Value(ValueLit::Str("\"tpl-1\"".to_string())),
        ],
    );
    assert!(is_predicate_pexpr(&expr));
}

fn multivector_wire(comment: &str) -> ColumnDefWire {
    ColumnDefWire {
        id: 0,
        name: "MV".into(),
        default: None,
        not_null: false,
        logic_type: 16, // LogicType::MultiVector
        physical: PhysicalWire::Embedding {
            dimension: 64,
            element_type: 6, // ElementType::Float32 -> FLOAT
        },
        comment: comment.into(),
    }
}

#[test]
fn column_def_of_wire_type_options_multivector_with() {
    let col = multivector_wire("infinity:type_options=STORAGE=SCALAR_U8, MIN=-1, MAX=1");
    let def = column_def_of_wire(&col).unwrap();
    assert!(
        def.type_text.contains("WITH (STORAGE=SCALAR_U8"),
        "type_text = {}",
        def.type_text
    );
    assert!(def.type_text.contains("MIN=-1") && def.type_text.contains("MAX=1"));
    assert!(def.type_text.starts_with("MULTIVECTOR("));
    assert_eq!(def.comment, None);
    assert_eq!(def.sparse_store, None);
    let codec = storage::definition::multivector::codec_of_type_text(&def.type_text).unwrap();
    assert_eq!(codec.storage.name(), "SCALAR_U8");
    assert_eq!((codec.min, codec.max), (-1.0, 1.0));
}

#[test]
fn column_def_of_wire_type_options_quoted_and_signed_values_normalized() {
    let col = multivector_wire("infinity:type_options=STORAGE='SCALAR_U8', MIN = -2.5, MAX = +3.5");
    let def = column_def_of_wire(&col).unwrap();
    assert_eq!(
        def.type_text,
        "MULTIVECTOR(FLOAT, 64) WITH (STORAGE=SCALAR_U8, MIN=-2.5, MAX=+3.5)"
    );
    let codec = storage::definition::multivector::codec_of_type_text(&def.type_text).unwrap();
    assert_eq!((codec.min, codec.max), (-2.5, 3.5));

    // Aliases and quoted enum values resolve to the canonical codec names.
    let pq = multivector_wire(
        "infinity:type_options=STORAGE=\"IVF_PQ\", SUBSPACES=8, BITS=4, COARSE_CENTROIDS=16, NORMS='yes', TRAIN_TOKENS=1024",
    );
    let def = column_def_of_wire(&pq).unwrap();
    assert!(def.type_text.contains("STORAGE=IVFPQ"), "{}", def.type_text);
    assert!(def.type_text.contains("NORMS=TRUE"), "{}", def.type_text);
    let codec = storage::definition::multivector::codec_of_type_text(&def.type_text).unwrap();
    assert_eq!(codec.storage.name(), "IVFPQ");
    assert!(codec.norms);
    assert_eq!(codec.bits, 4);
    assert_eq!(codec.coarse_centroids, 16);
}

#[test]
fn column_def_of_wire_type_options_rejects_invalid_and_dangerous_items() {
    for opts in [
        // SQL injection / unterminated quote / statement separator
        "STORAGE=SCALAR_U8'); DROP TABLE t;--",
        "STORAGE='SCALAR_U8",
        "STORAGE=F16; DROP TABLE t",
        // Unknown option keys and values must error, not be dropped
        "STORAGE='ZLIB'",
        "NOT_AN_OPTION",
        "UNKNOWN_KEY=1",
        "MIN=abc",
        "MIN=NaN",
        // Duplicate options could silently override the requested range
        "STORAGE=SCALAR_U8, MIN=-1, MIN=0, MAX=1",
        // Range that violates codec rules
        "STORAGE=SCALAR_U8, MIN=1, MAX=-1",
    ] {
        let col = multivector_wire(&format!("infinity:type_options={opts}"));
        let res = column_def_of_wire(&col).and_then(|def| {
            storage::definition::multivector::codec_of_type_text(&def.type_text)?;
            Ok(def)
        });
        let err = res
            .err()
            .unwrap_or_else(|| panic!("expected error for {opts}"));
        assert!(!err.to_string().is_empty(), "opts = {opts}");
    }
}

#[test]
fn column_def_of_wire_type_options_sparse_store() {
    let col = ColumnDefWire {
        id: 0,
        name: "SP".into(),
        default: None,
        not_null: false,
        logic_type: 15, // LogicType::Sparse
        physical: PhysicalWire::Sparse {
            dimension: 50370,
            element_type: 6, // FLOAT
            index_type: 4,   // INT32
        },
        comment: "infinity:type_options=SORTED".into(),
    };
    let def = column_def_of_wire(&col).unwrap();
    assert_eq!(def.sparse_store, Some(parser::SparseStore::Sorted));
    assert!(!def.type_text.contains("WITH"));
    assert_eq!(def.comment, None);

    let sort_col = ColumnDefWire {
        comment: "infinity:type_options=sort".into(),
        ..col.clone()
    };
    assert_eq!(
        column_def_of_wire(&sort_col).unwrap().sparse_store,
        Some(parser::SparseStore::Sort)
    );

    // Malformed injection is rejected rather than silently dropped.
    let evil_col = ColumnDefWire {
        comment: "infinity:type_options=STORAGE=SCALAR_U8'); DROP TABLE t;--".into(),
        ..col.clone()
    };
    assert!(column_def_of_wire(&evil_col).is_err());
}

#[test]
fn column_def_of_wire_plain_comment_unchanged() {
    let col = ColumnDefWire {
        id: 1,
        name: "C".into(),
        default: None,
        not_null: true,
        logic_type: 3,
        physical: PhysicalWire::None,
        comment: "a normal comment".into(),
    };
    let def = column_def_of_wire(&col).unwrap();
    assert_eq!(def.comment.as_deref(), Some("a normal comment"));
    assert_eq!(def.sparse_store, None);
    assert_eq!(def.type_text, "INTEGER");
}
