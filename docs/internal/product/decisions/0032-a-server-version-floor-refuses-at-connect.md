# 0032. A server version floor refuses at connect, and features are read per connection

Status: accepted

## Context

pgprox serves Postgres 14 to 18. `M97` made that a tested claim, not just
a hope: `scripts/regress.sh` runs Postgres's own suite through the proxy on
each of those majors, and the driver matrix runs on all five.

An operator asked for a setting to say which releases a fleet supports, "so we
can optimise for speed or feature". There are two parts to that request.

The first is a floor. A tenant whose upstream is older than the fleet supports
should be refused clearly, and the refusal should name the release. Today such
a tenant is served until some statement depends on something the older release
lacks, and the error then names neither the release nor the proxy.

The second is using newer servers. Postgres 18 reports `search_path` as a
parameter, and it speaks protocol 3.2 with cancel keys of up to 256 bytes.
Postgres 17 fires event triggers on login. There are more of these, and the
proxy can use each one when the server it is talking to has it.

## Decision

`min_server_version` is a top-level setting holding a major number. Its default
is 14, the oldest major the regression suite covers, and the configuration is
refused if it is set lower. A floor below what is tested would be a promise
nothing checks.

The floor is enforced in `PgConnector::open`, after authentication, from the
`server_version` the server reports at startup. Every connection already
collects that value, so the check costs nothing on the wire. A server below the
floor fails with `PoolError::ConnectFailed`, and the reason names the server's
release and the floor. The client sees what any failed connect shows it.

A server whose version cannot be read is let through. A fork, or a proxy in
front of Postgres, may spell its version differently, and refusing it would
turn that spelling into an outage. The floor exists to stop servers known to be
too old. It does not demand proof of age.

Features are read per connection, from that connection's own startup
parameters, through `pgprox_session::version::ServerVersion::features`. They
are never read per node or per tenant: a tenant's primary can be upgraded
before its replicas, and a fleet in the middle of a rolling upgrade serves both
releases at once.

The setting is read once at startup, like `retry` and `client_idle_timeout`.
`SHOW CONFIG` reports it as `changeable: no`.

## What was rejected

**A floor that turns features on fleet-wide.** For example, "18 or later, so
assume protocol 3.2 everywhere." Each feature this proxy could use is cheap to
detect from a value it already holds. Each one either costs no extra round
trip to fall back from (protocol minor version negotiation is in the startup
reply), or it can be decided per connection. A floor that assumed a feature
would save nothing measurable. It would also turn a single un-upgraded replica
into a protocol error instead of a slower path. So the floor drops support. It
never switches behaviour on.

**Probing with a query.** `SHOW server_version_num` would cost a round trip on
every new connection to learn something the startup packet already said.

**Refusing an unreadable version.** Rejected above: the failure it prevents is
hypothetical, and the one it causes is real.

## Consequences

Raising the floor is a statement about the fleet, not a performance setting.
The honest answer to "optimise for speed" is that speed comes from using what
each server offers. That happens per connection, whatever the floor is.

Every later use of a newer release reads `Features` off the connection it
holds. Each one gets its own backlog task (`M98.1` onwards), and each must
keep the older path tested.
