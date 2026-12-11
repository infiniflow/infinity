// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use dbx_driver_postgres as dbx;
use dbx_sql_data::data_grid_sql::{
    prepare_data_grid_save, DataGridSavePreparation, DataGridSaveStatementOptions,
};
use serde_json::{json, Value};

use super::{WireValue, TIMEOUT};
use tokio_postgres::NoTls;

const PREVIEW: &str =
    "SELECT (tableoid::text || ':' || ctid::text || ':' || xmin::text) AS \"__DBX_ROWID\", \
    id, value FROM public.duplicate_rows ORDER BY ctid";

fn prepare(
    rows: Vec<Vec<Value>>,
    index: usize,
    value: Option<&str>,
) -> Result<DataGridSavePreparation, String> {
    let options: DataGridSaveStatementOptions = serde_json::from_value(json!({
        "databaseType": "postgres",
        "tableMeta": {"schema": "public", "tableName": "duplicate_rows", "columns": [
            {"name": "id", "data_type": "integer"},
            {"name": "value", "data_type": "text", "is_nullable": true}
        ]},
        "columns": ["__DBX_ROWID", "id", "value"],
        "rows": rows,
        "dirtyRows": value.map_or_else(Vec::new, |value| vec![(index, vec![(2, json!(value))])]),
        "deletedRows": if value.is_some() { Vec::new() } else { vec![index] },
    }))
    .map_err(|error| error.to_string())?;
    let plan = prepare_data_grid_save(options);
    if plan.validation_error.is_some()
        || plan.statements.len() != 1
        || plan.keyless_guards.len() != 1
    {
        return Err(format!(
            "expected one SQL statement and one guard: {plan:?}"
        ));
    }
    Ok(plan)
}

pub async fn check(url: &str) -> Result<Value, String> {
    let pool = dbx::connect_with_max_connections(url, TIMEOUT, 2).await?;
    let query = async |sql: &str| dbx::execute_query_with_schema(&pool, "public", sql).await;
    query("CREATE TABLE duplicate_rows (id int, value text)").await?;
    query("INSERT INTO duplicate_rows VALUES (1, 'same'), (1, 'same')").await?;
    let before = query(PREVIEW).await?.rows;
    if before.len() != 2 || before[0][0] == before[1][0] || before[0][1..] != before[1][1..] {
        return Err(format!(
            "expected separate locators on duplicate rows: {before:?}"
        ));
    }
    let mut evidence = Vec::new();
    let update = prepare(before.clone(), 0, Some("updated"))?;
    let guard = async |plan: &DataGridSavePreparation, expected| {
        let sql = &plan.keyless_guards[0].sql;
        let rows = query(sql).await?.rows;
        if rows != vec![vec![json!(expected)]] {
            return Err(format!("{sql}: expected {expected} matches, got {rows:?}"));
        }
        Ok::<_, String>(rows)
    };
    let apply = async |plan: &DataGridSavePreparation, expected| {
        let sql = &plan.statements[0];
        let count = query(sql).await?.affected_rows;
        if count != expected {
            return Err(format!(
                "{sql}: expected {expected} affected rows, got {count}"
            ));
        }
        Ok::<_, String>(
            json!({"sql": sql, "guard": plan.keyless_guards[0].sql, "affected_rows": count}),
        )
    };
    guard(&update, 1).await?;
    evidence.push(apply(&update, 1).await?);
    let after = query(PREVIEW).await?.rows;
    if after.len() != 2 || after[0] != before[1] || after[1][2] != json!("updated") {
        return Err(format!("save modified the wrong rows: {after:?}"));
    }
    guard(&update, 0).await?;
    evidence.push(apply(&update, 0).await?);

    // Keep the real current tableoid and ctid, but substitute the genuine
    // xmin of the old row version. Only the xmin comparison can fail now.
    let old = before[0][0].as_str().ok_or("invalid old locator")?;
    let (_, old_xmin) = old.rsplit_once(':').ok_or("missing old xmin")?;
    let current = after[1][0].as_str().ok_or("invalid current locator")?;
    let (location, current_xmin) = current.rsplit_once(':').ok_or("missing current xmin")?;
    if old_xmin == current_xmin {
        return Err("the rewrite did not change xmin".into());
    }
    let mut stale = after.clone();
    stale[1][0] = json!(format!("{location}:{old_xmin}"));
    for value in [Some("incorrect"), None] {
        let plan = prepare(stale.clone(), 1, value)?;
        guard(&plan, 0).await?;
        evidence.push(apply(&plan, 0).await?);
    }
    let delete = prepare(after.clone(), 1, None)?;
    guard(&delete, 1).await?;
    evidence.push(apply(&delete, 1).await?);
    guard(&delete, 0).await?;
    let remaining = query(PREVIEW).await?.rows;
    if remaining != vec![before[1].clone()] {
        return Err(format!("delete modified the duplicate row: {remaining:?}"));
    }
    let race = prepare(remaining.clone(), 0, Some("raced"))?;
    let locator = remaining[0][0]
        .as_str()
        .ok_or("invalid remaining locator")?;
    let concurrent = concurrent_update(url, &race.statements[0], locator).await?;
    guard(&race, 0).await?;
    let final_rows = query(PREVIEW).await?.rows;
    if final_rows.len() != 1 || final_rows[0][2] != json!("raced") {
        return Err(format!(
            "concurrent writes did not rewrite exactly one row: {final_rows:?}"
        ));
    }
    pool.close();
    Ok(
        json!({"before": before, "after_update": after, "remaining": remaining, "statements": evidence,
        "concurrent_update": concurrent, "final_rows": final_rows}),
    )
}

async fn concurrent_update(url: &str, sql: &str, expected_locator: &str) -> Result<Value, String> {
    let (first, first_connection) = tokio_postgres::connect(url, NoTls)
        .await
        .map_err(|error| error.to_string())?;
    let first_connection = tokio::spawn(first_connection);
    let (second, second_connection) = tokio_postgres::connect(url, NoTls)
        .await
        .map_err(|error| error.to_string())?;
    let second_connection = tokio::spawn(second_connection);
    let row = first
        .query_one(
            "SELECT tableoid, ctid, xmin FROM public.duplicate_rows",
            &[],
        )
        .await
        .map_err(|error| error.to_string())?;
    let table_oid: u32 = row.try_get(0).map_err(|error| error.to_string())?;
    let tid: WireValue = row.try_get(1).map_err(|error| error.to_string())?;
    let xmin: WireValue = row.try_get(2).map_err(|error| error.to_string())?;
    let [a, b, c, d, e, f] = tid.0.as_slice() else {
        return Err("expected a six-byte tid".into());
    };
    let block = u32::from_be_bytes([*a, *b, *c, *d]);
    let offset = u16::from_be_bytes([*e, *f]);
    let xmin = u32::from_be_bytes(xmin.0.try_into().map_err(|_| "expected a four-byte xid")?);
    let binary_locator = format!("{table_oid}:({block},{offset}):{xmin}");
    if binary_locator != expected_locator {
        return Err(format!(
            "binary locator {binary_locator} differs from {expected_locator}"
        ));
    }
    let (left, right) = tokio::join!(first.execute(sql, &[]), second.execute(sql, &[]));
    let classify = |result: Result<u64, tokio_postgres::Error>| -> Result<u64, String> {
        match result {
            Ok(count) => Ok(count),
            Err(error)
                if error.code()
                    == Some(&tokio_postgres::error::SqlState::T_R_SERIALIZATION_FAILURE) =>
            {
                Ok(0)
            }
            Err(error) => Err(error.to_string()),
        }
    };
    let counts = [classify(left)?, classify(right)?];
    if counts.iter().sum::<u64>() != 1 {
        return Err(format!(
            "concurrent rewrite affected a row {counts:?} times"
        ));
    }
    drop((first, second));
    first_connection.abort();
    second_connection.abort();
    Ok(json!({"sql": sql, "encoded_locator": binary_locator, "counts": counts}))
}
