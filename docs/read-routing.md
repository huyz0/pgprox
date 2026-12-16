---
title: Read routing
description: "How pgprox load balances reads across Postgres replicas, protects read-your-writes and falls back to the primary."
---

pgprox automatically [balances reads across replicas](#load-balancing-across-replicas)
when the token service includes them in a session's grant. Writes go to the
primary. For each read, pgprox first checks whether the statement can run on
a replica and which replicas have replayed the session's writes. If none
qualify, the primary handles the read.

## Load balancing across replicas

To spread reads, have the token service return two or more distinct backends
in the grant's `replicas` list. Leave `pgprox.route` at its default, `auto`.
There is no separate load-balancing switch. A grant with an empty list sends
all database traffic to the primary.

### Which replica

By default each session takes turns in grant order (round-robin). To keep
each database on one replica instead, see
[Keeping a database on one replica](#keeping-a-database-on-one-replica). After using a replica,
pgprox starts the next search at the following entry and wraps around at the
end. Consecutive sessions on one proxy process start one slot apart, so even
clients that read only once can spread their work across replicas.

Suppose a session starts at A and sends six separate, uncached reads in
autocommit mode. Each row assumes eligibility stays the same for all six reads.

| Replicas in grant order A, B, C | Servers answering the six reads |
| --- | --- |
| All three qualify | A, B, C, A, B, C |
| B has yet to replay this session's last write | A, C, A, C, A, C |
| Only C qualifies | C, C, C, C, C, C |
| None qualify | Primary for all six |

pgprox skips an ineligible replica without waiting. Once B catches up, it
can serve the next read whose search reaches it. A read on the primary
leaves the session's place in the rotation unchanged.

**A transaction takes one turn.** If `BEGIN READ ONLY` selects A, every
query in that transaction stays on A until commit or rollback. A long
report can therefore keep A busy while B and C handle many short reads.
Round-robin distributes turns, with no weighting for query cost, server
capacity or lag. To exclude replicas that fall too far behind the primary,
set [a ceiling on lag](#a-ceiling-on-lag).

### Keeping a database on one replica

With many small databases on one cluster, round-robin has a cost: every
database reads from every replica, so each replica needs connections for every
database, and the proxy spends replica CPU reopening them. Setting
`read_spread: database` keeps each database's reads on one replica instead:

```yaml
read_spread: database
```

Every proxy node picks the same replica for a database, by rendezvous hashing
of the database name against each replica's `host:port`, so the order of the
grant's list does not matter. If that replica cannot serve a read (it is down,
behind the session's last write, or past `max_replica_lag`), the read goes to
the database's second choice, and so on, then to the primary. When a replica
is removed, only the databases that read from it move, spread over the rest.

| Replicas, database's ranking B, A, C | Servers answering the six reads |
| --- | --- |
| All three qualify | B, B, B, B, B, B |
| B has yet to replay this session's last write | A, A, A, A, A, A |
| Only C qualifies | C, C, C, C, C, C |
| None qualify | Primary for all six |

The trade: replicas no longer get equal shares of the reads. A busy database
puts all its reads on one replica. Leave the default if your replicas are
sized for an even split. See ADR 0042.

### Preferring the node's own zone

Give each node its zone, and have the resolver (or discovery) say which zone
each replica is in:

```yaml
zone: us-east-1a        # or PGPROX_ZONE=us-east-1a in the environment
```

Reads then go to a same-zone replica that qualifies first, then to another
zone's, then to the primary. The zone is a preference: a share of reads
spills to other zones when the same-zone replica runs more than a quarter
above the average replica's transaction rate (every node reads the same
counters, so they agree), or answers probes three times slower than the
others while carrying at least as much. The share drains back a little each
poll once it is calm. With `read_spread: database` a database spills whole.

Leave `zone` unset when replicas run near full capacity, or the load swings
between zones every few seconds: in the simulation behind ADR 0043 both made
the share oscillate, where round robin stayed flat.

### Check which server answered

Use one fresh, unpinned psql session with autocommit on and the
[query cache](features.md#query-cache) off. Run this query several times,
sending each execution separately.

```sql
SELECT inet_server_addr(), inet_server_port(), pg_is_in_recovery();
```

On replicas with distinct TCP endpoints, the address and port should cycle
and `pg_is_in_recovery()` should return `t`. The first endpoint can vary.
If you see only one endpoint, check the grant and [replica health](#when-pgprox-will-not-use-a-replica).
A result of `f` indicates a server out of recovery, normally the primary.
New replicas need a successful probe before they can take a turn.

## The decision, end to end

Every statement takes the same path, and the first thing that answers wins.

1. **A session hint.** `SET pgprox.route = ...` is intercepted rather than
   forwarded and never reaches a server.
2. **An open transaction.** Its target was fixed at its first statement.
3. **A pinned session.** Pinned sessions hold one connection, and it is on the
   primary.
4. **Classification.** A lexical scan decides whether the statement writes.
5. **Eligibility.** Each replica's last known replay position is compared
   against the session's write watermark.
6. **Selection.** The replicas that pass take turns, one read each.

Steps 4 through 6 are the route decision, and it is a declared hot path: it runs
once per transaction on every connection, it allocates nothing, and it performs
no I/O at all. That last part is why replica state is polled in the background
rather than asked for on demand. A route decision that could block would make one
replica's latency into everyone's latency.

## Deciding whether a statement writes

A scan over tokens, not a SQL parser. Three tests, and a statement must pass all
three:

- Its **first word** is on a short allowlist: `SELECT`, `WITH`, `TABLE`,
  `VALUES`, `EXPLAIN`.
- **No word anywhere** in the statement is on a denylist of things that write or
  lock.
- **No call** names a function known to have side effects.

The denylist exists because the first word is not enough. `WITH x AS (INSERT ...
RETURNING *) SELECT * FROM x` opens with `WITH` and writes, `SELECT ... FOR
UPDATE` takes row locks, `SELECT ... INTO t` creates a table, and `EXPLAIN
ANALYZE` executes the plan for real rather than describing it. Each entry on the
list names the construct that put it there.

The function list is not every `VOLATILE` function. `random()` is volatile and
perfectly safe on a replica. These are the ones with side effects: `nextval` and
`setval`, the whole `pg_advisory_lock` family, and anything that assigns a real
transaction ID, which a replica cannot do. Bare names are matched, so
`pg_catalog.nextval` is caught alongside `nextval`.

**Every ambiguity resolves to the primary.** A false negative costs a little
throughput on one statement. A false positive returns stale data, which is a
correctness bug the client has no way to detect. The two are not comparable and
the classifier does not treat them as though they were.

A property test asserts the direction that matters: no statement carrying DML is
ever classified read-only. The classifier reads untrusted SQL, so it is also
fuzzed.

## Reading your own writes

Classification only says the statement is safe to run on a replica. It says
nothing about whether *this* replica can answer *this* session correctly.

Each session carries a watermark: the WAL position of its own last write, or
nothing if it has never written. A replica may serve the session only once it has
replayed at least that far.

```
session writes ──▶ watermark = LSN of that write
                      │
next read ────────────┤ replica.replayed >= watermark ?  ──▶ replica
                      └ otherwise ─────────────────────────▶ primary
```

Without the floor, a client inserts a row, reads it back from a replica that has
not caught up, and finds its own write missing. That failure is worse than the
latency the routing was meant to save, and preventing it is the reason the
watermark exists.

A session that has never written has no watermark. A healthy replica can
serve it unless the configured [lag ceiling](#a-ceiling-on-lag) excludes it.
After a write, one eligible replica that has caught up is enough to resume
replica reads.

A statement is marked as writing at classification time, before the target is
chosen, because a write is a write whether or not it ends up where it was
expected to. The watermark itself is recorded afterwards, when the server has
said where the write landed. Between those two moments the session knows it has
written and does not yet know how far, and it routes to the primary rather than
guessing.

## Whose writes the watermark covers

Read-your-writes, for one session. Not global freshness, and not monotonic reads
across sessions. The distinction decides what you can rely on, so it is worth
stating rather than leaving to be inferred from the word "watermark".

A session's watermark records **that session's own writes and nothing else**.
There is no fleet-wide watermark anywhere in pgprox. So all three of these leave
your watermark exactly where it was:

| Somebody else writes | What your next read can see |
| --- | --- |
| Another session on the same node | A replica that has not replayed their write, so data older than their commit |
| A session on another pgprox node | The same. The nodes share no memory and no watermark |
| A client connected straight to Postgres | The same. Nobody in the proxy ever saw that commit |

None of those is a routing error. It is what asynchronous replication is: a
reader that did not perform a write has no claim on seeing it, and the only way a
proxy could offer one is to send every read to the primary, which is the thing
being avoided. A workload that needs a read to see somebody else's write should
say so with `SET pgprox.route = 'primary'`, which is the same answer Postgres
gives without a proxy in front of it.

### More proxy nodes cannot weaken it

Worth being explicit, because it is the part that could plausibly break and does
not. A session never migrates. A client belongs to the node it connected to until
that node sheds it or drains, and [shedding](clustering.md) is a reconnect rather
than a migration.

So a session's own writes always pass through the node holding that session,
which is the node that observes the commit position and advances the watermark.
Adding nodes cannot cost a session its own read-your-writes, however many of them
are writing to the same primary.

### The gap: a reconnect starts again from nothing

The watermark is per-session state and it dies with the connection. A new session
begins with none, which means any healthy replica will do.

That matters here more than it would elsewhere, because pgprox makes reconnects
routine: a client idle at a transaction boundary for longer than the shed
threshold, 30 seconds by default, whose tenant is homed on another node, is
closed with `57P01` so its driver reconnects toward that home. Write, get shed,
reconnect, read is therefore a path on which a read can land on a replica that is
behind your own earlier write. Against a plain connection to a primary,
read-your-writes would have survived the reconnect, because you were never
anywhere else.

The edge is narrow. Shedding never takes a session mid-transaction and never
takes a pinned one, it waits for the client to be idle first, and replicas
normally catch up in milliseconds. It is still real rather than theoretical, and
`SET pgprox.route = 'primary'` is the escape hatch for a session that cannot
tolerate it.

## Learning where each replica is

Replicas are not configured. They arrive from the token service in the grant,
alongside the credentials to reach them, so a node learns a replica set the first
time a session presents one.

A background loop asks each replica the same question every 250 ms, over a
connection it keeps rather than dialling per poll:

```sql
SELECT CASE WHEN pg_is_in_recovery() THEN pg_last_wal_replay_lsn()
            ELSE pg_current_wal_lsn() END,
       pg_is_in_recovery(), pg_postmaster_start_time()
```

Each replica has 250 ms to connect and answer. The proxy publishes successful
readings as they arrive and clears the reading for a replica that times out.

The primary's own watch asks the same question, and on a server that is not in
recovery the first column is its current write position instead. That is what a
replica's lag is measured against when [a ceiling](#a-ceiling-on-lag) is set.

The second column is not decoration. A promoted replica keeps answering queries and
its replay position keeps looking reasonable, but it is no longer a replica: it
is a second primary, and routing reads to it is how a split brain starts serving
two versions of the truth. The third says which postmaster answered, which
the primary's own watch uses to notice a different server behind the same
address; see [Failover and resilience](failover.md#a-primary-that-vanishes).

The watch is keyed by the primary rather than by tenant, because a replica set is
a property of the database and not of whoever presented the grant. Two tenants on
one primary share a watch and a poll loop, which is what stops a thousand
sessions becoming a thousand `pg_last_wal_replay_lsn()` queries a second.

### When the set itself changes

The key is the primary **and the ordered list of replicas**, so a grant naming a
different list gets its own watch, polling the hosts that grant actually names. A
replica added to a tenant's set is polled from the first session that presents
the new list, rather than waiting for the process to restart.

The ordering is in the key for a reason worth stating, because it is a
correctness one rather than an efficiency one. A route decision names a replica
by **index**: the eligibility check reads slot `i` of the watch, and the
connection is opened to entry `i` of the session's own grant. Those agree only
while both lists are in the same order, and the sidecar contract is explicit that
they need not be, since it describes replicas as arriving "in no particular
order". Sharing one watch across two orderings would clear a read against one
host's replay position and then send it to a different host. Keying on the list
means the pair a session holds is always one generation of one topology.

A generation that no session is holding, and that no grant has asked for in the
last minute, is dropped and its poll loop stops. Both conditions rather than
either: a session keeps its watch for its whole life and may be idle far longer
than that, so the timestamp alone would take a set out from under it.

## When pgprox will not use a replica

Four states take a replica out of service, and all four look identical to the
route decision: unhealthy, and therefore not eligible.

| State | Why |
| --- | --- |
| Never polled | A node that has just learned a replica set has no readings yet, so every entry starts unhealthy and the first statements go to the primary |
| The probe failed | The reading is cleared rather than kept. A replica that stopped answering has an unknown position, and its last known one is the most misleading thing available |
| The reading is stale | A poll result is out of date the moment it is taken. Older than one second, four poll intervals, and the replica is set aside |
| Promoted | `pg_is_in_recovery()` returned false |

The freshness window covers the case nothing else does. If the poller itself dies
the readings simply stop arriving, and without a window every replica would keep
serving from whatever the fleet believed at the moment polling stopped. Instead
they age out and traffic returns to the primary, which is the safe direction.

One missed poll is not enough to matter: the window is four times the interval,
so it takes three consecutive misses.

## A ceiling on lag

The watermark protects a session's own writes. It says nothing about how far
behind a replica is for everyone else's, and a session that has never written
has no watermark at all, so without a ceiling a healthy replica ten minutes
behind still takes its turn for that session's reads.

```yaml
max_replica_lag: 16MiB
```

With this set, a replica more than 16 MiB of WAL behind its primary serves no
session, written or not, until it catches up. The two rules stack: a replica
must be inside the ceiling **and** past the session's watermark.

How it is measured, and what that costs:

- **Against the primary's position.** The primary's watch already probes it
  every 250 ms, and its answer carries `pg_current_wal_lsn()`. A replica's lag
  is that position minus the replica's replay position.
- **From two readings up to a poll apart.** The two loops tick independently,
  so the figure is off by up to a quarter second of the primary's write rate,
  either way. At 40 MB/s of WAL that is 10 MB. Set the ceiling well above what
  a quarter second of your peak write rate produces; it is for "this replica
  is badly behind", not for distinguishing kilobytes.
- **Unknown means ineligible.** If the primary's position is unknown (its last
  probe failed, it has not been probed yet, or it is in recovery after a
  demotion), no replica can be shown to be inside the ceiling, so reads go to
  the primary until it is known again. After a failover, lag is measured
  against the primary the control plane named, as soon as its watch has
  probed it.
- **Bytes, not seconds.** WAL bytes are what both sides report for the same
  moment. A time-based lag needs the primary to be writing to mean anything.

Off by default, which is how every release before it behaved.

A replica that has never been polled stays in its slot as unhealthy rather than
being removed, so indices never shift under a session mid-decision.

## Asking for something different

Two forms, because they answer different questions. A whole connection dedicated
to reporting wants a session setting; one heavy statement in an otherwise normal
session wants a per-statement one.

| | |
| --- | --- |
| `SET pgprox.route = 'primary'` | Everything from this session goes to the primary |
| `SET pgprox.route = 'replica'` | Prefer a replica, where consistency still allows |
| `SET pgprox.route = 'auto'` | The default |
| `RESET pgprox.route` | Back to `auto`, and `RESET ALL` does it too |
| `/* pgprox:replica */ SELECT ...` | One statement, outranking the session setting |

**A hint asks; it does not assert.** `pgprox.route = 'replica'` on an `UPDATE`
still goes to the primary, and a replica behind the session's watermark is still
skipped. The hint chooses between destinations that are already correct. It
cannot make an incorrect one available, which is what stops a hint from becoming
a way to ask for stale data by accident.

`SET pgprox.route` is intercepted and answered by the proxy. Postgres would
happily accept it as a custom parameter and store it, and then the setting would
exist on one connection and mean nothing at all.

## Why a transaction cannot change its mind

The target is decided once, at the first statement, and every later statement in
that transaction follows it.

A transaction spanning two servers has no coherent semantics: no shared snapshot,
no shared locks, and no way to roll both halves back together. So the first
statement decides, and if it is a write the whole transaction is on the primary
whatever the rest of it does.

## Detecting a primary's own demotion

Everything above is about choosing a replica correctly. This is about the other
end: what happens when the primary itself stops being one.

pgprox does not fail a primary over. `SET pgprox.route = 'primary'` and every
write still go to the host the grant named, whatever that host is doing. There
is no election, no promotion, and no attempt to guess which server should take
over; that stays your control plane's decision.

What pgprox does do is notice fast and stop making the problem worse.

Every primary is probed the same way and on the same 250 ms cadence as the
replica poller above: `pg_is_in_recovery()`, over a held connection. The moment
one answers `true`, two things happen.

**Every cached grant naming it is dropped.** Without this, the grant cache would
go on handing a *new* client the same stale answer for up to `grant_ttl_cap`,
300 seconds by default, because it has no other reason to reconsider it.
Dropping the entry forces the next client presenting an affected token to ask
the token service again, which is where the correct answer comes from.

**The token service is asked where the primary is now, without a token.** An
established session holds a `Grant`, not a token, from the moment it
authenticated, so it has nothing left to call the ordinary resolve path with. A
second, narrower RPC answers a narrower question: given the primary this process
last knew, where is it now. The answer carries no TTL and no claims, because it
is not a new grant of authorization, only a corrected address. A successful
answer is applied to every session already using that primary, the next time
each one acquires a connection, which is the next transaction boundary for a
well-behaved client. Nothing is torn down and nothing waits for a reconnect.

If the token service cannot answer, or answers with something unusable, the
session gets no relief and behaves exactly as it would without this: its next
write fails with Postgres's own "cannot execute ... in a read-only transaction".
The cache invalidation above still ran regardless, so a new client is never
worse off for the attempt having failed.

The transition fires once. A primary that stays demoted keeps answering `true`
on every following poll, and invalidating again on each one would turn a primary
down for an hour into fourteen thousand redundant evictions of a cache already
empty of it. A failed probe is treated as inconclusive rather than as a
demotion, for the same reason a network blip must not turn a poll interval into
a resolve storm on the sidecar for a primary that never changed.

See ADR
[0027](internal/product/decisions/0027-local-failover-detection-invalidates-rather-than-repairs.md)
for the detection design, including what was rejected there, and ADR
[0028](internal/product/decisions/0028-topology-refresh-is-a-second-rpc-with-no-authorization-fields.md)
for why the correction is a second RPC that cannot extend a token's authorization
rather than a repaired copy of the original grant.

## Watching it

| Metric | What it tells you |
| --- | --- |
| `pgprox_route_total{route}` | Where statements went: `primary`, `replica`, or the query cache. The ratio is the answer to "is replica routing doing anything" |
| `pgprox_replica_lag_bytes{replica}` | How far each replica trails. Lag turns into primary load, because a session behind a lagging replica routes away from it |

Read them together. Reads collapsing onto the primary with lag climbing is a
replication problem showing up as a routing symptom. Reads collapsing onto the
primary with lag flat is more likely classification: something in the workload
stopped looking read-only, or a session set the hint and never reset it.

There is no `SHOW` command for replica state. The metrics above are how a node's
view of its replicas is read, and [Admin and management](admin.md) lists what the
admin surface does answer.

## The limit worth knowing

A lexical scan cannot know what a tenant's own functions do. A tenant calling a
write-performing function from inside a `SELECT` gets it routed as a read, and
pgprox has no way to see that from the text.

`SET pgprox.route = 'primary'` is the escape hatch for a session that does this,
and this is the honest limit of deciding from text rather than from a plan. The
alternative, asking the server to plan every statement before routing it, costs a
round trip on the hot path to answer a question that is rare.

See ADR
[0009](internal/product/decisions/0009-replica-routing-with-lsn-watermarks.md)
for the decision and what was weighed against it.
