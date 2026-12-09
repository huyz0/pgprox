#!/usr/bin/env bash
# M1 completion condition: the wire codec works against real Postgres, and real
# drivers work against it.
#
# The proxy binary does not exist until M6, so this cannot test "the proxy". It
# tests the codec from both sides:
#
#   client side  our codec drives real Postgres in a container
#   server side  real drivers connect to a harness built on our codec
#
# Usage: conformance.sh [major-version ...]     (default: 14 15 16 17 18)
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

cd "$REPO_ROOT"

VERSIONS=("$@")
if (( ${#VERSIONS[@]} == 0 )); then
  VERSIONS=(14 15 16 17 18)
fi

echo "M1: protocol conformance against Postgres ${VERSIONS[*]}"
echo

# --- prerequisites -----------------------------------------------------------
if ! has_rust; then
  fail "no workspace Cargo.toml"
  finish
fi

if ! docker info >/dev/null 2>&1; then
  fail "docker daemon unreachable; testcontainers cannot start Postgres"
  finish
fi
ok "docker daemon reachable"

for crate in pgprox-proto pgprox-tls; do
  if [[ -f "crates/$crate/Cargo.toml" ]]; then
    ok "$crate exists"
  else
    fail "$crate missing"
  fi
done

if (( _fail_count > 0 )); then
  finish
fi

# --- unit and property tests -------------------------------------------------
for crate in pgprox-proto pgprox-tls; do
  if cargo nextest run -p "$crate" >/dev/null 2>&1; then
    ok "$crate unit tests"
  else
    fail "$crate unit tests (run: cargo nextest run -p $crate)"
  fi
done

# --- Postgres lifecycle ------------------------------------------------------
# The harness owns the container, not the tests. nextest runs each test in its
# own process, so tests starting their own would mean one container per test and
# a name collision between them.
PG_CONTAINER=""
PG_PORT=""

# Sets `PG_CONTAINER` and `PG_PORT` rather than printing the port.
#
# It printed the port until `M17.6`, and the caller read it with
# `PG_PORT="$(start_postgres "$version")"`. A command substitution is a
# subshell, so the `PG_CONTAINER=` below was assigned in a child and lost, the
# parent's copy stayed empty, and both `stop_postgres` and the trap then had
# nothing to remove. 548 Postgres containers were running when that was noticed.
#
# `M12.6` is the same family: a `fail` called inside a pipeline subshell,
# reported and thrown away. The lesson generalises past `fail`, which is why
# nothing here returns a value through a subshell any more.
start_postgres() {
  local major="$1"
  PG_CONTAINER="pgprox-conformance-$major-$$"
  docker rm -f "$PG_CONTAINER" >/dev/null 2>&1 || true
  # The host port is chosen here rather than by `-P`.
  #
  # `-P` asks the daemon to pick, and a daemon that cannot pick says so by
  # publishing nothing: the container comes up healthy, `PublishAllPorts` is
  # true, and `NetworkSettings.Ports` is `{"5432/tcp":[]}`. `docker port` then
  # prints "no public port '5432/tcp' published", which reads like the
  # container failed to start and is not that at all.
  #
  # Observed on Docker Desktop 29.6.2 under WSL2, where every dynamic publish
  # allocates nothing and every fixed publish works, on any image and any port.
  # Asking for a specific port is the difference between a suite that runs
  # there and one that does not, and it costs a free-port probe.
  local port
  port="$(python3 -c "
import socket
s = socket.socket()
s.bind(('127.0.0.1', 0))
print(s.getsockname()[1])
s.close()
")" || return 1

  docker run -d --rm --name "$PG_CONTAINER" \
    -e POSTGRES_HOST_AUTH_METHOD=trust \
    -e POSTGRES_DB=conformance \
    -p "$port:5432" "postgres:$major-alpine" >/dev/null || return 1
  PG_PORT="$(docker port "$PG_CONTAINER" 5432/tcp | head -1 | sed 's/.*://')"

  # The bind can still lose a race against anything else that took the port in
  # the gap, and it can still publish nothing on a daemon that refuses. Both
  # end here, and saying which is the point: without this the caller reports
  # "could not start Postgres" for a container that is running fine.
  if [[ -z "$PG_PORT" ]]; then
    printf '       container %s is up but published no host port for %s\n' \
      "$PG_CONTAINER" "$port" >&2
    return 1
  fi
}

# Removes every container this run started, not the last one named.
#
# By pattern rather than by variable, because one variable held one name while
# the loop below starts one container per version, so even with the assignment
# reaching the parent the first version's container would have been orphaned by
# the second. `$$` scopes it to this run, so a concurrent one is left alone.
stop_postgres() {
  local leaked
  leaked="$(docker ps -aq --filter "name=pgprox-conformance-.*-$$" 2>/dev/null)"
  [[ -n "$leaked" ]] && docker rm -f $leaked >/dev/null 2>&1
  PG_CONTAINER=""
  PG_PORT=""
  return 0
}

# Containers must not outlive a failed or interrupted run.
trap stop_postgres EXIT INT TERM

# --- client side: our codec against real Postgres ----------------------------
for version in "${VERSIONS[@]}"; do
  if ! start_postgres "$version"; then
    fail "could not start Postgres $version"
    continue
  fi

  if PGPROX_PG_MAJOR="$version" PGPROX_PG_PORT="$PG_PORT" \
     cargo nextest run -p pgprox-proto --features integration \
       --run-ignored all -E 'test(conformance_client)' >/dev/null 2>&1; then
    ok "client side vs Postgres $version"
  else
    fail "client side vs Postgres $version (re-run with PGPROX_PG_PORT=$PG_PORT for output)"
  fi
  stop_postgres
done

# --- server side: real drivers against our harness ---------------------------
# Every driver is named explicitly and reported as ran or skipped. A suite that
# quietly runs three of five reads as full coverage when it is not.
DRIVERS=(psql pgx asyncpg jdbc npgsql)
declare -a SKIPPED=()

driver_available() {
  case "$1" in
    psql)    have psql ;;
    pgx)     have go ;;
    asyncpg) have python3 && have uv ;;
    jdbc)    have java && have mvn ;;
    npgsql)  have dotnet ;;
    *)       return 1 ;;
  esac
}

for driver in "${DRIVERS[@]}"; do
  if ! driver_available "$driver"; then
    SKIPPED+=("$driver")
    skip "driver $driver (toolchain not installed)"
    continue
  fi
  if [[ -x "tests/conformance/drivers/$driver.sh" ]]; then
    if "tests/conformance/drivers/$driver.sh" >/dev/null 2>&1; then
      ok "driver $driver"
    else
      fail "driver $driver (run: tests/conformance/drivers/$driver.sh)"
    fi
  else
    fail "driver $driver: tests/conformance/drivers/$driver.sh missing"
  fi
done

# A skipped driver is a gap in coverage, not a pass. Say so loudly enough that
# nobody reads a green run as "all five drivers work".
if (( ${#SKIPPED[@]} > 0 )); then
  echo
  warn "${#SKIPPED[@]} of ${#DRIVERS[@]} drivers were skipped: ${SKIPPED[*]}"
  warn "coverage is partial; install the toolchains or run this in CI"
fi

# --- the run leaves nothing running ------------------------------------------
#
# The check that would have caught `M17.6`, and the reason it is here rather
# than in a comment: the leak was invisible from inside a passing run. Every
# assertion above was green while 548 Postgres containers accumulated behind
# them, and the only symptom was other measurements getting slower.
#
# Before `finish`, so it reports like any other check, and scoped to this run's
# PID so a developer with a second one open is not told about theirs.
leaked_now="$(docker ps -aq --filter "name=pgprox-conformance-.*-$$" 2>/dev/null | wc -l | tr -d ' ')"
if [[ "$leaked_now" == "0" ]]; then
  ok "no container outlived the run"
else
  fail "$leaked_now container(s) from this run are still up"
  printf '       docker ps --filter name=pgprox-conformance\n'
fi

finish
