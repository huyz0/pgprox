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
one core of the same kind of box, three interleaved rounds, pgprox at `main`
after `M143`. Full method, every table and the caveats in
[`run-2026-12-15-head-to-head.md`](internal/product/perf/run-2026-12-15-head-to-head.md)
(the runs before it are
[`run-2026-12-10-head-to-head.md`](internal/product/perf/run-2026-12-10-head-to-head.md),
[`run-2026-12-09-head-to-head-m110.md`](internal/product/perf/run-2026-12-09-head-to-head-m110.md)
and, before `M109` and `M110`,
[`run-2026-12-09-head-to-head.md`](internal/product/perf/run-2026-12-09-head-to-head.md));
[Compared with other poolers](comparison.md) puts the features beside the
numbers. Each run was on a different VM, so compare arms within a run, not
across runs.

**CPU per transaction, read-only flood** (`pgbench -S`, µs, user + kernel,
range across the three protocols at 10 and 100 clients):

| | CPU per transaction | of which user space |
| --- | --- | --- |
| PgBouncer | **13.3 to 22.2** | 1.3 to 2.7 |
| pgprox, TCP to Postgres | 16.4 to 23.8 | 4.0 to 6.0 |
| PgCat | 23.6 to 43.4 | 8.2 to 14.7 |
| PG Proxy, `reset_mode: off` | 31.5 to 42.5 | 12.4 to 19.9 |
| PG Proxy, `reset_mode: always` | 41.7 to 56.1 | 16.6 to 26.2 |

With pgprox and PgBouncer both pointed at Postgres's Unix socket instead of
TCP, pgprox spent 14.8 to 20.9 µs and PgBouncer 11.9 to 19.3. The socket saves
each of them a few µs.

**Paced load** (the reference workload, 200 connections against a cap of 60,
the database reset before every measurement, medians of three rounds):

| | p50 | p99 | errors | upstream held, peak | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox | 0.46 ms | 99 ms | 0 | 34 to 57 | 12.7 MB | 137 µs |
| pgprox, Unix socket | 0.43 ms | 63 ms | 0 | **30 to 33** | 12.8 MB | 133 µs |
| PgBouncer | 0.41 ms | 67 ms | 0 | 32 to 51 | 9.9 MB | 116 µs |
| PgBouncer, Unix socket | **0.38 ms** | 71 ms | 0 | 36 to 60 | 9.9 MB | **107 µs** |
| PgCat | 0.48 ms | 60 ms | 0 | 29 to 60 | 23.8 MB | 149 µs |
| PG Proxy, reset off | 0.41 ms | 64 ms | 70 | 27 to 57 | 45.1 MB | 209 µs |
| PG Proxy, reset always | 0.60 ms | **61 ms** | 36 | 32 to 45 | 43.9 MB | 237 µs |

Throughput is the same in every arm, within 1%, because that workload is bound
by the database. pgprox's p50 ran 453 to 942 µs across the rounds and
PgBouncer's 305 to 464, on a VM noisier than the previous run's, where the
two tied. Run again on the same VM against the build that tie was measured
on, today's pgprox had the lower p50 (523 against 1,081 µs), the fewer
upstream connections and the lower CPU per transaction, and a lower p50 than
the PgBouncer arm beside it. The logins in that window
are not the same work in every arm: PgBouncer's clients used SCRAM, PgCat's
md5, PG Proxy's none, and pgprox's token lookup is in the sidecar, outside its
CPU.

**Memory per idle connection**, 5,000 held open:

| | |
| --- | --- |
| PgBouncer | **1,177 bytes** |
| pgprox | 8,214 bytes |
| PG Proxy, `reset_mode: off` and `always` | 23,896 and 24,066 bytes |
| PgCat | 33,864 bytes |

**PgBouncer is the leanest pooler**, on CPU and much more on memory, and it is
the right choice for one database with static roles.

**pgprox is within 1 to 45% of PgBouncer's CPU per transaction over TCP**,
0.1 to 6.0 µs (1 to 19% outside prepared at 100 clients, where PgBouncer came
in lower than in any earlier run), and the steady part of the difference is
user space: 1.9 to 3.3 µs, down from 3.0 to 5.4 in the run before `M109` and
`M110`. `M111`'s failover work and `M135` to `M143` left it where `M110`
did. `M102` to `M110`
were that user space; the `M102` run, in a different setup, measured 12 to
15 µs of it before they started.

**pgprox uses well under PgCat's and PG Proxy's CPU** in every protocol, 46 to
59% of PG Proxy's and 47 to 76% of PgCat's, and a quarter of PgCat's memory
per connection and about 35% of PG Proxy's.

**pgprox now reaches the whole cap of 60.** The earlier run had it holding 51
upstream connections where the others used 60. That was not reuse: it was a
per-pool ceiling of 50 plus the primary's demotion probe, and `M109` removed
the ceiling; on a run the database bounds it was worth 20% of throughput
([the run](internal/product/perf/run-2026-12-09-static-target.md)).

**Under ten times the load**, 2,000 connections against the same cap, pgprox
and PgBouncer queued and served everyone with no errors, within 3% of each
other's transactions in one round each. PgCat failed 20,838 requests with
`AllServersDown` and PG Proxy about 3,200, with the server end closing.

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
scripts/scale.sh 1000 --tenant-mix # separate databases and SCRAM logins
scripts/compare.sh 200           # against pgbouncer and pgcat, in containers
scripts/compare-native.sh        # against PgBouncer, PgCat and PG Proxy, on the host
scripts/e2e.sh                   # the stack and the properties it must hold
```

Each writes what it measured and refuses to report a number it did not get.
`scripts/bench.sh` fails CI on a 5% drift, and the baseline is rewritten only
as a deliberate act with a reason in the commit message.

The tenant-mix run needs Linux, PostgreSQL server and client tools, and Python
with PyYAML. It creates a temporary loopback-only cluster and provisions one
database and SCRAM login per workload tenant. It writes matched direct and
proxied reports, a full-load proxy report, and `tenant-summary.json` under
`target/scale-tenant-mix` by default. The summary has the sampled aggregate
connection peak and each observed database and role peak. `WORKLOAD`,
`SCALE_DURATION`, `SCALE_SEED`, `SCALE_SETTLE`, `SCALE_TENANT_CAP`, and
`SCALE_OUT_DIR` select the inputs and report directory.

For an existing test stack, `pgload --tenant-file` takes a headerless TSV with
the workload tenant name (`group-index`), database, role, and password. It
uses the seeded tenant selection for each worker and keeps that login across
reconnects. Restrict the manifest's file permissions because it contains the
passwords in cleartext.
