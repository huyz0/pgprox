# 0038. A tenant role proves its password with SCRAM

Status: accepted

## Context

ADR 0037 lets a client log in with a role and its password, and the sidecar
checks the password. The password travels in the clear inside TLS. Clients
and auditors that expect Postgres's own behaviour want SCRAM-SHA-256: the
password never leaves the client, and the server proves it knew the verifier
too.

ADR 0014 built SCRAM for the static admin user and rejected passing SCRAM
through to Postgres. A pooled upstream connection was authenticated earlier,
by someone else. That still holds. If tenants get SCRAM, the proxy has to run
the exchange itself, and to do that it needs the role's verifier before the
client has proved anything.

## Decision

`--client-auth scram` asks every non-admin user for SCRAM-SHA-256. The proxy
runs the server side of the exchange against a verifier the sidecar returns.

- **A new RPC, `ResolveRole`.** It takes a role, the startup database and the
  client address, and no credential, because SCRAM sends none. It answers with
  the role's verifier in Postgres's own `SCRAM-SHA-256$<i>:<salt>$<StoredKey>:<ServerKey>`
  format, which a sidecar can copy straight from `pg_authid.rolpassword`, and
  the same grant `Resolve` would give. It is added to the frozen
  `pgprox.auth.v1`. ADR 0017's rules allow that, because nothing existing
  changes. A sidecar without it answers `UNIMPLEMENTED`, which the proxy
  reports as the sidecar being unavailable.
- **The contract.** `CredentialResolver` gains `resolve_role` and
  `role_proof_failed`, both with defaults. The default `resolve_role` answers
  unavailable rather than admitting anyone. The SCRAM arithmetic stays in
  `pgprox-auth`, and the message sequence stays in `pgprox-session`, through
  the same `StaticCredentials` seam the admin path uses.
- **Order.** The proxy asks the sidecar while the client composes its first
  SASL message. It uses the grant only once the proof has passed.
- **An unknown role looks like a wrong password.** The exchange still runs, against a
  salt that is an HMAC of the role name. The salt is stable for a name, so it
  does not change between attempts, and it is unpredictable without the key,
  so nobody can compute it to compare. The key is `PGPROX_SCRAM_MOCK_KEY`, so
  every node in a fleet gives the same answer, or a random one for the process.
- **Caching.** The cache keeps role lookups under their own key kind, keyed by
  role and database, with the same singleflight, capacity, TTL cap and
  invalidation on demotion as tokens. There is no credential in the key, and
  there does not need to be: every client still has to pass the proof against
  what is cached. A failed proof drops that role's entry, so a changed password
  works on the next attempt rather than after the TTL.
- **TLS.** No credential crosses the wire, so a SCRAM node may start without
  `--require-tls`, as Postgres may. Encryption of the session's data is still
  the operator's call.

## Consequences

- Clients use SCRAM, as they would against Postgres. Every current driver
  supports it, and libpq has since version 10.
- The sidecar holds verifiers, not necessarily passwords, for this mode. It
  still holds the upstream password the grant carries, as before.
- A verifier is password-equivalent for this proxy: anyone holding StoredKey
  and ServerKey can impersonate the server to a client. The proxy holds the
  verifier as a secret, redacted and zeroed on drop, and caches it no longer
  than a grant.
- `SCRAM-SHA-256-PLUS` is still not offered, for ADR 0014's reason.
- Without `PGPROX_SCRAM_MOCK_KEY`, two nodes, or one node across a restart,
  give an unknown role different salts while a real role's salt stays put. A
  caller who compares can tell the two apart. Setting the key closes that.
- Each failed proof against a known role costs a sidecar call next time, which
  is what a wrong password costs in ADR 0037's mode. The sidecar's rate limit
  is still the defence against guessing.

## Alternatives rejected

**Pass SCRAM through to Postgres.** Rejected for ADR 0014's reason: it cannot
pool.

**Have the sidecar run the exchange, one RPC per SCRAM message.** It keeps the
verifier out of the proxy. Rejected because it doubles the sidecar round trips
on every login, and it puts session state in the sidecar, which is otherwise
stateless.

**A fixed mock salt, as the admin path uses.** Rejected for tenants, because
two unknown names would show the same salt while real roles each have their
own. The admin path has one name to protect, so a fixed salt is enough there.

**A new trait instead of methods on `CredentialResolver`.** That would be
cleaner to read. Rejected because every node already holds one resolver,
cached and wired to invalidation. A second one would duplicate that wiring
for the same sidecar.
