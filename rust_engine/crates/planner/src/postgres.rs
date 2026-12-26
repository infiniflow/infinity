// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Logical result types for the PostgreSQL front end.

use common::{Error, Result};
use parser::postgres::{ast, identifier};

mod functions;
mod parameters;
pub use functions::{scalar_function, Builtin};
pub use parameters::parameter_types;

/// Built-in PostgreSQL types used by the compatibility layer. The discriminants
/// are PostgreSQL's stable type OIDs, independent of the engine's physical types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Type {
    Bool = 16,
    Char = 18,
    Name = 19,
    Int8 = 20,
    Int2 = 21,
    Int2Vector = 22,
    Int4 = 23,
    Text = 25,
    Oid = 26,
    Tid = 27,
    Xid = 28,
    PgNodeTree = 194,
    Float4 = 700,
    Float8 = 701,
    Inet = 869,
    NameArray = 1003,
    Int2Array = 1005,
    Int4Array = 1007,
    TextArray = 1009,
    Int8Array = 1016,
    Varchar = 1043,
    Date = 1082,
    Time = 1083,
    Timestamp = 1114,
    TimestampTz = 1184,
    Numeric = 1700,
    Regclass = 2205,
    Void = 2278,
}

impl Type {
    pub const fn array_element(self) -> Option<Self> {
        match self {
            Self::NameArray => Some(Self::Name),
            Self::TextArray => Some(Self::Text),
            Self::Int2Array | Self::Int2Vector => Some(Self::Int2),
            Self::Int4Array => Some(Self::Int4),
            Self::Int8Array => Some(Self::Int8),
            _ => None,
        }
    }

    pub const fn array_type(self) -> Option<Self> {
        match self {
            Self::Name => Some(Self::NameArray),
            Self::Text => Some(Self::TextArray),
            Self::Int2 => Some(Self::Int2Array),
            Self::Int4 => Some(Self::Int4Array),
            Self::Int8 => Some(Self::Int8Array),
            _ => None,
        }
    }

    pub const fn oid(self) -> u32 {
        self as u32
    }

    pub fn sql_name(self) -> &'static str {
        const NAMES: &[(Type, &str)] = &[
            (Type::Bool, "boolean"),
            (Type::Int2, "smallint"),
            (Type::Int4, "integer"),
            (Type::Int8, "bigint"),
            (Type::Float4, "real"),
            (Type::Float8, "double precision"),
            (Type::Varchar, "character varying"),
            (Type::Timestamp, "timestamp without time zone"),
            (Type::TimestampTz, "timestamp with time zone"),
            (Type::Time, "time without time zone"),
            (Type::NameArray, "name[]"),
            (Type::TextArray, "text[]"),
            (Type::Int8Array, "bigint[]"),
            (Type::Int2Array, "smallint[]"),
            (Type::Int4Array, "integer[]"),
            (Type::Char, "\"char\""),
        ];
        NAMES
            .iter()
            .find_map(|(candidate, name)| (*candidate == self).then_some(*name))
            .unwrap_or_else(|| self.cast_label())
    }

    pub const BUILTINS: &'static [Self] = &[
        Self::Bool,
        Self::Char,
        Self::Name,
        Self::Int8,
        Self::Int2,
        Self::Int2Vector,
        Self::Int4,
        Self::Text,
        Self::Oid,
        Self::Tid,
        Self::Xid,
        Self::PgNodeTree,
        Self::Float4,
        Self::Float8,
        Self::Inet,
        Self::NameArray,
        Self::Int2Array,
        Self::Int4Array,
        Self::TextArray,
        Self::Int8Array,
        Self::Varchar,
        Self::Date,
        Self::Time,
        Self::Timestamp,
        Self::TimestampTz,
        Self::Numeric,
        Self::Regclass,
        Self::Void,
    ];

    pub fn from_oid(oid: u32) -> Option<Self> {
        Self::BUILTINS
            .iter()
            .copied()
            .find(|data_type| data_type.oid() == oid)
    }

    pub fn catalog_name(self) -> &'static str {
        match self {
            Self::NameArray => "_name",
            Self::TextArray => "_text",
            Self::Int8Array => "_int8",
            Self::Int2Array => "_int2",
            Self::Int4Array => "_int4",
            other => other.cast_label(),
        }
    }

    /// The fixed width reported by RowDescription. Negative length denotes a
    /// variable-width type, even if a particular value happens to be short.
    pub const fn length(self) -> i16 {
        match self {
            Self::Bool | Self::Char => 1,
            Self::Int2 => 2,
            Self::Int4
            | Self::Oid
            | Self::Xid
            | Self::Regclass
            | Self::Float4
            | Self::Date
            | Self::Void => 4,
            Self::Tid => 6,
            Self::Int8 | Self::Float8 | Self::Time | Self::Timestamp | Self::TimestampTz => 8,
            Self::Name => 64,
            Self::Text
            | Self::Varchar
            | Self::Inet
            | Self::NameArray
            | Self::Int8Array
            | Self::TextArray
            | Self::PgNodeTree
            | Self::Int2Array
            | Self::Int4Array
            | Self::Int2Vector
            | Self::Numeric => -1,
        }
    }

    fn cast_label(self) -> &'static str {
        const LABELS: &[(Type, &str)] = &[
            (Type::Bool, "bool"),
            (Type::Char, "char"),
            (Type::Name, "name"),
            (Type::NameArray, "name"),
            (Type::Int8, "int8"),
            (Type::Int8Array, "int8"),
            (Type::Int2, "int2"),
            (Type::Int2Array, "int2"),
            (Type::Int2Vector, "int2vector"),
            (Type::Int4, "int4"),
            (Type::Int4Array, "int4"),
            (Type::Text, "text"),
            (Type::TextArray, "text"),
            (Type::Oid, "oid"),
            (Type::Tid, "tid"),
            (Type::Xid, "xid"),
            (Type::PgNodeTree, "pg_node_tree"),
            (Type::Regclass, "regclass"),
            (Type::Void, "void"),
            (Type::Float4, "float4"),
            (Type::Float8, "float8"),
            (Type::Inet, "inet"),
            (Type::Varchar, "varchar"),
            (Type::Date, "date"),
            (Type::Time, "time"),
            (Type::Timestamp, "timestamp"),
            (Type::TimestampTz, "timestamptz"),
            (Type::Numeric, "numeric"),
        ];
        LABELS
            .iter()
            .find_map(|(candidate, label)| (*candidate == self).then_some(*label))
            .unwrap_or("unknown")
    }
}

/// PostgreSQL `tid` uses a four-byte block number and a two-byte slot. Pack
/// them into a nonnegative 48-bit integer for scalar comparison and sorting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TupleId {
    pub block: u32,
    pub offset: u16,
}

impl TupleId {
    pub fn packed(self) -> i64 {
        (i64::from(self.block) << 16) | i64::from(self.offset)
    }

    pub fn from_packed(value: i64) -> Option<Self> {
        Some(Self {
            block: u32::try_from(value >> 16).ok()?,
            offset: (value & 0xffff) as u16,
        })
    }

    pub fn parse(value: &str) -> Option<Self> {
        let (block, offset) = value
            .trim()
            .strip_prefix('(')?
            .strip_suffix(')')?
            .split_once(',')?;
        Some(Self {
            block: block.trim().parse().ok()?,
            offset: offset.trim().parse().ok()?,
        })
    }

    pub fn to_binary(self) -> [u8; 6] {
        let mut bytes = [0; 6];
        bytes[..4].copy_from_slice(&self.block.to_be_bytes());
        bytes[4..].copy_from_slice(&self.offset.to_be_bytes());
        bytes
    }

    pub fn from_binary(bytes: [u8; 6]) -> Self {
        let [a, b, c, d, e, f] = bytes;
        Self {
            block: u32::from_be_bytes([a, b, c, d]),
            offset: u16::from_be_bytes([e, f]),
        }
    }
}

impl std::fmt::Display for TupleId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "({},{})", self.block, self.offset)
    }
}

/// Optional PostgreSQL relation identity for a direct column reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnOrigin {
    pub relation_oid: u32,
    pub attribute_number: i16,
}

/// One result field as bound before execution, including for empty results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultColumn {
    pub name: String,
    pub data_type: Type,
    pub type_modifier: i32,
    pub nullable: bool,
    pub origin: Option<ColumnOrigin>,
}

impl ResultColumn {
    pub fn expression(name: impl Into<String>, data_type: Type, nullable: bool) -> Self {
        Self {
            name: name.into(),
            data_type,
            type_modifier: -1,
            nullable,
            origin: None,
        }
    }

    /// System columns have negative PostgreSQL attribute numbers and appear
    /// only when explicitly named in a projection.
    pub fn is_system_column(&self) -> bool {
        self.origin
            .is_some_and(|origin| origin.attribute_number < 0)
    }
}

/// The visible name and declared columns of one source relation in a query.
#[derive(Clone)]
pub struct Relation {
    pub name: Vec<String>,
    pub columns: Vec<ResultColumn>,
    /// Zero for a local relation and one greater per enclosing query.
    pub scope_depth: usize,
}

/// Binds the projection against declared source schemas and parameter types.
/// This operation has no row input and never evaluates an expression.
pub fn describe_projection(
    projection: &[ast::SelectItem],
    relations: &[Relation],
    parameters: &[Type],
) -> Result<Vec<ResultColumn>> {
    describe_projection_with(projection, relations, |expr| {
        describe_expression(expr, relations, parameters)
    })
}

pub fn describe_projection_with(
    projection: &[ast::SelectItem],
    relations: &[Relation],
    describe: impl Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<Vec<ResultColumn>> {
    let mut columns = Vec::new();
    for item in projection {
        match item {
            ast::SelectItem::UnnamedExpr(expr) => {
                columns.push(describe(expr)?);
            }
            ast::SelectItem::ExprWithAlias { expr, alias } => {
                let mut column = describe(expr)?;
                column.name = identifier(alias);
                columns.push(column);
            }
            ast::SelectItem::Wildcard(_) if !relations.is_empty() => {
                columns.extend(
                    relations
                        .iter()
                        .flat_map(|relation| relation.columns.iter())
                        .filter(|column| !column.is_system_column())
                        .cloned(),
                );
            }
            ast::SelectItem::QualifiedWildcard(
                ast::SelectItemQualifiedWildcardKind::ObjectName(name),
                _,
            ) => {
                let parts = relation_name(name)?;
                let relation = relations
                    .iter()
                    .find(|relation| relation.name.ends_with(&parts))
                    .ok_or_else(|| Error::NotFound(format!("relation {name} in projection")))?;
                columns.extend(
                    relation
                        .columns
                        .iter()
                        .filter(|column| !column.is_system_column())
                        .cloned(),
                );
            }
            _ => {
                return Err(Error::NotSupport(
                    "unsupported PostgreSQL projection".into(),
                ))
            }
        }
    }
    Ok(columns)
}

pub fn relation_name(name: &ast::ObjectName) -> Result<Vec<String>> {
    name.0
        .iter()
        .map(|part| {
            part.as_ident()
                .map(identifier)
                .ok_or_else(|| Error::NotSupport("computed PostgreSQL object name".into()))
        })
        .collect()
}

pub fn describe_expression(
    expr: &ast::Expr,
    relations: &[Relation],
    parameters: &[Type],
) -> Result<ResultColumn> {
    describe_without_catalog(expr, relations, &|index| parameters.get(index).copied())
}

fn describe_with_known_parameters(
    expr: &ast::Expr,
    relations: &[Relation],
    parameters: &[Option<Type>],
) -> Result<ResultColumn> {
    describe_without_catalog(expr, relations, &|index| {
        parameters.get(index).copied().flatten()
    })
}

fn describe_without_catalog(
    expr: &ast::Expr,
    relations: &[Relation],
    parameter_type: &dyn Fn(usize) -> Option<Type>,
) -> Result<ResultColumn> {
    let describe_subquery = |query: &ast::Query| {
        let select = query
            .body
            .as_select()
            .filter(|select| select.from.is_empty() && query.with.is_none())
            .ok_or_else(|| {
                Error::NotSupport("PostgreSQL scalar subquery requires a catalog".into())
            })?;
        let [ast::SelectItem::UnnamedExpr(expr) | ast::SelectItem::ExprWithAlias { expr, .. }] =
            select.projection.as_slice()
        else {
            return Err(Error::Syntax(
                "scalar subquery must return one column".into(),
            ));
        };
        let mut column = describe_without_catalog(expr, relations, parameter_type)?;
        column.origin = None;
        column.nullable = true;
        Ok(column)
    };
    let ctx = DescribeCtx {
        relations,
        parameter_type,
        describe_subquery: &describe_subquery,
    };
    describe_expression_context(expr, &ctx)
}

pub fn describe_expression_with(
    expr: &ast::Expr,
    relations: &[Relation],
    parameters: &[Type],
    describe_subquery: &dyn Fn(&ast::Query) -> Result<ResultColumn>,
) -> Result<ResultColumn> {
    let parameter_type = |index: usize| parameters.get(index).copied();
    let ctx = DescribeCtx {
        relations,
        parameter_type: &parameter_type,
        describe_subquery,
    };
    describe_expression_context(expr, &ctx)
}

struct DescribeCtx<'a> {
    relations: &'a [Relation],
    parameter_type: &'a dyn Fn(usize) -> Option<Type>,
    describe_subquery: &'a dyn Fn(&ast::Query) -> Result<ResultColumn>,
}

fn describe_expression_context(expr: &ast::Expr, ctx: &DescribeCtx<'_>) -> Result<ResultColumn> {
    if let Some(column) = describe_leaf_expression(expr, ctx)? {
        return Ok(column);
    }
    describe_operator_expression(expr, ctx)
}

fn describe_leaf_expression(
    expr: &ast::Expr,
    ctx: &DescribeCtx<'_>,
) -> Result<Option<ResultColumn>> {
    use ast::Expr;
    let DescribeCtx {
        relations,
        parameter_type,
        describe_subquery,
    } = *ctx;
    let describe = |e: &ast::Expr| describe_expression_context(e, ctx);
    let result = match expr {
        Expr::Subquery(query) => describe_subquery(query),
        Expr::Identifier(ident) => resolve_column(std::slice::from_ref(ident), relations),
        Expr::CompoundIdentifier(parts) => resolve_column(parts, relations),
        Expr::Nested(inner) => describe(inner),
        Expr::Value(value) => describe_value(&value.value, parameter_type),
        Expr::TypedString(value) => {
            let mut column = describe_type(&value.data_type, "?column?", false)?;
            column.name = column.data_type.cast_label().to_owned();
            Ok(column)
        }
        Expr::IsNull(inner) | Expr::IsNotNull(inner) => {
            describe(inner)?;
            Ok(ResultColumn::expression("?column?", Type::Bool, false))
        }
        Expr::InList { expr, list, .. } => describe_in_list(expr, list, &describe),
        Expr::Exists { .. } => Ok(ResultColumn::expression("exists", Type::Bool, false)),
        Expr::CompoundFieldAccess { root, access_chain }
            if matches!(
                access_chain.as_slice(),
                [ast::AccessExpr::Subscript(ast::Subscript::Index { .. })]
            ) =>
        {
            describe_array_subscript(root, &describe)
        }
        _ => return Ok(None),
    };
    result.map(Some)
}

fn describe_in_list(
    expr: &ast::Expr,
    list: &[ast::Expr],
    describe: &dyn Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<ResultColumn> {
    let mut nullable = describe(expr)?.nullable;
    for item in list {
        nullable |= describe(item)?.nullable;
    }
    Ok(ResultColumn::expression("?column?", Type::Bool, nullable))
}

fn describe_array_subscript(
    root: &ast::Expr,
    describe: &dyn Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<ResultColumn> {
    let array = describe(root)?;
    let element = array
        .data_type
        .array_element()
        .ok_or_else(|| Error::Invalid("array subscript requires an array".into()))?;
    Ok(ResultColumn::expression(array.name, element, true))
}

fn describe_operator_expression(expr: &ast::Expr, ctx: &DescribeCtx<'_>) -> Result<ResultColumn> {
    use ast::Expr;
    let describe = |e: &ast::Expr| describe_expression_context(e, ctx);
    match expr {
        Expr::Array(array) => describe_array_expr(array, &describe),
        Expr::Function(function) => describe_function_expr(function, &describe),
        Expr::Cast {
            expr, data_type, ..
        } => describe_cast_expr(expr, data_type, &describe),
        Expr::Like {
            expr,
            pattern,
            any: false,
            ..
        }
        | Expr::ILike {
            expr,
            pattern,
            any: false,
            ..
        } => describe_like_expr(expr, pattern, &describe),
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => describe_case_expr(
            operand.as_deref(),
            conditions,
            else_result.as_deref(),
            &describe,
        ),
        Expr::AnyOp { left, right, .. } => describe_any_op(left, right, &describe),
        Expr::UnaryOp { op, expr } => describe_unary_expr(*op, expr, &describe),
        Expr::BinaryOp { left, op, right } => {
            describe_binary_expr(left, op.clone(), right, &describe)
        }
        _ => Err(Error::NotSupport(format!(
            "unsupported PostgreSQL result expression {expr}"
        ))),
    }
}

fn describe_like_expr(
    expr: &ast::Expr,
    pattern: &ast::Expr,
    describe: &dyn Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<ResultColumn> {
    let expr = describe(expr)?;
    let pattern = describe(pattern)?;
    Ok(ResultColumn::expression(
        "?column?",
        Type::Bool,
        expr.nullable || pattern.nullable,
    ))
}

fn describe_any_op(
    left: &ast::Expr,
    right: &ast::Expr,
    describe: &dyn Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<ResultColumn> {
    describe(left)?;
    let array = describe(right)?;
    if array.data_type.array_element().is_none() {
        return Err(Error::Invalid("ANY requires an array".into()));
    }
    Ok(ResultColumn::expression("?column?", Type::Bool, true))
}

fn describe_array_expr(
    array: &ast::Array,
    describe: &dyn Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<ResultColumn> {
    if array.elem.is_empty() {
        return Err(Error::Invalid(
            "empty PostgreSQL ARRAY requires an explicit type".into(),
        ));
    }
    let columns = array
        .elem
        .iter()
        .map(describe)
        .collect::<Result<Vec<_>>>()?;
    let element = functions::common_type(array.elem.iter().zip(&columns))?;
    let data_type = element
        .array_type()
        .ok_or_else(|| Error::NotSupport("unsupported PostgreSQL ARRAY element type".into()))?;
    Ok(ResultColumn::expression("array", data_type, false))
}

fn describe_function_expr(
    function: &ast::Function,
    describe: &dyn Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<ResultColumn> {
    if is_count_star(function) {
        return Ok(ResultColumn::expression("count", Type::Int8, false));
    }
    let (function, args) = scalar_function(function)?;
    let types = args
        .iter()
        .map(|arg| describe(arg))
        .collect::<Result<Vec<_>>>()?;
    function.describe(&args, &types)
}

fn describe_cast_expr(
    expr: &ast::Expr,
    data_type: &ast::DataType,
    describe: &dyn Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<ResultColumn> {
    if matches!(expr, ast::Expr::Array(_)) {
        let target = describe_type(data_type, "array", false)?;
        if target.data_type != Type::Int2Vector && target.data_type.array_element().is_some() {
            return Ok(target);
        }
    }
    let inner = describe(expr)?;
    let mut column = describe_type(data_type, &inner.name, inner.nullable)?;
    if inner.name == "?column?" {
        column.name = column.data_type.cast_label().to_owned();
    }
    if inner.data_type == column.data_type && inner.type_modifier == column.type_modifier {
        column.origin = inner.origin;
    }
    Ok(column)
}

fn describe_case_expr(
    operand: Option<&ast::Expr>,
    conditions: &[ast::CaseWhen],
    else_result: Option<&ast::Expr>,
    describe: &dyn Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<ResultColumn> {
    if let Some(operand) = operand {
        describe(operand)?;
    }
    describe_case_conditions(operand, conditions, describe)?;
    let results = else_result
        .into_iter()
        .chain(conditions.iter().map(|when| &when.result));
    let results = results
        .map(|expr| Ok((expr, describe(expr)?)))
        .collect::<Result<Vec<_>>>()?;
    let data_type = functions::common_type(results.iter().map(|(expr, column)| (*expr, column)))?;
    let nullable = else_result.is_none() || results.iter().any(|(_, column)| column.nullable);
    Ok(ResultColumn::expression("case", data_type, nullable))
}

fn describe_case_conditions(
    operand: Option<&ast::Expr>,
    conditions: &[ast::CaseWhen],
    describe: &dyn Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<()> {
    for when in conditions {
        let condition = describe(&when.condition)?;
        if operand.is_none()
            && condition.data_type != Type::Bool
            && !is_untyped_null(&when.condition)
        {
            return Err(Error::Invalid("CASE WHEN must have type boolean".into()));
        }
    }
    Ok(())
}

fn describe_unary_expr(
    op: ast::UnaryOperator,
    expr: &ast::Expr,
    describe: &dyn Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<ResultColumn> {
    use ast::Expr;
    if let ast::UnaryOperator::Plus | ast::UnaryOperator::Minus = op {
        if let Expr::Value(ast::ValueWithSpan {
            value: ast::Value::Number(number, _),
            ..
        }) = expr
        {
            let data_type = number_type(number, matches!(op, ast::UnaryOperator::Minus));
            return Ok(ResultColumn::expression("?column?", data_type, false));
        }
    }
    let arg = describe(expr)?;
    let data_type = match op {
        ast::UnaryOperator::Plus | ast::UnaryOperator::Minus => arg.data_type,
        ast::UnaryOperator::Not => Type::Bool,
        _ => return Err(Error::NotSupport(format!("PostgreSQL unary operator {op}"))),
    };
    Ok(ResultColumn::expression(
        "?column?",
        data_type,
        arg.nullable,
    ))
}

fn describe_binary_expr(
    left: &ast::Expr,
    op: ast::BinaryOperator,
    right: &ast::Expr,
    describe: &dyn Fn(&ast::Expr) -> Result<ResultColumn>,
) -> Result<ResultColumn> {
    let left_column = describe(left)?;
    let right_column = describe(right)?;
    check_binary_operands(
        left,
        op.clone(),
        left_column.data_type,
        right,
        right_column.data_type,
    )?;
    check_numeric_text_comparison(
        op.clone(),
        left,
        left_column.data_type,
        right,
        right_column.data_type,
    )?;
    let data_type = describe_binary_type(op, left_column.data_type, right_column.data_type)?;
    Ok(ResultColumn::expression(
        "?column?",
        data_type,
        left_column.nullable || right_column.nullable,
    ))
}

fn check_binary_operands(
    left: &ast::Expr,
    op: ast::BinaryOperator,
    left_type: Type,
    right: &ast::Expr,
    right_type: Type,
) -> Result<()> {
    if matches!(op, ast::BinaryOperator::And | ast::BinaryOperator::Or) {
        check_boolean_argument(left, left_type)?;
        check_boolean_argument(right, right_type)?;
    }
    Ok(())
}

fn check_numeric_text_comparison(
    op: ast::BinaryOperator,
    left: &ast::Expr,
    left_type: Type,
    right: &ast::Expr,
    right_type: Type,
) -> Result<()> {
    use ast::BinaryOperator as Op;
    if !matches!(
        op,
        Op::Eq | Op::NotEq | Op::Lt | Op::LtEq | Op::Gt | Op::GtEq
    ) {
        return Ok(());
    }
    let is_typed_text = |expr: &ast::Expr, ty: Type| {
        matches!(ty, Type::Text | Type::Varchar | Type::Name)
            && !is_untyped_null(expr)
            && parser::postgres::untyped_string(expr).is_none()
    };
    if (left_type == Type::Numeric && is_typed_text(right, right_type))
        || (right_type == Type::Numeric && is_typed_text(left, left_type))
    {
        return Err(Error::SqlState {
            code: "42883",
            message: "incomparable PostgreSQL numeric and text values".into(),
        });
    }
    Ok(())
}

fn describe_binary_type(op: ast::BinaryOperator, left: Type, right: Type) -> Result<Type> {
    match op {
        ast::BinaryOperator::Eq
        | ast::BinaryOperator::NotEq
        | ast::BinaryOperator::Gt
        | ast::BinaryOperator::GtEq
        | ast::BinaryOperator::Lt
        | ast::BinaryOperator::LtEq
        | ast::BinaryOperator::And
        | ast::BinaryOperator::Or => Ok(Type::Bool),
        ast::BinaryOperator::StringConcat => Ok(Type::Text),
        ast::BinaryOperator::Plus
        | ast::BinaryOperator::Minus
        | ast::BinaryOperator::Multiply
        | ast::BinaryOperator::Divide
        | ast::BinaryOperator::Modulo => {
            if matches!(
                (left, right),
                (Type::Numeric, Type::Float4) | (Type::Float4, Type::Numeric)
            ) {
                Ok(Type::Float8)
            } else {
                arithmetic_type(left, right)
            }
        }
        ast::BinaryOperator::BitwiseAnd | ast::BinaryOperator::PGBitwiseShiftRight
            if matches!(left, Type::Int2 | Type::Int4 | Type::Int8)
                && matches!(right, Type::Int2 | Type::Int4 | Type::Int8) =>
        {
            if matches!(op, ast::BinaryOperator::PGBitwiseShiftRight) {
                Ok(left)
            } else {
                arithmetic_type(left, right)
            }
        }
        _ => Err(Error::NotSupport(format!(
            "PostgreSQL binary operator {op}"
        ))),
    }
}

fn is_untyped_null(mut expr: &ast::Expr) -> bool {
    while let ast::Expr::Nested(inner) = expr {
        expr = inner;
    }
    matches!(expr, ast::Expr::Value(value) if value.value == ast::Value::Null)
}

fn check_boolean_argument(expr: &ast::Expr, data_type: Type) -> Result<()> {
    if data_type == Type::Bool || is_untyped_null(expr) {
        return Ok(());
    }
    if let Some(text) = parser::postgres::untyped_string(expr) {
        return parser::postgres::parse_boolean(text)
            .map(|_| ())
            .ok_or_else(|| Error::SqlState {
                code: "22P02",
                message: "invalid text value for PostgreSQL boolean".into(),
            });
    }
    Err(Error::SqlState {
        code: "42804",
        message: "boolean operator requires boolean arguments".into(),
    })
}

pub fn is_count_star(function: &ast::Function) -> bool {
    if function.over.is_some()
        || function.filter.is_some()
        || function.null_treatment.is_some()
        || !function.within_group.is_empty()
        || !matches!(function.parameters, ast::FunctionArguments::None)
    {
        return false;
    }
    let Ok(name) = relation_name(&function.name) else {
        return false;
    };
    let count = match name.as_slice() {
        [name] => name == "count",
        [schema, name] => schema == "pg_catalog" && name == "count",
        _ => false,
    };
    count
        && matches!(&function.args,
            ast::FunctionArguments::List(args) if args.duplicate_treatment.is_none()
                && args.clauses.is_empty()
                && matches!(args.args.as_slice(), [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Wildcard)])
        )
}

fn resolve_column(parts: &[ast::Ident], relations: &[Relation]) -> Result<ResultColumn> {
    let (relation, column) = column_position(parts, relations)?;
    Ok(relations[relation].columns[column].clone())
}

/// Resolves a column consistently for description and row evaluation.
pub fn column_position(parts: &[ast::Ident], relations: &[Relation]) -> Result<(usize, usize)> {
    let path: Vec<String> = parts.iter().map(identifier).collect();
    let (name, qualifier) = path
        .split_last()
        .ok_or_else(|| Error::Syntax("empty column reference".into()))?;
    let qualified = relations
        .iter()
        .enumerate()
        .filter(|(_, relation)| relation.name.ends_with(qualifier));
    let depth = if qualifier.is_empty() {
        qualified
            .clone()
            .filter(|(_, relation)| relation.columns.iter().any(|column| &column.name == name))
            .map(|(_, relation)| relation.scope_depth)
            .min()
    } else {
        qualified
            .clone()
            .map(|(_, relation)| relation.scope_depth)
            .min()
    };
    let mut candidates = qualified
        .filter(|(_, relation)| Some(relation.scope_depth) == depth)
        .flat_map(|(relation, binding)| {
            binding
                .columns
                .iter()
                .enumerate()
                .filter_map(move |(column, binding)| {
                    (&binding.name == name).then_some((relation, column))
                })
        });
    let column = candidates
        .next()
        .ok_or_else(|| Error::NotFound(format!("column {}", path.join("."))))?;
    if candidates.next().is_some() {
        return Err(Error::Invalid(format!(
            "ambiguous column {}",
            path.join(".")
        )));
    }
    Ok(column)
}

fn describe_value(
    value: &ast::Value,
    parameter_type: &dyn Fn(usize) -> Option<Type>,
) -> Result<ResultColumn> {
    let (data_type, nullable) = match value {
        ast::Value::Null => (Type::Text, true),
        ast::Value::Boolean(_) => (Type::Bool, false),
        ast::Value::Number(number, _) => (number_type(number, false), false),
        ast::Value::SingleQuotedString(_)
        | ast::Value::DollarQuotedString(_)
        | ast::Value::EscapedStringLiteral(_)
        | ast::Value::UnicodeStringLiteral(_) => (Type::Text, false),
        ast::Value::Placeholder(slot) => {
            let parameter = slot
                .strip_prefix('$')
                .and_then(|index| index.parse::<usize>().ok())
                .and_then(|index| index.checked_sub(1))
                .and_then(parameter_type);
            (
                parameter.ok_or_else(|| Error::Invalid(format!("no type for parameter {slot}")))?,
                true,
            )
        }
        _ => return Err(Error::NotSupport("unsupported PostgreSQL literal".into())),
    };
    Ok(ResultColumn::expression("?column?", data_type, nullable))
}

fn number_type(number: &str, negated: bool) -> Type {
    let integer = number.parse::<i128>().ok().and_then(|integer| {
        if negated {
            integer.checked_neg()
        } else {
            Some(integer)
        }
    });
    match integer {
        Some(integer) if i32::try_from(integer).is_ok() => Type::Int4,
        Some(integer) if i64::try_from(integer).is_ok() => Type::Int8,
        _ => Type::Numeric,
    }
}

pub fn describe_type(
    data_type: &ast::DataType,
    name: &str,
    nullable: bool,
) -> Result<ResultColumn> {
    let pg_type = pg_type_of(data_type)?;
    let mut column = ResultColumn::expression(name, pg_type, nullable);
    apply_type_modifier(data_type, &mut column)?;
    Ok(column)
}

fn pg_type_of(data_type: &ast::DataType) -> Result<Type> {
    if let Some(ty) = numeric_type_of(data_type) {
        return Ok(ty);
    }
    if let Some(ty) = temporal_type_of(data_type) {
        return Ok(ty);
    }
    container_type_of(data_type)
}

fn numeric_type_of(data_type: &ast::DataType) -> Option<Type> {
    use ast::{DataType, ExactNumberInfo};
    Some(match data_type {
        DataType::Bool | DataType::Boolean => Type::Bool,
        DataType::SmallInt(_) | DataType::Int2(_) => Type::Int2,
        DataType::Int(_) | DataType::Int4(_) | DataType::Integer(_) => Type::Int4,
        DataType::Int8(_) | DataType::BigInt(_) => Type::Int8,
        DataType::Float4 | DataType::Real | DataType::Float(ExactNumberInfo::Precision(1..=24)) => {
            Type::Float4
        }
        DataType::Float8
        | DataType::Float(ExactNumberInfo::None | ExactNumberInfo::Precision(25..=53))
        | DataType::Double(_)
        | DataType::DoublePrecision => Type::Float8,
        DataType::Numeric(_) | DataType::Decimal(_) | DataType::Dec(_) => Type::Numeric,
        DataType::Text => Type::Text,
        DataType::Regclass => Type::Regclass,
        _ => return None,
    })
}

fn temporal_type_of(data_type: &ast::DataType) -> Option<Type> {
    use ast::DataType;
    Some(match data_type {
        DataType::Date => Type::Date,
        DataType::Time(_, ast::TimezoneInfo::None | ast::TimezoneInfo::WithoutTimeZone) => {
            Type::Time
        }
        DataType::Timestamp(_, ast::TimezoneInfo::WithTimeZone | ast::TimezoneInfo::Tz) => {
            Type::TimestampTz
        }
        DataType::Timestamp(_, _) => Type::Timestamp,
        _ => return None,
    })
}

fn container_type_of(data_type: &ast::DataType) -> Result<Type> {
    use ast::DataType;
    match data_type {
        DataType::Float(_) => Err(Error::Invalid(
            "FLOAT precision must be between 1 and 53".into(),
        )),
        DataType::Varchar(_) | DataType::CharacterVarying(_) | DataType::CharVarying(_) => {
            Ok(Type::Varchar)
        }
        DataType::Array(ast::ArrayElemTypeDef::SquareBracket(element, None)) => {
            describe_array_element_type(data_type, element)
        }
        DataType::Custom(ident, modifiers) if modifiers.is_empty() => custom_type(data_type, ident),
        _ => Err(unsupported_type(data_type)),
    }
}

fn describe_array_element_type(data_type: &ast::DataType, element: &ast::DataType) -> Result<Type> {
    describe_type(element, "", true)?
        .data_type
        .array_type()
        .ok_or_else(|| unsupported_type(data_type))
}

fn custom_type(data_type: &ast::DataType, ident: &ast::ObjectName) -> Result<Type> {
    let parts = relation_name(ident)?;
    let name = match parts.as_slice() {
        [name] => name,
        [schema, name] if schema == "pg_catalog" => name,
        _ => return Err(unsupported_type(data_type)),
    };
    const CUSTOM: &[(&str, Type)] = &[
        ("inet", Type::Inet),
        ("name", Type::Name),
        ("oid", Type::Oid),
        ("int2vector", Type::Int2Vector),
        ("tid", Type::Tid),
        ("xid", Type::Xid),
        ("regclass", Type::Regclass),
    ];
    CUSTOM
        .iter()
        .find_map(|(candidate, ty)| (*candidate == name.as_str()).then_some(*ty))
        .ok_or_else(|| unsupported_type(data_type))
}

fn unsupported_type(data_type: &ast::DataType) -> Error {
    Error::NotSupport(format!("unsupported PostgreSQL type {data_type}"))
}

fn apply_type_modifier(data_type: &ast::DataType, column: &mut ResultColumn) -> Result<()> {
    use ast::{DataType, ExactNumberInfo};
    match data_type {
        DataType::Numeric(info) | DataType::Decimal(info) | DataType::Dec(info) => {
            let (precision, scale) = match *info {
                ExactNumberInfo::None => return Ok(()),
                ExactNumberInfo::Precision(precision) => (precision, 0),
                ExactNumberInfo::PrecisionAndScale(precision, scale) => (precision, scale),
            };
            if !(1..=1000).contains(&precision) || !(0..=precision as i64).contains(&scale) {
                return Err(Error::Invalid("invalid NUMERIC precision or scale".into()));
            }
            column.type_modifier = ((precision as i32) << 16 | scale as i32) + 4;
        }
        DataType::Varchar(Some(length))
        | DataType::CharacterVarying(Some(length))
        | DataType::CharVarying(Some(length)) => {
            let ast::CharacterLength::IntegerLength { length, .. } = length else {
                return Err(Error::NotSupport(format!(
                    "unsupported PostgreSQL length {length}"
                )));
            };
            column.type_modifier = i32::try_from(*length)
                .ok()
                .and_then(|length| length.checked_add(4))
                .ok_or_else(|| Error::Invalid("varchar type modifier is out of range".into()))?;
        }
        DataType::Time(Some(precision), _) | DataType::Timestamp(Some(precision), _)
            if *precision <= 6 =>
        {
            column.type_modifier = *precision as i32;
        }
        _ => {}
    }
    Ok(())
}

fn arithmetic_type(left: Type, right: Type) -> Result<Type> {
    let order = [
        Type::Int2,
        Type::Int4,
        Type::Int8,
        Type::Numeric,
        Type::Float4,
        Type::Float8,
    ];
    let left = order.iter().position(|data_type| *data_type == left);
    let right = order.iter().position(|data_type| *data_type == right);
    match (left, right) {
        (Some(left), Some(right)) => Ok(order[left.max(right)]),
        _ => Err(Error::Invalid(
            "PostgreSQL arithmetic requires numeric types".into(),
        )),
    }
}

#[cfg(test)]
#[path = "postgres_tests_ut.rs"]
mod tests;
