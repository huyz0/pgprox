---
title: Resolver plugins
description: Load a WASI component or a native shared library to resolve PostgreSQL connections and refresh credentials after failover.
---

pgprox uses the sidecar by default. A local resolver can authenticate clients, return backend grants, and refresh topology and credentials without a sidecar.

## Configure a provider

| Flag | Effect |
| --- | --- |
| `--sidecar /run/pgprox/sidecar.sock` | Use the existing gRPC resolver. This is the default. |
| `--resolver-wasm /plugins/resolver.wasm` | Load a WASI 0.2 component. |
| `--resolver-native /plugins/resolver.so` | Load a trusted Linux shared library into pgprox. |

Select one provider. A module loads at startup. Roll the pgprox pods to change it. Native libraries must match the container architecture and libraries. They have the proxy's process privileges, and faults in native code can stop the proxy. A callback that blocks may continue to occupy its worker after the client times out. The FIPS build uses the sidecar.

The v1 plugin interfaces take a JWT. The sidecar supports tenant logins with `--client-auth password` and `--client-auth scram`.

WASI network access is off by default. Set `--resolver-http` and `--resolver-sockets` independently. HTTPS verifies peers against the pgprox process's system trust store. Repeat `--resolver-dir /absolute/path` for read-only directory access and `--resolver-env NAME` for each variable to pass through. The path has the same name inside the component. Configure network destinations and mount sources in Kubernetes.

The Helm chart exposes the same settings through `resolver.mode`, `resolver.path`, `resolver.volumes`, `resolver.mounts`, `resolver.env`, and `resolver.wasi`. For example, mount a pre-provisioned claim containing the binary and data.

```yaml
resolver:
  mode: wasm
  path: /plugins/resolver.wasm
  volumes:
    - name: resolver
      persistentVolumeClaim:
        claimName: resolver-artifacts
  mounts:
    - name: resolver
      mountPath: /plugins
      readOnly: true
  env:
    - name: PGPROX_EXAMPLE_SNAPSHOT
      value: /plugins/snapshot.json
  wasi:
    directories: [/plugins]
    environment: [PGPROX_EXAMPLE_SNAPSHOT]
```

## Build a resolver

The [WIT interface](../bin/pgprox/resolver/wit/resolver.wit) and the [native C header](../bin/pgprox/resolver/pgprox_resolver.h) define v1. `resolve` validates the client JWT and supplies the grant. `refresh-topology` identifies the one replacement for an old primary. `refresh-credential` supplies a new credential for the authorized tenant, database and PostgreSQL role. pgprox asks for that credential at the next upstream acquire and uses it in a separate pool binding. The client JWT is not needed for failover.

Resolver calls can run concurrently. WASI starts a fresh guest for each live
resolve or refresh request. The optional shadow callback reuses the
authenticated guest and runs after the live grant is available. Persistent
resolver state belongs in a configured data source. Existing transaction-pooled
clients switch at their next upstream acquire. A connection pinned to a failed
upstream follows the existing pgprox failover behavior for pinned sessions.
See [Failover](failover.md).

Build the WASI fixture using Rust's `wasm32-wasip2` target. The [fixture](../bin/pgprox/resolver/example-wasi/src/lib.rs) reads the JSON snapshot named in `PGPROX_EXAMPLE_SNAPSHOT` on each call. It compares a configured synthetic token. Real resolvers must validate token signatures, claims and authorization.

```bash
rustup target add wasm32-wasip2
cargo build --locked --release --target wasm32-wasip2 \
  --manifest-path bin/pgprox/resolver/example-wasi/Cargo.toml
cc -std=c11 -shared -fPIC bin/pgprox/resolver/example.c -o resolver.so
```

Set the example snapshot's `previous` and `primary` to objects with `host` and `port`. Each item in `tenants` has `tenant`, `database`, `role`, `token`, and `password`. To demonstrate failover, replace the snapshot with the new primary address and new passwords while retaining the original roles. Keep the snapshot and credentials private to the deployment. The C fixture uses fixed synthetic values for its loader tests.

The [live fixture](../bin/pgprox/resolver/test_failover.py) accepts paths to the `pgprox` executable and the compiled WASI example. Run it inside an isolated Linux container with PostgreSQL, `cc`, and `python3-psycopg2`. Map `old-db` to `127.0.0.2` and `new-db` to `127.0.0.3` in that container. It checks both resolver modes with two established PostgreSQL sessions.

## Replica placement

A resolver can say where each replica is and whether to trust its list. Both
are optional, and every resolver kind says them the same way:

- WASI components can export `pgprox:resolver/placement-provider@1.0.0`
  (worlds `placement-resolver`, or `resolver-with-placement` with shadow
  offers too). `resolve-placement` runs in the same instance after `resolve`
  and returns the replica source and one zone per replica, in the grant's
  order.
- Native modules can add a `placement` object to the resolve response:
  `{"replica_source": "Discover", "primary_zone": "az-a",
  "replica_zones": ["az-b", null]}`, the source spelled `Unspecified`,
  `Explicit` or `Discover`.
- Sidecars set `replica_source` on `ResolveResponse` and `zone` on each
  `Backend`. [Sidecar protocol](../proto/pgprox/auth/v1/auth.proto)

The source is `Unspecified` (an empty list is left to
[replica discovery](configuration.md#replica-discovery)), `Explicit` (the
list is the answer, even empty) or `Discover` (ignore the list). See ADR 0043.

## Shadow offers

Operator policy controls which tenants and destinations can receive shadow
traffic. An offer can request transaction sampling or session sampling.
A destination is optional when the operator configures the target. Resolver
destination rules require an offer that matches an allowed endpoint, database,
role, and TLS mode. Return a credential dedicated to that shadow target.
[Shadow traffic](configuration.md#shadow-traffic) describes the operator policy.

- WASI components can use the `resolver-with-shadow` world to export the
  existing provider and `pgprox:resolver/shadow-provider@1.0.0`.
  `resolve-shadow` receives the authenticated request fields and returns
  an optional offer. Components exporting the original world remain usable.
- Native modules can add a `shadow` object to the v1 resolve response.
  It contains `transaction_sampling` and an optional `destination` in the
  same form as `primary`. Existing modules can omit the object.
- Sidecars can return the optional `shadow` field on `ResolveResponse`.
  The field also applies to the grant returned for a SCRAM role.
  [Sidecar protocol](../proto/pgprox/auth/v1/auth.proto)
