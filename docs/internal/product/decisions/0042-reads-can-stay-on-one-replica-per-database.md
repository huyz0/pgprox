# 0042. Reads can stay on one replica per database

Status: accepted

## Context

ADR 0035 spreads each session's reads round the replicas that qualify. Every
database therefore reads from every replica, and every node keeps upstream
connections to every replica for every database it serves.

The deployments this proxy is for put thousands of small databases on one
cluster (5,000 to 10,000 per primary, one to five replicas, Amazon RDS with
`max_connections` 5,000). There the scarce thing is upstream connections, not
replica CPU. The fleet model (`pgproxy-bench/fleet-model-2026-12-15` and
`replica-pin-2026-12-15` in the project files) runs the real pool, reaper and
quota split against that shape at peak. With queued probes and idle eviction
(`M140`, `M141`), round robin keeps every replica's connections busy reopening:
at 10,000 databases and three replicas each replica opens about 910
connections a second, 24% of a 16-core replica's CPU spent on connection
setup. Adding replicas barely helps, because each replica still sees every
database.

## Decision

`read_spread`, a node setting read once at startup: `round_robin`, the default
and ADR 0035's behaviour, or `database`.

With `database`, every read of a database goes to the eligible replica that
ranks highest for it under rendezvous hashing: the score of a replica is a mix
of a stable hash of the database name and a stable hash of the replica's
`host:port`. Every node computes the same ranking, so all of a database's
sessions on all nodes read from one replica. When that replica is not eligible
(down, behind the session's watermark, over `max_replica_lag`), the read goes
to the next-ranked eligible one, and to the primary when none is, exactly as
`decide` says. Eligibility is unchanged: `decide_by_score` in `pgprox-core`
applies the same `may_use_replica` and `can_serve` as `decide`, and only orders
the replicas that pass.

The stable hash is FNV-1a with a SplitMix64 finaliser, pinned by a test,
because every node and every release must agree. It is unkeyed, which is fine
here: the worst a chosen database name can do is land on a chosen replica. It
is not used for any map.

The session's database hash lives in the 32-bit cursor `SessionRouter` already
has, since round robin's cursor is unused in this mode. The struct stays 64
bytes, so the session future does not grow.

## Consequences

Measured in the fleet model at peak (40% of tenants on, 4.8 tx/s per
database, 60% reads, five nodes, cap 5,000, `M140`/`M141` policy), replica
connection opens per second summed over the replicas:

| databases | replicas | round robin | by database |
| --- | --- | --- | --- |
| 7,500 | 2 | 906 | 161 |
| 7,500 | 3 | 939 | 84 |
| 7,500 | 5 | 927 | 45 |
| 10,000 | 2 | 2,530 | 342 |
| 10,000 | 3 | 2,733 | 154 |
| 10,000 | 5 | 2,926 | 86 |

The busiest replica's estimated CPU at 10,000 databases and three replicas
falls from 25.5% to 4.2%. Waits, timeouts and login refusals are no worse in
any run. At 5,000 databases both are well inside capacity.

Side effects, also from the model:

- Reads are no longer even. The busiest replica takes up to 1.75 times the mean
  (10,000 databases, five replicas), because a hot database's reads all land
  on one replica. In the model its CPU is still far below round robin's
  busiest, since connection setup dominated, but a fleet whose reads are
  expensive could see one replica run hot. A tenant ten times hotter than the
  rest raised its replica from 4.2% to 4.7% CPU.
- A replica going down moves only its own databases, spread over the rest by
  their second choices: the busiest survivor ran at 6.5% against round robin's
  34.8%.
- Lag that pushes reads off their replica costs opens on the second choice:
  at 30% of reads deflected the busiest replica reached 12.7%, still below
  round robin's 20%.
- The primary is untouched. Writes and first-login probes still go there, and
  at 10,000 databases it is the primary, at 40% CPU on connection setup, that
  limits the cluster. This decision does nothing for that.

Not reloadable: it is given to the replica watches when they are built, so
every session on a node agrees.

## Alternatives rejected

- Pinning by `hash % replicas` with the next replica as fallback. Simpler, but
  a replica added or removed moves almost every database, and the fallback for
  a failed replica lands all its databases on one neighbour.
- Pinning by index in the grant's list. The proto says the list is in no
  particular order, and `M69.0` keys watches on the list, so a reordering would
  move every database.
- Spilling a hot database across several replicas. Worth doing if the uneven
  read load above shows up in a real fleet; it needs a measure of per-database
  load the router does not have, and the model gives no case for it yet.
- Making this the default. It changes how load lands on replicas for every
  deployment, including ones with few databases where round robin's even
  spread is the better trade.
