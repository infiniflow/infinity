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
    give_statement_hints(&mut types, statement, relations)?;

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

fn give_statement_hints(
    types: &mut Vec<Option<Type>>,
    statement: &Statement,
    relations: &[Relation],
) -> Result<()> {
    match statement {
        Statement::Query(query) => give_query_hints(types, query),
        Statement::Insert(insert) => give_insert_hints(types, insert, relations),
        Statement::Update(update) => give_update_hints(types, update, relations),
        _ => Ok(()),
    }
}

fn give_query_hints(types: &mut Vec<Option<Type>>, query: &ast::Query) -> Result<()> {
    if let Some(ast::LimitClause::LimitOffset { limit, offset, .. }) = &query.limit_clause {
        if let Some(limit) = limit {
            give_hint(types, limit, Type::Int8)?;
        }
        if let Some(offset) = offset {
            give_hint(types, &offset.value, Type::Int8)?;
        }
    }
    if let ast::SetExpr::Select(select) = query.body.as_ref() {
        if let Some(predicate) = &select.selection {
            give_hint(types, predicate, Type::Bool)?;
        }
        give_projection_hints(types, &select.projection)?;
    }
    Ok(())
}

fn give_projection_hints(types: &mut Vec<Option<Type>>, items: &[SelectItem]) -> Result<()> {
    for item in items {
        match item {
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                give_hint(types, expr, Type::Text)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn give_insert_hints(
    types: &mut Vec<Option<Type>>,
    insert: &ast::Insert,
    relations: &[Relation],
) -> Result<()> {
    let (Some(relation), Some(source)) = (relations.first(), &insert.source) else {
        return Ok(());
    };
    let ast::SetExpr::Values(values) = source.body.as_ref() else {
        return Ok(());
    };
    let targets = insert_targets(insert, relation)?;
    for row in &values.rows {
        for (expr, column) in row.iter().zip(&targets) {
            give_hint(types, expr, column.data_type)?;
        }
    }
    Ok(())
}

fn insert_targets<'a>(
    insert: &ast::Insert,
    relation: &'a Relation,
) -> Result<Vec<&'a super::ResultColumn>> {
    if insert.columns.is_empty() {
        return Ok(relation.columns.iter().collect());
    }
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
        .collect()
}

fn give_update_hints(
    types: &mut Vec<Option<Type>>,
    update: &ast::Update,
    relations: &[Relation],
) -> Result<()> {
    let [relation] = relations else {
        return Ok(());
    };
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
            give_hint(types, &assignment.value, column.data_type)?;
        }
    }
    Ok(())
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
        Expr::Function(function) => infer_function(types, function)?,
        Expr::Cast {
            expr, data_type, ..
        } => infer_cast(types, expr, data_type)?,
        Expr::AnyOp { left, right, .. } => infer_any_op(types, left, right, relations)?,
        Expr::BinaryOp { left, op, right } => infer_binary_op(types, left, op, right, relations)?,
        _ => {}
    }
    Ok(())
}

fn infer_function(types: &mut Vec<Option<Type>>, function: &ast::Function) -> Result<()> {
    if let Ok((builtin, arguments)) = super::scalar_function(function) {
        for (index, arg) in arguments.into_iter().enumerate() {
            if let Some(data_type) = builtin.parameter_type(index) {
                give_hint(types, arg, data_type)?;
            }
        }
    }
    Ok(())
}

fn infer_cast(types: &mut Vec<Option<Type>>, expr: &Expr, data_type: &ast::DataType) -> Result<()> {
    if let Some(index) = parameter_index(expr)? {
        if parameter_needs_type(types, index) {
            give_hint(types, expr, describe_type(data_type, "", true)?.data_type)?;
        }
    } else if let Expr::Array(array) = expr {
        let target = describe_type(data_type, "", false)?;
        if let Some(element) = target.data_type.array_element() {
            for item in &array.elem {
                give_hint(types, item, element)?;
            }
        }
    }
    Ok(())
}

fn infer_any_op(
    types: &mut Vec<Option<Type>>,
    left: &Expr,
    right: &Expr,
    relations: &[Relation],
) -> Result<()> {
    let Some(index) = parameter_index(right)? else {
        return Ok(());
    };
    if !parameter_needs_type(types, index) {
        return Ok(());
    }
    let Some(data_type) = known_type(types, left, relations) else {
        return Ok(());
    };
    let element = match data_type {
        Type::Varchar => Type::Text,
        data_type => data_type,
    };
    if let Some(array) = element.array_type() {
        give_hint(types, right, array)?;
    }
    Ok(())
}

fn infer_binary_op(
    types: &mut Vec<Option<Type>>,
    left: &Expr,
    op: &ast::BinaryOperator,
    right: &Expr,
    relations: &[Relation],
) -> Result<()> {
    use ast::BinaryOperator as Op;
    match op {
        Op::And | Op::Or => give_bool_operand_hints(types, left, right),
        Op::StringConcat => give_text_operand_hints(types, left, right),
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
            infer_from_peer(types, right, left, relations)
        }
        _ => Ok(()),
    }
}

fn give_bool_operand_hints(types: &mut Vec<Option<Type>>, left: &Expr, right: &Expr) -> Result<()> {
    give_hint(types, left, Type::Bool)?;
    give_hint(types, right, Type::Bool)
}

fn give_text_operand_hints(types: &mut Vec<Option<Type>>, left: &Expr, right: &Expr) -> Result<()> {
    give_hint(types, left, Type::Text)?;
    give_hint(types, right, Type::Text)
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
#[path = "parameters_tests_ut.rs"]
mod tests;
