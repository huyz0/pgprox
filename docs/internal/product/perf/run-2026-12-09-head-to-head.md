# Run 2026-12-09: pgprox against PgBouncer, PgCat and PG Proxy, after M107

`M108`. `M102` to `M107` took pgprox's per-transaction CPU apart and put most
of it back together smaller, each one measured against PgBouncer alone and
mostly as instruction counts. This run puts the result next to every pooler
the project compares itself with, on one box and one method: PgBouncer 1.26.1,
PgCat 1.3.0, and Datadog's PG Proxy (open-sourced 1 December 2026) in both of
its reset modes. It replaces
[`run-2026-08-05-pgbouncer-pgcat.md`](run-2026-08-05-pgbouncer-pgcat.md) as
the comparison the docs quote.

## The short answer

PgBouncer is still the leanest, and by a wide margin on memory. Over TCP,
pgprox now spends 5 to 35% more CPU per `pgbench -S` transaction than
PgBouncer, 1 to 6 µs, almost all of it user space: 22 to 27 µs against 18 to
25. Over Postgres's Unix socket, with PgBouncer on the same socket, it is 4 to
17% more in five of six cells. PgCat spends 1.3 to 2.3 times PgBouncer's CPU
and PG Proxy 1.7 to 3.2 times, so pgprox costs 55 to 80% of PgCat's and 40
to 65% of PG Proxy's.

Per idle connection, PgBouncer holds 1.2 KB, pgprox 8.5 KB, PG Proxy 23 to
24 KB and PgCat 34 KB.

Under the reference workload every arm serves the same transactions, because
the database is the bottleneck. pgprox holds 51 upstream connections where the
other three hold all 60, at a p50 about 1.5 ms above PgBouncer's. At ten times
the connections, pgprox and PgBouncer queue and serve everyone; PgCat fails
29,415 requests and PG Proxy closes over 4,000 connections.

## Setup

One 4-vCPU cloud container (a Firecracker VM, 15 GB, kernel 6.18), everything
native rather than in containers. Docker on this box adds a bridge and a NAT
to every transaction, which on loopback is a large share of what a pooler
costs, and it cannot pull PgCat's image.

| | |
| --- | --- |
| Postgres | 16 from apt, `shared_buffers=512MB`, `synchronous_commit=off`, `max_connections=400`, pinned to CPUs 1 and 2 |
| pgprox | `main` at `76217d6` (`M107`), `--release`, mock sidecar, plaintext, pinned to CPU 0, so one tokio worker |
| PgBouncer | 1.26.1 built from its tag, one process, pinned to CPU 0 |
| PgCat | 1.3.0 built from `main` (`5b03881`, February 2025), pinned to CPU 0, so one tokio worker |
| PG Proxy | `03b42be` built with Go 1.26.0, `-telemetry none`, pinned to CPU 0, so `GOMAXPROCS=1`; `reset_mode: off` and `reset_mode: always` as two arms |
| Client | `pgbench` 16 and `pgload`, pinned to CPU 3 with the mock sidecar |

Every pooler is capped at 60 upstream connections, the number
`deploy/compare/` carries, in transaction mode, with prepared statements
mapped (`max_prepared_statements = 500` for PgBouncer, `prepared_statements`
for PgCat; pgprox and PG Proxy map them without being told). TLS is off on
both sides for every arm.

One core per pooler is deliberate. PgBouncer is one thread, so a box where
the others could spread across cores would measure the core count; and
pinning keeps the client and the database off the core being measured. A
multi-threaded pooler on more cores would serve more, and so would several
PgBouncer processes behind `so_reuseport`.

Each arm is started fresh for each measurement, with nothing else running
beside it, and the rounds are interleaved: every arm once, then every arm
again. Medians across three rounds, with the range beside them where it
matters.

CPU per transaction is `utime` plus `stime` from `/proc/<pid>/stat`, every
thread of the pooler's process, over the measured window, divided by the
transactions `pgbench` reports. That is the pooler alone: the client's and
Postgres's time are not in it.

`scripts/compare-native.sh` is this run as a script. The raw lines are in the
project's bench files (`head-to-head-2026-12-09/out/`).

## Read-only flood

`pgbench -S` (a primary-key `SELECT`, scale 1), simple, extended and prepared
protocol, 10 and 100 clients, 15 s per measurement after a 3 s warm-up. Closed
loop, so the pooler's core is the bottleneck and TPS says how much one core of
it serves.

### CPU per transaction, µs (user + kernel; user alone in brackets)

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox, TCP | 22.4 (4.5) | 22.5 (6.3) | 25.0 (5.8) | 27.0 (8.6) | 26.3 (5.4) | 24.5 (6.9) |
| pgprox, Unix socket | 20.1 (4.5) | 20.3 (6.4) | 21.2 (5.6) | 22.8 (7.8) | 23.6 (5.5) | 19.9 (6.2) |
| PgBouncer | **19.1** (1.5) | **21.4** (2.6) | **19.8** (2.2) | **22.0** (3.2) | **24.8** (2.4) | **18.1** (1.9) |
| PgCat | 30.3 (9.4) | 28.0 (10.7) | 46.5 (15.8) | 42.4 (15.7) | 35.5 (12.1) | 34.5 (13.6) |
| PG Proxy, reset off | 36.1 (13.3) | 35.2 (16.5) | 42.9 (19.3) | 41.5 (21.9) | 45.1 (18.6) | 43.0 (21.5) |
| PG Proxy, reset always | 52.9 (19.2) | 48.6 (23.4) | 62.6 (26.0) | 57.7 (30.5) | 60.1 (23.1) | 52.8 (27.0) |

### Transactions per second, one pooler core

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| Postgres direct | 41,723 | 34,204 | 37,100 | 29,171 | 76,044 | 58,679 |
| pgprox, TCP | 42,411 | 38,405 | 37,622 | 32,282 | 37,148 | 39,612 |
| pgprox, Unix socket | 47,471 | 41,948 | 44,200 | 38,073 | 41,595 | 49,005 |
| PgBouncer | 48,240 | 36,805 | 41,337 | 34,382 | 39,313 | 53,576 |
| PgCat | 32,268 | 35,007 | 21,209 | 23,189 | 27,685 | 28,576 |
| PG Proxy, reset off | 27,074 | 28,041 | 22,671 | 23,715 | 21,797 | 23,020 |
| PG Proxy, reset always | 18,067 | 20,157 | 15,403 | 17,002 | 16,192 | 18,719 |

Read the TPS table with the noise in mind: one round to the next moved an arm
by up to 25% (pgprox TCP, simple at 10 clients, read 32,137 once and 43,669
once). The CPU table is the steadier of the two, within a few percent across
rounds for every arm, and it is the one to compare poolers on.

What the tables say:

- **Over TCP, pgprox spends 5 to 35% more CPU per transaction than PgBouncer**,
  1 to 6 µs. Nearly all of it is user space: pgprox's kernel time is within
  1.5 µs of PgBouncer's either way, while its user time is 4.5 to 8.6 µs
  against 1.5 to 3.2. That is the gap `M102` to `M107` have been closing; the
  `M102` run measured 12 to 15 µs of user time per transaction before it.
- **PgCat costs 1.3 to 2.3 times PgBouncer's CPU, and PG Proxy 1.7 to 3.2
  times**, the higher end with `reset_mode: always`, which resets the server
  connection on every release. Both spend 9 to 30 µs per transaction in user
  space alone.
- **pgprox serves more than Postgres direct in the simple and extended
  protocols at 100 clients**, for two reasons that are not the pooler being
  faster than the database. Through a pooler, 100 clients share 60 backends on
  two cores rather than 100, so Postgres context-switches less. And in the
  extended protocol, pgprox does not send a `Parse` for the unnamed statement
  when the upstream connection already holds the same SQL, so Postgres skips a
  parse per transaction (`M20.6`).
- **Postgres direct is twice as fast in prepared mode**, because there the
  database does the least work per transaction and every pooler's single core
  is the bottleneck.

### Over a Unix socket, against PgBouncer over a Unix socket

pgprox's Unix-socket arm is only a fair comparison against PgBouncer pointed
at the same socket, since a socket saves kernel time for whichever pooler
uses it. A second interleaved run, three rounds, the same method:

| µs per transaction | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox, Unix socket | 21.3 (5.0) | 22.2 (7.0) | 22.8 (6.0) | 24.0 (8.7) | 24.9 (6.0) | 23.1 (7.8) |
| PgBouncer, Unix socket | **18.2** (2.0) | **21.3** (3.3) | **19.5** (2.6) | **22.3** (3.7) | **21.7** (2.6) | **15.0** (2.1) |

Over the same socket pgprox spends 4 to 17% more CPU than PgBouncer, and 54%
more in the one cell where PgBouncer did its best of the whole run (prepared,
100 clients, 15.0 µs). The socket helped PgBouncer about as much as it helped
pgprox, so the TCP comparison above is the one that says how far apart the
two are; the Unix-socket figure is what each saves when Postgres is on the
same host.

The pgprox arm in this run read 1 to 3 µs higher than the same arm in the
main run, the size of the noise between two runs on this box an hour apart.
That is why each comparison here is between arms of the same run.

## Paced load: the reference workload

`docs/internal/product/perf/workload.yaml` through `pgload`, the same workload
`compare.sh` and `scale.sh` use: 80% of traffic from four hot tenants, a mix
of point selects, a range scan, updates and inserts, transactions of 1, 4 or
20 statements, half prepared, 50 to 500 ms of think time between transactions,
and a reconnect every 500 transactions. 200 connections against the 60-connection
cap, 30 s, three rounds.

This workload is bound by the database, not the pooler: every write updates
the same row (`aid = 1`), so writes queue on one row lock. Throughput is
therefore the same for every arm and the interesting columns are what each
pooler spent getting there.

| | transactions | errors | p50 | p99 | upstream held | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Postgres direct, 60 connections | 6,380 | 0 | 463 µs | 42 ms | 60 | | |
| pgprox, TCP | 18,709 | 0 | 4.3 ms (3.8–5.2) | 415 ms | **51** | 10.4 MB | 200 µs |
| pgprox, Unix socket | 19,216 | 0 | 3.6 ms (3.0–4.8) | 357 ms | **51** | 10.3 MB | 185 µs |
| PgBouncer | 18,938 | 0 | 2.7 ms (2.5–3.3) | 484 ms | 60 | 10.3 MB | **171 µs** |
| PgCat | 19,164 | 0 | 2.8 ms (2.5–3.3) | 446 ms | 60 | 23.7 MB | 228 µs |
| PG Proxy, reset off | 18,732 | 92 (36–100) | 3.3 ms (2.0–3.6) | 553 ms | 60 | 47.5 MB | 348 µs |
| PG Proxy, reset always | 18,170 | 37 (27–97) | 4.6 ms (4.5–5.1) | 620 ms | 60 | 47.8 MB | 385 µs |

The CPU per transaction here is far above the flood's because it carries the
logins (a reconnect every 500 transactions, each one a sidecar round trip for
pgprox and a SCRAM exchange for the others), multi-statement transactions and
200 mostly idle connections being polled. pgprox is 17% above PgBouncer on it,
8% over the Unix socket. PG Proxy's errors are connections it closed
(`disconnected` and `connection reset by peer` in `pgload`'s outcomes); the
2026-12-08 run in containers saw the same.

pgprox held 51 upstream connections where every other pooler used all 60, in
every round, the same lead `run-2026-08-05-pgbouncer-pgcat.md` found. Its p50
is about 1.5 ms above PgBouncer's and PgCat's over TCP and 0.9 ms over the
socket, with a wide spread across rounds; its p99 is the lowest of the TCP
arms.

### At 2,000 connections

One round, the same workload, ten times the connections. Every arm is
saturated, so p50 is the queue in front of the database, about 3 s for all
of them. What differs is what each does under that queue:

| | transactions | errors | p50 | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- |
| pgprox, TCP | 19,590 | 0 | 3.0 s | 30.9 MB | 239 µs |
| pgprox, Unix socket | 19,622 | 0 | 3.1 s | 30.9 MB | 243 µs |
| PgBouncer | 19,005 | 0 | 3.0 s | 26.6 MB | **191 µs** |
| PgCat | 17,106 | **29,415** | 1.0 s | 108.7 MB | 665 µs |
| PG Proxy, reset off | 20,369 | 4,216 | 2.9 s | 120.9 MB | 495 µs |
| PG Proxy, reset always | 19,895 | 4,783 | 2.9 s | 127.7 MB | 532 µs |

pgprox and PgBouncer queue and serve everyone. PgCat fails a pool checkout
that waits too long with `could not get connection from the pool -
AllServersDown`, which is why its p50 is lower: the transactions that would
have waited longest are errors instead. PG Proxy closes connections.

## Memory per connection

5,000 connections on `workload-idle.yaml` (a transaction every 30 s to 5 min
per connection), each pooler started fresh. RSS read before the clients
connect and at its peak over 56 s with all 5,000 open. Sizes are in MiB,
written MB, here and in the tables above.

| | RSS before | RSS with 5,000 | per connection |
| --- | --- | --- | --- |
| pgprox, TCP | 6.6 MB | 47.3 MB | 8,540 bytes |
| pgprox, Unix socket | 6.6 MB | 47.1 MB | 8,489 bytes |
| PgBouncer | 9.3 MB | 15.2 MB | **1,225 bytes** |
| PgCat | 12.3 MB | 174.2 MB | 33,955 bytes |
| PG Proxy, reset off | 26.5 MB | 138.2 MB | 23,428 bytes |
| PG Proxy, reset always | 25.6 MB | 139.9 MB | 23,973 bytes |

PgBouncer is seven times leaner than pgprox per connection, as it was in
August. pgprox is three to four times leaner than PgCat and PG Proxy, and
starts smallest of the four. The 8.5 KB here is above the 5,726 bytes
`run-2026-07-28-100k-hold.md` measured at 100,000 connections because a fixed
cost (the session table's and the allocator's arenas growing in steps) is
spread over 5,000 connections rather than 100,000.

## The instruction-count suite

`scripts/bench.sh` on the same tree: all 26 hot-path benchmarks inside 5% of
the committed baseline, none moved by this run since it changes no code. A
point select's route decision is 1,307 instructions, a pool acquire and release
325, relaying one frame 167.

## What this run does not say

- **Anything about a fleet.** Every arm is one process. pgprox's reason to
  exist, one cap held across several nodes, is not measured here, and neither
  is what it costs.
- **Anything about more than one core per pooler.** PgCat and pgprox are
  multi-threaded and PG Proxy is Go; on more cores they would each serve more,
  and PgBouncer would need more processes.
- **TLS.** Every arm ran in plaintext. A real deployment pays a handshake per
  login and encryption per byte, on both sides for pgprox.
- **Real networks.** All loopback. Added latency is a floor.
- **Older runs.** Earlier `M10x` documents measured in different setups (one
  tokio worker unpinned, Docker, other clients), so their absolute figures are
  not comparable with these; their before-and-after deltas still are.
