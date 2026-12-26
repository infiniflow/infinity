// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fmt::Display;
use std::future::Future;
use std::process::ExitCode;
use std::time::Duration;

use dbx_driver_postgres as dbx;
use serde::Serialize;
use serde_json::{json, Value};
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};
use tokio_postgres::types::{FromSql, Type};
use tokio_postgres::{NoTls, Row};

mod fixtures;
mod locator;

const TIMEOUT: Duration = Duration::from_secs(5);
const IDENTITY: &str = "SELECT pg_backend_pid()::text, \
     COALESCE(host(inet_server_addr()), 'unix'), \
     COALESCE(inet_server_port()::text, current_setting('port'))";
const TABLE: &str = "dbx_compat_a";

fn passed_exit(passed: bool) -> ExitCode {
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

async fn columns_command(url: &str, table: &str) -> bool {
    report("dbx.columns", async {
        let pool = dbx::connect_with_max_connections(url, TIMEOUT, 1).await?;
        dbx::get_columns(&pool, "public", table).await
    })
    .await
}

async fn completion_tables_command(url: &str) -> bool {
    report("dbx.completion_tables", async {
        let pool = dbx::connect_with_max_connections(url, TIMEOUT, 1).await?;
        let request = serde_json::from_value(json!({
            "connection_id": "contract", "database": "default_db", "mask": "dbx_compat_",
            "global_search": true, "max_results": 10, "match_mode": "prefix"
        }))
        .map_err(|error| error.to_string())?;
        dbx::completion_assistant_search(&pool, &request).await
    })
    .await
}

async fn command_exit(
    url: &str,
    mode: Option<&str>,
    args: &mut impl Iterator<Item = String>,
) -> Option<ExitCode> {
    match mode {
        Some("--schema-path") => Some(passed_exit(schema_path_acceptance(url).await)),
        Some("--identity") => {
            let port = args.next().expect("physical server port");
            Some(passed_exit(identity_acceptance(url, &port).await))
        }
        Some("--columns") => {
            let Some(table) = args.next() else {
                eprintln!("--columns requires a table name");
                return Some(ExitCode::FAILURE);
            };
            Some(passed_exit(columns_command(url, &table).await))
        }
        Some("--completion-tables") => Some(passed_exit(completion_tables_command(url).await)),
        Some("--catalog-fixtures") => Some(passed_exit(
            report("dbx.catalog_fixtures", fixtures::check(url)).await,
        )),
        Some("--wire-values") => Some(passed_exit(report("wire.values", wire_values(url)).await)),
        Some("--wire-arrays") => Some(passed_exit(report("wire.arrays", wire_arrays(url)).await)),
        Some("--autocommit") => Some(passed_exit(
            report("dbx.autocommit", autocommit_writes(url)).await,
        )),
        Some("--row-locator") => Some(passed_exit(
            report("dbx.row_locator", locator::check(url)).await,
        )),
        _ => None,
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(url) = args.next() else {
        eprintln!("usage: infinity-dbx-contract POSTGRES_URL [--oracle-writes]");
        return ExitCode::FAILURE;
    };
    if url == "--parse-fixtures" {
        return passed_exit(parse_fixtures() == 0);
    }
    if url == "--database-cases" {
        let port = args.next().expect("port").parse().expect("valid TCP port");
        let postgres_exists = args.next().as_deref() == Some("--postgres-exists");
        return passed_exit(database_cases(port, postgres_exists).await);
    }
    let mode = args.next();
    if let Some(code) = command_exit(&url, mode.as_deref(), &mut args).await {
        return code;
    }
    let oracle_writes = mode.as_deref() == Some("--oracle-writes");
    let mut passed = wire_contract(&url).await;
    passed &= dbx_contract(&url, oracle_writes).await;
    passed_exit(passed)
}

async fn wire_contract(url: &str) -> bool {
    let mut passed = true;
    match tokio::time::timeout(TIMEOUT, tokio_postgres::connect(url, NoTls)).await {
        Ok(Ok((client, connection))) => {
            let task = tokio::spawn(connection);
            passed &= report("wire.simple", async {
                let messages = client.simple_query("SELECT 1 AS ok").await?;
                Ok::<_, tokio_postgres::Error>(messages.len())
            })
            .await;
            passed &= report("wire.identity", async {
                let row = client.query_one(IDENTITY, &[]).await?;
                read_identity(&row)
            })
            .await;
            passed &= report("wire.parameter", async {
                let row = client
                    .query_one("SELECT $1::int4 AS echo", &[&42_i32])
                    .await?;
                row.try_get::<_, i32>("echo")
            })
            .await;
            drop(client);
            task.abort();
        }
        Ok(Err(error)) => passed &= failure("wire.connect", error),
        Err(error) => passed &= failure("wire.connect", error),
    }
    passed
}

async fn dbx_contract(url: &str, oracle_writes: bool) -> bool {
    let mut passed = true;
    match tokio::time::timeout(TIMEOUT, dbx::connect_with_max_connections(url, TIMEOUT, 1)).await {
        Ok(Ok(pool)) => {
            println!("{}", json!({"case": "dbx.connect", "value": true}));
            passed &= report("dbx.query", async {
                dbx::execute_query(&pool, "SELECT 1 AS ok")
                    .await
                    .map(|result| result.rows)
            })
            .await;
            passed &= report("dbx.databases", dbx::list_databases(&pool)).await;
            passed &= report("dbx.schemas", dbx::list_schemas(&pool)).await;
            passed &= report("dbx.list", dbx::list_tables(&pool, "public")).await;
            for (case, filter, offset) in [
                ("dbx.roots.first", None, 0),
                ("dbx.roots.next", None, 2),
                ("dbx.roots.filtered", Some("compat_b"), 0),
            ] {
                passed &= report(
                    case,
                    dbx::list_table_roots_page_filtered(
                        &pool,
                        "public",
                        filter,
                        Some(2),
                        Some(offset),
                        true,
                    ),
                )
                .await;
            }
            passed &= report("dbx.columns", dbx::get_columns(&pool, "public", TABLE)).await;
            if oracle_writes {
                passed &= report(
                    "dbx.columns.compat",
                    dbx::get_columns_compat_first(&pool, "public", TABLE),
                )
                .await;
            }
            passed &= report("dbx.preview", async {
                dbx::execute_query_with_schema(
                    &pool,
                    "public",
                    "SELECT tableoid::text || ':' || ctid::text || ':' || xmin::text AS \"__DBX_ROWID\", * FROM \"public\".\"dbx_compat_a\" ORDER BY id LIMIT 2 OFFSET 0",
                )
                .await
                .map(|result| result.rows)
            })
            .await;
            for (case, sql) in [
                ("dbx.preview.plain", "SELECT * FROM \"public\".\"dbx_compat_a\" ORDER BY id LIMIT 2 OFFSET 0"),
                ("dbx.preview.next", "SELECT * FROM \"public\".\"dbx_compat_a\" ORDER BY id LIMIT 2 OFFSET 2"),
                ("dbx.preview.filtered", "SELECT * FROM \"public\".\"dbx_compat_a\" WHERE id = 2 ORDER BY id LIMIT 2 OFFSET 0"),
            ] {
                passed &= report(case, async {
                    dbx::execute_query_with_schema(&pool, "public", sql)
                        .await
                        .map(|result| result.rows)
                })
                .await;
            }
            if oracle_writes {
                for (case, sql) in [
                    ("dbx.write.create", "CREATE TABLE dbx_compat_write (id int)"),
                    (
                        "dbx.write.insert",
                        "INSERT INTO dbx_compat_write VALUES (5)",
                    ),
                    (
                        "dbx.write.update",
                        "UPDATE dbx_compat_write SET id = 6 WHERE id = 5",
                    ),
                    (
                        "dbx.write.delete",
                        "DELETE FROM dbx_compat_write WHERE id = 6",
                    ),
                ] {
                    passed &= report(case, async {
                        dbx::execute_query_with_schema(&pool, "public", sql)
                            .await
                            .map(|result| result.affected_rows)
                    })
                    .await;
                }
            }
            pool.close();
        }
        Ok(Err(error)) => passed &= failure("dbx.connect", error),
        Err(error) => passed &= failure("dbx.connect", error),
    }
    passed
}

struct WireValue(Vec<u8>);

async fn autocommit_writes(url: &str) -> Result<Vec<u64>, String> {
    let pool = dbx::connect_with_max_connections(url, TIMEOUT, 1).await?;
    let mut counts = Vec::new();
    dbx::execute_query_with_schema(
        &pool,
        "public",
        "CREATE TABLE pg_r2_readback (id int, name text)",
    )
    .await?;
    for (sql, expected) in [
        ("INSERT INTO pg_r2_readback VALUES (5, 'old')", 1),
        ("UPDATE pg_r2_readback SET id = 6 WHERE id = 5", 1),
        ("DELETE FROM pg_r2_readback WHERE id = 6", 1),
        ("INSERT INTO pg_r2_readback VALUES (8, 'persisted')", 1),
    ] {
        let result = dbx::execute_query_with_schema(&pool, "public", sql).await?;
        if result.affected_rows != expected {
            return Err(format!(
                "{sql}: unexpected affected row count {:?}",
                result.affected_rows
            ));
        }
        counts.push(expected);
    }
    pool.close();

    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let connection = tokio::spawn(connection);
    let result = client
        .execute(
            "INSERT INTO public.pg_r2_readback VALUES ($1, $2)",
            &[&9_i32, &"literal; 'quote'"],
        )
        .await;
    let changed = result.map_err(|error| format!("{error:?}"))?;
    if changed != 1 {
        return Err(format!("unexpected Bind insert count {changed}"));
    }
    let changed = client
        .execute(
            "UPDATE public.pg_r2_readback SET name = $1 WHERE id = $2",
            &[&"bound update", &9_i32],
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
    if changed != 1 {
        return Err(format!("unexpected Bind update count {changed}"));
    }
    drop(client);
    connection.abort();
    Ok(counts)
}

impl<'a> FromSql<'a> for WireValue {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(raw.to_vec()))
    }

    fn accepts(ty: &Type) -> bool {
        [
            Type::DATE,
            Type::TIME,
            Type::TIMESTAMP,
            Type::TIMESTAMPTZ,
            Type::NUMERIC,
            Type::TID,
            Type::XID,
            Type::INT4_ARRAY,
            Type::TEXT_ARRAY,
        ]
        .contains(ty)
    }
}

async fn connect_client(
    url: &str,
) -> Result<(tokio_postgres::Client, tokio::task::JoinHandle<()>), String> {
    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .map_err(|error| error.to_string())?;
    let task = tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok((client, task))
}

struct ArrayRoundtripRow {
    text_elements: Vec<Option<String>>,
    int_elements: Vec<Option<i32>>,
    empty_elements: Vec<Option<i32>>,
    subscript: String,
    found: bool,
    unknown: Option<bool>,
    any_empty: bool,
    null_element: Option<i32>,
}

fn decode_array_roundtrip(
    row: &tokio_postgres::Row,
) -> Result<ArrayRoundtripRow, Box<dyn std::error::Error>> {
    Ok(ArrayRoundtripRow {
        text_elements: row.try_get(0)?,
        int_elements: row.try_get(1)?,
        empty_elements: row.try_get(2)?,
        subscript: row.try_get(3)?,
        found: row.try_get(4)?,
        unknown: row.try_get(5)?,
        any_empty: row.try_get(6)?,
        null_element: row.try_get(7)?,
    })
}

fn array_text_matches(text_elements: &[Option<String>], strings: &[Option<&str>]) -> bool {
    text_elements
        .iter()
        .map(Option::as_deref)
        .collect::<Vec<_>>()
        == strings
}

fn array_scalars_match(decoded: &ArrayRoundtripRow, ints: &[Option<i32>]) -> bool {
    decoded.int_elements == ints
        && decoded.empty_elements.is_empty()
        && decoded.subscript.is_empty()
        && decoded.found
        && decoded.unknown.is_none()
        && !decoded.any_empty
        && decoded.null_element.is_none()
}

async fn wire_array_roundtrip(
    client: &tokio_postgres::Client,
) -> Result<Vec<Vec<u8>>, Box<dyn std::error::Error>> {
    let strings = vec![
        Some("null"),
        None,
        Some(""),
        Some("a,b"),
        Some("\\\""),
        Some("终"),
    ];
    let ints = vec![Some(i32::MIN), None, Some(i32::MAX)];
    let empty: Vec<Option<i32>> = Vec::new();
    let row = client
        .query_one(
            "SELECT $1::text[], $2::int4[], $3::int4[], \
         ($1::text[])[3], 'null' = ANY($1::text[]), 'absent' = ANY($1::text[]), \
         42 = ANY($3::int4[]), ($2::int4[])[2]",
            &[&strings, &ints, &empty],
        )
        .await?;
    let decoded = decode_array_roundtrip(&row)?;
    if !array_text_matches(&decoded.text_elements, &strings)
        || !array_scalars_match(&decoded, &ints)
    {
        return Err(
            "binary array roundtrip changed the input elements or the predicate result".into(),
        );
    }
    let encoded = (0..3)
        .map(|index| row.try_get::<_, WireValue>(index).map(|value| value.0))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(encoded)
}

async fn wire_array_subscripts(
    client: &tokio_postgres::Client,
) -> Result<(Vec<u8>, String, Option<String>, String), Box<dyn std::error::Error>> {
    let row = client.query_one(
        r#"SELECT '[-1:1]={"a ",NULL,"null"}'::text[], ('[-1:1]={"a ",NULL,"null"}'::text[])[-1],
            ('[-1:1]={"a ",NULL,"null"}'::text[])[0], ('[-1:1]={"a ",NULL,"null"}'::text[])[1]"#,
        &[],
    ).await?;
    let encoded = row.try_get::<_, WireValue>(0)?.0;
    let lower: String = row.try_get(1)?;
    let middle: Option<String> = row.try_get(2)?;
    let upper: String = row.try_get(3)?;
    if lower != "a " || middle.is_some() || upper != "null" {
        return Err(format!(
            "subscripts used the wrong array bounds: {lower:?}, {middle:?}, {upper:?}"
        )
        .into());
    }
    Ok((encoded, lower, middle, upper))
}

async fn wire_array_constructors(
    client: &tokio_postgres::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    let arrays = client
        .query_one(
            "SELECT ARRAY[$1, 'z', NULL]::text[], ARRAY[1, -2147483649, NULL], ARRAY[]::int4[]",
            &[&"a"],
        )
        .await?;
    let constructor_text: Vec<Option<String>> = arrays.try_get(0)?;
    let constructor_ints: Vec<Option<i64>> = arrays.try_get(1)?;
    let constructor_empty: Vec<Option<i32>> = arrays.try_get(2)?;
    if constructor_text != [Some("a".into()), Some("z".into()), None]
        || constructor_ints != [Some(1), Some(-2147483649), None]
        || !constructor_empty.is_empty()
    {
        return Err("ARRAY constructors returned unexpected elements".into());
    }
    Ok(())
}

async fn wire_arrays(url: &str) -> Result<Value, String> {
    let (client, connection) = connect_client(url).await?;
    let result = async {
        let mut encoded = wire_array_roundtrip(&client).await?;
        let (subscript_encoded, lower, middle, upper) = wire_array_subscripts(&client).await?;
        encoded.push(subscript_encoded);
        wire_array_constructors(&client).await?;
        Ok::<_, Box<dyn std::error::Error>>(
            json!({"binary_values": encoded, "subscripts": [Some(lower), middle, Some(upper)]}),
        )
    }
    .await;
    drop(client);
    connection.abort();
    result.map_err(|error| error.to_string())
}

async fn wire_values(url: &str) -> Result<Vec<Vec<u8>>, String> {
    let (client, connection) = connect_client(url).await?;
    let result = async {
        let row = client
            .query_one(
                "SELECT DATE '1999-12-31', TIME '00:00:00.000001', \
            TIMESTAMP '1999-12-31 23:59:59.999999', TIMESTAMPTZ '1999-12-31 19:00:00-05', \
            '-12345.67890'::numeric",
                &[],
            )
            .await
            .map_err(|error| format!("{error:?}"))?;
        let actual = (0..row.len())
            .map(|index| row.try_get::<_, WireValue>(index).map(|value| value.0))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("{error:?}"))?;
        let expected = vec![
            (-1_i32).to_be_bytes().to_vec(),
            1_i64.to_be_bytes().to_vec(),
            (-1_i64).to_be_bytes().to_vec(),
            0_i64.to_be_bytes().to_vec(),
            vec![0, 3, 0, 1, 0x40, 0, 0, 5, 0, 1, 0x09, 0x29, 0x1a, 0x85],
        ];
        if actual != expected {
            return Err(format!("unexpected PostgreSQL binary values: {actual:?}"));
        }
        Ok(actual)
    }
    .await;
    drop(client);
    connection.abort();
    result
}

async fn identity_connection(url: &str, physical_port: &str) -> Result<(i32, Value), String> {
    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .map_err(|error| error.to_string())?;
    let task = tokio::spawn(connection);
    let result = async {
        let row = client
            .query_one(IDENTITY, &[])
            .await
            .map_err(|error| error.to_string())?;
        let identity = read_identity(&row).map_err(|error| error.to_string())?;
        let pid = identity[0]
            .as_str()
            .and_then(|pid| pid.parse::<i32>().ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| format!("invalid backend PID {identity}"))?;
        if row.len() != 3 || identity[1] != "127.0.0.1" || identity[2] != physical_port {
            return Err(format!(
                "unexpected physical connection identity {identity}"
            ));
        }
        let parameter = "a'; SELECT 42; --";
        let bound = client
            .query_typed_one(
                "SELECT $1::text AS bound",
                &[(&parameter, tokio_postgres::types::Type::TEXT)],
            )
            .await
            .map_err(|error| error.to_string())?;
        if bound
            .try_get::<_, String>(0)
            .map_err(|error| error.to_string())?
            != parameter
        {
            return Err("typed Bind changed the parameter text".to_owned());
        }
        Ok((pid, identity))
    }
    .await;
    drop(client);
    let _ = task.await;
    result
}

async fn identity_acceptance(url: &str, physical_port: &str) -> bool {
    let passed = report("wire.identity_pair", async {
        let mut ids = Vec::new();
        let mut rows = Vec::new();
        for _ in 0..2 {
            let (pid, identity) = identity_connection(url, physical_port).await?;
            ids.push(pid);
            rows.push(identity);
        }
        if ids[0] == ids[1] {
            return Err("physical connections share a backend PID".to_owned());
        }
        Ok(rows)
    })
    .await;
    let dbx = report("dbx.identity_then_query", async {
        let pool = dbx::connect_with_max_connections(url, TIMEOUT, 1).await?;
        let result = dbx::execute_query(&pool, "SELECT 1 AS ok").await;
        pool.close();
        let rows = result?.rows;
        if rows != vec![vec![json!(1)]] {
            return Err(format!("unexpected DBX result {rows:?}"));
        }
        Ok(rows)
    })
    .await;
    passed && dbx
}

fn validate_search_path(
    schema: &str,
    visible: &[String],
    implicit: &str,
    has_public: bool,
    outside_path: Option<&str>,
    quoted: Option<&str>,
    qualified: i32,
    second_visible: &[String],
    restored: &str,
) -> Result<(), String> {
    if schema != "pg_catalog"
        || visible != ["pg_catalog"]
        || implicit != "pg_catalog"
        || has_public
        || outside_path != Some("42P01")
        || quoted != Some("42703")
        || qualified != 1
        || second_visible != ["public"]
        || restored != "\"$user\", public"
    {
        return Err(format!("unexpected search_path behavior: {schema:?}, {visible:?}, {implicit:?}, {outside_path:?}, {quoted:?}, {qualified}, {second_visible:?}, {restored:?}"));
    }
    Ok(())
}

async fn schema_path_wire(url: &str) -> Result<Value, String> {
    let (first, first_io) = tokio_postgres::connect(url, NoTls)
        .await
        .map_err(|error| error.to_string())?;
    let first_io = tokio::spawn(first_io);
    let (second, second_io) = tokio_postgres::connect(url, NoTls)
        .await
        .map_err(|error| error.to_string())?;
    let second_io = tokio::spawn(second_io);
    let result = async {
        first.execute("SET search_path TO no_such_schema, \"$user\", pg_temp, pg_catalog", &[]).await?;
        let row = first.query_one("SELECT current_schema(), current_schemas(false), (current_schemas(true))[1], 'public' = ANY(current_schemas(false))", &[]).await?;
        let schema: String = row.try_get(0)?;
        let visible: Vec<String> = row.try_get(1)?;
        let implicit: String = row.try_get(2)?;
        let has_public: bool = row.try_get(3)?;
        let outside_path = first.query("SELECT id FROM dbx_compat_a", &[]).await.err().and_then(|error| error.code().map(|code| code.code().to_owned()));
        let quoted = first.query("SELECT \"Id\" FROM public.dbx_compat_a", &[]).await.err().and_then(|error| error.code().map(|code| code.code().to_owned()));
        let qualified: i32 = first.query_one("SELECT ID AS \"列\"\"名\" FROM public.dbx_compat_a WHERE id=1", &[]).await?.try_get("列\"名")?;
        let second_visible: Vec<String> = second.query_one("SELECT current_schemas(false)", &[]).await?.try_get(0)?;
        first.execute("RESET search_path", &[]).await?;
        let restored: String = first.query_one("SHOW search_path", &[]).await?.try_get(0)?;
        Ok::<_, tokio_postgres::Error>((schema, visible, implicit, has_public, outside_path, quoted, qualified, second_visible, restored))
    }.await.map_err(|error| error.to_string());
    drop(first);
    drop(second);
    let _ = first_io.await;
    let _ = second_io.await;
    let (
        schema,
        visible,
        implicit,
        has_public,
        outside_path,
        quoted,
        qualified,
        second_visible,
        restored,
    ) = result?;
    validate_search_path(
        &schema,
        &visible,
        &implicit,
        has_public,
        outside_path.as_deref(),
        quoted.as_deref(),
        qualified,
        &second_visible,
        &restored,
    )?;
    Ok(json!({"set": visible, "isolated": second_visible, "reset": restored}))
}

async fn schema_path_dbx(url: &str) -> Result<Value, String> {
    let pool = dbx::connect_with_max_connections(url, TIMEOUT, 1).await?;
    let result = async {
        let rows = dbx::execute_query_with_schema(
            &pool,
            "public",
            "SELECT id, name FROM dbx_compat_a WHERE id <= 2 ORDER BY id",
        )
        .await?
        .rows;
        let path = dbx::execute_query(&pool, "SHOW search_path").await?.rows;
        if rows
            != vec![
                vec![json!(1), json!("中文")],
                vec![json!(2), json!("null")],
                vec![json!(2), json!("null")],
            ]
            || path != vec![vec![json!("\"$user\", public")]]
        {
            return Err(format!(
                "unexpected DBX rows or reset path: {rows:?}, {path:?}"
            ));
        }
        Ok(json!({"rows": rows, "reset": path}))
    }
    .await;
    pool.close();
    result
}

async fn schema_path_acceptance(url: &str) -> bool {
    let wire = report("wire.schema_path", schema_path_wire(url)).await;
    let dbx = report("dbx.query_with_schema", schema_path_dbx(url)).await;
    wire && dbx
}

async fn database_cases(port: u16, postgres_exists: bool) -> bool {
    let mut passed = true;
    for (case, database, target, exists) in [
        ("explicit", Some("default_db"), "default_db", true),
        ("absent", Some("missing"), "missing", false),
        ("empty", None, "postgres", postgres_exists),
        ("whitespace", Some("  "), "postgres", postgres_exists),
    ] {
        let config: dbx::models::connection::ConnectionConfig = serde_json::from_value(json!({
            "id": "test", "name": "test", "db_type": "postgres", "host": "127.0.0.1", "port": port,
            "username": "postgres", "password": "", "database": database, "url_params": "sslmode=disable"
        })).expect("valid DBX connection config");
        assert_eq!(config.effective_database(), Some(target));
        let url = config.connection_url();
        passed &= report(case, async move {
            let startup = tokio_postgres::connect(&url, NoTls).await;
            match startup {
                Ok((client, connection)) if exists => {
                    let task = tokio::spawn(connection);
                    let query = client
                        .simple_query("SELECT id FROM dbx_compat_a ORDER BY id LIMIT 1")
                        .await;
                    drop(client);
                    task.abort();
                    let messages = query.map_err(|error| error.to_string())?;
                    let value = messages.into_iter().find_map(|message| match message {
                        tokio_postgres::SimpleQueryMessage::Row(row) => {
                            row.get(0).map(str::to_owned)
                        }
                        _ => None,
                    });
                    let expected = if target == "postgres" { "93" } else { "1" };
                    if value.as_deref() != Some(expected) {
                        return Err(format!(
                            "database {target:?} expected {expected}, got {value:?}"
                        ));
                    }
                    Ok(json!({"database": target, "connected": true}))
                }
                Err(error)
                    if !exists && error.code().is_some_and(|code| code.code() == "3D000") =>
                {
                    Ok(json!({"database": target, "connected": false, "sqlstate": "3D000"}))
                }
                _ => Err(format!("unexpected startup result for database {target:?}")),
            }
        })
        .await;
    }
    passed
}

fn parse_fixtures() -> usize {
    let fixtures: Value = serde_json::from_str(include_str!("../../fixtures/queries.json"))
        .expect("valid checked-in fixture JSON");
    fixtures["queries"]
        .as_array()
        .expect("fixture queries")
        .iter()
        .filter(|fixture| {
            let sql = fixture["sql"].as_str().expect("fixture SQL");
            let result = Parser::parse_sql(&PostgreSqlDialect {}, sql);
            match result {
                Ok(statements) if statements.len() == 1 => {
                    println!("{}", json!({"case": fixture["case"], "statements": 1}));
                    false
                }
                outcome => {
                    eprintln!("{}: {outcome:?}", fixture["case"]);
                    true
                }
            }
        })
        .count()
}

fn read_identity(row: &Row) -> Result<Value, tokio_postgres::Error> {
    let pid: String = row.try_get(0)?;
    let address: String = row.try_get(1)?;
    let port: String = row.try_get(2)?;
    Ok(json!([pid, address, port]))
}

async fn report<T: Serialize, E: Display>(
    case: &str,
    future: impl Future<Output = Result<T, E>>,
) -> bool {
    match tokio::time::timeout(TIMEOUT, future).await {
        Ok(Ok(value)) => {
            println!("{}", json!({"case": case, "value": value}));
            true
        }
        Ok(Err(error)) => failure(case, error),
        Err(error) => failure(case, error),
    }
}

fn failure(case: &str, error: impl Display) -> bool {
    println!("{}", json!({"case": case, "error": error.to_string()}));
    false
}
