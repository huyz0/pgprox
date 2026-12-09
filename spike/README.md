# Spike: patched tokio scheduler wakeups

Not for merge. Write-up: `docs/internal/product/perf/spike-2026-12-09-tokio-wakeups.md`.

- `tokio-wakeups.patch` against tokio 1.53.1, env-switchable (`TOKIO_SPIKE` bits).
- `apply-tokio-patch.sh` vendors and patches tokio into `spike/tokio` (ignored) and adds `[patch.crates-io]`.
- `bench/` the native Postgres/PgBouncer/pgprox bench, alternating arms; raw and summarised results.
