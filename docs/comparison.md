---
title: Compared with other poolers
description: "pgprox next to PgBouncer, PgCat and Datadog's PG Proxy: what each one does, how each one rides out a failover, and how fast each one is on the same machine."
---

Four transaction poolers for Postgres, side by side: what each one does, and
what each one costs per transaction on the same box. The features come from
each project's own documentation and source as of December 2026. The numbers
come from the fourth run, on `main` after `M143`:
[`run-2026-12-15-head-to-head.md`](internal/product/perf/run-2026-12-15-head-to-head.md),
with the method in the first,
[`run-2026-12-09-head-to-head.md`](internal/product/perf/run-2026-12-09-head-to-head.md).

The short version: **PgBouncer is the one to beat on CPU and memory, and the
right answer for one database with a handful of static roles.** pgprox is
for the case the others do not cover, where every tenant has its own database
and credentials, those arrive as a token, and the upstream cap has to hold
across several proxy nodes. On CPU per transaction pgprox is 1 to 45% above
PgBouncer over TCP and about half of PgCat's and PG Proxy's; on a paced load
its p50 is within the VM's noise of PgBouncer's; on memory per connection it
is seven times PgBouncer's, a quarter of PgCat's and about 35% of PG Proxy's.
[Performance](performance.md) has the rest of what has been measured.

## Features

Versions compared: pgprox `main` (after v0.1.1), PgBouncer 1.26.1, PgCat 1.3.0
(its last commit is from February 2025), and PG Proxy at commit `03b42be`
(open-sourced in late 2026, and run in production at Datadog).

Sources: PgBouncer's [configuration reference](https://www.pgbouncer.org/config.html)
and [changelog](https://www.pgbouncer.org/changelog.html); PgCat's
[README](https://github.com/postgresml/pgcat#features) and
[CONFIG.md](https://github.com/postgresml/pgcat/blob/main/CONFIG.md);
PG Proxy's [features](https://github.com/DataDog/pg-proxy/blob/main/docs/site/src/content/docs/features.md)
and [limitations](https://github.com/DataDog/pg-proxy/blob/main/docs/site/src/content/docs/reference/limitations.md);
and for pgprox, [Features and limits](features.md).

### What each one is

| | pgprox | PgBouncer | PgCat | PG Proxy |
| --- | --- | --- | --- | --- |
| Language and runtime | Rust, tokio multi-thread | C, libevent, one thread per process | Rust, tokio multi-thread | Go |
| Ships as | A binary and a token service you write | A binary | A binary | A binary, or a Go library to embed |
| Licence | Apache-2.0 | ISC | MIT | Apache-2.0 |

### Pooling

| | pgprox | PgBouncer | PgCat | PG Proxy |
| --- | --- | --- | --- | --- |
| Transaction pooling | Yes, the default | Yes | Yes | Yes, the only mode |
| Session pooling | Per tenant, from the token service | Yes | Yes | No |
| Statement pooling | No, on purpose | Yes | No | No |
| Protocol-level prepared statements in transaction mode | Yes. Names rewritten to a hash of the SQL, so tenants running the same query share one server statement; an unnamed statement the connection already holds is not parsed again | Yes, with `max_prepared_statements` | Yes, with `prepared_statements` | Yes, named and unnamed |
| Session state that crosses a transaction | A fixed set of `SET`s replayed on the next connection; anything else pins the session, counted by reason | Tracks a list of parameters the server reports (`search_path` by default since 1.26, on Postgres 18 and later); nothing pins | Resets the server connection after a `SET` | Resets on release by default (`reset_mode`), or never, or when the SQL looks like it changed state |
| Upstream connection cap | **One cap across every node**, leased through gossip | Per process | Per process | Per process |

### Who connects, and to what

| | pgprox | PgBouncer | PgCat | PG Proxy |
| --- | --- | --- | --- | --- |
| Client authentication | A JWT, validated by your token service; SCRAM for static admin roles | SCRAM, md5, cert, peer, LDAP, `auth_query` | md5 or trust, `auth_query` passthrough | SCRAM, or trust; a token hook only in the Go library |
| Backend and credentials per tenant | **Resolved per connection** by the token service | Static `[databases]`, passwords optionally from `auth_query` | Static | Static, or supplied by an embedding application |
| TLS to clients and to Postgres | Both; a node refuses to start accepting plaintext tokens unless `--insecure-plaintext-auth` is set | Both | Both | Both |
| FIPS build | Yes, a separate validated build | Possible against a FIPS OpenSSL | Not documented | Not documented |

### Routing

| | pgprox | PgBouncer | PgCat | PG Proxy |
| --- | --- | --- | --- | --- |
| Reads to replicas | Yes, statement by statement | No | Yes, load-balanced | Yes |
| Read-your-writes on a replica | **Yes**, a per-session LSN watermark | n/a | No | No |
| Sharding | No | No | Experimental | No |
| Result cache | Yes, opt-in per tenant, TTL-bounded | No | No | No |
| [Traffic mirroring](traffic-shadowing.md) | Yes, by tenant, sampled per session or transaction | No | Experimental | Go library only |

### Running it

| | pgprox | PgBouncer | PgCat | PG Proxy |
| --- | --- | --- | --- | --- |
| Configuration reload | Yes | Yes | Yes, except host and port | No; restart |
| Graceful shutdown | Drains at a transaction boundary | Waits for clients; rolling restart since 1.23 | Waits for clients, up to `shutdown_timeout` | Drains at a transaction boundary |
| Cancel requests across instances | Yes, routed to the owning node | Yes, with peering | No | No, needs the same instance |
| Primary demotion or loss | Detected by probe; sessions move to the primary the token service names, without reconnecting | No | No; health checks ban unhealthy replicas | No |
| Session survives an upstream death | **Yes**: work that never reached the server waits, the rest is told `40001` or `08007` | No; the client is disconnected | Often stays connected, told a generic `58000` | No; the client is disconnected |
| Planned switchover | `PAUSE` / `RESUME` per server, fleet-wide through gossip | `PAUSE` / `RESUME` per database | `PAUSE` / `RESUME` | No |
| Admin console | `SHOW` commands with PgBouncer's columns, and HTTP | Yes | Yes, PgBouncer-compatible | No |
| Metrics | Prometheus | Through `SHOW` and an exporter | Prometheus | OpenTelemetry or Datadog, with query traces |

The cells in bold are what pgprox exists for. Everything else is either table
stakes or something one of the others does better: PgBouncer's breadth of
authentication methods and twenty years of production use, PgCat's sharding,
PG Proxy's embeddable library and tracing. [Features and limits](features.md)
has what pgprox does in detail, and [Migrating from PgBouncer](migrating-from-pgbouncer.md)
maps `pgbouncer.ini` setting by setting.

## Failover

All four put through a Postgres restart, a crash with promotion of a
synchronous replica, a primary that vanishes behind a firewall, and a planned
switchover, under about 750 writes and 250 reads a second from 40 clients,
three rounds each:
[`run-2026-12-10-failover.md`](internal/product/perf/run-2026-12-10-failover.md).
**None of them lost, invented, duplicated or half-committed a write.** What
differs is who sees an error and for how long, medians of three:

| | restart | crash, then promotion | primary vanishes | planned switchover |
| --- | --- | --- | --- | --- |
| pgprox, after `M114` | **0 dropped**, 0.2 s | **1 error**, 3.8 s gap | 13 errors, 4.1 s gap, in-flight work answered after 4 s | **0 errors**, 0.3 s |
| pgprox, after `M113` | **0 dropped**, 0.2 s | 2 errors, 3.8 s gap | 10 errors, 4.1 s gap, in-flight work answered after 30 s | **0 errors**, 0.3 s |
| pgprox, before `M113` | 41 clients dropped, 1.5 s | 3 errors, 3.9 s gap | 19 errors, 10 s gap | 3 dropped, 1.0 s |
| PgBouncer | 3,976 dropped, 15 s | 4,169 dropped, 15 s | in-flight work never answered | **0 errors**, 0.3 s |
| PgCat | 6 dropped, 0.4 s | 84 errors, 2.4 s | 92 errors, 3.1 s | 7 dropped, 0.3 s |
| PG Proxy | 123 dropped, 0.2 s | 2,239 dropped, 2.2 s | in-flight work never answered | 233 dropped, no pause |

Every pooler ran with its defaults. The first run found pgprox weak on a
restart and a switchover, and slow on a vanished host; `M113` fixed all
three, and the pgprox row after it is from a second run of the same harness:
[`run-2026-12-10-failover-m113.md`](internal/product/perf/run-2026-12-10-failover-m113.md).
`M114` then answered the work already sent to a vanished host in seconds
rather than 30, whether the grant names the server or a virtual IP in front
of it:
[`run-2026-12-10-failover-m114.md`](internal/product/perf/run-2026-12-10-failover-m114.md).
No client lost its connection in any scenario.
[Failover and resilience](failover.md) explains what pgprox tells a client
in each case and why.

```bash
PGBOUNCER_BIN=... PGCAT_BIN=... PGPROXY_BIN=... FAILOVER_ROUNDS=3 scripts/failover.sh
```

## Speed

Each pooler pinned to one core of a 4-vCPU cloud VM, Postgres 16 on two
other cores, the client on the fourth, everything native and in plaintext,
three interleaved rounds, pgprox at `main` after `M143`. Every pooler is
capped at 60 upstream connections in transaction mode. One core each is the
fair comparison because PgBouncer is one thread; on more cores the
multi-threaded three would serve more, and PgBouncer would need more
processes. Client authentication is not the same in every arm: PgBouncer used
SCRAM, PgCat md5, PG Proxy trust (no client authentication), and pgprox's
token lookup ran in a separate sidecar process. PG Proxy's
`reset_mode: dynamic` was not measured. Medians of three rounds; the run
document has the ranges, which for CPU were within 12% in every cell.

### CPU per transaction

`pgbench -S`, the pooler's own user and kernel time per transaction, µs, with
user time alone in brackets. Lower is better. pgprox and PgBouncer are shown
both over TCP to Postgres and over its Unix socket, since a socket helps
whichever pooler uses it.

| | simple, 10 clients | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox | 20.6 (4.0) | 16.4 (4.1) | 21.2 (4.6) | 19.5 (6.0) | 23.8 (4.0) | 19.3 (4.0) |
| PgBouncer | **17.3** (1.4) | **16.3** (2.0) | **18.5** (2.0) | **18.8** (2.7) | **22.2** (2.1) | **13.3** (1.3) |
| pgprox, Unix socket | 19.0 (4.2) | 14.8 (4.1) | 19.2 (4.7) | 18.4 (5.8) | 20.9 (4.6) | 16.2 (4.0) |
| PgBouncer, Unix socket | **14.8** (1.4) | **14.3** (2.1) | **14.6** (1.8) | **15.7** (2.7) | **19.3** (2.4) | **11.9** (1.4) |
| PgCat | 28.1 (8.2) | 23.6 (8.5) | 43.4 (13.6) | 41.1 (14.7) | 31.2 (10.2) | 31.8 (12.0) |
| PG Proxy, `reset_mode: off` | 35.5 (12.4) | 31.5 (13.1) | 41.1 (17.5) | 42.5 (19.9) | 40.0 (15.4) | 39.5 (18.1) |
| PG Proxy, `reset_mode: always` | 49.5 (16.6) | 41.7 (19.6) | 55.7 (21.6) | 50.6 (26.2) | 56.1 (19.6) | 47.0 (22.0) |

Over TCP pgprox is 1 to 45% above PgBouncer, and the user-space part of the
gap is 1.9 to 3.3 µs per transaction, where it was 3.0 to 5.4 before `M109`
and `M110`. The 45% is prepared at 100 clients, where PgBouncer measured
lower than in any earlier run; the other five cells are 1 to 19%. Over the
socket the gap is 3 to 36%.

### Throughput on one core

`pgbench -S`, transactions per second.

| | simple, 10 clients | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| Postgres direct | 53,299 | 39,029 | 46,182 | 35,585 | 102,843 | 74,066 |
| pgprox | 47,876 | 55,937 | 46,311 | 43,988 | 41,477 | 51,132 |
| PgBouncer | 55,070 | 47,893 | 50,005 | 39,680 | 44,495 | 74,300 |
| pgprox, Unix socket | 51,901 | 60,958 | 51,302 | 46,294 | 47,273 | 61,291 |
| PgBouncer, Unix socket | 62,040 | 49,236 | 63,872 | 43,693 | 51,138 | 81,601 |
| PgCat | 35,319 | 42,179 | 22,934 | 24,270 | 31,755 | 31,336 |
| PG Proxy, reset off | 27,756 | 31,576 | 23,966 | 23,549 | 24,800 | 25,085 |
| PG Proxy, reset always | 20,051 | 23,806 | 17,705 | 19,499 | 17,710 | 21,123 |

### A realistic paced load

The reference workload (`docs/internal/product/perf/workload.yaml`): a tenant
mix, reads and writes, transactions of 1 to 20 statements, think time between
them. 200 connections against the cap of 60, three rounds, the database reset
before every measurement and the arm order rotated each round. Every arm
served the same number of transactions within 1%, because the database bounds
this workload.

| | p50 | p99 | errors | upstream connections, peak | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox | 0.46 ms | 99 ms | 0 | 34 to 57 | 12.7 MB | 137 µs |
| pgprox, Unix socket | 0.43 ms | 63 ms | 0 | **30 to 33** | 12.8 MB | 133 µs |
| PgBouncer | 0.41 ms | 67 ms | 0 | 32 to 51 | 9.9 MB | 116 µs |
| PgBouncer, Unix socket | **0.38 ms** | 71 ms | 0 | 36 to 60 | 9.9 MB | **107 µs** |
| PgCat | 0.48 ms | 60 ms | 0 | 29 to 60 | 23.8 MB | 149 µs |
| PG Proxy, reset off | 0.41 ms | 64 ms | 70 | 27 to 57 | 45.1 MB | 209 µs |
| PG Proxy, reset always | 0.60 ms | **61 ms** | 36 | 32 to 45 | 43.9 MB | 237 µs |

pgprox's p50 ran 453 to 942 µs across the rounds and PgBouncer's 305 to
464; one round in four of the arms sat well above its other two. This VM was
noisier than the previous run's, where the two tied. Run again on the same
VM against the build that tie was measured on, today's pgprox had the lower
p50 (523 against 1,081 µs), held fewer upstream connections and spent less
CPU per transaction, and was ahead of the PgBouncer arm beside it on p50, so
the gap here is the VM rather than the code. p99 is queueing at the
database's one hot row, and every arm's rounds overlap.

At 2,000 connections every arm was saturated. pgprox and PgBouncer served
everyone with no errors, pgprox 26,949 transactions (29,846 over the socket)
and PgBouncer 27,625 (29,549) in one round each. PgCat failed 20,838 requests
with `AllServersDown` rather than queue them, and PG Proxy about 3,200 with
the server end closing.

An earlier run had pgprox holding 51 upstream connections against the others'
60. That was not reuse: it was a per-pool ceiling of 50 plus the primary's
demotion probe, and `M109` removed the ceiling; on a run the database bounds
it was worth 20% of throughput ([the run](internal/product/perf/run-2026-12-09-static-target.md)).
pgprox now reaches the whole cap when the load needs it.

### Memory

5,000 connections held open, almost idle, one measurement each.

| | RSS before | RSS with 5,000 | per connection |
| --- | --- | --- | --- |
| pgprox | **9.5 MB** | 48.6 MB | 8,214 bytes |
| PgBouncer | 9.5 MB | **15.1 MB** | **1,177 bytes** |
| PgCat | 12.7 MB | 174.1 MB | 33,864 bytes |
| PG Proxy, reset off | 25.7 MB | 139.7 MB | 23,896 bytes |
| PG Proxy, reset always | 25.6 MB | 140.3 MB | 24,066 bytes |

### Reproduce it

```bash
PGBOUNCER_BIN=/path/to/pgbouncer PGCAT_BIN=/path/to/pgcat PGPROXY_BIN=/path/to/pg-proxy \
  scripts/compare-native.sh
```

About an hour and a half on four cores. It starts its own Postgres, pins every
process, and writes one raw line per measurement under
`target/compare-native/out/`.
