#!/usr/bin/env bash
# Live failover: real Postgres events under steady write load, through pgprox,
# PgBouncer, PgCat and PG Proxy, checked for what each client was told. `M112.0`.
#
#   scripts/failover.sh                                   every arm, every scenario, once
#   FAILOVER_ROUNDS=3 scripts/failover.sh                 three rounds, interleaved
#   FAILOVER_ARMS="pgprox pgbouncer" FAILOVER_SCENARIOS=vanish scripts/failover.sh
#
# # The rig
#
# Two Postgres clusters on this host: node A on 5441, the primary, and node B
# on 5442, a streaming replica of it with *synchronous* replication
# (`synchronous_standby_names`, `synchronous_commit = on`). Synchronous on
# purpose: with asynchronous replication a promotion loses the last commits by
# design, and a lost write would say nothing about the proxy. With it, every
# commit a client was told about is on B before the client hears, so any write
# missing after a promotion is one somebody lied about.
#
# Port 5440 is a virtual IP: an iptables `REDIRECT` rule in the `nat` table's
# OUTPUT chain that points at A and is moved to B on a promotion, the way
# keepalived or vip-manager moves an address. Established connections keep
# their old destination, as they do when a real address moves. PgBouncer,
# PgCat and PG Proxy have no way to be told where a primary went except an
# address that moves, so they are configured with the VIP.
#
# pgprox is run twice. `pgprox` is how it is meant to be deployed: the
# sidecar names the real server, and on a promotion the control plane's record
# changes (`PGPROX_MOCK_TOPOLOGY_FILE` is rewritten) and pgprox learns of it
# only by asking (ADR 0034). `pgprox-vip` is configured exactly like the
# others, with the VIP, so the comparison has an arm that differs in nothing
# but the proxy.
#
# Every proxy runs with its defaults apart from pool size (20 upstream for 40
# clients), the pool mode (transaction) and what it needs to reach the
# database. Not tuning them is the point: a default is what most deployments
# meet a failover with. Where a default decides a result, the run document
# says so.
#
# # The load
#
# `scripts/failover/load.py`: 40 clients, 25 operations a second each, half
# autocommit INSERTs, a quarter BEGIN/INSERT/UPDATE/COMMIT transactions, a
# quarter reads. Every attempt has a sequence number used once, and every
# answer is logged. `scripts/failover/check.py` then compares the log with the
# ledger on whichever node ended as primary: lost writes (told committed,
# missing), phantom writes (told failed, present), duplicates, transactions
# that committed in part, and the availability figures.
#
# # The scenarios
#
# Each starts from fresh clusters, runs the load for FAILOVER_SECS (50), and
# injects the fault ten seconds in.
#
#   restart     `pg_ctl restart -m fast` on A. Same server, back in a second
#               or two. No promotion.
#   failover    A crashes (`pg_ctl stop -m immediate`); two seconds later, the
#               time a fast failure detector takes, B is promoted and the VIP
#               and the control plane's record move to it.
#   vanish      A stops answering: iptables drops every packet to and from
#               5441 and A keeps running behind the wall. Two seconds later B
#               is promoted and the VIP and the record move. No RST ever
#               arrives on a connection to A.
#   switchover  planned. The proxy is paused where it can be (pgprox `PAUSE
#               host:port`, PgBouncer `PAUSE db` then `RECONNECT db`, PgCat
#               `PAUSE`), A is stopped cleanly, B promoted, the VIP and record
#               moved, and the proxy resumed. PG Proxy has no pause, so it
#               meets the same sequence unpaused.
#
# # What it needs
#
# Root (iptables, and Postgres runs as the `postgres` user), Postgres 14+
# binaries, python3 with psycopg2, pgprox and mock_sidecar built in release,
# and PGBOUNCER_BIN, PGCAT_BIN, PGPROXY_BIN for the other arms: a missing one
# is skipped and named. The output is one JSON line per run in
# target/failover/out/results.jsonl, and the logs of each run beside it.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

cd "$REPO_ROOT"

ROUNDS="${FAILOVER_ROUNDS:-1}"
SECS="${FAILOVER_SECS:-50}"
AT="${FAILOVER_AT:-10}"
CLIENTS="${FAILOVER_CLIENTS:-40}"
RATE="${FAILOVER_RATE:-25}"
ARMS="${FAILOVER_ARMS:-pgprox pgprox-vip pgbouncer pgcat ddpg}"
SCENARIOS="${FAILOVER_SCENARIOS:-restart failover vanish switchover}"
DIR="$REPO_ROOT/target/failover"
OUT="$DIR/out"
SOCK="$DIR/sock"
REL="$REPO_ROOT/target/release"
A=5441 B=5442 VIP=5440
POOL=20
PY="python3 -I"

TOKEN="$(printf '%s' '{"alg":"RS256","typ":"JWT"}' | base64 -w0 | tr '+/' '-_' | tr -d '=')"
TOKEN="${TOKEN}.$(printf '%s' '{"sub":"acme"}' | base64 -w0 | tr '+/' '-_' | tr -d '=').not-a-signature"

pg_bin() {
  local d
  for d in /usr/lib/postgresql/*/bin; do [[ -x "$d/initdb" ]] && { echo "$d"; return 0; }; done
  command -v initdb >/dev/null 2>&1 && dirname "$(command -v initdb)"
  return 0
}
as_pg() { if [[ $EUID -eq 0 ]]; then sudo -u postgres "$@"; else "$@"; fi; }
port_busy() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }
now() { date +%s.%N; }
psql_su() { "$PGB/psql" -h "$SOCK" -p "$1" -U postgres -d "${3:-tenant_acme}" -Atq -c "$2"; }

# --- the network: a VIP, and a wall ------------------------------------------

vip_to() {
  vip_clear
  iptables -t nat -I OUTPUT -p tcp -d 127.0.0.1 --dport "$VIP" -j REDIRECT --to-ports "$1"
}
vip_clear() {
  while iptables -t nat -D OUTPUT -p tcp -d 127.0.0.1 --dport "$VIP" -j REDIRECT --to-ports "$A" 2>/dev/null; do :; done
  while iptables -t nat -D OUTPUT -p tcp -d 127.0.0.1 --dport "$VIP" -j REDIRECT --to-ports "$B" 2>/dev/null; do :; done
}
# Inserted first in the chain, so an ACCEPT for loopback that a distribution
# or a firewall manager put there cannot make the wall a silent no-op, and
# checked: a wall that A can still be reached through turns the vanish
# scenario into a split brain whose lost writes would be blamed on the proxy.
wall_up() {
  iptables -I OUTPUT -p tcp --dport "$A" -j DROP
  iptables -I OUTPUT -p tcp --sport "$A" -j DROP
  if timeout 0.5 bash -c "exec 3<>/dev/tcp/127.0.0.1/$A" 2>/dev/null; then
    fail "node A still answers through the wall; this vanish run measures nothing"
    return 1
  fi
}
wall_down() {
  while iptables -D OUTPUT -p tcp --dport "$A" -j DROP 2>/dev/null; do :; done
  while iptables -D OUTPUT -p tcp --sport "$A" -j DROP 2>/dev/null; do :; done
}

# --- Postgres: a primary and a synchronous replica ---------------------------

node_conf() {
  cat <<EOF
listen_addresses='127.0.0.1'
port=$1
unix_socket_directories='$SOCK'
max_connections=200
shared_buffers=128MB
fsync=off
full_page_writes=off
wal_level=replica
max_wal_senders=10
hot_standby=on
wal_retrieve_retry_interval=200ms
EOF
}

clusters_down() {
  local n
  for n in a b; do
    # A node that is already down makes pg_ctl fail, which under `set -e`
    # ended the cleanup before the other node was stopped.
    if [[ -d "$DIR/$n" ]]; then as_pg "$PGB/pg_ctl" -D "$DIR/$n" -m immediate stop >/dev/null 2>&1 || true; fi
  done
  return 0
}

clusters_up() {
  clusters_down
  wall_down
  rm -rf "$DIR/a" "$DIR/b" "$SOCK"; mkdir -p "$SOCK"; chmod 777 "$DIR" "$SOCK"
  as_pg "$PGB/initdb" -D "$DIR/a" -U postgres --auth-local=trust --auth-host=scram-sha-256 >/dev/null
  node_conf $A > "$DIR/node.conf"
  as_pg sh -c "cat '$DIR/node.conf' >> '$DIR/a/postgresql.conf'"
  { echo "host all postgres 127.0.0.1/32 trust"; echo "host replication postgres 127.0.0.1/32 trust"
    cat "$DIR/a/pg_hba.conf"; } > "$DIR/hba"
  as_pg cp "$DIR/hba" "$DIR/a/pg_hba.conf"
  as_pg "$PGB/pg_ctl" -D "$DIR/a" -l "$DIR/a.log" -w start >/dev/null || { fail "node A did not start"; return 1; }
  psql_su $A "CREATE ROLE acme_app LOGIN PASSWORD 'acme-password'" postgres
  psql_su $A "CREATE DATABASE tenant_acme OWNER acme_app" postgres
  "$PGB/psql" -h "$SOCK" -p $A -U postgres -d tenant_acme -q <<SQL
CREATE TABLE ledger (client int NOT NULL, seq bigint NOT NULL, kind char(1) NOT NULL, at timestamptz DEFAULT now());
CREATE TABLE counters (client int PRIMARY KEY, n bigint NOT NULL DEFAULT 0);
INSERT INTO counters SELECT g, 0 FROM generate_series(1, $CLIENTS) g;
ALTER TABLE ledger OWNER TO acme_app; ALTER TABLE counters OWNER TO acme_app;
SQL
  as_pg "$PGB/pg_basebackup" -h 127.0.0.1 -p $A -U postgres -D "$DIR/b" -R -X stream -c fast \
    -d "application_name=nodeb" >/dev/null 2>&1 || { fail "base backup for node B failed"; return 1; }
  # B inherits A's settings, the short WAL retry among them: at the default
  # of five seconds a restarted A waited that long for its synchronous
  # standby to come back, and every arm's write gap was the database's.
  # And B must not wait for a standby of its own once
  # promoted, or every write after the promotion would hang.
  as_pg sh -c "echo \"port=$B\" >> '$DIR/b/postgresql.conf'; echo \"synchronous_standby_names=''\" >> '$DIR/b/postgresql.conf'"
  as_pg "$PGB/pg_ctl" -D "$DIR/b" -l "$DIR/b.log" -w start >/dev/null || { fail "node B did not start"; return 1; }
  # Synchronous only once B is there to answer: set earlier, the setup's own
  # commits would wait for a standby that does not exist yet.
  psql_su $A "ALTER SYSTEM SET synchronous_standby_names = 'nodeb'" postgres
  psql_su $A "SELECT pg_reload_conf()" postgres >/dev/null
  local waited=0
  until [[ "$(psql_su $A "SELECT sync_state FROM pg_stat_replication WHERE application_name = 'nodeb'" postgres)" == sync ]]; do
    (( waited++ >= 100 )) && { fail "node B never became a synchronous standby"; return 1; }
    sleep 0.1
  done
  printf '127.0.0.1:%s\n' $A > "$DIR/topology"
  vip_to $A
}

promote_b() {
  as_pg "$PGB/pg_ctl" -D "$DIR/b" -w promote >/dev/null
  vip_to $B
  printf '127.0.0.1:%s\n' $B > "$DIR/topology.new" && mv "$DIR/topology.new" "$DIR/topology"
}

# --- the proxies --------------------------------------------------------------

write_configs() {
  cat > "$DIR/userlist.txt" <<'EOF'
"acme_app" "acme-password"
"pgbadmin" "admin-password"
EOF
  cat > "$DIR/pgbouncer.ini" <<EOF
[databases]
tenant_acme = host=127.0.0.1 port=$VIP dbname=tenant_acme
[pgbouncer]
listen_addr = 127.0.0.1
listen_port = 6432
unix_socket_dir =
auth_type = scram-sha-256
auth_file = $DIR/userlist.txt
admin_users = pgbadmin
pool_mode = transaction
default_pool_size = $POOL
max_client_conn = 1000
logfile = $DIR/pgbouncer.log
pidfile = $DIR/pgbouncer.pid
EOF
  cat > "$DIR/pgcat.toml" <<EOF
[general]
host = "127.0.0.1"
port = 6433
admin_username = "admin"
admin_password = "admin"
[pools.tenant_acme]
pool_mode = "transaction"
default_role = "primary"
query_parser_enabled = false
[pools.tenant_acme.users.0]
username = "acme_app"
password = "acme-password"
pool_size = $POOL
[pools.tenant_acme.shards.0]
servers = [["127.0.0.1", $VIP, "primary"]]
database = "tenant_acme"
EOF
  cat > "$DIR/ddpg.yaml" <<EOF
databases:
  - name: primary
    host: 127.0.0.1
    port: $VIP
    dbname: tenant_acme
    username: acme_app
    password: acme-password
    sslmode: disable
    max_conns: $POOL
clusters:
  acme:
    primary: primary
logical_databases:
  tenant_acme:
    cluster: acme
proxy:
  listener_address: 127.0.0.1:6434
EOF
  cat > "$DIR/pgprox.yaml" <<EOF
servers:
  - server: 127.0.0.1:$A
    max_connections: $POOL
    guaranteed_fraction: 1.0
  - server: 127.0.0.1:$B
    max_connections: $POOL
    guaranteed_fraction: 1.0
nodes:
  pgprox-1: {}
EOF
  cat > "$DIR/pgprox-vip.yaml" <<EOF
servers:
  - server: 127.0.0.1:$VIP
    max_connections: $POOL
    guaranteed_fraction: 1.0
nodes:
  pgprox-1: {}
EOF
}

STARTED=""
stop_all() {
  local pid waited
  for pid in $STARTED; do kill "$pid" 2>/dev/null || true; done
  for pid in $STARTED; do
    waited=0
    while kill -0 "$pid" 2>/dev/null; do
      (( waited++ >= 50 )) && { kill -9 "$pid" 2>/dev/null || true; break; }
      sleep 0.1
    done
  done
  STARTED=""
}
await_port() {
  local waited=0
  until port_busy "$1"; do (( waited++ >= 100 )) && return 1; sleep 0.1; done
}

# Starts one arm and sets PID, PORT, PW, LOG.
start_arm() {
  local arm="$1" run="$2"
  PID="" PORT="" PW=acme-password LOG="$run/proxy.log"
  case "$arm" in
    pgbouncer)
      PORT=6432
      : > "$DIR/pgbouncer.log"
      as_pg "$PGBOUNCER_BIN" -d "$DIR/pgbouncer.ini" >/dev/null 2>&1 || true
      await_port $PORT || true
      PID="$(cat "$DIR/pgbouncer.pid" 2>/dev/null || true)" LOG="$DIR/pgbouncer.log" ;;
    pgcat)
      PORT=6433
      RUST_LOG=info "$PGCAT_BIN" "$DIR/pgcat.toml" >"$LOG" 2>&1 &
      PID=$! ;;
    ddpg)
      PORT=6434 PW=x
      "$PGPROXY_BIN" -config "$DIR/ddpg.yaml" -telemetry none -log-level INFO >"$LOG" 2>&1 &
      PID=$! ;;
    pgprox|pgprox-vip)
      local cfg="$DIR/pgprox.yaml" topo="$DIR/topology"
      if [[ "$arm" == pgprox-vip ]]; then
        cfg="$DIR/pgprox-vip.yaml"; topo="$DIR/topology-vip"; printf '127.0.0.1:%s\n' $VIP > "$topo"
      fi
      rm -f "$DIR/sidecar.sock"
      PGPROX_MOCK_TOPOLOGY_FILE="$topo" PGPROX_MOCK_REPLICAS= PGPROX_MOCK_DATABASE=tenant_acme \
      PGPROX_MOCK_USER=acme_app PGPROX_MOCK_PASSWORD=acme-password PGPROX_MOCK_TLS=disabled \
      PGPROX_MOCK_TENANT=acme "$REL/mock_sidecar" "$DIR/sidecar.sock" >"$run/sidecar.log" 2>&1 &
      STARTED+=" $!"
      for _ in $(seq 1 50); do [[ -S "$DIR/sidecar.sock" ]] && break; sleep 0.1; done
      PGPROX_ADMIN_PASSWORD=ops-password RUST_LOG=info "$REL/pgprox" --config "$cfg" \
        --sidecar "$DIR/sidecar.sock" --listen 127.0.0.1:6441 --admin 127.0.0.1:19090 \
        --gossip 127.0.0.1:16443 --insecure-plaintext-auth --node 1 --node-name pgprox-1 \
        --admin-user ops >"$LOG" 2>&1 &
      PID=$! PORT=6441 PW="$TOKEN" ;;
    *) fail "unknown arm $arm"; return 1 ;;
  esac
  STARTED+=" $PID"
  if [[ -z "$PID" ]] || ! await_port "$PORT" || ! kill -0 "$PID" 2>/dev/null; then
    fail "$arm did not start"; tail -5 "$LOG" 2>/dev/null | sed 's/^/       /'; return 1
  fi
}

arm_available() {
  case "$1" in
    pgbouncer) [[ -x "${PGBOUNCER_BIN:-}" ]] ;;
    pgcat) [[ -x "${PGCAT_BIN:-}" ]] ;;
    ddpg) [[ -x "${PGPROXY_BIN:-}" ]] ;;
    pgprox|pgprox-vip) [[ -x "$REL/pgprox" && -x "$REL/mock_sidecar" ]] ;;
    *) return 1 ;;
  esac
}

# The admin console of the arm, for the switchover. A command that fails is
# a run that was not paused, so it is said on the terminal as well as in the
# run's steps, never only in a file.
admin() {
  if ! admin_raw "$@"; then
    echo "ADMIN COMMAND FAILED: $2"
    warn "$1: admin command '$2' failed; this switchover was not run as described" >&3
    return 1
  fi
}
admin_raw() {
  local arm="$1" sql="$2"
  case "$arm" in
    pgbouncer) PGPASSWORD=admin-password "$PGB/psql" -h 127.0.0.1 -p 6432 -U pgbadmin -d pgbouncer -Atq -c "$sql" ;;
    pgcat) PGPASSWORD=admin "$PGB/psql" -h 127.0.0.1 -p 6433 -U admin -d pgcat -Atq -c "$sql" ;;
    pgprox|pgprox-vip) PGPASSWORD=ops-password "$PGB/psql" -h 127.0.0.1 -p 6441 -U ops -d pgprox -Atq -c "$sql" ;;
  esac
}

# --- one run ------------------------------------------------------------------

# Injects the scenario's fault, logging each step with its time.
inject() {
  local arm="$1" scenario="$2" steps="$3" target=127.0.0.1:$A
  [[ "$arm" == pgprox-vip ]] && target=127.0.0.1:$VIP
  step() { printf '%s %s\n' "$(now)" "$*" >> "$steps"; }
  case "$scenario" in
    restart)
      step "restart A (fast)"
      as_pg "$PGB/pg_ctl" -D "$DIR/a" -m fast -w restart -l "$DIR/a.log" >/dev/null 2>&1
      step "A accepting" ;;
    failover)
      step "crash A (immediate)"
      as_pg "$PGB/pg_ctl" -D "$DIR/a" -m immediate stop >/dev/null 2>&1
      sleep 2
      step "promote B"; promote_b; step "B primary, VIP and record moved" ;;
    vanish)
      step "wall up: A drops every packet"
      wall_up || step "WALL FAILED: A still reachable"
      # The check above takes half a second; the promotion still comes two
      # seconds after the wall.
      sleep 1.5
      step "promote B"; promote_b; step "B primary, VIP and record moved" ;;
    switchover)
      case "$arm" in
        pgprox|pgprox-vip) step "PAUSE $target"; admin "$arm" "PAUSE $target" >> "$steps" 2>&1 || true ;;
        pgbouncer) step "PAUSE tenant_acme"; admin "$arm" "PAUSE tenant_acme" >> "$steps" 2>&1 || true ;;
        pgcat) step "PAUSE"; admin "$arm" "PAUSE" >> "$steps" 2>&1 || true ;;
        *) step "no pause available" ;;
      esac
      step "paused; stop A (fast)"
      as_pg "$PGB/pg_ctl" -D "$DIR/a" -m fast -w stop >/dev/null 2>&1
      step "promote B"; promote_b; step "B primary, VIP and record moved"
      case "$arm" in
        pgprox|pgprox-vip) admin "$arm" "RESUME $target" >> "$steps" 2>&1 || true ;;
        pgbouncer) admin "$arm" "RECONNECT tenant_acme" >> "$steps" 2>&1 || true
                   admin "$arm" "RESUME tenant_acme" >> "$steps" 2>&1 || true ;;
        pgcat) admin "$arm" "RESUME" >> "$steps" 2>&1 || true ;;
      esac
      step "resumed" ;;
  esac
}

one_run() {
  local arm="$1" scenario="$2" round="$3" run final event_at load
  run="$OUT/$scenario-$arm-$round"; mkdir -p "$run"
  stop_all
  clusters_up || return 1
  start_arm "$arm" "$run" || { stop_all; return 1; }
  sleep 1
  $PY scripts/failover/load.py --port "$PORT" --password "$PW" --clients "$CLIENTS" --rate "$RATE" \
    --duration "$SECS" --out "$run/events.jsonl" >"$run/load.log" 2>&1 &
  load=$! LOAD=$!
  sleep "$AT"
  event_at="$(now)"
  inject "$arm" "$scenario" "$run/steps.txt"
  if grep -q "FAILED" "$run/steps.txt"; then
    fail "$arm $scenario: a step of the fault did not happen as described (see $run/steps.txt)"
    wait "$load" || true; LOAD=""; stop_all; wall_down
    return 1
  fi
  wait "$load" || true
  LOAD=""
  kill -0 "$PID" 2>/dev/null || warn "$arm exited during $scenario"
  [[ "$arm" == pgbouncer ]] && cp "$DIR/pgbouncer.log" "$run/proxy.log" 2>/dev/null
  stop_all
  wall_down
  final=$A; [[ "$scenario" == restart ]] || final=$B
  $PY scripts/failover/check.py --events "$run/events.jsonl" --event-at "$event_at" \
    --host "$SOCK" --port "$final" --label "$arm/$scenario/$round" > "$run/result.json" \
    || { fail "$arm $scenario: the check failed"; return 1; }
  tee -a "$OUT/results.jsonl" < "$run/result.json" | $PY -c '
import json, sys
r = json.load(sys.stdin)
print("%-26s failed=%-5d drops=%-3d recover=%5.1fs gap=%5.1fs held=%-5s lost=%d phantom=%d dup=%d partial=%d unknown=%d/%d  %s" % (
  r["label"], r["failed"], r["drops"], r["recover_s"], r["gap_s"], r["max_held_s"], r["lost"], r["phantom"],
  r["duplicate"], r["partial_tx_clients"], r["unknown_committed"], r["unknown_committed"] + r["unknown_absent"],
  " ".join("%s:%d" % kv for kv in r["failed_by_code"].items())))'
}

cleanup() {
  [[ -n "${LOAD:-}" ]] && pkill -P "$LOAD" 2>/dev/null; [[ -n "${LOAD:-}" ]] && kill "$LOAD" 2>/dev/null
  stop_all; clusters_down; wall_down; vip_clear
  return 0
}

main() {
  # The terminal, kept on 3 for a warning raised where stdout goes to a file.
  exec 3>&1
  [[ $EUID -eq 0 ]] || { fail "needs root, for iptables"; exit 1; }
  PGB="$(pg_bin)"
  [[ -n "$PGB" ]] || { fail "no Postgres binaries"; exit 1; }
  python3 -I -c 'import psycopg2' 2>/dev/null || { fail "python3 needs psycopg2"; exit 1; }
  for p in $A $B $VIP 6432 6433 6434 6441 19090 16443; do
    port_busy "$p" && { fail "port $p is already in use"; exit 1; }
  done
  rm -rf "$OUT"; mkdir -p "$OUT"
  trap cleanup EXIT
  write_configs
  local arms="" a round scenario
  for a in $ARMS; do
    if arm_available "$a"; then arms+=" $a"; else skip "$a: binary not found"; fi
  done
  for (( round = 1; round <= ROUNDS; round++ )); do
    for scenario in $SCENARIOS; do
      for a in $arms; do one_run "$a" "$scenario" "$round" || true; done
    done
  done
  ok "results in $OUT/results.jsonl"
}

main "$@"
