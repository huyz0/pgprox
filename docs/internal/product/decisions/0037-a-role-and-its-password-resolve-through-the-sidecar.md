# 0037. A role and its password resolve through the sidecar

Status: accepted

## Context

ADR 0002 put a JWT in the password field so that stock drivers can carry it.
Some deployments have no token issuer, or have clients that only know a role
and a password. On this fleet every tenant has its own role, and a role name is
unique across every server, so the role alone says which database a client
means.

Three places could check the password:

1. The sidecar, which already holds each tenant role's password because it
   returns it in every grant.
2. Postgres, by the proxy logging in upstream as that role with the password
   the client sent, before it answers `AuthenticationOk`.
3. A roles file on each proxy node, with no sidecar.

Whatever checks it must answer before `AuthenticationOk`. The proxy sends that
before any upstream connection exists (`plan.md`, connection lifecycle, step
6), so a check that ran at the first query would tell a client with a wrong
password that it had logged in.

## Decision

The sidecar checks it. `--client-auth password` starts a node that expects the
startup role's password in the password field instead of a JWT. The proxy
sends `Resolve` exactly what it sends today: the password field's contents in
`token`, and the startup role in `startup_user`. The sidecar finds the role's
database, compares the password, and answers with a grant or a refusal.

On the proxy, one thing changes: the grant cache no longer refuses a
credential that is not a JWT naming an allowed algorithm. That check reads a
JWT header, and a password has none. Everything else holds as it is:

- The cache key is still `sha256(credential) || database || user`. A wrong
  password never joins the right one's entry, and a refusal is remembered for
  the short negative TTL only.
- A grant lives at most `grant_ttl_cap`. A password has no `exp`, so the
  sidecar should send `expires_at_unix: 0`, and a changed password stops
  admitting the old one within that cap.
- TLS. The password travels in the same field as a token, so the startup rule
  of `M88.7` applies unchanged: `--require-tls`, or `--insecure-plaintext-auth`
  named on purpose.

`pgprox.auth.v1` does not change. Only the comment on `token` now says what it
carries in this mode. A node runs one mode, so a sidecar always knows which
kind of credential it is being asked about.

## Consequences

- Clients connect with a role and a password and no other change. The startup
  database they type is passed to the sidecar for policy, but the role decides.
- The sidecar must compare in constant time, and give the same refusal for an
  unknown role and a wrong password. It also owns rate-limiting guesses: every
  distinct wrong password is a cache miss and reaches it.
- The client side is cleartext inside TLS, not SCRAM. Every driver can do it.
  SCRAM against a tenant role would need the role's SCRAM verifier from the
  sidecar, which is a new field and a contract change. It stays open.
- The client's password and the upstream role's password may be the same
  string or different ones. That is the sidecar's policy, not the proxy's.

## Alternatives rejected

**Postgres checks it, through a login before `AuthenticationOk`.** The sidecar
would not need client passwords, only a role-to-server map. Rejected because
every uncached login costs an upstream connection, which is the resource this
proxy exists to save, and a login storm would land on Postgres. The sidecar
already holds the password, so this protects nothing that is not held anyway.

**A roles file on each node.** No sidecar at all. Rejected because it makes a
second credential store that every node must keep in step with the database,
and it duplicates the resolution path ADR 0003 gave to the sidecar.

**Accept a password and a JWT on the same node, telling them apart by shape.**
Rejected because then a string with three dots is a JWT and everything else is
a password, and the allowlist check could be skipped by any client that sends
something not shaped like a JWT.
