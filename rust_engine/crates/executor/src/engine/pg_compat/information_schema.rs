// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use catalog::{layout, value_format::ColumnDefValue, PgObject};
use expression::{json::Json, Value};
use storage::wal::ddl_def::ConstraintType;

use super::catalog::{attribute_number, reserve_row};
use super::describe::describe_declared_column;
use super::materialization::Materialization;
use super::{QueryError, Type};

pub(super) const COLUMNS: &[(&str, Type, i16)] = &[
    ("table_catalog", Type::Name, 1),
    ("table_schema", Type::Name, 2),
    ("table_name", Type::Name, 3),
    ("column_name", Type::Name, 4),
    ("ordinal_position", Type::Int4, 5),
    ("column_default", Type::Text, 6),
    ("is_nullable", Type::Text, 7),
    ("data_type", Type::Text, 8),
    ("character_maximum_length", Type::Int4, 9),
    ("numeric_precision", Type::Int4, 11),
    ("numeric_scale", Type::Int4, 13),
];
pub(super) const TABLE_CONSTRAINTS: &[(&str, Type, i16)] = &[
    ("constraint_catalog", Type::Name, 1),
    ("constraint_schema", Type::Name, 2),
    ("constraint_name", Type::Name, 3),
    ("table_catalog", Type::Name, 4),
    ("table_schema", Type::Name, 5),
    ("table_name", Type::Name, 6),
    ("constraint_type", Type::Text, 7),
];
pub(super) const KEY_COLUMN_USAGE: &[(&str, Type, i16)] = &[
    ("constraint_catalog", Type::Name, 1),
    ("constraint_schema", Type::Name, 2),
    ("constraint_name", Type::Name, 3),
    ("table_catalog", Type::Name, 4),
    ("table_schema", Type::Name, 5),
    ("table_name", Type::Name, 6),
    ("column_name", Type::Name, 7),
    ("ordinal_position", Type::Int4, 8),
];

pub(super) fn column_rows(
    tables: &[layout::TableLayout],
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    let mut rows = Vec::new();
    for table in tables {
        for column in &table.columns {
            let declared = layout::type_text_of(&column.column_type)
                .ok_or_else(|| QueryError::new("XX000", "unrecognized native catalog data type"))?;
            let nullable = !has_constraint(column, ConstraintType::NotNull)
                && !has_constraint(column, ConstraintType::PrimaryKey);
            let descriptor = describe_declared_column(String::new(), &declared, nullable)?;
            let type_name = descriptor.data_type.sql_name();
            let default = column
                .default
                .as_ref()
                .and_then(|value| describe_default(value, descriptor.data_type));
            let numeric = numeric_fields(descriptor.data_type, descriptor.type_modifier);
            let width = match (descriptor.data_type, descriptor.type_modifier) {
                (Type::Varchar, width) if width >= 4 => Value::Int(i64::from(width - 4)),
                _ => Value::Null,
            };
            reserve_row(
                budget,
                COLUMNS.len(),
                table.db_name.len()
                    + table.table_name.len()
                    + column.column_name.len()
                    + type_name.len()
                    + default.as_ref().map_or(0, String::len),
            )?;
            rows.push(vec![
                Value::Str(table.db_name.clone()),
                Value::Str("public".to_owned()),
                Value::Str(table.table_name.clone()),
                Value::Str(column.column_name.clone()),
                Value::Int(attribute_number(column.column_id)?),
                default.map_or(Value::Null, Value::Str),
                Value::Str(if nullable { "YES" } else { "NO" }.to_owned()),
                Value::Str(type_name.to_owned()),
                width,
                numeric.0,
                numeric.1,
            ]);
        }
    }
    Ok(rows)
}

pub(super) fn describe_default(value: &Json, data_type: Type) -> Option<String> {
    let text = layout::default_text_of(value)?;
    Some(match data_type {
        Type::Name | Type::Text | Type::Varchar => {
            format!("'{}'::{}", text.replace('\'', "''"), data_type.sql_name())
        }
        _ => text,
    })
}

fn numeric_fields(data_type: Type, modifier: i32) -> (Value, Value) {
    let fields = match data_type {
        Type::Int2 => (16, Some(0)),
        Type::Int4 => (32, Some(0)),
        Type::Int8 => (64, Some(0)),
        Type::Float4 => (24, None),
        Type::Float8 => (53, None),
        Type::Numeric if modifier >= 4 => ((modifier - 4) >> 16, Some((modifier - 4) & 0x7ff)),
        _ => return (Value::Null, Value::Null),
    };
    (
        Value::Int(i64::from(fields.0)),
        fields
            .1
            .map_or(Value::Null, |scale| Value::Int(i64::from(scale))),
    )
}

pub(super) fn constraint_rows(
    tables: &[layout::TableLayout],
    keys: bool,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    let mut rows = Vec::new();
    for table in tables {
        for constraint in constraints(table) {
            let kind = if constraint.kind == ConstraintType::PrimaryKey {
                "PRIMARY KEY"
            } else {
                "UNIQUE"
            };
            if keys {
                for (position, column) in constraint.columns.iter().enumerate() {
                    rows.push(constraint_row(
                        table,
                        &constraint.name,
                        kind,
                        Some((&column.column_name, position as i64 + 1)),
                        budget,
                    )?);
                }
            } else {
                rows.push(constraint_row(table, &constraint.name, kind, None, budget)?);
            }
        }
    }
    Ok(rows)
}

pub(super) struct NativeConstraint<'a> {
    pub identity: PgObject,
    pub name: String,
    pub kind: ConstraintType,
    pub columns: Vec<&'a ColumnDefValue>,
}

pub(super) fn constraints(table: &layout::TableLayout) -> Vec<NativeConstraint<'_>> {
    let mut constraints = Vec::new();
    let primary: Vec<_> = table
        .columns
        .iter()
        .filter(|column| has_constraint(column, ConstraintType::PrimaryKey))
        .collect();
    if !primary.is_empty() {
        constraints.push(NativeConstraint {
            identity: PgObject::PrimaryKey(table.db_id, table.table_id),
            name: format!("{}_pkey", table.table_name),
            kind: ConstraintType::PrimaryKey,
            columns: primary,
        });
    }
    for column in table
        .columns
        .iter()
        .filter(|column| has_constraint(column, ConstraintType::Unique))
    {
        constraints.push(NativeConstraint {
            identity: PgObject::Unique(table.db_id, table.table_id, column.column_id as u64),
            name: format!("{}_{}_key", table.table_name, column.column_name),
            kind: ConstraintType::Unique,
            columns: vec![column],
        });
    }
    constraints
}

fn constraint_row(
    table: &layout::TableLayout,
    name: &str,
    kind: &str,
    column: Option<(&str, i64)>,
    budget: &mut Materialization,
) -> Result<Vec<Value>, QueryError> {
    reserve_row(
        budget,
        KEY_COLUMN_USAGE.len(),
        table.db_name.len() * 2
            + table.table_name.len()
            + name.len()
            + kind.len()
            + column.map_or(0, |(name, _)| name.len()),
    )?;
    let mut row = vec![
        Value::Str(table.db_name.clone()),
        Value::Str("public".to_owned()),
        Value::Str(name.to_owned()),
        Value::Str(table.db_name.clone()),
        Value::Str("public".to_owned()),
        Value::Str(table.table_name.clone()),
    ];
    if let Some((column, ordinal)) = column {
        row.push(Value::Str(column.to_owned()));
        row.push(Value::Int(ordinal));
    } else {
        row.push(Value::Str(kind.to_owned()));
    }
    Ok(row)
}

pub(super) fn has_constraint(column: &ColumnDefValue, constraint: ConstraintType) -> bool {
    column.constraints.contains(&(constraint as i64))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use catalog::value_format::{column_def_bytes, column_def_from_bytes};
    use storage::catalog_format::table_column_prefix;

    use super::*;
    use crate::{Engine, QueryResult};

    #[tokio::test]
    async fn catalogs_expose_constraints_in_a_reopened_legacy_layout() {
        let scratch =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
        std::fs::create_dir_all(&scratch).unwrap();
        let directory = tempfile::Builder::new()
            .prefix("legacy-constraints-")
            .tempdir_in(scratch)
            .unwrap();
        {
            let engine = Engine::open_async(directory.path(), Default::default())
                .await
                .unwrap();
            engine
                .execute("CREATE TABLE legacy_metadata (id INT, email VARCHAR); FLUSH DATA")
                .await
                .unwrap();
            let qualified = "default_db.legacy_metadata";
            let meta = engine.table_meta(qualified).unwrap();
            let db_id = engine.database_id_of(qualified).to_string();
            let store = engine.storage.catalog.store();
            let records = store
                .scan_prefix(table_column_prefix(&db_id, &meta.id.to_string()).as_bytes())
                .unwrap();
            assert_eq!(records.len(), 2);
            // Load the actual persisted ColumnDef encoding used by older
            // directories, including constraints that the Rust SQL DDL does
            // not create itself.
            for (key, bytes) in records {
                let mut column = column_def_from_bytes(&bytes).unwrap();
                column.constraints.push(if column.column_name == "id" {
                    ConstraintType::PrimaryKey
                } else {
                    ConstraintType::Unique
                } as i64);
                store.put(&key, &column_def_bytes(&column)).unwrap();
            }
            store.flush().unwrap();
        }
        let engine = Arc::new(
            Engine::open_async(directory.path(), Default::default())
                .await
                .unwrap(),
        );
        let session = engine.open_session("default_db");
        let query = async |sql: &str| {
            let plan = engine
                .prepare_postgres(session, sql.to_owned(), &[], None)
                .await
                .unwrap();
            let QueryResult::Rows { rows, .. } = engine
                .execute_postgres(session, &plan, &[], None)
                .await
                .unwrap()
            else {
                panic!("expected catalog rows");
            };
            rows.rows()
        };
        assert_eq!(query("SELECT tc.constraint_type, kcu.column_name \
            FROM information_schema.table_constraints tc JOIN information_schema.key_column_usage kcu \
            ON tc.constraint_name = kcu.constraint_name AND tc.table_catalog = kcu.table_catalog \
            WHERE tc.table_name = 'legacy_metadata' ORDER BY tc.constraint_type").await,
            [vec![Value::Str("PRIMARY KEY".into()), Value::Str("id".into())],
             vec![Value::Str("UNIQUE".into()), Value::Str("email".into())]]);
        assert_eq!(
            query(
                "SELECT conname, conkey[1] FROM pg_constraint \
            WHERE conrelid = 'public.legacy_metadata'::regclass ORDER BY conname"
            )
            .await,
            [
                vec![
                    Value::Str("legacy_metadata_email_key".into()),
                    Value::Int(2)
                ],
                vec![Value::Str("legacy_metadata_pkey".into()), Value::Int(1)]
            ]
        );
        assert_eq!(query("SELECT attnotnull FROM pg_attribute WHERE attrelid = 'public.legacy_metadata'::regclass AND attname = 'id'").await,
            [vec![Value::Bool(true)]]);
    }
}
