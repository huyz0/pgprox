# Run 2026-12-09, evening: the head-to-head again, after M109 and M110

`M108.1`. The same comparison as
[`run-2026-12-09-head-to-head.md`](run-2026-12-09-head-to-head.md), on the
same box, with the same binaries for PgBouncer 1.26.1, PgCat 1.3.0 and PG
Proxy, and pgprox at `main` `19ec176`. Since the first run, `M109` made what a
one-node deployment does not use cost nothing and let a pool reach the whole
cap, `M109.6` counted the health probes' connections against the cap, and
`M110` cut about 9% of the instructions per frame in the relay loop.

This time `scripts/compare-native.sh` ran the whole thing in one go, so
PgBouncer over the Unix socket is in the same run as everything else rather
than in a second one. The method, the setup and the caveats are the first run
document's, unchanged: one core per pooler, Postgres 16 on two others, the
client on the fourth, plaintext, three interleaved rounds, and client
authentication that differs between arms (SCRAM for PgBouncer, md5 for PgCat,
none for PG Proxy, a sidecar outside pgprox's process for pgprox). Every raw
line is in [`run-2026-12-09-head-to-head-m110.txt`](run-2026-12-09-head-to-head-m110.txt).

## The short answer

Over TCP pgprox now spends 5 to 27% more CPU per `pgbench -S` transaction
than PgBouncer, 1.0 to 4.3 µs, against 5 to 35% in the first run. The part
that is pgprox's own work, user space, is 1.9 to 3.2 µs above PgBouncer's in
this run where it was 3.0 to 5.4 in the first: about 40% of the gap closed.
Over the Unix socket, both pointed at it, the gap is 8 to 42%, 1.3 to 5.2
µs: the socket saves each of them a similar 1 to 3.5 µs, which is a larger
share of PgBouncer's smaller total.

PgCat spends 1.4 to 2.5 times PgBouncer's CPU and PG Proxy 1.8 to 3.3 times;
pgprox costs 50 to 78% of PgCat's and 39 to 61% of PG Proxy's.

Memory per idle connection moved little: pgprox 8,554 bytes, PgBouncer
1,168, PG Proxy about 24,000, PgCat 33,966.

pgprox no longer stops at 51 upstream connections. `M109.4` lets a pool
reach the whole cap, and under the paced load it peaked anywhere from 35 to
60, a range similar to PgBouncer's 41 to 60.

## The box was quicker this time, so compare within a run

Every arm read lower CPU and higher throughput than in the first run, the
database too: Postgres direct served 49,208 simple transactions a second at
10 clients against 41,723 before. The VM's neighbours were quieter. So the
absolute figures here are not comparable with the first run's, and the paced
load in particular was a different workload in effect (below). What is
comparable is one arm against another inside the same run, and the user-space
gap between pgprox and PgBouncer, which a quieter kernel does not move much.

## Read-only flood

`pgbench -S`, 10 and 100 clients, 15 s after a 3 s warm-up, three rounds.

### CPU per transaction, µs (user + kernel; user alone in brackets)

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox, TCP | 20.0 (3.3) | 19.3 (4.9) | 21.3 (4.3) | 20.1 (5.9) | 23.9 (3.9) | 18.5 (4.6) |
| PgBouncer, TCP | **17.8** (1.4) | **17.7** (2.0) | **17.0** (1.8) | **19.1** (2.7) | **22.2** (2.0) | **14.6** (1.5) |
| pgprox, Unix socket | 17.7 (3.4) | 17.0 (4.7) | 18.3 (4.2) | 18.7 (5.9) | 20.7 (4.2) | 17.5 (4.7) |
| PgBouncer, Unix socket | **14.3** (1.4) | **15.7** (2.1) | **15.6** (1.9) | **17.2** (2.6) | **19.0** (2.4) | **12.3** (1.5) |
| PgCat | 26.4 (7.8) | 24.7 (8.9) | 42.6 (12.5) | 40.6 (14.7) | 31.3 (10.2) | 32.8 (12.6) |
| PG Proxy, reset off | 37.9 (14.0) | 33.4 (15.2) | 41.6 (18.0) | 41.0 (20.2) | 39.4 (16.1) | 39.8 (18.1) |
| PG Proxy, reset always | 48.7 (16.6) | 43.1 (20.3) | 53.5 (21.5) | 50.9 (26.3) | 56.9 (20.5) | 47.7 (22.9) |

The range across the three rounds:

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox, TCP | 19.7–20.1 | 18.0–19.6 | 21.2–22.0 | 19.0–20.8 | 23.6–24.7 | 18.0–21.1 |
| PgBouncer, TCP | 17.4–18.7 | 16.7–18.6 | 16.8–19.7 | 19.0–21.4 | 21.5–22.6 | 14.3–17.0 |
| pgprox, Unix socket | 17.2–18.1 | 15.8–17.1 | 17.9–20.6 | 17.9–18.7 | 19.9–20.7 | 15.3–17.8 |
| PgBouncer, Unix socket | 14.1–16.5 | 15.0–16.4 | 15.2–16.4 | 16.8–18.2 | 18.6–21.1 | 11.0–13.2 |
| PgCat | 26.0–27.5 | 22.2–26.2 | 40.7–44.4 | 36.5–43.6 | 30.0–33.5 | 31.8–33.8 |
| PG Proxy, reset off | 34.1–38.7 | 30.0–33.7 | 40.4–43.6 | 37.9–42.6 | 39.3–42.1 | 37.8–42.9 |
| PG Proxy, reset always | 48.1–51.5 | 42.1–49.4 | 52.7–55.8 | 49.5–54.0 | 55.1–58.5 | 47.5–48.8 |

The rounds agreed more closely this time, mostly within 10% and at most 20%.
Over TCP the ranges of pgprox and PgBouncer overlap in two cells (simple and
extended at 100 clients); in the other four PgBouncer was lower in every
round.

### Transactions per second, one pooler core

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| Postgres direct | 49,208 | 38,211 | 40,137 | 31,278 | 95,005 | 66,012 |
| pgprox, TCP | 49,045 | 43,920 | 45,578 | 42,658 | 41,326 | 52,838 |
| PgBouncer, TCP | 51,064 | 44,907 | 52,824 | 37,837 | 44,173 | 67,061 |
| pgprox, Unix socket | 55,233 | 49,923 | 51,313 | 45,214 | 47,589 | 55,914 |
| PgBouncer, Unix socket | 63,745 | 46,342 | 55,413 | 40,949 | 51,781 | 76,831 |
| PgCat | 37,489 | 40,033 | 23,274 | 24,424 | 31,611 | 30,283 |
| PG Proxy, reset off | 26,187 | 29,538 | 23,700 | 24,056 | 25,149 | 25,057 |
| PG Proxy, reset always | 20,156 | 22,566 | 18,367 | 19,391 | 17,438 | 20,793 |

Pooler TPS still moved by up to 25% between rounds in some cells, Postgres
direct up to 29% (PgBouncer over the
socket, prepared at 100: 71,463 to 89,065); the CPU table is the steadier one.

What the tables say:

- **Over TCP, pgprox is 5 to 27% above PgBouncer**, 1.0 to 4.3 µs. Kernel
  time is within 2.7 µs either way, lower than PgBouncer's in three cells. User
  time is 3.3 to 5.9 µs against 1.4 to 2.7: a gap of 1.9 to 3.2 µs, down from
  3.0 to 5.4 in the first run. That is `M109` and `M110`.
- **Over the Unix socket, pgprox is 8 to 42% above PgBouncer**, 1.3 to 5.2
  µs. The socket saved PgBouncer 1.4 to 3.5 µs per transaction and pgprox 1.0
  to 3.2, about the same, so the percentage gap widens on PgBouncer's
  smaller total.
- **PgCat is 1.4 to 2.5 times PgBouncer, PG Proxy 1.8 to 3.3 times**, as in
  the first run within the noise.

## Paced load: the reference workload

200 connections against a cap of 60, three rounds. The quieter box changed
what this workload measures. In the first run the database was saturated, its
writes queued on one row, and every arm's p50 was 2.7 to 4.6 ms. This time
two of the three rounds left the database headroom, p50 fell to about 0.5 to
1.5 ms, and only round 3 queued again (pgprox's p50 rose 2.9 to 3.7 times in it,
PgBouncer's and PgCat's up to 1.7 times, PG Proxy's barely or not at all). The medians below are dominated by the two quiet rounds.

That round-to-round swing is the database drifting, not the poolers: the
workload's writes leave dead tuples and history rows behind, and this run did
not clear them between arms, which ran in the same order every round. Since
`M108.2`, `scripts/compare-native.sh` resets the database before every paced
measurement and rotates the arm order, so read these p50s as indicative.

| | transactions | errors | p50 | p99 | upstream held, peak | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Postgres direct, 60 connections | 6,418 | 0 | 301 µs | 30 ms | 60 | | |
| pgprox, TCP | 20,420 | 0 | 0.63 ms (0.62–2.3) | 182 ms | 49 (35–60) | 11.1 MB | 151 µs (145–160) |
| pgprox, Unix socket | 20,485 | 0 | 0.78 ms (0.66–1.9) | 169 ms | 37 (34–60) | 10.8 MB | 151 µs (151–155) |
| PgBouncer, TCP | 20,069 | 0 | 0.84 ms (0.51–0.86) | 265 ms | 60 (41–60) | 10.1 MB | 136 µs (128–152) |
| PgBouncer, Unix socket | 20,282 | 0 | 0.60 ms (0.44–0.82) | 258 ms | 60 (51–60) | 10.1 MB | **116 µs** (113–119) |
| PgCat | 20,483 | 0 | 1.0 ms (1.0–1.5) | 191 ms | 60 (56–60) | 23.6 MB | 178 µs (170–179) |
| PG Proxy, reset off | 20,126 | 56 (33–82) | 0.90 ms (0.86–1.0) | 272 ms | 60 | 47.8 MB | 270 µs (260–277) |
| PG Proxy, reset always | 20,269 | 88 (37–91) | 1.4 ms (1.2–1.5) | 209 ms | 60 | 47.6 MB | 303 µs (275–305) |

Over TCP pgprox spent 11% more CPU per transaction than PgBouncer here, 17%
in the first run; over the socket 30%. Its median p50 is below PgBouncer's
over TCP and above it over the socket, with the rounds overlapping either way,
and its p99 is lower than PgBouncer's, PG Proxy's and PgCat's. PG Proxy's errors are, as before, the server end
closing.

The upstream column is a peak sampled every 2 s. With the database not
saturated, only the PG Proxy arms held all 60 in every round, and pgprox's peak is no
longer pinned at 51: `M109.4` lets a pool reach the whole cap, and in the
congested round it did.

### At 2,000 connections

One round. Every arm saturated:

| | transactions | errors | p50 | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- |
| pgprox, TCP | **24,660** | 0 | 2.3 s | 31.3 MB | 182 µs |
| pgprox, Unix socket | 24,172 | 0 | 2.3 s | 31.2 MB | 173 µs |
| PgBouncer, TCP | 22,483 | 0 | 2.5 s | 26.7 MB | 152 µs |
| PgBouncer, Unix socket | 24,070 | 0 | 2.3 s | 26.7 MB | **118 µs** |
| PgCat | 20,678 | **26,015** | 1.0 s | 108.6 MB | 482 µs |
| PG Proxy, reset off | 22,841 | 4,111 | 2.4 s | 128.0 MB | 430 µs |
| PG Proxy, reset always | 24,592 | 3,146 | 2.3 s | 128.0 MB | 439 µs |

pgprox and PgBouncer served everyone with no errors; PgCat failed 26,015
requests with `AllServersDown` and PG Proxy over 3,000 with the server end
closing, as in the first run. One round each, so the transaction counts are
within what a second round could move.

## Memory per connection

5,000 connections on `workload-idle.yaml`, one measurement each.

| | RSS before | RSS with 5,000 | per connection |
| --- | --- | --- | --- |
| pgprox, TCP | 6.6 MB | 47.4 MB | 8,554 bytes |
| pgprox, Unix socket | 6.5 MB | 47.3 MB | 8,551 bytes |
| PgBouncer, TCP | 9.5 MB | 15.1 MB | **1,168 bytes** |
| PgBouncer, Unix socket | 9.5 MB | 15.1 MB | 1,166 bytes |
| PgCat | 12.7 MB | 174.7 MB | 33,966 bytes |
| PG Proxy, reset off | 25.8 MB | 139.7 MB | 23,877 bytes |
| PG Proxy, reset always | 25.6 MB | 141.3 MB | 24,248 bytes |

pgprox and PgCat are within a percent of the first run, PG Proxy 1 to 2%
higher and PgBouncer 5% lower; none of `M109` or `M110` was about memory.

## The instruction-count suite

`scripts/bench.sh` on `19ec176`: all 26 hot-path benchmarks inside 5% of the
committed baseline, which `M110` rewrote for the frames it moved.

## What this run does not add

Everything the first run document says it does not measure still holds: one
process per arm, one core, plaintext, loopback, unequal login work.
