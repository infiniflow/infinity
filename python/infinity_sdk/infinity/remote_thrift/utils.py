# Copyright(C) 2023 InfiniFlow, Inc. All rights reserved.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#      https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

import functools
import inspect
import re
from typing import Any

import numpy as np
import pandas as pd
import polars as pl
import sqlglot.expressions as exp
from sqlglot import condition

from infinity.common import Array, InfinityException, SparseVector
from infinity.errors import ErrorCode
from infinity.remote_thrift.infinity_thrift_rpc import ttypes
from infinity.remote_thrift.types import build_result, logic_type_to_dtype
from infinity.utils import binary_exp_to_paser_exp


def map_sqlglot_type_to_infinity_type(type_name: str) -> ttypes.DataType:
    """
    Map sqlglot type names to Infinity DataType.

    Args:
        type_name: Type name from sqlglot (e.g., 'TEXT', 'INT', 'FLOAT', etc.)

    Returns:
        DataType object with the corresponding LogicType
    """
    data_type = ttypes.DataType()

    # Map sqlglot type names to Infinity LogicType
    type_mapping = {
        "TEXT": ttypes.LogicType.Varchar,
        "INT": ttypes.LogicType.Integer,
        "INTEGER": ttypes.LogicType.Integer,
        "TINYINT": ttypes.LogicType.TinyInt,
        "SMALLINT": ttypes.LogicType.SmallInt,
        "BIGINT": ttypes.LogicType.BigInt,
        "HUGEINT": ttypes.LogicType.HugeInt,
        "FLOAT": ttypes.LogicType.Float,
        "DOUBLE": ttypes.LogicType.Double,
        "DECIMAL": ttypes.LogicType.Decimal,
        "VARCHAR": ttypes.LogicType.Varchar,
        "BOOL": ttypes.LogicType.Boolean,
        "BOOLEAN": ttypes.LogicType.Boolean,
        "DATE": ttypes.LogicType.Date,
        "TIME": ttypes.LogicType.Time,
        "DATETIME": ttypes.LogicType.DateTime,
        "TIMESTAMP": ttypes.LogicType.Timestamp,
        "INTERVAL": ttypes.LogicType.Interval,
        "ARRAY": ttypes.LogicType.Array,
        "JSON": ttypes.LogicType.Json,
    }

    type_name_upper = type_name.upper()
    if type_name_upper not in type_mapping:
        raise InfinityException(
            ErrorCode.INVALID_DATA_TYPE, f"Unknown type for CAST: {type_name}"
        )

    data_type.logic_type = type_mapping[type_name_upper]
    return data_type


def column_expr_to_string(column_expr: ttypes.ColumnExpr) -> str:
    if column_expr.column_name:
        return str(".".join(column_expr.column_name))
    if column_expr.star:
        return "*"
    return ""


def _constant_to_string(constant):
    if constant.literal_type == ttypes.LiteralType.String:
        return constant.str_value
    field = {
        ttypes.LiteralType.Boolean: "bool_value",
        ttypes.LiteralType.Int64: "i64_value",
        ttypes.LiteralType.Double: "f64_value",
        ttypes.LiteralType.IntegerArray: "i64_array_value",
        ttypes.LiteralType.DoubleArray: "f64_array_value",
        ttypes.LiteralType.IntegerTensor: "i64_tensor_value",
        ttypes.LiteralType.DoubleTensor: "f64_tensor_value",
        ttypes.LiteralType.IntegerTensorArray: "i64_tensor_array_value",
        ttypes.LiteralType.DoubleTensorArray: "f64_tensor_array_value",
        ttypes.LiteralType.SparseIntegerArray: "i64_array_idx",
    }.get(constant.literal_type)
    if field is None:
        return None
    return str(getattr(constant, field))


def _function_to_string(function_expr):
    arguments_str = ", ".join(
        parsed_expression_to_string(argument) for argument in function_expr.arguments
    )
    return f"{function_expr.function_name}({arguments_str})"


def _between_to_string(between_expr):
    value_str = parsed_expression_to_string(between_expr.value)
    upper_bound_str = parsed_expression_to_string(between_expr.upper_bound)
    lower_bound_str = parsed_expression_to_string(between_expr.lower_bound)
    return f"between({value_str}, {lower_bound_str}, {upper_bound_str})"


def _in_to_string(in_expr):
    arguments_str = ", ".join(
        parsed_expression_to_string(argument) for argument in in_expr.arguments
    )
    left_expr_str = parsed_expression_to_string(in_expr.left_operand)
    operator = "IN" if in_expr.in_type else "NOT IN"
    return f"{left_expr_str} {operator} ({arguments_str})"


def parsed_expression_to_string(expr: ttypes.ParsedExpr) -> str:
    if expr is None:
        return ""
    expr_type = expr.type
    if expr_type.constant_expr:
        text = _constant_to_string(expr_type.constant_expr)
        if text is not None:
            return text
    if expr_type.column_expr:
        return column_expr_to_string(expr_type.column_expr)
    if expr_type.function_expr:
        return _function_to_string(expr_type.function_expr)
    if expr_type.between_expr:
        return _between_to_string(expr_type.between_expr)
    if expr_type.knn_expr:
        return f"match_dense(column={column_expr_to_string(expr_type.knn_expr.column_expr)}, top={expr_type.knn_expr.topn})"
    if expr_type.match_sparse_expr:
        return f"match_sparse(column={column_expr_to_string(expr_type.match_sparse_expr.column_expr)}, top={expr_type.match_sparse_expr.topn})"
    if expr_type.match_tensor_expr:
        return f"match_tensor(column={column_expr_to_string(expr_type.match_tensor_expr.column_expr)}, top={expr_type.match_tensor_expr.topn})"
    if expr_type.match_expr:
        return f"match_text(column={column_expr_to_string(expr_type.match_expr.column_expr)}, top={expr_type.match_expr.topn})"
    if expr_type.fusion_expr:
        return f"fusion(method={expr_type.fusion_expr.method}, options={expr_type.fusion_expr.options_text})"
    if expr_type.search_expr:
        return "search()"
    if expr_type.in_expr:
        return _in_to_string(expr_type.in_expr)
    return ""


def search_to_string(search_expr: ttypes.SearchExpr) -> str:
    exprs = []
    if search_expr.match_exprs:
        for match_expr in search_expr.match_exprs:
            exprs.append(generic_match_to_string(match_expr))

    if search_expr.fusion_exprs:
        for fusion_expr in search_expr.fusion_exprs:
            exprs.append(fusion_to_string(fusion_expr))

    if not exprs:
        raise InfinityException(
            ErrorCode.INVALID_EXPRESSION, "Invalid search expression"
        )

    return ", ".join(exprs)


def fusion_to_string(fusion_expr: ttypes.FusionExpr) -> str:
    # 1: string method,
    # 2: string options_text,
    # 3: optional MatchTensorExpr optional_match_tensor_expr,
    match_tensor_expr_str = None
    if fusion_expr.optional_match_tensor_expr:
        column_expr_str = column_expr_to_string(
            fusion_expr.optional_match_tensor_expr.column_expr
        )
        match_tensor_expr_str = f"match_tensor(column={column_expr_str}, top={fusion_expr.optional_match_tensor_expr.topn})"

    if match_tensor_expr_str:
        return f"fusion(name={fusion_expr.method}, options={fusion_expr.options_text}, optional_match_tensor={match_tensor_expr_str})"
    else:
        return f"fusion(name={fusion_expr.method}, options={fusion_expr.options_text})"


def generic_match_to_string(generic_match_expr: ttypes.GenericMatchExpr) -> str:
    if generic_match_expr.match_vector_expr:
        column_expr_str = column_expr_to_string(
            generic_match_expr.match_vector_expr.column_expr
        )
        return f"match_dense(column={column_expr_str}, top={generic_match_expr.match_vector_expr.topn})"

    if generic_match_expr.match_sparse_expr:
        column_expr_str = column_expr_to_string(
            generic_match_expr.match_sparse_expr.column_expr
        )
        return f"match_sparse(column={column_expr_str}, top={generic_match_expr.match_sparse_expr.topn})"

    if generic_match_expr.match_tensor_expr:
        column_expr_str = column_expr_to_string(
            generic_match_expr.match_tensor_expr.column_expr
        )
        return f"match_tensor(column={column_expr_str}, top={generic_match_expr.match_tensor_expr.topn})"

    if generic_match_expr.match_text_expr:
        return f"match_text(fields='{generic_match_expr.match_text_expr.fields}', matching_text='{generic_match_expr.match_text_expr.matching_text}', options='{generic_match_expr.match_text_expr.options_text}')"


def _make_escape_expr(escape_char=None):
    """Create escape expression, using explicit escape char if provided."""
    escape_expr = ttypes.ParsedExpr()
    escape_constant = ttypes.ConstantExpr()
    escape_constant.literal_type = ttypes.LiteralType.String
    # Use explicit escape char or default to backslash
    # escape_char may be a sqlglot Literal or a string
    if escape_char is not None:
        if hasattr(escape_char, "output_name"):
            escape_value = escape_char.output_name
        else:
            escape_value = str(escape_char)
    else:
        escape_value = "\\"
    escape_constant.str_value = escape_value
    escape_expr_type = ttypes.ParsedExprType()
    escape_expr_type.constant_expr = escape_constant
    escape_expr.type = escape_expr_type
    return escape_expr


def _function_parsed_expr(function_name: str, arguments) -> ttypes.ParsedExpr:
    function_expr = ttypes.FunctionExpr(
        function_name=function_name, arguments=arguments
    )
    return ttypes.ParsedExpr(type=ttypes.ParsedExprType(function_expr=function_expr))


def _constant_parsed_expr(constant: ttypes.ConstantExpr) -> ttypes.ParsedExpr:
    return ttypes.ParsedExpr(type=ttypes.ParsedExprType(constant_expr=constant))


def _parse_like_expr(function_name, like_node, escape_char):
    return _function_parsed_expr(
        function_name,
        [
            parse_expr(like_node.args["this"]),
            parse_expr(like_node.args["expression"]),
            _make_escape_expr(escape_char),
        ],
    )


def _parse_like(like_node, escape_char=None):
    """Parse a Like node into a ParsedExpr."""
    # sqlglot >= 30.x parses NOT LIKE as a Like node with negate=True instead
    # of wrapping it in a Not node, so the negation must be read off the node.
    function_name = binary_exp_to_paser_exp(
        "notlike" if like_node.args.get("negate") else "like"
    )
    return _parse_like_expr(function_name, like_node, escape_char)


def _parse_not_like(like_node, escape_char=None):
    """Parse a NOT LIKE node into a ParsedExpr."""
    return _parse_like_expr(binary_exp_to_paser_exp("notlike"), like_node, escape_char)


def _json_path_to_string(path):
    result = ""
    for part in path.expressions:
        if isinstance(part, exp.JSONPathRoot):
            result += "$"
        elif isinstance(part, exp.JSONPathKey):
            key = part.this
            if (
                not isinstance(key, str)
                or not key
                or any(char in key for char in ".[]")
            ):
                return None
            result += "." + key
        elif (
            isinstance(part, exp.JSONPathSubscript)
            and type(part.this) is int
            and part.this >= 0
        ):
            result += f"[{part.this}]"
        else:
            return None
    return result if result.startswith("$") else None


def _json_operator_path(path):
    """Convert supported SQLGlot JSON paths to the server's dot/index syntax.

    A string literal is already the path the caller wrote, so it passes
    through untouched: ``json_extract(c3, '$.2')`` names a numeric key, which
    refuses the ``$.`` rewrite below but is a legal server path. Only the
    ``->`` / ``->>`` operators, where SQLGlot has parsed the key into a
    JSONPath, go through the key-by-key rewrite.
    """
    if isinstance(path, exp.Literal) and path.is_string:
        key = path.this
        if key:
            return key if key.startswith("$") else "$." + key
    elif isinstance(path, exp.JSONPath):
        result = _json_path_to_string(path)
        if result is not None:
            return result
    raise InfinityException(
        ErrorCode.INVALID_EXPRESSION, "Unsupported JSON operator path"
    )


_SPECIAL_COLUMN_FUNCTIONS = {
    "_row_id": "row_id",
    "_create_timestamp": "create_timestamp",
    "_delete_timestamp": "delete_timestamp",
    "_score": "score",
    "_similarity": "similarity",
    "_distance": "distance",
    "_score_factors": "score_factors",
    "_similarity_factors": "similarity_factors",
    "_distance_factors": "distance_factors",
}


def _condition_child(node, fn):
    return fn(node) if fn else traverse_conditions(node)


def _handle_alias(cons, fn):
    if not isinstance(cons, exp.Alias):
        return None
    expr = traverse_conditions(cons.args["this"])
    expr.alias_name = cons.alias
    return expr


def _handle_like(cons, fn):
    if isinstance(cons, exp.Escape):
        return _parse_like(cons.args["this"], cons.args.get("expression"))
    if isinstance(cons, exp.Not) and isinstance(cons.args["this"], exp.Escape):
        raw_escape = cons.args["this"]
        return _parse_not_like(
            raw_escape.args["this"], raw_escape.args.get("expression")
        )
    if isinstance(cons, exp.Like):
        return _parse_like(cons, None)
    if isinstance(cons, exp.Not) and isinstance(cons.args["this"], exp.Like):
        return _parse_not_like(cons.args["this"], None)
    return None


def _unsupported_is(cons):
    raise InfinityException(
        ErrorCode.INVALID_EXPRESSION,
        f"Unsupported IS expression: {cons}. Only IS NULL / IS NOT NULL are supported.",
    )


def _handle_is(cons, fn):
    if isinstance(cons, exp.Is):
        if not isinstance(cons.args.get("expression"), exp.Null):
            _unsupported_is(cons)
        return _function_parsed_expr("is_null", [_condition_child(cons.this, fn)])
    if isinstance(cons, exp.Not) and isinstance(cons.args["this"], exp.Is):
        inner_is = cons.args["this"]
        if not isinstance(inner_is.args.get("expression"), exp.Null):
            _unsupported_is(cons)
        return _function_parsed_expr(
            "is_not_null", [_condition_child(inner_is.this, fn)]
        )
    return None


def _handle_json_extract(cons, fn):
    if not isinstance(cons, (exp.JSONExtract, exp.JSONExtractScalar)):
        return None
    function_name = (
        "json_extract_string"
        if isinstance(cons, exp.JSONExtractScalar)
        else "json_extract"
    )
    path_sql = _json_operator_path(cons.args["expression"])
    json_source = cons.args["this"]
    while isinstance(json_source, exp.JSONExtract) and not isinstance(
        json_source, exp.JSONExtractScalar
    ):
        path_sql = _json_operator_path(json_source.args["expression"]) + path_sql[1:]
        json_source = json_source.args["this"]
    if isinstance(json_source, exp.JSONExtractScalar):
        raise InfinityException(
            ErrorCode.INVALID_EXPRESSION, "Cannot extract JSON from a scalar result"
        )
    path_expr = _constant_parsed_expr(
        ttypes.ConstantExpr(literal_type=ttypes.LiteralType.String, str_value=path_sql)
    )
    return _function_parsed_expr(function_name, [parse_expr(json_source), path_expr])


def _handle_binary(cons, fn):
    if not isinstance(cons, exp.Binary):
        return None
    function_name = binary_exp_to_paser_exp(cons.key.lower())
    return _function_parsed_expr(
        function_name,
        [_condition_child(cons.left, fn), _condition_child(cons.right, fn)],
    )


def _handle_not(cons, fn):
    if isinstance(cons, exp.Not) and not isinstance(cons.args["this"], exp.In):
        return _function_parsed_expr("not", [_condition_child(cons.this, fn)])
    return None


def _handle_column(cons, fn):
    if not isinstance(cons, exp.Column):
        return None
    name = cons.alias_or_name
    func_name = _SPECIAL_COLUMN_FUNCTIONS.get(name)
    if func_name is not None:
        return _function_parsed_expr(func_name, [])
    column_expr = ttypes.ColumnExpr(star=name == "*", column_name=[name.lower()])
    return ttypes.ParsedExpr(type=ttypes.ParsedExprType(column_expr=column_expr))


def _handle_boolean(cons, fn):
    if not isinstance(cons, exp.Boolean):
        return None
    return _constant_parsed_expr(
        ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.Boolean, bool_value=cons.this
        )
    )


def _handle_literal(cons, fn):
    if not isinstance(cons, exp.Literal):
        return None
    constant_expr = ttypes.ConstantExpr()
    if cons.is_int:
        constant_expr.literal_type = ttypes.LiteralType.Int64
        constant_expr.i64_value = int(cons.output_name)
    elif cons.is_number:
        constant_expr.literal_type = ttypes.LiteralType.Double
        constant_expr.f64_value = float(cons.output_name)
    elif cons.is_string:
        constant_expr.literal_type = ttypes.LiteralType.String
        constant_expr.str_value = cons.output_name
    else:
        raise InfinityException(
            ErrorCode.INVALID_EXPRESSION, f"Unknown literal type: {cons}"
        )
    return _constant_parsed_expr(constant_expr)


def _handle_paren(cons, fn):
    if not isinstance(cons, exp.Paren):
        return None
    return traverse_conditions(cons.this)


def _handle_cast(cons, fn):
    if not isinstance(cons, exp.Cast):
        return None
    expr_arg = parse_expr(cons.args["this"])
    target_type = cons.args["to"]
    type_name = target_type.this
    if hasattr(type_name, "name"):
        type_name = type_name.name
    data_type = map_sqlglot_type_to_infinity_type(type_name)
    cast_expr = ttypes.CastExpr(expr=expr_arg, data_type=data_type)
    return ttypes.ParsedExpr(type=ttypes.ParsedExprType(cast_expr=cast_expr))


def _handle_neg(cons, fn):
    if not isinstance(cons, exp.Neg):
        return None
    return _function_parsed_expr("-", [parse_expr(cons.args["this"])])


def _handle_anonymous(cons, fn):
    if not isinstance(cons, exp.Anonymous):
        return None
    arguments = [parse_expr(arg) for arg in cons.args["expressions"] if arg]
    return _function_parsed_expr(cons.args["this"], arguments)


def _func_name_and_args(cons):
    if isinstance(cons, exp.Substring):
        return cons.key, [
            parse_expr(cons.args["this"]),
            parse_expr(cons.args["start"]),
            parse_expr(cons.args["length"]),
        ]
    if isinstance(cons, exp.Trim):
        func_name = {"LEADING": "ltrim", "TRAILING": "rtrim"}.get(
            cons.args["position"], "trim"
        )
        return func_name, [parse_expr(cons.args["this"])]
    if isinstance(cons, exp.Unnest):
        return cons.key, [parse_expr(arg) for arg in cons.args["expressions"]]
    if isinstance(cons, exp.Length):
        return "char_length", [parse_expr(cons.args["this"])]
    arguments = []
    for arg_key in cons.arg_types:
        arg_value = cons.args.get(arg_key)
        if arg_value is None:
            continue
        if isinstance(arg_value, list):
            arguments.extend(
                parse_expr(arg) for arg in arg_value if isinstance(arg, exp.Expression)
            )
        elif isinstance(arg_value, exp.Expression):
            arguments.append(parse_expr(arg_value))
    if len(arguments) == 0:
        if cons.alias_or_name == "*":
            star_expr = ttypes.ParsedExpr(
                type=ttypes.ParsedExprType(
                    column_expr=ttypes.ColumnExpr(star=True, column_name=[])
                )
            )
            arguments.append(star_expr)
        else:
            arguments.append(parse_expr(cons.args["this"]))
    return cons.key, arguments


def _handle_func(cons, fn):
    if not isinstance(cons, exp.Func):
        return None
    function_name, arguments = _func_name_and_args(cons)
    return _function_parsed_expr(function_name, arguments)


def _between_bound(cons, low, high):
    return exp.And(
        this=exp.GTE(this=cons.this.copy(), expression=low.copy()),
        expression=exp.LTE(this=cons.this.copy(), expression=high.copy()),
    )


def _handle_between(cons, fn):
    if not isinstance(cons, exp.Between):
        return None
    low, high = cons.args["low"], cons.args["high"]
    if cons.args.get("symmetric"):
        return traverse_conditions(
            exp.Or(
                this=_between_bound(cons, low, high),
                expression=_between_bound(cons, high, low),
            )
        )
    return traverse_conditions(_between_bound(cons, low, high))


def _in_parsed_expr(raw_in, in_type):
    left_operand = parse_expr(raw_in.args["this"])
    arguments = [parse_expr(arg) for arg in raw_in.args["expressions"] if arg]
    in_expr = ttypes.InExpr(
        left_operand=left_operand, arguments=arguments, in_type=in_type
    )
    return ttypes.ParsedExpr(type=ttypes.ParsedExprType(in_expr=in_expr))


def _handle_in(cons, fn):
    if isinstance(cons, exp.In):
        return _in_parsed_expr(cons, True)
    if isinstance(cons, exp.Not) and isinstance(cons.args["this"], exp.In):
        return _in_parsed_expr(cons.this, False)
    return None


def _handle_star(cons, fn):
    if not isinstance(cons, exp.Star):
        return None
    column_expr = ttypes.ColumnExpr(star=True, column_name=[])
    return ttypes.ParsedExpr(type=ttypes.ParsedExprType(column_expr=column_expr))


_CONDITION_HANDLERS = (
    _handle_alias,
    _handle_like,
    _handle_is,
    _handle_json_extract,
    _handle_binary,
    _handle_not,
    _handle_column,
    _handle_boolean,
    _handle_literal,
    _handle_paren,
    _handle_cast,
    _handle_neg,
    _handle_anonymous,
    _handle_func,
    _handle_between,
    _handle_in,
    _handle_star,
)


def traverse_conditions(cons: exp.Condition, fn=None) -> ttypes.ParsedExpr:
    for handler in _CONDITION_HANDLERS:
        expr = handler(cons, fn)
        if expr is not None:
            return expr
    raise InfinityException(
        ErrorCode.INVALID_EXPRESSION, f"unknown expression type: {cons}"
    )


def parse_expr(expr) -> ttypes.ParsedExpr:
    try:
        return traverse_conditions(expr, parse_expr)
    except Exception:
        raise InfinityException(
            ErrorCode.INVALID_EXPRESSION, f"unknown expression type: {expr}"
        )


def get_search_optional_filter_from_opt_params(opt_params: dict):
    """Split search optional parameters into (filter_expr, remaining params).

    The caller's dict is left untouched: the "filter" entry used to be
    popped out of it, silently changing data owned by the caller.
    """
    optional_filter = None
    remaining_params = {}
    for k, v in opt_params.items():
        if k.lower() == "filter":
            if optional_filter is not None:
                raise InfinityException(
                    ErrorCode.INVALID_EXPRESSION,
                    "Only one filter is allowed in search optional parameters",
                )
            if not isinstance(v, str):
                raise InfinityException(
                    ErrorCode.INVALID_EXPRESSION,
                    f"Invalid filter expression '{v}', type should be string, but get {type(v)}",
                )
            optional_filter = traverse_conditions(condition(v))
        else:
            remaining_params[k] = v
    return optional_filter, remaining_params


def get_remote_function_expr_from_fde(fde_obj) -> ttypes.FunctionExpr:
    """Create a FunctionExpr for FDE function call."""
    from infinity.common import FDE

    if not isinstance(fde_obj, FDE):
        raise InfinityException(
            ErrorCode.INVALID_EXPRESSION, f"Expected FDE object, got {type(fde_obj)}"
        )

    # Create tensor data constant expression (2D array)
    # Convert 2D array to flat list for tensor representation
    flat_tensor_data = []
    for row in fde_obj.tensor_data:
        flat_tensor_data.extend(row)

    tensor_const_expr = ttypes.ConstantExpr(
        literal_type=ttypes.LiteralType.DoubleArray, f64_array_value=flat_tensor_data
    )

    # Create target dimension constant expression
    dim_const_expr = ttypes.ConstantExpr(
        literal_type=ttypes.LiteralType.Int64, i64_value=fde_obj.target_dimension
    )

    # Create parsed expressions for arguments
    tensor_parsed_expr = ttypes.ParsedExpr(
        type=ttypes.ParsedExprType(constant_expr=tensor_const_expr)
    )

    dim_parsed_expr = ttypes.ParsedExpr(
        type=ttypes.ParsedExprType(constant_expr=dim_const_expr)
    )

    # Create FDE function expression
    function_expr = ttypes.FunctionExpr(
        function_name="fde", arguments=[tensor_parsed_expr, dim_parsed_expr]
    )

    return function_expr


def _normalize_python_value(value):
    # convert numpy types
    if isinstance(value, np.integer):
        return int(value)
    if isinstance(value, np.floating):
        return float(value)
    if isinstance(value, list) and value and isinstance(value[0], np.ndarray):
        if value[0].ndim <= 2:
            return [x.tolist() for x in value]
        raise InfinityException(
            ErrorCode.INVALID_EXPRESSION,
            f"Invalid list member type: {type(value[0])}, ndarray dimension > 2",
        )
    if isinstance(value, list) and len(value) > 0:
        # Normalize numpy scalars in list to native Python types (element-wise check)
        return [
            x.item() if isinstance(x, (np.integer, np.floating, np.longdouble)) else x
            for x in value
        ]
    if isinstance(value, np.ndarray):
        if value.ndim <= 2:
            return value.tolist()
        raise InfinityException(
            ErrorCode.INVALID_EXPRESSION,
            f"Invalid list type: {type(value)}, ndarray dimension > 2",
        )
    return value


def _is_sequence(value):
    return isinstance(value, (list, tuple))


def _all_ints(items):
    return all(isinstance(x, int) for x in items)


def _all_numbers(items):
    return all(isinstance(x, (int, float)) for x in items)


def _all_nonempty_rows(value):
    return all(_is_sequence(row) and len(row) > 0 for row in value)


def _all_nonempty_tensors(value):
    return all(
        _is_sequence(row)
        and len(row) > 0
        and all(_is_sequence(tensor) and len(tensor) > 0 for tensor in row)
        for row in value
    )


def _tensor_constant(value):
    if all(_all_ints(row) for row in value):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.IntegerTensor, i64_tensor_value=value
        )
    if all(_all_numbers(row) for row in value):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.DoubleTensor,
            f64_tensor_value=[[float(x) for x in row] for row in value],
        )
    return None


def _tensor_array_constant(value):
    if all(_all_ints(tensor) for row in value for tensor in row):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.IntegerTensorArray,
            i64_tensor_array_value=value,
        )
    if all(_all_numbers(tensor) for row in value for tensor in row):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.DoubleTensorArray,
            f64_tensor_array_value=[
                [[float(x) for x in tensor] for tensor in row] for row in value
            ],
        )
    return None


def _list_constant_expr(value):
    if not value:
        return None
    if _all_ints(value):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.IntegerArray, i64_array_value=value
        )
    if _all_numbers(value):
        # Any float in the list: store as a double array. Dispatching on
        # the first element alone would label [1, 2.5] an integer array
        # and lose the fractional part.
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.DoubleArray,
            f64_array_value=[float(x) for x in value],
        )
    if _all_nonempty_rows(value):
        constant = _tensor_constant(value)
        if constant is not None:
            return constant
    if _all_nonempty_tensors(value):
        return _tensor_array_constant(value)
    return None


def _sparse_indices_ok(indices):
    return _is_sequence(indices) and len(indices) > 0 and isinstance(indices[0], int)


def _sparse_vector_constant(value):
    indices = value.indices
    values = value.values
    if not _sparse_indices_ok(indices):
        return None
    if values is None:
        raise InfinityException(
            ErrorCode.INVALID_CONSTANT_TYPE,
            "No values! Sparse data does not support bool value type now",
        )
    if not _is_sequence(values) or len(values) == 0:
        return None
    if all(isinstance(v, int) for v in values):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.SparseIntegerArray,
            i64_array_idx=indices,
            i64_array_value=values,
        )
    if all(isinstance(v, (int, float)) for v in values):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.SparseDoubleArray,
            i64_array_idx=indices,
            f64_array_value=[float(v) for v in values],
        )
    return None


def _dict_sparse_constant(value):
    # A sparse vector may also be written as {index: value}, which is
    # the form it comes back in from a query; accept it on the way in
    # too instead of rejecting the SDK's own output.
    if not (
        value
        and all(
            str(index).isdigit() and isinstance(v, (int, float))
            for index, v in value.items()
        )
    ):
        return None
    indices = [int(index) for index in value]
    values = list(value.values())
    if all(isinstance(v, int) for v in values):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.SparseIntegerArray,
            i64_array_idx=indices,
            i64_array_value=values,
        )
    return ttypes.ConstantExpr(
        literal_type=ttypes.LiteralType.SparseDoubleArray,
        i64_array_idx=indices,
        f64_array_value=[float(v) for v in values],
    )


def get_remote_constant_expr_from_python_value(value) -> ttypes.ConstantExpr:
    value = _normalize_python_value(value)
    if isinstance(value, str):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.String, str_value=value
        )
    if value is None:
        return ttypes.ConstantExpr(literal_type=ttypes.LiteralType.Null)
    if isinstance(value, bool):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.Boolean, bool_value=value
        )
    if isinstance(value, int):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.Int64, i64_value=value
        )
    if isinstance(value, float):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.Double, f64_value=value
        )
    if isinstance(value, SparseVector):
        constant = _sparse_vector_constant(value)
    elif isinstance(value, dict):
        constant = _dict_sparse_constant(value)
    elif isinstance(value, Array):
        return ttypes.ConstantExpr(
            literal_type=ttypes.LiteralType.CurlyBracketsArray,
            curly_brackets_array=[
                get_remote_constant_expr_from_python_value(child)
                for child in value.elements
            ],
        )
    elif _is_sequence(value):
        constant = _list_constant_expr(value)
    else:
        constant = None
    if constant is None:
        raise InfinityException(
            ErrorCode.INVALID_EXPRESSION, f"Invalid constant type: {type(value)}"
        )
    return constant


identifier_limit = 65536


def _raise_invalid_name(name_type, error_msg):
    error_code = {
        "Table": ErrorCode.INVALID_TABLE_NAME,
        "Index": ErrorCode.INVALID_INDEX_NAME,
        "Column": ErrorCode.INVALID_COLUMN_NAME,
    }.get(name_type, ErrorCode.INVALID_IDENTIFIER_NAME)
    raise InfinityException(error_code, error_msg)


def check_valid_name(name, name_type: str = "Table"):
    if not isinstance(name, str):
        _raise_invalid_name(
            name_type, f"{name_type} name must be a string, got {type(name)}"
        )
    if not re.match(r"^[a-zA-Z][a-zA-Z0-9_]*$", name):
        _raise_invalid_name(
            name_type,
            f"{name_type} name '{name}' is not valid. It should start with a letter and can contain only letters, numbers and underscores",
        )
    if len(name) > identifier_limit:
        _raise_invalid_name(
            name_type,
            f"{name_type} name '{name}' is too long, maximum length is {identifier_limit}",
        )


def name_validity_check(arg_name: str, name_type: str = "Table"):
    def decorator(func):
        @functools.wraps(func)
        def wrapper(*args, **kwargs):
            if arg_name in kwargs:
                name = kwargs[arg_name]
            else:
                arg_names = list(inspect.signature(func).parameters.keys())
                name = args[arg_names.index(arg_name)]

            try:
                check_valid_name(name, name_type)
                return func(*args, **kwargs)
            except ValueError:
                raise

        return wrapper

    return decorator


def select_res_to_polars(res) -> (pl.DataFrame, Any):
    df_dict = {}
    data_dict, data_type_dict, extra_result = build_result(res)
    for k, v in data_dict.items():
        data_series = pd.Series(v, dtype=logic_type_to_dtype(data_type_dict[k]))
        df_dict[k] = data_series

    return pl.from_pandas(pd.DataFrame(df_dict))


def get_constant_expr(column_info):
    # process constant expression
    default = None
    if "default" in column_info:
        default = column_info["default"]

    if default is None:
        constant_exp = ttypes.ConstantExpr(literal_type=ttypes.LiteralType.Null)
        return constant_exp
    else:
        return get_remote_constant_expr_from_python_value(default)


def get_constraints(column_info: dict) -> list[ttypes.Constraint]:
    if column_info.get("constraints") is None:
        return []
    res = []
    constraints = column_info["constraints"]
    for constraint in constraints:
        constraint = constraint.lower()
        match constraint:
            case "null":
                if ttypes.Constraint.Null not in res:
                    res.append(ttypes.Constraint.Null)
                else:
                    raise InfinityException(
                        ErrorCode.INVALID_CONSTRAINT_TYPE,
                        f"Duplicated constraint: {constraint}",
                    )
            case "not null":
                if ttypes.Constraint.NotNull not in res:
                    res.append(ttypes.Constraint.NotNull)
                else:
                    raise InfinityException(
                        ErrorCode.INVALID_CONSTRAINT_TYPE,
                        f"Duplicated constraint: {constraint}",
                    )
            case "primary key":
                if ttypes.Constraint.PrimaryKey not in res:
                    res.append(ttypes.Constraint.PrimaryKey)
                else:
                    raise InfinityException(
                        ErrorCode.INVALID_CONSTRAINT_TYPE,
                        f"Duplicated constraint: {constraint}",
                    )
            case "unique":
                if ttypes.Constraint.Unique not in res:
                    res.append(ttypes.Constraint.Unique)
                else:
                    raise InfinityException(
                        ErrorCode.INVALID_CONSTRAINT_TYPE,
                        f"Duplicated constraint: {constraint}",
                    )
            case _:
                raise InfinityException(
                    ErrorCode.INVALID_CONSTRAINT_TYPE,
                    f"Unknown constraint: {constraint}",
                )
    return res


def get_embedding_element_type(element_type):
    match element_type:
        case "bit":
            return ttypes.ElementType.ElementBit
        case "float32" | "float" | "f32":
            return ttypes.ElementType.ElementFloat32
        case "float64" | "double" | "f64":
            return ttypes.ElementType.ElementFloat64
        case "float16" | "f16":
            return ttypes.ElementType.ElementFloat16
        case "bfloat16" | "bf16":
            return ttypes.ElementType.ElementBFloat16
        case "uint8" | "u8":
            return ttypes.ElementType.ElementUInt8
        case "int8" | "i8":
            return ttypes.ElementType.ElementInt8
        case "int16" | "i16":
            return ttypes.ElementType.ElementInt16
        case "int32" | "int" | "i32":
            return ttypes.ElementType.ElementInt32
        case "int64" | "i64":
            return ttypes.ElementType.ElementInt64
        case _:
            raise InfinityException(
                ErrorCode.INVALID_EMBEDDING_DATA_TYPE,
                f"Unknown element type: {element_type}",
            )


def get_embedding_type(column_big_info: list[str]) -> ttypes.DataType:
    column_type = ttypes.DataType()
    match column_big_info[0]:
        case "vector":
            column_type.logic_type = ttypes.LogicType.Embedding
        case "multivector":
            column_type.logic_type = ttypes.LogicType.MultiVector
        case "tensor":
            column_type.logic_type = ttypes.LogicType.Tensor
        case "tensorarray":
            column_type.logic_type = ttypes.LogicType.TensorArray
        case _:
            raise InfinityException(
                ErrorCode.INVALID_DATA_TYPE, f"Unknown data type: {column_big_info[0]}"
            )

    length = column_big_info[1]
    element_type = column_big_info[2]

    embedding_type = ttypes.EmbeddingType()
    embedding_type.element_type = get_embedding_element_type(element_type)
    embedding_type.dimension = int(length)

    physical_type = ttypes.PhysicalType()
    physical_type.embedding_type = embedding_type

    column_type.physical_type = physical_type
    return column_type


def get_sparse_type(column_big_info: list[str]) -> ttypes.DataType:
    column_type = ttypes.DataType()
    assert column_big_info[0] == "sparse"
    column_type.logic_type = ttypes.LogicType.Sparse

    length = column_big_info[1]
    value_type = column_big_info[2]
    index_type = column_big_info[3]

    sparse_type = ttypes.SparseType()
    sparse_type.element_type = get_embedding_element_type(value_type)
    if index_type == "int8":
        sparse_type.index_type = ttypes.ElementType.ElementInt8
    elif index_type == "int16":
        sparse_type.index_type = ttypes.ElementType.ElementInt16
    elif index_type == "int32" or index_type == "int":
        sparse_type.index_type = ttypes.ElementType.ElementInt32
    elif index_type == "int64":
        sparse_type.index_type = ttypes.ElementType.ElementInt64
    else:
        raise InfinityException(
            ErrorCode.INVALID_EMBEDDING_DATA_TYPE, f"Unknown index type: {index_type}"
        )
    sparse_type.dimension = int(length)

    physical_type = ttypes.PhysicalType()
    physical_type.sparse_type = sparse_type

    column_type.physical_type = physical_type
    return column_type


def get_data_type(column_info: dict) -> ttypes.DataType:
    if "type" not in column_info:
        raise InfinityException(
            ErrorCode.NO_COLUMN_DEFINED, "Column definition without data type"
        )
    datatype = column_info["type"].lower()
    column_big_info = [item.strip() for item in datatype.split(",")]
    return get_data_type_from_column_big_info(column_big_info)


_PLAIN_LOGIC_TYPES = {
    "int8": ttypes.LogicType.TinyInt,
    "int16": ttypes.LogicType.SmallInt,
    "integer": ttypes.LogicType.Integer,
    "int32": ttypes.LogicType.Integer,
    "int": ttypes.LogicType.Integer,
    "json": ttypes.LogicType.Json,
    "int64": ttypes.LogicType.BigInt,
    "int128": ttypes.LogicType.HugeInt,
    "float": ttypes.LogicType.Float,
    "float32": ttypes.LogicType.Float,
    "double": ttypes.LogicType.Double,
    "float64": ttypes.LogicType.Double,
    "float16": ttypes.LogicType.Float16,
    "bfloat16": ttypes.LogicType.BFloat16,
    "varchar": ttypes.LogicType.Varchar,
    "bool": ttypes.LogicType.Boolean,
    "date": ttypes.LogicType.Date,
    "time": ttypes.LogicType.Time,
    "datetime": ttypes.LogicType.DateTime,
    "timestamp": ttypes.LogicType.Timestamp,
    "interval": ttypes.LogicType.Interval,
}


def _plain_data_type(first_str):
    logic_type = _PLAIN_LOGIC_TYPES.get(first_str)
    if logic_type is None:
        raise InfinityException(
            ErrorCode.INVALID_DATA_TYPE, f"Unknown datatype: {first_str}"
        )
    proto_column_type = ttypes.DataType(logic_type=logic_type)
    if logic_type == ttypes.LogicType.Varchar:
        # `physical_type` is a union: assigning the payload struct
        # directly sends an empty union, which a strict decoder
        # rejects (volo/pilota) and which the reference's field-id
        # reader silently ignores.
        proto_column_type.physical_type = ttypes.PhysicalType(
            varchar_type=ttypes.VarcharType()
        )
    return proto_column_type


def _array_data_type(column_big_info):
    if len(column_big_info) < 2:
        raise InfinityException(
            ErrorCode.INVALID_DATA_TYPE, "No element type for array!"
        )
    array_type = ttypes.DataType(logic_type=ttypes.LogicType.Array)
    array_type.physical_type = ttypes.PhysicalType(
        array_type=ttypes.ArrayType(
            element_data_type=get_data_type_from_column_big_info(column_big_info[1:])
        )
    )
    return array_type


def get_data_type_from_column_big_info(column_big_info: list) -> ttypes.DataType:
    first = column_big_info[0]
    if first in ("vector", "multivector", "tensor", "tensorarray"):
        return get_embedding_type(column_big_info)
    if first == "sparse":
        return get_sparse_type(column_big_info)
    if first == "array":
        return _array_data_type(column_big_info)
    if len(column_big_info) > 1:
        raise InfinityException(
            ErrorCode.INVALID_DATA_TYPE,
            f"Unknown datatype: {column_big_info}, too many arguments",
        )
    return _plain_data_type(first)


def get_ordinary_info(column_info_, column_defs, column_name, index):
    # "c1": {"type": "int", "constraints":["primary key", ...], "default": 1/"asdf"/[1,2]/...}
    # process column definition

    proto_column_def = ttypes.ColumnDef(None, None, None, [], None)
    proto_column_def.id = index
    proto_column_def.name = column_name

    column_info = {}
    for key, value in column_info_.items():
        column_info[key.lower()] = value

    proto_column_def.data_type = get_data_type(column_info)
    proto_column_def.constant_expr = get_constant_expr(column_info)
    proto_column_def.constraints = get_constraints(column_info)
    proto_column_def.comment = column_info.get("comment")
    column_defs.append(proto_column_def)
