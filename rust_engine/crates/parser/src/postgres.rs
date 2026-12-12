// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Syntax accepted by the PostgreSQL front end. Native Infinity SQL keeps its
//! own parser so the existing SDKs retain their syntax and identifier rules.

pub use sqlparser::ast;

/// Parses PostgreSQL SQL with the original parameter placeholders and quoted
/// identifier components available to the binder.
pub fn parse(sql: &str) -> common::Result<Vec<ast::Statement>> {
    use ast::VisitMut;
    let mut statements =
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, sql)
            .map_err(|error| common::Error::Syntax(error.to_string()))?;
    let _ = statements.visit(&mut QualifiedSubscripts);
    Ok(statements)
}

struct QualifiedSubscripts;

impl ast::VisitorMut for QualifiedSubscripts {
    type Break = std::convert::Infallible;

    fn post_visit_expr(&mut self, expr: &mut ast::Expr) -> std::ops::ControlFlow<Self::Break> {
        use ast::{AccessExpr, Expr};
        use std::ops::ControlFlow::Continue;

        // sqlparser leaves the qualifier in the access chain for `a.b[n]`.
        // Use the same compound identifier representation as plain `a.b`.
        let Expr::CompoundFieldAccess { root, access_chain } = expr else {
            return Continue(());
        };
        let Expr::Identifier(first) = root.as_ref() else {
            return Continue(());
        };
        let mut parts = vec![first.clone()];
        parts.extend(access_chain.iter().map_while(|access| match access {
            AccessExpr::Dot(Expr::Identifier(part)) => Some(part.clone()),
            _ => None,
        }));
        let prefix = parts.len() - 1;
        if prefix > 0 && matches!(access_chain.get(prefix), Some(AccessExpr::Subscript(_))) {
            **root = Expr::CompoundIdentifier(parts);
            access_chain.drain(..prefix);
        }
        Continue(())
    }
}

/// Parses the qualified identifier accepted by PostgreSQL object-name types.
pub fn parse_object_name(text: &str) -> common::Result<ast::ObjectName> {
    use sqlparser::{dialect::PostgreSqlDialect, parser::Parser, tokenizer::Token};
    let mut parser = Parser::new(&PostgreSqlDialect {})
        .try_with_sql(text)
        .map_err(|error| common::Error::Syntax(error.to_string()))?;
    let name = parser
        .parse_object_name(false)
        .map_err(|error| common::Error::Syntax(error.to_string()))?;
    if parser.peek_token().token != Token::EOF {
        return Err(common::Error::Syntax(
            "trailing input in PostgreSQL object name".into(),
        ));
    }
    Ok(name)
}

pub fn quote_identifier(name: &str) -> String {
    let mut bytes = name.bytes();
    if bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        && sqlparser::keywords::ALL_KEYWORDS
            .binary_search(&name.to_ascii_uppercase().as_str())
            .is_err()
    {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

pub fn untyped_string(mut expression: &ast::Expr) -> Option<&str> {
    while let ast::Expr::Nested(inner) = expression {
        expression = inner;
    }
    let ast::Expr::Value(value) = expression else {
        return None;
    };
    match &value.value {
        ast::Value::SingleQuotedString(text)
        | ast::Value::EscapedStringLiteral(text)
        | ast::Value::UnicodeStringLiteral(text) => Some(text),
        ast::Value::DollarQuotedString(text) => Some(&text.value),
        _ => None,
    }
}

pub fn parse_boolean(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "1" | "t" | "tr" | "tru" | "true" | "y" | "ye" | "yes" | "on" => Some(true),
        "0" | "f" | "fa" | "fal" | "fals" | "false" | "n" | "no" | "of" | "off" => Some(false),
        _ => None,
    }
}

/// PostgreSQL folds unquoted identifiers to lower case and preserves quoted names.
pub fn identifier(ident: &ast::Ident) -> String {
    match ident.quote_style {
        Some(_) => ident.value.clone(),
        None => ident.value.to_ascii_lowercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_parser_keeps_parameter_positions_and_identifier_quoting() {
        let sql = "SELECT $1::int4 AS \"Mixed Case\", $10 AS Other";
        let parsed = parse(sql).unwrap();
        let [ast::Statement::Query(query)] = parsed.as_slice() else {
            panic!("expected a SELECT");
        };
        let ast::SetExpr::Select(select) = query.body.as_ref() else {
            panic!("expected a projection");
        };
        let [ast::SelectItem::ExprWithAlias {
            expr: first,
            alias: mixed,
        }, ast::SelectItem::ExprWithAlias {
            expr: second,
            alias: other,
        }] = &select.projection[..]
        else {
            panic!("expected two aliases");
        };
        assert_eq!(identifier(mixed), "Mixed Case");
        assert_eq!(identifier(other), "other");
        assert_eq!(first.to_string(), "$1::INT4");
        assert_eq!(second.to_string(), "$10");
    }
}
