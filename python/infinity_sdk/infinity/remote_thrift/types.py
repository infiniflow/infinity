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

import json
import struct
from collections import defaultdict
from datetime import date, datetime, time, timedelta
from typing import Any

import numpy as np
import pandas as pd

from infinity.common import VEC, InfinityException, SparseVector
from infinity.errors import ErrorCode
from infinity.remote_thrift.infinity_thrift_rpc import ttypes
from infinity.remote_thrift.infinity_thrift_rpc.ttypes import (
    ColumnExpr,
    ConstantExpr,
    ElementType,
    EmbeddingData,
    InitParameter,
    LiteralType,
    MatchSparseExpr,
    MatchTensorExpr,
    ParsedExpr,
)


def logic_type_to_dtype(ttype: ttypes.DataType):
    match ttype.logic_type:
        case ttypes.LogicType.Boolean:
            return "boolean"
        case ttypes.LogicType.TinyInt:
            return "Int8"
        case ttypes.LogicType.SmallInt:
            return "Int16"
        case ttypes.LogicType.Integer:
            return "Int32"
        case ttypes.LogicType.BigInt:
            return "Int64"
        case ttypes.LogicType.Float:
            return "Float32"
        case ttypes.LogicType.Double:
            return "Float64"
        case ttypes.LogicType.Float16:
            return "Float32"
        case ttypes.LogicType.BFloat16:
            return "Float32"
        case ttypes.LogicType.Varchar:
            return "string"
        case ttypes.LogicType.Json:
            return "string"
        case ttypes.LogicType.Embedding:
            return object
        case ttypes.LogicType.MultiVector:
            return object
        case ttypes.LogicType.Tensor:
            return object
        case ttypes.LogicType.TensorArray:
            return object
        case ttypes.LogicType.Sparse:
            return object
        case ttypes.LogicType.Date:
            return object
        case ttypes.LogicType.Time:
            return object
        case ttypes.LogicType.DateTime:
            return object
        case ttypes.LogicType.Interval:
            return object
        case ttypes.LogicType.Timestamp:
            return object
        case ttypes.LogicType.Array:
            return object
        case _:
            raise NotImplementedError(f"Unsupported type {ttype}")


def bf16_bytes_to_float32_list(column_vector):
    tmp_u16 = np.frombuffer(column_vector, dtype="<i2")
    result_arr = np.zeros(2 * len(tmp_u16), dtype="<i2")
    result_arr[1::2] = tmp_u16
    view_float32 = result_arr.view("<f4")
    return list(view_float32)


_POD_UNPACK = {
    ttypes.ColumnType.ColumnInt32: ("i", 4),
    ttypes.ColumnType.ColumnInt64: ("q", 8),
    ttypes.ColumnType.ColumnFloat32: ("f", 4),
    ttypes.ColumnType.ColumnFloat64: ("d", 8),
    ttypes.ColumnType.ColumnFloat16: ("e", 2),
    ttypes.ColumnType.ColumnBool: ("?", 1),
    ttypes.ColumnType.ColumnInt8: ("b", 1),
    ttypes.ColumnType.ColumnInt16: ("h", 2),
}

_EMBEDDING_UNPACK = {
    ttypes.ElementType.ElementUInt8: ("B", 1),
    ttypes.ElementType.ElementInt8: ("b", 1),
    ttypes.ElementType.ElementInt16: ("h", 2),
    ttypes.ElementType.ElementInt32: ("i", 4),
    ttypes.ElementType.ElementInt64: ("q", 8),
    ttypes.ElementType.ElementFloat32: ("f", 4),
    ttypes.ElementType.ElementFloat64: ("d", 8),
    ttypes.ElementType.ElementFloat16: ("e", 2),
}


def _with_null_bitmap(data, null_bitmap):
    if null_bitmap and len(null_bitmap) == len(data):
        return [
            value if is_valid else pd.NA for value, is_valid in zip(data, null_bitmap)
        ]
    return data


def _unpack_pod(column_vector, fmt, size):
    return list(struct.unpack(f"<{len(column_vector) // size}{fmt}", column_vector))


def _split_chunks(data, dimension):
    return [data[i : i + dimension] for i in range(0, len(data), dimension)]


def _decode_bit_embedding(column_vector, dimension):
    all_list = list(struct.unpack(f"<{len(column_vector)}B", column_vector))
    if dimension % 8 != 0:
        raise ValueError(f"Unsupported dimension {dimension}")
    sub_dim: int = dimension // 8
    result = []
    for i in range(0, len(all_list), sub_dim):
        mid_res = all_list[i : i + sub_dim]
        mid_res_int: int = 0
        for j in reversed(mid_res):
            mid_res_int = mid_res_int * 256 + j
        result.append([f"\u007b0:0{dimension}b\u007d".format(mid_res_int)[::-1]])
    return result


def _decode_embedding_values(column_vector, element_type, dimension):
    if element_type in _EMBEDDING_UNPACK:
        fmt, size = _EMBEDDING_UNPACK[element_type]
        return _split_chunks(_unpack_pod(column_vector, fmt, size), dimension)
    if element_type == ttypes.ElementType.ElementBFloat16:
        return _split_chunks(bf16_bytes_to_float32_list(column_vector), dimension)
    if element_type == ttypes.ElementType.ElementBit:
        return _decode_bit_embedding(column_vector, dimension)
    raise NotImplementedError(f"Unsupported type {element_type}")


def column_vector_to_list(
    column_type: ttypes.ColumnType,
    column_data_type: ttypes.DataType,
    column_vectors,
    null_bitmap: list[bool] = None,
) -> list[Any, ...]:
    column_vector = b"".join(column_vectors)
    if column_type in _POD_UNPACK:
        fmt, size = _POD_UNPACK[column_type]
        return _with_null_bitmap(_unpack_pod(column_vector, fmt, size), null_bitmap)
    if column_type == ttypes.ColumnType.ColumnRowID:
        return _unpack_pod(column_vector, "q", 8)
    if column_type == ttypes.ColumnType.ColumnBFloat16:
        return _with_null_bitmap(bf16_bytes_to_float32_list(column_vector), null_bitmap)
    if column_type in (ttypes.ColumnType.ColumnVarchar, ttypes.ColumnType.ColumnJson):
        return _with_null_bitmap(list(parse_bytes(column_vector)), null_bitmap)
    if column_type == ttypes.ColumnType.ColumnEmbedding:
        embedding_type = column_data_type.physical_type.embedding_type
        return _decode_embedding_values(
            column_vector, embedding_type.element_type, embedding_type.dimension
        )
    if column_type in (
        ttypes.ColumnType.ColumnMultiVector,
        ttypes.ColumnType.ColumnTensor,
    ):
        return parse_tensor_bytes(column_data_type, column_vector)
    if column_type == ttypes.ColumnType.ColumnTensorArray:
        return parse_tensorarray_bytes(column_data_type, column_vector)
    if column_type == ttypes.ColumnType.ColumnSparse:
        return parse_sparse_bytes(column_data_type, column_vector)
    if column_type == ttypes.ColumnType.ColumnDate:
        return parse_date_bytes(column_vector, null_bitmap)
    if column_type == ttypes.ColumnType.ColumnTime:
        return parse_time_bytes(column_vector, null_bitmap)
    if column_type in (
        ttypes.ColumnType.ColumnDateTime,
        ttypes.ColumnType.ColumnTimestamp,
    ):
        return parse_datetime_bytes(column_vector, null_bitmap)
    if column_type == ttypes.ColumnType.ColumnInterval:
        return parse_interval_bytes(column_vector, null_bitmap)
    if column_type == ttypes.ColumnType.ColumnArray:
        return parse_array_bytes(column_data_type, column_vector)
    raise NotImplementedError(f"Unsupported type {column_type}")


# The server sends NULL cells of these types as zero vectors or empty values
NULL_AS_EMPTY_COLUMN_TYPES = (
    ttypes.ColumnType.ColumnEmbedding,
    ttypes.ColumnType.ColumnMultiVector,
    ttypes.ColumnType.ColumnTensor,
    ttypes.ColumnType.ColumnTensorArray,
    ttypes.ColumnType.ColumnSparse,
    ttypes.ColumnType.ColumnArray,
)


def mask_null_values(data: list[Any], null_bitmap: list[bool] | None) -> list[Any]:
    if null_bitmap and len(null_bitmap) == len(data):
        return [
            value if is_valid else None for value, is_valid in zip(data, null_bitmap)
        ]
    return data


def is_null_slot(null_bitmap: list[bool] | None, index: int, count: int) -> bool:
    # NULL slots can hold any bytes, so they are skipped before decoding
    return bool(null_bitmap) and len(null_bitmap) == count and not null_bitmap[index]


def parse_date_bytes(column_vector, null_bitmap: list[bool] | None = None):
    parsed_list = list(struct.unpack(f"<{len(column_vector) // 4}i", column_vector))
    date_list = []
    epoch = date(1970, 1, 1)
    for i, value in enumerate(parsed_list):
        if is_null_slot(null_bitmap, i, len(parsed_list)):
            date_list.append(pd.NA)
            continue
        date_list.append((epoch + timedelta(days=value)).strftime("%Y-%m-%d"))
    return date_list


def parse_time_bytes(column_vector, null_bitmap: list[bool] | None = None):
    parsed_list = list(struct.unpack(f"<{len(column_vector) // 4}i", column_vector))
    time_list = []
    for i, value in enumerate(parsed_list):
        if is_null_slot(null_bitmap, i, len(parsed_list)):
            time_list.append(pd.NA)
            continue
        hours = (value // 3600) % 24
        minutes = (value % 3600) // 60
        seconds = value % 60
        time_list.append(
            time(hour=hours, minute=minutes, second=seconds).strftime("%H:%M:%S")
        )
    return time_list


def parse_datetime_bytes(column_vector, null_bitmap: list[bool] | None = None):
    parsed_list = list(struct.unpack(f"<{len(column_vector) // 4}i", column_vector))
    datetime_list = []
    epoch = datetime(1970, 1, 1)
    count = len(parsed_list) // 2
    for i in range(0, len(parsed_list), 2):
        if i + 1 < len(parsed_list):
            if is_null_slot(null_bitmap, i // 2, count):
                datetime_list.append(pd.NA)
                continue
            datetime_list.append(
                (
                    epoch + timedelta(days=parsed_list[i], seconds=parsed_list[i + 1])
                ).strftime("%Y-%m-%d %H:%M:%S")
            )
    return datetime_list


def parse_interval_bytes(column_vector, null_bitmap: list[bool] | None = None):
    parsed_list = list(struct.unpack(f"<{len(column_vector) // 4}i", column_vector))
    interval_list = []
    for i, value in enumerate(parsed_list):
        if is_null_slot(null_bitmap, i, len(parsed_list)):
            interval_list.append(pd.NA)
            continue
        interval_list.append(str(timedelta(seconds=value).total_seconds()) + "s")
    return interval_list


def parse_array_bytes(column_data_type: ttypes.DataType, bytes_data):
    results = []
    offset = 0
    while offset < len(bytes_data):
        array_data, offset = parse_single_array_bytes(
            column_data_type, bytes_data, offset
        )
        results.append(array_data)
    return results


_ARRAY_POD_TYPES = {
    ttypes.LogicType.Boolean: (ttypes.ColumnType.ColumnBool, 1),
    ttypes.LogicType.TinyInt: (ttypes.ColumnType.ColumnInt8, 1),
    ttypes.LogicType.SmallInt: (ttypes.ColumnType.ColumnInt16, 2),
    ttypes.LogicType.Integer: (ttypes.ColumnType.ColumnInt32, 4),
    ttypes.LogicType.BigInt: (ttypes.ColumnType.ColumnInt64, 8),
    ttypes.LogicType.Float: (ttypes.ColumnType.ColumnFloat32, 4),
    ttypes.LogicType.Double: (ttypes.ColumnType.ColumnFloat64, 8),
    ttypes.LogicType.Float16: (ttypes.ColumnType.ColumnFloat16, 2),
    ttypes.LogicType.BFloat16: (ttypes.ColumnType.ColumnBFloat16, 2),
    ttypes.LogicType.Date: (ttypes.ColumnType.ColumnDate, 4),
    ttypes.LogicType.Time: (ttypes.ColumnType.ColumnTime, 4),
    ttypes.LogicType.DateTime: (ttypes.ColumnType.ColumnDateTime, 8),
    ttypes.LogicType.Timestamp: (ttypes.ColumnType.ColumnTimestamp, 8),
    ttypes.LogicType.Interval: (ttypes.ColumnType.ColumnInterval, 4),
}


def _embedding_element_byte_size(element_type, dimension):
    if element_type == ttypes.ElementType.ElementBit:
        return dimension // 8
    if element_type in (
        ttypes.ElementType.ElementUInt8,
        ttypes.ElementType.ElementInt8,
    ):
        return dimension
    if element_type in (
        ttypes.ElementType.ElementInt16,
        ttypes.ElementType.ElementFloat16,
        ttypes.ElementType.ElementBFloat16,
    ):
        return dimension * 2
    if element_type in (
        ttypes.ElementType.ElementInt32,
        ttypes.ElementType.ElementFloat32,
    ):
        return dimension * 4
    if element_type in (
        ttypes.ElementType.ElementInt64,
        ttypes.ElementType.ElementFloat64,
    ):
        return dimension * 8
    return None


def parse_single_array_bytes(column_data_type: ttypes.DataType, bytes_data, offset):
    assert column_data_type.logic_type == ttypes.LogicType.Array
    element_data_type: ttypes.DataType = (
        column_data_type.physical_type.array_type.element_data_type
    )
    array_element_cnt = struct.unpack("I", bytes_data[offset : offset + 4])[0]
    offset += 4
    logic_type = element_data_type.logic_type
    parse_single_element_func = {
        ttypes.LogicType.Varchar: parse_single_str_bytes,
        ttypes.LogicType.Json: parse_single_str_bytes,
        ttypes.LogicType.MultiVector: parse_single_tensor_bytes,
        ttypes.LogicType.Tensor: parse_single_tensor_bytes,
        ttypes.LogicType.TensorArray: parse_single_tensorarray_bytes,
        ttypes.LogicType.Sparse: parse_single_sparse_bytes,
        ttypes.LogicType.Array: parse_single_array_bytes,
    }.get(logic_type)
    if parse_single_element_func is not None:
        array_data = []
        for _ in range(array_element_cnt):
            element_data, offset = parse_single_element_func(
                element_data_type, bytes_data, offset
            )
            array_data.append(element_data)
        return array_data, offset

    if logic_type == ttypes.LogicType.Embedding:
        embedding_type = element_data_type.physical_type.embedding_type
        single_pod_element_size = _embedding_element_byte_size(
            embedding_type.element_type, embedding_type.dimension
        )
        if single_pod_element_size is None:
            raise NotImplementedError(f"Unsupported type {element_data_type}")
        tmp_column_type = ttypes.ColumnType.ColumnEmbedding
    else:
        pod = _ARRAY_POD_TYPES.get(logic_type)
        if pod is None:
            raise NotImplementedError(f"Unexpected type {element_data_type}")
        tmp_column_type, single_pod_element_size = pod

    bytes_len = array_element_cnt * single_pod_element_size
    array_data = column_vector_to_list(
        tmp_column_type, element_data_type, [bytes_data[offset : offset + bytes_len]]
    )
    return array_data, offset + bytes_len


def parse_bytes(bytes_data):
    results = []
    offset = 0
    while offset < len(bytes_data):
        string_data, offset = parse_single_str_bytes(None, bytes_data, offset)
        results.append(string_data)
    return results


def parse_single_str_bytes(_, bytes_data, offset):
    length = struct.unpack("I", bytes_data[offset : offset + 4])[0]
    offset += 4
    string_data = bytes_data[offset : offset + length].decode("utf-8")
    offset += length
    return string_data, offset


def parse_tensor_bytes(column_data_type: ttypes.DataType, bytes_data):
    results = []
    offset = 0
    while offset < len(bytes_data):
        tensor_data, offset = parse_single_tensor_bytes(
            column_data_type, bytes_data, offset
        )
        results.append(tensor_data)
    return results


def parse_single_tensor_bytes(column_data_type: ttypes.DataType, bytes_data, offset):
    length = struct.unpack("I", bytes_data[offset : offset + 4])[0]
    offset += 4
    tensor_data = tensor_to_list(column_data_type, bytes_data[offset : offset + length])
    offset += length
    return tensor_data, offset


def parse_tensorarray_bytes(column_data_type: ttypes.DataType, bytes_data):
    results = []
    offset = 0
    while offset < len(bytes_data):
        tensorarray_data, offset = parse_single_tensorarray_bytes(
            column_data_type, bytes_data, offset
        )
        results.append(tensorarray_data)
    return results


def parse_single_tensorarray_bytes(
    column_data_type: ttypes.DataType, bytes_data, offset
):
    tensorarray_data = []
    tensor_n = struct.unpack("I", bytes_data[offset : offset + 4])[0]
    offset += 4
    for _ in range(tensor_n):
        tensor_data, offset = parse_single_tensor_bytes(
            column_data_type, bytes_data, offset
        )
        tensorarray_data.append(tensor_data)
    return tensorarray_data, offset


def tensor_to_list(column_data_type: ttypes.DataType, binary_data) -> list[list[Any]]:
    embedding_type = column_data_type.physical_type.embedding_type
    return _decode_embedding_values(
        binary_data, embedding_type.element_type, embedding_type.dimension
    )


def parse_sparse_bytes(column_data_type: ttypes.DataType, column_vector):
    res = []
    offset = 0
    # print(len(column_vector))
    while offset < len(column_vector):
        sparse_vector, offset = parse_single_sparse_bytes(
            column_data_type, column_vector, offset
        )
        res.append(sparse_vector)
    return res


def parse_single_sparse_bytes(column_data_type: ttypes.DataType, column_vector, offset):
    sparse_type = column_data_type.physical_type.sparse_type
    element_type = sparse_type.element_type
    index_type = sparse_type.index_type
    nnz = struct.unpack("I", column_vector[offset : offset + 4])[0]
    offset += 4
    index_spec = {
        ttypes.ElementType.ElementInt8: ("b", 1),
        ttypes.ElementType.ElementInt16: ("h", 2),
        ttypes.ElementType.ElementInt32: ("i", 4),
        ttypes.ElementType.ElementInt64: ("q", 8),
    }.get(index_type)
    if index_spec is None:
        raise NotImplementedError(f"Unsupported type {index_type}")
    fmt, size = index_spec
    indices = struct.unpack(f"<{nnz}{fmt}", column_vector[offset : offset + nnz * size])
    offset += nnz * size

    if element_type == ttypes.ElementType.ElementBFloat16:
        values = bf16_bytes_to_float32_list(column_vector[offset : offset + nnz * 2])
    else:
        value_spec = {
            ttypes.ElementType.ElementUInt8: ("B", 1),
            ttypes.ElementType.ElementInt8: ("b", 1),
            ttypes.ElementType.ElementInt16: ("h", 2),
            ttypes.ElementType.ElementInt32: ("i", 4),
            ttypes.ElementType.ElementInt64: ("q", 8),
            ttypes.ElementType.ElementFloat32: ("f", 4),
            ttypes.ElementType.ElementFloat64: ("d", 8),
            ttypes.ElementType.ElementFloat16: ("e", 2),
        }.get(element_type)
        if value_spec is None:
            raise NotImplementedError(f"Unsupported type {element_type}")
        fmt, size = value_spec
        values = struct.unpack(
            f"<{nnz}{fmt}", column_vector[offset : offset + nnz * size]
        )
    return SparseVector(list(indices), list(values)).to_dict(), offset


def build_result(
    res: ttypes.SelectResponse,
) -> tuple[dict[str | Any, list[Any, Any]], dict[str | Any, Any], {}]:
    data_dict = {}
    data_type_dict = {}
    column_counter = defaultdict(int)
    for column_def, column_field in zip(res.column_defs, res.column_fields):
        original_column_name = column_def.name
        column_counter[original_column_name] += 1
        column_name = (
            f"{original_column_name}_{column_counter[original_column_name]}"
            if column_counter[original_column_name] > 1
            else original_column_name
        )

        column_type = column_field.column_type
        column_data_type = column_def.data_type
        column_vectors = column_field.column_vectors
        column_bitmasks = column_field.bitmasks

        data_list = column_vector_to_list(
            column_type, column_data_type, column_vectors, column_bitmasks
        )
        if column_type in NULL_AS_EMPTY_COLUMN_TYPES:
            data_list = mask_null_values(data_list, column_bitmasks)
        # data_series = pd.Series(data_list, dtype=logic_type_to_dtype(column_data_type))
        data_dict[column_name] = data_list
        data_type_dict[column_name] = column_data_type

    extra_result = None
    if res.extra_result is not None:
        try:
            extra_result = json.loads(res.extra_result)
        except json.JSONDecodeError:
            pass

    return data_dict, data_type_dict, extra_result


def make_match_tensor_expr(
    vector_column_name: str,
    embedding_data: VEC,
    embedding_data_type: str,
    method_type: str,
    extra_option: str = None,
    filter_expr: ParsedExpr | None = None,
) -> MatchTensorExpr:
    match_tensor_expr = MatchTensorExpr()
    match_tensor_expr.column_expr = ColumnExpr(
        column_name=[vector_column_name], star=False
    )
    match_tensor_expr.search_method = method_type
    match_tensor_expr.extra_options = extra_option
    match_tensor_expr.filter_expr = filter_expr
    data = EmbeddingData()
    if embedding_data_type == "bit":
        raise InfinityException(
            ErrorCode.INVALID_EMBEDDING_DATA_TYPE,
            f"Invalid embedding {embedding_data[0]} type",
        )
    elif embedding_data_type in ["unsigned tinyint", "uint8", "u8"]:
        elem_type = ElementType.ElementUInt8
        data.u8_array_value = np.asarray(embedding_data, dtype=np.uint8).flatten()
    elif embedding_data_type in ["tinyint", "int8", "i8"]:
        elem_type = ElementType.ElementInt8
        data.i8_array_value = np.asarray(embedding_data, dtype=np.int8).flatten()
    elif embedding_data_type in ["smallint", "int16", "i16"]:
        elem_type = ElementType.ElementInt16
        data.i16_array_value = np.asarray(embedding_data, dtype=np.int16).flatten()
    elif embedding_data_type in ["int", "int32", "i32"]:
        elem_type = ElementType.ElementInt32
        data.i32_array_value = np.asarray(embedding_data, dtype=np.int32).flatten()
    elif embedding_data_type in ["bigint", "int64", "i64"]:
        elem_type = ElementType.ElementInt64
        data.i64_array_value = np.asarray(embedding_data, dtype=np.int64).flatten()
    elif embedding_data_type in ["float", "float32", "f32"]:
        elem_type = ElementType.ElementFloat32
        data.f32_array_value = np.asarray(embedding_data, dtype=np.float32).flatten()
    elif embedding_data_type in ["double", "float64", "f64"]:
        elem_type = ElementType.ElementFloat64
        data.f64_array_value = np.asarray(embedding_data, dtype=np.float64).flatten()
    elif embedding_data_type in ["float16", "fp16", "f16"]:
        elem_type = ElementType.ElementFloat16
        data.f16_array_value = np.asarray(embedding_data, dtype=np.float16).flatten()
    elif embedding_data_type in ["bfloat16", "bf16"]:
        elem_type = ElementType.ElementBFloat16
        data.bf16_array_value = np.asarray(embedding_data, dtype=np.float32).flatten()
    else:
        raise InfinityException(
            ErrorCode.INVALID_EMBEDDING_DATA_TYPE,
            f"Invalid embedding {embedding_data[0]} type",
        )

    match_tensor_expr.embedding_data_type = elem_type
    match_tensor_expr.embedding_data = data
    return match_tensor_expr


def _sparse_constant_expr(sparse_data):
    query_sparse_expr = ConstantExpr()

    match sparse_data:
        case SparseVector([int(), *_] as indices, [*values]) if values and all(
            isinstance(v, int) for v in values
        ):
            query_sparse_expr.literal_type = LiteralType.SparseIntegerArray
            query_sparse_expr.i64_array_idx = indices
            query_sparse_expr.i64_array_value = values
        case SparseVector([int(), *_] as indices, [*values]) if values and all(
            isinstance(v, (int, float)) for v in values
        ):
            query_sparse_expr.literal_type = LiteralType.SparseDoubleArray
            query_sparse_expr.i64_array_idx = indices
            query_sparse_expr.f64_array_value = [float(v) for v in values]
        case SparseVector([int(), *_], None):
            raise InfinityException(
                ErrorCode.INVALID_CONSTANT_TYPE,
                "No values! Sparse data does not support bool value type now",
            )
        case dict():
            _fill_sparse_dict_constant(query_sparse_expr, sparse_data)
        case _:
            raise InfinityException(
                ErrorCode.INVALID_CONSTANT_TYPE,
                f"Invalid sparse data type {type(sparse_data)}",
            )
    return query_sparse_expr


def _fill_sparse_dict_constant(query_sparse_expr, sparse_data):
    if len(sparse_data) == 0:
        raise InfinityException(ErrorCode.INVALID_EXPRESSION, "Empty sparse vector")
    sparse_values = list(sparse_data.values())
    if all(isinstance(vv, int) for vv in sparse_values):
        query_sparse_expr.literal_type = LiteralType.SparseIntegerArray
        query_sparse_expr.i64_array_idx = [int(kk) for kk in sparse_data.keys()]
        query_sparse_expr.i64_array_value = [int(vv) for vv in sparse_values]
    elif all(isinstance(vv, (int, float)) for vv in sparse_values):
        # Any float among the values: store as a double sparse array.
        # Dispatching on the first value alone truncated floats via int(vv).
        query_sparse_expr.literal_type = LiteralType.SparseDoubleArray
        query_sparse_expr.i64_array_idx = [int(kk) for kk in sparse_data.keys()]
        query_sparse_expr.f64_array_value = [float(vv) for vv in sparse_values]
    else:
        raise InfinityException(
            ErrorCode.INVALID_EXPRESSION,
            f"Invalid sparse vector value type: {type(next(iter(sparse_data.values())))}",
        )


def make_match_sparse_expr(
    vector_column_name: str,
    sparse_data: SparseVector | dict,
    metric_type: str,
    topn: int,
    opt_params: dict | None = None,
    filter_expr: ParsedExpr | None = None,
):
    column_expr = ColumnExpr(column_name=[vector_column_name], star=False)
    query_sparse_expr = _sparse_constant_expr(sparse_data)

    match_sparse_options = []
    if opt_params is not None:
        for k, v in opt_params.items():
            match_sparse_options.append(InitParameter(param_name=k, param_value=v))

    return MatchSparseExpr(
        column_expr=column_expr,
        query_sparse_expr=query_sparse_expr,
        metric_type=metric_type,
        topn=topn,
        opt_params=match_sparse_options,
        filter_expr=filter_expr,
    )
