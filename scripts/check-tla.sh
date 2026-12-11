#!/usr/bin/env bash
# The TLA+ models in formal/ still say what they are checked to say.
#
#   scripts/check-tla.sh            every model, every configuration
#   PGPROX_TLA_QUICK=1 ...          skip the configurations marked large
#   PGPROX_TLA_WRITE=1 ...          rewrite the decision tables from the model
#
# # What it runs
#
# TLC, the explicit-state model checker that ships with TLA+, over each
# configuration in `formal/*/`. A configuration's first line says what it
# expects, and the expectation is part of the check:
#
#   - A plain configuration must finish with "No error has been found".
#   - A configuration whose first line starts `\* Table:` runs the module of
#     its own name, which prints a decision table; the printed lines must
#     equal the committed `<kebab-name>.txt` beside it, which the Rust tests
#     read. The model checks the operators; the table carries them to the
#     code, and this keeps the two from drifting apart.
#   - A configuration whose first line starts `\* Mutant:` must *fail*, with
#     the invariant or temporal property its first line names after
#     `Must violate` reported violated, and no other. These are the model's
#     negative controls: the design with one safety rule switched off. A
#     model that stops catching its own mutants has stopped checking anything,
#     and a green run of it would mean nothing, so that is a failure here.
#
# # Where TLC comes from
#
# `tla2tools.jar` from the tlaplus GitHub release named below, downloaded once
# into a cache and refused unless its SHA-256 matches the pin. Bumping TLC is
# changing both lines together, in a commit of its own.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# The upstream 1.8.0 prerelease replaces its JAR between builds.
TLA_VERSION="1.7.4"
TLA_SHA256="936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"
TLA_URL="https://github.com/tlaplus/tlaplus/releases/download/v${TLA_VERSION}/tla2tools.jar"
CACHE="${XDG_CACHE_HOME:-$HOME/.cache}/pgprox"
JAR="$CACHE/tla2tools-${TLA_VERSION}.jar"

cd "$REPO_ROOT"

echo "TLA+ models"
echo

if ! command -v java >/dev/null 2>&1; then
  fail "java is not on PATH; TLC needs a JRE 11 or later"
  finish
fi

if [[ ! -f "$JAR" ]]; then
  mkdir -p "$CACHE"
  curl -sSfL -o "$JAR.part" "$TLA_URL" || { fail "could not download $TLA_URL"; finish; }
  mv "$JAR.part" "$JAR"
fi
if [[ "$(sha256sum "$JAR" | cut -d' ' -f1)" != "$TLA_SHA256" ]]; then
  rm -f "$JAR"
  fail "tla2tools.jar does not match the pinned SHA-256; refusing to run it"
  finish
fi

meta="$(mktemp -d)"
trap 'rm -rf "$meta"' EXIT

shopt -s nullglob
for cfg in formal/*/*.cfg; do
  dir="$(dirname "$cfg")"
  name="$(basename "$cfg" .cfg)"
  first="$(head -1 "$cfg")"
  if [[ -n "${PGPROX_TLA_QUICK:-}" && "$first" == *"large instance"* ]]; then
    skip "$cfg"
    continue
  fi
  if [[ "$first" == '\* Table:'* ]]; then
    want="$dir/$(sed -E 's/([a-z])([A-Z])/\1-\2/g' <<<"$name" | tr '[:upper:]' '[:lower:]').txt"
    out="$meta/$name.out"
    (cd "$dir" && java -cp "$JAR" tlc2.TLC -metadir "$meta/$name" \
        -config "$name.cfg" "$name.tla") >"$out" 2>&1 || true
    got="$(grep -E '^"' "$out" | tr -d '"' | LC_ALL=C sort)"
    if [[ -z "$got" ]]; then
      fail "$cfg printed no table"
      tail -20 "$out"
    elif [[ "${PGPROX_TLA_WRITE:-}" == 1 ]]; then
      printf '%s\n' "$got" >"$want"
      ok "$cfg wrote $want"
    elif [[ "$got" == "$(cat "$want" 2>/dev/null)" ]]; then
      ok "$cfg matches $want"
    else
      fail "$cfg no longer matches $want (PGPROX_TLA_WRITE=1 rewrites it)"
      diff <(printf '%s\n' "$got") "$want" | head -20
    fi
    continue
  fi
  # Each directory has one MC*.tla module, the finite instance the
  # configurations bind their constants to.
  mc=("$dir"/MC*.tla)
  if [[ ${#mc[@]} -ne 1 ]]; then
    fail "$dir needs exactly one MC*.tla module, found ${#mc[@]}"
    continue
  fi
  out="$meta/$name.out"
  (cd "$dir" && java -XX:+UseParallelGC -cp "$JAR" tlc2.TLC -workers auto \
      -metadir "$meta/$name" -config "$(basename "$cfg")" "$(basename "${mc[0]}")") \
      >"$out" 2>&1 || true
  rm -f "$dir"/*_TTrace_*.tla "$dir"/*_TTrace_*.bin
  states="$(grep -oE '[0-9,]+ distinct states found' "$out" | tail -1 || true)"
  if [[ "$first" == '\* Mutant:'* ]]; then
    # The property it must break is named, and only that one counts: a
    # mutant caught by `TypeOK`, or by a typo, demonstrates nothing.
    expected="$(grep -oE 'Must violate [A-Za-z]+' <<<"$first" | awk '{print $3}')"
    error="$(grep -m1 '^Error:' "$out" || true)"
    caught="$(sed -nE 's/^Error: (Invariant|Temporal property) ([[:alnum:]_]+) (is|was) violated[.]$/\2/p' <<<"$error")"
    # TLC 1.7.4 reports a temporal violation without a name. Infer the
    # name only when the configuration ends in a single property declaration.
    if [[ "$error" == 'Error: Temporal properties were violated.' ]] &&
       [[ "$(grep -Ec '^[[:space:]]*PROPERT(Y|IES)([[:space:]]|$)' "$cfg")" == 1 ]]; then
      final_clause="$(grep -vE '^[[:space:]]*(\\\*.*)?$' "$cfg" | tail -1)"
      if [[ "$final_clause" =~ ^[[:space:]]*PROPERT(Y|IES)[[:space:]]+([[:alpha:]_][[:alnum:]_]*)[[:space:]]*$ ]]; then
        caught="${BASH_REMATCH[2]}"
      fi
    fi
    if [[ -z "$expected" ]]; then
      fail "$cfg is a mutant that does not say which property it must violate"
    elif [[ "$caught" == "$expected" ]]; then
      ok "$cfg caught: $caught"
    else
      fail "$cfg must violate $expected, and TLC reported '${caught:-nothing}'"
      tail -20 "$out"
    fi
  else
    if ! grep -qE '^(INVARIANTS?|PROPERTIES?) ' "$cfg"; then
      fail "$cfg checks no invariant or property, so passing it means nothing"
      continue
    fi
    if grep -q 'Model checking completed. No error has been found.' "$out"; then
      ok "$cfg ($states)"
    else
      fail "$cfg"
      grep -E '^Error|^State [0-9]+:' "$out" | head -40
    fi
  fi
done

finish
