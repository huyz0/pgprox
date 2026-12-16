use std::path::Path;
use std::sync::Arc;

use pgprox_core::auth::AuthError;
use pgprox_core::shadow::OfferSource;
use tokio::sync::{Semaphore, watch};
use wasmtime::component::{Component, Instance, InstancePre, Linker, ResourceTable};
use wasmtime::{Engine, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::{DirPerms, FilePerms, SocketAddrUse, WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::bindings::http::types::ErrorCode;
use wasmtime_wasi_http::body::HyperOutgoingBody;
use wasmtime_wasi_http::types::{HostFutureIncomingResponse, OutgoingRequestConfig};
use wasmtime_wasi_http::{HttpResult, WasiHttpCtx, WasiHttpView};

use super::{
    AuthGrant, AuthInput, AuthRequest, CONCURRENCY, CredentialRequest, DEADLINE, Endpoint,
    Resolver, ResolverIndices, WasiAccess,
};
use super::{failure, shadow_offer, unavailable};

use super::Placement;
use super::placement_abi::PlacementResolverIndices;
use super::shadow_abi::ShadowResolverIndices;

const FUEL: u64 = 50_000_000;
const MEMORY_BYTES: usize = 32 * 1024 * 1024;

pub(super) struct Wasm {
    pre: InstancePre<State>,
    live: ResolverIndices,
    shadow: Option<ShadowResolverIndices>,
    placement: Option<PlacementResolverIndices>,
    shadow_calls: Arc<Semaphore>,
    engine: Engine,
    access: Arc<WasiAccess>,
    calls: Semaphore,
    transport: Option<super::http::Transport>,
}

pub(super) struct Guest {
    store: Store<State>,
    instance: Instance,
}

impl std::fmt::Debug for Wasm {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WasmResolver")
            .finish_non_exhaustive()
    }
}

impl Wasm {
    pub(super) async fn load(path: &Path, access: &WasiAccess) -> Result<Self, &'static str> {
        let path = path.to_owned();
        let access = Arc::new(access.clone());
        let http = access.http;
        let (component, engine, transport) = tokio::task::spawn_blocking(move || {
            let mut config = wasmtime::Config::new();
            config.async_support(true).consume_fuel(true);
            let engine = Engine::new(&config).map_err(|_| "could not initialize WASM engine")?;
            let component = Component::from_file(&engine, path)
                .map_err(|_| "WASM resolver file is unreadable or is not a supported component")?;
            let transport = http.then(super::http::Transport::new).transpose()?;
            Ok::<_, &'static str>((component, engine, transport))
        })
        .await
        .map_err(|_| "could not prepare WASM resolver")??;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker)
            .map_err(|_| "could not link WASI interfaces")?;
        wasmtime_wasi_http::add_only_http_to_linker_async(&mut linker)
            .map_err(|_| "could not link WASI interfaces")?;
        let component = linker
            .instantiate_pre(&component)
            .map_err(|_| "WASM resolver requires unsupported imports")?;
        let shadow = ShadowResolverIndices::new(&component).ok();
        let placement = PlacementResolverIndices::new(&component).ok();
        let live = ResolverIndices::new(&component)
            .map_err(|_| "WASM resolver must export pgprox:resolver/provider@1.0.0")?;
        let wasm = Self {
            pre: component,
            live,
            shadow,
            placement,
            shadow_calls: Arc::new(Semaphore::new(8)),
            engine,
            access,
            calls: Semaphore::new(CONCURRENCY),
            transport,
        };
        tokio::time::timeout(DEADLINE, wasm.instance())
            .await
            .map_err(|_| "WASM resolver initialization timed out")?
            .map_err(|_| "WASM resolver could not initialize with its configured access")?;
        Ok(wasm)
    }

    async fn store(&self) -> Result<Store<State>, AuthError> {
        let access = Arc::clone(&self.access);
        let transport = self.transport.clone();
        let state = tokio::task::spawn_blocking(move || State::new(&access, transport))
            .await
            .map_err(|_| unavailable("could not prepare WASI capabilities"))??;
        let mut store = Store::new(&self.engine, state);
        store.limiter(|state| &mut state.limits);
        store
            .set_fuel(FUEL)
            .map_err(|_| unavailable("could not set WASM execution limit"))?;
        store
            .fuel_async_yield_interval(Some(100_000))
            .map_err(|_| unavailable("could not set WASM yield interval"))?;
        Ok(store)
    }

    async fn instance(&self) -> Result<(Guest, Resolver), AuthError> {
        let mut store = self.store().await?;
        let instance = self
            .pre
            .instantiate_async(&mut store)
            .await
            .map_err(|_| unavailable("could not instantiate WASM resolver"))?;
        let resolver = self
            .live
            .load(&mut store, &instance)
            .map_err(|_| unavailable("could not bind WASM resolver exports"))?;
        Ok((Guest { store, instance }, resolver))
    }

    async fn invoke<T>(
        &self,
        callback: impl AsyncFnOnce(Guest, Resolver) -> Result<T, AuthError>,
    ) -> Result<T, AuthError> {
        let _permit = self
            .calls
            .try_acquire()
            .map_err(|_| unavailable("WASM resolver is busy"))?;
        tokio::time::timeout(DEADLINE, async {
            let (store, resolver) = self.instance().await?;
            callback(store, resolver).await
        })
        .await
        .map_err(|_| unavailable("WASM resolver timed out"))?
    }

    pub(super) fn start_shadow(&self, request: AuthInput, mut guest: Guest) -> Option<OfferSource> {
        let indices = self.shadow.clone()?;
        let permit = Arc::clone(&self.shadow_calls).try_acquire_owned().ok()?;
        let (sender, receiver) = watch::channel(None);
        tokio::spawn(async move {
            let _permit = permit;
            let proposal = tokio::time::timeout(DEADLINE, async {
                guest.store.set_fuel(FUEL).ok()?;
                let shadow = indices.load(&mut guest.store, &guest.instance).ok()?;
                let request = &request.0;
                let offer = shadow
                    .pgprox_resolver_shadow_provider()
                    .call_resolve_shadow(
                        &mut guest.store,
                        &request.token,
                        &request.startup_database,
                        &request.startup_user,
                        &request.client_address,
                    )
                    .await
                    .ok()??;
                let backend = offer.destination.map(|destination| {
                    super::abi::exports::pgprox::resolver::provider::Backend {
                        address: Endpoint {
                            host: destination.host,
                            port: destination.port,
                        },
                        database: destination.database,
                        user: destination.role,
                        password: destination.password,
                        plaintext: destination.plaintext,
                    }
                });
                Some(shadow_offer(backend, offer.transaction_sampling))
            })
            .await
            .ok()
            .flatten();
            sender.send_replace(proposal);
        });
        Some(OfferSource::Pending(receiver))
    }

    pub(super) async fn resolve(
        &self,
        request: &AuthRequest,
    ) -> Result<(AuthGrant, Option<Placement>, Guest), AuthError> {
        self.invoke(async |mut guest, resolver| {
            let grant = resolver
                .pgprox_resolver_provider()
                .call_resolve(&mut guest.store, request)
                .await
                .map_err(|_| unavailable("WASM resolver trapped"))?
                .map_err(failure)?;
            let placement = match &self.placement {
                // A component that exports the extension and then traps in it
                // fails the resolve: a grant whose replica source the resolver
                // meant to say and could not is not one to guess at.
                Some(indices) => indices
                    .load(&mut guest.store, &guest.instance)
                    .map_err(|_| unavailable("could not bind WASM placement export"))?
                    .pgprox_resolver_placement_provider()
                    .call_resolve_placement(
                        &mut guest.store,
                        &request.token,
                        &request.startup_database,
                        &request.startup_user,
                        &request.client_address,
                    )
                    .await
                    .map_err(|_| unavailable("WASM resolver trapped in placement"))?,
                None => None,
            };
            Ok((grant, placement, guest))
        })
        .await
    }

    pub(super) async fn topology(&self, endpoint: Endpoint) -> Result<Endpoint, AuthError> {
        self.invoke(async |mut guest, resolver| {
            resolver
                .pgprox_resolver_provider()
                .call_refresh_topology(&mut guest.store, &endpoint)
                .await
                .map_err(|_| unavailable("WASM resolver trapped"))?
                .map_err(failure)
        })
        .await
    }

    pub(super) async fn credential(&self, request: CredentialRequest) -> Result<String, AuthError> {
        self.invoke(async |mut guest, resolver| {
            resolver
                .pgprox_resolver_provider()
                .call_refresh_credential(&mut guest.store, &request)
                .await
                .map_err(|_| unavailable("WASM resolver trapped"))?
                .map_err(failure)
        })
        .await
    }
}

struct State {
    wasi: WasiCtx,
    http: WasiHttpCtx,
    table: ResourceTable,
    limits: StoreLimits,
    transport: Option<super::http::Transport>,
}

impl State {
    fn new(
        access: &WasiAccess,
        transport: Option<super::http::Transport>,
    ) -> Result<Self, AuthError> {
        let mut wasi = WasiCtx::builder();
        for name in &access.environment {
            let value = std::env::var(name).map_err(|_| {
                unavailable("a requested WASI environment variable is missing or invalid")
            })?;
            wasi.env(name, value);
        }
        for path in &access.directories {
            let guest_path = path
                .to_str()
                .filter(|_| path.is_absolute())
                .ok_or_else(|| unavailable("WASI directory must be an absolute UTF-8 path"))?;
            wasi.preopened_dir(path, guest_path, DirPerms::READ, FilePerms::READ)
                .map_err(|_| unavailable("a requested WASI directory could not be opened"))?;
        }
        let sockets = access.sockets;
        wasi.allow_tcp(sockets)
            .allow_udp(sockets)
            .allow_ip_name_lookup(sockets)
            .socket_addr_check(move |address, usage| {
                Box::pin(async move { sockets && outbound_socket(address, usage) })
            });
        Ok(Self {
            wasi: wasi.build(),
            http: WasiHttpCtx::new(),
            table: ResourceTable::new(),
            limits: StoreLimitsBuilder::new()
                .memory_size(MEMORY_BYTES)
                .instances(64)
                .build(),
            transport,
        })
    }
}

fn outbound_socket(address: std::net::SocketAddr, usage: SocketAddrUse) -> bool {
    match usage {
        SocketAddrUse::TcpConnect
        | SocketAddrUse::UdpConnect
        | SocketAddrUse::UdpOutgoingDatagram => true,
        SocketAddrUse::UdpBind => address.port() == 0 && address.ip().is_unspecified(),
        SocketAddrUse::TcpBind => false,
    }
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for State {
    fn ctx(&mut self) -> &mut WasiHttpCtx {
        &mut self.http
    }

    fn table(&mut self) -> &mut ResourceTable {
        &mut self.table
    }

    fn send_request(
        &mut self,
        request: hyper::Request<HyperOutgoingBody>,
        config: OutgoingRequestConfig,
    ) -> HttpResult<HostFutureIncomingResponse> {
        let transport = self
            .transport
            .as_ref()
            .ok_or(ErrorCode::HttpRequestDenied)?;
        Ok(transport.send(request, config))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn http_permission_is_independent_of_socket_permission() {
        for http in [false, true] {
            for sockets in [false, true] {
                let mut state = State::new(
                    &WasiAccess {
                        http,
                        sockets,
                        ..WasiAccess::default()
                    },
                    http.then(crate::resolver::http::Transport::new)
                        .transpose()
                        .unwrap(),
                )
                .unwrap();
                let request = hyper::Request::builder()
                    .uri("http://127.0.0.1:1/")
                    .body(HyperOutgoingBody::default())
                    .unwrap();
                let result = state.send_request(
                    request,
                    OutgoingRequestConfig {
                        use_tls: false,
                        connect_timeout: DEADLINE,
                        first_byte_timeout: DEADLINE,
                        between_bytes_timeout: DEADLINE,
                    },
                );
                assert_eq!(result.is_ok(), http);
            }
        }
    }

    #[test]
    fn socket_permissions_allow_egress_and_ephemeral_udp() {
        use std::net::{Ipv4Addr, SocketAddr};
        let named = SocketAddr::from((Ipv4Addr::LOCALHOST, 5432));
        let ephemeral = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0));
        assert!(outbound_socket(named, SocketAddrUse::TcpConnect));
        assert!(outbound_socket(named, SocketAddrUse::UdpConnect));
        assert!(outbound_socket(named, SocketAddrUse::UdpOutgoingDatagram));
        assert!(!outbound_socket(named, SocketAddrUse::TcpBind));
        assert!(!outbound_socket(named, SocketAddrUse::UdpBind));
        assert!(outbound_socket(ephemeral, SocketAddrUse::UdpBind));
    }

    #[tokio::test]
    async fn a_non_resolver_component_fails_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.wasm");
        assert!(Wasm::load(&path, &WasiAccess::default()).await.is_err());
        std::fs::write(&path, b"\0asm\x0d\0\x01\0").unwrap();
        let error = Wasm::load(&path, &WasiAccess::default()).await.unwrap_err();
        assert!(error.contains("pgprox:resolver/provider@1.0.0"), "{error}");
    }
}
