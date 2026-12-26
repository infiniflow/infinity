// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use catalog::{
    layout,
    value_format::{ColumnDefValue, IndexDefValue},
    PgObject,
};
use expression::Value;
use storage::wal::ddl_def::ConstraintType;

use super::catalog::{
    attribute_number, reserve_row, CatalogRelation, CatalogSnapshot, CATALOG_SCHEMA, PUBLIC_SCHEMA,
};
use super::describe::describe_declared_column;
use super::information_schema::{constraints, describe_default, has_constraint};
use super::materialization::Materialization;
use super::{QueryError, ResultColumn, Type};

pub(super) const ATTRIBUTE: &[(&str, Type, i16)] = &[
    ("attrelid", Type::Oid, 1),
    ("attname", Type::Name, 2),
    ("atttypid", Type::Oid, 3),
    ("attlen", Type::Int2, 5),
    ("attnum", Type::Int2, 6),
    ("atttypmod", Type::Int4, 9),
    ("attnotnull", Type::Bool, 14),
    ("atthasdef", Type::Bool, 15),
    ("attidentity", Type::Char, 17),
    ("attgenerated", Type::Char, 18),
    ("attisdropped", Type::Bool, 19),
];
pub(super) const TYPE: &[(&str, Type, i16)] = &[
    ("oid", Type::Oid, 1),
    ("typname", Type::Name, 2),
    ("typnamespace", Type::Oid, 3),
    ("typlen", Type::Int2, 5),
    ("typtype", Type::Char, 7),
    ("typelem", Type::Oid, 14),
    ("typnotnull", Type::Bool, 25),
    ("typbasetype", Type::Oid, 26),
];
pub(super) const ATTRDEF: &[(&str, Type, i16)] = &[
    ("oid", Type::Oid, 1),
    ("adrelid", Type::Oid, 2),
    ("adnum", Type::Int2, 3),
    ("adbin", Type::PgNodeTree, 4),
];
pub(super) const INDEX: &[(&str, Type, i16)] = &[
    ("indexrelid", Type::Oid, 1),
    ("indrelid", Type::Oid, 2),
    ("indnatts", Type::Int2, 3),
    ("indnkeyatts", Type::Int2, 4),
    ("indisunique", Type::Bool, 5),
    ("indisprimary", Type::Bool, 6),
    ("indisvalid", Type::Bool, 10),
    ("indisready", Type::Bool, 12),
    ("indislive", Type::Bool, 13),
    ("indkey", Type::Int2Vector, 15),
];
pub(super) const CONSTRAINT: &[(&str, Type, i16)] = &[
    ("oid", Type::Oid, 1),
    ("conname", Type::Name, 2),
    ("connamespace", Type::Oid, 3),
    ("contype", Type::Char, 4),
    ("conrelid", Type::Oid, 8),
    ("conindid", Type::Oid, 10),
    ("confrelid", Type::Oid, 12),
    ("conkey", Type::Int2Array, 19),
];
pub(super) const DEPEND: &[(&str, Type, i16)] = &[
    ("classid", Type::Oid, 1),
    ("objid", Type::Oid, 2),
    ("objsubid", Type::Int4, 3),
    ("refclassid", Type::Oid, 4),
    ("refobjid", Type::Oid, 5),
    ("refobjsubid", Type::Int4, 6),
    ("deptype", Type::Char, 7),
];
pub(super) const SEQUENCE: &[(&str, Type, i16)] = &[
    ("seqrelid", Type::Oid, 1),
    ("seqtypid", Type::Oid, 2),
    ("seqstart", Type::Int8, 3),
    ("seqincrement", Type::Int8, 4),
    ("seqmax", Type::Int8, 5),
    ("seqmin", Type::Int8, 6),
    ("seqcache", Type::Int8, 7),
    ("seqcycle", Type::Bool, 8),
];
pub(super) const ENUM: &[(&str, Type, i16)] = &[
    ("oid", Type::Oid, 1),
    ("enumtypid", Type::Oid, 2),
    ("enumsortorder", Type::Float4, 3),
    ("enumlabel", Type::Name, 4),
];

pub(super) fn attribute_rows(
    snapshot: &CatalogSnapshot<'_>,
    relations: &[CatalogRelation],
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    let mut rows = Vec::new();
    let (tables, oids) = table_oids(snapshot, budget)?;
    for (table, oid) in tables.iter().zip(oids) {
        for column in &table.columns {
            let descriptor = catalog_column(column)?;
            let attribute = attribute_number(column.column_id)?;
            reserve_row(budget, ATTRIBUTE.len(), descriptor.name.len())?;
            rows.push(attribute_row(
                i64::from(oid),
                descriptor,
                attribute,
                column
                    .default
                    .as_ref()
                    .is_some_and(|value| layout::default_text_of(value).is_some()),
            ));
        }
    }
    for relation in relations {
        for column in relation.binding("").columns {
            let Some(origin) = column.origin else {
                continue;
            };
            reserve_row(budget, ATTRIBUTE.len(), column.name.len())?;
            rows.push(attribute_row(
                i64::from(origin.relation_oid),
                column,
                i64::from(origin.attribute_number),
                false,
            ));
        }
    }
    Ok(rows)
}

fn attribute_row(oid: i64, column: ResultColumn, attnum: i64, has_default: bool) -> Vec<Value> {
    vec![
        Value::Int(oid),
        Value::Str(column.name),
        Value::Int(i64::from(column.data_type.oid())),
        Value::Int(i64::from(column.data_type.length())),
        Value::Int(attnum),
        Value::Int(i64::from(column.type_modifier)),
        Value::Bool(!column.nullable),
        Value::Bool(has_default),
        Value::Int(0),
        Value::Int(0),
        Value::Bool(false),
    ]
}

pub(super) fn type_rows(budget: &mut Materialization) -> Result<Vec<Vec<Value>>, QueryError> {
    Type::BUILTINS
        .iter()
        .copied()
        .map(|data_type| {
            let name = data_type.catalog_name();
            reserve_row(budget, TYPE.len(), name.len())?;
            Ok(vec![
                Value::Int(i64::from(data_type.oid())),
                Value::Str(name.to_owned()),
                Value::Int(CATALOG_SCHEMA),
                Value::Int(i64::from(data_type.length())),
                Value::Int(i64::from(b'b')),
                Value::Int(
                    data_type
                        .array_element()
                        .map_or(0, |element| i64::from(element.oid())),
                ),
                Value::Bool(false),
                Value::Int(0),
            ])
        })
        .collect()
}

pub(super) fn default_rows(
    snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    let (tables, oids) = table_oids(snapshot, budget)?;
    let mut identities = Vec::new();
    let mut defaults = Vec::new();
    for (table, oid) in tables.iter().zip(oids) {
        for column in &table.columns {
            let Some(native) = &column.default else {
                continue;
            };
            let data_type = catalog_column(column)?.data_type;
            let Some(default) = describe_default(native, data_type) else {
                continue;
            };
            reserve_row(budget, ATTRDEF.len(), default.len())?;
            let attnum = attribute_number(column.column_id)?;
            identities.push(PgObject::ColumnDefault(
                table.db_id,
                table.table_id,
                (attnum - 1) as u64,
            ));
            defaults.push((oid, attnum, default));
        }
    }
    Ok(snapshot
        .oids(&identities)?
        .into_iter()
        .zip(defaults)
        .map(|(oid, (table, attnum, default))| {
            vec![
                Value::Int(i64::from(oid)),
                Value::Int(i64::from(table)),
                Value::Int(attnum),
                Value::Str(default),
            ]
        })
        .collect())
}

pub(super) fn index_rows(
    snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    let (tables, oids) = table_oids(snapshot, budget)?;
    let mut identities = Vec::new();
    let mut keys = Vec::new();
    for (table, table_oid) in tables.iter().zip(oids) {
        for index in snapshot.indexes(table)?.iter() {
            let id = index
                .index_id
                .ok_or_else(|| QueryError::new("XX000", "index has no catalog identity"))?;
            let (width, encoded) = index_key_columns(table, index)?;
            reserve_row(budget, INDEX.len(), encoded.len())?;
            identities.push(PgObject::Index(table.db_id, table.table_id, id));
            keys.push((table_oid, width, encoded));
        }
    }
    Ok(snapshot
        .oids(&identities)?
        .into_iter()
        .zip(keys)
        .map(|(index_oid, (table_oid, width, keys))| {
            vec![
                Value::Int(i64::from(index_oid)),
                Value::Int(i64::from(table_oid)),
                Value::Int(i64::from(width)),
                Value::Int(i64::from(width)),
                Value::Bool(false),
                Value::Bool(false),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
                Value::Str(keys),
            ]
        })
        .collect())
}

fn index_key_columns(
    table: &layout::TableLayout,
    index: &IndexDefValue,
) -> Result<(i16, String), QueryError> {
    let expression = index.base.index_type == "SECONDARYFUNCTIONAL"
        || index.extra.iter().any(|(key, value)| {
            key == "is_json_index" && value == &expression::json::Json::Bool(true)
        });
    let mut columns = Vec::new();
    for name in &index.base.column_names {
        let number = if expression {
            0
        } else {
            index_column_number(table, name)?
        };
        columns.push(number.to_string());
    }
    let width = i16::try_from(columns.len())
        .map_err(|_| QueryError::new("54000", "PostgreSQL index has too many attributes"))?;
    Ok((width, columns.join(" ")))
}

fn index_column_number(table: &layout::TableLayout, name: &str) -> Result<i64, QueryError> {
    let column = table
        .columns
        .iter()
        .find(|column| column.column_name == name)
        .ok_or_else(|| QueryError::new("XX000", "index references an absent column"))?;
    attribute_number(column.column_id)
}

pub(super) fn constraint_rows(
    snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    let (tables, oids) = table_oids(snapshot, budget)?;
    let mut identities = Vec::new();
    let mut constraints_data = Vec::new();
    for (table, table_oid) in tables.iter().zip(oids) {
        for constraint in constraints(table) {
            let kind = if constraint.kind == ConstraintType::PrimaryKey {
                b'p'
            } else {
                b'u'
            };
            let mut columns = Vec::new();
            for column in constraint.columns {
                columns.push(attribute_number(column.column_id)?.to_string());
            }
            let keys = format!("{{{}}}", columns.join(","));
            reserve_row(budget, CONSTRAINT.len(), constraint.name.len() + keys.len())?;
            identities.push(constraint.identity);
            constraints_data.push((table_oid, constraint.name, kind, keys));
        }
    }
    Ok(snapshot
        .oids(&identities)?
        .into_iter()
        .zip(constraints_data)
        .map(|(oid, (table_oid, name, kind, keys))| {
            vec![
                Value::Int(i64::from(oid)),
                Value::Str(name),
                Value::Int(PUBLIC_SCHEMA),
                Value::Int(i64::from(kind)),
                Value::Int(i64::from(table_oid)),
                Value::Int(0),
                Value::Int(0),
                Value::Str(keys),
            ]
        })
        .collect())
}

pub(super) fn dependency_rows(
    snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    let mut rows = Vec::new();
    for row in snapshot.rows(CatalogRelation::Index, budget)?.iter() {
        if let (Value::Int(index), Value::Int(table), Value::Str(keys)) =
            (&row[0], &row[1], &row[9])
        {
            for key in keys
                .split_ascii_whitespace()
                .filter_map(|key| key.parse::<i64>().ok())
                .filter(|&key| key > 0)
            {
                reserve_row(budget, DEPEND.len(), 0)?;
                rows.push(dependency_row(CatalogRelation::Class, *index, *table, key));
            }
        }
    }
    for row in snapshot.rows(CatalogRelation::Attrdef, budget)?.iter() {
        if let [Value::Int(default), Value::Int(table), Value::Int(key), ..] = row.as_slice() {
            reserve_row(budget, DEPEND.len(), 0)?;
            rows.push(dependency_row(
                CatalogRelation::Attrdef,
                *default,
                *table,
                *key,
            ));
        }
    }
    Ok(rows)
}

fn dependency_row(kind: CatalogRelation, oid: i64, table: i64, column: i64) -> Vec<Value> {
    vec![
        Value::Int(kind as i64),
        Value::Int(oid),
        Value::Int(0),
        Value::Int(CatalogRelation::Class as i64),
        Value::Int(table),
        Value::Int(column),
        Value::Int(i64::from(b'a')),
    ]
}

fn table_oids<'a>(
    snapshot: &'a CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<(&'a [layout::TableLayout], Vec<u32>), QueryError> {
    let tables = snapshot.tables()?;
    let mut identities = Vec::new();
    for table in tables {
        reserve_row(budget, 1, 0)?;
        identities.push(PgObject::Table(table.db_id, table.table_id));
    }
    Ok((tables, snapshot.oids(&identities)?))
}

pub(super) fn column_declaration(column: &ColumnDefValue) -> Result<(String, bool), QueryError> {
    let declared = layout::type_text_of(&column.column_type)
        .ok_or_else(|| QueryError::new("XX000", "unrecognized native catalog data type"))?;
    let nullable = !has_constraint(column, ConstraintType::NotNull)
        && !has_constraint(column, ConstraintType::PrimaryKey);
    Ok((declared, nullable))
}

fn catalog_column(column: &ColumnDefValue) -> Result<ResultColumn, QueryError> {
    let (declared, nullable) = column_declaration(column)?;
    Ok(describe_declared_column(
        column.column_name.clone(),
        &declared,
        nullable,
    )?)
}
