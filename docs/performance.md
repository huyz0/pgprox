---
title: Performance
description: "What has been measured, on what hardware, and what the numbers do not say."
---

The numbers pgprox has actually produced: memory at 100,000 connections, added
latency, what one connection costs, how it stands against PgBouncer, PgCat and
PG Proxy, and what pinning and the query cache are each worth.

Every figure here comes from a run document in
[`docs/internal/product/perf/`](internal/product/perf/). Most were taken on one
20-core developer machine with everything in containers. The comparison with
other poolers was taken on a 4-vCPU cloud VM with everything native and each
pooler pinned to one core. Neither is production hardware, and that caveat
applies to all of it.

## Against the targets

The three the project set out to hit. Two are numbers and one is a property, and
the property is the one with no acceptable margin.

| Target | Measured | |
| --- | --- | --- |
| Under 500 MB at 100,000 connections | **546 MB** | 9% over |
| Added p99 under 1ms | **348µs at p50, 4,300µs at p99**, at 1,000 connections | p50 inside, p99 four times over |
| Upstream cap held | Held, across three nodes | Asserted by the end-to-end suite |

The memory figure is 100,000 connections held open and mostly quiet, which is
the design point: a long tail of tenants whose connections exist and rarely do
anything. 5,726 bytes each, flat from the moment the ramp finished, no leak and
no churn.

The latency figure is 1,000 connections, not 100,000, and it is loopback. There
is no network between the client, the proxy and the database, so the added
latency is a floor rather than a measurement. A real deployment adds a network
hop and this number does not predict it.

## What one connection costs

| | |
| --- | --- |
| Idle, resident | 5,726 bytes |
| Session state alive across awaits | 5,048 bytes |
| Buffers while active | Borrowed from a pool, 16 KiB, returned when quiet |
| CPU while active | ~2ms per connection per second |

That CPU figure is the binding constraint rather than memory. One core holds
about 500 active connections, near enough regardless of what each asks for. Two
runs at the same statement rate and four times apart in connection count gave
2.02ms and 2.23ms.

The pair is the useful part: 100,000 idle connections cost 546 MB and almost no
CPU, while 2,000 active ones cost five cores. The 100k target is reachable for
connections that are mostly idle and is a different question for connections
that are mostly busy.

## Against other poolers

pgprox, PgBouncer 1.26.1, PgCat 1.3.0 and Datadog's PG Proxy, each pinned to
one core of the same box, three interleaved rounds, pgprox at `main` after
`M110`. Full method, every table and the caveats in
[`run-2026-12-09-head-to-head-m110.md`](internal/product/perf/run-2026-12-09-head-to-head-m110.md)
(the run before `M109` and `M110` is
[`run-2026-12-09-head-to-head.md`](internal/product/perf/run-2026-12-09-head-to-head.md));
[Compared with other poolers](comparison.md) puts the features beside the
numbers. The box ran quicker on the second day, so compare arms within a run,
not across runs.

**CPU per transaction, read-only flood** (`pgbench -S`, µs, user + kernel,
range across the three protocols at 10 and 100 clients):

| | CPU per transaction | of which user space |
| --- | --- | --- |
| PgBouncer | **14.6 to 22.2** | 1.4 to 2.7 |
| pgprox, TCP to Postgres | 18.5 to 23.9 | 3.3 to 5.9 |
| PgCat | 24.7 to 42.6 | 7.8 to 14.7 |
| PG Proxy, `reset_mode: off` | 33.4 to 41.6 | 14.0 to 20.2 |
| PG Proxy, `reset_mode: always` | 43.1 to 56.9 | 16.6 to 26.3 |

With pgprox and PgBouncer both pointed at Postgres's Unix socket instead of
TCP, pgprox spent 17.0 to 20.7 µs and PgBouncer 12.3 to 19.0. The socket saves
each of them 1 to 3.5 µs.

**Paced load** (the reference workload, 200 connections against a cap of 60,
medians of three rounds):

| | p50 | p99 | errors | upstream held, peak | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox | 0.63 ms | **182 ms** | 0 | 35 to 60 | 11.1 MB | 151 µs |
| pgprox, Unix socket | 0.78 ms | **169 ms** | 0 | 34 to 60 | 10.8 MB | 151 µs |
| PgBouncer | 0.84 ms | 265 ms | 0 | 41 to 60 | 10.1 MB | 136 µs |
| PgBouncer, Unix socket | **0.60 ms** | 258 ms | 0 | 51 to 60 | 10.1 MB | **116 µs** |
| PgCat | 1.0 ms | 191 ms | 0 | 56 to 60 | 23.6 MB | 178 µs |
| PG Proxy, reset off | 0.90 ms | 272 ms | 56 | 60 | 47.8 MB | 270 µs |
| PG Proxy, reset always | 1.4 ms | 209 ms | 88 | 60 | 47.6 MB | 303 µs |

Throughput is about the same in every arm, within 2%, because that workload
is bound by the database. p50 moved between rounds by up to 3.6 times, so read
the p50 column as a tie between pgprox and PgBouncer. The logins in that window
are not the same work in every arm: PgBouncer's clients used SCRAM, PgCat's
md5, PG Proxy's none, and pgprox's token lookup is in the sidecar, outside its
CPU.

**Memory per idle connection**, 5,000 held open:

| | |
| --- | --- |
| PgBouncer | **1,168 bytes** |
| pgprox | 8,554 bytes |
| PG Proxy, `reset_mode: off` and `always` | 23,877 and 24,248 bytes |
| PgCat | 33,966 bytes |

**PgBouncer is the leanest pooler**, on CPU and much more on memory, and it is
the right choice for one database with static roles.

**pgprox is within 5 to 27% of PgBouncer's CPU per transaction over TCP**,
1.0 to 4.3 µs, and the difference is almost all user space: 1.9 to 3.2 µs,
down from 3.0 to 5.4 in the run before `M109` and `M110`. `M102` to `M110`
were that user space; the `M102` run, in a different setup, measured 12 to
15 µs of it before they started.

**pgprox uses well under PgCat's and PG Proxy's CPU** in every protocol, 46 to
61% of PG Proxy's, and a quarter of PgCat's memory per connection and about
36% of PG Proxy's.

**pgprox now reaches the whole cap of 60.** The earlier run had it holding 51
upstream connections where the others used 60. That was not reuse: it was a
per-pool ceiling of 50 plus the primary's demotion probe, and `M109` removed
the ceiling; on a run the database bounds it was worth 20% of throughput
([the run](internal/product/perf/run-2026-12-09-static-target.md)).

**Under ten times the load**, 2,000 connections against the same cap, pgprox
and PgBouncer queued and served everyone with no errors. PgCat failed 26,015
requests with `AllServersDown` and PG Proxy over 3,000, with the server end
closing.

None of this measures what pgprox exists for, which is a cap held across
nodes. The comparison points one arm at one process, so the coordination cost
is unmeasured and so is its benefit.

## What pinning costs

Transaction pooling degrades toward session pooling as sessions pin. Four arms
at rising pin rates, 150 clients each:

| Pinned sessions | Transactions against the unpinned arm |
| --- | --- |
| 0 | baseline |
| 60 | -9.5% |
| 60, heavier | -38.8% |
| 71 | -47.1% |

Every error in those arms was `53300 too many connections`, which is the cap
converting into refusals as the pool runs out of movable connections. Auto-pin
is a correctness feature that buys a working application, not free
multiplexing. The difference from a pooler without it is that pgprox tells you,
through `pgprox_pin_total{reason}`.

## What the query cache is worth

About 7% of median latency and of CPU per statement on the reference workload,
and 4% more transactions at saturation. It does not move the p99, because the
tail is the pool lock rather than the database.

It is off by default and off per tenant unless that tenant opts in. See
[`run-2026-07-29-cache.md`](internal/product/perf/run-2026-07-29-cache.md).

## Hot paths

Instruction counts per operation, measured under callgrind against a committed
baseline that CI enforces to 5%. These are not times, which is why they gate: a
count is the same on a loaded machine as on an idle one.

Comparable across machines is a weaker claim than it looks, and this repo has
now measured it. Every figure in the table below is bit-identical on a developer
machine and on a GitHub runner, across six runs. Six other benchmarks, all of
them in `pgprox-cache`, are not: they read 3 to 4% higher on the runner, so
their baseline is measured there. See
[`run-2026-08-06-ci-baseline.md`](internal/product/perf/run-2026-08-06-ci-baseline.md).

| | instructions |
| --- | --- |
| Frame boundary scan | 20 |
| Backend message decode | 159 |
| Relay one frame | 167 |
| Decode a `Query` | 390 |
| Route a point select | 3,716 |
| Pool acquire and release | 278 |
| Query cache hit | 1,461 |
| Held socket read | 2,263 |

The declared hot paths also carry allocation budgets, most of them zero: the
steady-state relay loop, frame scanning, the pool release decision, warm-pool
acquire and the route decision all allocate nothing per operation.

[Optimizations](optimizations.md) is what produced those figures, and what was
measured and refused along the way.

## What has not been measured

**A 100,000-connection run that also serves.** Holding that many has been
demonstrated. Serving them needs load generators on their own machines, a
database that can absorb the offered load, and a real network. Until then the
latency story stops at 1,000 connections on loopback.

**Anything on real hardware.** One 20-core box with everything in containers,
and one 4-vCPU VM for the comparison, with no network between the client, the
proxy and the database.

## How to reproduce

```bash
scripts/bench.sh                 # instruction counts against the baseline
scripts/scale.sh 1000            # RSS, added latency, upstream connections
scripts/compare.sh 200           # against pgbouncer and pgcat, in containers
scripts/compare-native.sh        # against PgBouncer, PgCat and PG Proxy, on the host
scripts/e2e.sh                   # the stack and the properties it must hold
```

Each writes what it measured and refuses to report a number it did not get.
`scripts/bench.sh` fails CI on a 5% drift, and the baseline is rewritten only
as a deliberate act with a reason in the commit message.
