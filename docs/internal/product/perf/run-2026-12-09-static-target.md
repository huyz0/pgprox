# Run 2026-12-09: one node, one database, and what it should not pay for

`M109`. The question was whether pgprox should have a single-target or static
mode for the deployment one PgBouncer serves: one node in front of one
Postgres, no replicas, no cache, nothing to route. A second question came
from the head-to-head run: why pgprox held 51 upstream connections at 200
clients where PgBouncer and PgCat held 60 against the same cap.

The short answers. A separate mode is not worth having: everything such a
mode would switch off costs about 6% of a read transaction's instructions,
and most of that can be had without a mode, by making each feature cost
nothing to a deployment that does not use it. The 51 was a ceiling, not
better reuse, and it cost 20% of throughput on a workload bound by the
database.

## Setup

The same as `M107`'s run: one 4-vCPU cloud container, Postgres 16 and
`pgbench` from apt on loopback, PgBouncer 1.x from apt, the release binary
(fat LTO, one codegen unit, `debug = "line-tables-only"`) on one tokio worker
with the mock sidecar. Callgrind counts the whole process over 8,000
transactions after 800 of warm-up and divides.

One correction to the earlier runs. The mock sidecar names a replica,
`db-1-replica.internal:5432`, unless `PGPROX_MOCK_REPLICAS` says otherwise,
and the bench scripts never said otherwise. So every run before this one
measured a grant with a replica nobody could reach: the route decision had a
replica set to consult, and the replica poller kept failing in the
background. The numbers below say which shape they are. "No replica" sets
`PGPROX_MOCK_REPLICAS=` and is the static deployment.

## How much a static mode could save at most

A throwaway build with the cache path, the statement counter and the session
parameter tracking cut out of the relay loop altogether, which no shipping
build could do, measured 17,196 instructions per extended `pgbench -S`
transaction against `main`'s 18,372: 1,176 fewer, 6.4%. Routing with no
replicas, the statement-name map, the pool and the per-transaction bookkeeping
remain, and they are what any transaction pooler does: PgBouncer parses
`Parse` and `Bind` to rename statements too, and has a pool.

The profile agrees. What is left is the relay loop's own frame, tokio's I/O
registrations and wake-ups, the frame codec, and the pool's borrow and
return, about 2,100 instructions for the last. None of it is tenancy.

So this milestone takes the other route: each thing a static deployment does
not use stops costing it anything, and every deployment that also does not
use it gets the same.

## What each task did

Instructions per extended `pgbench -S` transaction, whole process, one
replica (the shape of earlier runs) unless marked:

| task | after | change |
| --- | ---: | ---: |
| `main` (`76217d6`) | 18,372 | |
| `M109.1` the cache path asked once | 17,525 | −847 |
| `M109.2` one wait for three stop signals | 16,851 | −674 |
| `M109.3`, `M109.4` | 16,950 | reads unchanged |

`M109.3` and `M109.4` do nothing to a read transaction; repeated runs of one
binary move by up to 100 instructions.

- **`M109.1`** Every frame went into the cache path, and each of its three
  steps asked `QueryCache::serves` through a `dyn` call before returning on a
  node that caches nothing. The relay asks once now. A sequence already held
  still goes in, so a reload that turns the cache off mid-sequence does not
  strand it.
- **`M109.2`** An idle session waited on three `Notify`s, two of them shared
  by every session on the node, so each wait registered three wakers, two on
  contended lists. The drain and the close signals now also ring every
  session's own signal when they change, through `Sessions`, and the session
  waits on its own alone and reads all three flags when woken. Firing a drain
  walks the registry once; that is rare and already wakes everyone.
- **`M109.3`** After every transaction that wrote, the session asked the
  primary `SELECT pg_current_wal_insert_lsn()` before giving the connection
  back, for the read-your-writes watermark. With no replicas there is no
  replica a read could reach early, so the round trip measured nothing. A
  grant with no replicas now clears the write flag without it. With a replica
  nothing changes.
- **`M109.4`** The pool ceiling, below.

## Totals

Instructions per transaction, `main` against this branch:

| workload | `main` | `M109` | change |
| --- | ---: | ---: | ---: |
| extended `-S`, no replica | 18,121 | 16,763 | −7.5% |
| extended `-S`, one replica | 18,374 | 16,950 | −7.8% |
| simple `-S`, no replica | 14,553 | 13,630 | −6.3% |

CPU per transaction from `/proc`, one worker, 10 clients, three alternated
rounds, no replica. Read-only CPU moved by less than the noise between
rounds; the write workload moved by a round trip:

| workload | `main` | `M109` | PgBouncer |
| --- | ---: | ---: | ---: |
| `pgbench -S -M extended`, µs/tx | 21.9 to 22.9 | 21.0 to 22.6 | 17.8 to 18.8 |
| `pgbench -b simple-update -M extended`, µs/tx | 127.5 to 131.0 | 109.8 to 113.6 | 95.6 to 109.7 |
| the same, tps | 5,163 to 5,590 | 6,237 to 6,355 | 5,620 to 6,578 |

Socket calls per `simple-update` transaction, one client: 11 sends and 11
receives on `main`, 10 and 10 now, which is PgBouncer's count.

## 51 upstream connections against a cap of 60

Two things added up to 51.

**50 was a hard ceiling per pool.** `wiring.rs` built every pool with
`max_size` set to the first server's cap clamped to 50, so one pool could
never be raised past 50 whatever the cluster layer granted it. The clamp was
there to bound what a new pool opens before the first allowance reaches it
within a second, and it did that by also being the most any pool could ever
hold. `M109.4` splits the two: the ceiling is the largest declared cap, and
a new pool starts at the node's guaranteed share for its server, never above
the old 50.

**The 51st is the demotion probe.** Every node keeps one connection to each
primary it serves and asks `pg_is_in_recovery()` four times a second, so it
notices a failover before the grant cache would. That connection is not the
pool's and is not counted against the cap. Here it fit under the clamp; a
pool at its full allowance puts the server one past the cap per node.
`M109.6` fixed that after this run: the probe's connection, and the replica
poller's one per replica, now come off the node's allowance before its pools
divide it, so pools and probes together hold the cap and no more once the
next tick has run.

Whether 51 was better reuse: no. The head-to-head workload is paced by its
clients, so every pooler finished the same transactions and the ceiling
never bound. Where the database is the bottleneck it does. `SELECT
pg_sleep(0.01)` from 200 clients, cap 60, no replica, after the lease:

| | upstream held | tps | mean latency |
| --- | ---: | ---: | ---: |
| `main` | 50 (+1 probe) | 4,734 | 42.3 ms |
| `M109` | 60 (+1 probe) | 5,670 | 35.3 ms |
| PgBouncer | 60 | 5,555 | 36.0 ms |

With the default `guaranteed_fraction` of 0.5 a single node starts on 30
and reaches 60 once it has led for one lease term, about five seconds. A
single-node deployment should set `guaranteed_fraction: 1.0`; the
configuration page says so now.

## Tried and not kept, or not tried

- **A static mode with its own configuration.** See above: about 6% at most,
  for a second set of code paths to keep correct.
- **Password authentication against a static user list instead of the
  sidecar**, as PgBouncer does. It changes login cost, not transaction cost,
  and it is a credential store this project has so far declined to hold.
- **The per-session pool key, a lock-free primary-override check, and the
  session table's state updated without its lock.** Each is worth about 50
  to 150 instructions a transaction. Left for a later sweep.

## What is left

The same list as `M107`'s, a little shorter: the relay loop's own frame, the
codec, tokio's I/O, the pool's lock on borrow and return, and the cancel
registry and session table each locked twice a transaction. Kernel time is
at loopback's floor (`M105`).
