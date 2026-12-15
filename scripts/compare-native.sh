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
#   * Postgres 14 or later (initdb, pg_ctl, pgbench, psql in
#     /usr/lib/postgresql/*/bin or on PATH). The run starts its own cluster in
#     target/compare-native on COMPARE_PG_PORT (default 54329) and stops it
#     afterwards. As root the cluster runs as the `postgres` user, which must
#     be able to reach target/, so every parent directory of the checkout has
#     to be traversable by it.
#   * PGBOUNCER_BIN, PGCAT_BIN and PGPROXY_BIN pointing at the three other
#     poolers. An arm whose binary is missing is skipped and named, never
#     reported as a zero.
#   * `taskset`, four CPUs or more, and a file descriptor limit of 20,000.
#     Each pooler gets CPU 0, Postgres CPUs 1 and 2, the client and this
#     script CPU 3. One core per pooler is the fair comparison, since PgBouncer
#     is one thread, and it keeps the client, the database and the harness off
#     the core being measured.
#
# # What it measures
#
#   flood   pgbench -S, simple, extended and prepared, at 10 and 100 clients:
#           TPS, and the pooler's own user and kernel CPU per transaction from
#           /proc/<pid>/stat, all of its threads.
#   paced   the reference workload (docs/internal/product/perf/workload.yaml)
#           through pgload at 200 connections every round and 2,000 once:
#           transactions, p50, p99, errors, peak RSS, peak upstream
#           connections, CPU per transaction, and the anonymous part of the
#           RSS beside the total. pgprox's credential lookups run
#           in the mock sidecar, a separate process, and are not in its CPU.
#   idle    5,000 connections on the idle-tail workload, once: the pooler's
#           RSS before and while holding them, total and anonymous, and
#           bytes per connection.
#
# Rounds are interleaved, every arm once per round, so no arm is measured only
# at one point in the machine's afternoon. Each arm is started fresh for each
# measurement and stopped after it; nothing else runs beside it.
#
# The paced phase writes. A quarter of the reference workload updates one row
# and another twentieth appends to pgbench_history, so the database a paced
# measurement meets is slower than the one the measurement before it met. Left
# alone, that drift swung one arm's p50 from 0.4 ms to 4 ms on the box M108
# ran on, more than any difference between the poolers, and with the arms in
# a fixed order it fell on the same arms every round. So every paced
# measurement starts from the same database (`reset_db`), and each round
# starts one arm further along the list, so no arm always goes first or last.
# pgprox's mock sidecar is also told there is no replica, because there is
# none: by default it names one, and every pgprox arm paid for probing it.
# `M108.2`.
#
# The output is raw lines in target/compare-native/out/, one per measurement,
# and a run wipes the previous run's. The run document that quotes them
# reports medians and ranges.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

cd "$REPO_ROOT"

ROUNDS="${COMPARE_ROUNDS:-3}"
SECS="${COMPARE_SECS:-15}"
PACED_SECS="${COMPARE_PACED_SECS:-30}"
ARMS="${COMPARE_ARMS:-direct pgprox pgprox-unix pgbouncer pgbouncer-unix pgcat ddpg-off ddpg-always}"
KNOWN_ARMS=" direct pgprox pgprox-unix pgbouncer pgbouncer-unix pgcat ddpg-off ddpg-always "
DIR="$REPO_ROOT/target/compare-native"
OUT="$DIR/out"
PG_PORT="${COMPARE_PG_PORT:-54329}"
SOCK="$DIR/sock"
REL="$REPO_ROOT/target/release"
# Every port an arm listens on, checked free before the run starts.
PORTS="$PG_PORT 6432 6433 6434 6435 6436 6441 16443 19090"

TOKEN="$(printf '%s' '{"alg":"RS256","typ":"JWT"}' | base64 -w0 | tr '+/' '-_' | tr -d '=')"
TOKEN="${TOKEN}.$(printf '%s' '{"sub":"acme"}' | base64 -w0 | tr '+/' '-_' | tr -d '=').not-a-signature"

pg_bin() {
  local d
  for d in /usr/lib/postgresql/*/bin; do [[ -x "$d/initdb" ]] && { echo "$d"; return 0; }; done
  command -v initdb >/dev/null 2>&1 && dirname "$(command -v initdb)"
  return 0
}

# Postgres runs as whoever owns the data directory. Root cannot run it, so as
# root the cluster belongs to the `postgres` user the package created.
as_pg() { if [[ $EUID -eq 0 ]]; then sudo -u postgres "$@"; else "$@"; fi; }

port_busy() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }

preflight() {
  local port
  PGB="$(pg_bin)"
  [[ -n "$PGB" && -x "$PGB/initdb" ]] || { fail "no Postgres binaries (initdb) on this machine"; return 1; }
  command -v taskset >/dev/null 2>&1 || { fail "taskset is needed to pin each process"; return 1; }
  (( $(nproc --all) >= 4 )) || { fail "four CPUs are needed, this machine has $(nproc --all)"; return 1; }
  if (( $(ulimit -n) < 20000 )); then
    ulimit -n 20000 2>/dev/null || { fail "the file descriptor limit is $(ulimit -n) and cannot be raised to 20000"; return 1; }
  fi
  for port in $PORTS; do
    if port_busy "$port"; then fail "port $port is already in use"; return 1; fi
  done
  ok "postgres binaries in $PGB, $(nproc --all) CPUs, fd limit $(ulimit -n)"
}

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
  if ! as_pg taskset -c 1,2 "$PGB/pg_ctl" -D "$DIR/pgdata" -l "$DIR/pg.log" -w start >/dev/null; then
    fail "postgres did not start"; tail -5 "$DIR/pg.log" | sed 's/^/       /'; return 1
  fi
  "$PGB/psql" -h "$SOCK" -p "$PG_PORT" -U postgres -q \
    -c "CREATE ROLE acme_app LOGIN PASSWORD 'acme-password'" \
    -c "CREATE ROLE pgload LOGIN SUPERUSER" \
    -c "CREATE DATABASE tenant_acme OWNER acme_app"
  PGPASSWORD=acme-password "$PGB/pgbench" -h 127.0.0.1 -p "$PG_PORT" -U acme_app -i -s 1 -q tenant_acme >/dev/null 2>&1
  ok "postgres $("$PGB/postgres" --version | awk '{print $3}') on CPUs 1-2, port $PG_PORT"
}

# Puts the database back to where a paced measurement expects it: no rows a
# previous measurement appended, no dead tuples it left, nothing dirty for a
# checkpoint to write in the middle of the next one. Runs with every pooler
# stopped, since VACUUM FULL takes an exclusive lock.
reset_db() {
  "$PGB/psql" -h "$SOCK" -p "$PG_PORT" -U postgres -d tenant_acme -q \
    -c "TRUNCATE pgbench_history" -c "VACUUM FULL pgbench_accounts" \
    -c "VACUUM ANALYZE" -c "CHECKPOINT"
}

# The arms of a round, rotated one place further each round.
rotated() {
  local round="$1" arms=() n i out=""
  read -r -a arms <<<"$2"
  n=${#arms[@]}
  for (( i = 0; i < n; i++ )); do out+=" ${arms[$(( (i + round - 1) % n ))]}"; done
  echo "$out"
}

pg_down() { [[ -d "$DIR/pgdata" ]] && as_pg "$PGB/pg_ctl" -D "$DIR/pgdata" -m fast stop >/dev/null 2>&1; return 0; }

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
    # PG Proxy's trust mode, which its binary allows only on loopback: its
    # clients do not authenticate at all, where PgBouncer's use SCRAM and
    # PgCat's md5. The run document says so beside the figures.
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

# The processes this run started, so stopping touches nothing else on the box.
STARTED=""

stop_all() {
  local pid waited
  for pid in $STARTED; do kill "$pid" 2>/dev/null || true; done
  # Wait until each has really gone, so the next arm can bind its ports. pgprox
  # drains on SIGTERM; anything still there after ten seconds is killed.
  for pid in $STARTED; do
    waited=0
    while kill -0 "$pid" 2>/dev/null; do
      (( waited++ >= 100 )) && { kill -9 "$pid" 2>/dev/null || true; break; }
      sleep 0.1
    done
  done
  STARTED=""
  return 0
}

# Waits until something accepts connections on a port.
await_port() {
  local waited=0
  until port_busy "$1"; do
    (( waited++ >= 100 )) && return 1
    sleep 0.1
  done
}

# Starts one arm alone and sets PID, PORT, DB_USER, PW.
start_arm() {
  stop_all
  PID="" PORT="" DB_USER=acme_app PW=acme-password
  case "$1" in
    direct) PID="$(head -1 "$DIR/pgdata/postmaster.pid")" PORT=$PG_PORT ;;
    pgbouncer|pgbouncer-unix)
      PORT=6432; [[ "$1" == pgbouncer-unix ]] && PORT=6436
      as_pg taskset -c 0 "$PGBOUNCER_BIN" -d "$DIR/$1.ini" >/dev/null 2>&1 || true
      await_port "$PORT" || true
      PID="$(cat "$DIR/$1.pid" 2>/dev/null || true)" ;;
    pgcat)
      PORT=6433
      RUST_LOG=warn taskset -c 0 "$PGCAT_BIN" "$DIR/pgcat.toml" >"$DIR/pgcat.log" 2>&1 &
      PID=$! ;;
    ddpg-off|ddpg-always)
      PORT=6434; [[ "$1" == ddpg-always ]] && PORT=6435
      taskset -c 0 "$PGPROXY_BIN" -config "$DIR/$1.yaml" -telemetry none -log-level WARN >"$DIR/$1.log" 2>&1 &
      PID=$! PW=x ;;
    pgprox|pgprox-unix)
      local up="127.0.0.1:$PG_PORT" cfg=tcp extra=()
      if [[ "$1" == pgprox-unix ]]; then up="$SOCK:$PG_PORT" cfg=unix extra=(--upstream-socket-dir "$SOCK"); fi
      rm -f "$DIR/sidecar.sock"
      PGPROX_MOCK_PRIMARY="$up" PGPROX_MOCK_DATABASE=tenant_acme PGPROX_MOCK_USER=acme_app \
      PGPROX_MOCK_PASSWORD=acme-password PGPROX_MOCK_TLS=disabled PGPROX_MOCK_TENANT=acme \
      PGPROX_MOCK_REPLICAS= \
        taskset -c 3 "$REL/mock_sidecar" "$DIR/sidecar.sock" >"$DIR/sidecar.log" 2>&1 &
      STARTED+=" $!"
      for _ in $(seq 1 50); do [[ -S "$DIR/sidecar.sock" ]] && break; sleep 0.1; done
      taskset -c 0 "$REL/pgprox" --config "$DIR/pgprox-$cfg.yaml" --sidecar "$DIR/sidecar.sock" \
        --listen 127.0.0.1:6441 --admin 127.0.0.1:19090 --gossip 127.0.0.1:16443 "${extra[@]}" \
        --insecure-plaintext-auth --node 1 --node-name pgprox-1 >"$DIR/pgprox.log" 2>&1 &
      PID=$! PORT=6441 PW="$TOKEN" ;;
    *) fail "unknown arm $1"; return 1 ;;
  esac
  [[ "$1" == direct ]] || STARTED+=" $PID"
  if [[ -z "$PID" ]] || ! await_port "$PORT" || ! kill -0 "$PID" 2>/dev/null; then
    fail "$1 did not start"
    local log="$1"; [[ "$1" == pgprox-unix ]] && log=pgprox
    tail -5 "$DIR/$log.log" 2>/dev/null | sed 's/^/       /'
    return 1
  fi
}

arm_available() {
  case "$1" in
    pgbouncer|pgbouncer-unix) [[ -x "${PGBOUNCER_BIN:-}" ]] ;;
    pgcat) [[ -x "${PGCAT_BIN:-}" ]] ;;
    ddpg-off|ddpg-always) [[ -x "${PGPROXY_BIN:-}" ]] ;;
    direct|pgprox|pgprox-unix) return 0 ;;
    *) return 1 ;;
  esac
}

# Readers of /proc that print nothing rather than fail when the process has
# gone. A pooler that died mid-measurement is caught by `alive` afterwards.
ticks() { awk '{print $14, $15}' "/proc/$1/stat" 2>/dev/null || echo "0 0"; }
switches() { cat /proc/"$1"/task/*/status 2>/dev/null | awk '/^(non)?voluntary_ctxt_switches/ {s+=$2} END {print s+0}' || echo 0; }
rss_kb() { awk '/^VmRSS:/ {print $2}' "/proc/$1/status" 2>/dev/null || echo 0; }
# The anonymous part of the RSS alone: heap, stacks and buffers, the memory a
# pooler allocated. The total also counts the pages of its own binary that are
# mapped, and those move by megabytes between two copies of the same file,
# with how large the folios the page cache holds it in are. Two builds of
# pgprox 1.9 MB apart on total RSS were 0.15 MB apart here. `M108.6`.
anon_kb() { awk '/^RssAnon:/ {print $2}' "/proc/$1/status" 2>/dev/null || echo 0; }
alive() { kill -0 "$1" 2>/dev/null || { fail "$2 exited during the measurement"; return 1; }; }

flood() {
  local arm="$1" mode="$2" clients="$3" round="$4" tck u0 s0 c0 u1 s1 c1 out tx tps lat
  start_arm "$arm" || return 1
  tck="$(getconf CLK_TCK)"
  PGPASSWORD="$PW" "$PGB/pgbench" -h 127.0.0.1 -p "$PORT" -U "$DB_USER" -S -M "$mode" \
    -c "$clients" -j 1 -T 3 -n tenant_acme >/dev/null 2>&1 || true
  read -r u0 s0 < <(ticks "$PID"); c0="$(switches "$PID")"
  out="$(PGPASSWORD="$PW" "$PGB/pgbench" -h 127.0.0.1 -p "$PORT" -U "$DB_USER" -S -M "$mode" \
    -c "$clients" -j 1 -T "$SECS" -n tenant_acme 2>&1 || true)"
  alive "$PID" "$arm" || return 1
  read -r u1 s1 < <(ticks "$PID"); c1="$(switches "$PID")"
  tx="$(awk -F': ' '/number of transactions actually processed/ {split($2,a,"/"); print a[1]}' <<<"$out")"
  tps="$(awk -F'= ' '/^tps/ {split($2,a," "); printf "%.0f", a[1]}' <<<"$out")"
  lat="$(awk -F'= ' '/latency average/ {split($2,a," "); print a[1]}' <<<"$out")"
  if [[ -z "$tx" || "$tx" == 0 ]]; then
    fail "$arm $mode $clients: no transactions"; tail -2 <<<"$out" | sed 's/^/       /'; return 1
  fi
  # The direct arm's backends are processes that come and go, so its CPU is
  # not one process's to read. It is the TPS floor and nothing else.
  [[ "$arm" == direct ]] && { u1=$u0; s1=$s0; c1=$c0; }
  awk -v r="$round" -v l="$arm" -v m="$mode" -v c="$clients" -v tps="$tps" -v lat="$lat" -v tx="$tx" \
      -v du=$((u1 - u0)) -v ds=$((s1 - s0)) -v dc=$((c1 - c0)) -v t="$tck" \
    'BEGIN { us=1e6/t; printf "r=%s %-12s %-9s %4s tps=%-7s lat=%-6s cpu=%5.1f user=%5.1f sys=%5.1f cs=%4.2f\n",
             r, l, m, c, tps, lat, (du+ds)*us/tx, du*us/tx, ds*us/tx, dc/tx }' | tee -a "$OUT/flood.txt"
}

report_field() { python3 -I -c 'import json,sys; d=json.load(open(sys.argv[1])); print(eval(sys.argv[2], {}, {"d": d}))' "$1" "$2"; }

paced() {
  local arm="$1" n="$2" want="$2" round="$3" tck base c0 c1 peak=0 upstream=0 client r u s report tx err p50 p99 cpu
  stop_all
  reset_db || { fail "the database could not be reset before $arm paced $n"; return 1; }
  start_arm "$arm" || return 1
  tck="$(getconf CLK_TCK)"
  if [[ "$arm" == direct ]]; then DB_USER=pgload PW=""; (( n > 60 )) && n=60; fi
  base="$(rss_kb "$PID")"; base_anon="$(anon_kb "$PID")"; peak_anon=0
  read -r u s < <(ticks "$PID"); c0=$((u + s))
  report="$OUT/paced-$arm-$want-$round.json"
  taskset -c 3 "$REL/pgload" --target "127.0.0.1:$PORT" --workload docs/internal/product/perf/workload.yaml \
    --connections "$n" --duration "$PACED_SECS" --seed 1 --user "$DB_USER" --database tenant_acme \
    --password "$PW" --out "$report" >"$report.log" 2>&1 &
  client=$!
  while kill -0 "$client" 2>/dev/null; do
    r="$(rss_kb "$PID")"; [[ "$r" =~ ^[0-9]+$ ]] && (( r > peak )) && peak=$r
    r="$(anon_kb "$PID")"; [[ "$r" =~ ^[0-9]+$ ]] && (( r > peak_anon )) && peak_anon=$r
    u="$("$PGB/psql" -h "$SOCK" -p "$PG_PORT" -U postgres -d tenant_acme -Atq -c \
      "SELECT count(*) FROM pg_stat_activity WHERE usename = '$DB_USER' AND backend_type = 'client backend'" || true)"
    [[ "$u" =~ ^[0-9]+$ ]] && (( u > upstream )) && upstream=$u
    sleep 2
  done
  wait "$client" || { fail "$arm paced $n round $round did not finish"; tail -3 "$report.log"; return 1; }
  alive "$PID" "$arm" || return 1
  read -r u s < <(ticks "$PID"); c1=$((u + s))
  tx="$(report_field "$report" 'd["transactions"]')"
  err="$(report_field "$report" 'd["errors"]')"
  p50="$(report_field "$report" 'd["latency"]["p50_us"]')"
  p99="$(report_field "$report" 'd["latency"]["p99_us"]')"
  cpu="$(awk -v d=$((c1 - c0)) -v tx="$tx" -v t="$tck" 'BEGIN { if (tx > 0) printf "%.1f", d*1e6/t/tx; else print "-" }')"
  [[ "$arm" == direct ]] && { peak=-; base=-; cpu=-; peak_anon=-; base_anon=-; }
  echo "$arm round=$round conns=$n tx=$tx err=$err p50=$p50 p99=$p99 peak_rss_kb=$peak idle_rss_kb=$base upstream=$upstream cpu_us_tx=$cpu peak_anon_kb=$peak_anon idle_anon_kb=$base_anon" \
    | tee -a "$OUT/paced-$want.txt"
}

idle() {
  local arm="$1" n="$2" base peak=0 r client open report
  start_arm "$arm" || return 1
  base="$(rss_kb "$PID")" base_anon="$(anon_kb "$PID")" peak_anon=0
  report="$OUT/idle-$arm-$n.json"
  taskset -c 3 "$REL/pgload" --target "127.0.0.1:$PORT" --workload docs/internal/product/perf/workload-idle.yaml \
    --connections "$n" --duration 60 --seed 1 --user "$DB_USER" --database tenant_acme \
    --password "$PW" --out "$report" >"$report.log" 2>&1 &
  client=$!
  for _ in $(seq 1 28); do
    sleep 2
    r="$(rss_kb "$PID")"; [[ "$r" =~ ^[0-9]+$ ]] && (( r > peak )) && peak=$r
    r="$(anon_kb "$PID")"; [[ "$r" =~ ^[0-9]+$ ]] && (( r > peak_anon )) && peak_anon=$r
  done
  # The client's open descriptors: a few of its own, the rest one per
  # connection it holds, so a connection that failed to open shows here.
  open="$( (ls "/proc/$client/fd" 2>/dev/null || true) | wc -l)"
  # Idle connections think for 30 s to 5 min, so pgload would wait out the
  # longest of them. The RSS is read; stop it.
  kill "$client" 2>/dev/null || true; wait "$client" 2>/dev/null || true
  alive "$PID" "$arm" || return 1
  if (( open < n )); then
    fail "$arm held $open descriptors for $n connections, so the figure would be divided by connections that never opened"
    return 1
  fi
  awk -v a="$arm" -v n="$n" -v b="$base" -v p="$peak" -v o="$open" -v ba="$base_anon" -v pa="$peak_anon" \
    'BEGIN { printf "%-12s conns=%d client_fds=%d base_kb=%d peak_kb=%d bytes_per_conn=%d base_anon_kb=%d peak_anon_kb=%d\n", a, n, o, b, p, (p-b)*1024/n, ba, pa }' \
    | tee -a "$OUT/idle.txt"
}

echo "=== COMPARE-NATIVE: $ROUNDS rounds, ${SECS}s flood, ${PACED_SECS}s paced ==="

# This script and everything it starts unpinned runs on the client's core,
# never on the pooler's.
taskset -cp 3 $$ >/dev/null

preflight || finish

run_arms=""
for arm in $ARMS; do
  if [[ "$KNOWN_ARMS" != *" $arm "* ]]; then fail "unknown arm $arm"; finish; fi
  if arm_available "$arm"; then run_arms+=" $arm"; else skip "$arm: its binary is not set"; fi
done

run_suite "pgprox and pgload build" cargo build --release -p pgprox -p pgload || true
run_suite "mock_sidecar builds" cargo build --release -p pgprox-auth --features integration --bin mock_sidecar || true
(( _fail_count == 0 )) || finish

trap 'stop_all || true; pg_down' EXIT
pg_up || finish
write_configs
[[ -x "${PGBOUNCER_BIN:-}" ]] && ok "$("$PGBOUNCER_BIN" --version | head -1)"
[[ -x "${PGCAT_BIN:-}" ]] && ok "pgcat $("$PGCAT_BIN" --version 2>/dev/null | head -1 || echo '(version not reported)')"
[[ -x "${PGPROXY_BIN:-}" ]] && ok "pg-proxy at $PGPROXY_BIN"

for (( round = 1; round <= ROUNDS; round++ )); do
  for mode in simple extended prepared; do for clients in 10 100; do for arm in $run_arms; do
    flood "$arm" "$mode" "$clients" "$round" || fail "flood: $arm $mode $clients, round $round"
  done; done; done
done
for (( round = 1; round <= ROUNDS; round++ )); do
  for arm in $(rotated "$round" "$run_arms"); do paced "$arm" 200 "$round" || fail "paced: $arm 200, round $round"; done
done
for arm in $run_arms; do paced "$arm" 2000 1 || fail "paced: $arm 2000"; done
for arm in $run_arms; do
  [[ "$arm" == direct ]] || idle "$arm" 5000 || fail "idle: $arm 5000"
done

echo "raw lines are in $OUT"
finish
