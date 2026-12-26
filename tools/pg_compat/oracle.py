# Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Collect DBX SQL and wire types from a disposable PostgreSQL 14 container."""

import argparse
import asyncio
import json
import struct
import subprocess
import tempfile
import time
from contextlib import asynccontextmanager
from itertools import count
from pathlib import Path

from baseline import SCRATCH, main_database_fixture, pg_url

IMAGE = (
    "postgres@sha256:e7d9e6aac7fe3232f7661da103aebc0ce38b04105b46af5e9edd5ef6bc343f20"
)
MAX_MESSAGE = 16 * 1024 * 1024


def docker(*args):
    return subprocess.check_output(["docker", *args], text=True, timeout=45).strip()


def read_string(body, offset):
    end = body.index(0, offset)
    return body[offset:end].decode(), end + 1


def _frontend_details(kind, body):
    if kind == "P":
        name, offset = read_string(body, 0)
        sql, offset = read_string(body, offset)
        num = struct.unpack_from("!H", body, offset)[0]
        return {
            "statement": name,
            "sql": sql,
            "parameter_oids": list(struct.unpack_from(f"!{num}I", body, offset + 2)),
        }
    if kind == "Q":
        return {"sql": read_string(body, 0)[0]}
    return {}


def _column_details(body):
    num = struct.unpack_from("!H", body)[0]
    offset = 2
    columns = []
    for _ in range(num):
        name, offset = read_string(body, offset)
        _, _, oid, _, modifier, format_code = struct.unpack_from(
            "!IHIhih", body, offset
        )
        offset += 18
        columns.append(
            {"name": name, "oid": oid, "typmod": modifier, "format": format_code}
        )
    return {"columns": columns}


def _backend_details(kind, body):
    if kind == "t":
        num = struct.unpack_from("!H", body)[0]
        return {"parameter_oids": list(struct.unpack_from(f"!{num}I", body, 2))}
    if kind == "T":
        return _column_details(body)
    if kind == "C":
        return {"tag": read_string(body, 0)[0]}
    if kind == "E":
        fields = {
            field[:1]: field[1:].decode(errors="replace")
            for field in body.split(b"\0")
            if field
        }
        return {"sqlstate": fields.get(b"C"), "message": fields.get(b"M")}
    return {}


def details(direction, kind, body):
    if direction == "frontend":
        return _frontend_details(kind, body)
    if direction == "backend":
        return _backend_details(kind, body)
    return {}


async def forward(reader, writer, trace, connection_id, direction):
    while True:
        header = await reader.readexactly(5)
        kind = chr(header[0])
        size = struct.unpack_from("!I", header, 1)[0]
        if not 4 <= size <= MAX_MESSAGE:
            raise ValueError(f"invalid {direction} frame length {size}")
        body = await reader.readexactly(size - 4)
        fields = details(direction, kind, body)
        record = {
            "connection": connection_id,
            "direction": direction,
            "kind": kind,
            **fields,
        }
        print(json.dumps(record, ensure_ascii=False), file=trace, flush=True)
        writer.write(header + body)
        await writer.drain()


async def forward_startup(client_reader, client_writer, server_reader, server_writer):
    while True:
        header = await client_reader.readexactly(4)
        size = struct.unpack("!I", header)[0]
        if not 8 <= size <= 10_000:
            raise ValueError(f"invalid startup length {size}")
        payload = await client_reader.readexactly(size - 4)
        server_writer.write(header + payload)
        await server_writer.drain()
        code = struct.unpack_from("!I", payload)[0]
        if code not in (80877103, 80877104):
            return
        response = await server_reader.readexactly(1)
        client_writer.write(response)
        await client_writer.drain()
        if response != b"N":
            raise ValueError(
                "the wire recorder requires a plaintext PostgreSQL connection"
            )


@asynccontextmanager
async def trace_listener(port, run, listen=0):
    connection_ids = count(1)
    connections = set()
    with (run / "wire.jsonl").open("w") as trace:

        async def handle(client_reader, client_writer):
            connection = asyncio.current_task()
            connections.add(connection)
            server_writer = None
            pumps = []
            try:
                server_reader, server_writer = await asyncio.open_connection(
                    "127.0.0.1", port
                )
                await forward_startup(
                    client_reader, client_writer, server_reader, server_writer
                )
                number = next(connection_ids)
                pumps = [
                    asyncio.create_task(
                        forward(client_reader, server_writer, trace, number, "frontend")
                    ),
                    asyncio.create_task(
                        forward(server_reader, client_writer, trace, number, "backend")
                    ),
                ]
                finished, _ = await asyncio.wait(
                    pumps, return_when=asyncio.FIRST_COMPLETED
                )
                for pump in finished:
                    try:
                        pump.result()
                    except (asyncio.IncompleteReadError, ConnectionResetError):
                        pass
            except (asyncio.IncompleteReadError, ConnectionResetError):
                pass
            finally:
                for pump in pumps:
                    if not pump.done():
                        pump.cancel()
                await asyncio.gather(*pumps, return_exceptions=True)
                client_writer.close()
                if server_writer:
                    server_writer.close()
                connections.discard(connection)

        server = await asyncio.start_server(handle, "127.0.0.1", listen)
        async with server:
            try:
                yield server.sockets[0].getsockname()[1]
            finally:
                for connection in list(connections):
                    connection.cancel()
                await asyncio.gather(*connections, return_exceptions=True)


async def capture(probe, port, run, args=("--oracle-writes",)):
    async with trace_listener(port, run) as proxy_port:
        with (
            (run / "dbx.stdout").open("w") as stdout,
            (run / "dbx.stderr").open("w") as stderr,
        ):
            child = await asyncio.create_subprocess_exec(
                probe, pg_url(proxy_port), *args, stdout=stdout, stderr=stderr
            )
            try:
                return await asyncio.wait_for(child.wait(), timeout=60)
            finally:
                if child.returncode is None:
                    child.kill()
                    await child.wait()


async def record_proxy(port, run, listen=0):
    async with trace_listener(port, run, listen) as proxy_port:
        print(proxy_port, flush=True)
        await asyncio.Event().wait()


def seed_oracle(port):
    args = ["psql", "-X", pg_url(port), "-v", "ON_ERROR_STOP=1"]
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        ready = subprocess.run(
            [*args, "-c", "SELECT 1"], capture_output=True, timeout=4, check=False
        )
        if ready.returncode == 0:
            break
        time.sleep(0.25)
    else:
        raise RuntimeError("PostgreSQL did not start")
    return subprocess.check_output(
        [
            *args,
            "-c",
            "SHOW server_version",
            *(part for sql in main_database_fixture() for part in ("-c", sql)),
        ],
        text=True,
        timeout=12,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("probe", type=Path)
    parser.add_argument(
        "--test-values",
        action="store_true",
        help="compare date, time, timestamp and numeric encodings",
    )
    args = parser.parse_args()
    probe = args.probe.resolve(strict=True)
    SCRATCH.mkdir(parents=True, exist_ok=True)
    run = Path(tempfile.mkdtemp(prefix="oracle-", dir=SCRATCH))
    print(run, flush=True)
    data = run / "data"
    data.mkdir()
    container = docker(
        "run",
        "--rm",
        "--detach",
        "--publish",
        "127.0.0.1::5432",
        "--mount",
        f"type=bind,source={data},target=/var/lib/postgresql/data",
        "--env",
        "POSTGRES_HOST_AUTH_METHOD=trust",
        "--env",
        "POSTGRES_DB=default_db",
        IMAGE,
    )
    try:
        address = docker("port", container, "5432/tcp")
        port = int(address.rsplit(":", 1)[1])
        (run / "seed.stdout").write_text(seed_oracle(port))
        if args.test_values:
            for test in ("wire-values", "wire-arrays"):
                with (run / f"{test}.jsonl").open("w") as output:
                    subprocess.run(
                        [probe, pg_url(port), f"--{test}"],
                        stdout=output,
                        check=True,
                        timeout=15,
                    )
        status = asyncio.run(capture(probe, port, run))
        (run / "dbx.exit").write_text(f"{status}\n")
        return status
    finally:
        completed = subprocess.run(
            ["docker", "logs", container], capture_output=True, check=False, timeout=15
        )
        (run / "postgres.log").write_bytes(completed.stdout + completed.stderr)
        docker("stop", container)


if __name__ == "__main__":
    raise SystemExit(main())
