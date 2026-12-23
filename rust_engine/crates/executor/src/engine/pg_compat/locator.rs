// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};

use catalog::{PgObject, TableMeta};
use common::{Error, Result};
use expression::Value;
use parser::postgres::{ast, identifier};
use parser::{BoolOp, Predicate};
use storage::format::{BlockId, BlockVersionFile, DEFAULT_BLOCK_CAPACITY};

use super::materialization::{self, Materialization, EXECUTION_BYTES};
use super::{lower::lower_predicate, scalar::Scalars};
use super::{ColumnOrigin, QueryError, ResultColumn, TupleId, Type};
use crate::blocks::{append_ts_of, AppendView, PatchHandle};
use crate::Engine;

#[derive(Clone, Copy)]
enum SystemColumn {
    TableOid,
    Tid,
    Xmin,
}

impl SystemColumn {
    const ALL: [Self; 3] = [Self::TableOid, Self::Tid, Self::Xmin];

    fn properties(self) -> (&'static str, Type, i16) {
        match self {
            Self::TableOid => ("tableoid", Type::Oid, -6),
            Self::Tid => ("ctid", Type::Tid, -1),
            Self::Xmin => ("xmin", Type::Xid, -2),
        }
    }

    fn from_column(column: &ResultColumn) -> Option<Self> {
        let attribute = column.origin?.attribute_number;
        Self::ALL
            .into_iter()
            .find(|kind| kind.properties().2 == attribute)
    }
}

pub(super) fn references_system_columns(statement: &ast::Statement) -> bool {
    use ast::Visit;
    struct SystemReference;
    impl ast::Visitor for SystemReference {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            let ident = match expr {
                ast::Expr::Identifier(ident) => Some(ident),
                ast::Expr::CompoundIdentifier(parts) => parts.last(),
                _ => None,
            };
            if ident.is_some_and(|ident| {
                matches!(identifier(ident).as_str(), "tableoid" | "ctid" | "xmin")
            }) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }
    statement.visit(&mut SystemReference).is_break()
}

pub(super) fn add_system_columns(columns: &mut Vec<ResultColumn>, relation_oid: u32) {
    for kind in SystemColumn::ALL {
        let (name, data_type, attribute_number) = kind.properties();
        // A native column with a reserved PG name remains an ordinary column.
        if columns.iter().any(|column| column.name == name) {
            continue;
        }
        let mut column =
            ResultColumn::expression(name, data_type, !matches!(kind, SystemColumn::TableOid));
        column.origin = Some(ColumnOrigin {
            relation_oid,
            attribute_number,
        });
        columns.push(column);
    }
}

const BLOCKS_PER_SEGMENT: usize = Engine::SEGMENT_ROW_CAPACITY / DEFAULT_BLOCK_CAPACITY;

fn tuple_id(sequence: usize) -> Option<TupleId> {
    let (segment, block) = crate::blocks::block_of(sequence);
    let block = u32::try_from(segment as usize * BLOCKS_PER_SEGMENT + usize::from(block)).ok()?;
    if block == u32::MAX {
        return None;
    }
    let offset = (sequence & 0xffff_ffff) % DEFAULT_BLOCK_CAPACITY + 1;
    Some(TupleId {
        block,
        offset: offset as u16,
    })
}

fn sequence(tid: TupleId) -> Option<usize> {
    if tid.offset == 0 || usize::from(tid.offset) > DEFAULT_BLOCK_CAPACITY || tid.block == u32::MAX
    {
        return None;
    }
    let block = tid.block as usize;
    let segment = block / BLOCKS_PER_SEGMENT;
    let slot = (block % BLOCKS_PER_SEGMENT) * DEFAULT_BLOCK_CAPACITY + usize::from(tid.offset) - 1;
    Some((segment << 32) | slot)
}

pub(super) fn relation_oid(engine: &Engine, table: &str, meta: &TableMeta) -> Result<u32> {
    let identity = PgObject::Table(engine.database_id_of(table), meta.id);
    Ok(engine.storage.catalog.postgres_oids(&[identity])?[0])
}

struct RowVersions<'a> {
    engine: &'a Engine,
    table: &'a str,
    database_id: u64,
    table_id: u64,
    read_ts: u64,
    block: Option<(BlockId, Option<BlockVersionFile>)>,
    append: Option<AppendView>,
    patch: Option<PatchHandle>,
}

impl<'a> RowVersions<'a> {
    fn new(engine: &'a Engine, table: &'a str, table_id: u64, read_ts: u64) -> Self {
        Self {
            engine,
            table,
            table_id,
            read_ts,
            database_id: engine.database_id_of(table),
            block: None,
            append: None,
            patch: None,
        }
    }

    fn xmin(&mut self, sequence: usize) -> Option<u32> {
        let (segment_id, block_id) = crate::blocks::block_of(sequence);
        let id = BlockId {
            db_id: self.database_id,
            table_id: self.table_id,
            segment_id,
            block_id,
        };
        if self.block.as_ref().is_none_or(|(active, _)| *active != id) {
            self.block = Some((id, self.engine.read_block_version(id)));
        }
        let slot = (sequence & 0xffff_ffff) % DEFAULT_BLOCK_CAPACITY;
        let persisted = self
            .block
            .as_ref()
            .and_then(|(_, version)| version.as_ref())
            .and_then(|version| create_ts(version, slot));
        let created = persisted.or_else(|| {
            let view = match self.append.as_ref() {
                Some(view) => view,
                None => self
                    .append
                    .insert(self.engine.append_view(self.table, self.read_ts)?),
            };
            append_ts_of(sequence as u64, &view.bases, &view.totals, &view.stamps)
        })?;
        // An in-place patch leaves the block's creation stamp unchanged; fold
        // its newest visible journal ts and the persisted per-row revision
        // into xmin so a PostgreSQL locator issued before that patch no longer
        // matches the row even after the journal cell is folded away.
        if self.patch.is_none() {
            self.patch = Some(self.engine.patch_handle(self.table));
        }
        let read_ts = self.read_ts;
        let patch_ts = self
            .patch
            .as_ref()
            .and_then(|handle| {
                let journal = handle.read().ok()?;
                journal
                    .row_cells(sequence as u64)?
                    .iter()
                    .filter(|cell| cell.ts <= read_ts)
                    .map(|cell| cell.ts)
                    .max()
            })
            .unwrap_or(0);
        let revision = self
            .engine
            .patch_row_revision(self.table, sequence as u64)
            .filter(|ts| *ts <= self.read_ts)
            .unwrap_or(0);
        let timestamp = created.max(patch_ts).max(revision);
        // Old layouts can lack a creation stamp. Refuse to fabricate one or
        // wrap the full commit timestamp onto an earlier PostgreSQL xid.
        (timestamp != 0 && timestamp <= self.read_ts)
            .then(|| u32::try_from(timestamp).ok())
            .flatten()
    }
}

fn create_ts(version: &BlockVersionFile, slot: usize) -> Option<u64> {
    let mut left = 0;
    let mut right = version.created.len();
    while left < right {
        let middle = left + (right - left) / 2;
        if version.created.get(middle)?.cumulative_row_count <= slot as i64 {
            left = middle + 1;
        } else {
            right = middle;
        }
    }
    version.created.get(left).map(|record| record.create_ts)
}

/// Adds system columns to rows already read by the native MVCC scan.
pub(super) fn append_system_values(
    engine: &Engine,
    table: &str,
    read_ts: u64,
    columns: &[ResultColumn],
    rows: Vec<(usize, Vec<Value>)>,
) -> Result<Vec<Vec<Value>>> {
    let mut system = columns
        .iter()
        .filter_map(|column| {
            SystemColumn::from_column(column).zip(column.origin.map(|origin| origin.relation_oid))
        })
        .peekable();
    let Some((_, expected_oid)) = system.peek().copied() else {
        return Ok(rows.into_iter().map(|(_, row)| row).collect());
    };
    let meta = engine.table_meta(table)?;
    if relation_oid(engine, table, &meta)? != expected_oid {
        return Err(Error::TxnConflictNoRetry(
            "relation changed during PostgreSQL scan".into(),
        ));
    }
    let system: Vec<_> = system.collect();
    let mut versions = RowVersions::new(engine, table, meta.id, read_ts);
    let width = columns.len() - system.len();
    rows.into_iter()
        .map(|(sequence, mut row)| {
            super::cancellation::check()?;
            if row.len() != width {
                return Err(Error::TxnConflictNoRetry(
                    "row width changed during PostgreSQL scan".into(),
                ));
            }
            materialization::reserve(
                row.len()
                    .saturating_add(system.len())
                    .saturating_mul(size_of::<Value>()),
            )?;
            for (column, oid) in &system {
                row.push(match column {
                    SystemColumn::TableOid => Value::Int(i64::from(*oid)),
                    SystemColumn::Tid => {
                        tuple_id(sequence).map_or(Value::Null, |tid| Value::Int(tid.packed()))
                    }
                    SystemColumn::Xmin => versions
                        .xmin(sequence)
                        .map_or(Value::Null, |xmin| Value::Int(i64::from(xmin))),
                });
            }
            Ok(row)
        })
        .collect()
}

/// Locator values supplied by a validated PostgreSQL equality predicate.
#[derive(Clone, Copy)]
pub(crate) struct RowLocator {
    pub(super) table_oid: u32,
    pub(super) tid: TupleId,
    pub(super) xmin: u32,
}

tokio::task_local! {
    static WRITE_LOCATOR: RowLocator;
}

pub(super) async fn scope<F: std::future::Future>(locator: RowLocator, request: F) -> F::Output {
    WRITE_LOCATOR.scope(locator, request).await
}

pub(crate) fn write_locator() -> Option<RowLocator> {
    WRITE_LOCATOR.try_with(|locator| *locator).ok()
}

impl Engine {
    pub(crate) async fn rows_for_pg_locator(
        &self,
        table: &str,
        locator: RowLocator,
        read_ts: u64,
    ) -> Result<Vec<(usize, Vec<Value>)>> {
        let Some(sequence) = sequence(locator.tid) else {
            return Ok(Vec::new());
        };
        let engine = self
            .engine_handle()
            .ok_or_else(|| Error::Invalid("PostgreSQL locator requires a shared engine".into()))?;
        let table = table.to_owned();
        let memory = materialization::current()
            .unwrap_or_else(|| Arc::new(Mutex::new(Materialization::new(EXECUTION_BYTES))));
        let rows = materialization::scope(Arc::clone(&memory), async {
            crate::engine::state::with_pool_read_ts_async(read_ts, async {
                crate::scheduler()
                    .spawn_blocking(move || {
                        let meta = engine.table_meta(&table)?;
                        if relation_oid(&engine, &table, &meta)? != locator.table_oid {
                            return Ok(Vec::new());
                        }
                        let mut versions = RowVersions::new(&engine, &table, meta.id, read_ts);
                        if versions.xmin(sequence) != Some(locator.xmin) {
                            return Ok(Vec::new());
                        }
                        // The cursor filters out deleted rows and retired segments
                        // at the same read timestamp used for the version check.
                        let rows = engine.fetch_some_rows_with_ids(&table, &[sequence as u64])?;
                        if engine.table_meta(&table)?.id != meta.id {
                            return Err(Error::TxnConflictNoRetry(
                                "relation changed during locator lookup".into(),
                            ));
                        }
                        Ok(rows)
                    })
                    .await
            })
            .await
        })
        .await?;
        memory.lock().unwrap().check()?;
        Ok(rows)
    }
}

pub(super) fn split_filter(
    selection: Option<&ast::Expr>,
    scalars: &Scalars<'_>,
) -> std::result::Result<(Option<Predicate>, Option<RowLocator>), QueryError> {
    let Some(selection) = selection else {
        return Ok((None, None));
    };
    if !scalars
        .relations
        .iter()
        .any(|relation| relation.columns.iter().any(ResultColumn::is_system_column))
    {
        return Ok((Some(lower_predicate(selection, scalars)?), None));
    }
    let mut fields = [None; 3];
    let predicate = split_locator(selection, scalars, &mut fields)?;
    let locator = match fields {
        [None, None, None] => None,
        [Some(oid), Some(tid), Some(xmin)] => Some(RowLocator {
            table_oid: u32::try_from(oid).map_err(|_| unsupported_locator("locator tableoid"))?,
            tid: TupleId::from_packed(tid).ok_or_else(|| unsupported_locator("locator ctid"))?,
            xmin: u32::try_from(xmin).map_err(|_| unsupported_locator("locator xmin"))?,
        }),
        _ => {
            return Err(unsupported_locator(
                "row locator requires tableoid, ctid and xmin",
            ))
        }
    };
    Ok((predicate, locator))
}

fn split_locator(
    expression: &ast::Expr,
    scalars: &Scalars<'_>,
    fields: &mut [Option<i64>; 3],
) -> std::result::Result<Option<Predicate>, QueryError> {
    use ast::{BinaryOperator, Expr};
    match expression {
        Expr::Nested(inner) => return split_locator(inner, scalars, fields),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let left = split_locator(left, scalars, fields)?;
            let right = split_locator(right, scalars, fields)?;
            return Ok(match (left, right) {
                (Some(left), Some(right)) => Some(Predicate::Bool(
                    Box::new(left),
                    BoolOp::And,
                    Box::new(right),
                )),
                (left, right) => left.or(right),
            });
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            for (column, constant) in [(left, right), (right, left)] {
                if !matches!(
                    column.as_ref(),
                    Expr::Identifier(_) | Expr::CompoundIdentifier(_)
                ) {
                    continue;
                }
                let column = scalars.describe(column)?;
                let Some(kind) = SystemColumn::from_column(&column) else {
                    continue;
                };
                let value = scalars.constant(constant)?.ok_or_else(|| {
                    unsupported_locator("row locator must use a constant or parameter")
                })?;
                let Value::Int(value) =
                    scalars.cast_value(value, scalars.describe(constant)?.data_type, &column)?
                else {
                    return Err(unsupported_locator("row locator requires a non-NULL value"));
                };
                if fields[kind as usize].replace(value).is_some() {
                    return Err(unsupported_locator("repeated row locator field"));
                }
                return Ok(None);
            }
        }
        _ => {}
    }
    Ok(Some(lower_predicate(expression, scalars)?))
}

fn unsupported_locator(details: &str) -> QueryError {
    QueryError::new("0A000", format!("unsupported PostgreSQL {details}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_located_update_bypasses_in_place_patch_and_stales_the_locator() {
        let dir = tempfile::tempdir().unwrap();
        let e = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        e.install_engine_handle();
        e.execute("CREATE TABLE t (id INT, a INT);").await.unwrap();
        e.execute("SET CONFIG patch_update on").await.unwrap();
        e.execute("INSERT INTO t VALUES (1,10),(2,20);")
            .await
            .unwrap();
        e.flush().await.unwrap();
        let meta = e.table_meta("t").unwrap();
        let table_oid = relation_oid(&e, "t", &meta).unwrap();
        let read_ts = e.current_ts() + 1;
        let locator = RowLocator {
            table_oid,
            tid: tuple_id(0).unwrap(),
            xmin: RowVersions::new(&e, "t", meta.id, read_ts).xmin(0).unwrap(),
        };
        let values = || async {
            let mut out: Vec<String> = e
                .fetch_rows("t")
                .await
                .unwrap()
                .into_iter()
                .map(|row| format!("{}|{}", row[0].to_slt_string(), row[1].to_slt_string()))
                .collect();
            out.sort();
            out
        };

        scope(locator, async {
            e.execute("UPDATE t SET a = 99 WHERE id = 1;")
                .await
                .unwrap();
        })
        .await;
        assert_eq!(e.patch_cell_count("t"), 0, "located UPDATE must not patch");
        assert_eq!(values().await, vec!["1|99", "2|20"]);

        // The old locator pointed at the old sequence; delete+append changed
        // it, so repeating the write with the stale locator matches no rows.
        scope(locator, async {
            e.execute("UPDATE t SET a = 111 WHERE id = 1;")
                .await
                .unwrap();
        })
        .await;
        assert_eq!(values().await, vec!["1|99", "2|20"]);

        // An ordinary sparse UPDATE must also stale a locator issued before
        // its patch, even though the row id and block version stay put.
        // The located UPDATE used delete+append; flush so its new row is a
        // patchable block row before issuing a fresh locator.
        e.flush().await.unwrap();
        let seq = e
            .fetch_rows_with_ids("t")
            .await
            .unwrap()
            .into_iter()
            .find(|(_, row)| row[0] == Value::Int(1))
            .map(|(seq, _)| seq)
            .unwrap();
        let tid = tuple_id(seq).unwrap();
        let fresh_ts = e.current_ts() + 1;
        let pre_patch_xmin = RowVersions::new(&e, "t", meta.id, fresh_ts)
            .xmin(seq)
            .unwrap();
        let pre_patch_locator = RowLocator {
            table_oid,
            tid,
            xmin: pre_patch_xmin,
        };
        e.execute("UPDATE t SET a = 100 WHERE id = 1;")
            .await
            .unwrap();
        assert_eq!(e.patch_cell_count("t"), 1);
        scope(pre_patch_locator, async {
            e.execute("UPDATE t SET a = 111 WHERE id = 1;")
                .await
                .unwrap();
        })
        .await;
        assert_eq!(values().await, vec!["1|100", "2|20"]);

        // A locator issued after the patch is valid while its row id and
        // revision stay put, but a pre-patch locator must remain stale after
        // the journal cell is folded into the block file and the engine is
        // reopened (the revision is persisted with the table).
        let post_patch_locator = RowLocator {
            table_oid,
            tid,
            xmin: RowVersions::new(&e, "t", meta.id, e.current_ts() + 1)
                .xmin(seq)
                .unwrap(),
        };
        assert_ne!(post_patch_locator.xmin, pre_patch_locator.xmin);
        e.flush().await.unwrap();
        assert_eq!(e.patch_cell_count("t"), 0);
        drop(e);

        let e = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        e.install_engine_handle();
        let values = || async {
            let mut out: Vec<String> = e
                .fetch_rows("t")
                .await
                .unwrap()
                .into_iter()
                .map(|row| format!("{}|{}", row[0].to_slt_string(), row[1].to_slt_string()))
                .collect();
            out.sort();
            out
        };
        scope(pre_patch_locator, async {
            e.execute("UPDATE t SET a = 222 WHERE id = 1;")
                .await
                .unwrap();
        })
        .await;
        assert_eq!(
            values().await,
            vec!["1|100", "2|20"],
            "a pre-patch locator must stay stale after folding and reopen"
        );
        scope(post_patch_locator, async {
            e.execute("UPDATE t SET a = 105 WHERE id = 1;")
                .await
                .unwrap();
        })
        .await;
        assert_eq!(values().await, vec!["1|105", "2|20"]);
    }
}
