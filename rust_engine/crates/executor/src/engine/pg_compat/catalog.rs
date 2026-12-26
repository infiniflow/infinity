// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use catalog::{layout, value_format::IndexDefValue, Catalog, PgObject};
use expression::Value;
use parser::postgres::{ast, parse_object_name, quote_identifier};
use planner::postgres::Relation;
use storage::MetaStore;

use super::describe::{apply_alias, relation_search, table_factor};
use super::exists::SubqueryPlan;
use super::information_schema;
use super::materialization::{limit_error, Materialization, CATALOG_BYTES};
use super::pg_catalog;
use super::{ColumnOrigin, ConnectionInfo, QueryError, ResultColumn, Type};

pub(super) const CATALOG_SCHEMA: i64 = 11;
pub(super) const PUBLIC_SCHEMA: i64 = 2200;
const INFORMATION_SCHEMA: i64 = 13207;
const SCHEMAS: [(i64, &str); 3] = [
    (CATALOG_SCHEMA, "pg_catalog"),
    (PUBLIC_SCHEMA, "public"),
    (INFORMATION_SCHEMA, "information_schema"),
];
const RELATIONS: [CatalogRelation; 16] = [
    CatalogRelation::Database,
    CatalogRelation::Namespace,
    CatalogRelation::Class,
    CatalogRelation::Inherits,
    CatalogRelation::Description,
    CatalogRelation::Columns,
    CatalogRelation::TableConstraints,
    CatalogRelation::KeyColumnUsage,
    CatalogRelation::Attribute,
    CatalogRelation::Type,
    CatalogRelation::Attrdef,
    CatalogRelation::Index,
    CatalogRelation::Constraint,
    CatalogRelation::Depend,
    CatalogRelation::Sequence,
    CatalogRelation::Enum,
];

pub(super) type CatalogRows = Rc<Vec<Vec<Value>>>;
pub(super) type CatalogIndexes = Rc<Vec<IndexDefValue>>;
type DescriptionKey = (i64, Option<i64>, i64);

pub(super) struct CatalogSnapshot<'a> {
    catalog: &'a Catalog,
    store: Box<dyn MetaStore + 'a>,
    database: &'a str,
    rows: RefCell<HashMap<CatalogRelation, CatalogRows>>,
    tables: std::cell::OnceCell<Vec<layout::TableLayout>>,
    descriptions: std::cell::OnceCell<HashMap<DescriptionKey, usize>>,
    indexes: RefCell<HashMap<(u64, u64), CatalogIndexes>>,
    pub(super) subqueries: RefCell<HashMap<*const ast::Query, Rc<SubqueryPlan>>>,
}

impl<'a> CatalogSnapshot<'a> {
    pub(super) fn open(
        catalog: &'a Catalog,
        database: &'a str,
        budget: &mut Materialization,
    ) -> Result<Self, QueryError> {
        budget.charge(CATALOG_BYTES).ok_or_else(limit_error)?;
        Ok(Self {
            catalog,
            store: catalog.store().read_snapshot(CATALOG_BYTES)?,
            database,
            rows: RefCell::new(HashMap::new()),
            tables: std::cell::OnceCell::new(),
            descriptions: std::cell::OnceCell::new(),
            indexes: RefCell::new(HashMap::new()),
            subqueries: RefCell::new(HashMap::new()),
        })
    }

    pub(super) fn rows(
        &self,
        input: CatalogRelation,
        budget: &mut Materialization,
    ) -> Result<CatalogRows, QueryError> {
        if let Some(rows) = self.rows.borrow().get(&input) {
            return Ok(Rc::clone(rows));
        }
        let rows = Rc::new(input.read_rows(self, budget)?);
        self.rows.borrow_mut().insert(input, Rc::clone(&rows));
        Ok(rows)
    }

    pub(super) fn tables(&self) -> Result<&[layout::TableLayout], QueryError> {
        if let Some(tables) = self.tables.get() {
            return Ok(tables);
        }
        let tables = layout::read_tables_of_db(self.store.as_ref(), self.database)?;
        Ok(self.tables.get_or_init(|| tables))
    }

    pub(super) fn description(
        &self,
        oid: i64,
        class: Option<i64>,
        attribute: i64,
        budget: &mut Materialization,
    ) -> Result<Value, QueryError> {
        let rows = self.rows(CatalogRelation::Description, budget)?;
        let key = (oid, class, attribute);
        let entries = rows.len().saturating_mul(2);
        let index = if let Some(descriptions) = self.descriptions.get() {
            descriptions.get(&key).copied()
        } else if budget
            .try_charge_optional(entries.saturating_mul(size_of::<(DescriptionKey, usize)>() * 2))?
        {
            let mut descriptions = HashMap::with_capacity(entries);
            for (index, row) in rows.iter().enumerate() {
                if let [Value::Int(oid), Value::Int(class), Value::Int(attribute), Value::Str(_)] =
                    row.as_slice()
                {
                    descriptions
                        .entry((*oid, Some(*class), *attribute))
                        .or_insert(index);
                    descriptions
                        .entry((*oid, None, *attribute))
                        .or_insert(index);
                }
            }
            self.descriptions
                .get_or_init(|| descriptions)
                .get(&key)
                .copied()
        } else {
            rows.iter().position(|row| {
                matches!(row.as_slice(), [Value::Int(found), Value::Int(found_class), Value::Int(found_attribute), Value::Str(_)]
                    if *found == oid && class.is_none_or(|class| class == *found_class) && *found_attribute == attribute)
            })
        };
        let Some(index) = index else {
            return Ok(Value::Null);
        };
        let Value::Str(value) = &rows[index][3] else {
            unreachable!("description index contains only text rows");
        };
        reserve_row(budget, 1, value.len())?;
        Ok(Value::Str(value.clone()))
    }

    pub(super) fn oids(&self, identities: &[PgObject]) -> Result<Vec<u32>, QueryError> {
        Ok(self.catalog.postgres_oids(identities)?)
    }

    pub(super) fn indexes(
        &self,
        table: &layout::TableLayout,
    ) -> Result<CatalogIndexes, QueryError> {
        let key = (table.db_id, table.table_id);
        if let Some(indexes) = self.indexes.borrow().get(&key) {
            return Ok(Rc::clone(indexes));
        }
        let indexes = Rc::new(layout::read_table_indexes(
            self.store.as_ref(),
            &table.db_id.to_string(),
            &table.table_id.to_string(),
        )?);
        self.indexes.borrow_mut().insert(key, Rc::clone(&indexes));
        Ok(indexes)
    }

    pub(super) fn bind_factor(
        &self,
        factor: &ast::TableFactor,
        connection: Option<&ConnectionInfo>,
    ) -> Result<Relation, QueryError> {
        let (name, alias) = table_factor(factor)?;
        let (table, schemas) = relation_search(name, self.database, connection)?;
        for schema in schemas {
            if let Some(relation) = CatalogRelation::lookup(&schema, &table) {
                return Ok(apply_alias(relation.binding(self.database), alias)?);
            }
            if schema == "public" && self.tables()?.iter().any(|meta| meta.table_name == table) {
                return Err(QueryError::new(
                    "0A000",
                    "PostgreSQL catalog subquery references native table",
                ));
            }
        }
        Err(QueryError::new(
            "42P01",
            format!("relation {name} does not exist"),
        ))
    }

    pub(super) fn regclass(
        &self,
        text: &str,
        connection: Option<&ConnectionInfo>,
        budget: &mut Materialization,
    ) -> Result<i64, QueryError> {
        if let Ok(oid) = text.trim().parse::<u32>() {
            return Ok(i64::from(oid));
        }
        let name = parse_object_name(text)
            .map_err(|_| QueryError::new("22P02", "invalid PostgreSQL relation name"))?;
        let (table, schemas) = relation_search(&name, self.database, connection)?;
        for schema in schemas {
            if let Some(relation) = CatalogRelation::lookup(&schema, &table) {
                return Ok(relation as i64);
            }
            if schema == "public" {
                if let Some(table) = self.tables()?.iter().find(|meta| meta.table_name == table) {
                    let oid = self
                        .catalog
                        .postgres_oids(&[PgObject::Table(table.db_id, table.table_id)])?[0];
                    return Ok(i64::from(oid));
                }
                let rows = self.rows(CatalogRelation::Class, budget)?;
                let mut matches = rows.iter().filter_map(|row| match row.as_slice() {
                    [Value::Int(oid), Value::Str(name), Value::Int(PUBLIC_SCHEMA), ..]
                        if name == &table =>
                    {
                        Some(*oid)
                    }
                    _ => None,
                });
                if let Some(oid) = matches.next() {
                    if matches.next().is_some() {
                        return Err(QueryError::new(
                            "42710",
                            format!("relation name {name} is ambiguous"),
                        ));
                    }
                    return Ok(oid);
                }
            }
        }
        Err(QueryError::new(
            "42P01",
            format!("relation {name} does not exist"),
        ))
    }

    pub(super) fn regclass_name(
        &self,
        oid: i64,
        connection: Option<&ConnectionInfo>,
        budget: &mut Materialization,
    ) -> Result<String, QueryError> {
        let rows = self.rows(CatalogRelation::Class, budget)?;
        for row in rows.iter() {
            let [Value::Int(found), Value::Str(name), Value::Int(namespace), ..] = row.as_slice()
            else {
                continue;
            };
            if *found != oid {
                continue;
            }
            let schema = SCHEMAS
                .iter()
                .find(|(oid, _)| oid == namespace)
                .map_or("pg_catalog", |(_, name)| *name);
            reserve_row(budget, 1, name.len().saturating_mul(4))?;
            let name = quote_identifier(name);
            let visible = self
                .regclass(&name, connection, budget)
                .is_ok_and(|found| found == oid);
            return Ok(if visible {
                name
            } else {
                format!("{schema}.{name}")
            });
        }
        Ok(oid.to_string())
    }

    pub(super) fn relation_visible(
        &self,
        oid: i64,
        connection: Option<&ConnectionInfo>,
        budget: &mut Materialization,
    ) -> Result<Value, QueryError> {
        let rows = self.rows(CatalogRelation::Class, budget)?;
        for row in rows.iter() {
            if let [Value::Int(known), Value::Str(name), ..] = row.as_slice() {
                if *known == oid {
                    let name = quote_identifier(name);
                    return match self.regclass(&name, connection, budget) {
                        Ok(visible) => Ok(Value::Bool(visible == oid)),
                        Err(error) if error.code == "42P01" => Ok(Value::Bool(false)),
                        Err(error) => Err(error),
                    };
                }
            }
        }
        Ok(Value::Null)
    }
}

/// On this listener every connected session can use its declared schemas.
/// Resolve the schema identity first, including the missing-OID result.
pub(super) fn schema_usage(schema: &Value) -> Result<Value, QueryError> {
    match schema {
        Value::Int(oid) => Ok(SCHEMAS
            .iter()
            .find(|(known, _)| known == oid)
            .map_or(Value::Null, |_| Value::Bool(true))),
        Value::Str(name) if SCHEMAS.iter().any(|(_, known)| name == known) => Ok(Value::Bool(true)),
        Value::Str(name) => Err(QueryError::new(
            "3F000",
            format!("schema {name:?} does not exist"),
        )),
        _ => Err(QueryError::new(
            "42883",
            "has_schema_privilege requires a schema name or OID",
        )),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum CatalogRelation {
    Database = 1262,
    Namespace = 2615,
    Class = 1259,
    Inherits = 2611,
    Description = 2609,
    Columns = 14021,
    TableConstraints = 14022,
    KeyColumnUsage = 14023,
    Attribute = 1249,
    Type = 1247,
    Attrdef = 2604,
    Index = 2610,
    Constraint = 2606,
    Depend = 2608,
    Sequence = 2224,
    Enum = 3501,
}

impl CatalogRelation {
    pub(super) fn lookup(schema: &str, name: &str) -> Option<Self> {
        RELATIONS
            .into_iter()
            .find(|relation| relation.schema() == schema && relation.name() == name)
    }

    pub(super) fn from_binding(relation: &Relation) -> Option<Self> {
        let oid = relation.columns.first()?.origin?.relation_oid;
        RELATIONS
            .into_iter()
            .find(|relation| *relation as u32 == oid)
    }

    fn name(self) -> &'static str {
        const NAMES: &[(CatalogRelation, &str)] = &[
            (CatalogRelation::Database, "pg_database"),
            (CatalogRelation::Namespace, "pg_namespace"),
            (CatalogRelation::Class, "pg_class"),
            (CatalogRelation::Inherits, "pg_inherits"),
            (CatalogRelation::Description, "pg_description"),
            (CatalogRelation::Columns, "columns"),
            (CatalogRelation::TableConstraints, "table_constraints"),
            (CatalogRelation::KeyColumnUsage, "key_column_usage"),
            (CatalogRelation::Attribute, "pg_attribute"),
            (CatalogRelation::Type, "pg_type"),
            (CatalogRelation::Attrdef, "pg_attrdef"),
            (CatalogRelation::Index, "pg_index"),
            (CatalogRelation::Constraint, "pg_constraint"),
            (CatalogRelation::Depend, "pg_depend"),
            (CatalogRelation::Sequence, "pg_sequence"),
            (CatalogRelation::Enum, "pg_enum"),
        ];
        NAMES
            .iter()
            .find_map(|(candidate, name)| (*candidate == self).then_some(*name))
            .unwrap_or("unknown")
    }

    fn schema(self) -> &'static str {
        match self {
            Self::Columns | Self::TableConstraints | Self::KeyColumnUsage => "information_schema",
            _ => "pg_catalog",
        }
    }

    pub(super) fn binding(self, database: &str) -> Relation {
        let columns: &[(&str, Type, i16)] = catalog_columns(self);
        Relation {
            scope_depth: 0,
            name: vec![
                database.to_owned(),
                self.schema().to_owned(),
                self.name().to_owned(),
            ],
            columns: columns
                .iter()
                .map(|&(name, data_type, attribute_number)| {
                    let nullable = self == Self::Columns
                        && matches!(
                            name,
                            "column_default"
                                | "character_maximum_length"
                                | "numeric_precision"
                                | "numeric_scale"
                        );
                    let mut column = ResultColumn::expression(name, data_type, nullable);
                    column.origin = Some(ColumnOrigin {
                        relation_oid: self as u32,
                        attribute_number,
                    });
                    column
                })
                .collect(),
        }
    }

    fn read_rows(
        self,
        snapshot: &CatalogSnapshot<'_>,
        budget: &mut Materialization,
    ) -> Result<Vec<Vec<Value>>, QueryError> {
        let reader = catalog_rows_reader(self);
        reader(snapshot, budget)
    }
}

const DATABASE_COLUMNS: &[(&str, Type, i16)] = &[
    ("oid", Type::Oid, 1),
    ("datname", Type::Name, 2),
    ("datallowconn", Type::Bool, 8),
];
const NAMESPACE_COLUMNS: &[(&str, Type, i16)] =
    &[("oid", Type::Oid, 1), ("nspname", Type::Name, 2)];
const CLASS_COLUMNS: &[(&str, Type, i16)] = &[
    ("oid", Type::Oid, 1),
    ("relname", Type::Name, 2),
    ("relnamespace", Type::Oid, 3),
    ("relhasindex", Type::Bool, 14),
    ("relkind", Type::Char, 17),
];
const INHERITS_COLUMNS: &[(&str, Type, i16)] = &[
    ("inhrelid", Type::Oid, 1),
    ("inhparent", Type::Oid, 2),
    ("inhseqno", Type::Int4, 3),
    ("inhdetachpending", Type::Bool, 4),
];
const DESCRIPTION_COLUMNS: &[(&str, Type, i16)] = &[
    ("objoid", Type::Oid, 1),
    ("classoid", Type::Oid, 2),
    ("objsubid", Type::Int4, 3),
    ("description", Type::Text, 4),
];

type CatalogColumnList = &'static [(&'static str, Type, i16)];

fn catalog_columns(relation: CatalogRelation) -> &'static [(&'static str, Type, i16)] {
    let table: &[(CatalogRelation, CatalogColumnList)] = &[
        (CatalogRelation::Database, DATABASE_COLUMNS),
        (CatalogRelation::Namespace, NAMESPACE_COLUMNS),
        (CatalogRelation::Class, CLASS_COLUMNS),
        (CatalogRelation::Inherits, INHERITS_COLUMNS),
        (CatalogRelation::Description, DESCRIPTION_COLUMNS),
        (CatalogRelation::Columns, information_schema::COLUMNS),
        (
            CatalogRelation::TableConstraints,
            information_schema::TABLE_CONSTRAINTS,
        ),
        (
            CatalogRelation::KeyColumnUsage,
            information_schema::KEY_COLUMN_USAGE,
        ),
        (CatalogRelation::Attribute, pg_catalog::ATTRIBUTE),
        (CatalogRelation::Type, pg_catalog::TYPE),
        (CatalogRelation::Attrdef, pg_catalog::ATTRDEF),
        (CatalogRelation::Index, pg_catalog::INDEX),
        (CatalogRelation::Constraint, pg_catalog::CONSTRAINT),
        (CatalogRelation::Depend, pg_catalog::DEPEND),
        (CatalogRelation::Sequence, pg_catalog::SEQUENCE),
        (CatalogRelation::Enum, pg_catalog::ENUM),
    ];
    table
        .iter()
        .find_map(|(candidate, columns)| (*candidate == relation).then_some(*columns))
        .unwrap_or(&[])
}

type CatalogRowsReader =
    fn(&CatalogSnapshot<'_>, &mut Materialization) -> Result<Vec<Vec<Value>>, QueryError>;

fn catalog_rows_reader(relation: CatalogRelation) -> CatalogRowsReader {
    const TABLE: &[(CatalogRelation, CatalogRowsReader)] = &[
        (CatalogRelation::Database, database_rows),
        (CatalogRelation::Namespace, namespace_rows),
        (CatalogRelation::Class, class_rows),
        (CatalogRelation::Inherits, empty_rows),
        (CatalogRelation::Description, description_rows),
        (CatalogRelation::Columns, columns_rows),
        (CatalogRelation::Attribute, attribute_rows_reader),
        (CatalogRelation::Type, type_rows_reader),
        (CatalogRelation::Attrdef, pg_catalog::default_rows),
        (CatalogRelation::Index, pg_catalog::index_rows),
        (CatalogRelation::Constraint, pg_catalog::constraint_rows),
        (CatalogRelation::Depend, pg_catalog::dependency_rows),
        (CatalogRelation::Sequence, empty_rows),
        (CatalogRelation::Enum, empty_rows),
        (CatalogRelation::TableConstraints, table_constraints_rows),
        (CatalogRelation::KeyColumnUsage, key_column_usage_rows),
    ];
    TABLE
        .iter()
        .find_map(|(candidate, reader)| (*candidate == relation).then_some(*reader))
        .unwrap_or(empty_rows)
}

fn empty_rows(
    _snapshot: &CatalogSnapshot<'_>,
    _budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    Ok(Vec::new())
}

fn database_rows(
    snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    let databases = layout::read_databases(snapshot.store.as_ref())?;
    let mut identities = Vec::new();
    for (id, name) in &databases {
        reserve_row(budget, 3, name.len())?;
        identities.push(PgObject::Database(*id));
    }
    let oids = snapshot.catalog.postgres_oids(&identities)?;
    Ok(oids
        .into_iter()
        .zip(databases)
        .map(|(oid, (_, name))| {
            vec![
                Value::Int(i64::from(oid)),
                Value::Str(name),
                Value::Bool(true),
            ]
        })
        .collect())
}

fn namespace_rows(
    _snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    SCHEMAS
        .iter()
        .map(|&(oid, schema)| {
            reserve_row(budget, 2, schema.len())?;
            Ok(vec![Value::Int(oid), Value::Str(schema.to_owned())])
        })
        .collect()
}

fn columns_rows(
    snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    information_schema::column_rows(snapshot.tables()?, budget)
}

fn attribute_rows_reader(
    snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    pg_catalog::attribute_rows(snapshot, &RELATIONS, budget)
}

fn type_rows_reader(
    _snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    pg_catalog::type_rows(budget)
}

fn table_constraints_rows(
    snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    information_schema::constraint_rows(snapshot.tables()?, false, budget)
}

fn key_column_usage_rows(
    snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    information_schema::constraint_rows(snapshot.tables()?, true, budget)
}

fn class_rows(
    snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    let mut identities = Vec::new();
    let mut relations = Vec::new();
    for table in snapshot.tables()? {
        let indexes = snapshot.indexes(table)?;
        reserve_row(budget, 5, table.table_name.len())?;
        identities.push(PgObject::Table(table.db_id, table.table_id));
        relations.push((table.table_name.clone(), b'r', !indexes.is_empty()));
        for index in indexes.iter() {
            let Some(index_id) = index.index_id else {
                return Err(QueryError::new("XX000", "index has no catalog identity"));
            };
            let name = index.base.index_name.clone();
            reserve_row(budget, 5, name.len())?;
            identities.push(PgObject::Index(table.db_id, table.table_id, index_id));
            relations.push((name, b'i', false));
        }
    }

    let oids = snapshot.catalog.postgres_oids(&identities)?;
    let mut rows = Vec::new();
    for (oid, (name, kind, has_index)) in oids.into_iter().zip(relations) {
        rows.push(class_row(
            i64::from(oid),
            name,
            PUBLIC_SCHEMA,
            kind,
            has_index,
        ));
    }
    for relation in RELATIONS {
        reserve_row(budget, 5, relation.name().len())?;
        let (schema, kind) = if relation.schema() == "information_schema" {
            (INFORMATION_SCHEMA, b'v')
        } else {
            (CATALOG_SCHEMA, b'r')
        };
        rows.push(class_row(
            relation as i64,
            relation.name().to_owned(),
            schema,
            kind,
            false,
        ));
    }
    Ok(rows)
}

pub(super) fn attribute_number(column_id: i64) -> Result<i64, QueryError> {
    column_id
        .checked_add(1)
        .filter(|number| (1..=i64::from(i16::MAX)).contains(number))
        .ok_or_else(|| {
            QueryError::new(
                "54000",
                "column ID exceeds PostgreSQL attribute number range",
            )
        })
}

fn description_rows(
    snapshot: &CatalogSnapshot<'_>,
    budget: &mut Materialization,
) -> Result<Vec<Vec<Value>>, QueryError> {
    let mut identities = Vec::new();
    let mut comments = Vec::new();
    for table in snapshot.tables()? {
        for column in &table.columns {
            let Some(comment) = &column.column_comment else {
                continue;
            };
            reserve_row(budget, 4, comment.len())?;
            identities.push(PgObject::Table(table.db_id, table.table_id));
            comments.push((attribute_number(column.column_id)?, comment.clone()));
        }
    }
    let oids = snapshot.catalog.postgres_oids(&identities)?;
    Ok(oids
        .into_iter()
        .zip(comments)
        .map(|(oid, (attribute, comment))| {
            vec![
                Value::Int(i64::from(oid)),
                Value::Int(CatalogRelation::Class as i64),
                Value::Int(attribute),
                Value::Str(comment),
            ]
        })
        .collect())
}

fn class_row(oid: i64, name: String, schema: i64, kind: u8, has_index: bool) -> Vec<Value> {
    vec![
        Value::Int(oid),
        Value::Str(name),
        Value::Int(schema),
        Value::Bool(has_index),
        Value::Int(i64::from(kind)),
    ]
}

pub(super) fn reserve_row(
    budget: &mut Materialization,
    columns: usize,
    text_bytes: usize,
) -> Result<(), QueryError> {
    // Include amortized Vec growth and the columnar output copy.
    let bytes = (size_of::<Vec<Value>>() + columns.saturating_mul(size_of::<Value>()))
        .saturating_mul(4)
        .saturating_add(text_bytes.saturating_mul(2));
    budget.charge(bytes).ok_or_else(|| limit_error().into())
}
