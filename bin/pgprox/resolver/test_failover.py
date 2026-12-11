"""Live, sidecar-free resolver test in an isolated Linux test container.

Requires PostgreSQL, psycopg2, cc, and the pgprox and WASI fixture binaries.
The container maps old-db and new-db to 127.0.0.2 and 127.0.0.3.
"""

import argparse
import base64
import contextlib
import json
import os
from pathlib import Path
import pwd
import socket
import subprocess
import tempfile
import time

import psycopg2

# The fixtures use a JWT-shaped marker with an empty payload and no real signature.
def fixture_token():
    header = base64.urlsafe_b64encode(b'{"alg":"ES256"}').decode().rstrip("=")
    payload = base64.urlsafe_b64encode(b"{}").decode().rstrip("=")
    return f"{header}.{payload}.signature"


TOKEN = fixture_token()
TENANTS = (("a", "one", "writer_a"), ("b", "two", "writer_b"), ("c", "three", "writer_c"))


def pg_command(name, *args):
    bindir = subprocess.check_output(["pg_config", "--bindir"], text=True).strip()
    command = [str(Path(bindir) / name), *map(str, args)]
    if os.geteuid() == 0:
        command[:0] = ["runuser", "-u", "postgres", "--"]
    subprocess.run(command, check=True, stdout=subprocess.DEVNULL)


@contextlib.contextmanager
def postgres(root, label, host):
    data = root / label
    data.mkdir()
    if os.geteuid() == 0:
        uid = pwd.getpwnam("postgres").pw_uid
        gid = pwd.getpwnam("postgres").pw_gid
        os.chown(data, uid, gid)
    pg_command("initdb", "-D", data, "-U", "postgres", "--auth-host=scram-sha-256",
               "--auth-local=trust")
    pg_command("pg_ctl", "-D", data, "-l", data / "server.log", "-w", "start",
               "-o", f"-h {host} -p 5432 -k {data}")
    stopped = False

    def stop():
        nonlocal stopped
        if not stopped:
            pg_command("pg_ctl", "-D", data, "-w", "stop", "-m", "fast")
            stopped = True

    try:
        with contextlib.closing(psycopg2.connect(host=str(data), user="postgres")) as db:
            db.autocommit = True
            with db.cursor() as cursor:
                for tenant, database, role in TENANTS:
                    cursor.execute(f"CREATE ROLE {role} LOGIN PASSWORD %s", (f"{label}-{tenant}",))
                    cursor.execute(f"CREATE DATABASE {database} OWNER {role}")
        yield stop
    finally:
        stop()


def wait_for(predicate, description):
    for _ in range(120):
        if predicate():
            return
        time.sleep(0.25)
    raise AssertionError(f"timed out waiting for {description}")


def write_snapshot(path, primary, label):
    body = {
        "previous": {"host": "old-db", "port": 5432},
        "primary": {"host": primary, "port": 5432},
        "tenants": [
            {"tenant": tenant, "database": database, "role": role, "token": TOKEN,
             "password": f"{label}-{tenant}"}
            for tenant, database, role in TENANTS
        ],
    }
    replacement = path.with_suffix(".new")
    replacement.write_text(json.dumps(body))
    replacement.replace(path)


def query(session, expected_role, expected_address):
    session.autocommit = True
    with session.cursor() as cursor:
        cursor.execute("SELECT current_user, host(inet_server_addr())")
        assert cursor.fetchone() == (expected_role, expected_address)


def check_mode(binary, component, mode):
    with tempfile.TemporaryDirectory(prefix="pgprox-resolver-") as scratch:
        root = Path(scratch)
        root.chmod(0o755)
        snapshot = root / "snapshot.json"
        write_snapshot(snapshot, "old-db", "old")
        config = root / "config.yaml"
        config.write_text(json.dumps({
            "nodes": {"pgprox-1": {}},
            "servers": [
                {"server": f"{name}:5432", "max_connections": 30, "guaranteed_fraction": 1.0}
                for name in ("old-db", "new-db")
            ],
        }))
        flags = ["--config", str(config), "--insecure-plaintext-auth"]
        if mode == "wasm":
            flags += ["--resolver-wasm", str(component), "--resolver-dir", str(root),
                      "--resolver-env", "PGPROX_EXAMPLE_SNAPSHOT"]
        else:
            library = root / "resolver.so"
            example = Path(__file__).with_name("example.c")
            subprocess.run(["cc", "-std=c11", "-shared", "-fPIC", str(example), "-o", str(library)],
                           check=True)
            flags += ["--resolver-native", str(library)]

        log = root / "proxy.log"
        with contextlib.ExitStack() as stack, log.open("w") as logs:
            stop_old = stack.enter_context(postgres(root, "old", "127.0.0.2"))
            stack.enter_context(postgres(root, "new", "127.0.0.3"))
            env = dict(os.environ, PGPROX_EXAMPLE_SNAPSHOT=str(snapshot), RUST_LOG="info")
            proxy = subprocess.Popen([str(binary), *flags], env=env, stdout=logs, stderr=logs)
            try:
                def running():
                    if proxy.poll() is not None:
                        raise RuntimeError(log.read_text())
                    with socket.socket() as probe:
                        return probe.connect_ex(("127.0.0.1", 6432)) == 0
                wait_for(running, "pgprox to listen")
                sessions = []
                for _, database, role in TENANTS[:2]:
                    session = stack.enter_context(contextlib.closing(psycopg2.connect(
                        host="127.0.0.1", port=6432, database=database, user=role,
                        password=TOKEN, sslmode="disable", connect_timeout=5,
                    )))
                    sessions.append((role, session))
                    query(session, role, "127.0.0.2")
                write_snapshot(snapshot, "new-db", "new")
                stop_old()
                wait_for(lambda: "local resolver topology refreshed" in log.read_text(), "the replacement primary")
                for role, session in sessions:
                    query(session, role, "127.0.0.3")
                # The native resolver still names the old primary. Use a
                # database whose startup parameters the proxy has never cached.
                _, database, role = TENANTS[-1]
                fresh = stack.enter_context(contextlib.closing(psycopg2.connect(
                    host="127.0.0.1", port=6432, database=database, user=role,
                    password=TOKEN, sslmode="disable", connect_timeout=5,
                )))
                query(fresh, role, "127.0.0.3")
                if mode == "wasm":
                    # Rotate passwords at the same endpoint and force fresh
                    # upstream authentication for the original clients.
                    with contextlib.closing(psycopg2.connect(host=str(root / "new"), user="postgres")) as db:
                        db.autocommit = True
                        with db.cursor() as cursor:
                            for tenant, _, role in TENANTS[:2]:
                                cursor.execute(f"ALTER ROLE {role} PASSWORD %s", (f"rotated-{tenant}",))
                            write_snapshot(snapshot, "new-db", "rotated")
                            cursor.execute("SELECT pg_terminate_backend(pid) FROM pg_stat_activity "
                                           "WHERE usename IN ('writer_a', 'writer_b')")
                    # A watcher can report suspected failure before a client
                    # needs a new upstream connection with the rotated password.
                    time.sleep(1.25)
                    for role, session in sessions:
                        query(session, role, "127.0.0.3")
                    # The replacement's watcher must also reconnect using a
                    # refreshed password and keep the primary available.
                    time.sleep(1.25)
                    for role, session in sessions:
                        query(session, role, "127.0.0.3")
                secrets = (TOKEN,) + tuple(f"{phase}-{tenant}" for phase in ("old", "new", "rotated")
                                           for tenant, _, _ in TENANTS)
                assert all(secret not in log.read_text() for secret in secrets)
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
        print(f"{mode}: existing sessions moved and a cold login reached the replacement")


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("pgprox", type=Path)
    args.add_argument("component", type=Path)
    options = args.parse_args()
    for kind in ("wasm", "native"):
        check_mode(options.pgprox, options.component, kind)
