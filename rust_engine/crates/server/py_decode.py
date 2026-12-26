#!/usr/bin/env python3
"""Decodes a Thrift `Connect` CALL message (TBinaryProtocol) from stdin using the
authoritative generated Python codec, proving the Rust wire bytes are readable by
the SDK. Run:
    cargo run -q -p server --bin emit-connect-call | python3 py_decode.py
"""

import sys

from _thrift_decode import InfinityService, read_message


def main():
    name, mtype, seqid, args = read_message(
        sys.stdin.buffer.read(), InfinityService.Connect_args
    )
    cv = args.request.client_version
    print(f"method={name} type={mtype} seq={seqid} client_version={cv}")
    expected = 37
    if name == "Connect" and cv == expected:
        print("PY_DECODE_OK")
        sys.exit(0)
    print(f"PY_DECODE_FAIL (expected Connect/{expected})")
    sys.exit(1)


if __name__ == "__main__":
    main()
