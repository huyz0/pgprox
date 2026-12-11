# pgprox

A multitenant connection pooler for Postgres. Clients authenticate with a JWT,
an external service resolves which database and credentials that token maps to,
and the proxy multiplexes a very large number of client connections onto a small
capped pool of upstream ones across several nodes.

Current release: **v0.1.1**. See [CHANGELOG.md](CHANGELOG.md) for what it
contains, and [Going to production](docs/going-to-production.md) for what
changes between the stack `scripts/e2e.sh` brings up and a real deployment.

## What it is for

One Postgres server hosts up to 5,000 tenant databases, each with its own role
and password. Those tenants' applications open thousands of connections between
them. The server has room for a few hundred.

pgbouncer solves that for one database. pgprox solves it when the credentials
differ per tenant, arrive as a JWT, and the cap has to hold across several proxy
nodes that share no memory. That last part is the hard one and it is why there
is a gossip layer.

```
  clients ──JWT──▶ pgprox ──▶ your token service (you implement this)
                     │
                     └──pooled──▶ Postgres primary + replicas
```

## How it compares

Each pooler pinned to one core of the same 4-vCPU VM, everything native, three
rounds, pgprox at `main` after `M111`. [Compared with other
poolers](docs/comparison.md) has the features and the method.

| | CPU per `pgbench -S` transaction | bytes per idle connection | failed requests, 2,000 clients, cap 60, one round |
| --- | --- | --- | --- |
| PgBouncer 1.26.1 | **15.0 to 21.2 µs** | **1,180** | **0** |
| pgprox | 16.4 to 21.3 µs | 8,339 | **0** |
| PgCat 1.3.0 | 21.8 to 43.2 µs | 33,908 | 18,514 |
| PG Proxy | 29.6 to 52.6 µs | 23,588 to 24,052 | about 3,000 |

CPU is the pooler's own user and kernel time, Postgres over TCP, the range
across three protocols at 10 and 100 clients. PgBouncer is the leanest.
pgprox is the only one of the four that holds one cap across several nodes,
and the only one where a token decides each connection's backend and
credentials; this table measures neither.

## Run it

```bash
scripts/e2e.sh
```

Brings up three proxy nodes, a primary, two replicas and a mock token service,
then asserts the properties the stack is meant to have. Full walkthrough in
[Getting started](docs/getting-started.md).

## Documentation

| | |
| --- | --- |
| [Getting started](docs/getting-started.md) | Run the stack and send it a query |
| [Going to production](docs/going-to-production.md) | What changes to run this against a real database and a real sidecar |
| [Migrating from PgBouncer](docs/migrating-from-pgbouncer.md) | What maps directly, what has no equivalent, what to check before cutting over |
| [Compared with other poolers](docs/comparison.md) | pgprox beside PgBouncer, PgCat and PG Proxy: features, CPU, memory, latency |
| [Features and limits](docs/features.md) | Pooling, pinning, replicas, caching, and what is not supported |
| [Failover and resilience](docs/failover.md) | What a client sees through a restart, a promotion, a vanished host or a switchover |
| [Multitenancy](docs/multitenancy.md) | What keeps tenants apart, and where the boundary really is |
| [Configuration](docs/configuration.md) | Every setting, what it does, what it defaults to |
| [Resolver plugins](docs/resolver-plugins.md) | Use a WASI component or a trusted native library for backend resolution |
| [Operations](docs/operations.md) | Deploy, drain, observe, diagnose |
| [Clustering and deployment](docs/clustering.md) | How nodes hold one cap between them, and how to deploy them |
| [Admin and management](docs/admin.md) | Every `SHOW`, every endpoint, every state change |
| [Security](docs/security.md) | Threat model, authentication, credential handling |
| [Pre-launch security checklist](docs/security-checklist.md) | The same decisions, as a checklist rather than three pages |
| [FIPS builds](docs/fips.md) | The validated build, what it costs, how to verify it |
| [Architecture](docs/architecture.md) | How it works and why it is built this way |
| [Request flow](docs/request-flow.md) | One frame through the proxy, and what touches it |
| [Performance](docs/performance.md) | What has been measured, on what, and what has not |
| [Optimizations](docs/optimizations.md) | The work behind those numbers, including what was refused |

## What it will not do

Exceed a configured upstream connection cap. Everything else degrades; this
does not, because breaching the cap can lock an operator out of the database for
every tenant on it.

Serve a stale read to a session that has written. Replica routing tracks each
session's write position and will not send a read to a replica behind it.

Drop a connection mid-transaction for any reason under its own control. Drain,
rebalance and shed all wait for a transaction boundary.

## Licence

Apache-2.0. The terms are in [LICENSE](LICENSE), which is the copy section 4(a)
requires you to pass on.
