# Run 2026-12-09: thread-per-core, and our own I/O loop instead of tokio

`M100`, a spike. `M95` found that pgprox pays about 1.5 context switches per
`pgbench -S` transaction against PgBouncer's 0.75. It blamed tokio's
multi-threaded scheduler, and ranked thread-per-core as the first thing left
to try. This run built two versions of thread-per-core and measured them
against `M95` (PR 3) and against PgBouncer. A sibling spike tried a patched
tokio.

The code is on branch `claude/project-thread-btclym` and is not meant to
merge as it stands. Everything is off unless `PGPROX_CORES` is set.

## What PgBouncer does

PgBouncer has no threads. `main.c` runs one libevent loop
(`event_base_loop(EVLOOP_ONCE)`, epoll underneath). In `sbuf.c` a readable
socket is read into that connection's buffer, packet headers are parsed in
place, and the bytes are sent to the paired socket from inside the same
callback. More cores means more processes: `so_reuseport = 1` lets N copies
listen on one port, each copy has its own pools (so `pool_size` applies per
process), and a cancel request that lands on the wrong process is forwarded
through `peer_id` peering.

## What was built

- **Arm A, `PGPROX_RUNTIME=tokio`.** One OS thread per core, each running a
  current-thread tokio runtime with its own `SO_REUSEPORT` listener and its
  own pool shard holding `1/N` of the per-pool size. A client and its
  upstream connections are driven by one thread for their whole life. The
  session code is unchanged. About 120 lines: `bin/pgprox/src/cores.rs`,
  `wiring::shard_pool`, and the hook in `run_with_peers`.
- **Arm B, `PGPROX_RUNTIME=own`.** The same layout, but each core runs
  `bin/pgprox/src/rt.rs` instead of tokio: an edge-triggered epoll reactor,
  a single-threaded executor with an eventfd for wakes from other threads,
  and a socket type that implements tokio's `AsyncRead` and `AsyncWrite`, so
  the session code is again unchanged. tokio stays only for timers: the loop
  enters a time-only current-thread runtime and ticks it once per turn. About
  470 lines, mostly `unsafe` syscalls. It does no TLS, dials upstream with a
  blocking connect, and has no fairness budget.

Admin, gossip, config reload, ticks and the sidecar client stay on the
multi-threaded runtime in both arms.

## Setup

One 4-vCPU cloud container, shared by `pgbench`, Postgres and the proxy.
Postgres 17 and PgBouncer (`edoburu/pgbouncer`, `deploy/compare/pgbouncer.ini`)
in Docker with host networking, so every proxy reaches Postgres over loopback
the same way. pgprox built `--release` and run natively with the mock sidecar,
plaintext, one node. `pgbench -S`, scale 1, `-j 4`, 15 seconds a run,
`PGSSLMODE=disable`. CPU per transaction is `utime` plus `stime` from
`/proc/<pid>/stat` over the run, divided by the transactions. Context
switches are summed over every thread's `/proc/<pid>/task/*/status`. Each
round runs every arm once, in order, and two rounds alternate. TPS moves by
10–20% between runs on this machine, so read the per-transaction numbers.

Arms:

| arm | what |
| --- | --- |
| `pr3-mt4` | PR 3 as it ships: tokio multi-threaded, 4 workers |
| `pr3-mt1` | PR 3 with `TOKIO_WORKER_THREADS=1` |
| `tokio-tpc1`, `tokio-tpc4` | arm A on 1 and 4 cores |
| `own-tpc1`, `own-tpc4` | arm B on 1 and 4 cores |
| `pgbouncer` | one PgBouncer process |
| `pgbouncer4` | four PgBouncer processes on one port, `so_reuseport = 1` |

## Results

CPU µs per transaction (user + system), and context switches per
transaction, as ranges over the two rounds.

10 clients:

| arm | simple | extended | cs per tx |
| --- | --- | --- | --- |
| `pr3-mt4` | 37.5–41.4 | 40.4–44.8 | 0.64–0.85 |
| `pr3-mt1` | 29.5–29.6 | 31.5–32.1 | 0.05–0.07 |
| `tokio-tpc1` | 26.6–30.5 | 28.6–31.3 | 0.08–0.10 |
| `own-tpc1` | 28.0–30.8 | 28.7–30.9 | 0.06–0.14 |
| `tokio-tpc4` | 43.3–47.6 | 42.8–51.7 | 1.41–1.47 |
| `own-tpc4` | 35.8–42.8 | 41.7–45.6 | 1.38–1.46 |
| `pgbouncer` | 20.0–26.0 | 23.2–26.1 | 0.23–0.35 |
| `pgbouncer4` | 29.8–34.3 | 34.2–34.4 | 1.51–1.67 |

100 clients:

| arm | simple | extended | TPS | cs per tx |
| --- | --- | --- | --- | --- |
| `pr3-mt4` | 35.5–41.6 | 40.2–49.2 | 24–34k | 0.49–0.62 |
| `pr3-mt1` | 33.9–40.1 | 37.0–38.9 | 16–21k | 0.21–0.26 |
| `tokio-tpc1` | 32.2–37.4 | 34.1–37.6 | 16–20k | 0.23–0.25 |
| `own-tpc1` | 33.3–35.8 | 36.8–37.7 | 16–19k | 0.26–0.32 |
| `tokio-tpc4` | 43.3–46.9 | 46.2–50.7 | 26–30k | 1.20–1.26 |
| `own-tpc4` | 40.3–48.7 | 43.4–45.9 | 27–32k | 1.20–1.32 |
| `pgbouncer` | 23.6–26.2 | 29.1–32.9 | 26–36k | 0.21–0.34 |
| `pgbouncer4` | 26.4–34.8 | 31.9–33.9 | 31–40k | 1.20–1.28 |

`perf record` on one core, extended protocol, 10 clients, share of the
proxy's samples:

| | `tokio-tpc1` | `own-tpc1` |
| --- | --- | --- |
| kernel | 70.0% | 72.5% |
| tokio runtime, `net` and `io` | 6.5% | 0.6% |
| `rt.rs` | 0.3% | 1.8% |
| tokio `sync` (the shutdown watches) | 1.2% | 1.2% |
| libc (malloc, memmove, `clock_gettime`) | 6.7% | 6.4% |
| pgprox and its other dependencies | 15.1% | 17.3% |

## What it shows

1. **Our own loop saves about 1 µs per transaction, which is less than the
   noise.** tokio's scheduler, reactor and socket layer are 6.5% of a
   single-core pgprox's samples; the hand-written loop that replaces them is
   2.4%. At about 30 µs per transaction that is a bit over 1 µs, and no end to
   end comparison here can see it. A current-thread tokio runtime is already
   as cheap as epoll and an executor written for this.
2. **The context switches come from threads that go idle, not from tokio.**
   Four PgBouncer processes pay 1.2–1.7 context switches per transaction, the
   same as four pgprox threads of either kind, and cost 26–34 µs against one
   PgBouncer's 20–26. One thread, of any kind, pays under 0.15. A thread
   serving a few clients runs out of work between round trips and sleeps in
   `epoll_wait`. A thread serving many does not. `M95`'s 1.5 switches per
   transaction were the same effect through tokio's work stealing, and tokio's
   multi-threaded runtime handles it better than four independent loops do
   (0.5–0.85 switches against 1.2–1.5), because it parks workers it does not
   need.
3. **At one thread the kernel time is already PgBouncer's.** 20–25 µs of
   system time in every single-thread arm, PgBouncer's included. The gap left
   is user space: 7–10 µs for pgprox against 2–3 for PgBouncer, and the
   profile puts it in pgprox's own code and allocations, not in the runtime.
4. **One pgprox thread saturates first.** At 100 clients one pgprox thread
   tops out at 16–20k TPS where one PgBouncer process reaches 26–36k. That is
   the same user-space cost, and it is why one worker is not a default.

## Effort

| | spike | to production |
| --- | --- | --- |
| Arm A, tokio per core | half a day, about 120 lines | an ADR for pool shards under the global cap; reaping, stats, drain and the observatory over every shard; shard balancing when one core's clients outnumber another's; the coverage gate. One to two weeks. |
| Arm B, own loop | a day, about 470 lines of `unsafe` | everything in arm A, plus TLS, a non-blocking connect, timers that do not lean on tokio, fairness budgets, cancellation safety and tests that reach the 95% gate in a crate whose point is syscalls. Several weeks, and an exception to the `unsafe` rule that the lints would have to carry. |

## Recommendation

Do not replace tokio. The loop written here buys about 1 µs per transaction,
and keeping it would mean owning TLS, timers and a reactor in `unsafe` code.

Do not adopt thread-per-core for CPU per transaction either. At four cores it
costs more per transaction than tokio's own work stealing, because each core
idles more, and PgBouncer pays the same price when it is scaled the same way.
Thread-per-core is worth revisiting for a different goal: throughput past one
core with less shared state, measured on a machine where the proxy has cores
to itself. That is a separate run.

Spend the next effort on the user-space work `M95` ranked second to fifth: one
SQL scan per statement instead of five, the shutdown watches re-registered on
every read, SipHash on `PoolKey`, the pool borrow, and the allocations and
clock reads that put libc at 6–7% of the profile. They are what separates a
single pgprox thread from a single PgBouncer, and they help every threading
model. For an operator who wants the lowest CPU at light load today,
`TOKIO_WORKER_THREADS` already works: one worker matched the best
thread-per-core arm here.

## Reproducing

The bench scripts are in the project files under `pgproxy-bench/tpc-spike/`:
`compose.yml` and `compose4.yml` bring up Postgres, one PgBouncer and four
PgBouncers with host networking, `run-proxy.sh` starts the mock sidecar and a
pgprox binary with the given environment, `measure.sh` runs one `pgbench` and
prints CPU and context switches per transaction, and `matrix.sh` runs every
arm.
