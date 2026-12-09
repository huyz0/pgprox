#!/usr/bin/env bash
# SPIKE ONLY. Vendors tokio 1.53.1 into spike/tokio, applies the wakeup patch,
# and points the workspace at it with [patch.crates-io]. Undo with
# `git checkout Cargo.toml && rm -rf spike/tokio`.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo fetch >/dev/null
src=$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/tokio-1.53.1 | head -1)
rm -rf spike/tokio && cp -r "$src" spike/tokio
patch -d spike/tokio -p1 < spike/tokio-wakeups.patch
grep -q 'path = "spike/tokio"' Cargo.toml || printf '\n[patch.crates-io]\ntokio = { path = "spike/tokio" }\n' >> Cargo.toml
echo "patched; build with: cargo build --release -p pgprox"
