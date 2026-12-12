// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

mod array;
pub(crate) mod cancellation;
mod catalog;
mod catalog_query;
mod describe;
mod exists;
mod functions;
mod information_schema;
pub(crate) mod locator;
mod lower;
pub(crate) mod materialization;
mod numeric;
mod parameters;
mod pg_catalog;
mod scalar;
mod settings;
mod temporal;
mod write;

use parser::postgres::ast;

pub use array::visit_array;
pub use cancellation::{check as check_cancellation, with_cancellation, Cancellation};
pub use functions::{ConnectionInfo, SERVER_VERSION};
pub use numeric::numeric_binary;
pub use parameters::{decode_parameters, parse_inet, BindError, Format};
pub use planner::postgres::{ColumnOrigin, ResultColumn, TupleId, Type};
pub use settings::{session_command, SessionCommand};
pub use temporal::temporal_binary;
pub use write::is_autocommit_write;
pub(crate) use write::{has_update_binding, update_assignment_value, validate_update_layout};

#[derive(Debug)]
pub struct QueryError {
    pub code: &'static str,
    pub message: String,
}

impl QueryError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<common::Error> for QueryError {
    fn from(error: common::Error) -> Self {
        use common::Error;
        let code = match &error {
            Error::Syntax(_) => "42601",
            Error::NotFound(name) if name.starts_with("column ") => "42703",
            Error::NotFound(_) => "42P01",
            Error::NotSupport(_) => "0A000",
            Error::ResourceLimit(_) => "54000",
            Error::Cancelled => "57014",
            Error::Invalid(_) => "22023",
            Error::SqlState { code, .. } => code,
            _ => "XX000",
        };
        Self::new(code, error.to_string())
    }
}

impl From<QueryError> for common::Error {
    fn from(error: QueryError) -> Self {
        Self::SqlState {
            code: error.code,
            message: error.message,
        }
    }
}

impl From<BindError> for QueryError {
    fn from(error: BindError) -> Self {
        Self::new(error.sqlstate(), error.to_string())
    }
}

pub use lower::require_read_only;

/// A parsed PostgreSQL statement with the parameter and row description that
/// Describe and Bind use. The optional tree represents an empty query string.
#[derive(Debug)]
pub struct PreparedStatement {
    pub sql: String,
    pub statement: Option<Box<ast::Statement>>,
    pub parameters: Vec<Type>,
    pub columns: Option<Vec<ResultColumn>>,
}
