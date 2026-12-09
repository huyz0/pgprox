---
title: Compared with other poolers
description: "pgprox next to PgBouncer, PgCat and Datadog's PG Proxy: what each one does, and how fast each one is on the same machine."
---

Four transaction poolers for Postgres, side by side: what each one does, and
what each one costs per transaction on the same box. The features come from
each project's own documentation and source as of December 2026. The numbers
come from one run, described in full in
[`run-2026-12-09-head-to-head.md`](internal/product/perf/run-2026-12-09-head-to-head.md).

The short version: **PgBouncer is the one to beat on CPU and memory, and the
right answer for one database with a handful of static roles.** pgprox is
for the case the others do not cover, where every tenant has its own database
and credentials, those arrive as a token, and the upstream cap has to hold
across several proxy nodes. On CPU per transaction pgprox is 5 to 35% above
PgBouncer over TCP and well below PgCat and PG Proxy; on memory per connection
it is seven times PgBouncer's, a quarter of PgCat's and about 37% of PG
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
| Primary demotion | Detected; stale grants dropped and the token service asked where the primary went | No | No; health checks ban unhealthy replicas | No |
| Admin console | `SHOW` commands with PgBouncer's columns, and HTTP | Yes | Yes, PgBouncer-compatible | No |
| Metrics | Prometheus | Through `SHOW` and an exporter | Prometheus | OpenTelemetry or Datadog, with query traces |

The cells in bold are what pgprox exists for. Everything else is either table
stakes or something one of the others does better: PgBouncer's breadth of
authentication methods and twenty years of production use, PgCat's sharding,
PG Proxy's embeddable library and tracing. [Features and limits](features.md)
has what pgprox does in detail, and [Migrating from PgBouncer](migrating-from-pgbouncer.md)
maps `pgbouncer.ini` setting by setting.

## Speed

Each pooler pinned to one core of a 4-vCPU cloud VM, Postgres 16 on two
other cores, the client on the fourth, everything native and in plaintext,
three interleaved rounds. Every pooler is capped at 60 upstream connections in
transaction mode. One core each is the fair comparison because PgBouncer is
one thread; on more cores the multi-threaded three would serve more, and
PgBouncer would need more processes. Client authentication is not the same
in every arm: PgBouncer used SCRAM, PgCat md5, PG Proxy trust (no client
authentication), and pgprox's token lookup ran in a separate sidecar process.
PG Proxy's `reset_mode: dynamic` was not measured. Medians of three rounds;
the run document has the ranges, and the round-to-round noise is up to 26%
for CPU and 36% for throughput.

### CPU per transaction

`pgbench -S`, the pooler's own user and kernel time per transaction, µs.
Lower is better.

| | simple, 10 clients | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox | 22.4 | 22.5 | 25.0 | 27.0 | 26.3 | 24.5 |
| pgprox, Unix socket to Postgres | 20.1 | 20.3 | 21.2 | 22.8 | 23.6 | 19.9 |
| PgBouncer | **19.1** | **21.4** | **19.8** | **22.0** | **24.8** | **18.1** |
| PgCat | 30.3 | 28.0 | 46.5 | 42.4 | 35.5 | 34.5 |
| PG Proxy, `reset_mode: off` | 36.1 | 35.2 | 42.9 | 41.5 | 45.1 | 43.0 |
| PG Proxy, `reset_mode: always` | 52.9 | 48.6 | 62.6 | 57.7 | 60.1 | 52.8 |

pgprox's Unix-socket row is from the same run as the rest, with PgBouncer on
TCP. PgBouncer can use the socket too, and a socket helps whichever pooler
uses it, so the fair pairing is a second run with both on it:

| µs per transaction | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox, Unix socket | 21.3 (5.0) | 22.2 (7.0) | 22.8 (6.0) | 24.0 (8.7) | 24.9 (6.0) | 23.1 (7.8) |
| PgBouncer, Unix socket | **18.2** (2.0) | **21.3** (3.3) | **19.5** (2.6) | **22.3** (3.7) | **21.7** (2.6) | **15.0** (2.1) |

User time alone in brackets.

### Throughput on one core

`pgbench -S`, transactions per second. Round to round an arm moved by up to
36%, so read differences under that as noise.

| | simple, 10 clients | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| Postgres direct | 41,723 | 34,204 | 37,100 | 29,171 | 76,044 | 58,679 |
| pgprox | 42,411 | 38,405 | 37,622 | 32,282 | 37,148 | 39,612 |
| pgprox, Unix socket to Postgres | 47,471 | 41,948 | 44,200 | 38,073 | 41,595 | 49,005 |
| PgBouncer | 48,240 | 36,805 | 41,337 | 34,382 | 39,313 | 53,576 |
| PgCat | 32,268 | 35,007 | 21,209 | 23,189 | 27,685 | 28,576 |
| PG Proxy, reset off | 27,074 | 28,041 | 22,671 | 23,715 | 21,797 | 23,020 |
| PG Proxy, reset always | 18,067 | 20,157 | 15,403 | 17,002 | 16,192 | 18,719 |

### A realistic paced load

The reference workload (`docs/internal/product/perf/workload.yaml`): a tenant
mix, reads and writes, transactions of 1 to 20 statements, think time between
them. 200 connections against the cap of 60, three rounds. The database is
the bottleneck here, so every arm served about the same number of
transactions, within 6%.

| | p50 | p99 | errors | upstream connections held | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox | 4.3 ms | 415 ms | 0 | **51** | 10.4 MB | 200 µs |
| pgprox, Unix socket | 3.6 ms | 357 ms | 0 | **51** | 10.3 MB | 185 µs |
| PgBouncer | **2.7 ms** | 484 ms | 0 | 60 | 10.3 MB | **171 µs** |
| PgCat | 2.8 ms | 446 ms | 0 | 60 | 23.7 MB | 228 µs |
| PG Proxy, reset off | 3.3 ms | 553 ms | 92 | 60 | 47.5 MB | 348 µs |
| PG Proxy, reset always | 4.6 ms | 620 ms | 37 | 60 | 47.8 MB | 385 µs |

At 2,000 connections every arm was saturated and pgprox, PgBouncer and PG
Proxy queued about 3 s at the median. pgprox and PgBouncer served everyone with
no errors. PgCat's median was 1 s because it failed 29,415 requests with
`AllServersDown` rather than queue them, and PG Proxy failed over 4,000 with
the server end closing.

pgprox's 51 upstream connections against 60 came with a p50 the highest of
the TCP arms but one, and the lowest p99. That was not reuse: it was a per-pool ceiling of 50 plus the primary's demotion probe, and `M109` removed the ceiling; on a run the database bounds it was worth 20% of throughput ([the run](internal/product/perf/run-2026-12-09-static-target.md)).

### Memory

5,000 connections held open, almost idle, one measurement each.

| | RSS before | RSS with 5,000 | per connection |
| --- | --- | --- | --- |
| pgprox | **6.6 MB** | 47.3 MB | 8,540 bytes |
| PgBouncer | 9.3 MB | **15.2 MB** | **1,225 bytes** |
| PgCat | 12.3 MB | 174.2 MB | 33,955 bytes |
| PG Proxy, reset off | 26.5 MB | 138.2 MB | 23,428 bytes |
| PG Proxy, reset always | 25.6 MB | 139.9 MB | 23,973 bytes |

### Reproduce it

```bash
PGBOUNCER_BIN=/path/to/pgbouncer PGCAT_BIN=/path/to/pgcat PGPROXY_BIN=/path/to/pg-proxy \
  scripts/compare-native.sh
```

About an hour and a half on four cores, the Unix-socket pairing included. It starts its own Postgres, pins every
process, and writes one raw line per measurement under
`target/compare-native/out/`.
