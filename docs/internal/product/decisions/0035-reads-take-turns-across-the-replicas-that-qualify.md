# 0035. Reads take turns across the replicas that qualify

Status: accepted

## Context

ADR 0009 decides which replicas may serve a read: healthy, still in
recovery, polled within the last second, and replayed at or past the
session's write watermark. It said nothing about which of several qualifying
replicas serves it, and `pgprox_core::route::decide` answered with the first
one in the grant's list. With three caught-up replicas, replica 0 took every
read and the other two took none unless replica 0 fell behind.

Every other pooler that routes reads spreads them, by connection
(RDS Proxy's reader endpoint, Aurora's DNS round-robin) or by query (Pgpool-II,
pgdog, PgCat). None of them tracks a per-session LSN floor; pgprox does, so
the spread has to sit inside eligibility rather than replace it.

The decision is a declared hot path, taken per statement for an autocommit
workload, so whatever keeps track of turns must cost close to nothing.

## Decision

`decide_from(ctx, replicas, start)` is the routing rule searching for an
eligible replica from index `start` onwards, wrapping to the front.
`decide(ctx, replicas)` is `decide_from(ctx, replicas, 0)`, so every existing
caller and fake keeps its meaning. `start` chooses only among replicas the
rule already admits; no value of it can reach a replica behind the
watermark, unhealthy, or promoted. A free function was added and no trait
changed, so `Router` and its implementations are untouched.

`SessionRouter` holds a `u32` cursor. Each route decision that picks replica
`i` sets the cursor to `i + 1`, so a session's reads go round the qualifying
replicas and a replica that is behind is skipped rather than waited for. A
transaction takes one turn, at the statement that fixes its target.

The cursor's first value comes from a process-wide counter read once per
session, so consecutive sessions start one replica apart. Short sessions that
read once each spread evenly rather than all starting on replica 0.

## Consequences

- Read load spreads across every replica that has caught up to the session,
  with read-your-writes exactly as strong as before: eligibility is unchanged
  and tested for every start position.
- No state is shared on the decision itself. A node-wide round-robin counter
  would be one cache line every core writes on every read; the per-session
  cursor is written only by the task that owns the session.
- The cursor is 32 bits and sits in padding `SessionRouter` already had, so
  the session future does not grow.
- A skipped replica's turn goes to the next one, so with one replica behind,
  its neighbour takes twice its share until it catches up. Accepted: the
  alternative is picking uniformly among the eligible, which needs either a
  random draw or a count of the eligible per statement.
- Lag among qualifying replicas is not weighed. For read-your-writes it does
  not matter; for a session that never wrote, a healthy replica far behind the
  others now takes a share of its reads where before it took them only if it
  was first in the list. A lag ceiling for that case is ADR 0009's
  bounded-staleness mode, still not built.
- The grant's replica order still matters for correctness (ADR 0009 and the
  watch key), but no longer decides which replica is preferred.

## Alternatives rejected

**A node-wide atomic counter.** Even spreading across sessions with no
seeding needed. Rejected for the shared cache line on the hot path.

**Least-lag first, round-robin to break ties.** Replay positions polled every
250 ms are rarely equal, so this would send nearly every read to whichever
replica polled furthest ahead, which is first-in-list with a different list.

**Random choice among the eligible.** Even on average, but needs a source of
randomness per statement and makes tests assert distributions rather than
sequences.

**Weighted by configured capacity.** Needs a weight in the sidecar contract,
which is a contract change for a need nobody has stated yet.
