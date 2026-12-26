#!/usr/bin/env python3
"""Decodes a `list<ColumnField>` (TBinaryProtocol) from stdin using the
authoritative generated Python codec. Run:
    cargo run -q -p server --bin emit-select-columns | python3 py_decode_columns.py
"""

import sys

from _thrift_decode import decode_buffer, ttypes


def main():
    data = sys.stdin.buffer.read()
    proto = decode_buffer(data)
    _etype, size = proto.readListBegin()
    fields = []
    for _ in range(size):
        cf = ttypes.ColumnField()
        cf.read(proto)
        fields.append(cf)
    proto.readListEnd()
    for cf in fields:
        print(
            f"name={cf.column_name} type={cf.column_type} vecs={len(cf.column_vectors)} masks={cf.bitmasks}"
        )
    ok = (
        len(fields) == 2
        and fields[0].column_name == "id"
        and fields[1].bitmasks == [True, False]
    )
    print("PY_COLUMNS_OK" if ok else "PY_COLUMNS_FAIL")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
