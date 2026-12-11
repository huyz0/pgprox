#!/usr/bin/env bash
# Miri over the crates that hold unsafe. `M27.1`.
#
#   scripts/miri.sh
#
# The verification duty the unsafe policy takes on. An `unsafe` block's argument
# for why it is sound is a comment, and Miri is the only thing in this project
# that can disagree with one.
#
# # Why a list rather than the workspace
#
# Miri interprets rather than executes and refuses anything that opens a socket
# or spawns a process, which most of this workspace's tests do. So this names
# the crates that actually hold unsafe, and `scripts/check-unsafe.sh` is what
# stops the list going stale: a crate that grows an `unsafe` block and is not
# named in the Miri job fails the pre-commit gate.
#
# The Linux shared-library fixture covers the platform loader. Miri runs
# its pure Rust reply validation.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

cd "$REPO_ROOT"

echo "=== MIRI: the crates that hold unsafe ==="
echo

require_tool cargo || finish

if cargo +nightly miri test -p pgprox --lib resolver::native::tests::validates_native_reply_before_decoding; then
  ok "miri (native resolver reply validation)"
else
  fail "miri (native resolver reply validation)"
fi

finish
