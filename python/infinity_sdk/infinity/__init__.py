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

# import importlib.metadata
#
# __version__ = importlib.metadata.version("infinity_sdk")

import logging

# import pkg_resources
# __version__ = pkg_resources.get_distribution("infinity_sdk").version
from infinity.common import (
    LOCAL_HOST,
    LOCAL_INFINITY_PATH,
    URI,
    InfinityException,
    NetworkAddress,
)
from infinity.errors import ErrorCode
from infinity.filter_utils import quote_string_literal, regex_filter
from infinity.infinity import InfinityConnection
from infinity.remote_thrift.infinity import RemoteThriftInfinityConnection

__all__ = [
    "LOCAL_HOST",
    "LOCAL_INFINITY_PATH",
    "URI",
    "ErrorCode",
    "InfinityConnection",
    "InfinityException",
    "NetworkAddress",
    "RemoteThriftInfinityConnection",
    "connect",
    "quote_string_literal",
    "regex_filter",
]


def connect(
    uri=LOCAL_HOST,
    logger: logging.Logger = None,
    timeout: float | None = None,
) -> InfinityConnection:
    """Open a connection.

    `timeout` is a per-socket I/O timeout in seconds, applied to the initial
    handshake and every later request (and automatic reconnect). Omitted (the
    default) keeps the historical behaviour of waiting indefinitely.
    """
    if isinstance(uri, NetworkAddress):
        return RemoteThriftInfinityConnection(uri, logger, timeout=timeout)
    else:
        raise InfinityException(ErrorCode.INVALID_SERVER_ADDRESS, f"Unknown uri: {uri}")
