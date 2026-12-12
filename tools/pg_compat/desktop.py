# Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Start the pinned DBX Desktop and Infinity in a private headless X session.

Stdin accepts JSON arrays of agent-desktop arguments and `null` to shut down
the test. Each command's response is recorded verbatim.
"""

import argparse
import asyncio
import contextlib
import hashlib
import json
import os
import select
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from baseline import (
    ROOT,
    SCRATCH,
    allocate_ports,
    git,
    make_config,
    native_sql,
    seed,
    wait_for_server,
)
from oracle import record_proxy

DESKTOP = [
    "npm",
    "exec",
    "--yes",
    "--package=agent-desktop@1.4.1",
    "--",
    "agent-desktop",
]


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def launch_display(run, stack):
    read_fd, write_fd = os.pipe()
    try:
        with (run / "xvfb.log").open("w") as log:
            display = subprocess.Popen(
                [
                    "Xvfb",
                    "-displayfd",
                    str(write_fd),
                    "-screen",
                    "0",
                    "1600x1000x24",
                    "-nolisten",
                    "tcp",
                ],
                pass_fds=(write_fd,),
                stdout=log,
                stderr=subprocess.STDOUT,
            )
            stack.callback(stop, display)
    finally:
        os.close(write_fd)
    with os.fdopen(read_fd, "r") as chosen:
        if not select.select([chosen], [], [], 8)[0]:
            raise RuntimeError("Xvfb did not provide a display")
        number = chosen.readline().strip()
    if not number.isdigit():
        raise RuntimeError("Xvfb did not start. See xvfb.log.")
    return f":{number}"


def launch_accessibility(run, env, stack):
    log = stack.enter_context((run / "desktop-services.log").open("w"))
    env["DBUS_SESSION_BUS_ADDRESS"] = launch_bus(
        "session", "--session", env, log, stack
    )
    env["AT_SPI_BUS_ADDRESS"] = launch_bus(
        "accessibility",
        "--config-file=/usr/share/defaults/at-spi2/accessibility.conf",
        env,
        log,
        stack,
    )
    publisher = subprocess.Popen(
        [sys.executable, __file__, "--publish-accessibility"],
        env=env,
        stdout=subprocess.PIPE,
        stderr=log,
        text=True,
    )
    stack.callback(stop, publisher)
    if (
        not select.select([publisher.stdout], [], [], 8)[0]
        or publisher.stdout.readline().strip() != "ready"
    ):
        raise RuntimeError("The private accessibility address could not be published")
    registry = next(
        registry
        for registry in (
            Path("/usr/libexec/at-spi2/at-spi2-registryd"),
            Path("/usr/libexec/at-spi2-registryd"),
            Path("/usr/lib/at-spi2-core/at-spi2-registryd"),
        )
        if registry.is_file()
    )
    registry_process = subprocess.Popen(
        [registry], env=env, stdout=log, stderr=subprocess.STDOUT
    )
    stack.callback(stop, registry_process)


async def publish_accessibility():
    from dbus_next.aio import MessageBus
    from dbus_next.service import ServiceInterface, method

    class AccessibilityBus(ServiceInterface):
        def __init__(self):
            super().__init__("org.a11y.Bus")

        @method()
        def GetAddress(self) -> "s":  # noqa: F821 - dbus-next reads the wire signature
            return os.environ["AT_SPI_BUS_ADDRESS"]

    bus = await MessageBus().connect()
    bus.export("/org/a11y/bus", AccessibilityBus())
    await bus.request_name("org.a11y.Bus")
    print("ready", flush=True)
    await bus.wait_for_disconnect()


def launch_bus(name, mode, env, log, stack):
    bus = subprocess.Popen(
        [
            "dbus-daemon",
            mode,
            "--nofork",
            "--print-address=1",
            f"--address=unix:abstract=infinity-desktop-{name}-{os.getpid()}",
        ],
        env=env,
        stdout=subprocess.PIPE,
        stderr=log,
        text=True,
    )
    stack.callback(stop, bus)
    if not select.select([bus.stdout], [], [], 8)[0]:
        raise RuntimeError(f"The private {name} bus did not start")
    address = bus.stdout.readline().strip()
    if not address:
        raise RuntimeError(f"The private {name} bus exited. See desktop-services.log.")
    return address


def launch_window_manager(run, env, stack):
    preferences = run / "icewm"
    preferences.mkdir(mode=0o700)
    env["ICEWM_PRIVCFG"] = str(preferences)
    log = stack.enter_context((run / "icewm.log").open("w"))
    manager = subprocess.Popen(["icewm"], env=env, stdout=log, stderr=subprocess.STDOUT)
    stack.callback(stop, manager)
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline and manager.poll() is None:
        status = subprocess.check_output(
            ["xprop", "-root", "_NET_SUPPORTING_WM_CHECK"],
            env=env,
            text=True,
            timeout=2,
        )
        if "window id #" in status:
            return
        time.sleep(0.05)
    raise RuntimeError("The private window manager did not start. See icewm.log.")


def launch_recorder(port, run, stack):
    log = stack.enter_context((run / "wire-proxy.log").open("w"))
    proxy = subprocess.Popen(
        [sys.executable, __file__, "--trace-proxy", str(port), str(run)],
        stdout=subprocess.PIPE,
        stderr=log,
        text=True,
    )
    stack.callback(stop, proxy)
    if not select.select([proxy.stdout], [], [], 8)[0]:
        raise RuntimeError("The PostgreSQL wire recorder did not start")
    return int(proxy.stdout.readline().strip())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("desktop", type=Path)
    parser.add_argument(
        "--autocommit",
        action="store_true",
        help="enable single-statement PostgreSQL writes on the test listener",
    )
    parser.add_argument(
        "--column-comments",
        action="store_true",
        help="seed the catalog comments acceptance table",
    )
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    desktop = args.desktop.resolve(strict=True)
    SCRATCH.mkdir(parents=True, exist_ok=True)
    run = Path(tempfile.mkdtemp(prefix="desktop-", dir=SCRATCH))
    print(json.dumps({"run": str(run)}), flush=True)
    hashes = {}
    for name, path in (("infinity", binary), ("dbx", desktop)):
        with path.open("rb") as source:
            hashes[name] = {
                "path": str(path),
                "sha256": hashlib.file_digest(source, "sha256").hexdigest(),
            }
    (run / "build.json").write_text(
        json.dumps(
            {"infinity_revision": git("rev-parse", "HEAD").strip(), "binaries": hashes},
            indent=2,
        )
        + "\n"
    )
    ports = allocate_ports()
    config = make_config(run, ports)
    if args.autocommit:
        config.write_text(
            config.read_text().replace(
                "postgres_autocommit_writes = false",
                "postgres_autocommit_writes = true",
            )
        )

    with contextlib.ExitStack() as stack:
        env = os.environ.copy()
        env["DISPLAY"] = launch_display(run, stack)
        env.pop("WAYLAND_DISPLAY", None)
        for key in (
            "AGENT_DESKTOP_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_RUNTIME_DIR",
        ):
            directory = run / key.lower()
            directory.mkdir(mode=0o700)
            env[key] = str(directory)
        launch_accessibility(run, env, stack)
        launch_window_manager(run, env, stack)
        infinity_log = stack.enter_context((run / "infinity.log").open("w"))
        server = subprocess.Popen(
            [binary, "-f", config],
            cwd=ROOT,
            stdout=infinity_log,
            stderr=subprocess.STDOUT,
        )
        stack.callback(stop, server)
        wait_for_server(server, ports[1])
        proxy_port = launch_recorder(ports[0], run, stack)
        seed(ports[1])
        if args.column_comments:
            native_sql(
                ports[1],
                "CREATE TABLE dbx_column_comments (id INT NOT NULL DEFAULT 7 COMMENT 'identity from native catalog', label VARCHAR COMMENT 'display label', vec EMBEDDING(FLOAT,4))",
            )
        if args.autocommit:
            for statement in (
                "CREATE TABLE grid_rows (id INT, name VARCHAR)",
                "INSERT INTO grid_rows VALUES (1, 'same'), (1, 'same'), (2, 'second')",
                "CREATE TABLE pg_compat_second.grid_rows (id INT, name VARCHAR)",
                "INSERT INTO pg_compat_second.grid_rows VALUES (99, 'peer')",
            ):
                native_sql(ports[1], statement)
        native_sql(ports[1], "CREATE TABLE dbx_duplicates (id INT, name VARCHAR)")
        records = ["(1,'中文')", "(2,'null')", "(2,'null')", "(3,NULL)"]
        records.extend(f"({index},'next page')" for index in range(4, 125))
        native_sql(ports[1], "INSERT INTO dbx_duplicates VALUES " + ",".join(records))
        for number in range(102):
            native_sql(ports[1], f"CREATE TABLE page_{number:03} (id INT)")
        dbx_log = stack.enter_context((run / "dbx.log").open("w"))
        app = subprocess.Popen(
            [desktop], cwd=run, env=env, stdout=dbx_log, stderr=subprocess.STDOUT
        )
        stack.callback(stop, app)
        print(
            json.dumps(
                {
                    "postgres_port": proxy_port,
                    "native_postgres_port": ports[0],
                    "pid": app.pid,
                    "display": env["DISPLAY"],
                }
            ),
            flush=True,
        )
        transcript = stack.enter_context((run / "desktop.jsonl").open("w"))
        for line in sys.stdin:
            arguments = json.loads(line)
            if arguments is None:
                break
            result = subprocess.run(
                [*DESKTOP, *arguments],
                cwd=ROOT,
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
            )
            record = {
                "command": arguments,
                "exit": result.returncode,
                "stdout": result.stdout,
                "stderr": result.stderr,
            }
            print(json.dumps(record, ensure_ascii=False), file=transcript, flush=True)
            print(result.stdout or result.stderr, end="", flush=True)


if __name__ == "__main__":
    if sys.argv[1:] == ["--publish-accessibility"]:
        asyncio.run(publish_accessibility())
    elif sys.argv[1:2] == ["--trace-proxy"]:
        asyncio.run(record_proxy(int(sys.argv[2]), Path(sys.argv[3])))
    else:
        main()
