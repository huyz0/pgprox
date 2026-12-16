# 0043. Zone-aware reads and replica discovery

Status: accepted

## Context

Two things the replica path assumed stopped being true for the deployments
this proxy is now aimed at.

**Every replica cost the same to reach.** A proxy node and its replicas are
spread over three availability zones (or racks, or rooms). A read that
crosses a zone costs a network hop, and on a cloud, money per byte. ADR 0035's
round robin and ADR 0042's per-database ranking both ignore where a replica
is, so two reads in three cross a zone with one replica per zone.

**The resolver knew the replica list.** It has to say where a tenant's
primary is, but on Kubernetes (Patroni, CloudNativePG) replicas come and go
with the pods, and keeping every resolver's answer current means teaching
each one the operator's topology. Postgres already knows: a primary lists its
streaming standbys in `pg_stat_replication`.

Constraints found along the way, tested on PostgreSQL 16:

- A role without `pg_monitor` or `pg_read_all_stats` sees `client_addr` and
  `state` as NULL for every standby. Granting that to tenant roles would let
  every tenant read every other tenant's queries.
- `client_addr` is the address the standby connected from. On one pod network
  that is the address it serves on. On RDS it is an internal address, and the
  replication slot is named after a resource id, not the endpoint.
- A certificate names a host, not that address.
- A standby counts its own read transactions in `pg_stat_database`, readable
  by any role. Summed over 1,000 databases it costs about 0.5 ms.

## Decision

### Zones

A node's zone is a free-form label: `zone` in the document, overridden by the
`PGPROX_ZONE` environment variable when that is set and not empty. Nothing is
read from instance metadata, so the same build runs on any cloud and on bare
metal. `Backend.zone` carries a replica's zone from whoever named it.

Where the node has a zone and at least one replica shares it, those replicas
rank first (`ReplicaState.rank`, lower first): a read goes to a same-zone
replica that qualifies, then to another zone's, then to the primary.
Eligibility is untouched: rank only orders replicas that already pass
`may_use_replica` and `can_serve`, so a lagging or down same-zone replica
spills without any special case. Within a rank, round robin picks the
`turn`-th eligible replica (`decide_ranked`), not the next one after a cursor
that the home reads also moved, which skewed far reads 3:1 in the simulation.

The zone is a preference, not a pin. A share of reads (0 to 100%) spills to
other zones, moved per poll by two triggers:

- **Skew.** The probe also reads each replica's transaction counter, so every
  node sees the same fleet-wide rate per replica. When the zone's replica runs
  more than 25% above the mean (and at least 100 transactions a second), the
  share rises by half the excess. This fires before a queue forms.
- **Overload.** The zone's replica answers probes more than three times slower
  than the best elsewhere, past 5 ms, *and* carries at least as many
  transactions as the replicas it would spill to. The last condition stops two
  zones trading load: a replica slowed by another zone's spill does not spill
  back.

The share falls two points a poll once the zone's replica is within half the
skew line and its probe is under half the overload line. A key decides which
reads spill: a per-thread counter under round robin, the database under
`read_spread: database`, so a database moves whole.

### The resolver contract

Every resolver says the same two things the same way: the gRPC sidecar
(`Backend.zone = 7`, `ResolveResponse.replica_source = 8`), a WASM plugin (the
optional `placement-provider` interface, called in the same instance as
`resolve`) and a native plugin (an optional `placement` object in its JSON).
`replica_source` is `Unspecified` (an empty list is filled by discovery, a
non-empty one is used as given), `Explicit` (the list is the answer, even
empty) or `Discover` (ignore the list).

### Discovery

`replica_discovery` in the document turns it on. One loop per primary,
whatever number of databases name it, asks
`SELECT host(client_addr), state FROM pg_stat_replication`, with one more
row for the primary's timeline (the first eight hex digits of
`pg_walfile_name(pg_current_wal_lsn())`, readable by any role), every `interval`
(5 s by default) as one monitoring login read from `login_file` at startup,
in the `postgres` database. Streaming standbys become the replica list,
sorted by address, at the primary's port or `port`. A zone comes from the
`zones` map of subnets. A failed poll keeps the last list. Hidden rows are
logged once and never guessed at.

A replica dialled by address is verified over TLS as `tls_name` says:
`primary` (default), the primary's host name, which a cluster-wide
certificate carries; or `domain`, any CA-valid name strictly under the
primary's parent domain, which a cloud that issues a certificate per instance
satisfies. A primary whose parent would be one label falls back to `primary`.

A session takes a changed list at its next transaction, never inside one: the
grant's list and the watch over it change together, so a route index always
means the same replica in both. One node-wide counter tells it whether to
look. A session whose primary a topology refresh moved takes nothing more
from the old primary's discovery.

## Consequences

Simulated against the real `SessionRouter` and `Replicas`, three nodes in
three zones, replicas in two of them, probes every 250 ms
(`pgproxy-bench/zone-sim-2026-12-15` in the project files):

| scenario | cross-zone reads | p99 after settling |
| --- | --- | --- |
| balanced load | 33% (99.9% without zones) | 1.3 ms |
| one zone sends 9k of 12k reads | 30% | 1.3 ms |
| a step to that skew at 20 s | 30% | 1.3 ms |
| the same, `read_spread: database` | 29% | 1.3 ms |
| three replicas, 12k/3k/3k | 28% | 1.3 ms |
| zone lost for 20 s | 52% | same as without zones |

Known limits, both in the same file: near full fleet capacity (12k/2k/1k on
two replicas, 94% busy) the share oscillates and p99 reaches about 3 s where
round robin stays flat; a skew that flips every 5 s keeps p99 near 180 ms.
Both are reasons to leave a zone off rather than to tune it per deployment.
The route decision costs about 8 ns more with zones (70.6 to 78.4 ns round
robin), and a probe on a zoned node sums the transaction counter.

Discovery needs one role with `pg_monitor` on every primary, sees only
standbys that stream from the primary (not cascaded ones), and on RDS gives
addresses a client may not reach: there the resolver's explicit list is the
answer. A discovered address is verified as the primary's name or domain, so
an address a resolver lists explicitly and discovery also finds is verified
the discovery way. Each claim is kept per primary: an address two clusters
claim at once (a pod address one still lists after another took it) is
verified as itself, which fails closed. `domain` trusts the whole parent
domain, so it is only safe where that domain is the operator's own, as an RDS
cluster's is, and not under a domain a provider shares between customers.

A cluster's loop runs while its primary answers, however long since a login
named it, because sessions read its list without asking again. It stops once
the primary has neither answered nor been asked about for ten minutes, and
its list is then emptied for every session. One counter covers the node, so a
change in any cluster makes each idle discovering session look its own up
once, at its next statement.

### Following a promotion

`follow_promotion: true` (off by default, `M145.1`) covers a primary that
is gone when the resolver cannot say where it went. The primary's watch asks
only once the primary has missed every probe of its suspect window and the
topology refresh named no other server. Discovery then asks each replica it
last found `pg_is_in_recovery()` and its timeline, two seconds each, and
follows a replica only if it is the single one out of recovery and its
timeline is above the one the old primary last reported. Two claimants is a
split the proxy does not pick a side in; a timeline not above the old one is
not this cluster's promotion; and with no timeline ever read nothing is
compared, so nothing is followed.

The answer is kept per cluster: every database on the primary moves at once,
and the replicas are asked together, not per session, under one two-second
timeout. Sessions keep the grant's credentials and change only the server,
through the same override table a topology refresh writes, so a pinned
session holding a connection to the old primary ends the same way. An entry
the resolver gave its own login keeps that login. Grants are not dropped,
since the resolver would answer the same. Connections to the old primary are
severed. The cluster's loop then asks the promoted server for its standbys,
under the TLS claim it already had as a replica, and does not stop while a
replica is followed.

What ends a follow: a resolver answer naming a third server (one still
naming the old primary is the answer it was followed past, and does not undo
it, also when the old primary returns as a standby); the old primary
answering as a primary again, which takes its sessions back; and the
followed server going back into recovery, after which nothing is followed
and the loop asks the old primary again. A follow never replaces a
resolver's answer.

What it cannot see: a split brain that the replicas themselves do not report
(an old primary still taking writes on a network the proxy cannot reach). It
is for control planes, such as Patroni, that guarantee one primary.
Physical replication sessions do not follow. Discovery is keyed by the
primary a grant names, so after a resolver moved that primary elsewhere, the
new primary's replicas are known only if some grant names it.

Rejected: reading the zone from cloud metadata (not portable); discovery
through each cloud's API in a sidecar (one integration per cloud, and the
resolver's list already covers it); discovery as the tenant's own role (it
would need `pg_monitor`); spilling on probe round trip alone (the simulation
showed zones trading load and p99 of 75 to 300 ms under 9k/2k/1k skew).
