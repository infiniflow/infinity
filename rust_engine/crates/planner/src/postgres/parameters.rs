// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::ops::ControlFlow;

use common::{Error, Result};
use parser::postgres::ast::{self, Expr, SelectItem, Statement, Value};

use super::{describe_type, describe_with_known_parameters, relation_name, Relation, Type};

/// Resolves Parse's explicit OIDs and infers unspecified parameter types from
/// the expression tree and the declared schemas visible to the binder.
pub fn parameter_types(
    statement: &Statement,
    oids: &[u32],
    relations: &[Relation],
) -> Result<Vec<Type>> {
    let mut types: Vec<Option<Type>> = oids
        .iter()
        .map(|&oid| {
            if oid == 0 {
                return Ok(None);
            }
            Type::from_oid(oid).map(Some).ok_or_else(|| {
                Error::NotSupport(format!("unsupported PostgreSQL parameter OID {oid}"))
            })
        })
        .collect::<Result<_>>()?;

    let walked = ast::visit_expressions(statement, |expr| {
        match infer_expression(&mut types, expr, relations) {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => ControlFlow::Break(error),
        }
    });
    if let ControlFlow::Break(error) = walked {
        return Err(error);
    }
    match statement {
        Statement::Query(query) => {
            if let Some(ast::LimitClause::LimitOffset { limit, offset, .. }) = &query.limit_clause {
                if let Some(limit) = limit {
                    give_hint(&mut types, limit, Type::Int8)?;
                }
                if let Some(offset) = offset {
                    give_hint(&mut types, &offset.value, Type::Int8)?;
                }
            }
            if let ast::SetExpr::Select(select) = query.body.as_ref() {
                if let Some(predicate) = &select.selection {
                    give_hint(&mut types, predicate, Type::Bool)?;
                }
                for item in &select.projection {
                    match item {
                        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                            give_hint(&mut types, expr, Type::Text)?;
                        }
                        _ => {}
                    }
                }
            }
        }
        Statement::Insert(insert) => {
            if let (Some(relation), Some(source)) = (relations.first(), &insert.source) {
                if let ast::SetExpr::Values(values) = source.body.as_ref() {
                    let targets = if insert.columns.is_empty() {
                        relation.columns.iter().collect::<Vec<_>>()
                    } else {
                        insert
                            .columns
                            .iter()
                            .map(|column| {
                                let name = relation_name(column)?;
                                relation
                                    .columns
                                    .iter()
                                    .find(|c| name.as_slice() == [c.name.as_str()])
                                    .ok_or_else(|| Error::NotFound(format!("column {column}")))
                            })
                            .collect::<Result<Vec<_>>>()?
                    };
                    for row in &values.rows {
                        for (expr, column) in row.iter().zip(&targets) {
                            give_hint(&mut types, expr, column.data_type)?;
                        }
                    }
                }
            }
        }
        Statement::Update(update) => {
            if let [relation] = relations {
                for assignment in &update.assignments {
                    let ast::AssignmentTarget::ColumnName(name) = &assignment.target else {
                        continue;
                    };
                    let path = relation_name(name)?;
                    if let Some(column) = relation
                        .columns
                        .iter()
                        .find(|column| path.as_slice() == [column.name.as_str()])
                    {
                        give_hint(&mut types, &assignment.value, column.data_type)?;
                    }
                }
            }
        }
        _ => {}
    }

    types
        .into_iter()
        .enumerate()
        .map(|(index, data_type)| {
            data_type.ok_or_else(|| Error::SqlState {
                code: "42P18",
                message: format!("could not determine data type of parameter ${}", index + 1),
            })
        })
        .collect()
}

fn infer_expression(
    types: &mut Vec<Option<Type>>,
    expr: &Expr,
    relations: &[Relation],
) -> Result<()> {
    if let Some(index) = parameter_index(expr)? {
        if types.len() <= index {
            types.resize(index + 1, None);
        }
    }
    match expr {
        Expr::Function(function) => {
            if let Ok((builtin, arguments)) = super::scalar_function(function) {
                for (index, arg) in arguments.into_iter().enumerate() {
                    if let Some(data_type) = builtin.parameter_type(index) {
                        give_hint(types, arg, data_type)?;
                    }
                }
            }
        }
        Expr::Cast {
            expr, data_type, ..
        } => {
            if let Some(index) = parameter_index(expr)? {
                if parameter_needs_type(types, index) {
                    give_hint(types, expr, describe_type(data_type, "", true)?.data_type)?;
                }
            } else if let Expr::Array(array) = expr.as_ref() {
                let target = describe_type(data_type, "", false)?;
                if let Some(element) = target.data_type.array_element() {
                    for item in &array.elem {
                        give_hint(types, item, element)?;
                    }
                }
            }
        }
        Expr::AnyOp { left, right, .. } => {
            if let Some(index) = parameter_index(right)? {
                if parameter_needs_type(types, index) {
                    if let Some(data_type) = known_type(types, left, relations) {
                        let element = match data_type {
                            Type::Varchar => Type::Text,
                            data_type => data_type,
                        };
                        if let Some(array) = element.array_type() {
                            give_hint(types, right, array)?;
                        }
                    }
                }
            }
        }
        Expr::BinaryOp { left, op, right } => {
            use ast::BinaryOperator as Op;
            match op {
                Op::And | Op::Or => {
                    give_hint(types, left, Type::Bool)?;
                    give_hint(types, right, Type::Bool)?;
                }
                Op::StringConcat => {
                    give_hint(types, left, Type::Text)?;
                    give_hint(types, right, Type::Text)?;
                }
                Op::Eq
                | Op::NotEq
                | Op::Gt
                | Op::GtEq
                | Op::Lt
                | Op::LtEq
                | Op::Plus
                | Op::Minus
                | Op::Multiply
                | Op::Divide
                | Op::Modulo => {
                    infer_from_peer(types, left, right, relations)?;
                    infer_from_peer(types, right, left, relations)?;
                }
                _ => {}
            }
        }
        _ => {}
    }
    Ok(())
}

fn parameter_needs_type(types: &[Option<Type>], index: usize) -> bool {
    types.get(index).copied().flatten().is_none()
}

fn infer_from_peer(
    types: &mut Vec<Option<Type>>,
    expr: &Expr,
    peer: &Expr,
    relations: &[Relation],
) -> Result<()> {
    if let Some(index) = parameter_index(expr)? {
        if parameter_needs_type(types, index) {
            if let Some(peer_type) = known_type(types, peer, relations) {
                // PostgreSQL's string operators resolve an untyped operand
                // against VARCHAR as TEXT. INSERT still uses the target type.
                let data_type = match peer_type {
                    Type::Varchar => Type::Text,
                    data_type => data_type,
                };
                give_hint(types, expr, data_type)?;
            }
        }
    }
    Ok(())
}

fn known_type(types: &[Option<Type>], expression: &Expr, relations: &[Relation]) -> Option<Type> {
    describe_with_known_parameters(expression, relations, types)
        .ok()
        .map(|column| column.data_type)
}

fn give_hint(types: &mut Vec<Option<Type>>, expr: &Expr, data_type: Type) -> Result<()> {
    if let Some(index) = parameter_index(expr)? {
        if types.len() <= index {
            types.resize(index + 1, None);
        }
        types[index].get_or_insert(data_type);
    }
    Ok(())
}

fn parameter_index(expr: &Expr) -> Result<Option<usize>> {
    match expr {
        Expr::Nested(expr) => parameter_index(expr),
        Expr::Value(ast::ValueWithSpan {
            value: Value::Placeholder(slot),
            ..
        }) => {
            let index = slot
                .strip_prefix('$')
                .and_then(|slot| slot.parse::<u16>().ok())
                .and_then(|slot| slot.checked_sub(1))
                .map(usize::from)
                .ok_or_else(|| Error::Invalid(format!("invalid PostgreSQL parameter {slot}")))?;
            Ok(Some(index))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::ResultColumn;

    #[test]
    fn postgres_infers_separate_parameter_slots() {
        let statements = parser::postgres::parse("SELECT $1::int4, $10::text, $3;").unwrap();
        let mut oids = vec![Type::Bool.oid(); 10];
        oids[0] = 0;
        oids[2] = 0;
        oids[9] = 0;
        let result = parameter_types(&statements[0], &oids, &[]).unwrap();
        assert_eq!(
            (result[0], result[2], result[9]),
            (Type::Int4, Type::Text, Type::Text)
        );
        assert_eq!(result[1], Type::Bool);
        assert!(parameter_types(&statements[0], &[], &[]).is_err());
        let invalid = parser::postgres::parse("SELECT $65536").unwrap();
        assert!(parameter_types(&invalid[0], &[], &[]).is_err());
    }

    #[test]
    fn postgres_infers_parameters_from_declared_columns() {
        let relations = [Relation {
            scope_depth: 0,
            name: vec!["rows".into()],
            columns: vec![
                ResultColumn::expression("id", Type::Int8, false),
                ResultColumn::expression("note", Type::Varchar, true),
            ],
        }];
        for (sql, string_type) in [
            ("SELECT * FROM rows WHERE id = $1 AND note = $2", Type::Text),
            ("INSERT INTO rows (id, note) VALUES ($1, $2)", Type::Varchar),
        ] {
            let statements = parser::postgres::parse(sql).unwrap();
            assert_eq!(
                parameter_types(&statements[0], &[], &relations).unwrap(),
                [Type::Int8, string_type]
            );
        }
    }
}
