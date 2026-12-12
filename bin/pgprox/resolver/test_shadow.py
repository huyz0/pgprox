"""Exercise shadow traffic with independent live and shadow PostgreSQL servers."""

import argparse
import contextlib
import io
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import tempfile
import time
import urllib.request

import psycopg2
from psycopg2.extras import LogicalReplicationConnection, PhysicalReplicationConnection

from test_failover import TENANTS, TOKEN, postgres, wait_for, write_snapshot


def query(connection, sql, params=None):
    with connection.cursor() as cursor:
        cursor.execute(sql, params)
        if cursor.description:
            return cursor.fetchall()
    return None


def backend(root, label, database):
    connection = psycopg2.connect(host=str(root / label), dbname=database, user="postgres")
    connection.autocommit = True
    return connection


def metric(outcome):
    with urllib.request.urlopen("http://127.0.0.1:9090/metrics", timeout=2) as response:
        prefix = f'pgprox_shadow_units_total{{outcome="{outcome}"}} '
        return next(int(line[len(prefix):]) for line in response.read().decode().splitlines()
                    if line.startswith(prefix))


def wire_frame(tag, body=b""):
    return tag + struct.pack("!I", len(body) + 4) + body


def wire_exchange(wire, replies, commands):
    wire.sendall(commands + wire_frame(b"S"))
    responses = []
    while True:
        header = replies.read(5)
        assert len(header) == 5
        body = replies.read(struct.unpack("!I", header[1:])[0] - 4)
        assert header[:1] != b"E", body
        if header[:1] == b"Z":
            return responses
        responses.append((header[:1], body))


def verify_unnamed_preparation(database, role, root=None):
    if root is not None:
        for label in ("old", "new"):
            with contextlib.closing(backend(root, label, database)) as admin:
                query(admin, "CREATE TABLE shadow_gone (id integer)")
                query(admin, f"GRANT SELECT ON shadow_gone TO {role}")
    before = metric("match")
    with contextlib.closing(client(database, role)) as live, \
            socket.socket(fileno=os.dup(live.fileno())) as wire:
        wire.settimeout(5)
        with wire.makefile("rb") as replies:
            def exchange(commands):
                return wire_exchange(wire, replies, commands)

            if root is not None:
                exchange(wire_frame(b"P", b"\0SELECT id FROM shadow_gone\0\0\0"))
                for label in ("old", "new"):
                    with contextlib.closing(backend(root, label, database)) as admin:
                        query(admin, "DROP TABLE shadow_gone")
            exchange(wire_frame(b"P", b"\0SELECT 77\0\0\0"))
            bind_and_execute = wire_frame(b"B", bytes(8)) + wire_frame(b"E", bytes(5))
            for _ in range(2):
                rows = exchange(bind_and_execute)
                assert any(tag == b"D" and body.endswith(b"77") for tag, body in rows)
    expected = before + (3 if root is None else 4)
    wait_for(lambda: metric("match") >= expected, "all unnamed shadow exchanges to match")


def verify_named_preparation_after_opt_out():
    before = metric("match")
    with contextlib.closing(client("one", "writer_a")) as live, \
            socket.socket(fileno=os.dup(live.fileno())) as wire:
        wire.settimeout(5)
        query(live, "/* pgprox:shadow */ SELECT 1")
        with wire.makefile("rb") as replies:
            def exchange(commands):
                return wire_exchange(wire, replies, commands)

            exchange(wire_frame(b"P", b"named\0SELECT 77\0\0\0"))
            query(live, "SET pgprox.shadow = 'on'")
            bind_and_execute = wire_frame(b"B", b"\0named\0" + bytes(6)) + wire_frame(b"E", bytes(5))
            for _ in range(2):
                rows = exchange(bind_and_execute)
                assert any(tag == b"D" and body.endswith(b"77") for tag, body in rows)

            query(live, "RESET pgprox.shadow")
            exchange(wire_frame(b"C", b"Snamed\0")
                     + wire_frame(b"P", b"named\0SELECT 77 WHERE false\0\0\0"))
            query(live, "SET pgprox.shadow = 'on'")
            assert not any(tag == b"D" for tag, _ in exchange(bind_and_execute))
    wait_for(lambda: metric("match") == before + 4, "warm named shadow exchanges to match")


def client(database, role, **kwargs):
    connection = psycopg2.connect(
        host="127.0.0.1", port=6432, dbname=database, user=role,
        password=TOKEN, sslmode="disable", connect_timeout=5, **kwargs,
    )
    if "connection_factory" not in kwargs:
        connection.autocommit = True
    return connection


def setup(root):
    for label in ("old", "new"):
        for _, database, role in TENANTS:
            with contextlib.closing(backend(root, label, database)) as connection:
                query(connection, "CREATE TABLE shadow_test (id integer PRIMARY KEY)")
                query(connection, f"GRANT SELECT, INSERT ON shadow_test TO {role}")
                query(connection, """CREATE FUNCTION shadow_insert(value integer)
                                      RETURNS integer LANGUAGE plpgsql AS $$
                                      BEGIN INSERT INTO shadow_test VALUES (value);
                                      RETURN value; END $$""")
    with contextlib.closing(backend(root, "old", "one")) as connection:
        query(connection, "ALTER ROLE writer_a REPLICATION")


def configuration(root):
    targets = {}
    tenants = {}
    for (tenant, database, role), delivery, writes, sampling in zip(
        TENANTS, ("wait", "wait", "durable"), ("commit", "rollback", "commit"),
        ("session", "transaction", "transaction"),
    ):
        targets[tenant] = {
            "server": "new-db:5432", "database": database, "role": role,
            "tls": False, "isolated": True, "password_env": f"SHADOW_TEST_{tenant.upper()}",
        }
        tenants[tenant] = {
            "targets": [tenant], "percent": 100, "sampling": sampling,
            "writes": writes, "delivery": delivery, "resolver": tenant == "b",
        }
    config = root / "pgprox.yaml"
    config.write_text(json.dumps({
        "nodes": {"pgprox-1": {}},
        "servers": [{"server": "old-db:5432", "max_connections": 32, "guaranteed_fraction": 1.0}],
        "live_replication_limit": 2,
        "shadow": {"targets": targets, "tenants": tenants, "spool": str(root / "spool"),
                   "wait_timeout": "400ms", "timeout": "2s"},
    }))
    return config


def verify(root):
    with contextlib.ExitStack() as stack:
        shadow = [
            stack.enter_context(contextlib.closing(backend(root, "new", database)))
            for _, database, _ in TENANTS
        ]
        live = [
            stack.enter_context(contextlib.closing(client(database, role)))
            for _, database, role in TENANTS
        ]
        # Release the optional WASI callback only after live logins finish.
        (root / "shadow-ready").touch()
        query(live[0], "BEGIN")
        query(live[0], "INSERT INTO shadow_test VALUES (1)")
        query(live[0], "COMMIT")
        assert query(shadow[0], "SELECT id FROM shadow_test") == [(1,)]
        with live[0].cursor() as cursor:
            cursor.copy_from(io.StringIO("2\n3\n"), "shadow_test")
        assert query(shadow[0], "SELECT id FROM shadow_test ORDER BY id") == [(1,), (2,), (3,)]
        query(live[0], "LISTEN sample_events")
        query(shadow[0], "NOTIFY sample_events, 'shadow'")
        query(live[0], "SELECT 1")
        assert not live[0].notifies
        with contextlib.closing(backend(root, "old", "one")) as sender:
            query(sender, "NOTIFY sample_events, 'live'")
        query(live[0], "SELECT 1")
        assert [event.payload for event in live[0].notifies] == ["live"]
        verify_unnamed_preparation("one", "writer_a", root)
        query(live[1], "INSERT INTO shadow_test VALUES (10)")
        assert query(live[1], "SELECT id FROM shadow_test") == [(10,)]
        assert query(shadow[1], "SELECT id FROM shadow_test") == []
        verify_unnamed_preparation("two", "writer_b")
        query(live[2], "INSERT INTO shadow_test VALUES (20)")
        wait_for(lambda: query(shadow[2], "SELECT id FROM shadow_test") == [(20,)], "durable shadow")
        with contextlib.closing(client("one", "writer_a", connection_factory=LogicalReplicationConnection)) as repl:
            assert query(repl, "IDENTIFY_SYSTEM")
        with contextlib.closing(client("one", "writer_a", connection_factory=PhysicalReplicationConnection)) as repl:
            position = query(repl, "IDENTIFY_SYSTEM")[0][2]
            with repl.cursor() as cursor:
                cursor.start_replication(start_lsn=position)
        with urllib.request.urlopen("http://127.0.0.1:9090/metrics", timeout=2) as response:
            metrics = response.read().decode()
        assert 'pgprox_shadow_units_total{outcome="match"}' in metrics
        query(shadow[0], "BEGIN")
        query(shadow[0], "LOCK TABLE shadow_test IN ACCESS EXCLUSIVE MODE")
        start = time.monotonic()
        assert query(live[0], "SELECT count(*) FROM shadow_test") == [(3,)]
        assert 0.25 < time.monotonic() - start < 1.8
        query(shadow[0], "ROLLBACK")
        with urllib.request.urlopen("http://127.0.0.1:9090/metrics", timeout=2) as response:
            assert 'pgprox_shadow_units_total{outcome="timeout"} 1' in response.read().decode()


@contextlib.contextmanager
def proxy_up(binary, flags, env, log):
    with log.open("a") as output:
        proxy = subprocess.Popen([str(binary), *flags], env=env, stdout=output, stderr=output)
        try:
            def listening():
                if proxy.poll() is not None:
                    raise RuntimeError(log.read_text())
                with socket.socket() as probe:
                    return probe.connect_ex(("127.0.0.1", 6432)) == 0
            wait_for(listening, "pgprox to listen")
            yield
        except BaseException:
            print(log.read_text())
            raise
        finally:
            proxy.terminate()
            try:
                proxy.wait(timeout=8)
            except subprocess.TimeoutExpired:
                proxy.kill()
                proxy.wait()


def queue_for_restart(root):
    with contextlib.closing(backend(root, "new", "three")) as shadow:
        query(shadow, "ALTER ROLE writer_c NOLOGIN")
    with contextlib.closing(client("three", "writer_c")) as first:
        query(first, "INSERT INTO shadow_test VALUES (30)")
        query(first, "INSERT INTO shadow_test VALUES (31)")
    with contextlib.closing(client("three", "writer_c")) as second:
        query(second, "INSERT INTO shadow_test VALUES (40)")
    spool = root / "spool"
    wait_for(lambda: len(list(spool.glob("*.pending"))) == 3, "three durable records")


def mark_uncertain(root):
    pending = sorted((root / "spool").glob("*.pending"))
    streams = {}
    for path in pending:
        streams.setdefault(path.stem.split("-")[0], []).append(path)
    stream, entries = next((name, files) for name, files in streams.items() if len(files) == 2)
    entries[0].rename(entries[0].with_suffix(".intent"))
    with contextlib.closing(backend(root, "new", "three")) as shadow:
        query(shadow, "ALTER ROLE writer_c LOGIN")
    return stream


def verify_restart(root, stream):
    with contextlib.closing(backend(root, "new", "three")) as shadow:
        wait_for(
            lambda: query(shadow, "SELECT id FROM shadow_test ORDER BY id") == [(20,), (40,)],
            "the independent pending stream to replay",
        )
    with contextlib.closing(psycopg2.connect(
        host="127.0.0.1", port=6432, dbname="postgres", user="shadow_admin",
        password="fixture-admin", sslmode="disable", connect_timeout=5,
    )) as admin:
        admin.autocommit = True
        assert query(admin, "SHOW SHADOWS") == [(stream, "1", "uncertain_write")]
        query(admin, f"DISCARD SHADOW {stream}")
        assert query(admin, "SHOW SHADOWS") == []
    assert list((root / "spool").iterdir()) == []


def verify_read_only(root):
    verify_unnamed_preparation("one", "writer_a")
    with contextlib.closing(client("one", "writer_a",
                                   options="-c default_transaction_read_only=off")) as live:
        assert query(live, "SELECT set_config('default_transaction_read_only', 'off', false)") == [("off",)]
        assert query(live, "SELECT shadow_insert(90)") == [(90,)]
        query(live, "BEGIN")
        assert query(live, "SELECT shadow_insert(91)") == [(91,)]
        query(live, "COMMIT")
    with contextlib.closing(backend(root, "new", "one")) as shadow:
        assert query(shadow, "SELECT id FROM shadow_test ORDER BY id") == [(1,), (2,), (3,)]


def run(binary, component, native):
    with tempfile.TemporaryDirectory(prefix="pgprox-shadow-") as name, contextlib.ExitStack() as stack:
        root = Path(name)
        root.chmod(0o755)
        stack.enter_context(postgres(root, "old", "127.0.0.2"))
        stack.enter_context(postgres(root, "new", "127.0.0.3"))
        setup(root)
        snapshot = root / "snapshot.json"
        write_snapshot(snapshot, "old-db", "old")
        offers = json.loads(snapshot.read_text())
        offers["tenants"][0]["physical_replication"] = True
        offers["tenants"][1]["shadow"] = {
            "server": {"host": "new-db", "port": 5432},
            "password": "new-b", "transaction_sampling": True,
            "ready_file": str(root / "shadow-ready"),
        }
        snapshot.write_text(json.dumps(offers))
        env = dict(os.environ, PGPROX_EXAMPLE_SNAPSHOT=str(snapshot), RUST_LOG="info",
                   PGPROX_ADMIN_PASSWORD="fixture-admin")
        for tenant, _, _ in TENANTS:
            env[f"SHADOW_TEST_{tenant.upper()}"] = f"new-{tenant}"
        config = configuration(root)
        flags = [
            "--config", str(config), "--insecure-plaintext-auth",
            "--admin-user", "shadow_admin",
        ]
        if native:
            library = root / "resolver.so"
            example = Path(__file__).with_name("example.c")
            subprocess.run(["cc", "-std=c11", "-shared", "-fPIC", str(example), "-o", str(library)],
                           check=True)
            flags += ["--resolver-native", str(library)]
        else:
            flags += ["--resolver-wasm", str(component), "--resolver-dir", str(root),
                      "--resolver-env", "PGPROX_EXAMPLE_SNAPSHOT"]
        log = root / "proxy.log"
        with proxy_up(binary, flags, env, log):
            verify(root)
            queue_for_restart(root)
        stream = mark_uncertain(root)
        doc = json.loads(config.read_text())
        doc["shadow"]["tenants"]["a"]["writes"] = "read_only"
        config.write_text(json.dumps(doc))
        with proxy_up(binary, flags, env, log):
            verify_restart(root, stream)
            verify_read_only(root)
            wait_for(lambda: log.read_text().count("25006") >= 2,
                     "read-only SQLSTATE from both shadow transactions")
        doc["shadow"]["tenants"]["a"].update(writes="commit", client_opt_in=True)
        config.write_text(json.dumps(doc))
        with proxy_up(binary, flags, env, log):
            verify_named_preparation_after_opt_out()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pgprox", type=Path)
    parser.add_argument("component", type=Path)
    parser.add_argument("--native", action="store_true")
    args = parser.parse_args()
    run(args.pgprox, args.component, args.native)
