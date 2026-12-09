#!/usr/bin/env bash
# Derived files still match canonical source.
#
# AGENTS.md and .agents/skills/ are canonical. Everything vendor-specific is
# derived from them. This catches the failure where someone edits .claude/ or a
# per-crate CLAUDE.md directly and the standards quietly fork per tool.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

cd "$REPO_ROOT"

# --- CLAUDE.md files are a one-line import, nothing else ---------------------
check_import() {
  local f="$1"
  if [[ ! -f "$f" ]]; then
    fail "missing $f (expected the one-line @AGENTS.md import)"
    return
  fi
  local content
  content="$(tr -d '[:space:]' < "$f")"
  if [[ "$content" == "@AGENTS.md" ]]; then
    ok "$f is the canonical import"
  else
    fail "$f must contain exactly '@AGENTS.md'. Put content in AGENTS.md instead, so every tool sees it."
  fi
}

check_import CLAUDE.md

if [[ -d crates ]]; then
  for d in crates/*/; do
    [[ -d "$d" ]] || continue
    if [[ -f "$d/AGENTS.md" ]]; then
      check_import "$d/CLAUDE.md"
    else
      fail "$d has no AGENTS.md (every crate carries its own context)"
    fi
  done
fi

# --- skill discovery symlink -------------------------------------------------
if [[ -L .claude/skills ]]; then
  target="$(readlink .claude/skills)"
  if [[ "$target" == "../.agents/skills" ]]; then
    ok ".claude/skills -> $target"
  else
    fail ".claude/skills points at '$target', expected '../.agents/skills'"
  fi
elif [[ -e .claude/skills ]]; then
  fail ".claude/skills is a real directory. It must be a symlink to ../.agents/skills so skills have one source."
else
  fail ".claude/skills symlink missing (ln -s ../.agents/skills .claude/skills)"
fi

# --- skills are portable -----------------------------------------------------
if [[ -d .agents/skills ]]; then
  found_skill=0
  for s in .agents/skills/*/SKILL.md; do
    [[ -f "$s" ]] || continue
    found_skill=1
    name="$(basename "$(dirname "$s")")"

    if ! head -1 "$s" | grep -q '^---$'; then
      fail "skill $name: SKILL.md must open with YAML frontmatter"
      continue
    fi
    fm="$(sed -n '2,/^---$/p' "$s")"
    grep -q '^name:' <<< "$fm"        || fail "skill $name: frontmatter has no 'name'"
    grep -q '^description:' <<< "$fm" || fail "skill $name: frontmatter has no 'description'"

    # Vendor-neutral bodies. A skill naming a tool-specific path only works in
    # that one tool, which defeats the point of the SKILL.md standard.
    if grep -nE '\.claude/|\.cursor/|\.github/copilot|\.windsurf/' "$s" >/dev/null; then
      fail "skill $name: body references a vendor-specific path. Reference scripts/ or AGENTS.md instead."
    fi
  done
  if (( found_skill )); then
    ok "skills are well-formed and vendor-neutral"
  else
    warn "no skills defined yet"
  fi
else
  fail ".agents/skills/ missing"
fi

# The scan roots are a variable so `tests/gates/negative.sh` can point the rule
# at planted files instead of writing them into `scripts/`. A test that plants a
# deliberately broken script in the tree it is testing leaves it there when it
# is interrupted, and this runs in pre-commit.
SHELL_ROOTS="${PGPROX_SHELL_ROOTS:-scripts/*.sh scripts/gates/*.sh tests/gates/*.sh}"

# --- a gate that cannot fail --------------------------------------------------
#
# `fail` increments `_fail_count` in the shell that runs it. The right-hand side
# of a pipeline is a subshell, so a check written as
#
#     something | { read -r verdict; case ... fail "..." ... }
#
# prints FAIL in red, with the right message, and exits 0. `M11.7` shipped
# exactly that for one commit and it was caught by checking an exit code rather
# than reading output. A gate that cannot fail is worse than no gate, because
# the roadmap cites it as evidence. `M12.6`.
#
# The rule arms on a pipeline whose right-hand side opens a block and disarms on
# the line that closes it. `|| { fail ...; }` is a brace group in the current
# shell, not a subshell, and is the dominant idiom in scripts/, so the pattern
# deliberately does not match a `|` preceded by another `|`.
#
# The alternative fix, `shopt -s lastpipe`, is not used here: it needs job
# control off and applies to the last stage only, so it would trade a visible
# rule for an invisible one.
subshell_fail=0
while read -r hit; do
  [[ -n "$hit" ]] || continue
  fail "$hit"
  subshell_fail=1
done < <(
  for f in $SHELL_ROOTS; do
    [[ -f "$f" ]] || continue
    awk -v file="$f" '
      # A heredoc body is data, not code. Without this the rule flags the
      # deliberately broken fixtures inside tests/gates/negative.sh, which are
      # examples of the bug rather than the bug. `<<<` is a here-string and
      # opens nothing.
      hd != "" {
        if ($0 ~ ("^[[:space:]]*" hd "[[:space:]]*$")) hd = ""
        next
      }
      $0 !~ /<<</ && match($0, /<<-?[[:space:]]*[\047"]?[A-Za-z_][A-Za-z0-9_]*/) {
        w = substr($0, RSTART, RLENGTH)
        sub(/^<<-?[[:space:]]*[\047"]?/, "", w)
        hd = w
        next
      }
      # A pipe that is not "||" and not "|&", followed by a block opener.
      /(^|[^|&>])\|[[:space:]]*(while|\{|\()[[:space:]]*$/ ||
      /(^|[^|&>])\|[[:space:]]*(while|read)[[:space:]]/ {
        armed = 1; opened = NR; next
      }
      armed && /^[[:space:]]*(done|\}|\))/ { armed = 0; next }
      armed && /(^|[^[:alnum:]_])fail[[:space:]]+"/ {
        printf "%s:%d calls fail inside a pipeline subshell (opened at line %d); it would print FAIL and exit 0\n", file, NR, opened
      }
    ' "$f"
  done
)
(( subshell_fail == 0 )) && ok "no check calls fail from inside a pipeline subshell"

# --- a pass/fail threshold is not a setting -----------------------------------
#
# AGENTS.md's non-negotiable 2 is that a threshold is never lowered to make a
# check pass. A `${NAME:-95}` default is a threshold anyone can lower, including
# by accident from an exported variable, and the gate then reports its own
# weakened bar as a pass: `ok coverage (pgprox-route): 99.65% >= 10%`. `M13.1`.
#
# This is about pass/fail thresholds only. Most `${X:-n}` defaults in scripts/
# are run parameters, and overriding a connection count, duration, seed or port
# is what they exist for. The list below is the values that decide whether a
# check passes.
threshold_settable=0
for t in COVERAGE_MIN BENCH_TOLERANCE PGPROX_SCALE_MINIMUM TOLERANCE_PERCENT SCALE_MINIMUM; do
  while read -r hit; do
    [[ -n "$hit" ]] || continue
    fail "$hit sets a pass/fail threshold from the environment; make it a constant (M13.1)"
    threshold_settable=1
    # Comments stripped first. The first version of this flagged lib.sh on the
    # comment explaining why COVERAGE_MIN is a constant, which is M12.8's
    # mistake repeated: matching text that looks like the thing, not the thing.
  done < <(for f in $SHELL_ROOTS; do
             [[ -f "$f" ]] || continue
             sed 's/#.*//' "$f" | grep -qE "\\$\\{$t:-" && echo "$f"
           done)
done
(( threshold_settable == 0 )) && ok "no pass/fail threshold can be moved from the environment"

# --- the delegated-check skip never reaches CI --------------------------------
#
# `PGPROX_SKIP_DELEGATED_CHECKS` makes `check-crate.sh` and `check-coverage.sh`
# exit 0 without running, so that `tests/gates/negative.sh` can invoke a gate
# once per broken artefact without paying for cargo each time. In CI it would
# turn off clippy and the 95% coverage gate while every milestone still reported
# green, which is this repo's worst failure mode wearing a helpful name. `M12.11`.
skip_leaked=0
for f in .github/workflows/ci.yml .pre-commit-config.yaml; do
  [[ -f "$f" ]] || continue
  if grep -q 'PGPROX_SKIP_DELEGATED_CHECKS' "$f"; then
    fail "$f sets PGPROX_SKIP_DELEGATED_CHECKS: clippy and the coverage gate would report green without running"
    skip_leaked=1
  fi
done
(( skip_leaked == 0 )) && ok "the delegated-check skip is not set in CI or pre-commit"

# --- a milestone in the status table can be checked ---------------------------
#
# `M18.3`. The rule below this one walks `scripts/gates/*.sh` and requires
# each to be named in CI. That is the wrong direction and it is why `M16` and
# `M17` both closed with nothing to run: it checks that the gates that exist are
# wired, never that a milestone has one. `M10.17` established that a milestone
# whose completion condition does not exist cannot be closed, and `M12` spent a
# milestone on gates that cannot fail. This was both at once, and it passed.
#
# What is required is a fenced `bash` block in the milestone's own roadmap
# section, and that every `scripts/...` path inside it exists. Not an
# `mNN-complete.sh`: three milestones legitimately point elsewhere. `M1`'s gate
# is `scripts/conformance.sh 17 18`, `M2`'s is a `cargo nextest` invocation and
# `M8`'s is four scripts led by `scripts/gates/release-check.sh`. A rule demanding the
# naming convention would have failed all three and been turned off, which is
# the failure mode `M12.8` names: a check people route around is worse than no
# check.
ROADMAP="${PGPROX_ROADMAP:-docs/internal/product/roadmap.md}"

if [[ -f "$ROADMAP" ]]; then
  ungated=0
  # The status table's first column, skipping the header and separator rows.
  while read -r milestone; do
    [[ -n "$milestone" ]] || continue
    # The section, from its heading to the next one. `awk` rather than `sed`
    # because a milestone id is a regex metacharacter waiting to happen.
    block="$(awk -v want="## $milestone: " '
      index($0, want) == 1 { inside = 1; next }
      inside && /^## / { exit }
      inside { print }
    ' "$ROADMAP")"

    if [[ -z "$block" ]]; then
      fail "$milestone is in the roadmap's status table with no section: nothing says how it would be checked"
      ungated=1
      continue
    fi

    fenced="$(printf '%s\n' "$block" | awk '/^```bash/ { inside = 1; next } inside && /^```/ { inside = 0 } inside { print }')"
    if [[ -z "$fenced" ]]; then
      fail "$milestone names no command: a milestone with no completion condition cannot be closed"
      ungated=1
      continue
    fi

    # Any script it points at has to be there. This is the half that catches a
    # gate renamed out from under the roadmap.
    while read -r named; do
      [[ -n "$named" ]] || continue
      if [[ ! -f "$named" ]]; then
        fail "$milestone names $named, which does not exist"
        ungated=1
      fi
    done < <(printf '%s\n' "$fenced" | grep -oE '(scripts|tests)/[A-Za-z0-9_./-]+\.sh' | sort -u)
  done < <(awk -F'|' '/^\| *M[-0-9A-Z.]+ *\|/ { gsub(/ /, "", $2); print $2 }' "$ROADMAP")
  (( ungated == 0 )) && ok "every milestone in the roadmap names a way to check it"
fi

# --- a library an ADR says it uses is a library that is depended on ----------
#
# `M18.1` found ADR 0004 describing "SWIM gossip over UDP using `foca`". There
# is no `foca` in any `Cargo.toml` and no `UdpSocket` in the workspace: the
# transport is TCP carrying JSON over a peer list from `--peer`. The ADR had
# said so since M0 and nothing objected, because an ADR is prose and prose is
# not checked.
#
# The rule is narrow on purpose. It matches the one construction an ADR uses to
# name a dependency, "using `x`", and asks whether `x` appears as a dependency
# somewhere. Two ADRs use it: 0003 names `tonic`, which is real, and 0004 named
# `foca`, which was not. A broader rule over every backticked word would match
# field names, SQL functions and other crates' internals, and a check that
# cries wolf is a check people learn to skip.
#
# Blockquoted lines are skipped. An ADR that corrects itself quotes what it used
# to claim, and `0004` quotes the `foca` sentence it was wrong about: matching
# there would make the check fire on the record of its own finding, and the fix
# would be to delete the record. A `>` prefix is the Markdown for "this is what
# was said", which is exactly the thing this rule must not read as a decision.
# The scan root is a variable for the reason `SHELL_ROOTS` above is one: so a
# planted case in `tests/gates/negative.sh` never has to write a broken ADR into
# `docs/internal/product/decisions/` and hope it is cleaned up.
ADR_ROOTS="${PGPROX_ADR_ROOTS:-docs/internal/product/decisions/*.md}"

adr_named=0
# shellcheck disable=SC2086
for adr in $ADR_ROOTS; do
  [[ -f "$adr" ]] || continue
  while read -r crate; do
    [[ -n "$crate" ]] || continue
    if ! grep -rqE "^(${crate}|${crate} )[[:space:]]*=" Cargo.toml crates/*/Cargo.toml bin/*/Cargo.toml 2>/dev/null; then
      fail "$adr says it uses \`$crate\`, which is not a dependency of anything: an ADR nobody can check is prose"
      adr_named=1
    fi
  done < <(grep -vE '^[[:space:]]*>' "$adr" | grep -oE 'using `[a-z0-9_-]+`' | sed 's/using `//; s/`//')
done
(( adr_named == 0 )) && ok "every library an ADR says it uses is depended on"

# --- every milestone gate is wired into CI -----------------------------------
#
# A gate nobody runs is worse than no gate, because the roadmap cites it as
# evidence that a milestone still holds. Eight of these had fired exactly once,
# on the commit that closed their milestone, until `M10.1`. This is here rather
# than in a milestone script so that adding an `m11-complete.sh` and forgetting
# to wire it fails the pre-commit hook rather than waiting for somebody to
# notice.
CI_WORKFLOW=".github/workflows/ci.yml"
if [[ -f "$CI_WORKFLOW" ]]; then
  unwired=0
  # The fuzzer is in this list for the same reason the gates are: `pgprox-proto`
  # says the codec is fuzzed rather than assumed, and a script nobody runs makes
  # that a claim rather than a fact.
  # `tests/gates/negative.sh` is in this list for the strongest version of the
  # same reason: it is the only thing that checks the gates can fail at all, so
  # a tree where it is not run is a tree where every other name in this list is
  # a claim. `M12.1`.
  for gate in scripts/gates/*.sh scripts/fuzz.sh \
              scripts/mutants.sh tests/gates/negative.sh; do
    [[ -f "$gate" ]] || continue
    if ! grep -qF "$gate" "$CI_WORKFLOW"; then
      fail "$gate is not run by $CI_WORKFLOW: a gate nobody runs is a record, not a gate"
      unwired=1
    fi
  done
  (( unwired == 0 )) && ok "every milestone gate is wired into CI"
else
  fail "missing $CI_WORKFLOW"
fi

# --- AGENTS.md names scripts that exist ---------------------------------------
#
# The non-negotiables each credit a script now, which is only worth anything if
# the script is there. `M13` found rule 5 crediting `check-layering.sh`, which
# enforces a different rule, and rules 2, 3 and 7 crediting nothing at all while
# the sentence above them said all seven were enforced. A named script that does
# not exist is the same failure with less ambiguity. `M13.6`.
missing_script=0
while read -r script; do
  [[ -n "$script" ]] || continue
  if [[ ! -f "$script" ]]; then
    fail "AGENTS.md names $script, which does not exist"
    missing_script=1
  elif [[ ! -x "$script" ]]; then
    fail "AGENTS.md names $script, which is not executable"
    missing_script=1
  fi
done < <(grep -oE 'scripts/[a-z0-9-]+\.sh' AGENTS.md | sort -u)
(( missing_script == 0 )) && ok "every script AGENTS.md names exists and runs"

# --- scripts/README.md indexes every script -----------------------------------
#
# There are eighty-odd scripts here and forty-five of them are milestone gates,
# which is the shape that makes a directory unreadable: more than half the files
# are things nobody needs to read, and nothing says which half.
#
# The index is what fixes that, and an index is worth exactly its completeness.
# The gates are exempt as a group rather than listed, because listing
# forty-five frozen files is the problem restated.
INDEX="${PGPROX_SCRIPT_INDEX:-scripts/README.md}"

if [[ ! -f "$INDEX" ]]; then
  fail "$INDEX is missing, and eighty scripts with no index is where this started"
else
  unindexed=""
  indexed=0
  for script in scripts/*.sh scripts/*.py; do
    [[ -f "$script" ]] || continue
    name="$(basename "$script")"
    # `lib.sh` is the helper every other script sources rather than something
    # anybody runs, and it has its own section.
    [[ "$name" == "lib.sh" ]] && continue
    indexed=$((indexed + 1))
    grep -qF "\`$name\`" "$INDEX" || unindexed+=" $name"
  done

  if (( indexed == 0 )); then
    fail "no scripts found to index, so this check just passed on nothing"
  elif [[ -z "$unindexed" ]]; then
    ok "every script is in the index ($indexed)"
  else
    fail "these scripts exist and $INDEX does not name them:$unindexed"
    printf '       a script nobody can find is a script nobody runs\n'
  fi
fi

# --- and every gate is in the gates index -------------------------------------
#
# The same rule one directory down, and it earns its own check because the
# confusion there is different. `scripts/` was unreadable because nothing said
# which files mattered; `scripts/gates/` is confusing because forty-four gates
# cover fifty-six milestones and a missing filename looks like a missing gate.
#
# So the index names every gate and every milestone that deliberately has none.
# A gate added without a row leaves the next reader counting again.
GATE_INDEX="${PGPROX_GATE_INDEX:-scripts/gates/README.md}"

if [[ ! -f "$GATE_INDEX" ]]; then
  fail "$GATE_INDEX is missing, and a directory of forty-odd gates needs one"
else
  ungated=""
  gates=0
  for gate in scripts/gates/*.sh; do
    [[ -f "$gate" ]] || continue
    gates=$((gates + 1))
    grep -qF "\`$(basename "$gate")\`" "$GATE_INDEX" || ungated+=" $(basename "$gate")"
  done

  if (( gates == 0 )); then
    fail "no gates found, so this check just passed on nothing"
  elif [[ -z "$ungated" ]]; then
    ok "every gate is in the gates index ($gates)"
  else
    fail "these gates exist and $GATE_INDEX does not name them:$ungated"
  fi
fi

# --- AGENTS.md indexes every standard -----------------------------------------
#
# This used to check that the paths AGENTS.md links to exist. `check-links.sh`
# now does that for every Markdown file in the repository, and a second
# implementation of "does this link resolve" is the two-validators mistake this
# repo argues against everywhere else.
#
# What it checks instead is the thing that check cannot see. AGENTS.md says of
# itself that it is deliberately an index, and an index is worth exactly its
# completeness: a standard that exists and is named nowhere is a rule every
# session is expected to follow and no session is told about.
#
# `M48` is why this is a different check rather than an edited one. The old
# pattern was `\]\((standards|product|\.agents)/`, and moving those directories
# left it matching one link out of eighteen. It did not fail. It reported that
# every path AGENTS.md links to exists, having looked at one of them.
STANDARDS_DIR="${PGPROX_STANDARDS_DIR:-docs/internal/standards}"

if [[ ! -d "$STANDARDS_DIR" ]]; then
  fail "$STANDARDS_DIR is not there, and AGENTS.md sends every session to it"
else
  unindexed=""
  count=0
  for standard in "$STANDARDS_DIR"/*.md; do
    [[ -f "$standard" ]] || continue
    count=$((count + 1))
    grep -qF "($standard)" AGENTS.md || unindexed+=" $(basename "$standard")"
  done

  if (( count == 0 )); then
    fail "$STANDARDS_DIR holds no standards, so this check just passed on nothing"
  elif [[ -z "$unindexed" ]]; then
    ok "AGENTS.md indexes every standard ($count)"
  else
    fail "these standards exist and AGENTS.md names none of them:$unindexed"
    printf '       a rule every session must follow and no session is pointed at\n'
  fi
fi

# --- the licence is declared in three places and granted in one ---------------
#
# `Cargo.toml`, `docs/package.json` and the README each name a licence. None of
# them is one: an SPDX identifier is a label, and Apache-2.0 section 4(a)
# requires that anyone you distribute to receives a copy of the terms. For a
# while there were three labels and no copy, which also means GitHub renders the
# repository as unlicensed, because its detector reads the file.
#
# So: one canonical answer, and everything that names a licence names that one.
declared="$(sed -n 's/^license = "\(.*\)"$/\1/p' Cargo.toml | head -1)"

if [[ -z "$declared" ]]; then
  fail "the workspace manifest declares no license, so there is nothing to check against"
elif [[ ! -f LICENSE ]]; then
  fail "Cargo.toml declares $declared and there is no LICENSE file granting it"
  printf '       every crate inherits that label and no recipient gets the terms\n'
else
  # The identifier is `Apache-2.0` and the text says `Apache License`, so this
  # matches on the family rather than the string. It is looking for a licence
  # swap that left one of the two behind, not for a typo.
  family="${declared%%-*}"
  wrong=""
  grep -qi "$family" LICENSE || wrong+=" LICENSE"
  grep -qi "$declared" README.md || wrong+=" README.md"
  [[ -f docs/package.json ]] && { grep -q "\"license\": \"$declared\"" docs/package.json || wrong+=" docs/package.json"; }

  if [[ -z "$wrong" ]]; then
    ok "the licence is $declared everywhere that names one, and LICENSE grants it"
  else
    fail "Cargo.toml declares $declared and these disagree or are silent:$wrong"
  fi
fi

# --- one Rust pin, for CI and the sandbox ------------------------------------
#
# `M101.2`. `rust-toolchain.toml` is what CI and rustup build with, and
# `deploy/Dockerfile.test` is what tier 1 runs in on a developer machine. Two
# pins that drift apart are the unpinned CI this replaced: the same tree passing
# in one and failing in the other.
pinned="$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml 2>/dev/null | head -1)"
sandboxed="$(sed -n 's/^FROM rust:\([0-9.]*\)-.*$/\1/p' deploy/Dockerfile.test 2>/dev/null | head -1)"
if [[ -z "$pinned" ]]; then
  fail "rust-toolchain.toml names no channel, so CI builds on whatever stable is current"
elif [[ "$pinned" != "$sandboxed" ]]; then
  fail "rust-toolchain.toml pins $pinned and deploy/Dockerfile.test builds on ${sandboxed:-nothing it names}"
else
  ok "CI and the sandbox both build on Rust $pinned"
fi
# The release image too, both stages, and by name in its environment, so the
# binary that ships is built by the compiler CI tested.
stray=""
while read -r line; do
  [[ "$line" == "FROM rust:$pinned-"* || "$line" == "ENV RUSTUP_TOOLCHAIN=$pinned" ]] || stray+=" '$line'"
done < <(grep -E '^(FROM rust:|ENV RUSTUP_TOOLCHAIN=)' deploy/Dockerfile 2>/dev/null)
if [[ -n "$stray" ]]; then
  fail "deploy/Dockerfile does not build on the pinned Rust $pinned:$stray"
elif [[ -n "$pinned" ]]; then
  ok "deploy/Dockerfile builds on the pinned Rust $pinned"
fi

# --- the backlog's table of contents lists every milestone --------------------
#
# `M85.0`. 87 milestone headings and 9,000-odd lines is not a document read top
# to bottom looking for one of them, and grep only helps if you already know
# the task ID. The table of contents at the top is what fixes that, and like
# `M51`'s script index and `M12`'s gate index it is only worth what it lists:
# a heading added here with no matching line is the same defect wearing a
# document instead of a directory.
#
# The two non-milestone `## ` headings this file also carries, "Found after M7
# closed" and "Found after M8 closed", are deliberately not required here: they
# are reached by reading the section around them, not by jumping to them, and a
# rule that demanded every `## ` heading appear would have to explain why those
# two are not milestones every time someone read it.
BACKLOG="${PGPROX_BACKLOG:-docs/internal/product/backlog.md}"

if [[ -f "$BACKLOG" ]]; then
  toc="$(awk '/<!-- toc:start -->/ { f = 1 } f { print } /<!-- toc:end -->/ { exit }' "$BACKLOG")"
  if [[ -z "$toc" ]]; then
    fail "$BACKLOG has no <!-- toc:start --> ... <!-- toc:end --> block to check against its headings"
  else
    missing=""
    while read -r heading; do
      [[ -n "$heading" ]] || continue
      # The same slug GitHub renders: lowercase, strip anything that is not a
      # letter, digit, space or hyphen, then turn spaces into hyphens. An
      # apostrophe or a colon disappears rather than becoming a hyphen, which
      # is why "M31: the comments at M30's optimisation sites" slugs to
      # "m31-the-comments-at-m30s-optimisation-sites" and not "...m30-s...".
      slug="$(printf '%s' "$heading" | tr '[:upper:]' '[:lower:]' | sed -E "s/[^a-z0-9 -]//g" | sed -E 's/ +/-/g')"
      grep -qF "(#$slug)" <<<"$toc" || missing+=" $heading"
    done < <(grep -oE '^## M[-A-Za-z0-9]+:.*' "$BACKLOG" | sed -E 's/^## //')

    if [[ -n "$missing" ]]; then
      fail "these backlog headings have no line in the table of contents:$missing"
      printf '       a heading not in the index is a milestone nobody can jump to\n'
    else
      ok "the backlog's table of contents lists every milestone heading"
    fi
  fi
fi

finish
