#!/usr/bin/env bash
# Postgres's own regression suite, through pgprox, against one major version.
#
#   scripts/regress.sh <major> [--update] [--direct]
#
# `M97.0`. `conformance.sh` proves the codec and `driver-matrix.sh` proves five
# drivers, but both send the statements somebody thought to write. The server's
# own suite is roughly two hundred files of the SQL Postgres itself considers
# worth checking, and it is what Datadog's PG Proxy gates every change on,
# across 14 to 18. Running it through the proxy is the cheapest way to find
# what the proxy changes about a session that nobody thought to test.
#
# # What it does
#
# Builds the release named in `regress/versions` from source, once, into
# `$PGPROX_REGRESS_CACHE` (default `~/.cache/pgprox-regress`, or
# `/var/cache/pgprox-regress` as root), because the
# suite needs the `regress.so` module and the input files built beside the
# server, and no packaged Postgres ships them. Then, in a temporary directory:
# a fresh cluster, the mock sidecar pointing at it, one plaintext pgprox node
# in front, and `pg_regress --use-existing` through the node. Server and client
# share the machine, which the suite assumes: it hands the server paths to its
# own data files.
#
# # What counts as passing
#
# Transaction pooling changes some things on purpose. Temporary objects outlive
# the client that made them when the connection goes back to the pool, and
# prepared statements are renamed. `regress/pg<major>.txt` lists every test
# expected to differ and why, as `fail <test> # <cause>` or, for a test that
# cannot run at all or would break the ones after it, `skip <test> # <cause>`.
# A test whose outcome depends on which backend the pool hands it, and so
# passes on one run and fails on the next, is `flaky <test> # <cause>`: it runs,
# and its outcome is not counted either way. Use it only for that; a flaky line
# is a test this suite has stopped checking.
# The run fails if a test outside the list fails, and also if a listed `fail`
# passes: a list that only grows is a list nobody reads, and a test that
# started passing is a fix someone should know they made.
#
# `--update` rewrites the `fail` lines from this run and keeps every `skip`,
# every `flaky` and every cause already written. New entries get `# TODO cause`, which is the
# point: a reviewer sees a cause nobody has explained.
#
# `--direct` runs the same schedule straight at the server, no proxy. It should
# pass everything, and is the positive control for the harness itself: a
# failure there is this script's, not the proxy's.
#
# Needs gcc, make, bison, flex and perl to build, and git to fetch the source.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
cd "$REPO_ROOT"

MAJOR="${1:-}"
shift || true
UPDATE=0
DIRECT=0
for arg in "$@"; do
  case "$arg" in
    --update) UPDATE=1 ;;
    --direct) DIRECT=1 ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

TAG="$(awk -v m="$MAJOR" '$1 == m { print $2 }' scripts/regress/versions)"
if [[ -z "$MAJOR" || -z "$TAG" ]]; then
  echo "usage: regress.sh <major> [--update] [--direct]; majors: $(awk '!/^#/ {printf "%s ", $1}' scripts/regress/versions)" >&2
  exit 2
fi
BASELINE="scripts/regress/pg${MAJOR}.txt"

echo "M97: Postgres ${TAG} regression suite through pgprox"
echo

for tool in gcc make bison flex perl git cargo; do
  require_tool "$tool" || { finish; exit 1; }
done

# --- the server and its suite, built once per release ------------------------
# Under /var/cache when root, because the server runs as another user (see
# below) and has to be able to reach its own binaries: root's home is not
# traversable by anyone else.
DEFAULT_CACHE="$HOME/.cache/pgprox-regress"
(( EUID == 0 )) && DEFAULT_CACHE=/var/cache/pgprox-regress
CACHE="${PGPROX_REGRESS_CACHE:-$DEFAULT_CACHE}"
SRC="$CACHE/src-$TAG"
PREFIX="$CACHE/pg-$TAG"
if [[ ! -x "$PREFIX/bin/postgres" || ! -f "$SRC/src/test/regress/regress.so" ]]; then
  echo "building $TAG into $PREFIX (minutes, once)"
  mkdir -p "$CACHE"
  rm -rf "$SRC"
  git clone -q --depth 1 --branch "$TAG" https://github.com/postgres/postgres "$SRC" \
    || { fail "could not fetch $TAG"; finish; exit 1; }
  (
    cd "$SRC" &&
      ./configure -q --prefix="$PREFIX" --without-icu --without-readline --without-zlib &&
      make -s -j"$(nproc)" && make -s install && make -s -C src/test/regress -j"$(nproc)"
  ) >"$CACHE/build-$TAG.log" 2>&1 || { fail "build of $TAG failed: $CACHE/build-$TAG.log"; finish; exit 1; }
fi
ok "Postgres $TAG built"

if (( ! DIRECT )); then
  cargo build -q --release -p pgprox -p pgprox-auth --bins --features pgprox-auth/integration \
    || { fail "pgprox did not build"; finish; exit 1; }
  ok "pgprox built"
fi

# --- a cluster, a sidecar and a node, all disposable -------------------------
WORK="$(mktemp -d -t pgprox-regress.XXXXXX)"
PIDS=()
# Every step tolerates failure. `set -e` holds inside a trap too, and a `kill`
# of a node that already died, which is the run this script exists to catch,
# ended the cleanup there and left Postgres running and `$WORK` behind.
# `M97.1`, found in review.
cleanup() {
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
  "${AS[@]}" "$PREFIX/bin/pg_ctl" -D "$WORK/data" -m immediate stop >/dev/null 2>&1 || true
  wait 2>/dev/null || true
  [[ -n "${PGPROX_REGRESS_KEEP:-}" ]] || rm -rf "$WORK" || true
}
trap cleanup EXIT

# Postgres will not run as root, and a CI runner is not root while a
# container often is. So the server side runs as an unprivileged user when it
# has to, and everything it writes to lives in a directory that user owns.
AS=()
if (( EUID == 0 )); then
  id pgprox-regress >/dev/null 2>&1 || useradd --system --no-create-home pgprox-regress
  chown pgprox-regress "$WORK"
  AS=(runuser -u pgprox-regress --)
fi

free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
PG_PORT="$(free_port)"

"${AS[@]}" "$PREFIX/bin/initdb" -D "$WORK/data" --no-locale --encoding=UTF8 -U postgres --auth=trust >"$WORK/initdb.log" 2>&1 \
  || { fail "initdb failed: $WORK/initdb.log"; finish; exit 1; }
{
  echo "listen_addresses = '127.0.0.1'"
  echo "port = $PG_PORT"
  echo "unix_socket_directories = '$WORK'"
  # The suite's own server settings, which `make check` would have applied.
  echo "max_prepared_transactions = 10"
  # Every statement the server ran, replays included, for reading a diff.
  if [[ -n "${PGPROX_REGRESS_LOG:-}" ]]; then echo "log_statement = 'all'"; echo "log_line_prefix = '%p '"; fi
} | "${AS[@]}" tee -a "$WORK/data/postgresql.conf" >/dev/null
"${AS[@]}" "$PREFIX/bin/pg_ctl" -D "$WORK/data" -l "$WORK/postgres.log" -w start >/dev/null \
  || { fail "postgres did not start: $WORK/postgres.log"; finish; exit 1; }
"$PREFIX/bin/createdb" -h 127.0.0.1 -p "$PG_PORT" -U postgres regression
ok "Postgres $TAG on port $PG_PORT"

HOST=127.0.0.1
PORT="$PG_PORT"
if (( ! DIRECT )); then
  PROXY_PORT="$(free_port)"
  ADMIN_PORT="$(free_port)"
  GOSSIP_PORT="$(free_port)"
  cat >"$WORK/pgprox.yaml" <<YAML
max_client_conns: 100
drain_grace: 1s
grant_ttl_cap: 300s
servers:
  - server: 127.0.0.1:$PG_PORT
    max_connections: 20
    guaranteed_fraction: 0.5
nodes:
  pgprox-1: {}
YAML
  PGPROX_MOCK_PRIMARY="127.0.0.1:$PG_PORT" PGPROX_MOCK_TLS=disabled PGPROX_MOCK_STATEMENT_TIMEOUT_MS=0 \
    target/release/mock_sidecar "$WORK/sidecar.sock" >"$WORK/sidecar.log" 2>&1 &
  PIDS+=("$!")
  for _ in $(seq 1 50); do [[ -S "$WORK/sidecar.sock" ]] && break; sleep 0.1; done
  target/release/pgprox --config "$WORK/pgprox.yaml" --sidecar "$WORK/sidecar.sock" \
    --listen "127.0.0.1:$PROXY_PORT" --admin "127.0.0.1:$ADMIN_PORT" \
    --gossip "127.0.0.1:$GOSSIP_PORT" --insecure-plaintext-auth \
    --node 1 --node-name pgprox-1 >"$WORK/pgprox.log" 2>&1 &
  PIDS+=("$!")
  for _ in $(seq 1 100); do
    curl -fs "http://127.0.0.1:$ADMIN_PORT/readyz" >/dev/null 2>&1 && break
    sleep 0.1
  done
  curl -fs "http://127.0.0.1:$ADMIN_PORT/readyz" >/dev/null 2>&1 \
    || { fail "pgprox did not become ready: $WORK/pgprox.log"; finish; exit 1; }
  ok "pgprox on port $PROXY_PORT"
  PORT="$PROXY_PORT"
  # The mock sidecar accepts any token shaped like a JWT and does not check the
  # signature, which is what a test stack wants and nothing else does.
  b64() { printf '%s' "$1" | base64 -w0 | tr '+/' '-_' | tr -d '='; }
  export PGPASSWORD="$(b64 '{"alg":"RS256","typ":"JWT"}').$(b64 '{"sub":"regress"}').unsigned"
fi

# --- the schedule, less what cannot run --------------------------------------
REGRESS="$SRC/src/test/regress"
SKIPS=()
if [[ -f "$BASELINE" ]] && (( ! DIRECT )); then
  mapfile -t SKIPS < <(awk '$1 == "skip" { print $2 }' "$BASELINE")
fi
awk -v skips="${SKIPS[*]}" '
  BEGIN { n = split(skips, s, " "); for (i = 1; i <= n; i++) drop[s[i]] = 1 }
  /^test:/ {
    out = "test:"
    for (i = 2; i <= NF; i++) if (!($i in drop)) out = out " " $i
    if (out != "test:") print out
    next
  }
  { print }
' "$REGRESS/parallel_schedule" >"$WORK/schedule"
# `PGPROX_REGRESS_TESTS="test_setup; namespace update"` runs only those, for
# working on one failure: `;` separates groups, which run one after another,
# and the tests within a group run at once, as the real schedule does. A
# partial run is never compared with the baseline.
if [[ -n "${PGPROX_REGRESS_TESTS:-}" ]]; then
  tr ';' '\n' <<<"$PGPROX_REGRESS_TESTS" | sed -E 's/^ *//; /^$/d; s/^/test: /' >"$WORK/schedule"
fi
SCHEDULED=$(awk '/^test:/ { for (i = 2; i <= NF; i++) print $i }' "$WORK/schedule" | sort)

# --- the run -----------------------------------------------------------------
echo "running $(wc -l <<<"$SCHEDULED") tests (several minutes)"
OUT="$WORK/out"
STATUS=0
mkdir -p "$OUT"
# The server writes some of the suite's output files itself, through COPY TO,
# into directories pg_regress makes, so both run as the same user.
# The directory the `tablespace` test creates a tablespace in. 15 and later
# have pg_regress make it; 14's Makefile did, and this is not the Makefile.
mkdir -p "$OUT/testtablespace"
[[ ${#AS[@]} -gt 0 ]] && chown -R pgprox-regress "$OUT"
(
  cd "$REGRESS" &&
    PGUSER=postgres "${AS[@]}" ./pg_regress --use-existing --dbname=regression \
      --host="$HOST" --port="$PORT" --user=postgres \
      --inputdir=. --bindir="$PREFIX/bin" --dlpath=. --outputdir="$OUT" \
      --schedule="$WORK/schedule" --max-connections=4
) >"$WORK/pg_regress.log" 2>&1 || STATUS=$?
if (( STATUS > 1 )); then
  fail "pg_regress errored ($STATUS): $(tail -5 "$WORK/pg_regress.log")"
  PGPROX_REGRESS_KEEP=1
  finish
  exit 1
fi

# A failing test is one with a diff. Read from regression.diffs rather than
# from the summary, whose format changed in 16 and again in 17.
FAILED=""
if [[ -f "$OUT/regression.diffs" ]]; then
  FAILED=$(grep -E '^diff ' "$OUT/regression.diffs" | sed -E 's#.*/results/([^ ]+)\.out$#\1#' | sort -u || true)
fi
MISSING=$(comm -23 <(echo "$SCHEDULED") <(cd "$OUT/results" 2>/dev/null && ls *.out 2>/dev/null | sed 's/\.out$//' | sort))
[[ -n "$MISSING" ]] && FAILED=$(printf '%s\n%s\n' "$FAILED" "$MISSING" | sed '/^$/d' | sort -u)

TOTAL=$(wc -l <<<"$SCHEDULED")
NFAILED=$(sed '/^$/d' <<<"$FAILED" | wc -l)
echo "$((TOTAL - NFAILED)) of $TOTAL passed"

if (( DIRECT )); then
  if (( NFAILED == 0 )); then ok "every test passes straight at the server"; else
    fail "the harness itself fails $NFAILED tests with no proxy: $(tr '\n' ' ' <<<"$FAILED")"
    PGPROX_REGRESS_KEEP=1
  fi
  finish
  exit
fi

if [[ -n "${PGPROX_REGRESS_TESTS:-}" ]]; then
  echo "failed: $(tr '\n' ' ' <<<"$FAILED")"
  PGPROX_REGRESS_KEEP=1
  echo "kept: $WORK"
  finish
  exit
fi

# --- against the baseline ----------------------------------------------------
EXPECTED=""
FLAKY=""
if [[ -f "$BASELINE" ]]; then
  EXPECTED=$(awk '$1 == "fail" { print $2 }' "$BASELINE" | sort)
  FLAKY=$(awk '$1 == "flaky" { print $2 }' "$BASELINE" | sort)
fi
FAILED=$(comm -23 <(sed '/^$/d' <<<"$FAILED" | sort) <(sed '/^$/d' <<<"$FLAKY"))

if (( UPDATE )); then
  {
    echo "# Postgres $MAJOR regression tests that differ through pgprox. See scripts/regress.sh."
    echo "#   skip <test> # <cause>   left out of the schedule: cannot run, or breaks the tests after it"
    echo "#   fail <test> # <cause>   runs, and is expected to differ"
    echo "#   flaky <test> # <cause>  runs, outcome not counted: depends on which backend it lands on"
    if [[ -f "$BASELINE" ]]; then grep -E '^(skip|flaky) ' "$BASELINE" || true; fi
    while read -r test; do
      [[ -z "$test" ]] && continue
      cause=""
      [[ -f "$BASELINE" ]] && cause=$(awk -v t="$test" '$1 == "fail" && $2 == t { sub(/^[^#]*#[ ]*/, ""); print; exit }' "$BASELINE")
      printf 'fail %-30s # %s\n' "$test" "${cause:-TODO cause}"
    done <<<"$FAILED"
  } >"$BASELINE.new"
  mv "$BASELINE.new" "$BASELINE"
  ok "rewrote $BASELINE"
fi

UNEXPECTED=$(comm -23 <(sed '/^$/d' <<<"$FAILED") <(sed '/^$/d' <<<"$EXPECTED"))
FIXED=$(comm -13 <(sed '/^$/d' <<<"$FAILED") <(sed '/^$/d' <<<"$EXPECTED"))
if (( ! UPDATE )); then
  if [[ -n "$UNEXPECTED" ]]; then
    fail "failing and not in $BASELINE: $(tr '\n' ' ' <<<"$UNEXPECTED")"
    PGPROX_REGRESS_KEEP=1
  fi
  if [[ -n "$FIXED" ]]; then
    fail "listed in $BASELINE but passing now, take them out: $(tr '\n' ' ' <<<"$FIXED")"
  fi
  [[ -z "$UNEXPECTED$FIXED" ]] && ok "matches $BASELINE"
fi
if [[ -n "${PGPROX_REGRESS_KEEP:-}" ]]; then echo "kept: $WORK"; fi
finish
