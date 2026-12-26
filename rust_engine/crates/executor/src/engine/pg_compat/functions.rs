// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use expression::Value;
use parser::postgres::quote_identifier;
use planner::postgres::Builtin;

use super::{
    array::name_array,
    catalog::{reserve_row, schema_usage, CatalogRelation},
    parse_inet,
    scalar::Scalars,
    settings, QueryError, Type,
};

pub const SERVER_VERSION: &str = "14.0";

/// Properties of the physical connection used by session-dependent functions.
#[derive(Clone)]
pub struct ConnectionInfo {
    pub local_addr: SocketAddr,
    pub backend_id: i32,
    pub application_name: String,
    user: String,
    read_only: bool,
    search_path: Arc<Mutex<Vec<String>>>,
}

impl ConnectionInfo {
    pub fn new(
        local_addr: SocketAddr,
        backend_id: i32,
        application_name: String,
        user: String,
    ) -> Self {
        Self {
            local_addr,
            backend_id,
            application_name,
            user,
            read_only: true,
            search_path: Arc::new(Mutex::new(settings::default_path())),
        }
    }

    pub fn with_autocommit_writes(mut self, allowed: bool) -> Self {
        self.read_only = !allowed;
        self
    }

    pub fn allows_writes(&self) -> bool {
        !self.read_only
    }

    pub fn set_search_path(&self, path: Vec<String>) {
        *self.search_path.lock().unwrap() = path;
    }

    pub fn reset_search_path(&self) {
        self.set_search_path(settings::default_path());
    }

    pub fn show_search_path(&self) -> String {
        settings::display_path(&self.search_path.lock().unwrap())
    }

    pub fn current_schemas(&self, implicit: bool) -> Vec<String> {
        let path = self.search_path.lock().unwrap();
        let mut visible = Vec::new();
        for schema in path.iter() {
            let schema = if schema == "$user" {
                self.user.as_str()
            } else {
                schema.as_str()
            };
            if matches!(schema, "public" | "pg_catalog" | "information_schema")
                && !visible.iter().any(|name| name == schema)
            {
                visible.push(schema.to_owned());
            }
        }
        if implicit && !visible.iter().any(|name| name == "pg_catalog") {
            visible.insert(0, "pg_catalog".into());
        }
        visible
    }

    pub fn public_visible(&self) -> bool {
        self.current_schemas(false)
            .iter()
            .any(|name| name == "public")
    }
}

pub(super) fn search_schemas(connection: Option<&ConnectionInfo>) -> Vec<String> {
    connection.map_or_else(
        || vec!["pg_catalog".into(), "public".into()],
        |info| info.current_schemas(true),
    )
}

pub(super) fn evaluate(
    builtin: Builtin,
    args: &[Value],
    scope: &Scalars<'_>,
) -> Result<Value, QueryError> {
    match builtin {
        Builtin::BackendPid
        | Builtin::ServerAddr
        | Builtin::ServerPort
        | Builtin::CurrentDatabase
        | Builtin::CurrentSchema
        | Builtin::CurrentSchemas
        | Builtin::Version
        | Builtin::Host
        | Builtin::CurrentSetting => evaluate_info(builtin, args, scope),
        Builtin::Length
        | Builtin::Left
        | Builtin::QuoteIdent
        | Builtin::Concat
        | Builtin::Format
        | Builtin::FormatType
        | Builtin::Sleep => evaluate_text(builtin, args, scope),
        _ => evaluate_catalog(builtin, args, scope),
    }
}

fn evaluate_info(
    builtin: Builtin,
    args: &[Value],
    scope: &Scalars<'_>,
) -> Result<Value, QueryError> {
    let connection = scope.connection;
    Ok(match builtin {
        Builtin::BackendPid => Value::Int(i64::from(
            connection
                .ok_or_else(|| QueryError::new("08003", "no active PG connection"))?
                .backend_id,
        )),
        Builtin::ServerAddr => connection.map_or(Value::Null, |info| {
            Value::Str(info.local_addr.ip().to_string())
        }),
        Builtin::ServerPort => connection.map_or(Value::Null, |info| {
            Value::Int(i64::from(info.local_addr.port()))
        }),
        Builtin::CurrentDatabase => Value::Str(scope.database.to_owned()),
        Builtin::CurrentSchema => connection.map_or_else(
            || Value::Str("public".into()),
            |info| {
                info.current_schemas(false)
                    .into_iter()
                    .next()
                    .map_or(Value::Null, Value::Str)
            },
        ),
        Builtin::CurrentSchemas => current_schemas_value(args, connection)?,
        Builtin::Version => Value::Str(format!(
            "Infinity {} (PostgreSQL {SERVER_VERSION} compatibility)",
            common::INFINITY_VERSION
        )),
        Builtin::Host => host_value(&args[0])?,
        Builtin::CurrentSetting => return current_setting(args, connection),
        _ => unreachable!("not an info builtin"),
    })
}

fn evaluate_text(
    builtin: Builtin,
    args: &[Value],
    scope: &Scalars<'_>,
) -> Result<Value, QueryError> {
    Ok(match builtin {
        Builtin::Length => length_value(&args[0])?,
        Builtin::Left => left_value(args, scope)?,
        Builtin::QuoteIdent => quote_ident_value(&args[0], scope)?,
        Builtin::Concat => concat_value(args, scope)?,
        Builtin::Format => return format_text(args, scope),
        Builtin::FormatType => return format_type(args),
        Builtin::Sleep => {
            return Err(QueryError::new(
                "0A000",
                "pg_sleep requires a standalone SELECT projection",
            ))
        }
        _ => unreachable!("not a text builtin"),
    })
}

fn concat_value(args: &[Value], scope: &Scalars<'_>) -> Result<Value, QueryError> {
    let mut output = String::new();
    for value in args.iter().filter(|value| !matches!(value, Value::Null)) {
        append_text(&mut output, &pg_text(value), scope)?;
    }
    Ok(Value::Str(output))
}

fn evaluate_catalog(
    builtin: Builtin,
    args: &[Value],
    scope: &Scalars<'_>,
) -> Result<Value, QueryError> {
    let connection = scope.connection;
    match builtin {
        Builtin::TableIsVisible => table_is_visible(args, scope, connection),
        Builtin::HasSchemaPrivilege => has_schema_privilege(args),
        Builtin::GetExpr => get_expr(args),
        Builtin::ObjDescription | Builtin::ColDescription => comment(builtin, args, scope),
        Builtin::Coalesce => unreachable!("COALESCE must evaluate only the selected arm"),
        _ => unreachable!("not a catalog builtin"),
    }
}

fn table_is_visible(
    args: &[Value],
    scope: &Scalars<'_>,
    connection: Option<&ConnectionInfo>,
) -> Result<Value, QueryError> {
    match args[0] {
        Value::Null => Ok(Value::Null),
        Value::Int(oid) => {
            let catalog = scope.catalog.ok_or_else(|| {
                QueryError::new(
                    "0A000",
                    "relation visibility requires PostgreSQL catalog context",
                )
            })?;
            catalog.relation_visible(oid, connection, &mut scope.materialization.borrow_mut())
        }
        _ => Err(QueryError::new(
            "42883",
            "pg_table_is_visible requires an OID",
        )),
    }
}

fn has_schema_privilege(args: &[Value]) -> Result<Value, QueryError> {
    match args {
        [Value::Null, _] | [_, Value::Null] => Ok(Value::Null),
        [schema, Value::Str(privilege)] if privilege.trim().eq_ignore_ascii_case("USAGE") => {
            schema_usage(schema)
        }
        _ => Err(QueryError::new(
            "0A000",
            "has_schema_privilege supports the schema USAGE check",
        )),
    }
}

fn get_expr(args: &[Value]) -> Result<Value, QueryError> {
    match args {
        [Value::Null, ..] | [_, Value::Null, ..] | [_, _, Value::Null] => Ok(Value::Null),
        [Value::Str(text), Value::Int(_)] | [Value::Str(text), Value::Int(_), Value::Bool(_)] => {
            Ok(Value::Str(text.clone()))
        }
        _ => Err(QueryError::new("42883", "invalid pg_get_expr arguments")),
    }
}

fn current_schemas_value(
    args: &[Value],
    connection: Option<&ConnectionInfo>,
) -> Result<Value, QueryError> {
    match &args[0] {
        Value::Bool(implicit) => {
            let visible = connection.map_or_else(
                || {
                    if *implicit {
                        vec!["pg_catalog".into(), "public".into()]
                    } else {
                        vec!["public".into()]
                    }
                },
                |info| info.current_schemas(*implicit),
            );
            Ok(Value::Str(name_array(&visible)))
        }
        Value::Null => Ok(Value::Null),
        _ => Err(QueryError::new(
            "42883",
            "current_schemas requires a boolean",
        )),
    }
}

fn host_value(arg: &Value) -> Result<Value, QueryError> {
    match arg {
        Value::Null => Ok(Value::Null),
        Value::Str(value) => {
            let (address, _) = parse_inet(value)
                .ok_or_else(|| QueryError::new("22P02", "invalid inet argument"))?;
            Ok(Value::Str(address.to_string()))
        }
        _ => Err(QueryError::new("42883", "host requires an inet argument")),
    }
}

fn length_value(arg: &Value) -> Result<Value, QueryError> {
    match arg {
        Value::Null => Ok(Value::Null),
        Value::Str(value) => Ok(Value::Int(value.chars().count() as i64)),
        _ => Err(QueryError::new("42883", "length requires a text argument")),
    }
}

fn left_value(args: &[Value], scope: &Scalars<'_>) -> Result<Value, QueryError> {
    match args {
        [Value::Null, _] | [_, Value::Null] => Ok(Value::Null),
        [Value::Str(text), Value::Int(count)] => {
            let count = if *count < 0 {
                text.chars()
                    .count()
                    .saturating_sub(usize::try_from(count.unsigned_abs()).unwrap_or(usize::MAX))
            } else {
                usize::try_from(*count).unwrap_or(usize::MAX)
            };
            let end = text
                .char_indices()
                .nth(count)
                .map_or(text.len(), |(index, _)| index);
            reserve_row(&mut scope.materialization.borrow_mut(), 0, end)?;
            Ok(Value::Str(text[..end].to_owned()))
        }
        _ => Err(QueryError::new(
            "42883",
            "left requires text and an integer count",
        )),
    }
}

fn quote_ident_value(arg: &Value, scope: &Scalars<'_>) -> Result<Value, QueryError> {
    match arg {
        Value::Null => Ok(Value::Null),
        Value::Str(text) => {
            reserve_row(
                &mut scope.materialization.borrow_mut(),
                0,
                text.len().saturating_mul(2).saturating_add(2),
            )?;
            Ok(Value::Str(quote_identifier(text)))
        }
        _ => Err(QueryError::new(
            "42883",
            "quote_ident requires a text argument",
        )),
    }
}

fn pg_text(value: &Value) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    match value {
        Value::Str(text) => Cow::Borrowed(text),
        Value::Bool(true) => Cow::Borrowed("t"),
        Value::Bool(false) => Cow::Borrowed("f"),
        Value::Null => Cow::Borrowed(""),
        value => Cow::Owned(value.to_slt_string()),
    }
}

fn append_text(output: &mut String, text: &str, scope: &Scalars<'_>) -> Result<(), QueryError> {
    reserve_row(&mut scope.materialization.borrow_mut(), 0, text.len())?;
    output.push_str(text);
    Ok(())
}

fn format_text(args: &[Value], scope: &Scalars<'_>) -> Result<Value, QueryError> {
    let [Value::Str(template), args @ ..] = args else {
        return if matches!(args, [Value::Null, ..]) {
            Ok(Value::Null)
        } else {
            Err(QueryError::new("42883", "format requires a text template"))
        };
    };
    let mut remaining = template.as_str();
    let mut arguments = args.iter();
    let mut output = String::new();
    while let Some((literal, specifier)) = remaining.split_once('%') {
        append_text(&mut output, literal, scope)?;
        let (kind, rest) = format_specifier(specifier)?;
        remaining = rest;
        if kind == '%' {
            append_text(&mut output, "%", scope)?;
            continue;
        }
        let value = next_format_argument(&mut arguments)?;
        append_formatted(&mut output, kind, value, scope)?;
    }
    append_text(&mut output, remaining, scope)?;
    Ok(Value::Str(output))
}

fn format_specifier(specifier: &str) -> Result<(char, &str), QueryError> {
    let mut chars = specifier.chars();
    let kind = chars
        .next()
        .ok_or_else(|| QueryError::new("22023", "unterminated PostgreSQL format specifier"))?;
    if !matches!(kind, '%' | 's' | 'I' | 'L') {
        return Err(QueryError::new(
            "0A000",
            "unsupported PostgreSQL format specifier",
        ));
    }
    Ok((kind, chars.as_str()))
}

fn next_format_argument<'a>(
    arguments: &mut std::slice::Iter<'a, Value>,
) -> Result<&'a Value, QueryError> {
    arguments
        .next()
        .ok_or_else(|| QueryError::new("22023", "too few arguments for format"))
}

fn append_formatted(
    output: &mut String,
    kind: char,
    value: &Value,
    scope: &Scalars<'_>,
) -> Result<(), QueryError> {
    match (kind, value) {
        ('s', _) => append_text(output, &pg_text(value), scope),
        ('I', Value::Null) => Err(QueryError::new(
            "22004",
            "NULL cannot be formatted as an identifier",
        )),
        ('I', _) => append_identifier(output, &pg_text(value), scope),
        ('L', Value::Null) => append_text(output, "NULL", scope),
        ('L', _) => append_literal(output, &pg_text(value), scope),
        _ => unreachable!("format modifier was validated"),
    }
}

fn append_identifier(
    output: &mut String,
    text: &str,
    scope: &Scalars<'_>,
) -> Result<(), QueryError> {
    reserve_row(
        &mut scope.materialization.borrow_mut(),
        0,
        text.len().saturating_mul(2).saturating_add(2),
    )?;
    output.push_str(&quote_identifier(text));
    Ok(())
}

fn append_literal(output: &mut String, text: &str, scope: &Scalars<'_>) -> Result<(), QueryError> {
    reserve_row(
        &mut scope.materialization.borrow_mut(),
        0,
        text.len().saturating_mul(2).saturating_add(3),
    )?;
    if text.contains('\\') {
        output.push('E');
    }
    output.push('\'');
    for ch in text.chars() {
        if matches!(ch, '\'' | '\\') {
            output.push(ch);
        }
        output.push(ch);
    }
    output.push('\'');
    Ok(())
}

fn format_type(args: &[Value]) -> Result<Value, QueryError> {
    let (oid, modifier) = match args {
        [Value::Null, _] => return Ok(Value::Null),
        [Value::Int(oid), Value::Int(modifier)] => (*oid, *modifier),
        [Value::Int(oid), Value::Null] => (*oid, -1),
        _ => return Err(QueryError::new("42883", "invalid format_type arguments")),
    };
    let data_type = u32::try_from(oid).ok().and_then(Type::from_oid);
    let name = match data_type {
        Some(Type::Varchar) if modifier >= 4 => format!("character varying({})", modifier - 4),
        Some(Type::Numeric) if modifier >= 4 => {
            let value = modifier - 4;
            let scale = ((value & 0x7ff) ^ 0x400) - 0x400;
            format!("numeric({},{scale})", (value >> 16) & 0xffff)
        }
        Some(data_type) => data_type.sql_name().into(),
        None if oid == 0 => "-".into(),
        None => "???".into(),
    };
    Ok(Value::Str(name))
}

fn comment(builtin: Builtin, args: &[Value], scope: &Scalars<'_>) -> Result<Value, QueryError> {
    let (oid, class, attribute) = match (builtin, args) {
        (_, [Value::Null, ..] | [_, Value::Null]) => return Ok(Value::Null),
        (Builtin::ObjDescription, [Value::Int(oid)]) => (*oid, None, 0),
        (Builtin::ObjDescription, [Value::Int(oid), Value::Str(class)]) => (
            *oid,
            Some(
                CatalogRelation::lookup("pg_catalog", class).map_or(0, |relation| relation as i64),
            ),
            0,
        ),
        (Builtin::ColDescription, [Value::Int(oid), Value::Int(attribute)]) => {
            (*oid, Some(CatalogRelation::Class as i64), *attribute)
        }
        _ => {
            return Err(QueryError::new(
                "42883",
                "invalid arguments to PostgreSQL description function",
            ))
        }
    };
    let catalog = scope.catalog.ok_or_else(|| {
        QueryError::new(
            "0A000",
            "description function requires PostgreSQL catalog context",
        )
    })?;
    catalog.description(
        oid,
        class,
        attribute,
        &mut scope.materialization.borrow_mut(),
    )
}

fn current_setting(
    args: &[Value],
    connection: Option<&ConnectionInfo>,
) -> Result<Value, QueryError> {
    let (name, missing_ok) = match current_setting_args(args)? {
        Some(parsed) => parsed,
        None => return Ok(Value::Null),
    };
    match setting_value(&name, connection) {
        Some(value) => Ok(Value::Str(value)),
        None if missing_ok => Ok(Value::Null),
        None => Err(QueryError::new(
            "42704",
            format!("unrecognized configuration parameter {name:?}"),
        )),
    }
}

fn current_setting_args(args: &[Value]) -> Result<Option<(String, bool)>, QueryError> {
    let [Value::Str(name), rest @ ..] = args else {
        if matches!(args, [Value::Null, ..]) {
            return Ok(None);
        }
        return Err(QueryError::new(
            "42883",
            "current_setting requires a text argument",
        ));
    };
    let missing_ok = match rest {
        [] => false,
        [Value::Bool(value)] => *value,
        [Value::Null] => return Ok(None),
        _ => {
            return Err(QueryError::new(
                "42883",
                "current_setting requires a boolean second argument",
            ))
        }
    };
    Ok(Some((name.to_ascii_lowercase(), missing_ok)))
}

fn setting_value(name: &str, connection: Option<&ConnectionInfo>) -> Option<String> {
    if let Some(value) = connection_setting(name, connection) {
        return value;
    }
    constant_setting(name)
}

fn connection_setting(name: &str, connection: Option<&ConnectionInfo>) -> Option<Option<String>> {
    Some(match name {
        "port" => connection.map(|info| info.local_addr.port().to_string()),
        "application_name" => {
            Some(connection.map_or_else(String::new, |info| info.application_name.clone()))
        }
        "search_path" => Some(connection.map_or_else(
            || settings::display_path(&settings::default_path()),
            ConnectionInfo::show_search_path,
        )),
        "transaction_read_only" => Some(
            if connection.is_some_and(ConnectionInfo::allows_writes) {
                "off"
            } else {
                "on"
            }
            .into(),
        ),
        _ => return None,
    })
}

fn constant_setting(name: &str) -> Option<String> {
    const SETTINGS: &[(&str, &str)] = &[
        ("server_version", SERVER_VERSION),
        ("server_version_num", "140000"),
        ("client_encoding", "UTF8"),
        ("server_encoding", "UTF8"),
        ("datestyle", "ISO, MDY"),
        ("timezone", "UTC"),
        ("standard_conforming_strings", "on"),
        ("integer_datetimes", "on"),
    ];
    SETTINGS
        .iter()
        .find_map(|(candidate, value)| (*candidate == name).then(|| (*value).to_owned()))
}
