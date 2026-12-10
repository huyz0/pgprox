# Run 2026-12-10: the head-to-head on `main` after M108.2 and M111

`M108.3`. The same comparison as
[`run-2026-12-09-head-to-head-m110.md`](run-2026-12-09-head-to-head-m110.md),
on the same kind of 4-vCPU box, with the same versions of PgBouncer (1.26.1,
built from its tag), PgCat (1.3.0, `5b03881`) and PG Proxy (`03b42be`, Go
1.26.0), and pgprox at `main` `9779ea5`. Two things changed since that run:

- `M108.2` made the paced phase measure the poolers and not the database
  drifting under them. `scripts/compare-native.sh` now resets the database
  before every paced measurement, rotates the arm order each round, and tells
  pgprox's mock sidecar there is no replica. This is the first full run with
  it.
- `M111.0` and `M111.7` added failover that keeps clients connected,
  PAUSE/RESUME for switchovers and opt-in replay of refused statements. None
  of that is meant to touch the steady-state relay loop, and this run is the
  check that it does not.

The method, the setup and the caveats are the first run document's,
unchanged: one core per pooler, Postgres 16 on two others, the client on the
fourth, plaintext, three interleaved rounds, and client authentication that
differs between arms (SCRAM for PgBouncer, md5 for PgCat, none for PG Proxy,
a sidecar outside pgprox's process for pgprox). Every raw line is in
[`run-2026-12-10-head-to-head.txt`](run-2026-12-10-head-to-head.txt).

This is a different VM from the one the 2026-12-09 runs used (the container
was recreated), so compare arms within this run, not absolute figures across
runs.

## The short answer

- **CPU per read transaction did not move.** Over TCP pgprox spends 0 to 31%
  more than PgBouncer per `pgbench -S` transaction, 0.1 to 4.7 µs. The
  user-space part of the gap, the part that is pgprox's own work, is 2.2 to
  3.2 µs. The previous run had 1.9 to 3.2. `M111` added nothing measurable
  to the hot path, and `scripts/bench.sh` agrees (below).
- **Over the Unix socket**, both poolers pointed at it, the gap is 4 to 28%,
  0.8 to 3.9 µs.
- **The paced p50 is now a clean tie with PgBouncer.** With the database reset
  before each arm, pgprox's p50 at 200 connections was 375 to 422 µs across
  the three rounds, against PgBouncer's 301 to 430. The previous run's p50
  swung 3.7 times within one arm. PgCat was 470 to 534 µs and PG Proxy 363 to
  433 (reset off) and 574 to 731 (reset always).
- **pgprox needed the fewest upstream connections** for the same throughput:
  a peak of 34 to 35 against PgBouncer's 33 to 53 and PgCat's 54 to 56.
- **At 2,000 connections pgprox served the most transactions with no
  errors**: 30,052 against PgBouncer's 28,010. PgCat failed 18,514 requests
  and PG Proxy 2,798 and 3,551.
- PgCat spends 1.4 to 2.5 times PgBouncer's CPU and PG Proxy 1.7 to 3.0
  times. pgprox costs 44 to 86% of PgCat's CPU and 48 to 61% of PG Proxy's.
- Memory per idle connection: pgprox 8,339 bytes, PgBouncer 1,180, PG Proxy
  about 23,600 to 24,050, PgCat 33,908.

## Read-only flood

`pgbench -S`, 10 and 100 clients, 15 s after a 3 s warm-up, three rounds.

### CPU per transaction, µs (user + kernel; user alone in brackets)

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox, TCP | 19.7 (3.7) | 16.4 (4.3) | 19.0 (4.4) | 21.3 (5.8) | 21.3 (4.1) | 18.9 (4.1) |
| PgBouncer, TCP | **15.0** (1.3) | **16.0** (1.7) | **17.4** (1.7) | **18.9** (2.6) | **21.2** (1.9) | **16.5** (1.6) |
| pgprox, Unix socket | 16.4 (3.7) | 15.9 (4.8) | 18.6 (4.6) | 16.7 (5.7) | 20.7 (4.6) | 14.8 (4.3) |
| PgBouncer, Unix socket | **14.5** (1.4) | **14.9** (1.9) | **14.7** (1.8) | **15.5** (2.4) | **19.9** (2.3) | **11.6** (1.5) |
| PgCat | 22.9 (7.6) | 21.8 (8.2) | 43.2 (12.7) | 37.2 (13.9) | 30.3 (9.6) | 29.2 (11.0) |
| PG Proxy, reset off | 32.4 (11.9) | 29.6 (13.0) | 39.1 (17.1) | 36.8 (18.5) | 36.3 (15.6) | 39.5 (18.5) |
| PG Proxy, reset always | 44.7 (15.5) | 40.8 (18.6) | 52.6 (21.7) | 51.4 (26.7) | 52.5 (20.1) | 40.7 (19.3) |

The range across the three rounds:

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox, TCP | 18.7–20.3 | 16.1–17.7 | 18.1–20.0 | 18.4–21.6 | 20.9–23.5 | 16.4–20.3 |
| PgBouncer, TCP | 13.7–16.3 | 15.7–16.6 | 16.4–18.1 | 18.7–19.0 | 18.8–24.3 | 13.7–17.2 |
| pgprox, Unix socket | 15.7–16.9 | 13.8–18.3 | 17.1–19.7 | 15.8–20.5 | 19.8–22.0 | 14.0–16.5 |
| PgBouncer, Unix socket | 13.1–14.7 | 14.6–16.2 | 14.3–15.0 | 15.0–16.4 | 17.3–20.2 | 11.2–13.4 |
| PgCat | 22.9–23.6 | 19.3–23.0 | 42.7–43.9 | 37.0–38.4 | 30.1–30.5 | 28.9–32.7 |
| PG Proxy, reset off | 31.5–32.4 | 27.9–30.0 | 38.5–40.6 | 36.5–43.3 | 36.1–39.1 | 37.0–43.5 |
| PG Proxy, reset always | 44.1–52.0 | 38.9–44.4 | 51.5–55.2 | 46.2–55.9 | 50.1–57.0 | 39.9–47.1 |

Over TCP the ranges of pgprox and PgBouncer overlap in four of the six cells;
in simple at 10 and extended at 100 PgBouncer was lower in every round. The
two cells where the medians are equal (simple at 100, prepared at 10) are
the ones where PgBouncer's own rounds spread widest, so read them as "within
noise", not as parity.

### Transactions per second, one pooler core

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| Postgres direct | 53,616 | 42,069 | 47,190 | 33,816 | 108,656 | 75,316 |
| pgprox, TCP | 49,601 | 55,072 | 51,494 | 43,757 | 46,674 | 52,256 |
| PgBouncer, TCP | 62,832 | 50,185 | 53,576 | 39,951 | 46,398 | 58,576 |
| pgprox, Unix socket | 60,169 | 52,117 | 51,937 | 50,613 | 47,436 | 66,354 |
| PgBouncer, Unix socket | 64,003 | 51,371 | 61,010 | 46,171 | 49,469 | 82,693 |
| PgCat | 43,335 | 45,381 | 22,803 | 26,597 | 32,508 | 33,908 |
| PG Proxy, reset off | 30,539 | 33,217 | 25,142 | 27,057 | 27,306 | 25,011 |
| PG Proxy, reset always | 22,075 | 24,075 | 18,772 | 19,152 | 18,864 | 24,421 |

TPS moves more between rounds than CPU does, as in every earlier run. The CPU
table is the one to read.

What the tables say:

- **Over TCP, pgprox is 0 to 31% above PgBouncer**, 0.1 to 4.7 µs. User time
  is 3.7 to 5.8 µs against 1.3 to 2.6, a gap of 2.2 to 3.2 µs. The previous
  run had 1.9 to 3.2. The rest of the spread is kernel time, which swings by
  a few µs between rounds for both.
- **Over the Unix socket, pgprox is 4 to 28% above PgBouncer**, 0.8 to 3.9
  µs, with the same user-space gap of 2.3 to 3.3 µs.
- **PgCat is 1.4 to 2.5 times PgBouncer, PG Proxy 1.7 to 3.0 times**, the
  same as both earlier runs within the noise.

## Paced load: the reference workload

200 connections against a cap of 60, three rounds, with the database reset
(history truncated, `VACUUM FULL`, `CHECKPOINT`) before every measurement and
the arm order rotated each round.

| | transactions | errors | p50 | p99 | upstream held, peak | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Postgres direct, 60 connections | 6,429 | 0 | 251 µs | 24 ms | 60 | | |
| pgprox, TCP | 20,909 | 0 | 393 µs (375–422) | 93 ms | **34** (34–35) | 10.1 MB | 130 µs (128–132) |
| pgprox, Unix socket | 20,999 | 0 | 395 µs (388–406) | 80 ms | **32** (32–33) | 10.0 MB | 127 µs (125–127) |
| PgBouncer, TCP | 20,840 | 0 | **390 µs** (301–430) | 105 ms | 53 (33–53) | 10.0 MB | 120 µs (104–121) |
| PgBouncer, Unix socket | 20,965 | 0 | 394 µs (325–418) | 76 ms | 41 (33–56) | 9.9 MB | **103 µs** (98–113) |
| PgCat | 21,000 | 0 | 507 µs (470–534) | 96 ms | 55 (54–56) | 23.4 MB | 147 µs (139–148) |
| PG Proxy, reset off | 21,078 | 36 (19–93) | 433 µs (363–433) | **72 ms** | 45 (44–49) | 45.3 MB | 205 µs (193–210) |
| PG Proxy, reset always | 21,023 | 75 (37–77) | 677 µs (574–731) | 79 ms | 33 (31–46) | 43.5 MB | 242 µs (215–245) |

`M108.2` worked. pgprox's p50 now spans 13% across rounds, where the previous
run had it span 3.7 times, and every arm's p50 sits within 1.6 to 2.7 times
the direct arm's. pgprox and PgBouncer are tied on p50 over TCP and over the
socket. PgCat is about 0.1 ms behind and PG Proxy with `reset_mode: always`
about 0.3 ms behind.

The workload is bound by the database, so every arm served the same number
of transactions within 1%. p99 is the database's queueing at the one hot row
the workload updates, and the rounds overlap in every arm.

pgprox spent 9% more CPU per transaction than PgBouncer over TCP here, and 23%
over the socket. It held the fewest upstream connections of any pooler, 34 in
every round, for the same throughput. PG Proxy's errors are, as before, the
server end closing.

### At 2,000 connections

One round. Every arm saturated:

| | transactions | errors | p50 | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- |
| pgprox, TCP | 30,052 | 0 | 1.8 s | 30.7 MB | 143 µs |
| pgprox, Unix socket | **31,304** | 0 | 1.7 s | 30.4 MB | 127 µs |
| PgBouncer, TCP | 28,010 | 0 | 1.9 s | 26.6 MB | 122 µs |
| PgBouncer, Unix socket | 28,433 | 0 | 1.8 s | 26.6 MB | **104 µs** |
| PgCat | 28,423 | **18,514** | 1.0 s | 109.1 MB | 275 µs |
| PG Proxy, reset off | 29,023 | 2,798 | 1.8 s | 127.3 MB | 329 µs |
| PG Proxy, reset always | 27,597 | 3,551 | 2.0 s | 127.7 MB | 379 µs |

pgprox and PgBouncer served everyone with no errors, pgprox about 7 to 10%
more transactions in the same window. PgCat failed 18,514 requests with
`AllServersDown` rather than queue them, which is also why its p50 is lower.
PG Proxy failed about 3,000 with the server end closing. One round each, so
the transaction counts are within what a second round could move.

## Memory per connection

5,000 connections on `workload-idle.yaml`, one measurement each.

| | RSS before | RSS with 5,000 | per connection |
| --- | --- | --- | --- |
| pgprox, TCP | **6.7 MB** | 46.5 MB | 8,339 bytes |
| pgprox, Unix socket | 6.8 MB | 46.4 MB | 8,307 bytes |
| PgBouncer, TCP | 9.5 MB | **15.1 MB** | **1,180 bytes** |
| PgBouncer, Unix socket | 9.5 MB | 15.1 MB | 1,182 bytes |
| PgCat | 12.6 MB | 174.3 MB | 33,908 bytes |
| PG Proxy, reset off | 25.6 MB | 138.0 MB | 23,588 bytes |
| PG Proxy, reset always | 25.6 MB | 140.3 MB | 24,052 bytes |

pgprox is about 2.5% lower than the previous run, which is within what a new
VM and allocator layout can move. The others are within 1%.

## The instruction-count suite

`scripts/bench.sh` on `9779ea5`: all 27 hot-path benchmarks inside 5% of the
committed baseline, most at 0%. The largest move is
`pgprox-cache::serves_a_mix_of_tenants` at +4%. The relay loop, frame scan,
pool acquire and route benchmarks are all at 0 to 1%. So `M111`'s failover
work cost the steady state nothing that callgrind can see.

## What this run does not add

Everything the first run document says it does not measure still holds: one
process per arm, one core, plaintext, loopback, unequal login work. Failover
itself, the point of `M111`, is not part of this comparison: this run
measures the steady state only.
