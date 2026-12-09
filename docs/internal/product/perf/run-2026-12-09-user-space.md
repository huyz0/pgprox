# Run 2026-12-09: the user-space work left after M104

`M102`. After `M104`, a closed-loop `pgbench -S` cost pgprox 12 to 15 µs of
user-space CPU per transaction against PgBouncer's 2 to 2.7, with kernel time
within a few µs of PgBouncer's. The tokio spikes (`M100`, and the
patched-runtime one before it) put the runtime's own share at about 2 µs, so
this run went after pgprox's own work, item by item down `M104.3`'s list after
the threading model.

## Setup

One 4-vCPU cloud container, everything native (no Docker): Postgres 16 and
PgBouncer from apt, PgBouncer with `deploy/compare/pgbouncer.ini`'s settings
on 127.0.0.1:6432. pgprox built `--release` against
`deploy/config/compare.yaml`'s document with the mock sidecar, plaintext, one
node. `pgbench -S`, scale 1, `-c 10 -j 4`, 15 s per measurement,
`PGSSLMODE=disable`.

CPU per transaction is `utime` and `stime` from `/proc/<pid>/stat` divided by
the transactions `pgbench` reported. The "before" binary is PR 3's tip
(`M104.3`), the "after" is `M102.5`, and every round alternates the arms in
the same window. Instructions are callgrind over the whole proxy process,
instrumentation switched on around 8,000 extended-protocol transactions after
a warm-up, one tokio worker, so every number includes tokio.

## Instructions per extended transaction

| after | Ir per transaction | what changed |
| --- | --- | --- |
| `M104.3` | about 48,300 | |
| `M102.0` | about 37,200 | one lex per statement instead of five |
| `M102.1` | about 34,500 | nothing rebuilt on acquire for a connection that matches |
| `M102.2` | about 33,100 | the stop signals polled only when a read waits |
| `M102.3` | about 32,300 | `ConnId` maps on `IssuedIds` |
| `M102.4` | about 29,800 | a warm connection borrowed in one locked lookup |
| `M102.5` | about 28,900 | two allocations a transaction instead of six |

## End to end, 3 rounds

µs of CPU per transaction, range over the rounds.

| arm | protocol | total | user | system | TPS |
| --- | --- | --- | --- | --- | --- |
| before, 4 workers | simple | 32.7 to 33.9 | 11.5 to 12.9 | 20.7 to 21.2 | 33,400 to 34,700 |
| after, 4 workers | simple | 27.6 to 27.9 | 8.0 to 8.2 | 19.7 to 19.9 | 37,600 to 38,800 |
| before, 4 workers | extended | 34.9 to 36.2 | 14.0 to 14.9 | 20.6 to 21.7 | 30,700 to 31,500 |
| after, 4 workers | extended | 28.7 to 29.0 | 9.4 to 9.7 | 18.9 to 19.4 | 34,600 to 35,800 |
| before, 1 worker | simple | 28.5 to 30.5 | 8.8 to 9.6 | 19.7 to 21.2 | |
| after, 1 worker | simple | 26.0 to 27.9 | 6.4 to 6.9 | 19.6 to 21.0 | |
| before, 1 worker | extended | 31.6 to 33.6 | 11.6 to 12.5 | 19.9 to 21.1 | |
| after, 1 worker | extended | 27.3 to 29.8 | 8.0 to 8.7 | 19.0 to 21.1 | |
| PgBouncer | simple | 20.4 to 21.7 | 2.0 to 2.1 | 18.3 to 19.5 | 27,500 to 31,300 |
| PgBouncer | extended | 20.3 to 21.2 | 2.5 to 2.7 | 17.8 to 18.5 | 27,900 to 28,100 |

User-space CPU per transaction fell by about a third in both protocols, and
pgprox now serves more transactions a second than PgBouncer on this machine
with four workers. The gap in total CPU went from about 12 to 15 µs to about
7 to 8.

## What was done, and why it was safe

- **One lex** (`M102.0`). The classifier runs over a `Scanner` that records
  `Facts`: whether any statement leads with a word the parameter memories act
  on, and whether any could pin. The pin rule and both memories skip when the
  facts say so. Every flag errs toward running the reader, and a test runs
  50,000 generated statements through the pin rule, both memories and
  `deallocates_everything` and fails if any of them would act where the facts
  said it could not.
- **Nothing rebuilt on acquire** (`M102.1`). `resume::carries` compares in
  place; checked against an empty replay on every combination of a small
  vocabulary. The unnamed statement's hash is read from its global name.
- **Stop signals** (`M102.2`). `select!` is biased toward the read; the same
  three signals are checked by atomic load at every frame boundary, so a
  client that never pauses is still stopped.
- **`ConnId` hasher** (`M102.3`). Both maps hold keys this node drew from its
  own entropy, which is `pgprox_core::hash`'s condition.
- **Pool** (`M102.4`). `LivePool::take_warm` is synchronous: as an `async fn`
  it took the session future from 5,240 bytes to 5,696, over the ceiling.
- **Allocations** (`M102.5`). No `Backend` clone (a password `String`), no box
  for a `resume` or `release` that has nothing to do, no clone of a name
  nobody reads.

## What is left, ranked

1. **`PoolKey` hashing**, about 1,500 instructions a transaction across four
   lookups. Kept on `SipHash` deliberately: the key holds the database and
   role a grant resolved to, and `pgprox_core::hash` keeps peer-influenced
   keys keyed. Hashing it once per session (a cached keyed hash inside the
   key) would keep the rule and remove most of it, but changes a
   `pgprox-core` DTO and wants an ADR.
2. **The classifier's own lex**, about 2,300 instructions for pgbench's
   statement. It is now the only lex, and `M104.3` already judged SIMD not
   worth it here.
3. **The relay loop's frame machinery**: `read_header`, `fill`,
   `append_body`, `forward_header` and `stream_body` together are about
   5,000 instructions a transaction across both sockets.
4. **The cache probe** on a node with no cache configured for the tenant,
   about 500.
5. **Upstream SCRAM** per new connection, unchanged from `M104.3`'s list.
