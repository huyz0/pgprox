#!/usr/bin/env bash
# Mutation testing against the crates whose logic is a pure state machine.
#
#   scripts/mutants.sh                  # every crate in the list below
#   scripts/mutants.sh pgprox-route     # one of them
#
# Coverage says a line ran. This says the line mattered. `docs/internal/standards/testing.md`
# has claimed since M-1 that this runs nightly and that surviving mutants are
# treated as missing tests, and until `M10.3` nothing ran it.
#
# M9 is the argument for the claim being worth keeping rather than deleting.
# Three of its defects were invisible because a fake answered something Postgres
# refuses, and one fix went in half-applied and green while every gate passed.
# Each of those is a line whose removal changed nothing any test could see,
# which is exactly what a surviving mutant is.
#
# # The baseline
#
# A survivor that is accepted lives in `docs/internal/product/mutants-baseline.txt` with a
# reason. A survivor that is not there fails this script. The file is a list
# nobody may grow without writing down why, which is the same discipline as the
# coverage gate: the number does not move quietly.
#
# Keys carry no line numbers. A survivor is identified by its crate, its file,
# its function and the replacement text, so editing the lines above it does not
# invalidate the entry.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

cd "$REPO_ROOT"

# The sans-I/O crates. `pgprox-session` is here because its own `AGENTS.md`
# names mutation testing, and it is the most correctness-critical code in the
# project; the other three hold rules a wrong answer would come out of.
# `M14` is adding the crates this list never had. `pgprox-cluster` landed in
# `M14.1`; the header above says "the crates whose logic is a pure state
# machine", and `M13.4` proved every crate under `crates/` is sans-I/O, so the
# criterion selects all of them and this array selects a few. `M14.4` settles
# which stay out and writes down why.
#
# `M17.2` adds the two binaries, which had never been here. They are packages
# with their own lib targets and they are held to the same coverage gate, and
# `M14.4`'s argument about what stays out never considered them: they were not
# excluded, they were not thought about. That mattered more after `M16`, which
# moved seven correctness decisions into `bin/pgprox/src/serve.rs`, so the code
# three mutation runs did not touch was the code most recently written.
CRATES=(
  pgprox-proto pgprox-route pgprox-cache pgprox-session
  pgprox-cluster pgprox-pool pgprox-core pgprox-admin
  pgprox-auth pgprox-config pgprox-observe pgprox-load
  pgprox-tls pgprox-testkit
  pgprox pgload
)
if (( $# > 0 )); then
  CRATES=("$@")
fi

BASELINE="docs/internal/product/mutants-baseline.txt"
# Parallelism and a per-mutant ceiling. Without the ceiling one mutated loop
# that no longer terminates stops the whole run rather than being reported.
# cargo-mutants copies the whole build tree once per worker. On this machine
# /tmp is a 16 GB tmpfs and the tree with target-coverage is around 29 GB, so
# six workers exhaust it and the run dies partway with "No space left on
# device" after having already spent the build. The repo disk has hundreds of
# gigabytes, so the copies go there instead. `M14.1`.
MUTANTS_TMP="${MUTANTS_TMPDIR:-$REPO_ROOT/target/mutants-tmp}"
mkdir -p "$MUTANTS_TMP"
export TMPDIR="$MUTANTS_TMP"

# Only the lines a diff touched, or all of them.
#
# A full run is three thousand seven hundred mutants and each is a build plus a
# test run, which is why CI schedules it nightly. That makes it a thing that
# tells you on Tuesday about a test you weakened on Monday.
#
# `MUTANTS_DIFF` narrows the run to the lines in a diff, which is the form that
# fits on the commit path: a normal change touches tens of lines and mutating
# those takes minutes.
#
#   MUTANTS_DIFF=<(git diff origin/main...) scripts/mutants.sh
#
# It is a narrowing, not a different check. A survivor is still compared
# against the same baseline, so an accepted survivor on a line you touched
# stays accepted and a new one still fails.
#
# What it cannot see is the mutant your change made survivable somewhere else.
# That is what the nightly full run is for, and it is why this does not replace
# it.
DIFF="${MUTANTS_DIFF:-}"

# One slice of the mutants, as `k/n`. The nightly splits across runners; on its
# own this does nothing.
#
# cargo-mutants randomises after sharding, so the slices are comparable in cost
# rather than one runner drawing every expensive crate.
SHARD="${MUTANTS_SHARD:-}"

# `if` rather than `[[ ... ]] && ...`: `set -e` is on, and a bare `&&` list
# whose left side is false returns 1, which would exit the script here every
# time neither is set, which is most of the time.
NARROW=()
if [[ -n "$DIFF" ]]; then
  NARROW+=(--in-diff "$DIFF")
fi
if [[ -n "$SHARD" ]]; then
  NARROW+=(--shard "$SHARD")
fi

# A diff run only pays for the crates the diff touches.
#
# `--in-diff` narrows which mutants are generated, not which crates are
# visited, and visiting a crate costs a baseline build whether or not the diff
# reached it. Sixteen baseline builds to mutate five lines is the cost that
# would stop anybody running this on the commit path, which is the one place it
# is worth having.
#
# Only when no crates were named. An explicit argument means somebody asked for
# that crate and gets it.
if [[ -n "$DIFF" ]] && (( $# == 0 )); then
  touched=()
  for crate in "${CRATES[@]}"; do
    for dir in "crates/$crate" "bin/$crate"; do
      if grep -qE "^\+\+\+ b/$dir/src/" "$DIFF" 2>/dev/null; then
        touched+=("$crate")
        break
      fi
    done
  done
  if (( ${#touched[@]} == 0 )); then
    echo "no crate source in the diff, so there is nothing to mutate"
    finish
  fi
  CRATES=("${touched[@]}")
  echo "diff touches: ${CRATES[*]}"
  echo
fi

JOBS="${MUTANTS_JOBS:-6}"
# The whole-suite budget per mutant, and the backstop rather than the detector.
#
# What detects a hang is the per-test cap in `.config/nextest.toml`: nextest
# kills the test and reports a failure, which cargo-mutants reads as a kill.
# This number is only reached when nextest itself does not return, so it can be
# generous at no cost. A tight one converts machine load into a reported
# timeout, and `survivors_of` below counts a timeout as a survivor, so the gate
# fails on a mutant that nothing actually escaped.
#
# `M17.7` raised it from sixty. That sixty was chosen in `M10.13` against a
# suite of 0.321s across four crates; `M14` and `M17.2` then added ten crates
# and both binaries and nobody re-derived it. Measured here, the `pgprox` suite
# is 2.93s idle and 7.17s with six suites running at once, which is the
# parallelism `JOBS` asks for.
#
# Three hundred is four times the per-test cap plus the worst loaded suite, so
# a mutant that hangs exactly one test still finishes the suite well inside the
# budget. The evidence it is enough: a full 568-mutant run of `pgprox` at this
# setting produced zero timeouts, where the sixty-second setting produced three
# on mutants that fail a test in four milliseconds.
#
# **This is not reproducible on demand, and that is the shape of the defect.**
# Re-running those three mutants at the old sixty seconds and the same six jobs
# reported all three caught. The failure depends on what else the machine is
# doing, so there is no test that fails before the fix and passes after it, and
# the argument has to be the margin rather than a reproduction.
TIMEOUT="${MUTANTS_TIMEOUT:-300}"

require_tool cargo-mutants "cargo install cargo-mutants --locked" || finish
require_tool cargo-nextest "cargo install cargo-nextest --locked" || finish

# The suite runs under nextest so that a hung test is a failed test.
#
# `cargo mutants` gives the whole suite one budget and reports a timeout when it
# runs out. Under `cargo test` there is no per-test timeout, so one test that
# never returns costs the run its verdict and the mutant is reported as a
# timeout whether or not another test failed it. `M10.13` found that by writing
# assertions that fail six mutants and watching all six come back as timeouts.
# The per-test cap lives in `.config/nextest.toml`, which explains the number.
export NEXTEST_PROFILE=mutants

# Each job gets its own copy of the tree, and the copy includes this repo's
# other build directories: `target-coverage` alone is 6 GB. On a machine whose
# /tmp is a tmpfs that is a run that dies with ENOSPC halfway through, having
# already spent twenty minutes. The copies go on the real disk instead.
export TMPDIR="${TMPDIR_MUTANTS:-$REPO_ROOT/target/mutants-tmp}"
mkdir -p "$TMPDIR"

# Survivors, as `crate|file|function|replacement`, from cargo-mutants' own JSON
# rather than from its human output, which is formatted for reading.
survivors_of() {
  local out="$1"
  python3 - "$out" <<'PY'
import json, sys
outcomes = json.load(open(sys.argv[1] + "/mutants.out/outcomes.json"))
for outcome in outcomes.get("outcomes", []):
    if outcome.get("summary") not in {"MissedMutant", "Timeout"}:
        continue
    mutant = outcome.get("scenario", {}).get("Mutant", {})
    function = mutant.get("function") or {}
    print(
        "{}|{}|{}|{}".format(
            mutant.get("package", "?"),
            mutant.get("file", "?"),
            function.get("function_name", "?"),
            mutant.get("replacement", "?").replace("\n", " "),
        )
    )
PY
}

# Whether every crate reported. A run that measured nothing must not be
# followed by "no surviving mutant", which is true and misleading.
measured=1
found="$(mktemp)"
trap 'rm -f "$found"' EXIT

for crate in "${CRATES[@]}"; do
  out="target/mutants-$crate"
  echo "mutating $crate"
  # The exit code is deliberately ignored: a survivor is not a failure until it
  # has been compared against the baseline, which is the next step.
  # `src/bin/**` is excluded, for the reason `M13.4` already established when it
  # exempted the same paths from the sans-I/O rule: a binary is a composition
  # root or a fixture, not logic with unit tests. `M14.4` found twelve of
  # `pgprox-auth`'s fifteen survivors in `bin/mock_sidecar.rs`, a stand-in the
  # compose stack drives and that `scripts/e2e.sh` asserts against end to end.
  # Mutating it reports that a binary with no unit tests has no unit tests,
  # which is true and is not a finding.
  #
  # Narrow on purpose. This excludes files, not rules: everything in `src/` that
  # is not a binary entry point stays in.
  #
  # `**/src/bin/**` rather than `src/bin/**`, because cargo-mutants matches a
  # glob containing a slash against the *entire* path, and the entire path is
  # `crates/pgprox-auth/src/bin/mock_sidecar.rs`. The shorter glob matched
  # nothing and the run reported all twelve survivors again, which is how the
  # difference was noticed rather than assumed.
  cargo mutants -p "$crate" --output "$out" --jobs "$JOBS" --timeout "$TIMEOUT" \
    --exclude '**/src/bin/**' --test-tool=nextest \
    "${NARROW[@]+"${NARROW[@]}"}" >"$out.log" 2>&1 || true
  # A diff that touches a crate only in an excluded file, such as
  # `pgprox-auth`'s `src/bin/mock_sidecar.rs`, leaves nothing to mutate, and
  # cargo-mutants says so and writes no outcomes. That is a narrowed run with
  # nothing in range, not a broken one, and only a narrowed run may say it.
  # `M101.3`: a diff of test-only lines, or of only a mock binary, failed here.
  if [[ -n "$DIFF" && ! -f "$out/mutants.out/outcomes.json" ]] \
    && grep -qE 'No mutants to filter|Diff changes no Rust source files|Diff file is empty' "$out.log"; then
    ok "$crate: nothing in the diff to mutate"
    continue
  fi
  if [[ ! -f "$out/mutants.out/outcomes.json" ]]; then
    fail "$crate produced no outcomes; see $out.log"
    measured=0
    continue
  fi

  # The unmutated baseline is its own outcome, and it has to have succeeded
  # before any survivor count means anything. `M14.4` found this the way it is
  # always found: `pgprox-config` reported "1 mutants, 0 surviving" and
  # "all checks passed" while its baseline had failed to build, so the run
  # tested nothing at all and said so in a way that read like success.
  #
  # A run that tested nothing is not a clean run. It is the same defect `M12`
  # spent a milestone on, living inside the tool that checks for defects.
  baseline="$(python3 -c "
import json
outcomes = json.load(open('$out/mutants.out/outcomes.json'))['outcomes']
first = next((o for o in outcomes if o.get('scenario') == 'Baseline'), None)
print('missing' if first is None else first.get('summary', 'unknown'))
")"
  if [[ "$baseline" != "Success" ]]; then
    fail "$crate: the unmutated baseline is '$baseline', so nothing was mutated; see $out.log"
    measured=0
    continue
  fi

  survivors_of "$out" >> "$found"
  total="$(python3 -c "
import json
o = json.load(open('$out/mutants.out/outcomes.json'))['outcomes']
print(len(o))
")"
  ok "$crate: $total mutants, $(grep -c "^$crate|" "$found" || true) surviving"
done

# --- against the baseline ----------------------------------------------------
accepted="$(mktemp)"
trap 'rm -f "$found" "$accepted"' EXIT
if [[ -f "$BASELINE" ]]; then
  # Everything before the first tab, comments and blank lines dropped, and only
  # for the crates this run measured. Without that filter a run of one crate
  # reports every other crate's accepted survivors as newly caught, which is a
  # warning about nothing and trains people to ignore the real ones.
  {
    for crate in "${CRATES[@]}"; do
      sed 's/#.*//; s/[[:space:]]*$//' "$BASELINE" | grep -v '^$' | grep "^$crate|" || true
    done
  } | cut -f1 | sort -u > "$accepted"
else
  : > "$accepted"
fi
sort -u "$found" -o "$found"

new=0
while read -r key; do
  [[ -n "$key" ]] || continue
  fail "a new surviving mutant: $key"
  new=1
done < <(comm -23 "$found" "$accepted")

if (( new == 0 && measured == 1 )); then
  ok "no surviving mutant outside $BASELINE"
fi

# A baseline entry that no longer survives is a test somebody wrote. Worth
# saying so it can be removed, and not worth failing over.
while read -r key; do
  [[ -n "$key" ]] || continue
  warn "$BASELINE lists a mutant that is now caught: $key"
done < <(comm -13 "$found" "$accepted")

finish
