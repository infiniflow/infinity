use super::*;
use tempfile::tempdir;

/// A fusion entry arrives **inside** the search array, which is how the SDK
/// sends it; the top-level `fusion` key is only a fallback.
///
/// Reading only the top-level key ignored every SDK request, so a
/// two-match query answered as a weighted sum with the default topn
/// instead of the fusion the client asked for — and answered 200.
#[test]
fn a_search_array_fusion_entry_is_honoured() {
    let body = parse_json(
        r#"{"search":[
                 {"match_method":"dense","fields":"c1","query_vector":[0.1,0.2],"topn":3},
                 {"match_method":"text","fields":"c2","matching_text":"x","topn":4},
                 {"fusion_method":"rrf","topn":2}
               ]}"#,
    )
    .unwrap();
    let Statement::Select { search, .. } = docs_select(&body, "db", "t").unwrap() else {
        panic!("expected a SELECT");
    };
    let clause = search.expect("the search clause must survive");
    assert_eq!(clause.matches.len(), 2, "two matches, not three");
    assert_eq!(clause.fusion.as_deref(), Some("rrf"));
    assert_eq!(clause.fusion_params.as_deref(), Some("topn=2"));
    assert_eq!(clause.fusions, [("rrf".to_string(), "topn=2".to_string())]);
}

/// `output: ["_row_id"]` is answered as `ROW_ID`, like the reference.
///
/// The reference rewrites the four REST pseudo-columns to their function
/// spelling before planning (`https://.../http_search_impl.cpp:656`), and
/// the result column carries the **function's** name. Treating `_row_id` as
/// a plain column made REST answer `_row_id` where Thrift answers `ROW_ID`
/// for the same query.
#[test]
fn the_rest_row_id_output_is_planned_as_the_row_id_function() {
    let body = parse_json(r#"{"output":["_row_id","c1"]}"#).unwrap();
    let Statement::Select { items, .. } = docs_select(&body, "db", "t").unwrap() else {
        panic!("expected a SELECT");
    };
    let first = format!("{:?}", items[0]);
    assert!(
        first.contains("row_id") && !first.contains("_row_id"),
        "the projection must be the function, got {first}"
    );
    // The other three keep their mapping.
    for (alias, func) in [
        ("_score", "score"),
        ("_distance", "distance"),
        ("_similarity", "similarity"),
    ] {
        let body = parse_json(&format!(r#"{{"output":["{alias}"]}}"#)).unwrap();
        let Statement::Select { items, .. } = docs_select(&body, "db", "t").unwrap() else {
            panic!("expected a SELECT");
        };
        let text = format!("{:?}", items[0]);
        assert!(text.contains(func), "{alias} -> {text}");
    }
}

/// A fusion `params` value that is not a key/value set is rejected.
///
/// The executor reads only `key=value` tokens and silently skips anything
/// else, so a scalar `params` (or an array) used to run the query with
/// default fusion settings and answer rows. The REST layer has to refuse it,
/// as it refuses every other malformed search field.
#[test]
fn a_non_object_fusion_params_is_rejected() {
    for bad in ["7", "[1,2]", "true"] {
        let body = parse_json(&format!(
            r#"{{"search":[
                     {{"match_method":"dense","fields":"c1","query_vector":[0.1,0.2],"topn":3}},
                     {{"match_method":"text","fields":"c2","matching_text":"x","topn":4}},
                     {{"fusion_method":"rrf","topn":2,"params":{bad}}}
                   ]}}"#
        ))
        .unwrap();
        assert!(
            docs_select(&body, "db", "t").is_err(),
            "params = {bad} must be rejected"
        );
    }
    // An object and an empty object are both fine.
    let body = parse_json(
        r#"{"search":[
                 {"match_method":"dense","fields":"c1","query_vector":[0.1,0.2],"topn":3},
                 {"match_method":"text","fields":"c2","matching_text":"x","topn":4},
                 {"fusion_method":"weighted_sum","topn":2,"params":{"weights":"0.6,0.4"}}
               ]}"#,
    )
    .unwrap();
    let Statement::Select { search, .. } = docs_select(&body, "db", "t").unwrap() else {
        panic!("expected a SELECT");
    };
    let clause = search.expect("search clause");
    assert!(
        clause
            .fusion_params
            .as_deref()
            .unwrap_or_default()
            .contains("weights=0.6,0.4"),
        "{:?}",
        clause.fusion_params
    );
}

/// Two matches without a fusion are ambiguous; the reference rejects the
/// request instead of picking a default (`search_expr.cpp:70-77`).
#[test]
fn two_matches_without_fusion_are_rejected() {
    let body = parse_json(
        r#"{"search":[
                 {"match_method":"dense","fields":"c1","query_vector":[0.1,0.2],"topn":3},
                 {"match_method":"text","fields":"c2","matching_text":"x","topn":4}
               ]}"#,
    )
    .unwrap();
    let err = docs_select(&body, "db", "t").expect_err("must be rejected");
    // `err_response` answers HTTP 500 and puts the engine code in the body.
    assert!(
        err.1.contains("\"error_code\":3075"),
        "unexpected error body: {}",
        err.1
    );
}

/// A standalone node, the same registry `Server::bind` installs.
fn leader() -> PeerManager {
    PeerManager::new("leader", "127.0.0.1", 23820)
}

/// The two legal JSON spellings of one string must decode to the same
/// bytes. A character above the BMP arrives as a UTF-16 surrogate pair
/// (`\ud83d\ude00`); decoding the halves one at a time gave two U+FFFD and
/// stored `��` for `😀`, so a REST import silently corrupted every such
/// row while still answering 200.
#[test]
fn json_escapes_decode_utf16_surrogate_pairs() {
    let direct = parse_json("{\"body\":\"A\u{1F600}B\"}").unwrap();
    let escaped = parse_json("{\"body\":\"A\\ud83d\\ude00B\"}").unwrap();
    let text = |j: &Json| j.get("body").and_then(Json::as_str).unwrap().to_string();
    assert_eq!(text(&escaped), "A\u{1F600}B");
    assert_eq!(text(&escaped), text(&direct));
    // A pair at the very start and the end of the string, and back to back.
    assert_eq!(
        text(&parse_json("{\"body\":\"\\ud83d\\ude00\\ud83d\\ude01\"}").unwrap()),
        "\u{1F600}\u{1F601}"
    );
    // A BMP escape still works, including one that is itself a two-byte char.
    assert_eq!(
        text(&parse_json("{\"body\":\"\\u00e9\\u4e2d\"}").unwrap()),
        "é中"
    );
}

/// `/query` has to decode the same escapes the REST routes do. Its own
/// hand-rolled scanner copied the byte after a backslash verbatim, so
/// `\u00fa` (what Python's `json.dumps` emits for `ú` by default) reached
/// the parser as `u00fa` - every non-ASCII character in a bulk import lost
/// its backslash and the row grew by up to 12 characters per code point.
#[test]
fn the_query_route_decodes_unicode_escapes() {
    // The exact byte sequence a default `json.dumps({"sql": ...})` sends.
    let body = "{\"sql\":\"SELECT 'Arkt\\u00far' AS x;\"}";
    assert_eq!(
        sql_of(parse_json(body).expect("json")).as_deref(),
        Some("SELECT 'Arktúr' AS x;")
    );
    // A non-BMP character arrives as a surrogate pair inside the SQL text.
    let body = "{\"sql\":\"SELECT '\\ud83d\\ude00';\"}";
    assert_eq!(
        sql_of(parse_json(body).expect("json")).as_deref(),
        Some("SELECT '😀';")
    );
    // Ordinary escapes still work, and a missing field is still None.
    let body = "{\"sql\":\"a\\nb\"}";
    assert_eq!(
        sql_of(parse_json(body).expect("json")).as_deref(),
        Some("a\nb")
    );
    assert!(sql_of(parse_json("{}").expect("json")).is_none());
    assert!(parse_json("not json").is_none());

    // The document must be the whole body: trailing content is malformed,
    // trailing whitespace is not.
    assert!(
        parse_json("{\"body\":\"x\"}junk").is_none(),
        "trailing content must be rejected"
    );
    assert!(
        parse_json("{\"body\":\"x\"}  \n\t").is_some(),
        "trailing whitespace is still a valid body"
    );
    // A raw control byte inside a string is not JSON: RFC 8259 requires
    // U+0000..=U+001F to be escaped. Accepting one let `/query` run SQL
    // from a body that no reader would have accepted.
    assert!(
        parse_json("{\"a\":\"x\u{1}y\"}").is_none(),
        "a raw control byte must be rejected"
    );
    // The escaped spelling is still fine.
    assert!(parse_json("{\"a\":\"x\\u0001y\"}").is_some());

    // Unknown escape letters are rejected: `\q` is not a JSON escape, and
    // copying the byte through turned it into a plain `q`.
    assert!(
        parse_json("{\"body\":\"a\\q\"}").is_none(),
        "an unknown escape must be rejected"
    );
    assert_eq!(
        sql_of(parse_json("{\"body\":\"a\\\\b\\/c\\\"d\"}").expect("json")).as_deref(),
        None,
        "a valid body with the three escaping characters still parses"
    );

    // Numbers follow the JSON grammar: `007` and `1.` are not JSON.
    assert!(parse_json("{\"n\":007}").is_none(), "leading zero");
    assert!(parse_json("{\"n\":1.}").is_none(), "trailing dot");
    assert!(parse_json("{\"n\":+1}").is_none(), "leading plus");
    assert!(parse_json("{\"n\":-1.5e-3}").is_some(), "a normal number");
    assert!(parse_json("{\"n\":0}").is_some(), "zero is fine");

    // Nesting is bounded: a body deep enough to overflow the parser's
    // stack is rejected instead of aborting the process.
    let deep = format!("{{\"unused\":{}{}}}", "[".repeat(200), "]".repeat(200));
    assert!(parse_json(&deep).is_none(), "deep nesting must be rejected");
    let shallow = format!(
        "{{\"unused\":{}{},\"sql\":\"SELECT 1;\"}}",
        "[".repeat(8),
        "]".repeat(8)
    );
    assert!(
        sql_of(parse_json(&shallow).expect("json")).is_some(),
        "ordinary nesting still parses"
    );

    // Only RFC 8259 whitespace counts: vertical tab and form feed are not
    // JSON whitespace, so they are trailing content and must be rejected.
    assert!(
        parse_json("{\"body\":\"x\"}\u{0b}").is_none(),
        "vertical tab is not JSON whitespace"
    );
    assert!(
        parse_json("{\"body\":\"x\"}\u{0c}").is_none(),
        "form feed is not JSON whitespace"
    );

    // The route tells the two faults apart: a body `parse_json` rejects is
    // "bad json", a well-formed one without a `sql` string is "missing sql".
    // An unpaired surrogate belongs to the first case even though a `sql`
    // field is present.
    assert!(
        parse_json("{\"sql\":\"SELECT '\\ud83d';\"}").is_none(),
        "an unpaired surrogate is malformed JSON, not a missing field"
    );
    assert!(sql_of(parse_json("{}").expect("json")).is_none());
}

/// A surrogate half with no partner is not a character. Rejecting the body
/// keeps the bad escape out of the store instead of writing U+FFFD where
/// the client meant something else.
#[test]
fn json_escapes_reject_unpaired_surrogates() {
    assert!(parse_json("{\"body\":\"\\ud83d\"}").is_none(), "lone high");
    assert!(parse_json("{\"body\":\"\\ude00\"}").is_none(), "lone low");
    assert!(
        parse_json("{\"body\":\"\\ud83dX\"}").is_none(),
        "high followed by a plain byte"
    );
    assert!(
        parse_json("{\"body\":\"\\ud83d\\ud83d\"}").is_none(),
        "two high halves"
    );
    assert!(
        parse_json("{\"body\":\"\\ud83d\\u0041\"}").is_none(),
        "high followed by a BMP escape"
    );
    // A truncated escape is not an escape either.
    assert!(parse_json("{\"body\":\"\\ud83\"}").is_none(), "short hex");
}

/// `rows_json` must emit valid JSON for any cell, including the control
/// characters a `SELECT` can hand back. A raw U+0001 in a string makes the
/// whole response unparseable.
#[test]
fn json_escape_covers_the_control_characters() {
    let cell = "a\u{1}b\u{1f}c\td".to_string();
    let body = rows_json(&["c".to_string()], &[vec![cell.clone()]]);
    assert!(
        !body.contains('\u{1}') && !body.contains('\u{1f}'),
        "a raw control character reached the body"
    );
    // The reader rejects a raw control character, so parsing the answer is
    // the check that the escaping is complete.
    let parsed = parse_json(&body).expect("the answer is valid JSON");
    let row = match &parsed {
        Json::Obj(fields) => fields
            .iter()
            .find(|(k, _)| k == "rows")
            .map(|(_, v)| v.clone())
            .expect("rows"),
        _ => panic!("object"),
    };
    assert_eq!(
        row,
        Json::Arr(vec![Json::Arr(vec![Json::Str(cell)])]),
        "the cell survives the round trip"
    );
}

#[tokio::test]
async fn route_query_and_health() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    engine
        .execute("CREATE TABLE t (id INT, name VARCHAR);")
        .await
        .unwrap();
    engine
        .execute("INSERT INTO t VALUES (1, 'a');")
        .await
        .unwrap();

    let (s, b) = (route(
        &engine,
        &peer,
        "POST",
        "/query",
        "{\"sql\":\"SELECT * FROM t;\"}",
    ))
    .await;
    assert_eq!(s, 200);
    assert!(b.contains("\"columns\":[\"id\",\"name\"]"), "{b}");
    assert!(b.contains("[\"1\",\"a\"]"), "{b}");

    assert_eq!(
        (route(&engine, &peer, "GET", "/health", "")).await,
        (200, "ok".to_string())
    );
    assert_eq!((route(&engine, &peer, "POST", "/query", "{}")).await.0, 400);
    assert_eq!((route(&engine, &peer, "GET", "/nope", "")).await.0, 404);
}

/// `DELETE …/tables/t2/indexes/ft_a` drops `t2`'s index only: `t1`'s
/// index of the same name keeps answering `MATCH TEXT`.
#[tokio::test]
async fn drop_index_drops_from_the_table_in_the_path() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    for sql in [
        "CREATE TABLE t1 (id INTEGER, doc VARCHAR);",
        "CREATE TABLE t2 (id INTEGER, doc VARCHAR);",
        "INSERT INTO t1 VALUES (1, 'red apple');",
        "CREATE INDEX ft_a ON t1 (doc) USING FULLTEXT;",
        "CREATE INDEX ft_a ON t2 (doc) USING FULLTEXT;",
    ] {
        engine.execute(sql).await.unwrap();
    }
    let path = "/databases/default_db/tables/t2/indexes/ft_a";
    let (s, b) = route(&engine, &peer, "DELETE", path, "{}").await;
    assert_eq!(s, 200, "{b}");
    assert!(engine.show_index_info("default_db.t1", "ft_a").is_some());
    assert!(engine.show_index_info("default_db.t2", "ft_a").is_none());
    engine
        .execute("SELECT id FROM t1 SEARCH MATCH TEXT ('doc', 'apple', 'topn=10');")
        .await
        .expect("t1 keeps its fulltext index");
    // The same request again: `t2` has no `ft_a`, whatever `t1` has.
    let (s, b) = route(&engine, &peer, "DELETE", path, "{}").await;
    assert_ne!(s, 200, "{b}");
    assert!(engine.show_index_info("default_db.t1", "ft_a").is_some());
}

/// A panicking statement answers as an error envelope for that request, and
/// the next request on the same engine still succeeds (`/query` is the only
/// route that runs caller-supplied SQL text).
#[tokio::test]
async fn a_panicking_query_answers_and_the_front_end_keeps_serving() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    engine.execute("CREATE TABLE t (id INT);").await.unwrap();
    engine.execute("INSERT INTO t VALUES (1);").await.unwrap();
    let body = "{\"sql\":\"SELECT * FROM t;\"}";

    engine.arm_injected_panic();
    let (s, b) = (route(&engine, &peer, "POST", "/query", body)).await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("injected panic"), "{b}");

    let (s, b) = (route(&engine, &peer, "POST", "/query", body)).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"rows\""), "{b}");
}

/// `/configs` (`ShowConfigsHandler`, `ShowConfigHandler`,
/// `SetConfigHandler` in `src/network/http_server_impl.cpp`).
#[tokio::test]
async fn http_config_routes() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();

    let (s, b) = (route(&engine, &peer, "GET", "/configs", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.starts_with("{\"cache_result_capacity\":"), "{b}");
    assert!(b.contains("\"log_level\":\"info\""), "{b}");
    assert!(b.contains("\"error_code\":0"), "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/configs/log_level", "")).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b, "{\"log_level\":\"info\",\"error_code\":0}");

    for (value, status) in [("+1", 200), ("9223372036854775808", 500)] {
        let body = format!(r#"{{"compact_interval":"{value}"}}"#);
        let (s, b) = route(&engine, &peer, "POST", "/configs", &body).await;
        assert_eq!(s, status, "{b}");
        let (s, b) = route(&engine, &peer, "GET", "/configs/compact_interval", "").await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b, "{\"compact_interval\":1,\"error_code\":0}");
    }

    let (s, b) = (route(
        &engine,
        &peer,
        "POST",
        "/configs",
        "{\"log_level\":\"debug\"}",
    ))
    .await;
    assert_eq!(s, 200, "{b}");
    let (_, b) = (route(&engine, &peer, "GET", "/configs/log_level", "")).await;
    assert!(b.contains("\"debug\""), "{b}");

    // Unknown knob: the reference's InvalidConfig (1008).
    let (s, b) = (route(&engine, &peer, "GET", "/configs/nope", "")).await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("\"error_code\":1008"), "{b}");
    // Two fields is "No config will be set" (3076).
    let (s, b) = (route(&engine, &peer, "POST", "/configs", "{\"a\":1,\"b\":2}")).await;
    assert!(s != 200, "{b}");
    assert!(b.contains("\"error_code\":3076"), "{b}");
}

/// `/snapshots*` (`ListSnapshotsHandler`, `ShowSnapshotHandler`,
/// `CreateTableSnapshotHandler`, `RestoreTableSnapshotHandler`,
/// `DropSnapshotHandler`).
#[tokio::test]
async fn http_snapshot_routes() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    engine.execute("CREATE TABLE t (id INT);").await.unwrap();
    engine.execute("INSERT INTO t VALUES (1);").await.unwrap();

    let (s, b) = (route(&engine, &peer, "GET", "/snapshots", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"snapshots\":[]"), "{b}");

    let (s, b) = (route(
        &engine,
        &peer,
        "POST",
        "/snapshots",
        "{\"db_name\":\"default_db\",\"table_name\":\"t\",\"snapshot_name\":\"snap0\"}",
    ))
    .await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"error_code\":0"), "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/snapshots", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("{\"name\":\"snap0\"}"), "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/snapshots/snap0", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"snapshot\":{\"name\":\"snap0\"}"), "{b}");

    // Restoring into an existing table fails (DROP TABLE first), so the
    // restore path is exercised after dropping it.
    engine.execute("DROP TABLE t;").await.unwrap();
    let (s, b) = (route(
        &engine,
        &peer,
        "POST",
        "/snapshots/restore",
        "{\"snapshot_name\":\"snap0\"}",
    ))
    .await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        engine.execute("SELECT * FROM t;").await.unwrap().len(),
        1,
        "the restored table serves its rows"
    );

    // Database and system snapshots share the engine's snapshot store.
    let (s, b) = (route(
        &engine,
        &peer,
        "POST",
        "/snapshots/database",
        "{\"db_name\":\"default_db\",\"snapshot_name\":\"dbsnap\"}",
    ))
    .await;
    assert_eq!(s, 200, "{b}");
    let (s, b) = (route(
        &engine,
        &peer,
        "POST",
        "/snapshots/system",
        "{\"snapshot_name\":\"sysnap\"}",
    ))
    .await;
    assert_eq!(s, 200, "{b}");

    let (s, b) = (route(&engine, &peer, "DELETE", "/snapshots/snap0", "")).await;
    assert_eq!(s, 200, "{b}");
    let (s, b) = (route(&engine, &peer, "GET", "/snapshots/snap0", "")).await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("does not exist"), "{b}");
}

/// `/instance/*`: every route the engine can answer serves real rows.
#[tokio::test]
async fn http_instance_routes() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    engine.execute("CREATE TABLE t (id INT);").await.unwrap();
    engine.execute("INSERT INTO t VALUES (1);").await.unwrap();

    let (s, b) = (route(&engine, &peer, "POST", "/instance/flush", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"error_code\":0"), "{b}");

    // The checkpoint wrote the block mirror; reading it back maps the
    // block, so the buffer/objects routes must list the mapping the test
    // itself touched.
    (engine.read_blocks_pruned("t", &[], &[])).await.unwrap();
    let (s, b) = (route(&engine, &peer, "GET", "/instance/buffer", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"error_code\":0"), "{b}");
    assert!(b.contains("\"buffer\":[{\"path\":\""), "{b}");
    assert!(b.contains("/seg_0/blk_0\""), "{b}");
    assert!(b.contains("\"status\":\"Loaded\""), "{b}");
    assert!(b.contains("\"buffered_type\":\"Mmap\""), "{b}");
    assert!(b.contains("\"type\":\"data\""), "{b}");
    assert!(!b.contains("\"size\":0,"), "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/instance/objects", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"objects\":[{\"path\":\""), "{b}");
    assert!(b.contains("/seg_0/blk_0\""), "{b}");

    // The object is addressable by its path suffix (the C++ route takes one
    // path segment, a block path has several).
    let (s, b) = (route(
        &engine,
        &peer,
        "GET",
        "/instance/objects/data/db_1/tbl_0/seg_0/blk_0",
        "",
    ))
    .await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"object\":{\"path\":\""), "{b}");
    assert!(b.contains("\"status\":\"Loaded\""), "{b}");
    let (s, b) = (route(&engine, &peer, "GET", "/instance/objects/data/nope", "")).await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("\"error_code\":3088"), "{b}");

    // Files: the block mirror and the catalog are on disk, with sizes.
    let (s, b) = (route(&engine, &peer, "GET", "/instance/files", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.starts_with("{\"error_code\":0,\"files\":["), "{b}");
    assert!(b.contains("/blk_0/"), "{b}");
    assert!(b.contains("\"object_name\":\""), "{b}");

    // No index / query / transaction exists yet: an empty list, not an error.
    for (path, key) in [
        ("/instance/memindex", "index"),
        ("/instance/queries", "queries"),
        ("/instance/transactions", "transactions"),
        ("/instance/profiles", "profiles"),
    ] {
        let (s, b) = (route(&engine, &peer, "GET", path, "")).await;
        assert_eq!(s, 200, "{path}: {b}");
        assert!(b.contains(&format!("\"{key}\":[")), "{path}: {b}");
    }

    // With profiling on, a finished statement is in the history and is
    // addressable through `SHOW QUERY <id>`.
    let (s, b) = (route(
        &engine,
        &peer,
        "SET",
        "/variables/global",
        "{\"profile\":true}",
    ))
    .await;
    assert_eq!(s, 200, "{b}");
    engine.execute("SELECT 1;").await.unwrap();
    let (s, b) = (route(&engine, &peer, "GET", "/instance/profiles", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"query_kind\":\"SELECT\""), "{b}");
    assert!(b.contains("\"query_text\":\"SELECT 1;\""), "{b}");
    let select_id = engine
        .profiles()
        .iter()
        .find(|p| p.query_kind == "SELECT")
        .expect("the SELECT is in the profile history")
        .query_id;
    let (s, b) = (route(
        &engine,
        &peer,
        "GET",
        &format!("/instance/queries/{select_id}"),
        "",
    ))
    .await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains(&format!("\"query_id\":{select_id}")), "{b}");
    assert!(b.contains("\"query_kind\":\"SELECT\""), "{b}");
    let (s, b) = (route(&engine, &peer, "GET", "/instance/queries/999", "")).await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("\"error_code\":3088"), "{b}");
    let (s, b) = (route(&engine, &peer, "GET", "/instance/transactions/1", "")).await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("\"error_code\":3088"), "{b}");

    // Memory: the port's two real counters.
    let (s, b) = (route(&engine, &peer, "GET", "/instance/memory", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"memory_objects\":\""), "{b}");
    assert!(b.contains("\"memory_allocation\":\""), "{b}");

    // The three routes with no data source keep 501 / 3032, and say what is
    // missing.
    for path in [
        "/instance/logs",
        "/instance/memory/objects",
        "/instance/memory/allocations",
    ] {
        let (s, b) = (route(&engine, &peer, "GET", path, "")).await;
        assert_eq!(s, 501, "{path}: {b}");
        assert!(b.contains("\"error_code\":3032"), "{path}: {b}");
        assert!(b.contains("not supported in this build"), "{path}: {b}");
        assert!(b.contains("needs "), "{path}: {b}");
    }
}

/// `/variables/*`: the listing is the reference's flat object, one name is
/// its own `{"<name>":"<value>"}` body, and SET follows the engine's rules.
#[tokio::test]
async fn http_variable_routes_serve_the_engine_table() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();

    let (s, b) = (route(&engine, &peer, "GET", "/variables/global", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(
        b.starts_with("{\"error_code\":0,\"active_txn_count\":\"0\""),
        "{b}"
    );
    assert!(b.contains("\"schedule_policy\":\"round robin\""), "{b}");
    // A live counter, not a constant: the engine has an RSS and open files.
    assert!(b.contains("\"system_memory_usage\":\""), "{b}");
    assert!(!b.contains("\"system_memory_usage\":\"0\""), "{b}");
    assert!(!b.contains("\"open_file_count\":\"0\""), "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/variables/global/query_count", "")).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b.matches("query_count").count(), 1, "{b}");
    assert!(b.starts_with("{\"error_code\":0,\"query_count\":\""), "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/variables/session", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"connected_timestamp\":\""), "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/variables/session/query_count", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.starts_with("{\"error_code\":0,\"query_count\":\""), "{b}");

    // An unknown name is the reference's "No system variable" error.
    let (s, b) = (route(&engine, &peer, "GET", "/variables/global/nope", "")).await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("No system variable: nope"), "{b}");

    // SET profile works, SET a read-only variable is 3076.
    let (s, b) = (route(
        &engine,
        &peer,
        "SET",
        "/variables/global",
        "{\"profile\":true}",
    ))
    .await;
    assert_eq!(s, 200, "{b}");
    let (_, b) = (route(&engine, &peer, "GET", "/variables/global/profile", "")).await;
    assert!(b.contains("\"profile\":\"true\""), "{b}");
    let (s, b) = (route(
        &engine,
        &peer,
        "SET",
        "/variables/global",
        "{\"query_count\":9}",
    ))
    .await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("\"error_code\":3076"), "{b}");
    // Two fields is "No variable will be set".
    let (s, b) = (route(
        &engine,
        &peer,
        "SET",
        "/variables/global",
        "{\"a\":1,\"b\":2}",
    ))
    .await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("No variable will be set"), "{b}");
    // Session variables are read-only.
    let (s, b) = (route(
        &engine,
        &peer,
        "SET",
        "/variables/session",
        "{\"query_count\":1}",
    ))
    .await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("\"error_code\":3076"), "{b}");
}

/// `/admin/*` (`AdminShowCurrentNodeHandler`, `AdminListAllNodesHandler`,
/// `AdminShowNodeByNameHandler`, `AdminSetNodeRoleHandler`,
/// `AdminRemoveNodeHandler`, `AdminShowNodeConfigsHandler`).
#[tokio::test]
async fn http_admin_routes() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();

    let (s, b) = (route(&engine, &peer, "GET", "/admin/nodes", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.starts_with("{\"error_code\":0,\"nodes\":[{"), "{b}");
    assert!(b.contains("\"name\":\"leader\""), "{b}");
    assert!(b.contains("\"role\":\"leader\""), "{b}");
    assert!(b.contains("\"status\":\"alive\""), "{b}");
    assert!(b.contains("\"address\":\"127.0.0.1:23820\""), "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/admin/node/current", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.starts_with("{\"error_code\":0,\"node\":{"), "{b}");
    assert!(b.contains("\"role\":\"leader\""), "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/admin/node/leader", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"name\":\"leader\""), "{b}");
    let (s, b) = (route(&engine, &peer, "GET", "/admin/node/ghost", "")).await;
    assert_eq!(s, 500, "{b}");

    let (s, b) = (route(
        &engine,
        &peer,
        "POST",
        "/admin/node/current",
        "{\"role\":\"admin\"}",
    ))
    .await;
    assert_eq!(s, 200, "{b}");
    let (_, b) = (route(&engine, &peer, "GET", "/admin/node/current", "")).await;
    assert!(b.contains("\"role\":\"admin\""), "{b}");
    let (s, b) = (route(
        &engine,
        &peer,
        "POST",
        "/admin/node/current",
        "{\"role\":\"nope\"}",
    ))
    .await;
    assert_eq!(s, 500, "{b}");
    let (s, b) = (route(&engine, &peer, "POST", "/admin/node/current", "{}")).await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("Field 'role' is required"), "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/admin/configs", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"log_level\""), "{b}");

    let (s, b) = (route(&engine, &peer, "DELETE", "/admin/node/leader", "")).await;
    assert!(s == 200 || s == 500, "{b}");
    assert!(b.contains("\"error_code\":"), "{b}");

    // The node's variables are the engine's global table.
    let (s, b) = (route(&engine, &peer, "GET", "/admin/variables", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(
        b.starts_with("{\"error_code\":0,\"active_txn_count\":\"0\""),
        "{b}"
    );
    assert!(b.contains("\"schedule_policy\":\"round robin\""), "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/admin/variables/query_count", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.starts_with("{\"error_code\":0,\"query_count\":\""), "{b}");
    let (s, b) = (route(&engine, &peer, "GET", "/admin/variables/nope", "")).await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("No system variable: nope"), "{b}");

    // No log-file directory exists, so the log listing keeps 3032.
    let (s, b) = (route(&engine, &peer, "GET", "/admin/logs", "")).await;
    assert_eq!(s, 501, "{b}");
    assert!(b.contains("\"error_code\":3032"), "{b}");
    assert!(b.contains("needs "), "{b}");
}

/// `GET /segments` / `GET /segments/{id}/blocks` reuse the real
/// `SHOW SEGMENTS` / `SHOW BLOCKS` metadata (`ShowSegmentsListHandler`,
/// `ShowBlocksListHandler`).
/// A request field that reaches the engine as a **fragment** (a `filter`,
/// a projection, a sort key) must not be able to carry a second statement.
///
/// These routes used to render the request to SQL text and hand it to
/// `Engine::execute`, which parses `;`-separated statements: `filter` was
/// `c1 = 1; DROP TABLE victim;` and the drop ran.
#[tokio::test]
async fn a_request_fragment_cannot_run_a_second_statement() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    for t in ["host", "victim"] {
        engine
            .execute(&format!("CREATE TABLE {t} (c1 INT, c2 VARCHAR);"))
            .await
            .unwrap();
    }
    engine
        .execute("INSERT INTO host VALUES (1, 'a'), (2, 'b');")
        .await
        .unwrap();

    let victim_alive = |engine: &Engine| {
        engine
            .catalog()
            .get_table_by_name("default_db.victim")
            .unwrap()
            .is_some()
    };

    // Each of the three `filter` routes, plus the projection/group/sort
    // fragments of the query DSL.
    for (method, path, body) in [
        (
            "GET",
            "/databases/default_db/tables/host/docs",
            "{\"output\":[\"c1\"],\"filter\":\"c1 = 1; DROP TABLE victim;\"}",
        ),
        (
            "DELETE",
            "/databases/default_db/tables/host/docs",
            "{\"filter\":\"c1 = 1; DROP TABLE victim;\"}",
        ),
        (
            "PUT",
            "/databases/default_db/tables/host/docs",
            "{\"update\":{\"c1\":2},\"filter\":\"c1 = 1; DROP TABLE victim;\"}",
        ),
        (
            "GET",
            "/databases/default_db/tables/host/docs",
            "{\"output\":[\"c1\"],\"group_by\":\"c1; DROP TABLE victim;\"}",
        ),
        (
            "GET",
            "/databases/default_db/tables/host/docs",
            "{\"output\":[\"c1\"],\"sort\":[[\"c1; DROP TABLE victim;\",\"asc\"]]}",
        ),
        (
            "GET",
            "/databases/default_db/tables/host/meta",
            "{\"output\":[\"c1\"],\"filter\":\"c1 = 1; DROP TABLE victim;\"}",
        ),
    ] {
        let (status, body) = (route(&engine, &peer, method, path, body)).await;
        assert_ne!(
            status, 200,
            "{method} {path} accepted the injection: {body}"
        );
        assert!(
            victim_alive(&engine),
            "{method} {path} dropped the other table: {body}"
        );
    }

    // A plain filter still works.
    let (status, body) = (route(
        &engine,
        &peer,
        "GET",
        "/databases/default_db/tables/host/docs",
        "{\"output\":[\"c1\"],\"filter\":\"c1 = 2\"}",
    ))
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"c1\":2"), "{body}");

    // A table name carrying a `;` is a name, not statement text.
    let (status, _) = (route(
        &engine,
        &peer,
        "POST",
        "/databases/default_db/tables/host%3B%20DROP%20TABLE%20victim/docs",
        "[{\"c1\":1}]",
    ))
    .await;
    assert_ne!(status, 200);
    assert!(victim_alive(&engine), "an insert dropped the other table");

    // Index names, import/export paths and delimiters are request fields
    // too; each used to be interpolated into statement text. A name that
    // carries `;` is a name now, so the request may legitimately succeed —
    // what must never happen is the second statement running.
    // An export writes a file: keep it inside the test's tempdir so the
    // probe does not leave a fixture in the source tree.
    let export_body = format!(
        "{{\"file_path\":\"{}\",\"file_type\":\"csv\"}}",
        dir.path().join("a.csv; DROP TABLE victim;").display()
    );
    for (method, path, body) in [
            (
                "POST",
                "/databases/default_db/tables/host/indexes/idx%3B%20DROP%20TABLE%20victim",
                "{\"fields\":[\"c1\"],\"index\":{\"type\":\"secondary\"}}",
            ),
            (
                "POST",
                "/databases/default_db/tables/host/indexes/idx",
                "{\"fields\":[\"c1; DROP TABLE victim;\"],\"index\":{\"type\":\"secondary\"}}",
            ),
            (
                "POST",
                "/databases/default_db/tables/host/indexes/idx",
                "{\"fields\":[\"c1\"],\"index\":{\"type\":\"secondary\",\"x\":\"1; DROP TABLE victim;\"}}",
            ),
            (
                "DELETE",
                "/databases/default_db/tables/host/indexes/idx%3B%20DROP%20TABLE%20victim",
                "",
            ),
            (
                "PUT",
                "/databases/default_db/tables/host",
                "{\"file_path\":\"a.csv; DROP TABLE victim;\",\"file_type\":\"csv\"}",
            ),
            (
                "PUT",
                "/databases/default_db/tables/host",
                "{\"file_path\":\"a.csv\",\"file_type\":\"csv; DROP TABLE victim;\"}",
            ),
            (
                "GET",
                "/databases/default_db/table/host",
                export_body.as_str(),
            ),
        ] {
            let (status, body) = (route(&engine, &peer, method, path, body)).await;
            assert!(
                victim_alive(&engine),
                "{method} {path} dropped the other table ({status}): {body}"
            );
        }
}

/// The REST mutation and query DSL must keep the semantics the statement
/// text gave it: an empty filter is "all rows" but a blank one is an error,
/// a literal that looks like a pseudo-column stays a literal, and an offset
/// without a limit still returns the rows after it.
#[tokio::test]
async fn rest_dsl_keeps_the_text_path_semantics() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    let route_of = async |method: &str, path: &str, body: &str| {
        route(&engine, &peer, method, path, body).await
    };
    engine
        .execute(
            "CREATE TABLE dsl (c1 INT, label VARCHAR); \
                 INSERT INTO dsl VALUES (1, '_score'), (2, 'score()'), (3, 'plain');",
        )
        .await
        .unwrap();
    let rows = async |sql: &str| -> Vec<Vec<String>> {
        engine
            .execute(sql)
            .await
            .unwrap()
            .into_iter()
            .find_map(|r| match r {
                QueryResult::Rows { .. } => Some(r.rows_text()),
                _ => None,
            })
            .unwrap_or_default()
    };

    // A whitespace-only filter is not "match everything".
    let (s, b) = route_of(
        "DELETE",
        "/databases/default_db/tables/dsl/docs",
        "{\"filter\":\"   \"}",
    )
    .await;
    assert_ne!(s, 200, "a blank filter must not delete every row: {b}");
    assert_eq!(
        rows("SELECT c1 FROM dsl;").await.len(),
        3,
        "rows were deleted"
    );

    // A string literal that spells a pseudo-column keeps its value:
    // rewriting the text before parsing would turn `'_score'` into
    // `'score()'` and delete the wrong row.
    let (s, b) = route_of(
        "DELETE",
        "/databases/default_db/tables/dsl/docs",
        "{\"filter\":\"label = '_score'\"}",
    )
    .await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        rows("SELECT c1 FROM dsl;").await,
        vec![vec!["2".to_string()], vec!["3".to_string()]],
        "the wrong row was deleted"
    );

    // An offset without a limit returns every row after it. Two rows are
    // left at this point, so `offset: 1` yields exactly the second one.
    let (s, b) = route_of(
        "GET",
        "/databases/default_db/tables/dsl/docs",
        "{\"output\":[\"c1\"],\"offset\":1}",
    )
    .await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"c1\":3"), "the row after the offset: {b}");
    assert!(!b.contains("\"c1\":2"), "the skipped row came back: {b}");
}

/// The request path builds the insert literal itself, so it has to keep the
/// checks the SQL lexer used to apply: column names are case-insensitive,
/// a u64 above `i64::MAX` is not silently wrapped to `-1`, and a malformed
/// column type is rejected instead of reaching a `parts[1]` index.
#[tokio::test]
async fn docs_group_failure_reports_request_progress_without_resume_offset() {
    let scratch = std::path::Path::new(".scratch/http-write-progress");
    std::fs::create_dir_all(scratch).unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine.execute("CREATE TABLE t (id INT);").await.unwrap();
    let peer = leader();
    let (_, body) = route(
        &engine,
        &peer,
        "POST",
        "/databases/default_db/tables/t/docs",
        r#"[{"id":1},{"id":2,"missing":3}]"#,
    )
    .await;
    assert!(
        body.contains("1 of 2 request rows completed successfully"),
        "{body}"
    );
    assert!(
        body.contains("reconcile the request before retrying"),
        "{body}"
    );
    assert!(!body.contains("resubmit from row"), "{body}");
    assert_eq!(engine.row_count("t").unwrap(), 1);
    assert!(body.contains("\"error_code\":3013"), "{body}");
}

#[tokio::test]
async fn rest_insert_and_ddl_keep_the_parser_checks() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    let insert = async |table: &str, body: &str| {
        route(
            &engine,
            &peer,
            "POST",
            &format!("/databases/default_db/tables/{table}/docs"),
            body,
        )
        .await
    };

    // 1. An upper-cased column names the same column (the reference
    //    lower-cases every key before it builds the row).
    engine.execute("CREATE TABLE up (c1 INT);").await.unwrap();
    let (s, b) = insert("up", "[{\"C1\":1}]").await;
    assert_eq!(s, 200, "{b}");
    let rows = engine
        .execute("SELECT c1 FROM up;")
        .await
        .unwrap()
        .into_iter()
        .find_map(|r| match r {
            QueryResult::Rows { rows, .. } => Some(rows),
            _ => None,
        })
        .unwrap();
    assert_eq!(rows.len(), 1, "the row was stored under the canonical name");

    // A repeat that only appears after folding is a duplicate column.
    let (s, b) = insert("up", "[{\"c1\":1,\"C1\":2}]").await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("Duplicated column name"), "{b}");

    // 2. A u64 beyond `i64::MAX` keeps its value on a DOUBLE column and is
    //    refused on an integer one (the text path reported `bad int`).
    engine
        .execute("CREATE TABLE big (d DOUBLE, i BIGINT);")
        .await
        .unwrap();
    let (s, b) = insert("big", "[{\"d\":18446744073709551615}]").await;
    assert_eq!(s, 200, "{b}");
    engine
        .execute("CREATE TABLE bigi (i BIGINT);")
        .await
        .unwrap();
    let (s, b) = insert("bigi", "[{\"i\":18446744073709551615}]").await;
    assert_ne!(s, 200, "an out-of-range integer must not be stored: {b}");

    // 3. A malformed type is a request error, never a panic.
    let (s, b) = route(
        &engine,
        &peer,
        "POST",
        "/databases/default_db/tables/sp",
        "{\"fields\":[{\"name\":\"c1\",\"type\":\"SPARSE(\"}]}",
    )
    .await;
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("isn't supported"), "{b}");
}

#[tokio::test]
async fn http_segment_and_block_routes_report_real_metadata() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    engine.execute("CREATE TABLE t (id INT);").await.unwrap();
    engine.execute("INSERT INTO t VALUES (1);").await.unwrap();
    // A `COPY` seals its segment, so the table ends up with two segments.
    let csv = dir.path().join("one_row.csv");
    std::fs::write(&csv, "2\n").unwrap();
    engine
        .execute(&format!(
            "COPY t FROM '{}' WITH (DELIMITER ',', FORMAT CSV);",
            csv.display()
        ))
        .await
        .unwrap();
    engine.flush().await.unwrap();

    let (s, b) = route(
        &engine,
        &peer,
        "GET",
        "/databases/default_db/tables/t/segments",
        "",
    )
    .await;
    assert_eq!(s, 200, "{b}");
    assert!(
        b.starts_with("{\"error_code\":0,\"table_name\":\"t\",\"segments\":[{"),
        "{b}"
    );
    // Two real segments, each holding its own row.
    assert_eq!(b.matches("\"row_count\":\"1\"").count(), 2, "{b}");
    assert!(!b.contains("\"segment_id\":0"), "no synthetic segment: {b}");

    // The mirror writes each segment into its own directory, so the two
    // one-row segments have one block each.
    let (s, b) = route(
        &engine,
        &peer,
        "GET",
        "/databases/default_db/tables/t/segments/1/blocks",
        "",
    )
    .await;
    assert_eq!(s, 200, "{b}");
    assert!(
        b.starts_with("{\"error_code\":0,\"segment_id\":1,\"blocks\":[{"),
        "{b}"
    );
    assert!(b.contains("\"row_count\":\"1\""), "{b}");
    assert!(b.contains("\"size\":\""), "{b}");
}

/// A REST export must honour the `columns` projection the SDK sends: the
/// Thrift `Export` path forwards the same list as a `COLUMNS` option, but
/// the REST route used to ignore the field and write every column.
/// The GUI's Indexes page renders `index_type` and `index_column_names`
/// from the list route; the route used to answer only `index_name`.
#[tokio::test]
async fn rest_index_list_reports_type_and_columns() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    engine
        .execute(
            "CREATE TABLE idx (c1 INT, c2 VARCHAR); \
                 CREATE INDEX idx_c1 ON idx (c1) USING SECONDARY;",
        )
        .await
        .unwrap();

    let (status, body) = route(
        &engine,
        &peer,
        "GET",
        "/databases/default_db/tables/idx/indexes",
        "",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"index_name\":\"idx_c1\""), "{body}");
    assert!(body.contains("\"index_type\":\"SECONDARY\""), "{body}");
    assert!(body.contains("\"index_column_names\":\"c1\""), "{body}");
}

#[tokio::test]
async fn rest_export_honours_the_columns_projection() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    engine
        .execute(
            "CREATE TABLE proj (a INT, b INT, c INT); \
                 INSERT INTO proj VALUES (1, 2, 3), (4, 5, 6);",
        )
        .await
        .unwrap();

    let path = dir.path().join("subset.csv");
    let body = format!(
        "{{\"file_path\":\"{}\",\"file_type\":\"csv\",\"columns\":[\"a\",\"c\"]}}",
        path.display()
    );
    let (status, text) = route(
        &engine,
        &peer,
        "GET",
        "/databases/default_db/table/proj",
        &body,
    )
    .await;
    assert_eq!(status, 200, "{text}");
    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        written.lines().collect::<Vec<_>>(),
        vec!["1,3", "4,6"],
        "the projection was ignored: {written}"
    );

    // Without the field every column is exported, as before.
    let all = dir.path().join("all.csv");
    let body = format!(
        "{{\"file_path\":\"{}\",\"file_type\":\"csv\"}}",
        all.display()
    );
    let (status, text) = route(
        &engine,
        &peer,
        "GET",
        "/databases/default_db/table/proj",
        &body,
    )
    .await;
    assert_eq!(status, 200, "{text}");
    let written = std::fs::read_to_string(&all).unwrap();
    assert_eq!(
        written.lines().collect::<Vec<_>>(),
        vec!["1,2,3", "4,5,6"],
        "{written}"
    );
}

#[tokio::test]
async fn http_over_socket() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine.execute("CREATE TABLE t (id INT);").await.unwrap();
    engine.execute("INSERT INTO t VALUES (42);").await.unwrap();
    let server = HttpServer::bind("127.0.0.1:0", engine).unwrap();
    let addr = server.local_addr().unwrap();
    // A task on this test's runtime: it owns the listener, so it is
    // `Send + 'static`, and the test outlives it.
    tokio::spawn(server.serve());

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // An async client: the server's serve loop is a task on this same
    // runtime, so a blocking read here would leave it nothing to be polled
    // on. `read_to_string` finishes when the server closes after one
    // response.
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = "{\"sql\":\"SELECT * FROM t;\"}";
    let req = format!(
        "POST /query HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).await.unwrap();
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(resp.contains("[\"42\"]"), "{resp}");
}

/// A client that sent `Expect: 100-continue` holds its body until the server
/// answers, so the interim response must come before the body is read.
#[tokio::test]
async fn http_expect_continue_is_answered_before_the_body() {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const INTERIM: &str = "HTTP/1.1 100 Continue\r\n\r\n";
    let scratch =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/http-expect");
    std::fs::create_dir_all(&scratch).unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    engine.execute("CREATE TABLE t (id INT);").await.unwrap();
    engine.execute("INSERT INTO t VALUES (42);").await.unwrap();
    let server = HttpServer::bind("127.0.0.1:0", engine).unwrap();
    let addr = server.local_addr().unwrap();
    tokio::spawn(server.serve());

    let body = r#"{"sql":"SELECT * FROM t;"}"#;
    let len = body.len();
    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let head = format!(
        "POST /query HTTP/1.1\r\nHost: x\r\nexpect: 100-Continue\r\nContent-Length: {len}\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut interim = vec![0; INTERIM.len()];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut interim))
        .await
        .expect("the server waits for the body without a 100 Continue")
        .unwrap();
    assert_eq!(interim, INTERIM.as_bytes());
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).await.unwrap();
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(resp.contains("[\"42\"]"), "{resp}");

    // No interim response: an HTTP/1.0 client, a body that already arrived,
    // no body, and a length refused from the header alone.
    let too_long = MAX_BODY_BYTES + 1;
    for (version, length, sent, status) in [
        ("1.0", len, body, 200),
        ("1.1", len, body, 200),
        ("1.1", 0, "", 400),
        ("1.1", too_long, "", 413),
    ] {
        let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
        let head = format!(
            "POST /query HTTP/{version}\r\nExpect: 100-continue\r\nContent-Length: {length}\r\n\r\n"
        );
        if version == "1.0" {
            // The body follows on its own, so the server does have to wait.
            stream.write_all(head.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            stream.write_all(sent.as_bytes()).await.unwrap();
        } else {
            stream
                .write_all(format!("{head}{sent}").as_bytes())
                .await
                .unwrap();
        }
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();
        assert!(
            resp.starts_with(&format!("HTTP/1.1 {status}")),
            "HTTP/{version} length {length}: {resp}"
        );
    }
}

/// `/databases*` and `/databases/:db/tables*`
/// (`CreateDatabaseHandler`, `ListDatabaseHandler`, `DropDatabaseHandler`,
/// `CreateTableHandler`, `ListTableHandler`, `ShowTableHandler`,
/// `DropTableHandler` in `src/network/http_server_impl.cpp`).
///
/// These arms had no test: the suite covered `/query`, `/configs`,
/// `/snapshots`, `/instance`, `/variables` and `/admin`, so a change to the
/// catalog path or to an error code would only show up in the SDK suite.
#[tokio::test]
async fn http_database_and_table_routes() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();

    let (s, b) = (route(&engine, &peer, "GET", "/databases", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"default_db\""), "{b}");

    let (s, b) = (route(&engine, &peer, "POST", "/databases/mydb", "{}")).await;
    assert_eq!(s, 200, "{b}");
    let (s, b) = (route(&engine, &peer, "GET", "/databases/mydb", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"mydb\""), "{b}");

    // A name that is not an identifier never reaches the engine: the route
    // answers 404 with an empty body, like every other unroutable path.
    let (s, b) = (route(&engine, &peer, "POST", "/databases/1bad", "{}")).await;
    assert_eq!(s, 404, "{b}");
    assert!(b.is_empty(), "{b}");

    let (s, b) = route(
        &engine,
        &peer,
        "POST",
        "/databases/default_db/tables/t",
        r#"{"fields":[{"name":"id","type":"int"},{"name":"name","type":"varchar"}]}"#,
    )
    .await;
    assert_eq!(s, 200, "{b}");

    let (s, b) = (route(&engine, &peer, "GET", "/databases/default_db/tables", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"t\""), "{b}");
    let (s, b) = (route(&engine, &peer, "GET", "/databases/default_db/tables/t", "")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"table_name\":\"t\""), "{b}");
    assert!(b.contains("\"column_count\":2"), "{b}");

    // `explain_type` defaults to PHYSICAL.
    let (s, b) = route(
        &engine,
        &peer,
        "GET",
        "/databases/default_db/tables/t/meta",
        "{}",
    )
    .await;
    assert_eq!(s, 200, "{b}");

    let (s, b) = (route(
        &engine,
        &peer,
        "POST",
        "/databases/default_db/tables/t",
        "{}",
    ))
    .await;
    assert_ne!(s, 200, "{b}");
    assert!(b.contains("\"error_code\":3048"), "{b}");

    let (s, _) = route(
        &engine,
        &peer,
        "DELETE",
        "/databases/default_db/tables/t",
        "",
    )
    .await;
    assert_eq!(s, 200);
    let (s, b) = (route(&engine, &peer, "DELETE", "/databases/mydb", "")).await;
    assert_eq!(s, 200, "{b}");
}

/// `/databases/:db/tables/:t/docs` with GET / POST / PUT / DELETE: the REST
/// shape of Select, Insert, Update and Delete.
#[tokio::test]
async fn http_document_routes() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    let base = "/databases/default_db/tables/t/docs";
    let (s, b) = route(
        &engine,
        &peer,
        "POST",
        "/databases/default_db/tables/t",
        r#"{"fields":[{"name":"id","type":"int"},{"name":"name","type":"varchar"}]}"#,
    )
    .await;
    assert_eq!(s, 200, "{b}");

    // A batch is an array of objects; one object is one row.
    let (s, b) = route(
        &engine,
        &peer,
        "POST",
        base,
        r#"[{"id":1,"name":"a"},{"id":2,"name":"b"}]"#,
    )
    .await;
    assert_eq!(s, 200, "{b}");
    let (s, b) = (route(&engine, &peer, "POST", base, r#"{"id":3,"name":"c"}"#)).await;
    assert_eq!(s, 200, "{b}");

    let (s, b) = (route(&engine, &peer, "GET", base, "{}")).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"a\"") && b.contains("\"c\""), "{b}");

    // The filter is SQL text and reaches the planner as one predicate.
    let (s, b) = route(
        &engine,
        &peer,
        "PUT",
        base,
        r#"{"filter":"id = 2","update":{"name":"z"}}"#,
    )
    .await;
    assert_eq!(s, 200, "{b}");
    let (_, b) = (route(&engine, &peer, "GET", base, r#"{"offset":0,"limit":10}"#)).await;
    assert!(b.contains("\"z\""), "{b}");

    let (s, b) = (route(&engine, &peer, "DELETE", base, r#"{"filter":"id = 1"}"#)).await;
    assert_eq!(s, 200, "{b}");
    let (_, b) = (route(&engine, &peer, "GET", base, "{}")).await;
    assert!(!b.contains("\"a\""), "{b}");

    // Errors keep their engine codes on this path too.
    let (s, b) = (route(&engine, &peer, "PUT", base, r#"{"filter":"id = 2"}"#)).await;
    assert_ne!(s, 200, "{b}");
    assert!(b.contains("\"error_code\":3013"), "{b}");
    let (s, _) = (route(&engine, &peer, "POST", "/nope", "")).await;
    assert_eq!(s, 404);
}

/// `/databases/:db/tables/:t/columns` and `/…/:t/indexes*`
/// (`AddColumnsHandler`, `DropColumnsHandler`, `ShowColumnsHandler`,
/// `CreateIndexHandler`, `ShowIndexHandler`, `AlterIndexHandler`,
/// `DropIndexHandler`).
#[tokio::test]
async fn http_column_and_index_routes() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    let table = "/databases/default_db/tables/t";
    let create = r#"{"fields":[{"name":"id","type":"int"},{"name":"name","type":"varchar"}]}"#;
    assert_eq!(route(&engine, &peer, "POST", table, create).await.0, 200);
    let docs = format!("{table}/docs");
    assert_eq!(
        route(&engine, &peer, "POST", &docs, r#"[{"id":1,"name":"a"}]"#)
            .await
            .0,
        200
    );

    let columns = format!("{table}/columns");
    let (s, b) = route(&engine, &peer, "GET", &columns, "").await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"name\""), "{b}");

    let add = r#"{"fields":[{"name":"extra","type":"int"}]}"#;
    assert_eq!(
        route(&engine, &peer, "POST", &columns, add).await.0,
        200,
        "add a column"
    );
    let (_, b) = route(&engine, &peer, "GET", &columns, "").await;
    assert!(b.contains("\"extra\""), "{b}");

    // A definition without `fields` is the reference's syntax error (3013).
    let (s, b) = route(&engine, &peer, "POST", &columns, "{}").await;
    assert_ne!(s, 200, "{b}");
    assert!(b.contains("\"error_code\":3013"), "{b}");

    let drop_ok = r#"{"column_names":["extra"]}"#;
    assert_eq!(
        route(&engine, &peer, "DELETE", &columns, drop_ok).await.0,
        200
    );
    let (s, b) = route(
        &engine,
        &peer,
        "DELETE",
        &columns,
        r#"{"column_names":["1bad"]}"#,
    )
    .await;
    assert_ne!(s, 200, "{b}");
    assert!(b.contains("\"error_code\":3003"), "{b}");

    let index = format!("{table}/indexes/i");
    let create_index = r#"{"fields":["name"],"index":{"type":"secondary"}}"#;
    let (s, b) = route(&engine, &peer, "POST", &index, create_index).await;
    assert_eq!(s, 200, "{b}");
    let (s, b) = route(&engine, &peer, "GET", &format!("{table}/indexes"), "").await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"i\""), "{b}");
    let (s, b) = route(&engine, &peer, "GET", &index, "").await;
    assert_eq!(s, 200, "{b}");

    // `ALTER INDEX … SET` only tunes a hint; it still requires the index.
    assert_eq!(route(&engine, &peer, "PUT", &index, "{}").await.0, 200);
    let (s, b) = route(
        &engine,
        &peer,
        "PUT",
        &format!("{table}/indexes/nope"),
        "{}",
    )
    .await;
    assert_ne!(s, 200, "{b}");
    assert!(b.contains("\"error_code\":3023"), "{b}");

    assert_eq!(route(&engine, &peer, "DELETE", &index, "").await.0, 200);
    let (s, b) = route(&engine, &peer, "GET", &index, "").await;
    assert_ne!(s, 200, "{b}");
    assert!(b.contains("\"error_code\":3023"), "{b}");
}

/// Search through `GET …/docs`, plus `RenameTableHandler`,
/// `CompactTableHandler` and `OptimizeIndexesHandler`.
#[tokio::test]
async fn http_search_and_maintenance_routes() {
    let dir = tempdir().unwrap();
    let engine = Arc::new(
        Engine::open_async(dir.path(), Default::default())
            .await
            .unwrap(),
    );
    let peer = leader();
    let table = "/databases/default_db/tables/s";
    let create = r#"{"fields":[{"name":"id","type":"int"},{"name":"name","type":"varchar"},
                         {"name":"v","type":"vector,4,float"}]}"#;
    let (s, b) = route(&engine, &peer, "POST", table, create).await;
    assert_eq!(s, 200, "{b}");
    let docs = format!("{table}/docs");
    let rows = r#"[{"id":1,"name":"apple","v":[1.0,0.0,0.0,0.0]},
                       {"id":2,"name":"banana","v":[0.0,1.0,0.0,0.0]}]"#;
    let (s, b) = route(&engine, &peer, "POST", &docs, rows).await;
    assert_eq!(s, 200, "{b}");

    // `MATCH TEXT` needs the full-text index to exist first.
    let ft = r#"{"fields":["name"],"index":{"type":"fulltext"}}"#;
    let (s, b) = route(&engine, &peer, "POST", &format!("{table}/indexes/ft"), ft).await;
    assert_eq!(s, 200, "{b}");
    let text = r#"{"search":[{"match_method":"text","fields":"name",
                       "matching_text":"apple","topn":2}]}"#;
    let (s, b) = route(&engine, &peer, "GET", &docs, text).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"apple\""), "{b}");

    // Dense search answers through the scan when the column has no index.
    let dense = r#"{"search":[{"match_method":"dense","fields":"v",
                        "query_vector":[0.0,1.0,0.0,0.0],"topn":2}]}"#;
    let (s, b) = route(&engine, &peer, "GET", &docs, dense).await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"banana\""), "{b}");

    let (s, b) = route(&engine, &peer, "GET", &format!("{table}/meta"), dense).await;
    assert_eq!(s, 200, "{b}");
    let response = parse_json(&b).unwrap();
    let plan = response.get("output").and_then(Json::as_arr).unwrap();
    assert!(
        plan.iter().skip(1).any(|row| {
            row.get("Physical Plan")
                .and_then(Json::as_str)
                .is_some_and(|line| line.contains("KNN SCAN"))
        }),
        "{b}"
    );

    let (s, b) = route(
        &engine,
        &peer,
        "POST",
        &format!("{table}/rename"),
        r#"{"new_table_name":"s2"}"#,
    )
    .await;
    assert_eq!(s, 200, "{b}");
    let (s, b) = route(&engine, &peer, "GET", "/databases/default_db/tables", "").await;
    assert_eq!(s, 200, "{b}");
    assert!(b.contains("\"s2\"") && !b.contains("\"s\""), "{b}");

    let renamed = "/databases/default_db/tables/s2";
    assert_eq!(
        route(&engine, &peer, "PUT", &format!("{renamed}/compact"), "")
            .await
            .0,
        200
    );
    assert_eq!(
        route(&engine, &peer, "PUT", &format!("{renamed}/optimize"), "")
            .await
            .0,
        200
    );

    // The rename target gets the identifier check the SQL path applies.
    let (s, b) = route(
        &engine,
        &peer,
        "POST",
        &format!("{renamed}/rename"),
        r#"{"new_table_name":"123"}"#,
    )
    .await;
    assert_ne!(s, 200, "{b}");
    assert!(b.contains("\"error_code\":3013"), "{b}");
}
