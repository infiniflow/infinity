// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use serde::Deserialize;
use serde_json::{json, Value};
use tokio_postgres::{
    types::{ToSql, Type},
    NoTls,
};

#[derive(Deserialize)]
struct Fixtures {
    queries: Vec<Fixture>,
}

#[derive(Deserialize)]
struct Fixture {
    case: String,
    sql: String,
    parse_oids: Vec<u32>,
    parameter_oids: Vec<u32>,
    columns: Vec<Column>,
}

#[derive(Deserialize)]
struct Column {
    name: String,
    oid: u32,
}

pub async fn check(url: &str) -> Result<Vec<Value>, String> {
    let fixtures: Fixtures = serde_json::from_str(include_str!("../../fixtures/queries.json"))
        .map_err(|error| error.to_string())?;
    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .map_err(|error| error.to_string())?;
    let driver = tokio::spawn(connection);
    let mut results = Vec::new();
    let mut errors = Vec::new();
    for fixture in fixtures.queries {
        let expected_error = if fixture.case == "columns_primary" {
            Some("0A000")
        } else if fixture.case.starts_with("write_") {
            Some("25006")
        } else {
            None
        };
        let result = execute(&client, &fixture).await;
        match (result, expected_error) {
            (Ok(count), None) => results.push(json!({"case": fixture.case, "rows": count})),
            (Err(error), Some(code)) if error == code => {
                results.push(json!({"case": fixture.case, "sqlstate": code}));
            }
            (result, expected) => errors.push(format!(
                "{}: {result:?}, expected {expected:?}",
                fixture.case
            )),
        }
    }
    drop(client);
    driver.abort();
    if errors.is_empty() {
        Ok(results)
    } else {
        Err(errors.join("\n"))
    }
}

async fn execute(client: &tokio_postgres::Client, fixture: &Fixture) -> Result<usize, String> {
    let types = fixture
        .parse_oids
        .iter()
        .map(|oid| Type::from_oid(*oid).ok_or_else(|| format!("unrecognized fixture OID {oid}")))
        .collect::<Result<Vec<_>, _>>()?;
    let pg_error = |error: tokio_postgres::Error| {
        error
            .code()
            .map_or_else(|| error.to_string(), |code| code.code().to_owned())
    };
    let statement = client
        .prepare_typed(&fixture.sql, &types)
        .await
        .map_err(pg_error)?;
    let parameter_oids: Vec<_> = statement.params().iter().map(Type::oid).collect();
    if parameter_oids != fixture.parameter_oids {
        return Err(format!("parameter OIDs changed: {parameter_oids:?}"));
    }
    let columns = statement.columns();
    if !columns
        .iter()
        .map(|column| (column.name(), column.type_().oid()))
        .eq(fixture
            .columns
            .iter()
            .map(|column| (column.name.as_str(), column.oid)))
    {
        return Err(format!("column descriptions changed: {columns:?}"));
    }
    let params: Vec<&(dyn ToSql + Sync)> = match fixture.case.as_str() {
        "parameter_inference" => vec![&42_i32],
        "list_tables" => vec![&"public", &"%%", &""],
        "filter_tables" => vec![&"public", &"%dbx_compat_b%", &""],
        "root_tables_first" | "root_tables_next" => vec![&"public"],
        "columns_primary" | "columns_compat" => vec![&"public", &"dbx_compat_a"],
        _ => Vec::new(),
    };
    let rows = client.query(&statement, &params).await.map_err(pg_error)?;
    if fixture.case == "columns_compat" && rows.len() != 2 {
        return Err(format!("column fallback returned {} rows", rows.len()));
    }
    Ok(rows.len())
}
