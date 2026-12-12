// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use common::{Error, Result};
use parser::postgres::ast::{self, Expr};

use super::{arithmetic_type, relation_name, ResultColumn, Type};

/// Built-in functions implemented by the PostgreSQL compatibility layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    BackendPid,
    ServerAddr,
    ServerPort,
    Host,
    CurrentSetting,
    CurrentDatabase,
    CurrentSchema,
    CurrentSchemas,
    Version,
    Coalesce,
    ObjDescription,
    ColDescription,
    Length,
    Left,
    TableIsVisible,
    HasSchemaPrivilege,
    QuoteIdent,
    Concat,
    Format,
    FormatType,
    GetExpr,
    Sleep,
}

pub fn scalar_function(function: &ast::Function) -> Result<(Builtin, Vec<&Expr>)> {
    let unsupported =
        || Error::NotSupport(format!("unsupported PostgreSQL function {}", function.name));
    let names = relation_name(&function.name)?;
    let name = match names.as_slice() {
        [name] => name,
        [schema, name] if schema == "pg_catalog" => name,
        _ => return Err(unsupported()),
    };
    use Builtin::*;
    let builtin = match name.as_str() {
        "pg_backend_pid" => BackendPid,
        "inet_server_addr" => ServerAddr,
        "inet_server_port" => ServerPort,
        "host" => Host,
        "current_setting" => CurrentSetting,
        "current_database" => CurrentDatabase,
        "current_schema" => CurrentSchema,
        "current_schemas" => CurrentSchemas,
        "version" => Version,
        "coalesce" => Coalesce,
        "obj_description" => ObjDescription,
        "col_description" => ColDescription,
        "length" => Length,
        "left" => Left,
        "pg_table_is_visible" => TableIsVisible,
        "has_schema_privilege" => HasSchemaPrivilege,
        "quote_ident" => QuoteIdent,
        "concat" => Concat,
        "format" => Format,
        "format_type" => FormatType,
        "pg_get_expr" => GetExpr,
        "pg_sleep" => Sleep,
        _ => return Err(unsupported()),
    };
    if function.over.is_some()
        || function.filter.is_some()
        || function.null_treatment.is_some()
        || !function.within_group.is_empty()
        || !matches!(function.parameters, ast::FunctionArguments::None)
    {
        return Err(unsupported());
    }
    let arguments = match &function.args {
        ast::FunctionArguments::List(args)
            if args.duplicate_treatment.is_none() && args.clauses.is_empty() =>
        {
            args.args
                .iter()
                .map(|arg| match arg {
                    ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr)) => Ok(expr),
                    _ => Err(unsupported()),
                })
                .collect::<Result<Vec<_>>>()?
        }
        ast::FunctionArguments::None if builtin == CurrentSchema => Vec::new(),
        _ => return Err(unsupported()),
    };
    let count = arguments.len();
    let valid = match builtin {
        Host | CurrentSchemas | Length | TableIsVisible | QuoteIdent | Sleep => count == 1,
        CurrentSetting => (1..=2).contains(&count),
        ObjDescription => (1..=2).contains(&count),
        ColDescription => count == 2,
        FormatType | Left | HasSchemaPrivilege => count == 2,
        GetExpr => (2..=3).contains(&count),
        Coalesce | Concat | Format => count != 0,
        _ => count == 0,
    };
    if !valid {
        return Err(Error::Invalid(format!(
            "invalid PostgreSQL argument count for {name}"
        )));
    }
    Ok((builtin, arguments))
}

impl Builtin {
    pub(super) fn parameter_type(self, index: usize) -> Option<Type> {
        match (self, index) {
            (Self::HasSchemaPrivilege, 0) => Some(Type::Text),
            _ => self.argument_type(index),
        }
    }

    pub fn argument_type(self, index: usize) -> Option<Type> {
        match (self, index) {
            (Self::Host, 0) => Some(Type::Inet),
            (Self::CurrentSetting, 0) => Some(Type::Text),
            (Self::CurrentSetting, 1) => Some(Type::Bool),
            (Self::CurrentSchemas, 0) => Some(Type::Bool),
            (Self::ObjDescription | Self::ColDescription, 0) => Some(Type::Oid),
            (Self::ObjDescription, 1) => Some(Type::Name),
            (Self::ColDescription, 1) => Some(Type::Int4),
            (Self::Length | Self::Left | Self::QuoteIdent | Self::Format, 0) => Some(Type::Text),
            (Self::Left, 1) => Some(Type::Int4),
            (Self::TableIsVisible, 0) => Some(Type::Oid),
            (Self::HasSchemaPrivilege, 1) => Some(Type::Text),
            (Self::FormatType, 0) | (Self::GetExpr, 1) => Some(Type::Oid),
            (Self::FormatType, 1) => Some(Type::Int4),
            (Self::GetExpr, 0) => Some(Type::PgNodeTree),
            (Self::GetExpr, 2) => Some(Type::Bool),
            (Self::Sleep, 0) => Some(Type::Float8),
            _ => None,
        }
    }

    pub(super) fn describe(self, args: &[&Expr], columns: &[ResultColumn]) -> Result<ResultColumn> {
        let (name, data_type, nullable) = match self {
            Self::BackendPid => ("pg_backend_pid", Type::Int4, false),
            Self::ServerAddr => ("inet_server_addr", Type::Inet, true),
            Self::ServerPort => ("inet_server_port", Type::Int4, true),
            Self::Host => ("host", Type::Text, columns[0].nullable),
            Self::CurrentSetting => ("current_setting", Type::Text, true),
            Self::CurrentDatabase => ("current_database", Type::Name, false),
            Self::CurrentSchema => ("current_schema", Type::Name, true),
            Self::CurrentSchemas => ("current_schemas", Type::NameArray, columns[0].nullable),
            Self::Version => ("version", Type::Text, false),
            Self::ObjDescription => ("obj_description", Type::Text, true),
            Self::ColDescription => ("col_description", Type::Text, true),
            Self::Length => ("length", Type::Int4, columns[0].nullable),
            Self::Left => (
                "left",
                Type::Text,
                columns.iter().any(|column| column.nullable),
            ),
            Self::TableIsVisible => ("pg_table_is_visible", Type::Bool, true),
            Self::HasSchemaPrivilege => ("has_schema_privilege", Type::Bool, true),
            Self::QuoteIdent => ("quote_ident", Type::Text, columns[0].nullable),
            Self::Concat => ("concat", Type::Text, false),
            Self::Format => ("format", Type::Text, columns[0].nullable),
            Self::FormatType => ("format_type", Type::Text, columns[0].nullable),
            Self::GetExpr => ("pg_get_expr", Type::Text, true),
            Self::Sleep => ("pg_sleep", Type::Void, columns[0].nullable),
            Self::Coalesce => (
                "coalesce",
                common_type(args.iter().copied().zip(columns))?,
                columns.iter().all(|column| column.nullable),
            ),
        };
        Ok(ResultColumn::expression(name, data_type, nullable))
    }
}

pub(super) fn common_type<'a>(
    inputs: impl IntoIterator<Item = (&'a Expr, &'a ResultColumn)>,
) -> Result<Type> {
    let mut resolved = None;
    for (expr, column) in inputs {
        if null_or_untyped_string(expr) {
            continue;
        }
        resolved = Some(match resolved {
            None => column.data_type,
            Some(previous) if previous == column.data_type => previous,
            Some(Type::Varchar | Type::Text | Type::Name)
                if matches!(column.data_type, Type::Varchar | Type::Text | Type::Name) =>
            {
                Type::Text
            }
            Some(previous) => arithmetic_type(previous, column.data_type)?,
        });
    }
    Ok(resolved.unwrap_or(Type::Text))
}

fn null_or_untyped_string(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(expr) => null_or_untyped_string(expr),
        Expr::Value(value) => matches!(
            value.value,
            ast::Value::Null
                | ast::Value::SingleQuotedString(_)
                | ast::Value::EscapedStringLiteral(_)
                | ast::Value::UnicodeStringLiteral(_)
                | ast::Value::DollarQuotedString(_)
        ),
        _ => false,
    }
}
