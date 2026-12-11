// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use parser::postgres::{ast, identifier};
use planner::postgres::relation_name;

use super::QueryError;

pub enum SessionCommand {
    SetSearchPath(Vec<String>),
    ResetSearchPath,
    ShowSearchPath,
}

pub fn session_command(statement: &ast::Statement) -> Result<Option<SessionCommand>, QueryError> {
    use ast::{ContextModifier, Expr, Reset, Set, Statement, Value};

    let command = match statement {
        Statement::Set(Set::SingleAssignment {
            scope,
            hivevar: false,
            variable,
            values,
        }) if relation_name(variable)?.as_slice() == ["search_path"] => {
            if !matches!(scope, None | Some(ContextModifier::Session)) {
                return Err(QueryError::new(
                    "0A000",
                    "search_path must use session scope",
                ));
            }
            if matches!(values.as_slice(), [Expr::Identifier(ident)] if ident.quote_style.is_none() && ident.value.eq_ignore_ascii_case("default"))
            {
                SessionCommand::SetSearchPath(default_path())
            } else {
                let names = values
                    .iter()
                    .map(|value| match value {
                        Expr::Identifier(ident) => Ok(identifier(ident)),
                        Expr::Value(value) => match &value.value {
                            Value::SingleQuotedString(name) => Ok(name.clone()),
                            _ => Err(invalid_path()),
                        },
                        _ => Err(invalid_path()),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                SessionCommand::SetSearchPath(names)
            }
        }
        Statement::Reset(ast::ResetStatement { reset: Reset::ALL }) => {
            SessionCommand::ResetSearchPath
        }
        Statement::Reset(ast::ResetStatement {
            reset: Reset::ConfigurationParameter(name),
        }) if relation_name(name)?.as_slice() == ["search_path"] => SessionCommand::ResetSearchPath,
        Statement::ShowVariable { variable } if matches!(variable.as_slice(), [name] if identifier(name) == "search_path") => {
            SessionCommand::ShowSearchPath
        }
        _ => return Ok(None),
    };
    Ok(Some(command))
}

fn invalid_path() -> QueryError {
    QueryError::new("22023", "search_path must contain schema names")
}

pub(super) fn default_path() -> Vec<String> {
    vec!["$user".to_owned(), "public".to_owned()]
}

pub(super) fn display_path(path: &[String]) -> String {
    path.iter()
        .map(|name| {
            let mut chars = name.chars();
            let bare = name != "default"
                && chars
                    .next()
                    .is_some_and(|ch| ch.is_ascii_lowercase() || ch == '_')
                && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_');
            if bare {
                name.clone()
            } else {
                format!("\"{}\"", name.replace('"', "\"\""))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_path_preserves_the_default_command_and_public_schema() {
        assert_eq!(display_path(&default_path()), r#""$user", public"#);
        assert_eq!(display_path(&["default".into()]), r#""default""#);
    }
}
