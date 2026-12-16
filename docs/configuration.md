---
title: Configuration
description: "Every setting a node reads: the YAML document, the command-line arguments, and what each defaults to."
---

A node reads two things: command-line arguments that say where it is and what
it listens on, and a YAML document that says what the fleet is allowed to do.
The split is deliberate. Arguments are per-pod and set once; the document is
shared across the fleet, mounted from a ConfigMap, and reloaded without a
restart.

## The document

Default path `/etc/pgprox/config.yaml`, overridden with `--config`. Every node
in a fleet reads the same file and finds itself in it by name.

```yaml
max_client_conns: 10000
drain_grace: 60s
grant_ttl_cap: 300s

servers:
  - server: primary.db.internal:5432
    max_connections: 400
    guaranteed_fraction: 0.5

nodes:
  pgprox-1: {}
  pgprox-2: { mode: draining }

query_cache:
  max_bytes: 64MiB
  max_entry_bytes: 1MiB
  ttl_cap: 30s
  tenants:
    acme: { ttl: 5s }
```

### Top level

| Field | Default | What it does |
| --- | --- | --- |
| `unnamed_prepare_threshold` | `3` | Promote an eligible unnamed read on this occurrence. Zero disables promotion. |
| `unnamed_plan_slots` | `8` | Per-backend limit on adaptive plans. Zero disables promotion. |
| `max_client_conns` | `10000` | Client connections one node accepts. The 10,001st is refused with a message rather than dropped. |
| `drain_grace` | `60s` | How long a draining node waits for transactions to end before force-closing what is left. Read once at startup; see below. |
| `grant_ttl_cap` | `300s` | Upper bound on how long a resolved token may be cached, whatever TTL the token service returns. Read once at startup; see below. |
| `max_replica_lag` | off | How far behind its primary, in WAL bytes, a replica may be and still serve reads, written as a size such as `16MiB`. A replica further behind serves no session until it catches up. Off means no ceiling: a session that has never written accepts any healthy replica. Read once at startup. See [Read routing](read-routing.md#a-ceiling-on-lag) and ADR 0036. |
| `read_spread` | `round_robin` | How reads spread across a database's replicas. `round_robin`: each session takes the replicas that qualify in turn. `database`: every read of a database goes to one replica, the same on every node, falling back to the next when it cannot serve. Read once at startup. See [Read routing](read-routing.md#keeping-a-database-on-one-replica) and ADR 0042. |
| `zone` | none | This node's zone: an availability zone, rack or room, any label. Reads prefer replicas the resolver or discovery placed in the same zone, and spill elsewhere when that replica is down, behind or busier than the others. The `PGPROX_ZONE` environment variable, when set and not empty, overrides it. Read once at startup. See [Read routing](read-routing.md#preferring-the-nodes-own-zone) and ADR 0043. |
| `replica_discovery` | off | Finds each primary's replicas from `pg_stat_replication` instead of the resolver's list, for grants that leave the list to discovery. See [Replica discovery](#replica-discovery). Read once at startup. |
| `min_server_version` | `14` | The oldest Postgres major an upstream may run. A connection to an older server is refused when it opens, and the log names the server's release and this floor. Cannot be set below 14, the oldest major `scripts/regress.sh` tests. Read once at startup. See ADR 0032. |
| `shadow` | off | Selects tenant traffic for replay on isolated PostgreSQL instances. See [Shadow traffic](#shadow-traffic). |
| `live_replication_limit` | `0` | Maximum dedicated live replication connections per node. Both physical and logical PostgreSQL replication use the live primary exclusively. |

`max_replica_lag` and `read_spread` do not reload either: they are given to
each replica watch when the watch is built.

### Replica discovery

```yaml
replica_discovery:
  login_file: /etc/pgprox/monitor   # first line: role:password
  tls_name: primary                 # or domain
  port: 5432                        # default: the primary's own port
  interval: 5s
  follow_promotion: false           # opt-in; see below
  zones:                            # subnet: zone, first match wins
    10.0.0.0/20: us-east-1a
    10.0.16.0/20: us-east-1b
```

One loop per primary asks it for its streaming standbys as the login in
`login_file`, which needs `pg_monitor` (without it Postgres hides every
standby's address, and the log says so once). The file is read at startup,
and a node whose file is missing or malformed does not start. Standbys are
dialled by address, so with TLS a replica's certificate must carry the
primary's host name (`tls_name: primary`, what a cluster-wide certificate
does) or some name under the primary's parent domain (`tls_name: domain`).
Use `domain` only where the primary's parent domain belongs to you, as an RDS
endpoint's cluster-specific domain does: under a domain a provider shares
between customers, such as `postgres.database.azure.com`, any customer's
certificate from the same CA would pass.
Discovery is for replicas reachable at the address they stream from, such as
pods on one network; where they are not, as on RDS, have the resolver list
them. A grant uses discovery when its resolver says `Discover`, or says
nothing and lists no replicas. Sessions take a changed list at their next
transaction. See ADR 0043.

`follow_promotion: true` lets a node move a primary's sessions to a promoted
replica when nothing else tells it where the primary went. Only after the
primary has missed every probe of its suspect window (about a second) and the
resolver's topology refresh named no other primary, the node asks each replica
discovery last found whether it is still in recovery. It follows only if
exactly one says it is not, on a timeline above the one the old primary last
reported; two claimants, or none past the old timeline, follow nothing. The
answer is taken once per cluster, not per database, and sessions keep their
own credentials. A later resolver answer replaces it. Leave it off unless
your control plane (Patroni, for one) guarantees a single primary: the proxy
cannot see a split brain the replicas do not report.

`drain_grace`, `grant_ttl_cap` and `min_server_version` do not reload, the
same as `retry` and `client_idle_timeout` below: `drain_grace` is copied into
the drain sequence once when the node starts, `grant_ttl_cap` is baked into the
resolver's cache once when it is built, and `min_server_version` is given to
the upstream connector once when it is built. `SHOW CONFIG` reports all three
as `changeable: no` for this reason, and `GET /v1/config` the first two — the
`value` column comes from the live document, but changing one there takes
effect the next time the node starts, not on the next reload.

`min_server_version` drops support for older releases. It does not switch
anything on. pgprox reads each connection's release from what the server
reports at startup, and uses what that release offers on that connection, so a
fleet partway through an upgrade is served correctly whatever the floor is.

### Shadow traffic

Shadowing is off by default. Follow the [traffic shadowing guide](traffic-shadowing.md)
to run a read-only trial and interpret the replay metrics.

Each rule applies to one authenticated tenant and can also match the exact
startup database, role, and `application_name`. `percent` ranges from 0 to
100. Set `client_opt_in: true` to also require `SET pgprox.shadow = 'on'` for
the session or a leading `/* pgprox:shadow */` on the first statement of
a transaction. A hint on a later statement selects the next unit. Use
`SET pgprox.shadow = 'off'` to leave the session opt-in.

```yaml
shadow:
  connections: 8
  queue: 32
  unit_bytes: 1MiB
  timeout: 5s
  wait_timeout: 100ms
  spool: /var/lib/pgprox/shadow
  spool_bytes: 64MiB
  retention: 1h
  targets:
    migration:
      server: migration.db.internal:5432
      database: accounts
      role: accounts_shadow
      password_env: ACCOUNTS_SHADOW_PASSWORD
      isolated: true
  tenants:
    acme:
      targets: [migration]
      database: accounts
      application: billing
      percent: 5
      client_opt_in: true
      sampling: transaction
      writes: rollback
      delivery: best_effort
```

- `sampling` defaults to `session`. `transaction` makes a new decision for
  each complete transaction or autocommit exchange. A resolver can choose the
  sampling mode per tenant.
- `writes` defaults to `read_only`, which filters writes and enforces
  read-only transactions independently of client settings. `commit` relays committed
  live work after observing its outcome. `rollback` exercises transactional
  effects and rolls them back. Both write policies require `isolated: true`.
  Use an isolated deployment with dedicated restricted logins and control
  any external effects. PostgreSQL sequences and effects outside the database
  can survive rollback. Replay skips prepared transaction control and other
  commands whose effects it cannot contain safely.
- `delivery` defaults to `best_effort`. Queue or size limits can drop replay
  work while the live session continues. `wait` holds the live completion for
  up to `wait_timeout` and returns the original result on timeout. `durable`
  journals complete units locally and resumes pending work across restarts
  using the configured password reference. A write with an uncertain
  outcome stalls its stream for investigation. A durable queue has bounded
  capacity and retention. Durable replay preserves order within each stream
  and uses at most 16 workers within `shadow.connections`. When multiple
  endpoints are configured, one endpoint can use up to half of those workers,
  rounded up.
- A configured rule uses exactly one target and a password from
  `password_env`. With `resolver: true`, the offered host, port, database,
  role, and TLS mode must match one of the named targets exactly. TLS is
  verified by default. A durable resolver rule also needs an operator
  password reference for each allowed target so replay can authenticate after
  restart. [Resolver plugins](resolver-plugins.md#shadow-offers) describes
  the offer format.

Keep each node's durable spool on its own encrypted volume. It contains the
captured SQL and PostgreSQL parameters. Keep the mount available at the same
absolute path across restarts. Admin SQL `SHOW SHADOWS` lists stalled streams
by ID, unit, and reason. After investigating, use `DISCARD SHADOW <id>` to
discard that stream's queued work. Metrics report replay outcomes, queue
depth, and timing. Mismatch logs include SQLSTATE, command outcomes, row
counts, and elapsed times.

Physical libpq replication clients may request the startup database
`replication`. Authorize that database name explicitly in the resolver for
the intended replication login. PostgreSQL still enforces its replication
role permissions.

### `servers`

One entry per upstream Postgres. The cap here is the fleet's total, not one
node's.

| Field | What it does |
| --- | --- |
| `server` | Host and port of the upstream, or a socket directory and port for a Postgres on the same host (see below). |
| `max_connections` | Connections the whole fleet may hold on this server. |
| `guaranteed_fraction` | Share of the cap divided evenly across nodes as a floor. The rest is a free pool nodes lease from the leader. |

Set `max_connections` to the server's own `max_connections` minus a reserve for
superuser and maintenance sessions. Using the raw value risks locking the
operator out at exactly the moment they need to intervene.

`guaranteed_fraction` trades responsiveness against fairness. At `1.0` every
node gets a fixed share and never coordinates, which wastes capacity when load
is uneven. At `0.0` every connection needs a lease from the leader. The default
of `0.5` gives each node a floor it can use without asking and leaves half the
cap to follow the load.

**One node in front of one database**, the shape a single PgBouncer replaces,
has nobody to be fair to. Set `guaranteed_fraction: 1.0` there: the node may
use the whole cap from its first client. At the default it starts on half,
and the rest arrives as a lease once the node has led for one lease term,
about five seconds after it starts.

A new pool starts at the node's guaranteed share for its server, at most 50,
until the first allowance reaches it within a second; after that it may grow
to the whole cap. The demotion probe each node keeps on a primary, and the
replica poller's connection to each replica, count against the node's share
of that server. Pools and probes reserve a shared slot before opening a
socket. A probe whose node is at its allowance tries again on a later poll.
An admission refusal counts as quota demand even before the first pool exists.
Give each node a share of at least two to leave room for both client work and
its primary probe.

If a node's allowance falls, new dials stop while its open and opening
sockets fill that allowance. The pools shed idle sockets and release excess
busy sockets when their work reaches a transaction boundary. The current
cluster lease protocol can reassign expired shares while another node still
holds transactions opened under those shares. Leave room in PostgreSQL for
that transition and for separate `CancelRequest` connections.

Both fields reload. A cap raised during an incident reaches the fleet on the
next tick rather than at the next restart.

#### A Postgres on the same host

A host that starts with `/` is a socket directory, the way libpq reads one:
`/var/run/postgresql:5432` dials the Unix-domain socket
`/var/run/postgresql/.s.PGSQL.5432`. The token service names the backend the
same way, and this entry must use the same spelling, because the cap is keyed
on the string.

**A node dials only the directories it was started with**
`--upstream-socket-dir`, and refuses any other socket path a grant names.
That is deliberate, for two reasons:

- A socket path names a different machine on every node. The fleet treats
  `/var/run/postgresql:5432` as one server with one cap, so a token service
  shared by the fleet must only return it to tenants whose every reachable
  node has that same Postgres beside it. Pass the flag only on those nodes.
- Postgres commonly authenticates `local` connections by `peer` or `trust`
  (the official image ships `local all all trust`). Either one admits a
  connection by who the proxy process is, not by the password the token
  service returned. Use `scram-sha-256` on the `local` lines that pgprox
  reaches, so the credential still decides access.

It skips the TCP stack on both ends of the upstream connection. On a
co-located Postgres it measured about 2 µs less proxy CPU and about 6 µs less
CPU across the host per transaction
([run-2026-12-09-kernel-networking.md](internal/product/perf/run-2026-12-09-kernel-networking.md)).
TLS is refused on a socket path, since Postgres does not offer TLS there: a
backend that asks for both fails to connect rather than falling back.

The admin API's pool reset names a server in its URL path, so a socket
directory's slashes go percent-encoded there: `/var/run/postgresql:5432` is
`%2Fvar%2Frun%2Fpostgresql:5432`.

#### Replicas, which you cannot list in advance

Replicas do not appear here and mostly cannot: they arrive from the token
service in a grant, so a node learns a replica host at the moment a session
first presents it. **A replica inherits the entry of the primary it replicates**,
which is why the primary needs one and the replica does not.

An upstream that nothing declares a cap for, directly or by inheritance, has its
pools **held at zero** and logs a line naming the server. That is deliberate and
it is the one place this document fails closed rather than choosing a default.
A cap nobody wrote down is not a cap, and
[the mission](internal/product/mission.md) gives exceeding one no graceful
degradation. The symptom is clients queueing on that server, and the fix is
either an entry for it or an entry for the primary it replicates.

### `nodes`

Keyed by node name, which is the `--node-name` a pod was started with. An empty
map value means the node runs normally.

| Field | Values | What it does |
| --- | --- | --- |
| `mode` | `active`, `draining` | `draining` stops the node accepting new clients and closes existing ones at their next transaction boundary. |

Draining a node is a config change, not a signal. Write `mode: draining`,
reload, and the node stops taking work without dropping anything mid
transaction. See [Operations](operations.md#draining-a-node-for-upgrade).

### `query_cache`

Off unless configured, and off per tenant unless that tenant is listed. A
tenant opting in is stating that reads this stale are acceptable for its own
workload, which nobody else can decide for it.

| Field | What it does |
| --- | --- |
| `max_bytes` | Total result bytes this node may hold. A byte budget rather than an entry count, because nothing bounds the size of one result. |
| `max_entry_bytes` | Largest single answer the proxy will hold while deciding whether to cache it. Spent per session in flight, so it is a separate resource from `max_bytes`. |
| `ttl_cap` | Ceiling on any tenant's TTL. |
| `tenants` | Per-tenant opt-in, each with its own `ttl`. |

The proxy checks the remaining recording budget before reading each result
frame. When a frame exceeds the budget, the rest of the result streams to
the client. Extended-protocol Bind bodies larger than 16 KiB bypass the
query cache. The proxy reads the portal and statement names for routing and
writes the parameters to PostgreSQL directly from its receive buffer.

The cache promises bounded staleness and nothing stronger. It invalidates on
writes it sees, which improves on that bound but does not make it
read-your-writes: it only sees writes that pass through the same node.

### `retry`

Off unless configured. When a new connection to an upstream fails outright —
refused, unreachable, the database mid-restart — pgprox normally reports that
to the client on the first attempt, the same as it always has. This section
says how many more chances to give it first.

| Field | Default | What it does |
| --- | --- | --- |
| `attempts` | `0` | How many times to retry after the first failure. `0` disables retry entirely. |
| `base` | `20ms` | The delay before the first retry, before backoff or jitter. |
| `max` | `2s` | The delay no retry waits longer than. |
| `replay_refused` | `false` | Send a lone autocommit statement once more, to the new primary, when the old one refused it with `25006` (read-only). See below. |

```yaml
retry:
  attempts: 3
  base: 20ms
  max: 2s
```

Backoff is full jitter: each retry waits a random amount between zero and
`min(max, base * 2^attempt)`, doubling the ceiling each time up to the cap.
That is what keeps a fleet of proxies whose upstream just came back from
retrying in lockstep and hitting it with the same burst that just knocked it
over.

**This applies only to opening a new connection, never to a statement already
sent.** Nothing has reached any server when a dial fails, on any attempt, so
retrying costs nothing and risks nothing: it cannot duplicate a write, because
no write has happened yet. A statement mid-flight is a different question this
does not answer; see ADR
[0029](internal/product/decisions/0029-retry-is-scoped-to-a-dial-that-sent-nothing.md)
for the reasoning and what is deliberately left undone.

`replay_refused` is the one exception, and it is narrow. A primary that has
been demoted refuses a write with `25006` before running it, so that statement
provably did nothing. With this on, a single autocommit statement, sent alone
with nothing else in flight on an unpinned session, that comes back `25006` is
held until the control plane names a new primary (thirty seconds at most) and
sent there once, provided the probe sees the old primary in recovery within
half a second; a read-only role or database on a primary that never moved
gets its `25006` straight away. If no new primary is named in time, the
client gets the original `25006`. `CALL` and `DO` are never replayed. Anything else, including `57P01`, is never replayed; see ADR
[0034](internal/product/decisions/0034-a-session-survives-its-upstream-by-saying-only-what-it-knows.md).

This section does not reload without a restart. `max_client_conns` and each
server's cap in `servers:` do, because the tick loop that applies them was
built to; `retry` was not wired through it. A change here takes effect the
next time the node starts.

### `client_idle_timeout`

Off unless configured. How long an authenticated client may go without
sending anything, between transactions, before it is closed.

```yaml
client_idle_timeout: 10m
```

A session holding a connection is never a candidate, whatever the client on
the other end of it is doing: this is about a client that authenticated and
then went quiet, not about a slow transaction. Closed the same way a shed
client is, with `57P05`/`idle_session_timeout`, the code Postgres's own
`idle_session_timeout` setting uses, so a driver that already handles that GUC
against a real Postgres server needs nothing new to handle this.

Read once at startup, like `retry`: a change here also takes effect the next
time the node starts, not on the next document reload.

### Adaptive unnamed reads

Both settings accept integers from 0 to 255 and take effect at startup.
The first two identical unnamed reads normally use PostgreSQL's unnamed
statement. The third creates a named plan on that connection. Subsequent
requests reuse it and send fresh parameter values. PostgreSQL chooses
between custom and generic plans. For workloads sensitive to parameter
skew or changes in result column types, set `unnamed_prepare_threshold: 0`
to request fresh parsing.

Admission requires a leading read-only Parse on an idle checkout by the same
client. SQL and declared parameter types must match exactly and together fit
in 4096 bytes. Query-cache traffic bypasses promotion. Each backend keeps a
separate list of recent candidates with the same limit as its adaptive plans.
PostgreSQL retains plan memory until slot replacement, deallocation or disconnect.

`pgprox_unnamed_plan_total` reports `promoted`, `reused`, `evicted` and
`invalidated` events by node and result.

## Command-line arguments

| Argument | Default | What it does |
| --- | --- | --- |
| `--config` | `/etc/pgprox/config.yaml` | Where the document is. |
| `--sidecar` | `/var/run/pgprox/sidecar.sock` | Unix socket of the token service. |
| `--node` | `1` | This node's number, used in cancel keys and quota requests. |
| `--node-name` | `pgprox-1` | This node's key in the document's `nodes` map. |
| `--listen` | `0.0.0.0:6432` | Where clients arrive. |
| `--admin` | `0.0.0.0:9090` | Metrics, health probes and the admin API. |
| `--gossip` | `0.0.0.0:6433` | Where peers exchange state. |
| `--tls-cert`, `--tls-key` | none | The certificate this node presents to clients. |
| `--require-tls` | off | Refuse clients that will not use TLS. |
| `--insecure-plaintext-auth` | off | Starts anyway with `--require-tls` off. See below. |
| `--client-auth` | `jwt` | How tenants log in: `jwt` in the password field, `password` for the startup role's own password, or `scram` for SCRAM-SHA-256 against a verifier from the sidecar. See [Security](security.md#a-role-and-its-password-instead-of-a-jwt). |
| `--upstream-ca` | none | CA for verifying upstream Postgres certificates. |
| `--upstream-socket-dir` | none | A directory holding a co-located Postgres's Unix socket, which a backend may then name as its host. Absolute; repeatable. See [A Postgres on the same host](#a-postgres-on-the-same-host). |
| `--resolver-wasm` | none | Local WASI 0.2 component. See [Resolver plugins](resolver-plugins.md) for capability flags. |
| `--resolver-native` | none | Local trusted Linux shared library. See [Resolver plugins](resolver-plugins.md). |
| `--resolver-http` | off | Allow outbound HTTP and HTTPS for the WASI resolver. |
| `--resolver-sockets` | off | Allow outbound sockets for the WASI resolver independently of HTTP. |
| `--resolver-dir` | none | Give the WASI resolver read-only access to an absolute directory at the same path. Repeatable. |
| `--resolver-env` | none | Pass one named environment variable to the WASI resolver. Repeatable. |
| `--admin-user` | none | Name of a role allowed to authenticate with SCRAM instead of a JWT. Its password comes from the environment, never the command line. |
| `--peer` | none | A peer as `number=host:port`. Repeatable. |

Port 6432 rather than 5432 so a proxy sharing a host with the database it
fronts does not collide with it.

### TLS

Without `--tls-cert` a client asking for TLS is told no and decides for itself
whether to continue in the clear. With `--require-tls` it is refused instead.

A deployment carrying JWTs or passwords in the password field wants `--require-tls`.
With `--client-auth scram` no credential crosses the wire, so the node starts
without it, as Postgres would. Set `PGPROX_SCRAM_MOCK_KEY` to the same value on
every node in that mode, so an unknown role gets the same mock salt from all of
them. The
default is off because a node with no certificate and `require_tls` on would
refuse every client, which is a worse first experience than a node that says
what it is doing.

A node always wires a JWT-capable resolver, so `--require-tls` off is refused
at startup unless `--insecure-plaintext-auth` is also given, in which case a
JWT can travel in the clear. The default `Options` sets neither, so a node
started with nothing on this axis does not come up — this stopped being
operator discipline the deployment could get wrong by omission with `M88.7`.
The one place this repo names `--insecure-plaintext-auth` is the scale and
compare measurement stacks (`scale.sh`, `compare.sh`, `compare-native.sh`), because `bin/pgload` does not speak TLS and the
comparison they make needs both sides on the same axis.

`--upstream-ca` is separate and applies to connections the proxy makes. Without
it the root store is empty, so any backend whose grant asks for a verified
connection fails to verify. That is the safe direction and it is not a working
deployment against a TLS-requiring database.

### Peers

Given, not discovered. A node that discovered its own fleet would be deciding
the fleet size, and the guaranteed share is divided by the configured size on
purpose. Keyed by number because a quota request has to reach one specific node,
the leader, rather than whichever peer answers first.

```bash
pgprox --node 1 --node-name pgprox-1 \
       --peer 2=pgprox-2:6433 --peer 3=pgprox-3:6433
```

## Experimental I/O workers

Leave `PGPROX_IO_WORKERS` unset or set it to `1` to use the standard Tokio
runtime and a single pool directory. Values from `2` to `32` start that many
dedicated single-thread I/O runtimes alongside the coordinator. Other values
fail startup. Restart the process to change this setting.

The listener favors workers with fewer connections and shorter handoff queues.
A connection stays on its worker until it closes. Each worker owns its upstream
sockets. All workers share the client ceiling, server admission limit and
upstream handshake budget.

Before the first quota update, each worker can open at most one connection
per new pool key, subject to the server cap. Each tick gives lightly loaded
keys their demand first and divides the remainder among busier keys. Workers
within a key share slots according to demand. When slots are scarce, keys and
workers take turns. A tenant with several database, role or credential bindings
can have more than one key.

Test cold starts and per-tenant tail latency before enabling this mode.
A worker can wait for the next quota update or for another worker's transaction
to finish. Track each tenant separately because aggregate latency can hide
delays for a tenant that completes very few queries.

## Reloading

The document reloads without a restart. Arguments do not. Anything you might
change during an incident lives in the document, which is why draining is a
field there rather than a signal.

Reloads are counted in `pgprox_config_reload_total` by outcome. A document that
fails validation is rejected and the running configuration stays, so a bad
ConfigMap does not take a node down.

Every validation error names the offending field. A config error at startup
with no field name means reading the whole file to guess.
