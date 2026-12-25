use super::*;

#[tokio::test]
async fn descriptions_use_declared_types_for_empty_and_null_results() {
    let scratch =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
    std::fs::create_dir_all(&scratch).unwrap();
    let directory = tempfile::Builder::new()
        .prefix("describe-")
        .tempdir_in(scratch)
        .unwrap();
    let engine = Arc::new(
        Engine::open_async(directory.path(), Default::default())
            .await
            .unwrap(),
    );
    engine.execute("CREATE TABLE empty (id SMALLINT NOT NULL, amount FLOAT, recorded DATE, description VARCHAR(20));").await.unwrap();
    let session = engine.open_session("default_db");
    let statement = parser::postgres::parse("SELECT id AS \"Identifier\", amount, recorded, description, description::varchar(20) AS limited, NULL::bigint AS n, 1 + 2 AS total FROM public.empty").unwrap().pop().unwrap();
    let columns = engine
        .describe_postgres(session, &statement, &[])
        .await
        .unwrap()
        .unwrap();
    let actual: Vec<_> = columns
        .iter()
        .map(|c| {
            (
                c.name.as_str(),
                c.data_type.oid(),
                c.type_modifier,
                c.nullable,
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("Identifier", 21, -1, false),
            ("amount", 700, -1, true),
            ("recorded", 1082, -1, true),
            ("description", 1043, -1, true),
            ("limited", 1043, 24, true),
            ("n", 20, -1, true),
            ("total", 23, -1, false),
        ]
    );
    let update = parser::postgres::parse("INSERT INTO empty (id) VALUES (1)")
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        engine
            .describe_postgres(session, &update, &[])
            .await
            .unwrap(),
        None
    );
    let result = engine.execute("SELECT id FROM empty").await.unwrap();
    let [crate::QueryResult::Rows { rows, .. }] = result.as_slice() else {
        panic!("expected rows");
    };
    assert!(rows.is_empty(), "describing an INSERT must not execute it");
    engine
        .execute("INSERT INTO empty (id) VALUES (3)")
        .await
        .unwrap();
    let populated = engine
        .describe_postgres(session, &statement, &[])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        populated, columns,
        "NULL values have no effect on the declared schema"
    );

    let read = engine
        .prepare_postgres(
            session,
            "SELECT $1::bigint AS n FROM empty WHERE id = $2".to_owned(),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(read.parameters, [Type::Int8, Type::Int2]);
    assert_eq!(read.columns.unwrap()[0].name, "n");

    let inferred = engine
        .prepare_postgres(
            session,
            "SELECT $1 = $2 WHERE ($3)".to_owned(),
            &[23, 0, 0],
            None,
        )
        .await
        .unwrap();
    assert_eq!(inferred.parameters, [Type::Int4, Type::Int4, Type::Bool]);
    let privilege = engine
        .prepare_postgres(
            session,
            "SELECT has_schema_privilege($1, 'USAGE')".to_owned(),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(privilege.parameters, [Type::Text]);
    let granted = engine
        .execute_postgres(
            session,
            &privilege,
            &[expression::Value::Str("public".into())],
            None,
        )
        .await
        .unwrap();
    assert_eq!(granted.rows_text(), [["true"]]);
    let invalid = engine
        .prepare_postgres(session, "SELECT $1 IS NULL".to_owned(), &[], None)
        .await
        .unwrap_err();
    assert!(matches!(invalid, Error::SqlState { code: "42P18", .. }));
    let invalid = engine
        .prepare_postgres(session, "SELECT COALESCE(1, 'bad')".to_owned(), &[], None)
        .await
        .unwrap_err();
    assert!(matches!(invalid, Error::SqlState { code: "22P02", .. }));
    let scalar = engine
        .prepare_postgres(session, "SELECT (SELECT 1) AS value".to_owned(), &[], None)
        .await
        .unwrap();
    let columns = scalar.columns.as_deref().unwrap();
    assert_eq!(columns[0].data_type, Type::Int4);
    assert!(columns[0].nullable);
    let rows = engine
        .execute_postgres(session, &scalar, &[], None)
        .await
        .unwrap();
    assert_eq!(rows.rows_text(), [["1"]]);
    let peer = engine
        .prepare_postgres(session, "SELECT $1 = (SELECT 1)".to_owned(), &[], None)
        .await
        .unwrap();
    assert_eq!(peer.parameters, [Type::Int4]);
    let unsupported = engine
        .prepare_postgres(
            session,
            "SELECT (SELECT 1) FROM empty".to_owned(),
            &[],
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(unsupported, Error::NotSupport(_)));
    let typed = engine
        .prepare_postgres(session, "SELECT 1.0 = '1'::text".to_owned(), &[], None)
        .await
        .unwrap_err();
    assert!(matches!(typed, Error::SqlState { code: "42883", .. }));
    let comparisons = engine.prepare_postgres(session, "SELECT (1e39::numeric + 0::float4) = 1e39::float8, 1.0 IN ('1'), CASE 1.0 WHEN '1' THEN 1 ELSE 0 END".to_owned(), &[], None).await.unwrap();
    let result = engine
        .execute_postgres(session, &comparisons, &[], None)
        .await
        .unwrap();
    assert_eq!(result.rows_text(), [["true", "true", "1"]]);
    let underflow = engine
        .prepare_postgres(
            session,
            "SELECT 1e-1000::numeric = 0::float8".to_owned(),
            &[],
            None,
        )
        .await
        .unwrap();
    let error = engine
        .execute_postgres(session, &underflow, &[], None)
        .await
        .unwrap_err();
    assert_eq!(error.code, "22003");
    for sql in [
        "SELECT 1.0 IN ('1', 'bad')",
        "SELECT CASE 1.0 WHEN '1' THEN 1 WHEN 'bad' THEN 0 END",
    ] {
        let error = engine
            .prepare_postgres(session, sql.to_owned(), &[], None)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::SqlState { code: "22P02", .. }));
    }
    let case = engine
        .prepare_postgres(
            session,
            "SELECT CASE '1' WHEN 1.0 THEN 1 ELSE 0 END".to_owned(),
            &[],
            None,
        )
        .await;
    let error = match case {
        Ok(case) => engine
            .execute_postgres(session, &case, &[], None)
            .await
            .unwrap_err(),
        Err(error) => error.into(),
    };
    assert_eq!(error.code, "42883");
    let cast = engine
        .prepare_postgres(
            session,
            "SELECT 1.0000000596046448::float4".to_owned(),
            &[],
            None,
        )
        .await
        .unwrap();
    let crate::QueryResult::Rows { rows, .. } = engine
        .execute_postgres(session, &cast, &[], None)
        .await
        .unwrap()
    else {
        panic!("expected Float4 row");
    };
    assert!(
        matches!(rows.data[0].value_at(0), expression::Value::Float(value) if (value as f32).to_bits() == 0x3f80_0001)
    );

    let write = engine
        .prepare_postgres(
            session,
            "INSERT INTO empty (id, description) VALUES ($1, $2)".to_owned(),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(write.parameters, [Type::Int2, Type::Varchar]);
    assert_eq!(write.columns, None);
    let values = super::super::decode_parameters(
        &write.parameters,
        &[],
        &[Some(b"4"), Some(b"a'; SELECT 1; --")],
    )
    .unwrap();
    assert_eq!(
        values,
        [
            expression::Value::Int(4),
            expression::Value::Str("a'; SELECT 1; --".to_owned())
        ]
    );
    assert!(engine
        .prepare_postgres(session, "SELECT 1; SELECT 2".to_owned(), &[], None)
        .await
        .is_err());
    engine.close_session(session);
}
