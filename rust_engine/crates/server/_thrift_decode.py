"""Shared Thrift setup for the from-stdin protocol decoders."""

import os
import sys

REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
sys.path.append(
    os.path.join(REPO, "python", "infinity_sdk", "infinity", "remote_thrift")
)

from infinity_thrift_rpc import InfinityService, ttypes
from thrift.protocol import TBinaryProtocol
from thrift.transport import TTransport

__all__ = ["InfinityService", "decode_buffer", "read_message", "ttypes"]


def decode_buffer(data):
    return TBinaryProtocol.TBinaryProtocol(TTransport.TMemoryBuffer(data))


def read_message(data, message_type):
    proto = decode_buffer(data)
    name, mtype, seqid = proto.readMessageBegin()
    message = message_type()
    message.read(proto)
    proto.readMessageEnd()
    return name, mtype, seqid, message
