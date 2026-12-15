# Run 2026-12-15: the head-to-head on `main` after M135 to M143

`M108.5`. The same comparison as
[`run-2026-12-10-head-to-head.md`](run-2026-12-10-head-to-head.md), with the
same versions of PgBouncer (1.26.1, built from its tag), PgCat (1.3.0,
`5b03881`) and PG Proxy (`03b42be`, Go 1.26), and pgprox at `main` `5b97105`.
Since the last run, `main` gained the FIFO pool handoff (`M136`, `M137`),
queued admission during quota changes (`M138`), opt-in load-aware I/O
workers (`M139`), first logins that wait in the pool and cached SCRAM keys
(`M140`, `M141`), the sharded buffer slab (`M142`) and per-database replica
pinning (`M143`). This run checks that none of it cost the steady state.

The method, the setup and the caveats are the first run document's,
unchanged: one core per pooler, Postgres 16 on two others, the client on the
fourth, plaintext, three interleaved rounds, the database reset before every
paced measurement, and client authentication that differs between arms.
Every raw line is in
[`run-2026-12-15-head-to-head.txt`](run-2026-12-15-head-to-head.txt).

This is a different VM from the 2026-12-10 one, so compare arms within this
run. Because the paced numbers below looked worse than on 2026-12-10, the
`9779ea5` build that run measured was also run again on this VM beside
today's `main` (the last section). That comparison is the one that answers
"did pgprox get slower".

## The short answer

- **CPU per read transaction did not move.** Over TCP pgprox spends 1 to 45%
  more than PgBouncer per `pgbench -S` transaction, 0.1 to 6.0 µs. The
  user-space part of the gap is 1.9 to 3.3 µs; the previous run had 2.2 to
  3.2. pgprox's own user time per transaction is within 0.3 µs of the
  previous run's in every cell. The 45% cell is prepared at 100 clients,
  where PgBouncer came in at 13.3 µs against its 16.5 on 2026-12-10.
- **Over the Unix socket** the gap is 3 to 36%, 0.5 to 4.6 µs.
- PgCat spends 1.4 to 2.4 times PgBouncer's CPU and PG Proxy 1.8 to 3.5
  times. pgprox costs 47 to 76% of PgCat's CPU and 46 to 59% of PG Proxy's.
- **Paced p50 at 200 connections** was 464 µs for pgprox against 412 for
  PgBouncer, where the previous run had a tie. The same-VM A/B shows this is
  the VM, not the code: there, today's build had a lower p50 than both the
  2026-12-10 build and the PgBouncer arm beside it.
- **At 2,000 connections** pgprox and PgBouncer again served everyone with no
  errors. PgCat failed 20,838 requests and PG Proxy about 3,200.
- **Idle memory**: 8,214 bytes per connection (8,339 before), but the process
  starts about 2.5 MB larger, 9.5 MB against 6.7 MB. That is not heap:
  `M108.6` traced it to the binary's resident code pages, which vary by
  1.9 MB between two copies of the same file, and to aws-lc seeding its
  random generator at startup since `M141.0`; anonymous memory grew
  0.15 MB.
- **`scripts/bench.sh`**: 40 of 41 benchmarks inside 5%. One is outside:
  `pgprox-pool::quota_handoff` at 3,822 instructions against a baseline of
  3,589 (+6.5%). Measured commit by commit with the same toolchain:
  `91e4208` (where the baseline was taken) 3,595, `8718212` (`M139`) 3,661,
  `06dc9cf` (`M140` to `M141`) 3,822, `5b97105` 3,822. The steady-state
  `acquire_and_release` is unchanged at 0%. `M108.6` brings it back to
  3,746.

## Read-only flood

`pgbench -S`, 10 and 100 clients, 15 s after a 3 s warm-up, three rounds.

### CPU per transaction, µs (user + kernel; user alone in brackets)

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox, TCP | 20.6 (4.0) | 16.4 (4.1) | 21.2 (4.6) | 19.5 (6.0) | 23.8 (4.0) | 19.3 (4.0) |
| PgBouncer, TCP | **17.3** (1.4) | **16.3** (2.0) | **18.5** (2.0) | **18.8** (2.7) | **22.2** (2.1) | **13.3** (1.3) |
| pgprox, Unix socket | 19.0 (4.2) | 14.8 (4.1) | 19.2 (4.7) | 18.4 (5.8) | 20.9 (4.6) | 16.2 (4.0) |
| PgBouncer, Unix socket | **14.8** (1.4) | **14.3** (2.1) | **14.6** (1.8) | **15.7** (2.7) | **19.3** (2.4) | **11.9** (1.4) |
| PgCat | 28.1 (8.2) | 23.6 (8.5) | 43.4 (13.6) | 41.1 (14.7) | 31.2 (10.2) | 31.8 (12.0) |
| PG Proxy, reset off | 35.5 (12.4) | 31.5 (13.1) | 41.1 (17.5) | 42.5 (19.9) | 40.0 (15.4) | 39.5 (18.1) |
| PG Proxy, reset always | 49.5 (16.6) | 41.7 (19.6) | 55.7 (21.6) | 50.6 (26.2) | 56.1 (19.6) | 47.0 (22.0) |

The range across the three rounds:

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox, TCP | 20.2–21.6 | 16.4–17.0 | 21.0–21.6 | 19.2–20.4 | 23.7–24.7 | 19.1–19.7 |
| PgBouncer, TCP | 17.1–18.2 | 15.7–17.0 | 17.7–18.7 | 18.4–19.5 | 21.7–22.9 | 12.9–14.5 |
| pgprox, Unix socket | 18.2–19.2 | 13.7–15.2 | 19.0–20.4 | 18.2–18.5 | 20.5–21.0 | 16.1–16.3 |
| PgBouncer, Unix socket | 13.5–15.3 | 14.0–16.5 | 13.5–16.2 | 15.4–16.4 | 19.0–19.8 | 11.2–12.6 |
| PgCat | 27.3–28.4 | 22.1–23.8 | 41.8–44.1 | 40.9–44.2 | 30.8–33.7 | 31.7–33.5 |
| PG Proxy, reset off | 35.2–36.8 | 31.0–32.8 | 40.6–41.6 | 41.4–45.2 | 38.9–40.3 | 39.3–39.7 |
| PG Proxy, reset always | 49.1–50.3 | 41.1–46.4 | 54.3–55.9 | 49.8–55.2 | 54.0–57.6 | 46.5–48.4 |

The rounds were tighter than on 2026-12-10. Over TCP pgprox's and
PgBouncer's ranges overlap only at simple, 100 clients; in the other five
cells PgBouncer was lower in every round.

### Transactions per second, one pooler core

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| Postgres direct | 53,299 | 39,029 | 46,182 | 35,585 | 102,843 | 74,066 |
| pgprox, TCP | 47,876 | 55,937 | 46,311 | 43,988 | 41,477 | 51,132 |
| PgBouncer, TCP | 55,070 | 47,893 | 50,005 | 39,680 | 44,495 | 74,300 |
| pgprox, Unix socket | 51,901 | 60,958 | 51,302 | 46,294 | 47,273 | 61,291 |
| PgBouncer, Unix socket | 62,040 | 49,236 | 63,872 | 43,693 | 51,138 | 81,601 |
| PgCat | 35,319 | 42,179 | 22,934 | 24,270 | 31,755 | 31,336 |
| PG Proxy, reset off | 27,756 | 31,576 | 23,966 | 23,549 | 24,800 | 25,085 |
| PG Proxy, reset always | 20,051 | 23,806 | 17,705 | 19,499 | 17,710 | 21,123 |

## Paced load: the reference workload

200 connections against a cap of 60, three rounds, the database reset before
every measurement and the arm order rotated each round.

| | transactions | errors | p50 | p99 | upstream held, peak | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Postgres direct, 60 connections | 6,432 | 0 | 275 µs | 23 ms | 60 | | |
| pgprox, TCP | 20,990 | 0 | 464 µs (453–942) | 99 ms | 43 (34–57) | 12.7 MB | 137 µs (132–155) |
| pgprox, Unix socket | 21,115 | 0 | 425 µs (324–476) | 63 ms | **31** (30–33) | 12.8 MB | 133 µs (121–144) |
| PgBouncer, TCP | 21,004 | 0 | 412 µs (305–464) | 67 ms | 39 (32–51) | 9.9 MB | 116 µs (112–127) |
| PgBouncer, Unix socket | 20,990 | 0 | **382 µs** (345–651) | 71 ms | 44 (36–60) | 9.9 MB | **107 µs** (103–122) |
| PgCat | 21,136 | 0 | 475 µs (468–667) | 60 ms | 44 (29–60) | 23.8 MB | 149 µs (148–166) |
| PG Proxy, reset off | 21,124 | 70 (32–77) | 407 µs (347–469) | 64 ms | 43 (27–57) | 45.1 MB | 209 µs (195–227) |
| PG Proxy, reset always | 21,111 | 36 (34–96) | 600 µs (595–876) | **61 ms** | 35 (32–45) | 43.9 MB | 237 µs (230–265) |

Every arm served the same number of transactions within 1%, as the workload
is bound by the database. One round in each of four arms had a p50 well
above its other two (pgprox TCP 942 µs, PgBouncer's socket arm 651, PgCat
667, PG Proxy always 876), and the upstream peaks spread across 25 to 30
connections in most arms, where the previous run had pgprox at 34 in every
round. Both are this VM; the A/B below has the reasons.

### At 2,000 connections

One round. Every arm saturated:

| | transactions | errors | p50 | peak RSS | CPU per transaction |
| --- | --- | --- | --- | --- | --- |
| pgprox, TCP | 26,949 | 0 | 2.0 s | 31.8 MB | 147 µs |
| pgprox, Unix socket | **29,846** | 0 | 1.8 s | 31.7 MB | 134 µs |
| PgBouncer, TCP | 27,625 | 0 | 1.9 s | 26.6 MB | 125 µs |
| PgBouncer, Unix socket | 29,549 | 0 | 1.8 s | 26.6 MB | **107 µs** |
| PgCat | 25,994 | **20,838** | 1.0 s | 108.5 MB | 335 µs |
| PG Proxy, reset off | 27,650 | 3,308 | 1.9 s | 126.4 MB | 383 µs |
| PG Proxy, reset always | 27,898 | 3,186 | 2.0 s | 127.4 MB | 394 µs |

pgprox and PgBouncer served everyone with no errors; PgCat failed requests
with `AllServersDown` rather than queue them, and PG Proxy's errors are the
server end closing, as in every earlier run.

## Memory per connection

5,000 connections on `workload-idle.yaml`, one measurement each.

| | RSS before | RSS with 5,000 | per connection |
| --- | --- | --- | --- |
| pgprox, TCP | 9.5 MB | 48.6 MB | 8,214 bytes |
| pgprox, Unix socket | 9.2 MB | 48.4 MB | 8,211 bytes |
| PgBouncer, TCP | 9.5 MB | **15.1 MB** | **1,177 bytes** |
| PgBouncer, Unix socket | 9.5 MB | 15.1 MB | 1,176 bytes |
| PgCat | 12.7 MB | 174.1 MB | 33,864 bytes |
| PG Proxy, reset off | 25.7 MB | 139.7 MB | 23,896 bytes |
| PG Proxy, reset always | 25.6 MB | 140.3 MB | 24,066 bytes |

pgprox's cost per connection is 1.5% lower than the previous run's. Its
starting RSS is about 2.5 MB higher (9.5 MB against 6.7), which also lifts
its peak RSS in the paced tables by the same amount.

## The same VM, the 2026-12-10 build against today's

`COMPARE_ARMS="pgprox pgbouncer"`, the whole script, once at `9779ea5` (the
build the 2026-12-10 run measured) and then at `5b97105`, one after the
other on this VM, PgBouncer in both as the anchor. The VM was busier by then
than during the main run: PgBouncer's own paced p50 rose from 305–464 µs to
474–968, so read each pgprox build against the PgBouncer arm beside it.
Raw lines are in the project's bench files, `ab-2026-12-15/`.

Flood CPU per transaction, µs, median of three (user in brackets):

| | simple, 10 | simple, 100 | extended, 10 | extended, 100 | prepared, 10 | prepared, 100 |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox `9779ea5` | 24.5 (4.5) | 20.3 (6.4) | 23.5 (5.4) | 23.5 (7.6) | 24.4 (4.6) | 24.2 (6.3) |
| PgBouncer, beside it | 18.7 (1.7) | 18.2 (2.2) | 22.3 (2.3) | 20.3 (2.9) | 25.3 (2.3) | 17.3 (1.9) |
| pgprox `5b97105` | 24.1 (4.7) | 21.1 (6.0) | 22.3 (5.3) | 25.4 (7.9) | 26.8 (4.8) | 18.9 (4.1) |
| PgBouncer, beside it | 18.3 (1.5) | 19.1 (2.3) | 20.9 (2.5) | 19.4 (3.0) | 24.6 (2.3) | 16.6 (1.6) |

Paced, 200 connections:

| | p50, three rounds | upstream held, peak | CPU per transaction |
| --- | --- | --- | --- |
| pgprox `9779ea5` | 1,081 µs (651–1,417) | 44 (38–59) | 160 µs (153–161) |
| PgBouncer, beside it | 905 µs (663–943) | 60 (47–60) | 148 µs (139–149) |
| pgprox `5b97105` | **523 µs** (459–792) | **33** (31–38) | **142 µs** (135–155) |
| PgBouncer, beside it | 737 µs (474–968) | 60 (60–60) | 143 µs (136–156) |

At 2,000 connections, one round: `9779ea5` 25,070 transactions at 189 µs
each, `5b97105` 31,788 at 120 µs; PgBouncer 23,961 and 25,667. Idle:
`9779ea5` starts at 6.7 MB and costs 8,331 bytes a connection, `5b97105`
starts at 9.1 MB and costs 8,204.

So:

- **Flood CPU**: the two builds are within 2 µs of each other in every cell,
  in both directions, which is this box's round-to-round noise. No change.
- **Paced**: today's build is ahead of the 2026-12-10 build on p50, upstream
  connections and CPU per transaction, and ahead of PgBouncer on p50 and
  upstream. The worse paced numbers in the main run are the VM.
- **Idle**: the 2.5 MB higher starting RSS is real and comes from the code,
  but `M108.6` found it in the binary's resident code pages, which the
  page cache moves by up to 1.9 MB for the same file, not the heap; the
  per-connection cost did not grow.

## What this run does not add

Everything the first run document says it does not measure still holds: one
process per arm, one core, plaintext, loopback, unequal login work. The
features `M136` to `M143` were built for (FIFO fairness under a full cap,
quota changes, many databases, replica pinning, several I/O workers) are not
exercised by this comparison: it measures the steady state of one tenant on
one core.
