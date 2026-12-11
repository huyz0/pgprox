# Local resolver plugins

Operators can resolve PostgreSQL connections without deploying a gRPC sidecar. They supply a local WASI 0.2 component or a trusted Linux shared library. The existing sidecar is selected by default.

## Acceptance criteria

- Given a configured plugin, a new authenticated client gets a backend grant without a sidecar process.
- Given two grants on a demoted primary, both use the same replacement primary with their own refreshed credentials and original roles. The original authorization and expiry remain in force.
- Given a WASM plugin, HTTP and sockets can each be enabled independently. The plugin sees only the configured read-only directories and selected environment variables.
- Given an incompatible artifact, pgprox reports a startup error before listening. Startup and runtime errors omit tokens and passwords.
- Given a default deployment, the existing sidecar remains compatible with its published protobuf contract.

Native libraries run inside pgprox with its process permissions. A module is loaded once at startup and replaced by restarting pgprox. Deployment tooling can mount the artifact into the container.
