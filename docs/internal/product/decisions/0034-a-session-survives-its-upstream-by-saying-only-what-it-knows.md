# 0034. A session survives its upstream by saying only what it knows

Status: accepted

## Context

ADR 0020 made an upstream that goes away visible: the client is refused with
`08006` and its socket closes. That is correct and it is blunt. In
transaction pooling an unpinned session's state lives in the proxy, not on the
upstream connection (`resume.rs` replays it onto whichever connection the next
transaction borrows), so an upstream dying is, for the session, a release that
throws the connection away. Closing the client throws away more than the
failure took.

ADR 0027 and 0028 move sessions off a primary that demoted and still answers.
Nothing moves them off a primary that simply vanished: a failed probe is
ignored by design, so no refresh is asked for, and the grant cache keeps
handing out the dead host for up to `grant_ttl_cap`. And no upstream socket
carries `TCP_USER_TIMEOUT` or keepalives, so a read on a host that went away
without a reset waits for the kernel's retransmission limit, about fifteen
minutes on Linux defaults.

The request was resilience that does not cost correctness: hold clients and
switch them to the new primary where that is safe, and never tell a client
something about its work that is not true.

## Decision

**The rule.** A failure is hidden from the client only where the proxy can
prove the server did nothing with the client's work. Everywhere else the
client is told what is known, which is one of two things: *certainly rolled
back*, or *outcome unknown*. The proof comes from three facts the relay
already holds: the transaction status the client last saw, which request was
in flight, and whether the session is pinned. The table that results is
`formal/failover/death-table.txt`, printed from the model below.

| When the upstream dies | Client is told | Session afterwards |
| --- | --- | --- |
| Nothing in flight, not in a transaction | nothing | goes on |
| Nothing in flight, inside `BEGIN` | nothing yet | aborted: `25P02` until `ROLLBACK` |
| A `BEGIN`, or a statement inside `BEGIN` | rolled back (`40001`) | aborted |
| An autocommit statement, or a `COMMIT` | outcome unknown (`08007`) | goes on |
| A `ROLLBACK` | success: the transaction is gone either way | goes on |
| Anything, on a pinned session | `08006` | ends |

**The aborted state is the load-bearing part.** A client told its transaction
failed that ignores the error and keeps going would, on a session that simply
went back to idle, run its remaining statements as autocommit and commit half
a transaction. Under plain Postgres that cannot happen, because the
connection is gone. So the proxy answers `ReadyForQuery('E')` and refuses
every statement with `25P02` until `ROLLBACK`, and answers a `COMMIT` with the
`ROLLBACK` tag, exactly as Postgres does in a failed transaction. A `BEGIN`
that never ran counts as inside: the client believes it is in a transaction.

**Holding is always safe; replay almost never is.** A request not yet sent may
wait for a new primary, because nothing has happened to it. Once sent, it is
replayed in exactly one case: a lone autocommit statement the server refused
with `25006`, which a demoted primary raises before running the write. Not
`57P01`: a backend can be terminated after its commit record is written and
before `CommandComplete` is sent. Replay is off by default.

**The proxy never chooses a primary.** A vanished primary becomes *suspect*
after consecutive failed probes, and the sidecar's `RefreshTopology` is asked
where it is; an override is applied, and cached grants dropped, only when the
answer names a different server. ADR 0027's reason for ignoring a failed probe
still holds for invalidation: a blip the control plane does not confirm moves
nobody. When an override lands, a pinned session still holding a connection to the
old host ends, and the query cache drops the tenants on it, since with
asynchronous replication a cached answer may hold a write the new primary
never received. Read-your-writes watermarks are kept: an LSN stays comparable
across a promotion, because the new timeline continues from where it
branched, so the watermark is still the right lower bound.

**A model checks the rule, and a table carries it to the code.**
`formal/failover/Failover.tla` models one session, two servers, crashes,
promotion with asynchronous replication, the hold, replay, and a client that
may ignore errors. TLC checks every reachable state against four properties:
a transaction reported rolled back left no write anywhere, ever; one reported
committed was committed; no server commits part of a transaction; nothing is
committed twice. Under fairness it also checks that every request is
answered. Three mutants, each the design with one rule switched off (no
aborted state, replaying an unknown outcome, no `TCP_USER_TIMEOUT`), must each
produce a counterexample, so a green run means something. The verdicts are
pure operators; `DeathTable.tla` prints them, `scripts/check-tla.sh` refuses
a table that no longer matches, and the Rust decision is tested against every
line of it.

Writing the model found three bugs in the design as first written, each now
in it: a hold that times out on a `BEGIN` must leave the session aborted, or a
careless client autocommits what follows; a write parked for replay must be
released when the *same* server comes back as primary, not only when another
is named, or it waits forever; and without `TCP_USER_TIMEOUT` a request can
wait on a crashed host forever.

### A planned switchover pauses rather than fails (`M111.7`)

An operator who knows a switchover is coming runs `PAUSE host:port` on any
node's admin console. New acquires for that server wait, as they do for a
suspect primary and under the same thirty-second deadline, and the command
answers once that node's transactions on the server have finished.
`RESUME host:port` releases the waiters against whatever the server then
resolves to. A pause travels in gossip as a new `ClusterDigest::paused` field,
so every node holds the same way within a tick.

A pause is owned by the node it was issued on: only its `RESUME` lifts it,
and so does that node leaving the membership. That is the direction to fail
in, since a node that died holding a pause must not hold the fleet for ever.
Lamport-ordered pause and resume events, which would let any node lift any
pause, were rejected as more machinery than an operator procedure needs.
The field is defaulted on the wire, so a node from before it reads as one
that paused nothing during a rolling upgrade.

`PAUSE` answers once *this* node has nothing in flight on the server. Peers
learn of the pause within a gossip tick and their transactions are not
waited for, so an operator who needs the fleet drained runs `PAUSE` on each
node, or waits a tick and checks `SHOW SERVERS` on each. A name no pool or
probe on the node knows is refused rather than paused. The admin console has
one privilege level: a credential that can `SHOW` can `PAUSE`. Splitting it
was left until an operator asks, since every credential for it is already an
operator's.

### Replaying a refused write is opt-in (`M111.8`)

`Config::replay_refused`, written `retry.replay_refused`, defaults to off.
When on, the relay peeks at the first answer to a lone autocommit `Query`
(no `;` inside, no transaction, unpinned, nothing recorded for the session)
and, only if it is an `ErrorResponse` with `25006`, reads the rest up to
`ReadyForQuery`, drops the connection, holds as an acquire would for a moved
primary, and sends the same text once to the server the override names. No
override within the hold deadline means the client receives the refusal it
would have got with the switch off. The flag lives in `Config` beside `retry`
rather than inside `RetryConfig`, because dial retry and statement replay are
different promises and an operator turning on one must not get the other.

Review added two conditions. A `25006` is waited out only if the demotion
probe sees the server in recovery, or suspect, within half a second, because
a read-only role or database refuses the same way on a primary that never
moved, and without the check every write of such a tenant waited the whole
hold. And the statement must be of a kind Postgres refuses before it runs
(`failover::replay_safe`, an allow-list): `CALL` and `DO` are not, since a
procedure can act outside the database before its first write is refused.
While a write is held its cancel key is released, so the client cannot
cancel it, and a notice between the refusal and its `ReadyForQuery` is not
passed on. Both were judged acceptable for an opt-in path that lasts seconds.

### What the live failover run changed (`M113`)

`M112`'s run put this design through real Postgres events and found four
places where it refused or waited when the rule allowed better. Each fix is
the rule applied further, not a new one: nothing reached the server, so
waiting is safe.

- **A refused dial is waited out, not passed on.** An acquire refused by its
  primary waited 1.5 s for the primary to become suspect and was otherwise
  refused, closing the session. A restart refuses for a fifth of a second and
  never makes a primary suspect, so every session whose next transaction
  arrived during one was closed. Now the acquire tries again, backing off
  from 50 ms to 1 s, for up to `REFUSAL_GRACE` (10 s); a suspicion in that
  time turns it into the hold. The same goes for an acquire whose warm
  connections were all dead. The cost: a primary that answers its probes
  and still refuses a pool for good (a credential, a certificate) is
  refused 10 s later than before.
- **`RESUME` asks where the server is before releasing anyone.** It runs the
  suspicion's refresh at once, acting only on an answer naming a different
  server, so a planned switchover's waiters go straight to the new primary
  rather than dialling the old one before it is suspect.
- **Suspicion counts silence, not probes.** A probe cut off at its 2 s
  timeout counts as the eight polls it spanned, so a host that drops packets
  is suspect after one such probe rather than four (8 s). And a probe given
  up on drops its connection: kept, it was asked again on every poll, timed
  out every time, and held a primary behind a moved address suspect for the
  30 s the kernel took to give up on the socket.
- **An acquire waiting behind a dead pool lets go on a move.** With every
  slot held by a request waiting out `TCP_USER_TIMEOUT`, the next acquire
  waited behind them though the override had already named the new primary.
  It now gives up when the override generation changes and goes round again.

Review of these fixes bounded them. The refusal grace is per server, and a
hold that ends in a move starts it again for the new primary; however the
primary flaps between suspect and answering, an acquire is given up on after
the grace and the hold together. An acquire waiting for a slot is let go only
when *its* primary moves, never for another tenant's, and never for a
replica. `RESUME` waits at most two seconds for the control plane, and asks
only for its own node: peers lifting the same pause through gossip do not
ask, and find the new primary through suspicion as before. A `RESUME` and a
suspicion refreshing at the same moment can both store the same override,
which costs a second generation bump and nothing else.

Requests already sent to a host that vanished still waited for
`TCP_USER_TIMEOUT` before being told `08007` or `40001`. `M114.1` closed that;
see below.

### Ending what waits on a replaced host (`M114.1`)

When a suspicion's refresh stores an override naming another server, the
dialer shuts down every TCP connection it holds to the suspect one. A relay
blocked reading from one of them gets end of file at once, and the death
table answers it exactly as it would have after the user timeout: the
verdict depends on what was in flight, not on how the connection ended, so
ending it sooner changes when the client is told and never what.

Both conditions are needed. Suspect alone is not enough, since a slow query
is not a failure and *Killing in-flight queries when a primary becomes
suspect* stays rejected below. Moved alone is not enough either: a demoted
primary that still answers may be finishing work for its sessions, and a
`RESUME` asks where the server is without severing unless the server is
suspect too. A host that is merely partitioned, alive and severed, cannot
commit what was cut off: a statement inside a transaction needs a `COMMIT`
the client has not sent, and an autocommit statement is told `08007`, which
is true whatever the host does next.

The dialer keeps a duplicate of each TCP connection's descriptor, keyed by
server, and drops it with the stream. `shutdown(2)` acts on the socket, so
the duplicate reaches a read blocked on the original, and owning its own
descriptor means the table never holds a number the kernel could have
handed to another socket. The relay loop is unchanged: no per-read timer and
no waker, so nothing is added to the session future. Unix-socket backends
are not registered, since a co-located Postgres cannot vanish behind a
firewall.

### A different server behind the same address (`M114.3`)

A grant may name an address rather than a server: a virtual IP, or a DNS
name the control plane points at whichever server is primary. Asked where
the primary is, the control plane names the same address, so `M114.1`
never fires, and the live run's virtual-IP arm still waited the full user
timeout on a vanished host; in one round every pool slot was held by such a
wait and 21 clients were closed by the acquire timeout.

The probe now also reads `pg_postmaster_start_time()`, and the watch
remembers which postmaster last answered and the dialer's connection mark
at that answer. When a different one answers, connections opened before
that mark reached the old server, which no longer answers at the address,
and they are ended as in `M114.1`. A connection opened since may have
reached either and is kept. A restart changes the start time too, which
ends connections the restart had already closed. A blip that leaves the
same postmaster in place changes nothing, so a slow query on it is left
alone, as above.

### A copy whose upstream dies (`M114.2`)

A `COPY ... FROM STDIN` reverses the conversation: the client streams and
the server is silent. An upstream write that failed there was a plain I/O
error and ended the session. Now the copy loop reads the client's frame to
its end, so both sides are at a frame boundary, and reports the upstream as
lost; the relay answers from the death table with the copy as the
statement in flight. Every copy frame that arrives with no connection held
is then dropped, which is what Postgres does with copy frames after a
failed copy, and what a client like libpq expects when it sees the error
mid-stream.

The verdict is not sharpened. A copy whose `CopyDone` never reached the
server cannot have committed, so an autocommit copy cut off mid-stream could
be told it rolled back; it is told `08007` like any other autocommit
statement, which is true, and keeps the code on the table the model
checks.

## What was rejected

**Replaying a whole transaction.** The client already acted on the answers to
its earlier statements, and a replay can answer differently.

**Asking the new primary whether a transaction committed.** `pg_xact_status`
answers for an xid, but an xid the old primary assigned after the promotion
point can be handed out again on the new timeline to a different transaction.

**Replaying reads by default.** The router cannot see whether a function in a
`SELECT` writes, calls `nextval`, or sends a `NOTIFY`.

**Killing in-flight queries when a primary becomes suspect.** A slow query is
not a failure. Connections are retired only when the control plane names
another primary, or when `TCP_USER_TIMEOUT` proves the host gone.

## Consequences

- ADR 0020 still holds for pinned sessions; for unpinned ones it is superseded
  by the table above.
- Two `ClientError` variants join `pgprox-core`, for *rolled back* (`40001`)
  and *outcome unknown* (`08007`).
- `scripts/check-tla.sh` needs a JRE and downloads TLC once, pinned by
  SHA-256. It runs in seconds, with the large instance a few more.
- Durability across a promotion stays the database's: with asynchronous
  replication a commit the old primary acknowledged can be lost, and no
  proxy behaviour brings it back. The model checks honesty against the history
  of commits, not against what survived.
