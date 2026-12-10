---
title: Failover and resilience
description: "What a client sees when its Postgres server restarts, crashes, is replaced by a promoted replica, or vanishes from the network, and how to run a planned switchover with no errors."
---

A Postgres server going away is not rare. It restarts for a minor upgrade, it
crashes, your control plane promotes a replica in its place, or the network
between the proxy and it stops passing packets. pgprox's job in each case is to
keep as many clients working as it can, and never to tell a client something
about its work that is not true.

Those two goals pull against each other. A proxy that retries anything it can
will keep more clients going, and will sooner or later run a write twice, or
tell a client a write failed when it committed. pgprox takes the other side:
it hides a failure only where it can prove the server did nothing with the
client's work, and otherwise tells the client exactly what is known.

## What a client sees

In transaction pooling a session's state (its settings, its prepared
statements) lives in the proxy, not on the upstream connection, so an
upstream that dies is, for the session, just a connection thrown away. The
client stays connected. What it is told depends on what was happening when
the server went:

| When the server goes away | The client is told | The session afterwards |
| --- | --- | --- |
| Nothing in flight, not in a transaction | nothing | carries on |
| Nothing in flight, inside `BEGIN` | nothing yet | in a failed transaction: `25P02` until `ROLLBACK` |
| A `BEGIN`, or a statement inside a transaction | `40001`, rolled back | in a failed transaction |
| An autocommit statement, or a `COMMIT` | `08007`, outcome unknown | carries on |
| A `ROLLBACK` | success, since the transaction is gone either way | carries on |
| Anything, on a [pinned](features.md#when-a-session-pins) session | `08006` | ends |

**`40001` is a promise that nothing was written.** It is the code drivers
and ORMs already retry for a serialization failure, so most applications
retry the whole transaction without any change, and that retry is safe.

**`08007` is not.** The statement or the `COMMIT` reached the server and the
answer did not come back. It may have committed. Only the application knows
whether running it again is harmless; pgprox will not guess.

**The failed-transaction state is deliberate.** A client told its transaction
failed that ignores the error and keeps going would otherwise run the rest of
its statements as autocommit and commit half a transaction. Postgres itself
prevents that by refusing everything until `ROLLBACK`, and pgprox does the
same: every statement gets `25P02`, and a `COMMIT` is answered with the
`ROLLBACK` tag, exactly as Postgres answers one in a failed transaction.

A request that had not yet been sent is never failed. It waits for a server
to send it to, up to thirty seconds, because nothing has happened to it.

## The four events

### A restart

A restart refuses connections for a moment and then comes back as the same
primary. A transaction that was running on it is answered by the table above.
Every client whose next transaction arrives while it is down waits: pgprox
tries the server again, backing off from 50 ms to one second, for up to ten
seconds, and the client sees a slow query rather than an error.

A server that answers its health probe but keeps refusing the pool for good,
because of a wrong password or a certificate it will not accept, is reported
to the client after those ten seconds as `08006`.

### A crash and a promoted replica

pgprox never decides which server should be primary. That is your control
plane's job, and the token service is how pgprox hears about it. Two things
make pgprox ask:

- **The old primary reports that it is now a replica.** Every primary is
  probed every 250 ms, and the moment one answers `pg_is_in_recovery()` as
  true, pgprox asks the token service where that primary's workload lives
  now. See [Read routing](read-routing.md#detecting-a-primarys-own-demotion).
- **The old primary stops answering.** After a second of failed probes it is
  *suspect*, and pgprox asks the same question, with backoff, while it stays
  that way.

The question is `RefreshTopology`, the second call your token service
implements; [Going to production](going-to-production.md#the-one-thing-you-have-to-build)
describes it. Only an answer that names a different server moves anyone. A
network blip your control plane does not confirm moves nobody.

When the answer names a new primary, every session on the old one moves at
its next transaction, with no reconnect. Cached grants naming the old server
are dropped, so a new client is never sent to it, and the query cache drops
the affected tenants, since with asynchronous replication a cached answer may
hold a write the new primary never received.

### A primary that vanishes

A host that drops packets, rather than refusing them, is the hardest case: a
request already sent to it simply gets no answer. A probe that times out
counts as the two seconds of silence it spanned, so the host is suspect after
one such probe, and new transactions wait for the control plane's answer and
then go to the new primary.

Requests that were already sent to the vanished host are answered by the
table above as soon as pgprox knows the host is gone, and it knows in one of
two ways:

- **The control plane names a different server.** pgprox ends every
  connection it holds to the suspect primary, so nothing waits on it.
- **The grant names an address that moved**, a virtual IP or a DNS name your
  control plane points at the promoted replica. The control plane names the
  same address, so nothing moves, but the probe sees a different postmaster
  answering there (its start time differs), and pgprox ends the connections
  that were opened to the old one.

A host that is suspect and neither replaced nor different keeps its
connections, because it may only be slow or briefly unreachable. Those are
bounded at thirty seconds by `TCP_USER_TIMEOUT`, without which a read on a
dead host could wait about fifteen minutes on Linux defaults.

### A planned switchover

When you know a switchover is coming, pause the server on the admin console,
switch, and resume:

```bash
export PGPASSWORD=...   # the --admin-user password
psql -h proxy -p 6432 -U pgprox_admin -c 'PAUSE db-1.internal:5432'
# stop the old primary, promote the replica, update your control plane
psql -h proxy -p 6432 -U pgprox_admin -c 'RESUME db-1.internal:5432'
```

`PAUSE` makes new transactions for that server wait, and answers once this
node's transactions on it have finished. `RESUME` first asks the token
service where the server is now (for at most two seconds), then releases the
waiters against that answer, so they go straight to the new primary. Clients
see a pause of about as long as the switchover took, and no errors.

A few things to know:

- The pause travels to the other nodes in gossip within a tick, but `PAUSE`
  only waits for the node you ran it on. To drain the whole fleet first, run
  `PAUSE` on each node, or wait a moment and check `SHOW SERVERS` on each.
- A pause belongs to the node that issued it. Only that node's `RESUME` lifts
  it, or that node leaving the fleet, so a node that dies holding a pause
  cannot hold everyone for ever.
- Waiters give up after thirty seconds, as they do for a suspect primary.
- A name that no pool or probe on the node knows is refused rather than
  paused, so a typo does not silently pause nothing.

## Replaying a refused write

One kind of failure can be retried without any doubt about what happened. A
primary that has just been demoted refuses a write with `25006` (read-only)
*before* running it. With `retry.replay_refused` on, a single autocommit
statement refused that way is held until the new primary is named, and sent
there once. It is off by default and deliberately narrow: no transaction,
nothing else in flight, an unpinned session, and never `CALL` or `DO`. See
[Configuration](configuration.md#retry).

Nothing else is replayed. In particular `57P01` (the backend was terminated)
is not proof that a statement did not run: a backend can be killed after its
commit record is written and before the answer is sent.

## What pgprox does not do

**It does not choose a primary or promote a replica.** Your control plane
does, and tells pgprox through `RefreshTopology`.

**It does not replay a transaction.** The client has already acted on the
answers to its earlier statements, and a replay could answer differently.

**It does not make an asynchronous replica durable.** If the old primary
acknowledged a commit that never reached the replica you promoted, that
commit is gone, and no proxy can bring it back. Synchronous replication is
what prevents that.

**It does not replay a `COPY ... FROM STDIN`.** The client was partway
through streaming data that pgprox does not keep. A server that dies
mid-copy is reported like any statement in flight, `08007` on its own or
`40001` inside a transaction, as soon as pgprox notices; the rest of the
client's stream is dropped, as Postgres drops it after a failed copy, and
the session carries on.

## How this was checked

**A model.** The rule in the first table is checked by TLC against a TLA+
model of one session, two servers, crashes, promotion, the hold, replay and a
client that ignores errors. It checks that a transaction reported rolled back
left no write anywhere, that one reported committed was committed, that no
server commits part of a transaction and that nothing commits twice. Three
broken variants of the design must each fail the check, so a pass means
something. The table above is printed by the model and the Rust code is
tested against every line of it. `scripts/check-tla.sh` runs it, and CI runs
that on every pull request.

**A live run.** `scripts/failover.sh` puts pgprox, PgBouncer, PgCat and PG
Proxy through each of the four events above against real Postgres, under 40
clients writing and reading, and checks every write afterwards against what
its client was told. None of the four lost, invented, duplicated or
half-committed a write; pgprox dropped no client connection in any scenario,
and answered work already sent to a vanished host within four seconds.
[Compared with other poolers](comparison.md#failover) has the numbers, and
ADR
[0034](internal/product/decisions/0034-a-session-survives-its-upstream-by-saying-only-what-it-knows.md)
has the reasoning behind every rule on this page.
