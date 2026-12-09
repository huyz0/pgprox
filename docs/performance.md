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
one core of the same box, three interleaved rounds. Full method, every table
and the caveats in
[`run-2026-12-09-head-to-head.md`](internal/product/perf/run-2026-12-09-head-to-head.md);
[Compared with other poolers](comparison.md) puts the features beside the
numbers.

**CPU per transaction, read-only flood** (`pgbench -S`, µs, user + kernel,
range across the three protocols at 10 and 100 clients):

| | CPU per transaction | of which user space |
| --- | --- | --- |
| PgBouncer | **18 to 25** | 1.5 to 3.2 |
| pgprox, TCP to Postgres | 22 to 27 | 4.5 to 8.6 |
| PgCat | 28 to 47 | 9.4 to 15.8 |
| PG Proxy, `reset_mode: off` | 35 to 45 | 13 to 22 |
| PG Proxy, `reset_mode: always` | 49 to 63 | 19 to 31 |

With pgprox and PgBouncer both pointed at Postgres's Unix socket instead of
TCP, in a second run, pgprox spent 21 to 25 µs and PgBouncer 15 to 22, which
is 4 to 17% apart in five cells of six and 54% in the sixth. Round-to-round
noise was up to 26% in a cell, so the low ends of these gaps are within it.

**Paced load** (the reference workload, 200 connections against a cap of 60):

| | p50 | errors | upstream held | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- |
| pgprox | 4.3 ms | 0 | **51** | 10.4 MB | 200 µs |
| pgprox, Unix socket | 3.6 ms | 0 | **51** | 10.3 MB | 185 µs |
| PgBouncer | 2.7 ms | 0 | 60 | 10.3 MB | **171 µs** |
| PgCat | 2.8 ms | 0 | 60 | 23.7 MB | 228 µs |
| PG Proxy, reset off | 3.3 ms | 92 | 60 | 47.5 MB | 348 µs |
| PG Proxy, reset always | 4.6 ms | 37 | 60 | 47.8 MB | 385 µs |

Throughput is about the same in every arm, within 6%, because that workload
is bound by the database: every `UPDATE` in it hits one row. The logins in
that window are not the same work in every arm: PgBouncer's clients used
SCRAM, PgCat's md5, PG Proxy's none, and pgprox's token lookup is in the
sidecar, outside its CPU.

**Memory per idle connection**, 5,000 held open:

| | |
| --- | --- |
| PgBouncer | **1,225 bytes** |
| pgprox | 8,540 bytes |
| PG Proxy, `reset_mode: off` and `always` | 23,428 and 23,973 bytes |
| PgCat | 33,955 bytes |

**PgBouncer is the leanest pooler**, on CPU and much more on memory, and it is
the right choice for one database with static roles.

**pgprox is within 5 to 35% of PgBouncer's CPU per transaction over TCP**,
about 1 to 6 µs, and the difference is almost all user space. Its kernel time
is within 3 µs of PgBouncer's either way. `M102` to `M107` were that user space; the `M102` run,
in a different setup, measured 12 to 15 µs of it before they started.

**pgprox uses well under PgCat's and PG Proxy's CPU** in every protocol, 40 to 65%
of PG Proxy's, and a quarter of PgCat's memory per connection and about 37%
of PG Proxy's.

**pgprox held 51 upstream connections where all the others used 60**, in
every round (50 in August), and its p50 was about 1.5 ms above PgBouncer's.
That was not reuse: it was a per-pool ceiling of 50 plus the primary's demotion probe, and `M109` removed the ceiling; on a run the database bounds it was worth 20% of throughput ([the run](internal/product/perf/run-2026-12-09-static-target.md)).

**Under ten times the load**, 2,000 connections against the same cap, pgprox
and PgBouncer queued and served everyone with no errors. PgCat failed 29,415
requests with `AllServersDown` and PG Proxy over 4,000, with the server end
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
