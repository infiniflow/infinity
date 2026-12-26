// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::ops::ControlFlow;
use std::{borrow::Cow, cell::RefCell, cmp::Ordering};

use expression::Value;
use parser::postgres::ast::{self, BinaryOperator as Op, Expr, UnaryOperator};
use parser::postgres::untyped_string;
use planner::postgres::{
    column_position, describe_expression_with, describe_type, scalar_function, Builtin, Relation,
};

use super::catalog::CatalogSnapshot;
use super::materialization::{limit_error, Materialization};
use super::{
    functions, parameters::decode_text, parse_inet, ConnectionInfo, QueryError, ResultColumn, Type,
};

pub(super) struct Scalars<'a> {
    pub relations: &'a [Relation],
    pub row: Option<&'a [&'a [Value]]>,
    pub parameter_types: &'a [Type],
    pub parameters: &'a [Value],
    pub database: &'a str,
    pub connection: Option<&'a ConnectionInfo>,
    pub catalog: Option<&'a CatalogSnapshot<'a>>,
    pub materialization: &'a RefCell<Materialization>,
}

impl Scalars<'_> {
    pub fn describe(&self, expr: &Expr) -> Result<ResultColumn, QueryError> {
        Ok(describe_expression_with(
            expr,
            self.relations,
            self.parameter_types,
            &|query| super::exists::describe_scalar(query, self).map_err(Into::into),
        )?)
    }

    pub fn describe_checked(&self, expr: &Expr) -> Result<ResultColumn, QueryError> {
        use ast::Visit;
        let column = self.describe(expr)?;
        if let ControlFlow::Break(error) = expr.visit(&mut LiteralCoercions {
            scalars: self,
            subqueries: 0,
        }) {
            return Err(error);
        }
        Ok(column)
    }

    fn check_literal_coercions(&self, expr: &Expr) -> Result<(), QueryError> {
        match expr {
            Expr::InList { expr, list, .. } => {
                return self.check_numeric_literals(expr, list.iter());
            }
            Expr::Case {
                operand: Some(operand),
                conditions,
                ..
            } => {
                return self.check_numeric_literals(
                    operand,
                    conditions.iter().map(|when| &when.condition),
                );
            }
            _ => {}
        }
        let Expr::Function(call) = expr else {
            return Ok(());
        };
        let Ok((Builtin::Coalesce, arguments)) = scalar_function(call) else {
            return Ok(());
        };
        let mut literals = arguments.into_iter().filter_map(untyped_string).peekable();
        if literals.peek().is_none() {
            return Ok(());
        }
        let target = self.describe(expr)?;
        for text in literals {
            self.reserve_text(text.len())?;
            cast(Value::Str(text.to_owned()), Type::Text, &target)?;
        }
        Ok(())
    }

    fn check_numeric_literals<'a>(
        &self,
        operand: &Expr,
        comparisons: impl Iterator<Item = &'a Expr>,
    ) -> Result<(), QueryError> {
        let mut literals = comparisons.filter_map(untyped_string).peekable();
        if literals.peek().is_some() && self.describe(operand)?.data_type == Type::Numeric {
            for literal in literals {
                self.reserve_text(literal.len())?;
                super::numeric::validate_text(literal)?;
            }
        }
        Ok(())
    }

    fn reserve_text(&self, bytes: usize) -> Result<(), QueryError> {
        // The lowered statement and its compiled row expression both own their
        // constants. Reserve for those copies along with the eventual output.
        self.materialization
            .borrow_mut()
            .charge(bytes.saturating_mul(8))
            .ok_or_else(|| limit_error().into())
    }

    /// Folds row-independent expressions during lowering or evaluates them
    /// against the current row of a virtual relation.
    pub fn constant(&self, expr: &Expr) -> Result<Option<Value>, QueryError> {
        match expr {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => self.constant_column(expr),
            Expr::Nested(expr) => self.constant(expr),
            Expr::Function(function) => self.constant_function(expr, function),
            Expr::Value(value) => self.constant_value(expr, value),
            Expr::Cast { .. } | Expr::Array(_) | Expr::TypedString(_) => {
                self.constant_cast_like(expr)
            }
            Expr::IsNull(inner) | Expr::IsNotNull(inner) => self.constant_is_null(expr, inner),
            Expr::Exists { .. } | Expr::Subquery(_) => self.constant_subquery(expr),
            Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => self.constant_case(expr, operand, conditions, else_result),
            Expr::InList {
                expr: inner,
                list,
                negated,
            } => self.constant_in_list(expr, inner, list, *negated),
            Expr::Like {
                expr: input,
                pattern,
                negated,
                escape_char,
                any: false,
            }
            | Expr::ILike {
                expr: input,
                pattern,
                negated,
                escape_char,
                any: false,
            } => self.constant_like(expr, input, pattern, *negated, escape_char),
            Expr::CompoundFieldAccess { root, access_chain } => {
                self.constant_compound_field(expr, root, access_chain)
            }
            Expr::AnyOp {
                left,
                compare_op,
                right,
                ..
            } => self.constant_any_op(expr, left, compare_op, right),
            Expr::UnaryOp { .. } | Expr::BinaryOp { .. } => self.constant_unary_binary(expr),
            _ => Ok(None),
        }
    }

    fn constant_column(&self, expr: &Expr) -> Result<Option<Value>, QueryError> {
        match expr {
            Expr::Identifier(part) => self.column_value(std::slice::from_ref(part)),
            Expr::CompoundIdentifier(parts) => self.column_value(parts),
            _ => Ok(None),
        }
    }

    fn constant_function(
        &self,
        expr: &Expr,
        function: &ast::Function,
    ) -> Result<Option<Value>, QueryError> {
        let (builtin, args) = scalar_function(function)?;
        if builtin == Builtin::Coalesce {
            let target = self.describe(expr)?;
            for arg in args {
                let Some(value) = self.constant(arg)? else {
                    return Ok(None);
                };
                if !matches!(value, Value::Null) {
                    return cast(value, self.describe(arg)?.data_type, &target).map(Some);
                }
            }
            return Ok(Some(Value::Null));
        }
        let mut values = Vec::with_capacity(args.len());
        for (index, arg) in args.into_iter().enumerate() {
            let Some(mut value) = self.constant(arg)? else {
                return Ok(None);
            };
            if let Some(data_type) = builtin.argument_type(index) {
                let source = self.describe(arg)?.data_type;
                value = cast(
                    value,
                    source,
                    &ResultColumn::expression("", data_type, true),
                )?;
            }
            values.push(value);
        }
        let value = functions::evaluate(builtin, &values, self)?;
        Ok(Some(value))
    }

    fn constant_value(
        &self,
        expr: &Expr,
        value: &ast::ValueWithSpan,
    ) -> Result<Option<Value>, QueryError> {
        let value = match &value.value {
            ast::Value::Null => Value::Null,
            ast::Value::Boolean(value) => Value::Bool(*value),
            ast::Value::Number(value, _) => {
                if let Ok(value) = value.parse::<i64>() {
                    Value::Int(value)
                } else {
                    self.reserve_text(value.len())?;
                    super::numeric::validate_literal(value)?;
                    Value::Str(value.clone())
                }
            }
            ast::Value::SingleQuotedString(value)
            | ast::Value::EscapedStringLiteral(value)
            | ast::Value::UnicodeStringLiteral(value) => {
                self.reserve_text(value.len())?;
                Value::Str(value.clone())
            }
            ast::Value::DollarQuotedString(value) => {
                self.reserve_text(value.value.len())?;
                Value::Str(value.value.clone())
            }
            ast::Value::Placeholder(slot) => return self.constant_placeholder(expr, slot),
            _ => return Ok(None),
        };
        Ok(Some(value))
    }

    fn constant_placeholder(&self, expr: &Expr, slot: &str) -> Result<Option<Value>, QueryError> {
        let index = slot
            .strip_prefix('$')
            .and_then(|index| index.parse::<usize>().ok())
            .and_then(|index| index.checked_sub(1));
        let value = index
            .and_then(|index| self.parameters.get(index))
            .ok_or_else(|| QueryError::new("42P02", format!("there is no parameter {slot}")))?;
        if let Value::Str(value) = value {
            self.reserve_text(value.len())?;
        }
        if self.describe(expr)?.data_type == Type::Regclass {
            return self
                .cast_value(
                    value.clone(),
                    Type::Regclass,
                    &ResultColumn::expression("", Type::Regclass, true),
                )
                .map(Some);
        }
        Ok(Some(value.clone()))
    }

    fn constant_cast_like(&self, expr: &Expr) -> Result<Option<Value>, QueryError> {
        match expr {
            Expr::Cast {
                expr: inner,
                data_type,
                ..
            } => self.constant_cast(inner, data_type),
            Expr::Array(array) => self.construct_array(array, self.describe(expr)?.data_type),
            Expr::TypedString(value) => self.constant_typed_string(value),
            _ => Ok(None),
        }
    }

    fn constant_cast(
        &self,
        inner: &Expr,
        data_type: &ast::DataType,
    ) -> Result<Option<Value>, QueryError> {
        let target = describe_type(data_type, "", true)?;
        if let Expr::Array(array) = inner {
            if target.data_type != Type::Int2Vector && target.data_type.array_element().is_some() {
                return self.construct_array(array, target.data_type);
            }
        }
        let Some(value) = self.constant(inner)? else {
            return Ok(None);
        };
        let source = self.describe(inner)?.data_type;
        let value = self.cast_value(value, source, &target)?;
        Ok(Some(value))
    }

    fn constant_typed_string(&self, value: &ast::TypedString) -> Result<Option<Value>, QueryError> {
        let target = describe_type(&value.data_type, "", false)?;
        let ast::Value::SingleQuotedString(text) = &value.value.value else {
            return Ok(None);
        };
        self.reserve_text(text.len())?;
        let value = self.cast_value(Value::Str(text.clone()), Type::Text, &target)?;
        Ok(Some(value))
    }

    fn constant_is_null(&self, expr: &Expr, inner: &Expr) -> Result<Option<Value>, QueryError> {
        let Some(value) = self.constant(inner)? else {
            return Ok(None);
        };
        Ok(Some(Value::Bool(
            matches!(value, Value::Null) == matches!(expr, Expr::IsNull(_)),
        )))
    }

    fn constant_subquery(&self, expr: &Expr) -> Result<Option<Value>, QueryError> {
        if self.row.is_none() {
            return Ok(None);
        }
        match expr {
            Expr::Exists { subquery, negated } => Ok(Some(Value::Bool(
                super::exists::evaluate(subquery, self)? != *negated,
            ))),
            Expr::Subquery(query) => Ok(Some(super::exists::evaluate_scalar(query, self)?)),
            _ => Ok(None),
        }
    }

    fn constant_case(
        &self,
        expr: &Expr,
        operand: &Option<Box<Expr>>,
        conditions: &[ast::CaseWhen],
        else_result: &Option<Box<Expr>>,
    ) -> Result<Option<Value>, QueryError> {
        let operand = match operand {
            Some(operand) => {
                let Some(value) = self.constant(operand)? else {
                    return Ok(None);
                };
                Some((value, self.describe(operand)?.data_type))
            }
            None => None,
        };
        let Some(selected) = self.constant_case_selected(&operand, conditions)? else {
            return Ok(None);
        };
        let selected = selected.or(else_result.as_deref());
        let Some(selected) = selected else {
            return Ok(Some(Value::Null));
        };
        let Some(value) = self.constant(selected)? else {
            return Ok(None);
        };
        let value = cast(
            value,
            self.describe(selected)?.data_type,
            &self.describe(expr)?,
        )?;
        Ok(Some(value))
    }

    fn constant_case_selected<'a>(
        &self,
        operand: &Option<(Value, Type)>,
        conditions: &'a [ast::CaseWhen],
    ) -> Result<Option<Option<&'a Expr>>, QueryError> {
        for when in conditions {
            let Some(mut condition) = self.constant(&when.condition)? else {
                return Ok(None);
            };
            if let Some((operand, data_type)) = operand {
                condition = compare_with_literals(
                    (operand, *data_type, false),
                    (
                        &condition,
                        self.describe(&when.condition)?.data_type,
                        untyped_string(&when.condition).is_some(),
                    ),
                    &Op::Eq,
                )?;
            }
            if condition == Value::Bool(true) {
                return Ok(Some(Some(&when.result)));
            }
        }
        Ok(Some(None))
    }

    fn constant_in_list(
        &self,
        _expr: &Expr,
        expr: &Expr,
        list: &[Expr],
        negated: bool,
    ) -> Result<Option<Value>, QueryError> {
        let Some(value) = self.constant(expr)? else {
            return Ok(None);
        };
        let data_type = self.describe(expr)?.data_type;
        let untyped = untyped_string(expr).is_some();
        let mut result = Value::Bool(negated);
        for item in list {
            let Some(other) = self.constant(item)? else {
                return Ok(None);
            };
            match compare_with_literals(
                (&value, data_type, untyped),
                (
                    &other,
                    self.describe(item)?.data_type,
                    untyped_string(item).is_some(),
                ),
                &Op::Eq,
            )? {
                Value::Bool(true) => return Ok(Some(Value::Bool(!negated))),
                Value::Null => result = Value::Null,
                _ => {}
            }
        }
        Ok(Some(result))
    }

    fn constant_like(
        &self,
        expr: &Expr,
        input: &Expr,
        pattern: &Expr,
        negated: bool,
        escape_char: &Option<ast::ValueWithSpan>,
    ) -> Result<Option<Value>, QueryError> {
        let (Some(input), Some(pattern)) = (self.constant(input)?, self.constant(pattern)?) else {
            return Ok(None);
        };
        let value = match (input, pattern) {
            (Value::Null, _) | (_, Value::Null) => Value::Null,
            (Value::Str(input), Value::Str(pattern)) => {
                let matched = self.like_match_bool(
                    &input,
                    &pattern,
                    escape_char,
                    matches!(expr, Expr::ILike { .. }),
                    negated,
                )?;
                Value::Bool(matched)
            }
            _ => return Err(QueryError::new("42883", "LIKE requires string operands")),
        };
        Ok(Some(value))
    }

    fn like_match_bool(
        &self,
        input: &str,
        pattern: &str,
        escape_char: &Option<ast::ValueWithSpan>,
        insensitive: bool,
        negated: bool,
    ) -> Result<bool, QueryError> {
        let escape = like_escape(escape_char.as_ref())?;
        if insensitive {
            self.reserve_text(input.len().saturating_add(pattern.len()).saturating_mul(4))?;
        }
        if let Some(literal) = expression::LiteralLike::parse(pattern, escape) {
            let matched = if insensitive {
                literal.matches_case_insensitive(input)
            } else {
                literal.matches(input)
            };
            return Ok(matched != negated);
        }
        let expansion = if insensitive { 3 } else { 1 };
        let input_size = input.chars().count() + 1;
        let pattern_size = pattern.chars().count().saturating_mul(expansion) + 1;
        let work = input_size
            .saturating_mul(expansion)
            .saturating_mul(pattern_size.saturating_add(size_of::<Vec<bool>>()));
        self.materialization
            .borrow_mut()
            .charge(work)
            .ok_or_else(limit_error)?;
        Ok(expression::like_match_pattern(input, pattern, escape, insensitive) != negated)
    }

    fn constant_compound_field(
        &self,
        expr: &Expr,
        root: &Expr,
        access_chain: &[ast::AccessExpr],
    ) -> Result<Option<Value>, QueryError> {
        let [ast::AccessExpr::Subscript(ast::Subscript::Index { index })] = access_chain else {
            return Ok(None);
        };
        let (Some(array), Some(index)) = (self.constant(root)?, self.constant(index)?) else {
            return Ok(None);
        };
        let value = self.constant_subscript_result(expr, root, array, index)?;
        Ok(Some(value))
    }

    fn constant_subscript_result(
        &self,
        expr: &Expr,
        root: &Expr,
        array: Value,
        index: Value,
    ) -> Result<Value, QueryError> {
        match (array, index) {
            (Value::Str(array), Value::Int(index)) => {
                let element = self.describe(expr)?.data_type;
                let array_type = self.describe(root)?.data_type;
                let mut result = Value::Null;
                super::visit_array(&array, array_type, |position, value| {
                    if i64::from(position) == index {
                        if let Some(value) = value {
                            result = decode_text(element, value.as_bytes())?;
                        }
                    }
                    Ok(())
                })?;
                Ok(result)
            }
            (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
            _ => Err(QueryError::new(
                "42804",
                "PostgreSQL subscript requires an array and an integer",
            )),
        }
    }

    fn constant_any_op(
        &self,
        _expr: &Expr,
        left: &Expr,
        compare_op: &Op,
        right: &Expr,
    ) -> Result<Option<Value>, QueryError> {
        let (Some(left_value), Some(right_value)) = (self.constant(left)?, self.constant(right)?)
        else {
            return Ok(None);
        };
        let Some(array) = (match right_value {
            Value::Null => return Ok(Some(Value::Null)),
            Value::Str(array) => array,
            _ => return Err(QueryError::new("42804", "ANY requires an array")),
        })
        .into() else {
            return Ok(None);
        };
        let type_array = self.describe(right)?.data_type;
        let left_type = self.describe(left)?.data_type;
        let element = type_array
            .array_element()
            .ok_or_else(|| QueryError::new("42804", "ANY requires an array"))?;
        let value = self.any_array_result(
            &array,
            type_array,
            element,
            &left_value,
            left_type,
            compare_op,
        )?;
        Ok(Some(value))
    }

    fn any_array_result(
        &self,
        array: &str,
        array_type: Type,
        element: Type,
        left_value: &Value,
        left_type: Type,
        compare_op: &Op,
    ) -> Result<Value, QueryError> {
        let mut output = Value::Bool(false);
        super::visit_array(array, array_type, |_, value| {
            if output == Value::Bool(true) {
                return Ok(());
            }
            let value = match value {
                Some(value) => decode_text(element, value.as_bytes())?,
                None => Value::Null,
            };
            match compare_typed(left_value, left_type, &value, element, compare_op)? {
                Value::Bool(true) => output = Value::Bool(true),
                Value::Null => output = Value::Null,
                _ => {}
            }
            Ok(())
        })?;
        Ok(output)
    }

    fn constant_unary_binary(&self, expr: &Expr) -> Result<Option<Value>, QueryError> {
        match expr {
            Expr::UnaryOp { op, expr: inner } => self.constant_unary(expr, op, inner),
            Expr::BinaryOp { left, op, right } => self.constant_binary(expr, left, op, right),
            _ => Ok(None),
        }
    }

    fn constant_unary(
        &self,
        expr: &Expr,
        op: &UnaryOperator,
        inner: &Expr,
    ) -> Result<Option<Value>, QueryError> {
        if matches!(op, UnaryOperator::Minus) {
            if let Some(value) = self.constant_negative_number_literal(inner)? {
                return Ok(Some(value));
            }
        }
        let Some(value) = self.constant(inner)? else {
            return Ok(None);
        };
        let value = match (op, value) {
            (_, Value::Null) => Value::Null,
            (UnaryOperator::Plus | UnaryOperator::Minus, Value::Str(value))
                if self.describe(inner)?.data_type == Type::Numeric =>
            {
                if matches!(op, UnaryOperator::Minus) {
                    Value::Str(super::numeric::negate(&value, |bytes| {
                        self.reserve_text(bytes)
                    })?)
                } else {
                    Value::Str(value)
                }
            }
            (UnaryOperator::Plus, value @ (Value::Int(_) | Value::Float(_))) => value,
            (UnaryOperator::Minus, Value::Int(value)) => {
                integer_value(self.describe(expr)?.data_type, value.checked_neg())?
            }
            (UnaryOperator::Minus, Value::Float(value)) => Value::Float(-value),
            (UnaryOperator::Not, Value::Bool(value)) => Value::Bool(!value),
            _ => {
                return Err(QueryError::new(
                    "42883",
                    format!("unsupported operand for {op}"),
                ))
            }
        };
        Ok(Some(value))
    }

    fn constant_negative_number_literal(&self, inner: &Expr) -> Result<Option<Value>, QueryError> {
        if let Expr::Value(ast::ValueWithSpan {
            value: ast::Value::Number(number, _),
            ..
        }) = inner
        {
            if let Ok(value) = number.parse::<i128>() {
                if let Some(negated) = value.checked_neg().and_then(|n| i64::try_from(n).ok()) {
                    return Ok(Some(Value::Int(negated)));
                }
            }
            self.reserve_text(number.len().saturating_add(1))?;
            let signed = format!("-{number}");
            super::numeric::validate_literal(&signed)?;
            return Ok(Some(Value::Str(signed)));
        }
        Ok(None)
    }

    fn constant_binary(
        &self,
        expr: &Expr,
        left: &Expr,
        op: &Op,
        right: &Expr,
    ) -> Result<Option<Value>, QueryError> {
        let Some(mut lhs) = self.constant(left)? else {
            return Ok(None);
        };
        let boolean = matches!(op, Op::And | Op::Or);
        if boolean {
            let _ = self.describe(expr)?;
            lhs = decode_bool_operand(lhs, left)?;
        }
        if boolean && is_short_circuit_bool(op, &lhs) {
            return Ok(Some(lhs));
        }
        let Some(mut rhs) = self.constant(right)? else {
            return Ok(None);
        };
        if boolean {
            rhs = decode_bool_operand(rhs, right)?;
        }
        if let (Op::StringConcat, Value::Str(left), Value::Str(right)) = (op, &lhs, &rhs) {
            self.reserve_text(left.len().saturating_add(right.len()))?;
        }
        if is_comparison_op(op) {
            return self
                .constant_binary_comparison(left, op, right, &lhs, &rhs)
                .map(Some);
        }
        let data_type = self.describe(expr)?.data_type;
        let value = self.constant_binary_arithmetic(left, op, right, data_type, lhs, rhs)?;
        Ok(Some(value))
    }

    fn constant_binary_comparison(
        &self,
        left: &Expr,
        op: &Op,
        right: &Expr,
        lhs: &Value,
        rhs: &Value,
    ) -> Result<Value, QueryError> {
        compare_with_literals(
            (
                lhs,
                self.describe(left)?.data_type,
                untyped_string(left).is_some(),
            ),
            (
                rhs,
                self.describe(right)?.data_type,
                untyped_string(right).is_some(),
            ),
            op,
        )
    }

    fn constant_binary_arithmetic(
        &self,
        left: &Expr,
        op: &Op,
        right: &Expr,
        data_type: Type,
        mut lhs: Value,
        mut rhs: Value,
    ) -> Result<Value, QueryError> {
        if data_type == Type::Numeric && !matches!(lhs, Value::Null) && !matches!(rhs, Value::Null)
        {
            let left = decimal_operand(&lhs)?;
            let right = decimal_operand(&rhs)?;
            return Ok(Value::Str(super::numeric::arithmetic(
                &left,
                op,
                &right,
                |bytes| {
                    self.materialization
                        .borrow_mut()
                        .charge(bytes)
                        .ok_or_else(|| limit_error().into())
                },
            )?));
        }
        if matches!(data_type, Type::Float4 | Type::Float8) {
            lhs = self.numeric_operand_to_float(lhs, left, data_type)?;
            rhs = self.numeric_operand_to_float(rhs, right, data_type)?;
        }
        binary(lhs, op, rhs, data_type)
    }

    fn numeric_operand_to_float(
        &self,
        value: Value,
        operand: &Expr,
        data_type: Type,
    ) -> Result<Value, QueryError> {
        if let Value::Str(text) = &value {
            if self.describe(operand)?.data_type == Type::Numeric {
                return Ok(Value::Float(numeric_to_float(text, data_type)?));
            }
        }
        Ok(value)
    }

    fn construct_array(
        &self,
        array: &ast::Array,
        data_type: Type,
    ) -> Result<Option<Value>, QueryError> {
        let element = data_type
            .array_element()
            .ok_or_else(|| QueryError::new("42804", "ARRAY requires a supported element type"))?;
        let target = ResultColumn::expression("", element, true);
        let mut output = super::array::ArrayText::new(data_type);
        for item in &array.elem {
            let Some(value) = self.constant(item)? else {
                return Ok(None);
            };
            if matches!(value, Value::Null) {
                output.push(None)?;
            } else {
                let source = self.describe(item)?.data_type;
                let value = self.cast_value(value, source, &target)?.into_slt_string();
                output.push(Some(&value))?;
            }
        }
        let output = output.finish(1)?;
        self.reserve_text(output.len())?;
        Ok(Some(Value::Str(output)))
    }

    fn column_value(&self, parts: &[ast::Ident]) -> Result<Option<Value>, QueryError> {
        let Some(row) = self.row else {
            return Ok(None);
        };
        let (relation, column) = column_position(parts, self.relations)?;
        let value = &row[relation][column];
        if let Value::Str(text) = value {
            self.reserve_text(text.len())?;
        }
        Ok(Some(value.clone()))
    }

    pub(super) fn cast_value(
        &self,
        value: Value,
        source: Type,
        target: &ResultColumn,
    ) -> Result<Value, QueryError> {
        if target.data_type == Type::Regclass {
            return match value {
                Value::Str(text) => {
                    let catalog = self.catalog.ok_or_else(|| {
                        QueryError::new(
                            "0A000",
                            "relation name requires PostgreSQL catalog context",
                        )
                    })?;
                    let oid = catalog.regclass(
                        &text,
                        self.connection,
                        &mut self.materialization.borrow_mut(),
                    )?;
                    Ok(Value::Int(oid))
                }
                other => cast(
                    other,
                    source,
                    &ResultColumn::expression("", Type::Oid, true),
                ),
            };
        }
        if let (Type::Regclass, Type::Text | Type::Varchar | Type::Name, Value::Int(oid)) =
            (source, target.data_type, &value)
        {
            let catalog = self.catalog.ok_or_else(|| {
                QueryError::new("0A000", "relation name requires PostgreSQL catalog context")
            })?;
            let text = catalog.regclass_name(
                *oid,
                self.connection,
                &mut self.materialization.borrow_mut(),
            )?;
            return cast(Value::Str(text), Type::Text, target);
        }
        cast(value, source, target)
    }
}

struct LiteralCoercions<'a, 'b> {
    scalars: &'a Scalars<'b>,
    subqueries: usize,
}

impl ast::Visitor for LiteralCoercions<'_, '_> {
    type Break = QueryError;

    fn pre_visit_query(&mut self, _query: &ast::Query) -> ControlFlow<Self::Break> {
        self.subqueries += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &ast::Query) -> ControlFlow<Self::Break> {
        self.subqueries -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        if self.subqueries == 0 {
            if let Err(error) = self.scalars.check_literal_coercions(expr) {
                return ControlFlow::Break(error);
            }
        }
        ControlFlow::Continue(())
    }
}

fn decode_bool_operand(value: Value, operand: &Expr) -> Result<Value, QueryError> {
    if let Some(text) = untyped_string(operand) {
        decode_text(Type::Bool, text.as_bytes()).map_err(Into::into)
    } else {
        Ok(value)
    }
}

fn is_short_circuit_bool(op: &Op, lhs: &Value) -> bool {
    matches!(
        (op, lhs),
        (Op::And, Value::Bool(false)) | (Op::Or, Value::Bool(true))
    )
}

fn is_comparison_op(op: &Op) -> bool {
    matches!(
        op,
        Op::Eq | Op::NotEq | Op::Lt | Op::LtEq | Op::Gt | Op::GtEq
    )
}

fn like_escape(value: Option<&ast::ValueWithSpan>) -> Result<char, QueryError> {
    let Some(value) = value else {
        return Ok('\\');
    };
    if let ast::Value::SingleQuotedString(text) | ast::Value::EscapedStringLiteral(text) =
        &value.value
    {
        let mut chars = text.chars();
        let escape = chars.next().unwrap_or('\0');
        if chars.next().is_none() {
            return Ok(escape);
        }
    }
    Err(QueryError::new("22025", "invalid LIKE escape string"))
}

fn cast(value: Value, source: Type, target: &ResultColumn) -> Result<Value, QueryError> {
    use Type::*;
    let data_type = target.data_type;
    if matches!(value, Value::Null) || (source == data_type && target.type_modifier < 0) {
        return Ok(value);
    }
    if matches!(data_type, Text | Varchar | Name) {
        return cast_to_text(value, source, data_type, target.type_modifier);
    }
    match data_type {
        Int2 | Int4 | Int8 | Oid | Xid => cast_to_integer(value, source, data_type),
        Float4 | Float8 => cast_to_float(value, source, data_type),
        Numeric => cast_to_numeric(value, source, target.type_modifier),
        Time | Timestamp | TimestampTz if target.type_modifier >= 0 => {
            cast_temporal(value, source, data_type, target.type_modifier)
        }
        Bool => cast_to_bool(value, source, data_type),
        _ => cast_text_fallback(value, source, data_type),
    }
}

fn cast_to_text(
    value: Value,
    source: Type,
    data_type: Type,
    modifier: i32,
) -> Result<Value, QueryError> {
    let text = if let (Type::Tid, Value::Int(packed)) = (source, &value) {
        super::TupleId::from_packed(*packed)
            .ok_or_else(|| QueryError::new("22003", "PostgreSQL tid out of range"))?
            .to_string()
    } else {
        scalar_text(value, source)
    };
    let text = if data_type == Type::Varchar && modifier >= 4 {
        text.chars().take((modifier - 4) as usize).collect()
    } else {
        text
    };
    Ok(decode_text(data_type, text.as_bytes())?)
}

fn cast_to_integer(value: Value, source: Type, data_type: Type) -> Result<Value, QueryError> {
    match value {
        Value::Int(value) => integer_value(data_type, Some(value)),
        Value::Float(value) => {
            let rounded = value.round_ties_even();
            let bounded =
                (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&rounded);
            integer_value(data_type, bounded.then_some(rounded as i64))
        }
        Value::Bool(flag) if data_type == Type::Int4 => Ok(Value::Int(i64::from(flag))),
        Value::Str(text) => Ok(decode_text(data_type, text.as_bytes())?),
        _ => cast_error(source, data_type),
    }
}

fn cast_to_float(value: Value, source: Type, data_type: Type) -> Result<Value, QueryError> {
    match value {
        Value::Int(value) => Ok(float_value(data_type, value as f64)),
        Value::Float(value) => Ok(float_value(data_type, value)),
        Value::Str(text) if source == Type::Numeric => {
            numeric_to_float(&text, data_type).map(Value::Float)
        }
        other => cast_text_fallback(other, source, data_type),
    }
}

fn cast_to_numeric(value: Value, source: Type, modifier: i32) -> Result<Value, QueryError> {
    let text = match value {
        Value::Float(number) => float_decimal_text(number, source),
        Value::Str(_) | Value::Int(_) => scalar_text(value, source),
        _ => return cast_error(source, Type::Numeric),
    };
    super::numeric::apply_modifier(&text, modifier).map(Value::Str)
}

fn cast_temporal(
    value: Value,
    source: Type,
    data_type: Type,
    modifier: i32,
) -> Result<Value, QueryError> {
    match value {
        Value::Str(text) => {
            super::temporal::cast_precision(data_type, &text, modifier).map(Value::Str)
        }
        other => cast_text_fallback(other, source, data_type),
    }
}

fn cast_to_bool(value: Value, source: Type, data_type: Type) -> Result<Value, QueryError> {
    match value {
        Value::Int(value) if source == Type::Int4 => Ok(Value::Bool(value != 0)),
        other => cast_text_fallback(other, source, data_type),
    }
}

fn cast_text_fallback(value: Value, source: Type, data_type: Type) -> Result<Value, QueryError> {
    match value {
        Value::Str(text) => Ok(decode_text(data_type, text.as_bytes())?),
        _ => cast_error(source, data_type),
    }
}

fn cast_error(source: Type, data_type: Type) -> Result<Value, QueryError> {
    Err(QueryError::new(
        "42846",
        format!("cannot cast {source:?} to {data_type:?}"),
    ))
}

fn decimal_operand(value: &Value) -> Result<Cow<'_, str>, QueryError> {
    match value {
        Value::Str(value) => Ok(Cow::Borrowed(value)),
        Value::Int(value) => Ok(Cow::Owned(value.to_string())),
        _ => Err(QueryError::new("42883", "invalid NUMERIC operand")),
    }
}

fn float_decimal_text(value: f64, source: Type) -> String {
    if !value.is_finite() {
        return scalar_text(Value::Float(value), source);
    }
    let fractional_digits = if source == Type::Float4 { 5 } else { 14 };
    let scientific = format!("{value:.fractional_digits$e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("scientific float has an exponent");
    format!(
        "{}e{exponent}",
        mantissa.trim_end_matches('0').trim_end_matches('.')
    )
}

fn numeric_to_float(text: &str, target: Type) -> Result<f64, QueryError> {
    let value = if target == Type::Float4 {
        text.parse::<f32>().map(f64::from)
    } else {
        text.parse::<f64>()
    }
    .map_err(|_| QueryError::new("22P02", "invalid PostgreSQL numeric"))?;
    let overflow = value.is_infinite()
        && !text
            .trim_start_matches(['+', '-'])
            .eq_ignore_ascii_case("infinity");
    let mantissa = text
        .split_once(['e', 'E'])
        .map_or(text, |(mantissa, _)| mantissa);
    let underflow = value == 0.0 && mantissa.bytes().any(|digit| (b'1'..=b'9').contains(&digit));
    if overflow || underflow {
        return Err(QueryError::new(
            "22003",
            "PostgreSQL numeric exceeds floating-point range",
        ));
    }
    Ok(value)
}

fn compare_with_literals(
    (left, mut left_type, left_untyped): (&Value, Type, bool),
    (right, mut right_type, right_untyped): (&Value, Type, bool),
    op: &Op,
) -> Result<Value, QueryError> {
    if right_type == Type::Numeric && left_untyped {
        left_type = Type::Numeric;
    }
    if left_type == Type::Numeric && right_untyped {
        right_type = Type::Numeric;
    }
    compare_typed(left, left_type, right, right_type, op)
}

fn scalar_text(value: Value, data_type: Type) -> String {
    match value {
        Value::Str(value) if data_type == Type::Inet => {
            parse_inet(&value).map_or(value, |(addr, bits)| format!("{addr}/{bits}"))
        }
        Value::Str(value) => value,
        Value::Int(value) if data_type == Type::Char => char_text(value),
        Value::Float(value) if value == f64::INFINITY => "Infinity".to_owned(),
        Value::Float(value) if value == f64::NEG_INFINITY => "-Infinity".to_owned(),
        Value::Float(value) if data_type == Type::Float4 => (value as f32).to_string(),
        Value::Float(value) => value.to_string(),
        value => value.into_slt_string(),
    }
}

fn char_text(value: i64) -> String {
    if value == 0 {
        String::new()
    } else {
        char::from(value as u8).to_string()
    }
}

pub(super) fn compare_typed(
    left: &Value,
    left_type: Type,
    right: &Value,
    right_type: Type,
    op: &Op,
) -> Result<Value, QueryError> {
    match (left, left_type, right, right_type) {
        (Value::Str(left), Type::Numeric, Value::Str(right), Type::Numeric) => {
            compare_order(super::numeric::compare(left, right)?, op)
        }
        (Value::Str(left), Type::Numeric, Value::Int(right), _) => {
            compare_order(super::numeric::compare(left, &right.to_string())?, op)
        }
        (Value::Int(left), _, Value::Str(right), Type::Numeric) => {
            compare_order(super::numeric::compare(&left.to_string(), right)?, op)
        }
        (Value::Str(left), Type::Numeric, Value::Float(right), _) => compare_order(
            float_order(numeric_to_float(left, Type::Float8)?, *right),
            op,
        ),
        (Value::Float(left), _, Value::Str(right), Type::Numeric) => compare_order(
            float_order(*left, numeric_to_float(right, Type::Float8)?),
            op,
        ),
        (Value::Str(_), Type::Numeric, Value::Str(_), _)
        | (Value::Str(_), _, Value::Str(_), Type::Numeric) => Err(QueryError::new(
            "42883",
            "incomparable PostgreSQL numeric and text values",
        )),
        (Value::Int(left), Type::Char, Value::Str(right), _) => compare(
            &Value::Str(char_text(*left)),
            &Value::Str(right.clone()),
            op,
        ),
        (Value::Str(left), _, Value::Int(right), Type::Char) => compare(
            &Value::Str(left.clone()),
            &Value::Str(char_text(*right)),
            op,
        ),
        _ => compare(left, right, op),
    }
}

fn compare(left: &Value, right: &Value, op: &Op) -> Result<Value, QueryError> {
    if matches!((left, right), (Value::Null, _) | (_, Value::Null)) {
        return Ok(Value::Null);
    }
    let order = match (left, right) {
        (Value::Int(left), Value::Int(right)) => Some(left.cmp(right)),
        (Value::Float(left), Value::Float(right)) => Some(float_order(*left, *right)),
        (Value::Float(left), Value::Int(right)) => Some(float_order(*left, *right as f64)),
        (Value::Int(left), Value::Float(right)) => Some(float_order(*left as f64, *right)),
        _ => left.partial_cmp_value(right),
    }
    .ok_or_else(|| QueryError::new("42883", "incomparable PostgreSQL values"))?;
    compare_order(order, op)
}

fn float_order(left: f64, right: f64) -> Ordering {
    left.partial_cmp(&right)
        .unwrap_or_else(|| left.is_nan().cmp(&right.is_nan()))
}

fn compare_order(order: Ordering, op: &Op) -> Result<Value, QueryError> {
    Ok(Value::Bool(match op {
        Op::Eq => order == Ordering::Equal,
        Op::NotEq => order != Ordering::Equal,
        Op::Lt => order.is_lt(),
        Op::LtEq => order.is_le(),
        Op::Gt => order.is_gt(),
        Op::GtEq => order.is_ge(),
        _ => {
            return Err(QueryError::new(
                "0A000",
                "unsupported PostgreSQL comparison",
            ))
        }
    }))
}

fn binary(left: Value, op: &Op, right: Value, data_type: Type) -> Result<Value, QueryError> {
    if matches!(op, Op::And | Op::Or) {
        return binary_boolean(op, left, right);
    }
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }
    match (op, left, right) {
        (Op::StringConcat, Value::Str(left), Value::Str(right)) => Ok(Value::Str(left + &right)),
        (Op::Eq | Op::NotEq | Op::Lt | Op::LtEq | Op::Gt | Op::GtEq, left, right) => {
            compare(&left, &right, op)
        }
        (op, Value::Int(left), Value::Int(right)) => binary_integer(op, left, right, data_type),
        (op, left, right) => binary_float(op, left, right, data_type),
    }
}

fn binary_boolean(op: &Op, left: Value, right: Value) -> Result<Value, QueryError> {
    let is_and = matches!(op, Op::And);
    let is_or = matches!(op, Op::Or);
    match (is_and, is_or, left, right) {
        (true, _, Value::Bool(false), _) | (true, _, _, Value::Bool(false)) => {
            Ok(Value::Bool(false))
        }
        (_, true, Value::Bool(true), _) | (_, true, _, Value::Bool(true)) => Ok(Value::Bool(true)),
        (_, _, Value::Bool(left), Value::Bool(_)) => Ok(Value::Bool(left)),
        (_, _, Value::Null, Value::Null | Value::Bool(_)) | (_, _, Value::Bool(_), Value::Null) => {
            Ok(Value::Null)
        }
        _ => Err(QueryError::new(
            "42804",
            "boolean operator requires boolean arguments",
        )),
    }
}

fn binary_integer(op: &Op, left: i64, right: i64, data_type: Type) -> Result<Value, QueryError> {
    if matches!(op, Op::Divide | Op::Modulo) && right == 0 {
        return Err(QueryError::new("22012", "division by zero"));
    }
    let value = match op {
        Op::Plus => left.checked_add(right),
        Op::Minus => left.checked_sub(right),
        Op::Multiply => left.checked_mul(right),
        Op::Divide => left.checked_div(right),
        Op::Modulo if right == -1 => Some(0),
        Op::Modulo => left.checked_rem(right),
        Op::BitwiseAnd => Some(left & right),
        Op::PGBitwiseShiftRight => Some(integer_shift_right(left, right, data_type)?),
        _ => {
            return Err(QueryError::new(
                "0A000",
                format!("unsupported PostgreSQL operator {op}"),
            ))
        }
    };
    integer_value(data_type, value)
}

fn integer_shift_right(left: i64, right: i64, data_type: Type) -> Result<i64, QueryError> {
    let width = u32::try_from(data_type.length()).unwrap_or(0) * 8;
    let shift = u32::try_from(right)
        .ok()
        .filter(|&shift| shift < width)
        .ok_or_else(|| QueryError::new("22023", "integer shift count is out of range"))?;
    Ok(left >> shift)
}

fn binary_float(op: &Op, left: Value, right: Value, data_type: Type) -> Result<Value, QueryError> {
    let (Some(left), Some(right)) = (numeric_float(left), numeric_float(right)) else {
        return Err(QueryError::new(
            "42883",
            format!("unsupported operands for {op}"),
        ));
    };
    if matches!(op, Op::Divide | Op::Modulo) && right == 0.0 {
        return Err(QueryError::new("22012", "division by zero"));
    }
    let value = match op {
        Op::Plus => left + right,
        Op::Minus => left - right,
        Op::Multiply => left * right,
        Op::Divide => left / right,
        Op::Modulo => left % right,
        _ => {
            return Err(QueryError::new(
                "0A000",
                format!("unsupported PostgreSQL operator {op}"),
            ))
        }
    };
    let result = float_value(data_type, value);
    if left.is_finite()
        && right.is_finite()
        && matches!(result, Value::Float(value) if value.is_infinite())
    {
        return Err(QueryError::new(
            "22003",
            "floating-point value out of range",
        ));
    }
    Ok(result)
}

fn numeric_float(value: Value) -> Option<f64> {
    match value {
        Value::Float(value) => Some(value),
        Value::Int(value) => Some(value as f64),
        _ => None,
    }
}

fn float_value(data_type: Type, value: f64) -> Value {
    Value::Float(if data_type == Type::Float4 {
        f64::from(value as f32)
    } else {
        value
    })
}

fn integer_value(data_type: Type, value: Option<i64>) -> Result<Value, QueryError> {
    value
        .filter(|&value| match data_type {
            Type::Int2 => i16::try_from(value).is_ok(),
            Type::Int4 => i32::try_from(value).is_ok(),
            Type::Oid | Type::Xid => u32::try_from(value).is_ok(),
            _ => true,
        })
        .map(Value::Int)
        .ok_or_else(|| QueryError::new("22003", "integer value out of range"))
}
