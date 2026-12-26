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
    let name = function_name(&names).ok_or_else(unsupported)?;
    let builtin = lookup_builtin(name).ok_or_else(unsupported)?;
    if function_has_modifiers(function) {
        return Err(unsupported());
    }
    let arguments = function_args(function, builtin).ok_or_else(unsupported)?;
    if !argument_count_ok(builtin, arguments.len()) {
        return Err(Error::Invalid(format!(
            "invalid PostgreSQL argument count for {name}"
        )));
    }
    Ok((builtin, arguments))
}

fn function_name(names: &[String]) -> Option<&str> {
    match names {
        [name] => Some(name.as_str()),
        [schema, name] if schema == "pg_catalog" => Some(name.as_str()),
        _ => None,
    }
}

fn lookup_builtin(name: &str) -> Option<Builtin> {
    use Builtin::*;
    const TABLE: &[(&str, Builtin)] = &[
        ("pg_backend_pid", BackendPid),
        ("inet_server_addr", ServerAddr),
        ("inet_server_port", ServerPort),
        ("host", Host),
        ("current_setting", CurrentSetting),
        ("current_database", CurrentDatabase),
        ("current_schema", CurrentSchema),
        ("current_schemas", CurrentSchemas),
        ("version", Version),
        ("coalesce", Coalesce),
        ("obj_description", ObjDescription),
        ("col_description", ColDescription),
        ("length", Length),
        ("left", Left),
        ("pg_table_is_visible", TableIsVisible),
        ("has_schema_privilege", HasSchemaPrivilege),
        ("quote_ident", QuoteIdent),
        ("concat", Concat),
        ("format", Format),
        ("format_type", FormatType),
        ("pg_get_expr", GetExpr),
        ("pg_sleep", Sleep),
    ];
    TABLE
        .iter()
        .find_map(|(candidate, builtin)| (*candidate == name).then_some(*builtin))
}

pub(super) fn function_has_modifiers(function: &ast::Function) -> bool {
    function.over.is_some()
        || function.filter.is_some()
        || function.null_treatment.is_some()
        || !function.within_group.is_empty()
        || !matches!(function.parameters, ast::FunctionArguments::None)
}

fn function_args(function: &ast::Function, builtin: Builtin) -> Option<Vec<&Expr>> {
    match &function.args {
        ast::FunctionArguments::List(args)
            if args.duplicate_treatment.is_none() && args.clauses.is_empty() =>
        {
            args.args
                .iter()
                .map(|arg| match arg {
                    ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr)) => Some(expr),
                    _ => None,
                })
                .collect()
        }
        ast::FunctionArguments::None if builtin == Builtin::CurrentSchema => Some(Vec::new()),
        _ => None,
    }
}

fn argument_count_ok(builtin: Builtin, count: usize) -> bool {
    const ARITY: &[(Builtin, usize, usize)] = &[
        (Builtin::Host, 1, 1),
        (Builtin::CurrentSchemas, 1, 1),
        (Builtin::Length, 1, 1),
        (Builtin::TableIsVisible, 1, 1),
        (Builtin::QuoteIdent, 1, 1),
        (Builtin::Sleep, 1, 1),
        (Builtin::CurrentSetting, 1, 2),
        (Builtin::ObjDescription, 1, 2),
        (Builtin::ColDescription, 2, 2),
        (Builtin::FormatType, 2, 2),
        (Builtin::Left, 2, 2),
        (Builtin::HasSchemaPrivilege, 2, 2),
        (Builtin::GetExpr, 2, 3),
        (Builtin::Coalesce, 1, usize::MAX),
        (Builtin::Concat, 1, usize::MAX),
        (Builtin::Format, 1, usize::MAX),
    ];
    let (min, max) = ARITY
        .iter()
        .find_map(|(candidate, min, max)| (*candidate == builtin).then_some((*min, *max)))
        .unwrap_or((0, 0));
    (min..=max).contains(&count)
}

impl Builtin {
    pub(super) fn parameter_type(self, index: usize) -> Option<Type> {
        match (self, index) {
            (Self::HasSchemaPrivilege, 0) => Some(Type::Text),
            _ => self.argument_type(index),
        }
    }

    pub fn argument_type(self, index: usize) -> Option<Type> {
        let table: &[(Builtin, usize, Type)] = &[
            (Self::Host, 0, Type::Inet),
            (Self::CurrentSetting, 0, Type::Text),
            (Self::CurrentSetting, 1, Type::Bool),
            (Self::CurrentSchemas, 0, Type::Bool),
            (Self::ObjDescription, 0, Type::Oid),
            (Self::ColDescription, 0, Type::Oid),
            (Self::ObjDescription, 1, Type::Name),
            (Self::ColDescription, 1, Type::Int4),
            (Self::Length, 0, Type::Text),
            (Self::Left, 0, Type::Text),
            (Self::QuoteIdent, 0, Type::Text),
            (Self::Format, 0, Type::Text),
            (Self::Left, 1, Type::Int4),
            (Self::TableIsVisible, 0, Type::Oid),
            (Self::HasSchemaPrivilege, 1, Type::Text),
            (Self::FormatType, 0, Type::Oid),
            (Self::GetExpr, 1, Type::Oid),
            (Self::FormatType, 1, Type::Int4),
            (Self::GetExpr, 0, Type::PgNodeTree),
            (Self::GetExpr, 2, Type::Bool),
            (Self::Sleep, 0, Type::Float8),
        ];
        table
            .iter()
            .find_map(|(b, i, ty)| (*b == self && *i == index).then_some(*ty))
    }

    pub(super) fn describe(self, args: &[&Expr], columns: &[ResultColumn]) -> Result<ResultColumn> {
        if self == Self::Coalesce {
            return Ok(ResultColumn::expression(
                "coalesce",
                common_type(args.iter().copied().zip(columns))?,
                columns.iter().all(|column| column.nullable),
            ));
        }
        let (name, data_type, null_rule) = describe_signature(self)?;
        let nullable = null_rule.eval(columns);
        Ok(ResultColumn::expression(name, data_type, nullable))
    }
}

#[derive(Clone, Copy)]
enum NullRule {
    Fixed(bool),
    First,
    Any,
}

impl NullRule {
    fn eval(self, columns: &[ResultColumn]) -> bool {
        match self {
            NullRule::Fixed(value) => value,
            NullRule::First => columns.first().is_some_and(|column| column.nullable),
            NullRule::Any => columns.iter().any(|column| column.nullable),
        }
    }
}

fn describe_signature(builtin: Builtin) -> Result<(&'static str, Type, NullRule)> {
    use Builtin::*;
    use NullRule::*;
    const TABLE: &[(Builtin, &str, Type, NullRule)] = &[
        (BackendPid, "pg_backend_pid", Type::Int4, Fixed(false)),
        (ServerAddr, "inet_server_addr", Type::Inet, Fixed(true)),
        (ServerPort, "inet_server_port", Type::Int4, Fixed(true)),
        (Host, "host", Type::Text, First),
        (CurrentSetting, "current_setting", Type::Text, Fixed(true)),
        (
            CurrentDatabase,
            "current_database",
            Type::Name,
            Fixed(false),
        ),
        (CurrentSchema, "current_schema", Type::Name, Fixed(true)),
        (CurrentSchemas, "current_schemas", Type::NameArray, First),
        (Version, "version", Type::Text, Fixed(false)),
        (ObjDescription, "obj_description", Type::Text, Fixed(true)),
        (ColDescription, "col_description", Type::Text, Fixed(true)),
        (Length, "length", Type::Int4, First),
        (Left, "left", Type::Text, Any),
        (
            TableIsVisible,
            "pg_table_is_visible",
            Type::Bool,
            Fixed(true),
        ),
        (
            HasSchemaPrivilege,
            "has_schema_privilege",
            Type::Bool,
            Fixed(true),
        ),
        (QuoteIdent, "quote_ident", Type::Text, First),
        (Concat, "concat", Type::Text, Fixed(false)),
        (Format, "format", Type::Text, First),
        (FormatType, "format_type", Type::Text, First),
        (GetExpr, "pg_get_expr", Type::Text, Fixed(true)),
        (Sleep, "pg_sleep", Type::Void, First),
    ];
    TABLE
        .iter()
        .find_map(|(candidate, name, ty, rule)| {
            (*candidate == builtin).then_some((*name, *ty, *rule))
        })
        .ok_or_else(|| Error::NotSupport(format!("unsupported PostgreSQL function {builtin:?}")))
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
