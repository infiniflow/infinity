from infinity.common import ConflictType, InfinityException
from infinity.errors import ErrorCode
from infinity.remote_thrift.infinity_thrift_rpc import ttypes


def to_create_conflict(conflict_type):
    match conflict_type:
        case ConflictType.Error:
            return ttypes.CreateConflict.Error
        case ConflictType.Ignore:
            return ttypes.CreateConflict.Ignore
        case ConflictType.Replace:
            return ttypes.CreateConflict.Replace
        case _:
            raise InfinityException(
                ErrorCode.INVALID_CONFLICT_TYPE, "Invalid conflict type"
            )


def to_drop_conflict(conflict_type):
    match conflict_type:
        case ConflictType.Error:
            return ttypes.DropConflict.Error
        case ConflictType.Ignore:
            return ttypes.DropConflict.Ignore
        case _:
            raise InfinityException(
                ErrorCode.INVALID_CONFLICT_TYPE, "Invalid conflict type"
            )


def check_response(res):
    if res.error_code == ErrorCode.OK:
        return res
    raise InfinityException(res.error_code, res.error_msg)
