"""Build the run-specific copy of the repository's native comparison harness."""

import pathlib


path = pathlib.Path("scripts/compare-native.sh")
script = path.read_text()


def replace(before, after):
    global script
    assert script.count(before) == 1, before
    script = script.replace(before, after, 1)


replace('KNOWN_ARMS=" direct pgprox pgprox-unix pgbouncer pgbouncer-unix pgcat ddpg-off ddpg-always "',
        'KNOWN_ARMS=" direct pgprox pgprox-unix pgbouncer pgbouncer-unix pgcat ddpg-off ddpg-always odyssey "')
replace('6441 16443 19090"', '6441 16443 19090 6437"')
replace('then sudo -u postgres', 'then runuser -u postgres --')
replace('guaranteed_fraction: 0.5', 'guaranteed_fraction: 1.0')
replace('max_prepared_statements = 500\nserver_reset_query =',
        'max_prepared_statements = 500\nlog_connections = 0\nlog_disconnections = 0\nserver_reset_query =')
replace('  local mode port\n', '''  cat > "$DIR/odyssey.conf" <<EOF
daemonize no
log_to_stdout yes
log_format "%p %t %l (%c) %m\\n"
log_debug no
log_session no
log_query no
log_config no
log_stats no
workers 1
resolvers 1
client_max 19000
listen {
    host "127.0.0.1"
    port 6437
    tls "disable"
}
storage "primary" {
    type "remote"
    host "127.0.0.1"
    port $PG_PORT
    tls "disable"
}
database "tenant_acme" {
    user "acme_app" {
        authentication "scram-sha-256"
        password "acme-password"
        storage "primary"
        storage_password "acme-password"
        pool "transaction"
        pool_size 60
        pool_timeout 0
        pool_discard no
        pool_reserve_prepared_statement yes
    }
}
EOF
  local mode port
''')
replace('    pgcat)\n      PORT=6433', '''    odyssey)
      PORT=6437
      taskset -c 0 "$ODYSSEY_BIN" "$DIR/odyssey.conf" >"$DIR/odyssey.log" 2>&1 &
      PID=$! ;;
    pgcat)
      PORT=6433''')
replace('  case "$1" in\n    pgbouncer|pgbouncer-unix) [[ -x', '''  case "$1" in
    odyssey) [[ -x "${ODYSSEY_BIN:-}" ]] ;;
    pgbouncer|pgbouncer-unix) [[ -x''')
replace('  start_arm "$arm" || return 1\n  tck="$(getconf CLK_TCK)"\n  PGPASSWORD=', '''  start_arm "$arm" || return 1
  [[ "$arm" == direct ]] && { DB_USER=pgload; PW=""; }
  tck="$(getconf CLK_TCK)"
  PGPASSWORD=''')
replace('  PGPASSWORD="$PW" "$PGB/pgbench" -h 127.0.0.1 -p "$PORT" -U "$DB_USER" -S -M "$mode"',
        '  PGPASSWORD="$PW" timeout 20 "$PGB/pgbench" -h 127.0.0.1 -p "$PORT" -U "$DB_USER" -S -M "$mode"')
replace('  out="$(PGPASSWORD="$PW" "$PGB/pgbench"',
        '  out="$(PGPASSWORD="$PW" timeout "$((SECS + 25))" "$PGB/pgbench"')
replace('  taskset -c 3 "$REL/pgload" --target "127.0.0.1:$PORT" --workload docs/internal/product/perf/workload.yaml',
        '  taskset -c 3 timeout "$((PACED_SECS + 90))" "$REL/pgload" --target "127.0.0.1:$PORT" --workload docs/internal/product/perf/workload.yaml')
replace('  base="$(rss_kb "$PID")"; read -r u s < <(ticks "$PID"); c0=$((u + s))', '''  if [[ "${COMPARE_WARM_LOGIN:-0}" == 1 && "$arm" != direct ]]; then
    PGPASSWORD="$PW" python3 /output/bulk.py "$arm" "$PORT" "$PID" "$DB_USER" login 0 > "$OUT/warm-$arm-$want.json" || {
      fail "$arm could not perform its warmup login"
      return 1
    }
  fi
  base="$(rss_kb "$PID")"; read -r u s < <(ticks "$PID"); c0=$((u + s))''')
replace('    -c "$clients" -j 1 -T "$SECS" -n tenant_acme 2>&1 || true)"', '''    -c "$clients" -j 1 -T "$SECS" -n tenant_acme 2>&1)" || {
    printf '%s\\n' "$out" > "$OUT/flood-${arm}-${mode}-${clients}-${round}.log"
    fail "$arm $mode $clients round $round did not complete"
    tail -4 <<< "$out"
    return 1
  }
  printf '%s\\n' "$out" > "$OUT/flood-${arm}-${mode}-${clients}-${round}.log"''')
replace('  for _ in $(seq 1 28); do sleep 2;', '  for _ in $(seq 1 18); do sleep 2;')
replace('run_suite "pgprox and pgload build" cargo build --release -p pgprox -p pgload || true\n'
        'run_suite "mock_sidecar builds" cargo build --release -p pgprox-auth --features integration --bin mock_sidecar || true\n'
        '(( _fail_count == 0 )) || finish',
        'for bin in pgprox pgload mock_sidecar; do [[ -x "$REL/$bin" ]] || { fail "missing release binary $bin"; finish; }; done')
replace('for (( round = 1; round <= ROUNDS; round++ )); do\n  for mode in simple extended prepared; do for clients in 10 100; do for arm in $run_arms; do', '''if [[ "${COMPARE_PREFLIGHT_ONLY:-0}" == 1 ]]; then
  for arm in $run_arms; do
    start_arm "$arm" || finish
    echo "$arm"
    [[ "$arm" == direct ]] && { DB_USER=pgload; PW=""; }
    PGPASSWORD="$PW" "$PGB/psql" -h 127.0.0.1 -p "$PORT" -U "$DB_USER" -d tenant_acme -Atq -c 'SELECT 1'
    PGPASSWORD="$PW" "$PGB/pgbench" -h 127.0.0.1 -p "$PORT" -U "$DB_USER" -S -M prepared -c 2 -t 5 -n tenant_acme | grep 'transactions actually processed'
  done
  finish
fi

if [[ "${COMPARE_WARM_LOGIN:-0}" == 1 ]]; then
  for n in 200 2000; do
    for arm in $run_arms; do paced "$arm" "$n" 1 || fail "warm paced: $arm $n"; done
  done
  finish
fi

for (( round = 1; round <= ROUNDS; round++ )); do
  for mode in simple extended prepared; do for clients in 100; do for arm in $(rotated "$round" "$run_arms"); do''')
replace('echo "raw lines are in $OUT"', '''for arm in $run_arms; do
  for phase in bind row; do
    start_arm "$arm" || { fail "bulk: $arm $phase could not start"; continue; }
    [[ "$arm" == direct ]] && { DB_USER=pgload; PW=""; }
    PGPASSWORD="$PW" timeout 45 python3 /output/bulk.py "$arm" "$PORT" "$PID" "$DB_USER" "$phase" 24 \\
      | tee -a "$OUT/bulk.jsonl" || fail "bulk: $arm $phase did not finish"
  done
done

echo "raw lines are in $OUT"''')
pathlib.Path("scripts/compare-this-run.sh").write_text(script)
