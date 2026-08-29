#!/usr/bin/env bash
# Run a command inside the test container, with a ceiling on what it can spend.
#
#   scripts/sandbox.sh scripts/check-coverage.sh pgprox-route
#   scripts/sandbox.sh cargo nextest run -p pgprox-pool
#   scripts/sandbox.sh --clean          # drop the build caches this created
#
# `check-crate.sh` and `check-coverage.sh` re-exec themselves through here on a
# developer machine, so on that path this is not something anybody types.
#
# # What it is for
#
# Not isolation from the code, which is this repository's own code. Isolation
# from what running it costs. `cargo` on this workspace is unbounded in memory
# and in temporary files, and both have taken a machine down here before:
# `M10.3` and `M14.11` each died with `No space left on device` after paying for
# a full build, because `cargo mutants` copies a 29 GB tree per worker into a
# `/tmp` that is a 23 GB tmpfs. A tmpfs is memory, so "runaway temporary files"
# and "runaway memory" are one failure with two names.
#
# In here a run gets a memory limit with swap disabled, a `/tmp` of its own that
# is bounded and thrown away, and a pid cap. Every one of those turns a hung
# machine into a container that dies and a shell prompt that comes back.
#
# # What it deliberately does not do
#
# It does not run in CI. A runner is already a disposable machine with its own
# limits and its own tools installed, so `CI` being set means this steps aside
# and the checks run directly, which is also what happens inside the container
# itself. `PGPROX_SANDBOX=0` is the same escape hatch by hand.
#
# It is not a gate and it changes no verdict. The same scripts run the same
# commands against the same tree; the only difference is what happens when one
# of them tries to spend more than the machine has.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

cd "$REPO_ROOT"

DOCKERFILE="deploy/Dockerfile.test"

# The image is tagged by the hash of the file that defines it, so editing the
# Dockerfile builds a new image on next use and editing nothing rebuilds
# nothing. The alternative, a `:latest` that a human remembers to rebuild, is a
# stale toolchain that fails a check for a reason nobody can see in the diff.
IMAGE_TAG="$(sha256sum "$DOCKERFILE" | cut -c1-12)"
IMAGE="pgprox-test:$IMAGE_TAG"

# Named volumes rather than directories in the worktree, for the build caches.
#
# They must not be the host's own `target/` and `target-coverage/`: the
# container's rustc is pinned by `deploy/Dockerfile.test` and the host's is
# whatever `rustup` last installed, and cargo rebuilds the world whenever the
# compiler under a target directory changes. Sharing one would mean every
# switch between a hand-run `cargo test` and a sandboxed check pays for a full
# rebuild, which is the cost that makes people turn a tool off.
#
# Volumes rather than a second pair of directories because disk that a runaway
# run filled should be removable with one command that does not go anywhere
# near the worktree. That is `--clean`.
CARGO_HOME_VOLUME="pgprox-sandbox-cargo-home"
TARGET_VOLUME="pgprox-sandbox-target"

# The ceilings. Run parameters rather than pass/fail thresholds: nothing here
# decides whether a check passes, only how much a check may spend before the
# kernel stops it, so unlike `COVERAGE_MIN` these are settable. A machine with
# 8 GB and a machine with 64 GB should not be arguing about one number.
#
# Three quarters of the machine, because a quarter has to be left for the
# editor, the browser and the agent session that started the run. The floor of
# 4 GB is below what a cold instrumented build of this workspace wants, and is
# there so that a machine reporting something absurd still gets a limit rather
# than a zero.
default_memory() {
  local kb=0
  if [[ -r /proc/meminfo ]]; then
    kb="$(awk '/^MemTotal:/ { print $2 }' /proc/meminfo)"
  fi
  local gib=$(( kb / 1024 / 1024 * 3 / 4 ))
  if (( gib < 4 )); then
    gib=4
  fi
  printf '%dg' "$gib"
}

MEMORY="${PGPROX_SANDBOX_MEMORY:-$(default_memory)}"
# Bounded, and small on purpose. Nothing in tier 1 writes anything large to
# `/tmp`: the temporary files these scripts make are log files of a few
# kilobytes. A run that needs more than this is the runaway this exists to
# catch, and it hits `ENOSPC` inside a container instead of eating the host's
# tmpfs, which is the host's memory.
TMPFS_SIZE="${PGPROX_SANDBOX_TMPFS:-2g}"
# A fork bomb, or a test that spawns without joining, stops at this many
# processes rather than at the machine's pid ceiling. `nextest` runs one process
# per test and `cargo` fans out per core, so the number is high; it is a
# backstop, not a budget.
PIDS="${PGPROX_SANDBOX_PIDS:-4096}"

usage() {
  sed -n '2,9p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

# --- the caches this created, removed -----------------------------------------
if [[ "${1:-}" == "--clean" ]]; then
  if ! have docker; then
    fail "no docker on PATH, so there is nothing here to clean"
    finish
  fi
  docker volume rm -f "$CARGO_HOME_VOLUME" "$TARGET_VOLUME" >/dev/null 2>&1 || true
  ok "removed the build cache volumes"
  # Every tag of the image, not just the current hash: the point of --clean is
  # to reclaim the disk, and the ones left behind by earlier Dockerfiles are
  # most of it.
  images="$(docker images --filter reference='pgprox-test' --format '{{.ID}}' | sort -u)"
  if [[ -n "$images" ]]; then
    # shellcheck disable=SC2086
    docker rmi -f $images >/dev/null 2>&1 || true
    ok "removed the test images"
  else
    skip "no test image to remove"
  fi
  finish
fi

if (( $# == 0 )) || [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  usage
  exit 0
fi

# --- fall back rather than block ----------------------------------------------
#
# This is a ceiling on a run, not a gate, so a machine without Docker must still
# be able to run every check in this repository. It says so loudly, because a
# containment measure that silently did not contain is worse than one that is
# not there: the next runaway would be a mystery rather than a known cost.
if ! have docker; then
  warn "no docker on PATH: running on the host, with no memory or /tmp ceiling"
  exec "$@"
fi
if ! docker info >/dev/null 2>&1; then
  warn "docker is installed but not reachable: running on the host, with no ceiling"
  exec "$@"
fi

# --- the image, built once per Dockerfile ------------------------------------
if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
  printf 'building %s from %s. Once per change to that file.\n' "$IMAGE" "$DOCKERFILE"
  # An empty build context, fed the Dockerfile on stdin. Nothing in it copies
  # from the repository, and the worktree here is 35 GB with its target
  # directories, so sending a context would be minutes of tar for zero bytes
  # used. `.dockerignore` excludes those, and this needs no exclusion at all.
  if ! docker build --tag "$IMAGE" - < "$DOCKERFILE"; then
    fail "could not build $IMAGE"
    finish
  fi

  # The images the previous Dockerfiles built, removed. Each is about 3 GB, and
  # tagging by content hash means one accumulates per edit to that file: a
  # script whose whole subject is bounded resource use should not quietly grow
  # a pile of them. `|| true` throughout, because an image another container is
  # still running is one Docker refuses to remove, and that refusal is correct
  # rather than a failure of this run.
  stale="$(docker images --filter reference='pgprox-test' --format '{{.Repository}}:{{.Tag}}' \
           | grep -v "^$IMAGE\$" || true)"
  if [[ -n "$stale" ]]; then
    # shellcheck disable=SC2086
    docker rmi $stale >/dev/null 2>&1 || true
    printf 'removed the image(s) an earlier %s built\n' "$DOCKERFILE"
  fi
fi

# --- the run ------------------------------------------------------------------
run_args=(
  --rm
  # `--init`, so that Ctrl-C reaches the process and a test that leaves a child
  # behind gets it reaped. Without it pid 1 is `cargo`, which does neither.
  --init
  # The caller's uid, so that everything written into the bind-mounted worktree
  # is owned by the caller. A root-owned file in a developer's own checkout is a
  # thing they then need sudo to delete.
  --user "$(id -u):$(id -g)"
  # `--memory-swap` equal to `--memory` is what turns swap off for the
  # container. Left at the default, a run that overshoots is not stopped, it is
  # swapped, and a machine thrashing on 12 GB of swap is the failure this is
  # meant to prevent rather than a milder version of it.
  --memory "$MEMORY"
  --memory-swap "$MEMORY"
  --pids-limit "$PIDS"
  --tmpfs "/tmp:rw,exec,mode=1777,size=$TMPFS_SIZE"
  # The worktree at the same absolute path it has on the host, so that a path in
  # a compiler diagnostic or a backtrace is one the developer can click.
  #
  # The worktree and nothing else. In a `git worktree` the `.git` here is a file
  # pointing at a directory outside the mount, so anything run in here that
  # wants git history will not find it. Nothing tier 1 runs does; a command that
  # does wants `PGPROX_SANDBOX=0`.
  --volume "$REPO_ROOT:$REPO_ROOT"
  --volume "$CARGO_HOME_VOLUME:/cargo-home"
  --volume "$TARGET_VOLUME:/cargo-target"
  --workdir "$REPO_ROOT"
  --env HOME=/cargo-home
  --env CARGO_HOME=/cargo-home
  --env CARGO_TARGET_DIR=/cargo-target/build
  # Named `target-coverage` inside the volume rather than anything shorter,
  # because `check-coverage.sh` excludes files matching `target-coverage` from
  # the report. A different name would quietly start counting build-script
  # output as covered lines.
  --env COVERAGE_TARGET_DIR=/cargo-target/target-coverage
  # What stops a re-exec loop. `lib.sh` reads it and runs directly.
  --env PGPROX_IN_SANDBOX=1
)

# stdin through, always; a tty only when there is one, so output keeps its
# colour interactively and stays clean in a pipe or a hook.
run_args+=(--interactive)
if [[ -t 1 ]]; then
  run_args+=(--tty)
fi

# The environment the checks read, carried in by name. Not the whole
# environment: that would carry a developer's `CARGO_TARGET_DIR` or `HOME` in
# and undo the three lines above.
while read -r name; do
  [[ -n "$name" ]] || continue
  case "$name" in
    # The sandbox's own knobs stay outside it.
    PGPROX_SANDBOX*|PGPROX_IN_SANDBOX) continue ;;
    PGPROX_*|MUTANTS_*|RUST_BACKTRACE|RUST_LOG|CARGO_TERM_COLOR)
      run_args+=(--env "$name") ;;
  esac
done < <(env | sed 's/=.*//')

exec docker run "${run_args[@]}" "$IMAGE" "$@"
