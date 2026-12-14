---
title: Traffic shadowing
description: "Test a PostgreSQL migration with sampled live traffic, compare command outcomes and investigate stalled replay."
---

Traffic shadowing lets you try a PostgreSQL upgrade, schema change or new
hardware with queries your application already sends. pgprox replays selected
work on a separate database and compares the outcomes. **Only the live
database answers the client**, even when replay fails.

[Read routing](read-routing.md) chooses a server to answer a read. Shadowing
adds a second execution, so plan for extra load on the shadow database.
Replication connections stay on the live server.

## How replay works

1. pgprox checks the authenticated tenant against the operator's rules.
   A rule can narrow the selection to an exact startup database, role or
   `application_name`. A client hint can opt in only within that policy.
2. pgprox samples whole sessions by default. With `sampling: transaction`,
   it makes a new choice for each transaction or autocommit exchange. A
   transaction with ten statements gets one decision for all ten.
3. A worker uses a dedicated connection to replay the selected work on an
   approved target. The [delivery mode](#choose-a-delivery-mode) controls
   queueing and whether the client waits.
4. pgprox compares SQLSTATE, command outcomes and counts of returned and
   affected rows. It records elapsed time separately.

**A match can hide different data.** If `SELECT count(*) FROM invoices`
returns 120 on live and 115 on the shadow, both executions returned one row
and can count as a match. Check data values independently before cutover.

## Try a migration with reads

Start with a single test client. This example assumes tenant `acme` uses
database `accounts` and the test client connects with
`application_name=shadow-check`.

### Prepare the target

Restore a representative snapshot on the migration server and apply the
proposed change there. Create a restricted login named `accounts_shadow`
with access to the objects you want to test. Give the pgprox process its
password through `ACCOUNTS_SHADOW_PASSWORD`. TLS verification is on by default.

Use a separate deployment approved to receive the tenant's SQL and parameters.
pgprox rejects a target address that matches the grant's primary or a
replica. Check that DNS aliases also lead to a separate deployment.

### Select the test client

Add this top-level block to the [configuration document](configuration.md#shadow-traffic).
Replace the target address and tenant details with your own.

```yaml
shadow:
  targets:
    migration:
      server: migration.db.internal:5432
      database: accounts
      role: accounts_shadow
      password_env: ACCOUNTS_SHADOW_PASSWORD
  tenants:
    acme:
      targets: [migration]
      database: accounts
      application: shadow-check
      percent: 100
      client_opt_in: true
      sampling: transaction
      writes: read_only
      delivery: best_effort
```

Here, 100% applies only to matching traffic that opts in. The default
`read_only` policy filters writes and enforces read-only transactions on
the shadow. For dynamic destinations, see [resolver offers](resolver-plugins.md#shadow-offers).

### Verify one replay

After the node loads the rule, note its [replay counters](#monitor-replay).
Open a new connection through that node with the startup settings above.
In autocommit mode, send the following as a single query.

```sql
/* pgprox:shadow */ SELECT 1;
```

The client should see `1` even if the shadow is down. On an otherwise idle
node, expect `submitted` and then `match` to increase by one. If nothing is
submitted, check the authenticated tenant, startup settings, password
environment variable and target address. Make sure the client preserves
the leading comment.

To test a series of queries, opt in for the session. Send each statement
separately on the same connection.

```sql
SET pgprox.shadow = 'on';
SELECT current_date;
RESET pgprox.shadow;
```

### Expand the trial

For a billing workload, change `application` to the application's actual
startup name and lower `percent` to 5. Keep `client_opt_in: true` for
participating clients, or remove it to sample all matching clients.
Set `percent: 0` to stop selecting new sessions.

Use session sampling when later statements depend on earlier ones, such as
queries against temporary tables. If a shadow connection disappears and
pgprox cannot reconstruct the required state, replay of that stream stops.

## Test writes safely

Both write modes require `isolated: true` on the target. Isolate the deployment
and disable external integrations before enabling either mode. The flag
declares that you have done this. A rollback can still advance sequences
or leave effects in external systems.

| Set `writes` to | Use it when |
| --- | --- |
| `read_only` (default) | You want to exercise reads and skip work that writes. |
| `rollback` | You want to exercise writes and roll back their transactional changes on the shadow. |
| `commit` | You want committed live changes to persist on the shadow after pgprox observes the live outcome. |

Sampling can omit writes that later queries depend on. A missing row may
reflect the sample or the age of the snapshot. Investigate both before
attributing a difference to the migration.

## Choose a delivery mode

| `delivery` | Effect on live work and replay |
| --- | --- |
| `best_effort` (default) | Live work continues without waiting for replay. A full queue or oversized unit can cause drops. |
| `wait` | pgprox holds the live completion for up to `wait_timeout` (100 ms by default). The client still receives the live result on timeout. |
| `durable` | pgprox journals complete units locally and resumes pending work in stream order after restart. Capacity and retention are bounded. |

For durable replay, give each node its own encrypted volume. The spool
contains SQL and parameter values. Keep the same absolute mount path and
password references available across restarts. See [Shadow traffic settings](configuration.md#shadow-traffic)
for queue, connection and storage limits.

## Monitor replay

Read these metrics from the node's `/metrics` endpoint. Compare changes over
the same interval for both databases.

| Metric | What to look for |
| --- | --- |
| `pgprox_shadow_units_total{outcome="submitted"}` | Work entering replay. A submission can later produce a match or mismatch. |
| `pgprox_shadow_units_total{outcome="match"}` and `outcome="mismatch"` | Completed comparisons. For differences, look for `shadow outcome differs` in the node log and compare SQLSTATE, command outcomes and row counts. |
| `pgprox_shadow_units_total` with `dropped`, `timeout` or `failed` | Gaps in replay coverage. Check queue limits, target reachability and database load. |
| `pgprox_shadow_duration_microseconds_total` | Cumulative time for compared work by `leg="live"` and `leg="shadow"`. Compare increases over the trial to spot slower execution. |
| `pgprox_shadow_queued` | A growing queue suggests workers cannot keep up. Reduce the sample while investigating. |
| `pgprox_shadow_stalled` | Streams needing investigation on this node. |

### Investigate a stalled stream

If a durable write might already have committed, replay stops for that
stream to avoid executing it twice. Connect to the affected node with
[admin SQL](admin.md) and run the following command.

```sql
SHOW SHADOWS;
```

Use the stream ID, unit and reason to investigate the shadow database.
For `uncertain_write`, verify whether the change took effect and decide
how to reconcile the test data. **`DISCARD SHADOW <id>` permanently drops
the stream's queued work.** Use it only when you can abandon that work.
