# Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Record PG compatibility observations from a disposable Infinity instance."""

import argparse
import contextlib
import hashlib
import json
import re
import selectors
import signal
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRATCH = ROOT / ".scratch" / "pg-compat"


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT, text=True)


def allocate_ports():
    with contextlib.ExitStack() as stack:
        sockets = [stack.enter_context(socket.socket()) for _ in range(3)]
        for listener in sockets:
            listener.bind(("127.0.0.1", 0))
        return [listener.getsockname()[1] for listener in sockets]


def make_config(run, ports):
    config = (ROOT / "conf" / "infinity_conf.toml").read_text()
    config = config.replace('"0.0.0.0"', '"127.0.0.1"')
    config = config.replace("/var/infinity/", f"{run}/")
    config = config.replace("[buffer]\n", '[buffer]\nbuffer_manager_size = "512MB"\n')
    for key, port in zip(
        ("postgres_port", "http_port", "client_port"), ports, strict=True
    ):
        config = re.sub(rf"(?m)^({key}\s*=\s*)\d+$", rf"\g<1>{port}", config)
    filename = run / "infinity.toml"
    filename.write_text(config)
    return filename


def wait_for_server(process, http_port):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if process.poll() is not None:
            break
        try:
            with urllib.request.urlopen(
                f"http://127.0.0.1:{http_port}/health", timeout=0.5
            ):
                return
        except (OSError, urllib.error.URLError):
            time.sleep(0.1)
    raise RuntimeError(
        "Infinity failed to start. See infinity.log in the run directory."
    )


def main_database_fixture():
    return [
        *(
            f"CREATE TABLE dbx_compat_{letter} (id INT NOT NULL, name VARCHAR DEFAULT 'fixture')"
            for letter in "abcde"
        ),
        "INSERT INTO dbx_compat_a VALUES (1, '中文'), (2, 'null'), (2, 'null'), (3, NULL), (4, NULL)",
    ]


def seed(http_port):
    statements = [
        "CREATE DATABASE pg_compat_second",
        "CREATE TABLE pg_compat_second.dbx_compat_a (id INT, name VARCHAR)",
        "INSERT INTO pg_compat_second.dbx_compat_a VALUES (91, 'second database')",
        *main_database_fixture(),
    ]
    for statement in statements:
        native_sql(http_port, statement)


def native_sql(http_port, statement):
    request = urllib.request.Request(
        f"http://127.0.0.1:{http_port}/query",
        data=json.dumps({"sql": statement}).encode(),
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            result = json.load(response)
            if "error" in result:
                raise RuntimeError(f"fixture failed: {statement}: {result}")
            return result
    except urllib.error.HTTPError as error:
        raise RuntimeError(
            f"fixture failed: {statement}: {error.read().decode()}"
        ) from error


def record_database_cases(run, probe, pg_port, http_port):
    args = [probe, "--database-cases", str(pg_port)]
    with (run / "dbx-database-missing.jsonl").open("w") as output:
        subprocess.run(args, stdout=output, check=True, timeout=30)
    for statement in (
        "CREATE DATABASE postgres",
        "CREATE TABLE postgres.dbx_compat_a (id INT)",
        "INSERT INTO postgres.dbx_compat_a VALUES (93)",
    ):
        native_sql(http_port, statement)
    with (run / "dbx-database-created.jsonl").open("w") as output:
        subprocess.run(
            [*args, "--postgres-exists"], stdout=output, check=True, timeout=30
        )


def check_identity(run, probe, port):
    import asyncio

    from oracle import capture

    identity_run = run / "identity"
    identity_run.mkdir()
    status = asyncio.run(capture(probe, port, identity_run, ("--identity", str(port))))
    if status:
        raise RuntimeError(f"identity acceptance failed with status {status}")
    trace = [
        json.loads(line)
        for line in (identity_run / "wire.jsonl").read_text().splitlines()
    ]
    dbx_connection = max(frame["connection"] for frame in trace)
    dbx = [frame for frame in trace if frame["connection"] == dbx_connection]
    identity = next(
        index
        for index, frame in enumerate(dbx)
        if "COALESCE(host(inet_server_addr())" in frame.get("sql", "")
    )
    next_query = next(
        index for index, frame in enumerate(dbx) if frame.get("sql") == "SELECT 1 AS ok"
    )
    responses = [
        frame for frame in dbx[identity:next_query] if frame["direction"] == "backend"
    ]
    if any(frame["kind"] == "E" for frame in responses) or not any(
        frame.get("tag") == "SELECT 1" for frame in responses
    ):
        raise RuntimeError("the DBX connection's own identity query did not complete")


def pg_url(port, database="default_db"):
    return f"postgresql://postgres@127.0.0.1:{port}/{database}?sslmode=disable"


def check_cancel(run, port):
    command = [
        "psql",
        "-XqAt",
        "-v",
        "VERBOSITY=verbose",
        pg_url(port),
        "-c",
        "SELECT pg_backend_pid()",
        "-c",
        "SELECT pg_sleep(60)",
    ]
    with subprocess.Popen(
        command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
    ) as client:
        try:
            with selectors.DefaultSelector() as output:
                output.register(client.stdout, selectors.EVENT_READ)
                if not output.select(timeout=5):
                    raise TimeoutError("psql did not report its backend ID")
                pid = int(client.stdout.readline().strip())
            time.sleep(0.2)
            client.send_signal(signal.SIGINT)
            stdout, stderr = client.communicate(timeout=5)
        finally:
            if client.poll() is None:
                client.kill()
    record = {
        "backend_pid": pid,
        "stdout_after_cancel": stdout,
        "stderr": stderr,
        "exit_code": client.returncode,
    }
    (run / "cancel.json").write_text(json.dumps(record, indent=2) + "\n")
    assert client.returncode != 0 and "57014" in stderr, record
    assert catalog_query(port, "SELECT 1") == ["1"]


def catalog_query(port, sql, database="default_db"):
    return subprocess.check_output(
        [
            "psql",
            "-X",
            "-qAt",
            pg_url(port, database),
            "-v",
            "ON_ERROR_STOP=1",
            "-c",
            sql,
        ],
        text=True,
        timeout=8,
    ).splitlines()


def catalog_table_oid(port, name, database="default_db"):
    [oid] = catalog_query(
        port, f"SELECT oid FROM pg_catalog.pg_class WHERE relname = '{name}'", database
    )
    return int(oid)


def check_catalog(run, pg_port, http_port, postgres_exists):
    missing = subprocess.run(
        [
            "psql",
            "-XqAt",
            "-v",
            "ON_ERROR_STOP=1",
            "-v",
            "VERBOSITY=verbose",
            pg_url(pg_port),
            "-c",
            "SELECT 'public.pg_missing_relation'::pg_catalog.regclass",
        ],
        capture_output=True,
        text=True,
        timeout=8,
    )
    (run / "missing-regclass.log").write_text(missing.stderr)
    assert missing.returncode != 0 and "42P01" in missing.stderr, missing
    sample = "dbx_compat_a"
    main = catalog_table_oid(pg_port, sample)
    second = catalog_table_oid(pg_port, sample, "pg_compat_second")
    assert main != second
    assert catalog_table_oid(pg_port, sample) == main
    assert catalog_query(
        pg_port, """SELECT '"public"."dbx_compat_a"'::regclass::oid"""
    ) == [str(main)]
    assert catalog_query(
        pg_port, "SELECT 'pg_catalog.pg_namespace'::regclass::text"
    ) == ["pg_namespace"]
    expected_databases = ["default_db", "pg_compat_second"]
    if postgres_exists:
        expected_databases.append("postgres")
    assert (
        catalog_query(
            pg_port,
            "SELECT datname FROM pg_database WHERE datallowconn = true ORDER BY datname",
        )
        == expected_databases
    )
    native_sql(http_port, "CREATE TABLE pg_namespace (native_id INT)")
    native_sql(http_port, "INSERT INTO pg_namespace VALUES (17)")
    assert catalog_query(
        pg_port, "SELECT nspname FROM pg_namespace ORDER BY nspname"
    ) == ["information_schema", "pg_catalog", "public"]
    assert catalog_query(
        pg_port,
        "SET search_path TO public, pg_catalog; SELECT native_id FROM pg_namespace",
    ) == ["17"]

    native_sql(
        http_port, f"CREATE INDEX pg_sample_idx ON {sample} (id) USING SECONDARY"
    )
    assert catalog_query(
        pg_port, "SELECT relkind FROM pg_class WHERE relname = 'pg_sample_idx'"
    ) == ["i"]
    assert catalog_query(
        pg_port,
        "SELECT i.indkey[0], 1 = ANY(i.indkey) FROM pg_index i "
        "WHERE i.indexrelid = 'public.pg_sample_idx'::regclass",
    ) == ["1|t"]
    assert catalog_query(
        pg_port,
        "SELECT refobjid, refobjsubid FROM pg_depend WHERE "
        "classid = 'pg_class'::regclass AND objid = 'public.pg_sample_idx'::regclass",
    ) == [f"{main}|1"]
    assert catalog_query(
        pg_port,
        "SELECT n.nspname, c.relname FROM pg_namespace n LEFT JOIN pg_class c "
        "ON n.oid = c.relnamespace AND c.relname = 'pg_sample_idx' ORDER BY n.nspname",
    ) == ["information_schema|", "pg_catalog|", "public|pg_sample_idx"]
    assert catalog_query(
        pg_port,
        "SELECT CASE c.relkind WHEN 'i' THEN 'index' ELSE 'other' END, obj_description(c.oid) "
        "FROM pg_class c INNER JOIN pg_namespace n ON n.oid = c.relnamespace "
        "WHERE n.nspname = 'public' AND c.relname ILIKE '%SAMPLE%' AND c.relkind IN ('i','r')",
    ) == ["index|"]
    assert catalog_query(
        pg_port,
        "SELECT nspname FROM pg_namespace n WHERE EXISTS "
        "(SELECT 1 FROM pg_class c WHERE c.relnamespace = n.oid AND c.relname = 'pg_sample_idx')",
    ) == ["public"]
    native_sql(http_port, f"ALTER TABLE {sample} RENAME TO pg_sample_renamed")
    assert catalog_table_oid(pg_port, "pg_sample_renamed") == main
    assert (
        catalog_query(
            pg_port, f"SELECT relname FROM pg_class WHERE relname = '{sample}'"
        )
        == []
    )
    native_sql(http_port, "DROP TABLE pg_sample_renamed")
    native_sql(http_port, f"CREATE TABLE {sample} (id INT)")
    recreated = catalog_table_oid(pg_port, sample)
    assert recreated != main
    (run / "catalog-oids.json").write_text(
        json.dumps({"original": main, "recreated": recreated, "second": second}) + "\n"
    )
    return recreated, second


def check_dbx_table_pages(run):
    cases = {}
    for line in (run / "dbx.stdout").read_text().splitlines():
        item = json.loads(line)
        cases[item["case"]] = item
    assert cases["dbx.schemas"].get("value") == ["public"], cases["dbx.schemas"]
    for case, suffixes in [
        ("dbx.list", "abcde"),
        ("dbx.roots.first", "ab"),
        ("dbx.roots.next", "cd"),
        ("dbx.roots.filtered", "b"),
    ]:
        names = [entry["name"] for entry in cases[case].get("value", [])]
        assert names == [f"dbx_compat_{suffix}" for suffix in suffixes], cases[case]
    fixtures = json.loads(
        (Path(__file__).parent / "fixtures" / "queries.json").read_text()
    )
    queries = {
        "list_databases",
        "list_schemas",
        "list_tables",
        "root_tables_first",
        "root_tables_next",
        "filter_tables",
    }
    parses = {}
    for line in (run / "wire.jsonl").read_text().splitlines():
        frame = json.loads(line)
        if frame["kind"] == "P" and frame["direction"] == "frontend":
            parses[" ".join(frame["sql"].split())] = frame["parameter_oids"]
    for query in fixtures["queries"]:
        if query["case"] in queries:
            observed = parses.get(" ".join(query["sql"].split()))
            assert observed == query["parse_oids"], (query["case"], observed)


def check_columns(run, pg_port, http_port, probe):
    import asyncio

    from oracle import capture

    fields = ["id INT NOT NULL DEFAULT 7 COMMENT 'identity'", "vec EMBEDDING(FLOAT,4)"]
    names = [f"c{number:02}" for number in range(40)]
    fields.extend(f"{name} VARCHAR" for name in names)
    native_sql(http_port, "CREATE TABLE pg_compat_wide (" + ", ".join(fields) + ")")
    assert catalog_query(pg_port, "SELECT * FROM public.pg_compat_wide") == []
    assert catalog_query(
        pg_port, "SELECT col_description('public.pg_compat_wide'::regclass, 1)"
    ) == ["identity"]
    assert catalog_query(
        pg_port,
        "SELECT a.attname, format_type(t.oid, a.atttypmod), pg_get_expr(d.adbin, d.adrelid) "
        "FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid "
        "LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum "
        "WHERE a.attrelid = 'public.pg_compat_wide'::regclass ORDER BY a.attnum LIMIT 2",
    ) == ["id|integer|7", "vec|text|"]
    acceptance = run / "columns"
    acceptance.mkdir()
    status = asyncio.run(
        capture(probe, pg_port, acceptance, ("--columns", "pg_compat_wide"))
    )
    assert status == 0, (acceptance / "dbx.stdout").read_text()
    columns = json.loads((acceptance / "dbx.stdout").read_text())["value"]
    assert [column["name"] for column in columns] == ["id", "vec", *names]
    assert columns[0]["data_type"] == "integer" and not columns[0]["is_nullable"]
    assert columns[0]["column_default"] == "7"
    assert columns[0]["comment"] == "identity", columns[0]
    assert columns[1]["data_type"] == "text"


def check_completion_tables(run, pg_port, probe):
    result = subprocess.check_output(
        [probe, pg_url(pg_port), "--completion-tables"], text=True, timeout=15
    )
    (run / "dbx-completion-tables.jsonl").write_text(result)
    value = json.loads(result)["value"]
    assert not value["fallback_used"], value
    assert [(item["schema"], item["name"]) for item in value["candidates"]] == [
        ("public", f"dbx_compat_{letter}") for letter in "abcde"
    ], value


@contextlib.contextmanager
def serving(binary, config, http_port, log_path):
    with (
        log_path.open("a") as log,
        subprocess.Popen(
            [binary, "-f", config], cwd=ROOT, stdout=log, stderr=subprocess.STDOUT
        ) as process,
    ):
        try:
            wait_for_server(process, http_port)
            yield
        finally:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def check_autocommit(run, binary, config, probe, ports):
    import asyncio

    from oracle import capture

    acceptance = run / "autocommit"
    acceptance.mkdir()
    requested = acceptance / "infinity.toml"
    requested.write_text(
        config.read_text().replace(
            "postgres_autocommit_writes = false", "postgres_autocommit_writes = true"
        )
    )
    sql = "SELECT id, name FROM pg_r2_readback ORDER BY id"
    expected = ["8|persisted", "9|bound update"]
    pg_port, http_port, _ = ports
    with serving(binary, requested, http_port, acceptance / "infinity.log"):
        status = asyncio.run(capture(probe, pg_port, acceptance, ("--autocommit",)))
        if status:
            raise RuntimeError(f"DBX autocommit acceptance failed with status {status}")
        actual = catalog_query(pg_port, sql)
        assert actual == expected, actual
    with serving(binary, requested, http_port, acceptance / "infinity.log"):
        reopened = catalog_query(pg_port, sql)
        assert reopened == actual, reopened
    (acceptance / "readback.json").write_text(
        json.dumps({"before_restart": actual, "after_restart": reopened}, indent=2)
        + "\n"
    )


def check_locators(run, binary, config, probe, ports):
    import asyncio

    from oracle import capture

    acceptance = run / "row-locator"
    acceptance.mkdir()
    requested = acceptance / "infinity.toml"
    requested.write_text(
        config.read_text().replace(
            "postgres_autocommit_writes = false", "postgres_autocommit_writes = true"
        )
    )
    pg_port, http_port, _ = ports
    preview = "SELECT tableoid::text || ':' || ctid::text || ':' || xmin::text FROM {} ORDER BY ctid"
    with serving(binary, requested, http_port, acceptance / "infinity.log"):
        status = asyncio.run(capture(probe, pg_port, acceptance, ("--row-locator",)))
        if status:
            raise RuntimeError(
                f"DBX row locator acceptance failed with status {status}"
            )
        (remaining_locator,) = catalog_query(
            pg_port, preview.format("public.duplicate_rows")
        )
        native_sql(
            http_port,
            "CREATE TABLE pg_compat_second.duplicate_rows (id INT, value VARCHAR)",
        )
        native_sql(
            http_port, "INSERT INTO pg_compat_second.duplicate_rows VALUES (1, 'peer')"
        )
        (peer_locator,) = catalog_query(
            pg_port, preview.format("public.duplicate_rows"), "pg_compat_second"
        )
        assert peer_locator.split(":")[0] != remaining_locator.split(":")[0]
        cross_database = locator_predicate(remaining_locator)
        assert catalog_query(
            pg_port,
            f"SELECT COUNT(*) FROM public.duplicate_rows WHERE {cross_database}",
            "pg_compat_second",
        ) == ["0"]
        catalog_query(
            pg_port,
            f"DELETE FROM public.duplicate_rows WHERE {cross_database}",
            "pg_compat_second",
        )
        assert catalog_query(
            pg_port, "SELECT value FROM public.duplicate_rows", "pg_compat_second"
        ) == ["peer"]

        data = acceptance / "compact.csv"
        data.write_text("1,same\n2,other\n")
        native_sql(http_port, "CREATE TABLE pg_locator_compact (id INT, value VARCHAR)")
        path = str(data).replace("'", "''")
        # The manual compaction picker merges four segments of this size.
        for _ in range(4):
            native_sql(
                http_port,
                f"COPY pg_locator_compact FROM '{path}' WITH (DELIMITER ',', FORMAT CSV)",
            )
        compacted_table = "public.pg_locator_compact"
        before = catalog_query(pg_port, preview.format(compacted_table))
        compact = urllib.request.Request(
            f"http://127.0.0.1:{http_port}/databases/default_db/tables/pg_locator_compact/compact",
            method="PUT",
        )
        with urllib.request.urlopen(compact, timeout=10) as response:
            assert response.status == 200
        after = catalog_query(pg_port, preview.format(compacted_table))
        assert len(before) == len(after) == 8 and set(before).isdisjoint(after), (
            before,
            after,
        )
        predicate = locator_predicate(before[0])
        assert catalog_query(
            pg_port, f"SELECT COUNT(*) FROM {compacted_table} WHERE {predicate}"
        ) == ["0"]
        catalog_query(pg_port, f"DELETE FROM {compacted_table} WHERE {predicate}")
        assert catalog_query(pg_port, preview.format(compacted_table)) == after

    with serving(binary, requested, http_port, acceptance / "infinity.log"):
        reopened = catalog_query(pg_port, preview.format("public.duplicate_rows"))
        assert reopened == [remaining_locator], reopened
        reopened_compact = catalog_query(pg_port, preview.format(compacted_table))
        assert reopened_compact == after, reopened_compact
    (acceptance / "readback.json").write_text(
        json.dumps(
            {
                "reopened_locator": reopened,
                "cross_database_locator": peer_locator,
                "before_compaction": before,
                "after_compaction": after,
                "reopened_compaction": reopened_compact,
            },
            indent=2,
        )
        + "\n"
    )


def locator_predicate(locator):
    match = re.fullmatch(r"(\d+):(\(\d+,\d+\)):(\d+)", locator)
    assert match, locator
    oid, tid, xmin = match.groups()
    return f"tableoid = '{oid}'::oid AND ctid = '{tid}'::tid AND xmin = '{xmin}'::xid"


def check_oid_reopen(run, binary, previous):
    acceptance = run / "oid-reopen"
    acceptance.mkdir()
    ports = allocate_ports()
    pg_port, http_port, _ = ports
    config = make_config(acceptance, ports)
    with previous.open("rb") as source:
        digest = hashlib.file_digest(source, "sha256").hexdigest()
    with serving(previous, config, http_port, acceptance / "previous.log"):
        native_sql(
            http_port,
            "CREATE TABLE legacy_oid (id INT NOT NULL, label VARCHAR DEFAULT 'legacy' COMMENT '旧目录注释')",
        )
        native_sql(http_port, "INSERT INTO legacy_oid (id) VALUES (1)")
        original = native_sql(http_port, "SELECT id, label FROM legacy_oid ORDER BY id")
    with serving(binary, config, http_port, acceptance / "current.log"):
        initial_oid = catalog_table_oid(pg_port, "legacy_oid")
        assert catalog_query(pg_port, "SELECT id,label FROM public.legacy_oid") == [
            "1|legacy"
        ]
        legacy_columns = catalog_query(
            pg_port,
            "SELECT column_name, is_nullable, column_default FROM information_schema.columns "
            "WHERE table_schema = 'public' AND table_name = 'legacy_oid' ORDER BY ordinal_position",
        )
        assert len(legacy_columns) == 2 and legacy_columns[0] == "id|NO|", (
            legacy_columns
        )
        assert legacy_columns[1].startswith("label|YES|'legacy'"), legacy_columns

    with serving(previous, config, http_port, acceptance / "previous.log"):
        assert (
            native_sql(http_port, "SELECT id, label FROM legacy_oid ORDER BY id")
            == original
        )
        native_sql(http_port, "ALTER TABLE legacy_oid RENAME TO legacy_oid_renamed")
        native_sql(http_port, "INSERT INTO legacy_oid_renamed (id) VALUES (2)")
        native_sql(http_port, "CREATE TABLE another_legacy_oid (id INT)")

    with serving(binary, config, http_port, acceptance / "current.log"):
        reopened_oid = catalog_table_oid(pg_port, "legacy_oid_renamed")
        assert initial_oid == reopened_oid
        assert catalog_table_oid(pg_port, "another_legacy_oid") != initial_oid
        reopened = catalog_query(
            pg_port, "SELECT id,label FROM public.legacy_oid_renamed ORDER BY id"
        )
        assert reopened == ["1|legacy", "2|legacy"], reopened
        comment = catalog_query(
            pg_port, "SELECT col_description('public.legacy_oid_renamed'::regclass, 2)"
        )
        assert comment == ["旧目录注释"], comment
    (acceptance / "readback.json").write_text(
        json.dumps(
            {
                "previous_binary": str(previous),
                "previous_binary_sha256": digest,
                "oid_before": initial_oid,
                "oid_after_old_binary_rename": reopened_oid,
                "old_columns": legacy_columns,
                "rows_after_reopen": reopened,
                "comment": comment,
            },
            ensure_ascii=False,
            indent=2,
        )
        + "\n"
    )


def check_read_only(run, pg_port, http_port):
    inspect = ("SHOW TABLES", "SELECT * FROM dbx_compat_a ORDER BY id")
    before = [native_sql(http_port, statement) for statement in inspect]
    insert = "INSERT INTO dbx_compat_a VALUES (90, 'must not commit')"
    cases = [
        "CREATE TABLE dbx_compat_blocked (id INT)",
        insert,
        "SELECT 1; " + insert,
        "EXPLAIN ANALYZE " + insert,
    ]
    with (run / "read-only.jsonl").open("w") as output:
        for sql in cases:
            result = subprocess.run(
                [
                    "psql",
                    "-X",
                    pg_url(pg_port),
                    "-v",
                    "VERBOSITY=verbose",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    sql,
                ],
                capture_output=True,
                text=True,
                timeout=8,
                check=False,
            )
            print(
                json.dumps(
                    {"sql": sql, "exit": result.returncode, "stderr": result.stderr}
                ),
                file=output,
            )
            if result.returncode == 0 or "25006" not in result.stderr:
                raise RuntimeError(f"unexpected PG write response for {sql}")
    after = [native_sql(http_port, statement) for statement in inspect]
    (run / "read-only-native.json").write_text(
        json.dumps({"before": before, "after": after}, indent=2, ensure_ascii=False)
        + "\n"
    )
    if before != after:
        raise RuntimeError("the native entry observed a change after PG writes")


def record_pg(run, pg_port, probe, record_wire=False):
    cases = [
        ("constant", "default_db", "SELECT 1 AS ok"),
        ("null", "default_db", "SELECT NULL AS nullable"),
        ("native_table", "default_db", "SELECT * FROM dbx_compat_a ORDER BY id"),
        ("native_columns", "default_db", "SHOW TABLE dbx_compat_a COLUMNS"),
        ("databases", "default_db", "SELECT datname FROM pg_database ORDER BY datname"),
        ("namespaces", "default_db", "SELECT nspname FROM pg_catalog.pg_namespace"),
        (
            "second_database",
            "pg_compat_second",
            "SELECT * FROM dbx_compat_a ORDER BY id",
        ),
        ("unknown_database", "absent", "SELECT * FROM dbx_compat_a ORDER BY id"),
        ("native_cast", "default_db", "SELECT 1::text"),
        (
            "native_case",
            "default_db",
            "SELECT CASE id WHEN 1 THEN 'one' ELSE 'other' END FROM dbx_compat_a WHERE id = 1",
        ),
        (
            "native_correlated_exists",
            "default_db",
            "SELECT a.id FROM dbx_compat_a a WHERE NOT EXISTS (SELECT 1 FROM dbx_compat_b b WHERE b.id = a.id)",
        ),
    ]
    fixtures = json.loads(
        (Path(__file__).parent / "fixtures" / "queries.json").read_text()
    )
    trials = {
        "connection_identity",
        "root_tables_first",
        "filter_tables",
        "columns_primary",
        "preview_plain",
    }
    cases.extend(
        (fixture["case"], "default_db", fixture["sql"])
        for fixture in fixtures["queries"]
        if fixture["case"] in trials
    )
    with (run / "psql.jsonl").open("w") as output:
        for case, database, statement in cases:
            result = subprocess.run(
                [
                    "psql",
                    "-X",
                    pg_url(pg_port, database),
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-P",
                    "null=<SQL NULL>",
                    "-c",
                    statement,
                ],
                capture_output=True,
                text=True,
                timeout=8,
                check=False,
            )
            print(
                json.dumps(
                    {
                        "case": case,
                        "database": database,
                        "sql": statement,
                        "exit": result.returncode,
                        "stdout": result.stdout,
                        "stderr": result.stderr,
                    },
                    ensure_ascii=False,
                ),
                file=output,
            )
    if probe and record_wire:
        import asyncio

        from oracle import capture

        status = asyncio.run(capture(probe, pg_port, run, ()))
        (run / "dbx.exit").write_text(f"{status}\n")
        return status
    elif probe:
        result = subprocess.run(
            [probe, pg_url(pg_port)],
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        (run / "dbx.stdout").write_text(result.stdout)
        (run / "dbx.stderr").write_text(result.stderr)
        (run / "dbx.exit").write_text(f"{result.returncode}\n")
        return result.returncode
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--probe", type=Path)
    parser.add_argument(
        "--require-probe-success", action="store_true", help="fail on a DBX probe error"
    )
    parser.add_argument(
        "--test-startup",
        action="store_true",
        help="check the DBX form's database choice",
    )
    parser.add_argument(
        "--test-read-only",
        action="store_true",
        help="verify Simple Query rejects writes",
    )
    parser.add_argument(
        "--test-identity",
        action="store_true",
        help="verify DBX initialization on the original driver connection",
    )
    parser.add_argument(
        "--test-schema",
        action="store_true",
        help="verify session search_path and DBX schema queries",
    )
    parser.add_argument(
        "--test-catalog",
        action="store_true",
        help="verify catalog identity, visibility and restart",
    )
    parser.add_argument(
        "--test-columns",
        action="store_true",
        help="verify DBX column metadata for an empty wide table",
    )
    parser.add_argument(
        "--test-values",
        action="store_true",
        help="check date, time, timestamp and numeric protocol values",
    )
    parser.add_argument(
        "--test-autocommit",
        action="store_true",
        help="verify DBX autocommit writes and durable readback",
    )
    parser.add_argument(
        "--test-locator",
        action="store_true",
        help="verify DBX row locator writes and compaction",
    )
    parser.add_argument(
        "--test-cancel", action="store_true", help="cancel an active psql query"
    )
    parser.add_argument(
        "--previous-binary",
        type=Path,
        help="verify native reads and writes across an OID catalog downgrade",
    )
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    probe = args.probe.resolve(strict=True) if args.probe else None
    if args.require_probe_success and probe is None:
        parser.error("--require-probe-success requires --probe")
    if args.test_startup and probe is None:
        parser.error("--test-startup requires --probe")
    if args.test_identity and probe is None:
        parser.error("--test-identity requires --probe")
    if args.test_schema and probe is None:
        parser.error("--test-schema requires --probe")
    if args.test_columns and probe is None:
        parser.error("--test-columns requires --probe")
    if args.test_values and probe is None:
        parser.error("--test-values requires --probe")
    if args.test_autocommit and probe is None:
        parser.error("--test-autocommit requires --probe")
    if args.test_locator and probe is None:
        parser.error("--test-locator requires --probe")
    SCRATCH.mkdir(parents=True, exist_ok=True)
    run = Path(tempfile.mkdtemp(prefix="baseline-", dir=SCRATCH))
    print(run, flush=True)
    ports = allocate_ports()
    config = make_config(run, ports)
    with binary.open("rb") as source:
        digest = hashlib.file_digest(source, "sha256").hexdigest()
    probe_build = None
    if probe:
        with probe.open("rb") as source:
            probe_build = {
                "binary": str(probe),
                "sha256": hashlib.file_digest(source, "sha256").hexdigest(),
            }
    (run / "build.json").write_text(
        json.dumps(
            {
                "revision": git("rev-parse", "HEAD").strip(),
                "binary": str(binary),
                "binary_sha256": digest,
                "probe": probe_build,
                "ports": ports,
            },
            indent=2,
        )
        + "\n"
    )
    (run / "tracked.diff").write_text(git("diff", "HEAD"))
    with (run / "infinity.log").open("w") as log:
        with subprocess.Popen(
            [binary, "-f", config], cwd=ROOT, stdout=log, stderr=subprocess.STDOUT
        ) as process:
            try:
                wait_for_server(process, ports[1])
                seed(ports[1])
                status = record_pg(run, ports[0], probe, args.test_catalog)
                if args.require_probe_success and status != 0:
                    raise RuntimeError(
                        f"DBX compatibility probe exited with status {status}"
                    )
                if args.test_startup:
                    record_database_cases(run, probe, ports[0], ports[1])
                if args.test_read_only:
                    check_read_only(run, ports[0], ports[1])
                if args.test_cancel:
                    check_cancel(run, ports[0])
                if args.test_identity:
                    check_identity(run, probe, ports[0])
                if args.test_schema:
                    with (run / "dbx-schema.jsonl").open("w") as output:
                        subprocess.run(
                            [probe, pg_url(ports[0]), "--schema-path"],
                            stdout=output,
                            check=True,
                            timeout=30,
                        )
                if args.test_columns:
                    check_columns(run, ports[0], ports[1], probe)
                if args.test_values:
                    for test in ("wire-values", "wire-arrays"):
                        with (run / f"{test}.jsonl").open("w") as output:
                            subprocess.run(
                                [probe, pg_url(ports[0]), f"--{test}"],
                                stdout=output,
                                check=True,
                                timeout=15,
                            )
                if args.test_catalog:
                    if probe:
                        check_dbx_table_pages(run)
                        check_completion_tables(run, ports[0], probe)
                        native_sql(ports[1], "CREATE TABLE dbx_compat_write (id INT)")
                        with (run / "catalog-fixtures.jsonl").open("w") as output:
                            subprocess.run(
                                [probe, pg_url(ports[0]), "--catalog-fixtures"],
                                stdout=output,
                                check=True,
                                timeout=20,
                            )
                        assert (
                            catalog_query(ports[0], "SELECT id FROM dbx_compat_write")
                            == []
                        )
                    catalog_oids = check_catalog(
                        run, ports[0], ports[1], args.test_startup
                    )
            finally:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
        if args.test_catalog:
            with subprocess.Popen(
                [binary, "-f", config], cwd=ROOT, stdout=log, stderr=subprocess.STDOUT
            ) as process:
                try:
                    wait_for_server(process, ports[1])
                    reopened_oids = (
                        catalog_table_oid(ports[0], "dbx_compat_a"),
                        catalog_table_oid(ports[0], "dbx_compat_a", "pg_compat_second"),
                    )
                    assert reopened_oids == catalog_oids
                    (run / "catalog-reopen.json").write_text(
                        json.dumps(reopened_oids) + "\n"
                    )
                finally:
                    process.terminate()
                    try:
                        process.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
    if args.test_autocommit:
        check_autocommit(run, binary, config, probe, ports)
    if args.test_locator:
        check_locators(run, binary, config, probe, ports)
    if args.previous_binary:
        check_oid_reopen(run, binary, args.previous_binary.resolve(strict=True))


if __name__ == "__main__":
    main()
