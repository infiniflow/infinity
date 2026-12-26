// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashMap, sync::Arc};

use executor::pg_compat::{decode_parameters, is_autocommit_write, Format, PreparedStatement};
use executor::{Batch, QueryResult, Value};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use super::budget::Charge;
use super::codec::{typed, Bind, FrontendMessage, Target};
use super::command_complete_frame;
use super::session::{Execution, QueryError, Session};
use super::types::{data_row_frame, row_description_frame};

const MAX_STATEMENTS: usize = 128;
const MAX_PORTALS: usize = 128;
const MAX_PREPARED_BYTES: usize = 1024 * 1024;
const MAX_BIND_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Extended {
    statements: HashMap<String, Arc<PreparedStatement>>,
    portals: HashMap<String, Portal>,
    executed: bool,
    pending_write: Option<PendingWrite>,
}

struct PendingWrite {
    statement: Arc<PreparedStatement>,
    parameters: Vec<Value>,
}

struct Portal {
    statement: Arc<PreparedStatement>,
    formats: Vec<Format>,
    state: PortalState,
}

enum PortalState {
    Bound(Vec<Value>),
    Suspended {
        batch: Batch,
        next: usize,
        resident: Charge,
    },
    Done(Option<&'static str>),
}

pub(super) enum DispatchError {
    Query(QueryError),
    Io(std::io::Error),
}

impl From<QueryError> for DispatchError {
    fn from(error: QueryError) -> Self {
        Self::Query(error)
    }
}

impl From<std::io::Error> for DispatchError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl Extended {
    pub fn finish_cycle(&mut self) {
        // Outside an explicit transaction, Sync closes all portals and keeps
        // prepared statements available for the next cycle.
        let _ = self.pending_write.take();
        self.executed = false;
        self.portals.clear();
    }

    pub fn has_pending_write(&self) -> bool {
        self.pending_write.is_some()
    }

    pub async fn commit_pending(
        &mut self,
        session: &Session,
    ) -> Option<Result<QueryResult, QueryError>> {
        let pending = self.pending_write.take()?;
        Some(
            session
                .execute_write(&pending.statement, &pending.parameters)
                .await,
        )
    }

    pub fn start_simple_query(&mut self) {
        self.finish_cycle();
        self.statements.remove("");
    }

    pub async fn dispatch(
        &mut self,
        message: FrontendMessage<'_>,
        session: &Session,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), DispatchError> {
        let response = match message {
            FrontendMessage::Parse { name, sql, oids } => {
                self.parse(session, name, sql, &oids).await?;
                typed(b'1', b"")
            }
            FrontendMessage::Bind(bind) => {
                self.bind(bind)?;
                typed(b'2', b"")
            }
            FrontendMessage::Describe(target, name) => {
                return self.describe(target, name, writer).await
            }
            FrontendMessage::Close(target, name) => {
                self.close(target, name);
                typed(b'3', b"")
            }
            FrontendMessage::Execute { portal, max_rows } => {
                let staged = self.stage_write(session, portal, max_rows)?;
                self.executed = true;
                if staged {
                    return Ok(());
                }
                return self.execute(session, portal, max_rows, writer).await;
            }
            _ => unreachable!("only extended messages reach the extended protocol"),
        };
        writer.write_all(&response).await?;
        Ok(())
    }

    fn stage_write(
        &mut self,
        session: &Session,
        name: &str,
        max_rows: usize,
    ) -> Result<bool, QueryError> {
        let Some(portal) = self.portals.get_mut(name) else {
            return Ok(false);
        };
        if !session.allows_writes()
            || !portal
                .statement
                .statement
                .as_deref()
                .is_some_and(is_autocommit_write)
        {
            return Ok(false);
        }
        if self.executed || max_rows != 0 {
            return Err(QueryError::new(
                "0A000",
                "PostgreSQL writes require a single unlimited Execute followed by Sync",
            ));
        }
        let PortalState::Bound(parameters) =
            std::mem::replace(&mut portal.state, PortalState::Done(None))
        else {
            return Err(QueryError::new(
                "0A000",
                "PostgreSQL write portal has already executed",
            ));
        };
        self.pending_write = Some(PendingWrite {
            statement: Arc::clone(&portal.statement),
            parameters,
        });
        Ok(true)
    }

    async fn parse(
        &mut self,
        session: &Session,
        name: &str,
        sql: &str,
        oids: &[u32],
    ) -> Result<(), QueryError> {
        if name.is_empty() {
            self.statements.remove("");
        } else if self.statements.contains_key(name) {
            return Err(QueryError::new(
                "42P05",
                format!("prepared statement {name:?} already exists"),
            ));
        }
        let bytes = self
            .statements
            .iter()
            .map(|(name, stmt)| name.len() + stmt.sql.len())
            .sum::<usize>();
        if self.statements.len() >= MAX_STATEMENTS
            || bytes + name.len() + sql.len() > MAX_PREPARED_BYTES
        {
            return Err(QueryError::new(
                "54000",
                "prepared statement limit exceeded",
            ));
        }
        let statement = session.prepare(sql.to_owned(), oids).await?;
        if statement
            .columns
            .as_ref()
            .is_some_and(|columns| columns.len() > i16::MAX as usize)
        {
            return Err(QueryError::new(
                "54000",
                "too many PostgreSQL result columns",
            ));
        }
        self.statements.insert(name.to_owned(), Arc::new(statement));
        Ok(())
    }

    fn bind(&mut self, bind: Bind<'_>) -> Result<(), QueryError> {
        let statement = self
            .statements
            .get(bind.statement)
            .cloned()
            .ok_or_else(|| missing_statement(bind.statement))?;
        if bind.portal.is_empty() {
            self.portals.remove("");
        } else if self.portals.contains_key(bind.portal) {
            return Err(QueryError::new(
                "42P03",
                format!("portal {:?} already exists", bind.portal),
            ));
        }
        let bytes = self
            .portals
            .iter()
            .map(|(name, portal)| name.len() + portal.binding_bytes())
            .sum::<usize>();
        let incoming = bind
            .parameters
            .iter()
            .flatten()
            .map(|bytes| bytes.len())
            .sum::<usize>()
            + bind.parameters.len() * size_of::<Value>()
            + bind.result_formats.len() * size_of::<Format>();
        if self.portals.len() >= MAX_PORTALS
            || bytes + bind.portal.len() + statement.sql.len() + incoming > MAX_BIND_BYTES
        {
            return Err(QueryError::new("54000", "portal binding limit exceeded"));
        }
        let column_count = statement.columns.as_ref().map_or(0, Vec::len);
        if bind.result_formats.len() > 1 && bind.result_formats.len() != column_count {
            return Err(QueryError::new(
                "08P01",
                "Bind result format count does not match result column count",
            ));
        }
        let parameters = decode_parameters(
            &statement.parameters,
            &bind.parameter_formats,
            &bind.parameters,
        )
        .map_err(QueryError::from)?;
        let portal = Portal {
            statement,
            formats: bind.result_formats,
            state: PortalState::Bound(parameters),
        };
        if bytes + bind.portal.len() + portal.binding_bytes() > MAX_BIND_BYTES {
            return Err(QueryError::new(
                "54000",
                "decoded portal binding limit exceeded",
            ));
        }
        self.portals.insert(bind.portal.to_owned(), portal);
        Ok(())
    }

    async fn describe(
        &self,
        target: Target,
        name: &str,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), DispatchError> {
        let (statement, formats) = match target {
            Target::Statement => {
                let statement = self
                    .statements
                    .get(name)
                    .ok_or_else(|| missing_statement(name))?;
                let mut payload = Vec::with_capacity(2 + statement.parameters.len() * 4);
                payload.extend_from_slice(&(statement.parameters.len() as u16).to_be_bytes());
                for parameter in &statement.parameters {
                    payload.extend_from_slice(&parameter.oid().to_be_bytes());
                }
                writer.write_all(&typed(b't', &payload)).await?;
                (statement, [].as_slice())
            }
            Target::Portal => {
                let portal = self.portals.get(name).ok_or_else(|| missing_portal(name))?;
                (&portal.statement, portal.formats.as_slice())
            }
        };
        let frame = match &statement.columns {
            Some(columns) => row_description_frame(columns, formats)?,
            None => typed(b'n', b""),
        };
        writer.write_all(&frame).await?;
        Ok(())
    }

    fn close(&mut self, target: Target, name: &str) {
        match target {
            Target::Statement => {
                if let Some(statement) = self.statements.remove(name) {
                    self.portals
                        .retain(|_, portal| !Arc::ptr_eq(&portal.statement, &statement));
                }
            }
            Target::Portal => {
                self.portals.remove(name);
            }
        }
    }

    async fn execute(
        &mut self,
        session: &Session,
        name: &str,
        max_rows: usize,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), DispatchError> {
        let portal = self
            .portals
            .get_mut(name)
            .ok_or_else(|| missing_portal(name))?;
        cancellation_point()?;
        let Some((batch, start, resident)) = resume_portal(portal, session, writer).await? else {
            return Ok(());
        };
        let columns = portal
            .statement
            .columns
            .as_deref()
            .ok_or_else(|| QueryError::new("XX000", "missing PostgreSQL row description"))?;
        if !batch.is_empty() && batch.width() != columns.len() {
            return Err(QueryError::new(
                "XX000",
                "PostgreSQL query result width changed after Parse",
            )
            .into());
        }
        let end = if max_rows == 0 {
            batch.len()
        } else {
            start.saturating_add(max_rows).min(batch.len())
        };
        write_portal_rows(writer, &batch, start, end, columns, &portal.formats).await?;
        finish_portal_page(portal, batch, end, resident, start, writer).await?;
        Ok(())
    }
}

async fn resume_portal(
    portal: &mut Portal,
    session: &Session,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<Option<(Batch, usize, Charge)>, DispatchError> {
    match std::mem::replace(&mut portal.state, PortalState::Done(None)) {
        PortalState::Bound(values) => begin_bound_portal(portal, session, values, writer).await,
        PortalState::Suspended {
            batch,
            next,
            resident,
        } => Ok(Some((batch, next, resident))),
        PortalState::Done(tag) => {
            finish_done_portal(portal, tag, writer).await?;
            Ok(None)
        }
    }
}

async fn begin_bound_portal(
    portal: &mut Portal,
    session: &Session,
    values: Vec<Value>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<Option<(Batch, usize, Charge)>, DispatchError> {
    if portal.statement.statement.is_none() {
        writer.write_all(&typed(b'I', b"")).await?;
        return Ok(None);
    }
    let rows = match session.execute_prepared(&portal.statement, &values).await? {
        Execution::Native(QueryResult::Rows { rows, .. }) => rows,
        Execution::Command(tag) => {
            portal.state = PortalState::Done(Some(tag));
            writer.write_all(&command_complete_frame(tag)).await?;
            return Ok(None);
        }
        _ => {
            return Err(QueryError::new("XX000", "expected PostgreSQL query rows").into());
        }
    };
    let resident = session.budget.hold(rows.allocated_bytes())?;
    Ok(Some((rows, 0, resident)))
}

async fn finish_done_portal(
    portal: &mut Portal,
    tag: Option<&'static str>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<(), DispatchError> {
    if portal.statement.statement.is_none() {
        writer.write_all(&typed(b'I', b"")).await?;
    } else {
        portal.state = PortalState::Done(tag);
        writer
            .write_all(&command_complete_frame(tag.unwrap_or("SELECT 0")))
            .await?;
    }
    Ok(())
}

async fn write_portal_rows(
    writer: &mut (impl AsyncWrite + Unpin),
    batch: &Batch,
    start: usize,
    end: usize,
    columns: &[executor::pg_compat::ResultColumn],
    formats: &[Format],
) -> Result<(), DispatchError> {
    for index in start..end {
        cancellation_point()?;
        writer
            .write_all(&data_row_frame(batch, index, columns, formats)?)
            .await?;
    }
    Ok(())
}

async fn finish_portal_page(
    portal: &mut Portal,
    batch: Batch,
    end: usize,
    resident: Charge,
    start: usize,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<(), DispatchError> {
    if end < batch.len() {
        portal.state = PortalState::Suspended {
            batch,
            next: end,
            resident,
        };
        writer.write_all(&typed(b's', b"")).await?;
    } else {
        writer
            .write_all(&command_complete_frame(&format!("SELECT {}", end - start)))
            .await?;
    }
    Ok(())
}

fn cancellation_point() -> Result<(), QueryError> {
    Ok(executor::pg_compat::check_cancellation()?)
}

impl Portal {
    fn binding_bytes(&self) -> usize {
        let values = match &self.state {
            PortalState::Bound(values) => {
                values.len() * size_of::<Value>()
                    + values
                        .iter()
                        .map(|value| match value {
                            Value::Str(value) => value.capacity(),
                            _ => 0,
                        })
                        .sum::<usize>()
            }
            _ => 0,
        };
        self.statement.sql.len() + self.formats.len() * size_of::<Format>() + values
    }
}

fn missing_statement(name: &str) -> QueryError {
    QueryError::new(
        "26000",
        format!("prepared statement {name:?} does not exist"),
    )
}

fn missing_portal(name: &str) -> QueryError {
    QueryError::new("34000", format!("portal {name:?} does not exist"))
}
