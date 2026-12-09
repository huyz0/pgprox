#!/usr/bin/env bash
# pgprox against PgBouncer, PgCat and PG Proxy, natively, pinned. `M108.0`.
#
#   scripts/compare-native.sh                 every arm, every phase
#   COMPARE_ROUNDS=1 COMPARE_SECS=5 scripts/compare-native.sh   a quick look
#   COMPARE_ARMS="pgprox pgbouncer" scripts/compare-native.sh   two arms
#
# `compare.sh` runs the same comparison in containers. This one exists because
# a 4-vCPU cloud box cannot pull every image it needs, and because a container
# per arm adds a bridge and a NAT to every transaction, which on loopback is a
# large part of what is being measured. Everything here runs on the host.
#
# # What it needs
#
#   * Postgres 14 or later (initdb, pg_ctl, pgbench, psql on PATH or in
#     /usr/lib/postgresql/*/bin). The run starts its own cluster in
#     target/compare-native and stops it afterwards.
#   * PGBOUNCER_BIN, PGCAT_BIN and PGPROXY_BIN pointing at the three other
#     poolers. An arm whose binary is missing is skipped and named, never
#     reported as a zero.
#   * `taskset`. Four CPUs or more: each pooler gets CPU 0, Postgres CPUs 1
#     and 2, the client CPU 3. One core per pooler is the fair comparison,
#     since PgBouncer is one thread, and it keeps the client and the database
#     off the core being measured.
#
# # What it measures
#
#   flood   pgbench -S, simple, extended and prepared, at 10 and 100 clients:
#           TPS, and the pooler's own user and kernel CPU per transaction from
#           /proc/<pid>/stat, all of its threads.
#   paced   the reference workload (docs/internal/product/perf/workload.yaml)
#           through pgload at 200 and 2,000 connections: transactions, p50,
#           p99, errors, peak RSS, peak upstream connections, CPU per
#           transaction. Logins and churn are in that CPU figure.
#   idle    5,000 connections on the idle-tail workload: the pooler's RSS
#           before and while holding them, and bytes per connection.
#
# Rounds are interleaved, every arm once per round, so no arm is measured only
# at one point in the machine's afternoon. Each arm is started fresh for each
# measurement and stopped after it; nothing else runs beside it.
#
# The output is raw lines in target/compare-native/out/, one per measurement.
# The run document that quotes them reports medians and ranges.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

cd "$REPO_ROOT"

ROUNDS="${COMPARE_ROUNDS:-3}"
SECS="${COMPARE_SECS:-15}"
PACED_SECS="${COMPARE_PACED_SECS:-30}"
ARMS="${COMPARE_ARMS:-direct pgprox pgprox-unix pgbouncer pgbouncer-unix pgcat ddpg-off ddpg-always}"
DIR="$REPO_ROOT/target/compare-native"
OUT="$DIR/out"
PG_PORT=5432
SOCK="$DIR/sock"
REL="$REPO_ROOT/target/release"

TOKEN="$(printf '%s' '{"alg":"RS256","typ":"JWT"}' | base64 -w0 | tr '+/' '-_' | tr -d '=')"
TOKEN="${TOKEN}.$(printf '%s' '{"sub":"acme"}' | base64 -w0 | tr '+/' '-_' | tr -d '=').not-a-signature"

pg_bin() {
  local d
  for d in /usr/lib/postgresql/*/bin; do [[ -x "$d/initdb" ]] && { echo "$d"; return; }; done
  dirname "$(command -v initdb)"
}
PGB="$(pg_bin)"

# Postgres runs as whoever owns the data directory. Root cannot run it, so as
# root the cluster belongs to the `postgres` user the package created.
as_pg() { if [[ $EUID -eq 0 ]]; then sudo -u postgres "$@"; else "$@"; fi; }

pg_up() {
  rm -rf "$DIR"; mkdir -p "$OUT" "$SOCK"; chmod 777 "$DIR" "$SOCK"
  as_pg "$PGB/initdb" -D "$DIR/pgdata" -U postgres --auth-local=trust --auth-host=scram-sha-256 >/dev/null
  cat >> "$DIR/pgdata/postgresql.conf" <<EOF
listen_addresses='127.0.0.1'
port=$PG_PORT
unix_socket_directories='$SOCK'
max_connections=400
shared_buffers=512MB
synchronous_commit=off
EOF
  # The direct arm's floor connects as a trust-authenticated role, for the
  # reason deploy/primary/init.sh gives.
  { echo "host all pgload 127.0.0.1/32 trust"; cat "$DIR/pgdata/pg_hba.conf"; } > "$DIR/hba"
  as_pg cp "$DIR/hba" "$DIR/pgdata/pg_hba.conf"
  as_pg taskset -c 1,2 "$PGB/pg_ctl" -D "$DIR/pgdata" -l "$DIR/pg.log" start >/dev/null
  sleep 2
  psql -h "$SOCK" -U postgres -q \
    -c "CREATE ROLE acme_app LOGIN PASSWORD 'acme-password'" \
    -c "CREATE ROLE pgload LOGIN SUPERUSER" \
    -c "CREATE DATABASE tenant_acme OWNER acme_app"
  PGPASSWORD=acme-password "$PGB/pgbench" -h 127.0.0.1 -U acme_app -i -s 1 -q tenant_acme >/dev/null 2>&1
  ok "postgres $("$PGB/postgres" --version | awk '{print $3}') on CPUs 1-2"
}

pg_down() { as_pg "$PGB/pg_ctl" -D "$DIR/pgdata" stop >/dev/null 2>&1 || true; }

write_configs() {
  # Every pooler capped at 60 upstream connections, the number
  # deploy/compare/*.ini and deploy/config/compare.yaml carry.
  cat > "$DIR/userlist.txt" <<'EOF'
"acme_app" "acme-password"
EOF
  cat > "$DIR/pgbouncer.ini" <<EOF
[databases]
tenant_acme = host=127.0.0.1 port=$PG_PORT dbname=tenant_acme
[pgbouncer]
listen_addr = 127.0.0.1
listen_port = 6432
unix_socket_dir =
auth_type = scram-sha-256
auth_file = $DIR/userlist.txt
pool_mode = transaction
default_pool_size = 60
max_db_connections = 60
min_pool_size = 0
max_client_conn = 19000
max_prepared_statements = 500
server_reset_query =
ignore_startup_parameters = extra_float_digits,application_name
logfile = $DIR/pgbouncer.log
pidfile = $DIR/pgbouncer.pid
EOF
  # The same over Postgres's Unix socket, which is what pgprox-unix is
  # compared against: a socket helps whichever pooler uses it.
  sed -e "s#host=127.0.0.1#host=$SOCK#" -e 's#6432#6436#' -e 's#pgbouncer\.pid#pgbouncer-unix.pid#' \
    -e 's#pgbouncer\.log#pgbouncer-unix.log#' "$DIR/pgbouncer.ini" > "$DIR/pgbouncer-unix.ini"
  cat > "$DIR/pgcat.toml" <<EOF
[general]
host = "127.0.0.1"
port = 6433
admin_username = "admin"
admin_password = "admin"
prepared_statements = true
prepared_statements_cache_size = 500
log_client_connections = false
log_client_disconnections = false
[pools.tenant_acme]
pool_mode = "transaction"
default_role = "primary"
query_parser_enabled = false
prepared_statements_cache_size = 500
[pools.tenant_acme.users.0]
username = "acme_app"
password = "acme-password"
pool_size = 60
min_pool_size = 0
[pools.tenant_acme.shards.0]
servers = [["127.0.0.1", $PG_PORT, "primary"]]
database = "tenant_acme"
EOF
  local mode port
  for mode in off always; do
    port=6434; [[ "$mode" == always ]] && port=6435
    # PG Proxy's trust mode, which its binary allows only on loopback.
    cat > "$DIR/ddpg-$mode.yaml" <<EOF
databases:
  - name: primary
    host: 127.0.0.1
    port: $PG_PORT
    dbname: tenant_acme
    username: acme_app
    password: acme-password
    sslmode: disable
    max_conns: 60
    min_conns: 0
    reset_mode: $mode
    application_name: ddpg-$mode
clusters:
  acme:
    primary: primary
logical_databases:
  tenant_acme:
    cluster: acme
proxy:
  listener_address: 127.0.0.1:$port
  max_sessions: 150000
  default_max_user_sessions: 150000
EOF
  done
  local upstream
  for upstream in "tcp 127.0.0.1:$PG_PORT" "unix $SOCK:$PG_PORT"; do
    set -- $upstream
    cat > "$DIR/pgprox-$1.yaml" <<EOF
max_client_conns: 150000
drain_grace: 10s
grant_ttl_cap: 300s
servers:
  - server: $2
    max_connections: 60
    guaranteed_fraction: 0.5
nodes:
  pgprox-1: {}
EOF
  done
}

stop_all() {
  local pidfile
  for pidfile in "$DIR/pgbouncer.pid" "$DIR/pgbouncer-unix.pid"; do
    [[ -f "$pidfile" ]] && kill "$(cat "$pidfile")" 2>/dev/null
  done
  pkill -f "pgcat $DIR" 2>/dev/null
  pkill -f "ddpg-.*yaml -telemetry" 2>/dev/null
  pkill -f "pgprox --config $DIR" 2>/dev/null
  pkill -f "mock_sidecar $DIR" 2>/dev/null
  sleep 1.5
  return 0
}

# Starts one arm alone and sets PID, PORT, USER, PW.
start_arm() {
  stop_all
  USER=acme_app PW=acme-password
  case "$1" in
    direct) PID="$(head -1 "$DIR/pgdata/postmaster.pid")" PORT=$PG_PORT ;;
    pgbouncer|pgbouncer-unix)
      as_pg taskset -c 0 "$PGBOUNCER_BIN" -d "$DIR/$1.ini" >/dev/null 2>&1; sleep 1
      PID="$(cat "$DIR/$1.pid")" PORT=6432
      [[ "$1" == pgbouncer-unix ]] && PORT=6436 ;;
    pgcat)
      RUST_LOG=warn nohup taskset -c 0 "$PGCAT_BIN" "$DIR/pgcat.toml" >"$DIR/pgcat.log" 2>&1 &
      sleep 1.5; PID="$(pgrep -f "pgcat $DIR" | tail -1)" PORT=6433 ;;
    ddpg-off|ddpg-always)
      PORT=6434; [[ "$1" == ddpg-always ]] && PORT=6435
      nohup taskset -c 0 "$PGPROXY_BIN" -config "$DIR/$1.yaml" -telemetry none -log-level WARN >"$DIR/$1.log" 2>&1 &
      sleep 1.5; PID="$(pgrep -f "$1.yaml -telemetry" | tail -1)" PW=x ;;
    pgprox|pgprox-unix)
      local up="127.0.0.1:$PG_PORT" cfg=tcp extra=()
      if [[ "$1" == pgprox-unix ]]; then up="$SOCK:$PG_PORT" cfg=unix extra=(--upstream-socket-dir "$SOCK"); fi
      rm -f "$DIR/sidecar.sock"
      PGPROX_MOCK_PRIMARY="$up" PGPROX_MOCK_DATABASE=tenant_acme PGPROX_MOCK_USER=acme_app \
      PGPROX_MOCK_PASSWORD=acme-password PGPROX_MOCK_TLS=disabled PGPROX_MOCK_TENANT=acme \
        nohup taskset -c 3 "$REL/mock_sidecar" "$DIR/sidecar.sock" >"$DIR/sidecar.log" 2>&1 &
      for _ in $(seq 1 50); do [[ -S "$DIR/sidecar.sock" ]] && break; sleep 0.1; done
      nohup taskset -c 0 "$REL/pgprox" --config "$DIR/pgprox-$cfg.yaml" --sidecar "$DIR/sidecar.sock" \
        --listen 127.0.0.1:6441 --admin 127.0.0.1:9090 --gossip 127.0.0.1:6443 "${extra[@]}" \
        --insecure-plaintext-auth --node 1 --node-name pgprox-1 >"$DIR/pgprox.log" 2>&1 &
      sleep 1.5; PID="$(pgrep -f "pgprox --config $DIR" | head -1)" PORT=6441 PW="$TOKEN" ;;
  esac
  [[ -n "${PID:-}" && -d "/proc/$PID" ]]
}

arm_available() {
  case "$1" in
    pgbouncer*) [[ -x "${PGBOUNCER_BIN:-}" ]] ;;
    pgcat) [[ -x "${PGCAT_BIN:-}" ]] ;;
    ddpg-*) [[ -x "${PGPROXY_BIN:-}" ]] ;;
    *) return 0 ;;
  esac
}

ticks() { awk '{u+=$14; s+=$15} END {print u+0, s+0}' "/proc/$1/stat" 2>/dev/null; }
switches() { cat /proc/"$1"/task/*/status 2>/dev/null | awk '/^(non)?voluntary_ctxt_switches/ {s+=$2} END {print s+0}'; }
rss_kb() { awk '/^VmRSS:/ {print $2}' "/proc/$1/status" 2>/dev/null; }

flood() {
  local arm="$1" mode="$2" clients="$3" round="$4" tck u0 s0 c0 u1 s1 c1 out tx tps lat
  start_arm "$arm" || { fail "$arm did not start"; return; }
  tck="$(getconf CLK_TCK)"
  PGPASSWORD="$PW" taskset -c 3 "$PGB/pgbench" -h 127.0.0.1 -p "$PORT" -U "$USER" -S -M "$mode" \
    -c "$clients" -j 1 -T 3 -n tenant_acme >/dev/null 2>&1 || true
  read -r u0 s0 < <(ticks "$PID"); c0="$(switches "$PID")"
  out="$(PGPASSWORD="$PW" taskset -c 3 "$PGB/pgbench" -h 127.0.0.1 -p "$PORT" -U "$USER" -S -M "$mode" \
    -c "$clients" -j 1 -T "$SECS" -n tenant_acme 2>&1 || true)"
  read -r u1 s1 < <(ticks "$PID"); c1="$(switches "$PID")"
  tx="$(awk -F': ' '/number of transactions actually processed/ {split($2,a,"/"); print a[1]}' <<<"$out")"
  tps="$(awk -F'= ' '/^tps/ {split($2,a," "); printf "%.0f", a[1]}' <<<"$out")"
  lat="$(awk -F'= ' '/latency average/ {split($2,a," "); print a[1]}' <<<"$out")"
  if [[ -z "$tx" || "$tx" == 0 ]]; then
    fail "$arm $mode $clients: no transactions"; tail -2 <<<"$out" | sed 's/^/       /'; return
  fi
  # The direct arm's backends are processes that come and go, so its CPU is
  # not one process's to read. It is the TPS floor and nothing else.
  [[ "$arm" == direct ]] && { u1=$u0; s1=$s0; c1=$c0; }
  awk -v r="$round" -v l="$arm" -v m="$mode" -v c="$clients" -v tps="$tps" -v lat="$lat" -v tx="$tx" \
      -v du=$((u1 - u0)) -v ds=$((s1 - s0)) -v dc=$((c1 - c0)) -v t="$tck" \
    'BEGIN { us=1e6/t; printf "r=%s %-12s %-9s %4s tps=%-7s lat=%-6s cpu=%5.1f user=%5.1f sys=%5.1f cs=%4.2f\n",
             r, l, m, c, tps, lat, (du+ds)*us/tx, du*us/tx, ds*us/tx, dc/tx }' | tee -a "$OUT/flood.txt"
}

paced() {
  local arm="$1" n="$2" want="$2" round="$3" tck idle c0 c1 peak=0 upstream=0 client r u report tx err p50 p99 cpu
  start_arm "$arm" || { fail "$arm did not start"; return; }
  tck="$(getconf CLK_TCK)"
  if [[ "$arm" == direct ]]; then USER=pgload PW=""; (( n > 60 )) && n=60; fi
  idle="$(rss_kb "$PID")"; read -r c0 _ < <(awk '{print $14+$15}' "/proc/$PID/stat")
  report="$OUT/paced-$arm-$n-$round.json"
  taskset -c 3 "$REL/pgload" --target "127.0.0.1:$PORT" --workload docs/internal/product/perf/workload.yaml \
    --connections "$n" --duration "$PACED_SECS" --seed 1 --user "$USER" --database tenant_acme \
    --password "$PW" --out "$report" >"$report.log" 2>&1 &
  client=$!
  while kill -0 "$client" 2>/dev/null; do
    r="$(rss_kb "$PID")"; [[ "$r" =~ ^[0-9]+$ ]] && (( r > peak )) && peak=$r
    u="$(psql -h "$SOCK" -U postgres -d tenant_acme -Atq -c \
      "SELECT count(*) FROM pg_stat_activity WHERE usename = '$USER' AND backend_type = 'client backend'")"
    [[ "$u" =~ ^[0-9]+$ ]] && (( u > upstream )) && upstream=$u
    sleep 2
  done
  wait "$client" || { fail "$arm paced $n round $round did not finish"; tail -3 "$report.log"; return; }
  read -r c1 _ < <(awk '{print $14+$15}' "/proc/$PID/stat")
  tx="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["transactions"])' "$report")"
  err="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["errors"])' "$report")"
  p50="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["latency"]["p50_us"])' "$report")"
  p99="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["latency"]["p99_us"])' "$report")"
  cpu="$(awk -v d=$((c1 - c0)) -v tx="$tx" -v t="$tck" 'BEGIN { if (tx > 0) printf "%.1f", d*1e6/t/tx; else print "-" }')"
  [[ "$arm" == direct ]] && { peak=-; idle=-; cpu=-; }
  echo "$arm round=$round conns=$n tx=$tx err=$err p50=$p50 p99=$p99 peak_rss_kb=$peak idle_rss_kb=$idle upstream=$upstream cpu_us_tx=$cpu" \
    | tee -a "$OUT/paced-$want.txt"
}

idle() {
  local arm="$1" n="$2" base peak=0 r client open report
  start_arm "$arm" || { fail "$arm did not start"; return; }
  base="$(rss_kb "$PID")"
  report="$OUT/idle-$arm-$n.json"
  taskset -c 3 "$REL/pgload" --target "127.0.0.1:$PORT" --workload docs/internal/product/perf/workload-idle.yaml \
    --connections "$n" --duration 60 --seed 1 --user "$USER" --database tenant_acme \
    --password "$PW" --out "$report" >"$report.log" 2>&1 &
  client=$!
  for _ in $(seq 1 28); do sleep 2; r="$(rss_kb "$PID")"; (( r > peak )) && peak=$r; done
  # The client's open descriptors, a few of them its own, the rest one per
  # connection it holds, so a connection that failed to open shows here.
  open="$(find "/proc/$client/fd" -mindepth 1 -maxdepth 1 | wc -l)"
  # Idle connections think for 30 s to 5 min, so pgload would wait out the
  # longest of them. The RSS is read; stop it.
  kill "$client" 2>/dev/null; wait "$client" 2>/dev/null || true
  awk -v a="$arm" -v n="$n" -v b="$base" -v p="$peak" -v o="$open" \
    'BEGIN { printf "%-12s conns=%d client_fds=%d base_kb=%d peak_kb=%d bytes_per_conn=%d\n", a, n, o, b, p, (p-b)*1024/n }' \
    | tee -a "$OUT/idle.txt"
}

echo "=== COMPARE-NATIVE: $ROUNDS rounds, ${SECS}s flood, ${PACED_SECS}s paced ==="
cargo build --release -p pgprox -p pgload >/dev/null 2>&1 || { fail "pgprox did not build"; finish; }
cargo build --release -p pgprox-auth --features integration --bin mock_sidecar >/dev/null 2>&1 \
  || { fail "mock_sidecar did not build"; finish; }

run_arms=""
for arm in $ARMS; do
  if arm_available "$arm"; then run_arms+=" $arm"; else skip "$arm: its binary is not set"; fi
done

trap 'stop_all; pg_down' EXIT
pg_up
write_configs
[[ -x "${PGBOUNCER_BIN:-}" ]] && ok "$("$PGBOUNCER_BIN" --version | head -1)"

for (( round = 1; round <= ROUNDS; round++ )); do
  for mode in simple extended prepared; do for clients in 10 100; do for arm in $run_arms; do
    flood "$arm" "$mode" "$clients" "$round"
  done; done; done
done
for (( round = 1; round <= ROUNDS; round++ )); do
  for arm in $run_arms; do paced "$arm" 200 "$round"; done
done
for arm in $run_arms; do paced "$arm" 2000 1; done
for arm in $run_arms; do [[ "$arm" == direct ]] || idle "$arm" 5000; done

echo "raw lines are in $OUT"
finish
