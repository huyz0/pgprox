"""Run the same workload and seeded tenant mix directly and through pgprox."""

import argparse
import json
import os
from pathlib import Path
import pwd
import secrets
import socket
import subprocess
import tempfile
import time
from contextlib import ExitStack
from urllib.error import URLError
from urllib.request import urlopen

import yaml


def ports(count):
    with ExitStack() as stack:
        listeners = [stack.enter_context(socket.socket()) for _ in range(count)]
        for listener in listeners:
            listener.bind(("127.0.0.1", 0))
        return [listener.getsockname()[1] for listener in listeners]


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def start(stack, command, log, environment=None):
    with log.open("w") as output:
        process = subprocess.Popen(command, stdout=output, stderr=output, env=environment)
    stack.callback(stop, process)
    return process


def wait_ready(probe, process, name):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline and process.poll() is None:
        if probe():
            return
        time.sleep(0.1)
    raise RuntimeError(f"{name} did not start; see its log in the output directory")


def proxy_ready(port):
    try:
        with urlopen(f"http://127.0.0.1:{port}/readyz", timeout=1) as response:
            return response.status == 200
    except (URLError, TimeoutError):
        return False


def tenant_names(workload):
    for group in yaml.safe_load(workload.read_text())["tenants"]:
        for index in range(group["count"]):
            yield f"{group['name']}-{index}"


def postgres(stack, scratch, out, port, cap):
    binaries = Path(subprocess.check_output(["pg_config", "--bindir"], text=True).strip())
    as_postgres = []
    if os.geteuid() == 0:
        account = pwd.getpwnam("postgres")
        os.chown(scratch, account.pw_uid, account.pw_gid)
        as_postgres = ["runuser", "-u", "postgres", "--"]
    init = as_postgres + [binaries / "initdb", "-D", scratch / "data", "-U", "postgres",
                          "--auth-local=trust", "--auth-host=scram-sha-256"]
    with (out / "initdb.log").open("w") as log:
        subprocess.run(init, stdout=log, stderr=log, check=True)

    # Local sockets are used only by the harness for schema creation and observation.
    local = scratch / "postgres"
    local.mkdir()
    if as_postgres:
        os.chown(local, account.pw_uid, account.pw_gid)
    control = as_postgres + [binaries / "pg_ctl", "-D", scratch / "data", "-s"]
    server_options = (f"-p {port} -c listen_addresses=127.0.0.1 "
                      f"-c max_connections={cap + 10} -c unix_socket_directories={local}")
    with (out / "postgres.log").open("w") as log:
        # pg_ctl returns after the server is ready and detached.
        subprocess.run(control + ["-o", server_options, "-l", scratch / "postgres.log", "start"],
                       stdout=log, stderr=log, check=True)
    stack.callback(save_postgres_log, scratch / "postgres.log", out / "postgres.log")
    stack.callback(subprocess.run, control + ["-m", "fast", "stop"], check=True)

    client = ["-h", local, "-p", str(port), "-U", "postgres"]
    psql = [binaries / "psql", *client, "-XAtq", "-v", "ON_ERROR_STOP=1"]
    sql(psql, "postgres", "CREATE DATABASE scale_template;")
    with (out / "pgbench-init.log").open("w") as log:
        subprocess.run([binaries / "pgbench", *client, "-iqs", "1", "scale_template"],
                       stdout=log, stderr=log, check=True)
    return psql


def save_postgres_log(source, target):
    target.write_bytes(source.read_bytes())


def sql(psql, database, statement):
    return subprocess.run([*psql, "-d", database], input=statement, stdout=subprocess.PIPE,
                          text=True, check=True, timeout=60).stdout


def provision(psql, workload, manifest):
    entries = []
    roles = []
    fd = os.open(manifest, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as logins:
        for index, tenant in enumerate(tenant_names(workload)):
            role = f"scale_role_{index}"
            database = f"scale_tenant_{index}"
            password = secrets.token_hex(16)
            sql(psql, "postgres", f"CREATE ROLE {role} LOGIN PASSWORD '{password}';\n"
                f"CREATE DATABASE {database} TEMPLATE scale_template OWNER {role};\n"
                f"REVOKE CONNECT ON DATABASE {database} FROM PUBLIC;")
            sql(psql, database, f"GRANT ALL ON ALL TABLES IN SCHEMA public TO {role};\n"
                f"GRANT ALL ON ALL SEQUENCES IN SCHEMA public TO {role};")
            logins.write(f"{tenant}\t{database}\t{role}\t{password}\n")
            entries.append(f"{role}:{password}:{database}")
            roles.append(f"{database}/{role}")
    return ",".join(entries), roles


def observe(psql):
    rows = sql(psql, "postgres", """
        SELECT datname || '/' || usename, count(*)
        FROM pg_stat_activity
        WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()
        GROUP BY datname, usename;
    """)
    return {key: int(count) for key, count in (row.split("|") for row in rows.splitlines())}


def rss(pid):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            return int(line.split()[1])
    raise RuntimeError("could not read proxy RSS")


def phase(args, psql, name, port, count, manifest, proxy=None):
    report = args.out / f"{name}.json"
    command = [args.binaries / "pgload", "--target", f"127.0.0.1:{port}",
               "--workload", args.workload, "--tenant-file", manifest, "--connections", str(count),
               "--duration", str(args.duration), "--seed", str(args.seed), "--out", report]
    peak_rss = peak_connections = 0
    by_identity = {}
    with ExitStack() as stack:
        load = start(stack, command, args.out / f"{name}.log")
        while load.poll() is None:
            current = observe(psql)
            peak_connections = max(peak_connections, sum(current.values()))
            for identity, observed in current.items():
                by_identity[identity] = max(by_identity.get(identity, 0), observed)
            if proxy:
                peak_rss = max(peak_rss, rss(proxy.pid))
            time.sleep(0.25)
        if load.returncode:
            raise RuntimeError(f"{name} failed; see {name}.log")
    summary = json.loads(report.read_text())
    summary.update(upstream_peak=peak_connections, upstream_by_database_and_role=by_identity,
                   proxy_peak_rss_kib=peak_rss)
    return summary


def run(args):
    args.out.mkdir(parents=True, exist_ok=True)
    args.binaries = args.binaries.resolve()
    db_port, proxy_port, admin_port, gossip_port = ports(4)
    with tempfile.TemporaryDirectory(prefix="pgprox-mix-") as directory, ExitStack() as stack:
        scratch = Path(directory)
        psql = postgres(stack, scratch, args.out, db_port, args.cap)
        # The manifest and the sidecar's role table contain only synthetic credentials.
        manifest = scratch / "tenants.tsv"
        roles, expected = provision(psql, args.workload, manifest)
        sidecar_socket = scratch / "resolver.sock"
        sidecar_env = {key: value for key, value in os.environ.items()
                       if not key.startswith("PGPROX_MOCK_")}
        sidecar_env.update(PGPROX_MOCK_ROLES=roles, PGPROX_MOCK_PRIMARY=f"127.0.0.1:{db_port}",
                           PGPROX_MOCK_REPLICAS="", PGPROX_MOCK_TLS="disabled")
        sidecar = start(stack, [args.binaries / "mock_sidecar", sidecar_socket],
                        args.out / "sidecar.log", sidecar_env)
        wait_ready(sidecar_socket.is_socket, sidecar, "sidecar")
        config = scratch / "config.yaml"
        config.write_text(f"max_client_conns: {args.connections + 10}\n"
                          f"servers:\n  - server: 127.0.0.1:{db_port}\n"
                          f"    max_connections: {args.cap}\n    guaranteed_fraction: 1.0\n"
                          "nodes:\n  pgprox-1: {}\n")
        proxy = start(stack, [args.binaries / "pgprox", "--config", config, "--sidecar", sidecar_socket,
                              "--listen", f"127.0.0.1:{proxy_port}", "--admin", f"127.0.0.1:{admin_port}",
                              "--gossip", f"127.0.0.1:{gossip_port}", "--node", "1", "--node-name", "pgprox-1",
                              "--client-auth", "scram"], args.out / "proxy.log")
        wait_ready(lambda: proxy_ready(admin_port), proxy, "pgprox")

        matched = min(args.connections, args.cap)
        idle_rss = rss(proxy.pid)
        direct = phase(args, psql, "direct", db_port, matched, manifest)
        time.sleep(args.settle)
        proxy_matched = phase(args, psql, "proxy-matched", proxy_port, matched, manifest, proxy)
        time.sleep(args.settle)
        proxy_full = phase(args, psql, "proxy", proxy_port, args.connections, manifest, proxy)
        summary = dict(tenants_provisioned=len(expected), idle_proxy_rss_kib=idle_rss,
                       upstream_cap=args.cap, direct=direct, proxy_matched=proxy_matched,
                       proxy_full=proxy_full,
                       added_p99_us=proxy_matched["latency"]["p99_us"] - direct["latency"]["p99_us"])
        report = args.out / "tenant-summary.json"
        report.write_text(json.dumps(summary, indent=2) + "\n")
        print(f"{args.connections} clients, {len(expected)} provisioned tenants, "
              f"{len(proxy_full['upstream_by_database_and_role'])} observed tenant logins, "
              f"peak {proxy_full['upstream_peak']}/{args.cap} upstream connections; {report}")
        for result in (direct, proxy_matched, proxy_full):
            if not result["transactions"] or not result["upstream_by_database_and_role"]:
                raise RuntimeError("a measurement saw no work or upstream connections")
            if result["upstream_by_database_and_role"].keys() - set(expected):
                raise RuntimeError("the observer found an unexpected database and role pairing")
        if direct["errors"] or proxy_matched["errors"]:
            raise RuntimeError("a matched measurement saw transaction or connection errors")
        capacity_errors = proxy_full["outcomes"].get("53300", {}).get("count", 0)
        if proxy_full["errors"] > capacity_errors:
            raise RuntimeError("the full measurement had errors other than capacity refusals")
        if proxy_full["upstream_peak"] > args.cap:
            raise RuntimeError("the shared upstream cap was exceeded")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workload", type=Path)
    parser.add_argument("connections", type=int)
    parser.add_argument("duration", type=int)
    parser.add_argument("settle", type=float)
    parser.add_argument("seed", type=int)
    parser.add_argument("cap", type=int)
    parser.add_argument("out", type=Path)
    parser.add_argument("binaries", type=Path)
    options = parser.parse_args()
    if min(options.connections, options.duration, options.cap) < 1 or options.settle < 0:
        parser.error("connections, duration, and cap must be positive, and settle must be nonnegative")
    run(options)
