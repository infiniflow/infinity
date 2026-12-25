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
        Builtin::Length => length_value(&args[0])?,
        Builtin::Left => left_value(args, scope)?,
        Builtin::TableIsVisible => match args[0] {
            Value::Null => Value::Null,
            Value::Int(oid) => {
                let catalog = scope.catalog.ok_or_else(|| {
                    QueryError::new(
                        "0A000",
                        "relation visibility requires PostgreSQL catalog context",
                    )
                })?;
                return catalog.relation_visible(
                    oid,
                    connection,
                    &mut scope.materialization.borrow_mut(),
                );
            }
            _ => {
                return Err(QueryError::new(
                    "42883",
                    "pg_table_is_visible requires an OID",
                ))
            }
        },
        Builtin::HasSchemaPrivilege => match args {
            [Value::Null, _] | [_, Value::Null] => Value::Null,
            [schema, Value::Str(privilege)] if privilege.trim().eq_ignore_ascii_case("USAGE") => {
                return schema_usage(schema)
            }
            _ => {
                return Err(QueryError::new(
                    "0A000",
                    "has_schema_privilege supports the schema USAGE check",
                ))
            }
        },
        Builtin::QuoteIdent => quote_ident_value(&args[0], scope)?,
        Builtin::Concat => {
            let mut output = String::new();
            for value in args.iter().filter(|value| !matches!(value, Value::Null)) {
                append_text(&mut output, &pg_text(value), scope)?;
            }
            Value::Str(output)
        }
        Builtin::Format => return format_text(args, scope),
        Builtin::FormatType => return format_type(args),
        Builtin::GetExpr => match args {
            [Value::Null, ..] | [_, Value::Null, ..] | [_, _, Value::Null] => Value::Null,
            [Value::Str(text), Value::Int(_)]
            | [Value::Str(text), Value::Int(_), Value::Bool(_)] => Value::Str(text.clone()),
            _ => return Err(QueryError::new("42883", "invalid pg_get_expr arguments")),
        },
        Builtin::ObjDescription | Builtin::ColDescription => return comment(builtin, args, scope),
        Builtin::Sleep => {
            return Err(QueryError::new(
                "0A000",
                "pg_sleep requires a standalone SELECT projection",
            ))
        }
        Builtin::Coalesce => unreachable!("COALESCE must evaluate only the selected arm"),
    })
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
        let mut specifier = specifier.chars();
        let kind = specifier
            .next()
            .ok_or_else(|| QueryError::new("22023", "unterminated PostgreSQL format specifier"))?;
        remaining = specifier.as_str();
        if kind == '%' {
            append_text(&mut output, "%", scope)?;
            continue;
        }
        if !matches!(kind, 's' | 'I' | 'L') {
            return Err(QueryError::new(
                "0A000",
                "unsupported PostgreSQL format specifier",
            ));
        }
        let value = arguments
            .next()
            .ok_or_else(|| QueryError::new("22023", "too few arguments for format"))?;
        let text = pg_text(value);
        match (kind, value) {
            ('s', _) => append_text(&mut output, &text, scope)?,
            ('I', Value::Null) => {
                return Err(QueryError::new(
                    "22004",
                    "NULL cannot be formatted as an identifier",
                ))
            }
            ('L', Value::Null) => append_text(&mut output, "NULL", scope)?,
            ('I', _) => {
                reserve_row(
                    &mut scope.materialization.borrow_mut(),
                    0,
                    text.len().saturating_mul(2).saturating_add(2),
                )?;
                output.push_str(&quote_identifier(&text));
            }
            ('L', _) => {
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
            }
            _ => unreachable!("format modifier was validated"),
        }
    }
    append_text(&mut output, remaining, scope)?;
    Ok(Value::Str(output))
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
    let [Value::Str(name), rest @ ..] = args else {
        return if matches!(args, [Value::Null, ..]) {
            Ok(Value::Null)
        } else {
            Err(QueryError::new(
                "42883",
                "current_setting requires a text argument",
            ))
        };
    };
    let missing_ok = match rest {
        [] => false,
        [Value::Bool(value)] => *value,
        [Value::Null] => return Ok(Value::Null),
        _ => {
            return Err(QueryError::new(
                "42883",
                "current_setting requires a boolean second argument",
            ))
        }
    };
    let value = match name.to_ascii_lowercase().as_str() {
        "port" => connection.map(|info| info.local_addr.port().to_string()),
        "application_name" => {
            Some(connection.map_or_else(String::new, |info| info.application_name.clone()))
        }
        "search_path" => Some(connection.map_or_else(
            || settings::display_path(&settings::default_path()),
            ConnectionInfo::show_search_path,
        )),
        "server_version" => Some(SERVER_VERSION.to_owned()),
        "server_version_num" => Some("140000".into()),
        "client_encoding" | "server_encoding" => Some("UTF8".into()),
        "datestyle" => Some("ISO, MDY".into()),
        "timezone" => Some("UTC".into()),
        "transaction_read_only" => Some(
            if connection.is_some_and(ConnectionInfo::allows_writes) {
                "off"
            } else {
                "on"
            }
            .into(),
        ),
        "standard_conforming_strings" | "integer_datetimes" => Some("on".into()),
        _ => None,
    };
    match value {
        Some(value) => Ok(Value::Str(value)),
        None if missing_ok => Ok(Value::Null),
        None => Err(QueryError::new(
            "42704",
            format!("unrecognized configuration parameter {name:?}"),
        )),
    }
}
