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

import warnings

from infinity.common import InfinityException
from infinity.errors import ErrorCode

_BINARY_EXPR_TO_PASER = {
    "eq": "=",
    "gt": ">",
    "lt": "<",
    "gte": ">=",
    "lte": "<=",
    "neq": "!=",
    "and": "and",
    "or": "or",
    "add": "+",
    "sub": "-",
    "mul": "*",
    "div": "/",
    "mod": "%",
    "jsonextract": "json_extract",
    "jsonextractstring": "json_extract_string",
    "jsonextractint": "json_extract_int",
    "jsonextractdouble": "json_extract_double",
    "jsonextractbool": "json_extract_bool",
    "jsonextractisnull": "json_extract_isnull",
    "jsonexistspath": "json_exists_path",
    "jsoncontains": "json_contains",
    "like": "like",
    "notlike": "not_like",
}


def binary_exp_to_paser_exp(binary_expr_key) -> str:
    result = _BINARY_EXPR_TO_PASER.get(binary_expr_key)
    if result is None:
        raise InfinityException(
            ErrorCode.INVALID_EXPRESSION,
            f"unknown binary expression: {binary_expr_key}",
        )
    return result


def deprecated_api(message):
    warnings.warn(message, DeprecationWarning, stacklevel=2)
