# 0037. Local resolver plugins share a grant contract

Status: accepted

## Context

The sidecar is a useful deployment boundary. Operators also need to load a resolver into the proxy from an artifact they build and deploy. Native plugins require calling a foreign function and loading a shared object whose initializers can execute on load.

## Decision

Keep the sidecar as the default. Use a versioned WASI 0.2 component interface and a versioned C ABI for local plugins. A topology response identifies the shared replacement primary. Credential refresh is scoped to the authorized tenant, database and role. The replacement credential cannot extend authorization or change the upstream role.

Extend ADR 0026 with a capability exception for the native loader in `bin/pgprox/src/resolver/native.rs`. The loader documents each unsafe operation. A real Linux shared-library fixture exercises the platform calls. The existing benchmark requirement still applies to performance exceptions. The protected crates and unsafe hygiene rules are unchanged. Pure Rust boundary logic remains eligible for Miri.

## Consequences

Operators must match a native artifact to the pgprox runtime platform and trust it with the proxy's process privileges. A blocked native call may outlive the request deadline. WASI components get configurable inputs and network interfaces. Both formats share login and failover validation while the sidecar protocol stays compatible.

## Alternatives rejected

A second helper process would contain native crashes and let pgprox terminate blocked callbacks. In-process loading avoids a supervised process and its IPC contract. A single replacement Backend shared by all grants would keep topology simple but would incorrectly share credentials across tenants.
