# Resolver interfaces

The application owns the plugin boundary. Keep the `pgprox-core` resolver and topology traits and the sidecar protobuf unchanged. Provider adapters translate into the existing authentication types.

The WIT world and native C entry point define three operations. `resolve` consumes the JWT, startup database, startup user and client address and returns the grant. `refresh-topology` consumes the old primary address and returns its shared replacement. `refresh-credential` consumes the verified tenant, database, upstream role and old and replacement addresses and returns the new password for that role. A refreshed backend retains the session's database, role and TLS settings. The password response carries no authorization or expiration metadata.

The [native C header](../../../../bin/pgprox/resolver/pgprox_resolver.h) uses fixed-width status and operation codes with host-owned input and output buffers. Requests and responses use UTF-8 JSON. The [WIT interface](../../../../bin/pgprox/resolver/wit/resolver.wit) defines component records and results. The host validates replies before changing routing or pool state. Neither adapter logs module-supplied error text.

`pgprox_core::ids::PoolKey::with_binding(self, binding: u64) -> Self` adds a host-issued binding to a credential pool under the original server cap. The existing constructors use binding zero. `PgConnector::learn_binding(&self, backend: &Backend, binding: u64) -> PoolKey` installs the credentials under the same identity. Sidecar pools use their existing keys.
