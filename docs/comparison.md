---
title: Compared with other poolers
description: "pgprox next to PgBouncer, PgCat and Datadog's PG Proxy: what each one does, how each one rides out a failover, and how fast each one is on the same machine."
---

Four transaction poolers for Postgres, side by side: what each one does, and
what each one costs per transaction on the same box. The features come from
each project's own documentation and source as of December 2026. The numbers
come from the second of two runs on the same box, after `M110`:
[`run-2026-12-09-head-to-head-m110.md`](internal/product/perf/run-2026-12-09-head-to-head-m110.md),
with the method in the first,
[`run-2026-12-09-head-to-head.md`](internal/product/perf/run-2026-12-09-head-to-head.md).

The short version: **PgBouncer is the one to beat on CPU and memory, and the
right answer for one database with a handful of static roles.** pgprox is
for the case the others do not cover, where every tenant has its own database
and credentials, those arrive as a token, and the upstream cap has to hold
across several proxy nodes. On CPU per transaction pgprox is 5 to 27% above
PgBouncer over TCP and well below PgCat and PG Proxy; on memory per connection
it is seven times PgBouncer's, a quarter of PgCat's and about 36% of PG
Proxy's.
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
| Traffic mirroring | No | No | Experimental | Go library only |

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
| pgprox, after `M113` | **0 dropped**, 0.2 s | **2 errors**, 3.8 s gap | 10 errors, 4.1 s gap, in-flight work answered after 30 s | **0 errors**, 0.3 s |
| pgprox, before `M113` | 41 clients dropped, 1.5 s | 3 errors, 3.9 s gap | 19 errors, 10 s gap | 3 dropped, 1.0 s |
| PgBouncer | 3,976 dropped, 15 s | 4,169 dropped, 15 s | in-flight work never answered | **0 errors**, 0.3 s |
| PgCat | 6 dropped, 0.4 s | 84 errors, 2.4 s | 92 errors, 3.1 s | 7 dropped, 0.3 s |
| PG Proxy | 123 dropped, 0.2 s | 2,239 dropped, 2.2 s | in-flight work never answered | 233 dropped, no pause |

Every pooler ran with its defaults. The first run found pgprox weak on a
restart and a switchover, and slow on a vanished host; `M113` fixed all
three, and the pgprox row after it is from a second run of the same harness:
[`run-2026-12-10-failover-m113.md`](internal/product/perf/run-2026-12-10-failover-m113.md).
No client lost its connection in any scenario.
[Failover and resilience](failover.md) explains what pgprox tells a client
in each case and why.

```bash
PGBOUNCER_BIN=... PGCAT_BIN=... PGPROXY_BIN=... FAILOVER_ROUNDS=3 scripts/failover.sh
```

## Speed

Each pooler pinned to one core of a 4-vCPU cloud VM, Postgres 16 on two
other cores, the client on the fourth, everything native and in plaintext,
three interleaved rounds, pgprox at `main` after `M110`. Every pooler is
capped at 60 upstream connections in transaction mode. One core each is the
fair comparison because PgBouncer is one thread; on more cores the
multi-threaded three would serve more, and PgBouncer would need more
processes. Client authentication is not the same in every arm: PgBouncer used
SCRAM, PgCat md5, PG Proxy trust (no client authentication), and pgprox's
token lookup ran in a separate sidecar process. PG Proxy's
`reset_mode: dynamic` was not measured. Medians of three rounds; the run
document has the ranges, which were mostly within 10% for CPU and up to 25%
for throughput.

### CPU per transaction

`pgbench -S`, the pooler's own user and kernel time per transaction, µs, with
user time alone in brackets. Lower is better. pgprox and PgBouncer are shown
both over TCP to Postgres and over its Unix socket, since a socket helps
whichever pooler uses it.

| | simple, 10 clients | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox | 20.0 (3.3) | 19.3 (4.9) | 21.3 (4.3) | 20.1 (5.9) | 23.9 (3.9) | 18.5 (4.6) |
| PgBouncer | **17.8** (1.4) | **17.7** (2.0) | **17.0** (1.8) | **19.1** (2.7) | **22.2** (2.0) | **14.6** (1.5) |
| pgprox, Unix socket | 17.7 (3.4) | 17.0 (4.7) | 18.3 (4.2) | 18.7 (5.9) | 20.7 (4.2) | 17.5 (4.7) |
| PgBouncer, Unix socket | **14.3** (1.4) | **15.7** (2.1) | **15.6** (1.9) | **17.2** (2.6) | **19.0** (2.4) | **12.3** (1.5) |
| PgCat | 26.4 (7.8) | 24.7 (8.9) | 42.6 (12.5) | 40.6 (14.7) | 31.3 (10.2) | 32.8 (12.6) |
| PG Proxy, `reset_mode: off` | 37.9 (14.0) | 33.4 (15.2) | 41.6 (18.0) | 41.0 (20.2) | 39.4 (16.1) | 39.8 (18.1) |
| PG Proxy, `reset_mode: always` | 48.7 (16.6) | 43.1 (20.3) | 53.5 (21.5) | 50.9 (26.3) | 56.9 (20.5) | 47.7 (22.9) |

Over TCP pgprox is 5 to 27% above PgBouncer, and the user-space part of the
gap is 1.9 to 3.2 µs per transaction, down from 3.0 to 5.4 before `M109` and
`M110`. Over the socket the gap is 8 to 42%.

### Throughput on one core

`pgbench -S`, transactions per second.

| | simple, 10 clients | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| Postgres direct | 49,208 | 38,211 | 40,137 | 31,278 | 95,005 | 66,012 |
| pgprox | 49,045 | 43,920 | 45,578 | 42,658 | 41,326 | 52,838 |
| PgBouncer | 51,064 | 44,907 | 52,824 | 37,837 | 44,173 | 67,061 |
| pgprox, Unix socket | 55,233 | 49,923 | 51,313 | 45,214 | 47,589 | 55,914 |
| PgBouncer, Unix socket | 63,745 | 46,342 | 55,413 | 40,949 | 51,781 | 76,831 |
| PgCat | 37,489 | 40,033 | 23,274 | 24,424 | 31,611 | 30,283 |
| PG Proxy, reset off | 26,187 | 29,538 | 23,700 | 24,056 | 25,149 | 25,057 |
| PG Proxy, reset always | 20,156 | 22,566 | 18,367 | 19,391 | 17,438 | 20,793 |

### A realistic paced load

The reference workload (`docs/internal/product/perf/workload.yaml`): a tenant
mix, reads and writes, transactions of 1 to 20 statements, think time between
them. 200 connections against the cap of 60, three rounds. Every arm served
about the same number of transactions, within 2%; in two of the three rounds
the database had headroom, and in the third every arm queued.

| | p50 | p99 | errors | upstream connections, peak | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox | 0.63 ms | **182 ms** | 0 | 35 to 60 | 11.1 MB | 151 µs |
| pgprox, Unix socket | 0.78 ms | **169 ms** | 0 | 34 to 60 | 10.8 MB | 151 µs |
| PgBouncer | 0.84 ms | 265 ms | 0 | 41 to 60 | 10.1 MB | 136 µs |
| PgBouncer, Unix socket | **0.60 ms** | 258 ms | 0 | 51 to 60 | 10.1 MB | **116 µs** |
| PgCat | 1.0 ms | 191 ms | 0 | 56 to 60 | 23.6 MB | 178 µs |
| PG Proxy, reset off | 0.90 ms | 272 ms | 56 | 60 | 47.8 MB | 270 µs |
| PG Proxy, reset always | 1.4 ms | 209 ms | 88 | 60 | 47.6 MB | 303 µs |

p50 moved between rounds by up to 3.7 times for pgprox (0.62 to 2.3 ms) and
1.7 times for PgBouncer, so read the p50 column as a tie between the two.
pgprox had the lowest median p99, though the rounds overlap: its own ran
146 to 283 ms.

At 2,000 connections every arm was saturated. pgprox and PgBouncer served
everyone with no errors, pgprox 24,660 transactions and PgBouncer 22,483
(24,070 over the socket) in one round each. PgCat failed 26,015 requests with
`AllServersDown` rather than queue them, and PG Proxy over 3,000 with the
server end closing.

An earlier run had pgprox holding 51 upstream connections against the others'
60. That was not reuse: it was a per-pool ceiling of 50 plus the primary's
demotion probe, and `M109` removed the ceiling; on a run the database bounds
it was worth 20% of throughput ([the run](internal/product/perf/run-2026-12-09-static-target.md)).
pgprox now reaches the whole cap when the load needs it.

### Memory

5,000 connections held open, almost idle, one measurement each.

| | RSS before | RSS with 5,000 | per connection |
| --- | --- | --- | --- |
| pgprox | **6.6 MB** | 47.4 MB | 8,554 bytes |
| PgBouncer | 9.5 MB | **15.1 MB** | **1,168 bytes** |
| PgCat | 12.7 MB | 174.7 MB | 33,966 bytes |
| PG Proxy, reset off | 25.8 MB | 139.7 MB | 23,877 bytes |
| PG Proxy, reset always | 25.6 MB | 141.3 MB | 24,248 bytes |

### Reproduce it

```bash
PGBOUNCER_BIN=/path/to/pgbouncer PGCAT_BIN=/path/to/pgcat PGPROXY_BIN=/path/to/pg-proxy \
  scripts/compare-native.sh
```

About an hour and a half on four cores. It starts its own Postgres, pins every
process, and writes one raw line per measurement under
`target/compare-native/out/`.
