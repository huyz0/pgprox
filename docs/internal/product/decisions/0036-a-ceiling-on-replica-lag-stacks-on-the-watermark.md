# 0036. A ceiling on replica lag stacks on the watermark

Status: accepted

## Context

ADR 0009's watermark keeps a session's reads off a replica that has not
replayed that session's own writes. A session that has never written has no
watermark, so it accepts any healthy replica however far behind. Before ADR
0035 that exposure fell on whichever replica was first in the grant's list;
since reads take turns, a replica minutes behind takes its share of every
such session's reads.

ADR 0009 also described a bounded-staleness mode, `lag < max_replica_lag`
*instead of* a watermark, and never built it. Other poolers that look at lag
(Pgpool-II, pgdog, HAProxy with Patroni) apply one node-wide threshold in
bytes or seconds and have no watermark at all.

To measure lag, the proxy needs the primary's WAL position at about the same
moment as each replica's. Nothing read it: the primary's watch ran the replica
query, whose first column is NULL on a primary.

## Decision

`max_replica_lag`, a size in the configuration document, off by default. A
replica more than that many WAL bytes behind its primary is unhealthy for
every session. The watermark still applies as before, so a replica must be
inside the ceiling and past the session's floor.

The probe query's first column is `pg_last_wal_replay_lsn()` on a server in
recovery and `pg_current_wal_lsn()` on one that is not, chosen with `CASE`
because `pg_current_wal_lsn()` raises an error during recovery. The primary's
watch, which already ran that query every 250 ms, keeps the position it
reads, clearing it on a failed probe or once the server is in recovery. Each
replica set's poll loop copies the position of its primary into the set after
each round, from the primary a topology refresh has moved its sessions to if
there is one. No new connection and no new query.

`Replicas::state` applies the ceiling. A primary position that is missing or
older than the freshness window makes every replica ineligible: what cannot
be shown inside the ceiling is treated as outside it, the same direction
every other unknown resolves.

## Consequences

- Operators get one setting that bounds how stale a read can be for sessions
  that never wrote, with read-your-writes unchanged for the rest.
- The figure comes from two loops ticking independently, so it is off by up
  to one poll interval of the primary's write rate either way. The ceiling is
  for "badly behind", and the docs say to set it well above a quarter second
  of peak WAL rate.
- With a ceiling set, a primary whose probe fails sends every read to the
  primary for as long as it fails. A primary that is not answering its probe
  is usually not answering reads either, so this costs little in practice.
- `pgprox_replica_lag_bytes`, which `metrics.rs` lists as unsourced because
  nothing read the primary's position, now has a source. Exporting it is
  left for another task.
- Not reloadable: it is given to each replica watch when the watch is built.

## Alternatives rejected

**Lag relative to the furthest-ahead replica.** Needs no primary reading,
but when every replica is behind it measures nothing, and that is the case
that matters most.

**Time-based lag from `pg_last_xact_replay_timestamp()`.** Reads as large
on an idle primary whose replicas are fully caught up, so it needs a second
signal to be trusted, and that signal is the byte position anyway.

**ADR 0009's watermark-free mode.** Trades read-your-writes for throughput.
Nobody has asked for that, and a ceiling covers the gap ADR 0035 widened
without giving anything up.

**A per-tenant ceiling in the grant.** A sidecar contract change for a need
nobody has stated. A node setting can become a default that a grant field
overrides later.
