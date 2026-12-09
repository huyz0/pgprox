# Run 2026-12-09: where the rest of the PgBouncer gap goes

`M104`. After `M94.1`, a closed-loop `pgbench -S` cost pgprox 43 to 55 µs of
CPU per transaction against PgBouncer's 21 to 26. This run measured where
that time goes, fixed the three things that measurement pointed at, and ranks
what is left.

## Setup

One 4-vCPU cloud container. Postgres 17 (`postgres:17-alpine`, the e2e
`init.sh`) and PgBouncer (`edoburu/pgbouncer`, `deploy/compare/pgbouncer.ini`)
in Docker on published ports. pgprox built `--release` and run natively
against `deploy/config/compare.yaml` with the mock sidecar, plaintext, one
node. `pgbench -S`, scale 1, `-c 10 -j 4`, `PGSSLMODE=disable`.

CPU per transaction is the proxy process's `task-clock` from `perf stat`, or
`utime` and `stime` from `/proc/<pid>/stat`, divided by the transactions
`pgbench` reported. Syscalls are `strace -c -f` over 20,000 transactions.
Instruction counts are `callgrind`, through `scripts/bench.sh` for the hot-path
benchmarks and with `--toggle-collect` on the relay loop for whole
transactions.

The machine is shared by `pgbench`, Postgres and the proxy, so absolute TPS
moves by 10 to 20% between runs. Every comparison below alternates the two
binaries in the same window, and the per-transaction CPU and syscall counts
are the numbers to read.

## What the profile showed

`perf record` on pgprox put 69% of its samples in the kernel and 24% in
pgprox itself. `strace` showed why:

| per transaction | pgprox simple | pgprox extended | PgBouncer |
| --- | --- | --- | --- |
| `sendto` | 4.0 | 6.2 | 1.9 |
| `recvfrom` | 2.0 | 1.6 | 1.9 |

The answer to a `SELECT` arrives from Postgres in one segment and left pgprox
as three writes, a `RowDescription`, the `DataRow`, then `CommandComplete`
with `ReadyForQuery`, because `stream_body` flushed every chunk. A driver's
`Parse`, `Bind`, `Describe`, `Execute` and `Sync` arrive in one segment and
left as five, because `send_upstream` flushed each frame. On loopback each
write is a trip through the TCP stack and a wakeup of whoever reads it.

The second cost is the scheduler. Re-running with `TOKIO_WORKER_THREADS`:

| workers | CPU µs per tx, simple | extended | context switches per tx |
| --- | --- | --- | --- |
| 4 (default) | 40.5 to 43.4 | 47.7 to 48.1 | 1.45 to 1.55 |
| 2 | 30.7 to 35.9 | 41.1 to 42.7 | 0.99 to 1.09 |
| 1 | 27.0 to 28.8 | 30.8 to 30.9 | 0.61 to 0.71 |
| PgBouncer | 21 to 26 | 21 to 24 | 0.70 to 0.83 |

(These are with `M104.0` applied.) tokio's multi-threaded scheduler wakes an
idle worker to steal whenever it queues a task, so on a machine that is not
saturated most transactions pay a futex wake and a context switch that
PgBouncer's single epoll loop never does.

With one worker, splitting user from system time isolates the third cost:

| one worker, µs per tx | user | system |
| --- | --- | --- |
| pgprox before, extended | 13.0 to 13.2 | 30.9 to 35.0 |
| pgprox after, extended | 10.0 to 10.9 | 19.5 to 20.4 |
| pgprox after, simple | 8.7 | 16.5 |
| PgBouncer, extended | 2.0 to 2.3 | 17.9 to 19.7 |
| PgBouncer, simple | 2.1 to 2.5 | 20.4 to 21.5 |

After the fixes pgprox's system time is PgBouncer's. What remains is user
space: about 8 µs per transaction against 2.

## What was fixed

`M104.0`, writes. A body that has already been read is queued behind what
precedes it and leaves with it; a read that may wait on the socket sends what
is queued first; nothing streamed queues past one slab buffer; and a frame in
the middle of an extended sequence waits for the next one only when that frame
is already buffered. `pgbench` sends dropped to 2.0 per transaction in both
protocols.

`M104.1`, the lexer. It decoded a `char` before every token, ended words with
three range checks per byte, and stepped over each space through a trimmed
`&str` and a second pass. It now decides on bytes, ends a word at a table
lookup, and skips trivia with one compare when there is none. The char-wise
lexer stays in the tests as the specification and agrees on 20,000 generated
statements. A `$1` placeholder also searched the rest of the statement for
the next `$`, so a bulk `INSERT` with n placeholders scanned its text n times;
it is now recognised from one byte.

`M104.2`, repeated work. `statements` skips the lex for text with no `;` byte;
re-preparing the same statement under the same name no longer rehashes,
reformats and copies it; and a frame `map_statement_name` does not rename is
borrowed instead of copied.

| instructions | before | after |
| --- | --- | --- |
| `pgprox-route::route_point_select` | 4,093 | 2,467 |
| `pgprox-route::route_update` | 4,418 | 2,510 |
| `pgprox-route::route_begin` | 1,411 | 947 |
| `pgprox-pool::reparse_unnamed` | 3,142 | 414 |
| relay loop, one extended `pgbench` transaction | about 49,800 | about 45,500 |

End to end, 4 workers, alternating binaries in one window:

| CPU µs per tx | before | after |
| --- | --- | --- |
| simple | 49.5 to 51.2 | 41.9 to 45.0 |
| extended | 72.0 to 80.9 | 53.6 to 60.5 |

## What did not need SIMD or unsafe

Nothing. No single loop is hot enough. The largest scan after `M104.1` is the
lexer at about 2,500 instructions for a point `SELECT`, roughly 5% of a
transaction's user-space work, and a vector word scanner would save a few
hundred of those. The time is in system calls, wakeups and work done more
than once, and none of those get cheaper with wider registers.

## What is left, ranked

1. **The threading model**, about 15 µs per transaction in this run. The
   immediate knob already exists: `TOKIO_WORKER_THREADS` is read by
   `Runtime::new()`, and one worker per proxy process matched PgBouncer's
   kernel time here. The real fix is thread-per-core: one current-thread
   runtime per core, `SO_REUSEPORT` listeners, and pool shards per core so a
   session's upstream I/O is driven by its own thread. The shards have to
   share the global cap, so this needs an ADR before code.
2. **One SQL scan per statement instead of five.** The pin scanner
   (`statements`, then `statement_words`, which allocates a `String` per
   word), `SessionParams::observe_statement`, `observe_on_connection`,
   `observe_statement` for `DISCARD` and the classifier each lex the same
   text. About 12,000 instructions per transaction between them.
3. **The drain and shed watches are registered on every client read.** Three
   `watch` subscriptions plus a `Notify` registration and removal per read,
   about 5,300 instructions, on cache lines every session shares. Keeping the
   registrations alive across reads does not fit the session future's
   5,376-byte ceiling (it is at 5,240), so it needs a design rather than a
   patch.
4. **SipHash on internal maps.** `PoolKey` lookups and the statement maps
   spend about 5,400 instructions per transaction hashing. `PoolKey` is not
   client-controlled and could use a faster hasher; the statement-name maps
   are, and should keep a keyed one.
5. **Pool borrow**, about 4,700 instructions per transaction.
6. **Upstream SCRAM.** Each new upstream connection runs PBKDF2 at 4,096
   iterations, about 20 million instructions. Not steady state, but it is
   what a connection storm pays per connection; caching the derived keys per
   salt, as PgBouncer does, would remove it.
