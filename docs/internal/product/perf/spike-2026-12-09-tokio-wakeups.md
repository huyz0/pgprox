# Spike 2026-12-09: does a patched tokio close the PgBouncer gap?

Spike, not a milestone. Branch `claude/project-thread-k4zz92`, on top of PR 3
(`M95.0` to `M95.3`). Nothing here is meant to merge. The question: `M95.3`
ranked "tokio waking idle workers" first among what is left, at about 15 µs
per transaction. Can a patched or forked tokio, or tokio's own knobs, take
that back without moving to thread-per-core?

**Answer: no, not enough to be worth a fork.** The best patch saves about
4 µs per transaction at 10 clients (12 to 13%), nothing at 100 clients, and it
works by removing a liveness guarantee from the scheduler. On this box the
kernel time is already within 1 to 3 µs of PgBouncer's. The gap is user space
in pgprox itself.

## Setup

One 4-vCPU cloud container (kernel 6.18). Docker Hub was rate limiting, so
Postgres 16 and PgBouncer 1.22 ran natively from apt, which also takes
`docker-proxy` out of the loopback path. pgprox and `mock_sidecar` native,
plaintext, one node, `spike/bench/pgprox.yaml` (the `compare.yaml` cap of 60).
`pgbench -S`, scale 1, `-j 4`, 10 s per cell, `-c 10` and `-c 100`, simple and
extended.

CPU per transaction is `utime + stime` of the proxy process from
`/proc/<pid>/stat`, over the transactions `pgbench` reported. Context switches
are voluntary plus involuntary, summed over `/proc/<pid>/task/*/status`. Every
arm, PgBouncer included, ran once per round, three rounds alternating, so
drift lands on all arms equally. `spike/bench/run.sh` is the whole run;
`sweep-raw.txt` has every cell and `sweep-summary.txt` the medians.

Absolute numbers are lower than `M95.3`'s (stock extended is 32 µs here, 54
to 61 there) because nothing goes through Docker's port forwarding. The
differences between arms are the result.

## The patch

`spike/tokio-wakeups.patch` against tokio 1.53.1, applied by
`spike/apply-tokio-patch.sh` through `[patch.crates-io]`. One binary, arms
chosen by environment so they can alternate without rebuilding. The
multi-threaded scheduler wakes a parked worker in four places, and
`TOKIO_SPIKE` turns each off:

| bit | what it suppresses |
| --- | --- |
| 1 | after a park, waking another worker when the local queue holds more than one task; now only at `TOKIO_SPIKE_THRESHOLD` (4) |
| 2 | waking a worker because a new task displaced one from the LIFO slot |
| 4 | the last searching worker waking another when it finds work |
| 8 | every local wakeup (an upper bound, not a candidate: it can starve) |
| 16 | the LIFO slot itself (the unstable `disable_lifo_slot`) |

`TOKIO_SPIKE_GQI` and `TOKIO_SPIKE_EVI` override `global_queue_interval` and
`event_interval`; they were not swept, because nothing in the profile pointed
at queue fairness or driver polling frequency.

## Results

Medians of three rounds. CPU column gives min to max, then the median.

**Extended protocol, 10 clients**

| arm | TPS | CPU µs/tx | user | sys | cs/tx |
| --- | --- | --- | --- | --- | --- |
| stock (4 workers) | 34,491 | 32.1 to 32.6 (32.1) | 13.5 | 18.9 | 0.61 |
| stock, 2 workers | 36,799 | 29.2 to 30.2 (30.0) | 13.0 | 16.6 | 0.42 |
| stock, 1 worker | 27,160 | 28.1 to 30.7 (30.2) | 11.5 | 18.5 | 0.17 |
| patched, all off | 34,032 | 31.9 to 33.2 (32.7) | 13.8 | 18.6 | 0.64 |
| bit 1, threshold 4 | 32,967 | 32.1 to 34.4 (32.2) | 13.7 | 18.5 | 0.59 |
| bit 2, LIFO | 34,540 | 31.6 to 32.7 (31.8) | 13.8 | 18.5 | 0.64 |
| bit 4, search chain | 34,122 | 28.2 to 30.1 (29.4) | 11.7 | 17.4 | 0.25 |
| bits 1+2+4 | 35,139 | 27.6 to 28.2 (28.0) | 11.3 | 16.8 | 0.20 |
| bit 8, no local wakes | 26,957 | 28.5 to 32.5 (30.4) | 11.2 | 19.3 | 0.16 |
| bit 16, no LIFO | 33,928 | 32.2 to 33.2 (32.6) | 13.6 | 19.0 | 0.57 |
| PgBouncer | 32,759 | 18.3 to 19.3 (19.2) | 2.5 | 16.4 | 0.42 |

**Simple protocol, 10 clients**

| arm | TPS | CPU µs/tx | user | sys | cs/tx |
| --- | --- | --- | --- | --- | --- |
| stock | 37,860 | 29.2 to 30.4 (30.0) | 11.1 | 18.7 | 0.60 |
| stock, 2 workers | 40,551 | 27.4 to 28.3 (27.4) | 11.0 | 16.5 | 0.40 |
| stock, 1 worker | 27,579 | 25.4 to 30.3 (30.0) | 9.8 | 20.2 | 0.15 |
| bits 1+2+4 | 37,783 | 25.5 to 26.5 (26.2) | 9.3 | 16.9 | 0.19 |
| PgBouncer | 36,138 | 18.7 to 19.4 (18.9) | 1.8 | 17.1 | 0.32 |

**100 clients** (the box is saturated; every worker has work)

| arm | extended CPU µs/tx | simple CPU µs/tx | extended TPS |
| --- | --- | --- | --- |
| stock | 33.8 | 28.8 | 34,666 |
| stock, 1 worker | 34.0 | 31.6 | 21,244 |
| bits 1+2+4 | 31.7 | 28.5 | 36,601 |
| bit 8 | 34.8 | 31.8 | 21,225 |
| PgBouncer | 18.6 | 17.2 | 30,328 |

What the numbers say:

1. **Bit 4 is the only switch that matters.** "The last searcher wakes
   another worker" is the chain reaction: one worker wakes to steal, finds
   the task, and wakes the next in case there is more. Turning it off cuts
   context switches from 0.61 to 0.25 per transaction. Bits 1 and 2 alone do
   nothing measurable, and add about 1 µs on top of bit 4.
2. **Fewer context switches buy less CPU than expected.** A two-thirds cut in
   context switches is 4 µs of CPU. Half of it is user time: a worker that is
   not woken does not run a steal loop.
3. **Under load it is worth nothing.** At 100 clients every worker is busy,
   no one parks, and every arm sits at the same CPU and context switch count.
4. **Starving the scheduler costs throughput.** Bit 8 and one worker reach the
   lowest context switch counts and lose 20 to 40% of TPS, because work queued
   behind a busy worker waits. Bits 1+2+4 keep TPS, but only because bit 4
   still leaves the first wakeup in place. That first wakeup plus the chain is
   what tokio uses to guarantee a runnable task finds a worker; the patch
   makes "a queued task waits until its worker or a timer gets to it" a real
   outcome under bursty load.
5. **Two workers gets half the win with no fork.** `TOKIO_WORKER_THREADS=2`
   saves about 2 µs at 10 clients, at the cost of throughput at 100 clients
   (31,500 vs 34,666 extended).

## Where the rest goes

`perf record -g` at 4,999 Hz on stock and on bits 1+2+4, extended, 10
clients, 10 s each:

| share of proxy CPU | stock | bits 1+2+4 |
| --- | --- | --- |
| kernel | 60.5% | 59.9% |
| pgprox crates | 20.3% | 20.7% |
| tokio (scheduler, I/O driver, `sync`) | 6.1% | 5.7% |
| malloc, free, memmove, memcmp | 5.3% | 5.5% |
| other (vDSO clock, std, hashing) | 7.8% | 8.1% |

At 32 µs per transaction that is about 19 µs of kernel, 6.5 µs of pgprox,
2 µs of tokio and 1.7 µs of allocation. PgBouncer's whole user time is 2 to
4 µs and its kernel time 15 to 17. So:

- Kernel: 1 to 3 µs over PgBouncer. A third of the proxy's kernel samples are
  `sock_def_readable`, waking whoever reads the other end of the socket, which
  PgBouncer pays the same way.
- tokio's own user code: 2 µs. A perfect runtime takes back at most that,
  plus the 2 µs of wakeups above.
- pgprox: 6.5 µs plus allocation. The top entries are the ones `M95.3` already
  ranked: the relay loop, the lexer (`Lexer::next`, `skip_trivia`, run by five
  separate scans), `Shutdown::waited` and `Notify` registration on every read
  (about 2.5% together), `clock_gettime` at 1.5% to 1.7%, SipHash, the query
  cache lookup and the pool borrow.

This agrees with the sibling custom-runtime spike, which found a current-thread
tokio runtime and its own epoll loop within noise of each other, and four
`SO_REUSEPORT` PgBouncer processes paying the same context switches as four
pgprox threads.

## Recommendation

1. **Do not fork or patch tokio.** About 4 µs at light load, nothing at high
   load, a scheduler liveness property given up, and a fork to rebase on every
   tokio release. If the light-load win matters, raise bit 4 upstream as an
   opt-in builder setting rather than carrying it.
2. **Leave the worker count at the default.** One or two workers on a 4-vCPU
   box trades 2 µs for 10 to 40% of throughput under load. Operators who run
   one pgprox per core can already set `TOKIO_WORKER_THREADS`.
3. **Spend the next effort on pgprox's user space**, which is where the
   remaining 8 µs over PgBouncer is: `M95.3` items 2 to 4 (one SQL scan per
   statement, the per-read shutdown registrations, a non-keyed hasher for
   `PoolKey`), plus the per-operation clock read.
4. **Thread-per-core stays an ADR question about scaling, not about this
   gap.** Both spikes show it does not lower CPU per transaction by itself.
