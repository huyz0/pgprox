//! Local resolver adapters and the conversion into pgprox's authorization types.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use pgprox_core::auth::{AuthError, Backend, ClaimSet, Grant, PoolHints, PoolMode, TlsMode};
use pgprox_core::config::Config;
use pgprox_core::error::AuthRejection;
use pgprox_core::ids::{PoolKey, ServerId, TenantId};
use pgprox_core::secret::SecretString;
use pgprox_core::shadow::OfferSource;

mod http;
mod wasm;

#[cfg(target_os = "linux")]
mod native;

mod abi {
    wasmtime::component::bindgen!({
        path: "resolver/wit",
        world: "resolver",
        exports: { default: async },
        additional_derives: [serde::Serialize, serde::Deserialize],
    });
}

use abi::exports::pgprox::resolver::provider::{
    AuthGrant, AuthRequest, CredentialRequest, Endpoint, Failure,
};
use abi::{Resolver, ResolverIndices};

mod shadow_abi {
    wasmtime::component::bindgen!({
        path: "resolver/wit",
        world: "shadow-resolver",
        exports: { default: async },
    });
}

mod placement_abi {
    wasmtime::component::bindgen!({
        path: "resolver/wit",
        world: "placement-resolver",
        exports: { default: async },
        additional_derives: [serde::Serialize, serde::Deserialize],
    });
}

use placement_abi::exports::pgprox::resolver::placement_provider::{
    Placement, ReplicaSource as PlacementSource,
};

/// Applies a resolver's placement to the grant it resolved: the replica
/// source and each server's zone. The same for a WASM resolver's extension,
/// a native resolver's `placement` field and, in `pgprox-auth`, the gRPC
/// sidecar's fields. ADR 0043.
fn apply_placement(grant: &mut Grant, placement: Placement) {
    grant.replica_source = match placement.replica_source {
        PlacementSource::Unspecified => pgprox_core::auth::ReplicaSource::Unspecified,
        PlacementSource::Explicit => pgprox_core::auth::ReplicaSource::Explicit,
        PlacementSource::Discover => pgprox_core::auth::ReplicaSource::Discover,
    };
    grant.primary.zone = zone(placement.primary_zone);
    for (replica, named) in grant.replicas.iter_mut().zip(placement.replica_zones) {
        replica.zone = zone(named);
    }
}

/// A zone as a resolver named it: empty or unprintable is unknown.
fn zone(named: Option<String>) -> Option<Arc<str>> {
    named
        .filter(|zone| !zone.is_empty() && !zone.chars().any(char::is_control))
        .map(Arc::from)
}

#[cfg(target_os = "linux")]
#[derive(serde::Deserialize)]
struct NativeGrant {
    #[serde(flatten)]
    grant: AuthGrant,
    shadow: Option<NativeOffer>,
    /// The placement extension, as JSON: `replica_source` (`Unspecified`,
    /// `Explicit` or `Discover`), `primary_zone`, `replica_zones`. ADR 0043.
    placement: Option<Placement>,
}

#[cfg(target_os = "linux")]
#[derive(serde::Deserialize)]
struct NativeOffer {
    destination: Option<abi::exports::pgprox::resolver::provider::Backend>,
    transaction_sampling: bool,
}

fn shadow_offer(
    backend: Option<abi::exports::pgprox::resolver::provider::Backend>,
    transaction_sampling: bool,
) -> pgprox_core::shadow::Offer {
    let sampling = if transaction_sampling {
        pgprox_core::shadow::Sampling::Transaction
    } else {
        pgprox_core::shadow::Sampling::Session
    };
    pgprox_core::shadow::Offer {
        backend: backend.and_then(|backend| backend.try_into().ok()),
        sampling,
    }
}

const DEADLINE: Duration = Duration::from_secs(5);
const CONCURRENCY: usize = 32;

/// WASI capabilities explicitly made available to the resolver.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WasiAccess {
    /// Outbound HTTP(S).
    pub http: bool,
    /// Outbound TCP, UDP, and name lookup.
    pub sockets: bool,
    /// Host directories, available read-only at the same path in the guest.
    pub directories: Vec<PathBuf>,
    /// Names of host variables copied to the guest.
    pub environment: Vec<String>,
}

/// The local artifact selected at startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Module {
    /// A WASI 0.2 component from a local path.
    Wasm(PathBuf),
    /// A trusted native shared object from a local path.
    Native(PathBuf),
}

#[derive(Debug)]
enum Provider {
    Wasm(wasm::Wasm),
    #[cfg(target_os = "linux")]
    Native(native::Native),
}

#[derive(Debug)]
pub(crate) struct LocalResolver {
    provider: Provider,
    shadow_policy: OnceLock<tokio::sync::watch::Receiver<Arc<Config>>>,
}

struct AuthInput(AuthRequest);

impl Drop for AuthInput {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0.token);
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Scope {
    tenant: TenantId,
    database: Arc<str>,
    role: Arc<str>,
    primary: ServerId,
    plaintext: bool,
}

impl From<&Grant> for Scope {
    fn from(grant: &Grant) -> Self {
        Self {
            tenant: grant.tenant.clone(),
            database: Arc::clone(&grant.primary.database),
            role: Arc::clone(&grant.primary.user),
            primary: grant.primary.server.clone(),
            plaintext: grant.primary.tls == TlsMode::Disabled,
        }
    }
}

type BindingCell = Arc<tokio::sync::OnceCell<(Backend, u64)>>;

#[derive(Default)]
struct TopologyGates(Mutex<HashMap<ServerId, Arc<tokio::sync::Mutex<()>>>>);

impl TopologyGates {
    fn get(&self, server: &ServerId) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(server.clone())
                .or_default(),
        )
    }
}

pub(crate) struct Refresh {
    pub(crate) resolver: Arc<LocalResolver>,
    topology: TopologyGates,
    credentials: Mutex<HashMap<Scope, (u64, BindingCell)>>,
    retired: Mutex<HashSet<PoolKey>>,
    next_binding: AtomicU64,
}

impl Refresh {
    pub(crate) fn new(resolver: Arc<LocalResolver>) -> Self {
        Self {
            resolver,
            topology: TopologyGates::default(),
            credentials: Mutex::new(HashMap::new()),
            retired: Mutex::new(HashSet::new()),
            next_binding: AtomicU64::new(1),
        }
    }

    pub(crate) async fn lock_topology(
        &self,
        server: &ServerId,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        self.topology.get(server).lock_owned().await
    }

    /// Renew only the credential that was refused. Concurrent failures on it
    /// must not invalidate the replacement another session already installed.
    pub(crate) fn reject_binding(&self, grant: &Grant, epoch: u64, binding: u64) {
        let mut cache = self
            .credentials
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((version, cell)) = cache.get_mut(&Scope::from(grant))
            && *version == epoch
            && cell.get().is_some_and(|(_, held)| *held == binding)
        {
            self.retire(cell);
            *cell = Arc::default();
        }
    }

    fn retire(&self, cell: &BindingCell) {
        if let Some((backend, binding)) = cell.get() {
            self.retired
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(backend.pool_key().with_binding(*binding));
        }
    }

    pub(crate) fn forget_drained_bindings(
        &self,
        pool: &crate::wiring::NodePool,
        connector: &crate::wiring::NodeConnector,
    ) {
        self.retired
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|key| {
                if pool.contains_pool(key) {
                    true
                } else {
                    connector.forget_binding(key);
                    false
                }
            });
    }

    pub(crate) async fn backend(
        &self,
        grant: &Grant,
        target: &ServerId,
        epoch: u64,
    ) -> Result<(Backend, u64), AuthError> {
        let scope = Scope::from(grant);
        let cell = {
            let mut cache = self
                .credentials
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let (version, cell) = cache
                .entry(scope)
                .or_insert_with(|| (epoch, Arc::default()));
            if *version > epoch {
                return Err(unavailable(
                    "resolver topology changed while refreshing credentials",
                ));
            }
            if *version < epoch {
                self.retire(cell);
                *version = epoch;
                *cell = Arc::default();
            }
            Arc::clone(cell)
        };
        cell.get_or_try_init(|| async {
            let password = self
                .resolver
                .refresh_credential(grant, &grant.primary.server, target)
                .await?;
            let backend = Backend {
                zone: None,
                server: target.clone(),
                database: Arc::clone(&grant.primary.database),
                user: Arc::clone(&grant.primary.user),
                tls: grant.primary.tls,
                password,
            };
            Ok((backend, self.next_binding.fetch_add(1, Ordering::Relaxed)))
        })
        .await
        .cloned()
    }
}

impl LocalResolver {
    pub(crate) fn set_shadow_policy(&self, config: tokio::sync::watch::Receiver<Arc<Config>>) {
        let _ = self.shadow_policy.set(config);
    }

    fn shadow_enabled(&self, tenant: &TenantId, request: &AuthRequest) -> bool {
        self.shadow_policy.get().is_some_and(|config| {
            config
                .borrow()
                .shadow
                .tenants
                .get(tenant.as_str())
                .is_some_and(|rule| {
                    rule.percent != 0
                        && rule
                            .database
                            .as_ref()
                            .is_none_or(|db| db == &request.startup_database)
                        && rule
                            .role
                            .as_ref()
                            .is_none_or(|role| role == &request.startup_user)
                })
        })
    }

    pub(crate) async fn load(module: &Module, access: &WasiAccess) -> Result<Self, &'static str> {
        match module {
            Module::Wasm(path) => Ok(Self {
                provider: Provider::Wasm(wasm::Wasm::load(path, access).await?),
                shadow_policy: OnceLock::new(),
            }),
            #[cfg(target_os = "linux")]
            Module::Native(path) => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || native::Native::load(&path))
                    .await
                    .map_err(|_| "could not prepare native resolver")?
                    .map(|provider| Self {
                        provider: Provider::Native(provider),
                        shadow_policy: OnceLock::new(),
                    })
            }
            #[cfg(not(target_os = "linux"))]
            Module::Native(_) => Err("native resolver libraries require Linux"),
        }
    }

    pub(crate) async fn replacement(&self, previous: &ServerId) -> Result<ServerId, AuthError> {
        let previous = Endpoint::from(previous);
        let reply = match &self.provider {
            Provider::Wasm(provider) => provider.topology(previous).await?,
            #[cfg(target_os = "linux")]
            Provider::Native(provider) => provider.call(native::TOPOLOGY, &previous).await?,
        };
        reply.try_into()
    }

    pub(crate) async fn refresh_credential(
        &self,
        grant: &Grant,
        previous: &ServerId,
        current: &ServerId,
    ) -> Result<SecretString, AuthError> {
        let request = CredentialRequest {
            tenant: grant.tenant.as_str().into(),
            database: grant.primary.database.to_string(),
            user: grant.primary.user.to_string(),
            old_primary: previous.into(),
            new_primary: current.into(),
        };
        let password: String = match &self.provider {
            Provider::Wasm(provider) => provider.credential(request).await?,
            #[cfg(target_os = "linux")]
            Provider::Native(provider) => provider.call(native::CREDENTIAL, &request).await?,
        };
        Ok(SecretString::new(password))
    }
}

#[async_trait::async_trait]
impl pgprox_core::auth::CredentialResolver for LocalResolver {
    async fn resolve(&self, request: pgprox_core::auth::AuthRequest) -> Result<Grant, AuthError> {
        let request = AuthInput(AuthRequest {
            token: request.token.expose().into(),
            startup_database: request.startup_database,
            startup_user: request.startup_user,
            client_address: request.client_addr.to_string(),
        });
        match &self.provider {
            Provider::Wasm(provider) => {
                let (live, placement, guest) = provider.resolve(&request.0).await?;
                let mut grant: Grant = live.try_into()?;
                if let Some(placement) = placement {
                    apply_placement(&mut grant, placement);
                }
                if self.shadow_enabled(&grant.tenant, &request.0) {
                    grant.shadow = provider.start_shadow(request, guest).map(Box::new);
                }
                Ok(grant)
            }
            #[cfg(target_os = "linux")]
            Provider::Native(provider) => {
                let response: NativeGrant = provider.call(native::RESOLVE, &request.0).await?;
                let mut grant: Grant = response.grant.try_into()?;
                if let Some(placement) = response.placement {
                    apply_placement(&mut grant, placement);
                }
                grant.shadow = response.shadow.map(|offer| {
                    Box::new(OfferSource::Offered(shadow_offer(
                        offer.destination,
                        offer.transaction_sampling,
                    )))
                });
                Ok(grant)
            }
        }
    }
}

impl From<&ServerId> for Endpoint {
    fn from(server: &ServerId) -> Self {
        Self {
            host: server.host().into(),
            port: server.port(),
        }
    }
}

impl TryFrom<Endpoint> for ServerId {
    type Error = AuthError;

    fn try_from(value: Endpoint) -> Result<Self, Self::Error> {
        if value.port == 0 || value.host.is_empty() || value.host.chars().any(char::is_control) {
            return Err(malformed("invalid resolver endpoint"));
        }
        Ok(Self::new(value.host, value.port))
    }
}

impl TryFrom<abi::exports::pgprox::resolver::provider::Backend> for Backend {
    type Error = AuthError;

    fn try_from(
        value: abi::exports::pgprox::resolver::provider::Backend,
    ) -> Result<Self, Self::Error> {
        let password = SecretString::new(value.password);
        if value.database.is_empty()
            || value.user.is_empty()
            || value.database.contains('\0')
            || value.user.contains('\0')
        {
            return Err(malformed("invalid resolver database or role"));
        }
        Ok(Self {
            zone: None,
            server: value.address.try_into()?,
            database: Arc::from(value.database),
            user: Arc::from(value.user),
            password,
            tls: if value.plaintext {
                TlsMode::Disabled
            } else {
                TlsMode::Verified
            },
        })
    }
}

impl TryFrom<AuthGrant> for Grant {
    type Error = AuthError;

    fn try_from(value: AuthGrant) -> Result<Self, Self::Error> {
        let primary = value.primary.try_into()?;
        let replicas = value
            .replicas
            .into_iter()
            .map(Backend::try_from)
            .collect::<Result<_, _>>()?;
        if value.tenant.is_empty() || value.tenant.chars().any(char::is_control) {
            return Err(malformed("invalid resolver tenant"));
        }
        Ok(Self {
            replica_source: pgprox_core::auth::ReplicaSource::default(),
            shadow: None,
            tenant: TenantId::new(value.tenant),
            primary,
            replicas,
            ttl: Duration::from_secs(u64::from(value.ttl_seconds)),
            claims: ClaimSet {
                subject: value.subject,
                expires_at: unix_time(value.expires_at_unix)?,
                issued_at: unix_time(value.issued_at_unix)?,
            },
            pool: PoolHints {
                max_upstream: value.max_upstream.filter(|max| *max > 0),
                mode: if value.session_pooling {
                    PoolMode::Session
                } else {
                    PoolMode::Transaction
                },
                statement_timeout: value
                    .statement_timeout_ms
                    .map(|ms| Duration::from_millis(u64::from(ms))),
            },
        })
    }
}

fn unix_time(seconds: Option<u64>) -> Result<Option<SystemTime>, AuthError> {
    seconds
        .map(|seconds| {
            SystemTime::UNIX_EPOCH
                .checked_add(Duration::from_secs(seconds))
                .ok_or_else(|| malformed("resolver claim time is out of range"))
        })
        .transpose()
}

fn failure(failure: Failure) -> AuthError {
    match failure {
        Failure::TokenRejected => AuthError::Refused(AuthRejection::TokenRejected),
        Failure::TokenExpired => AuthError::Refused(AuthRejection::TokenExpired),
        Failure::NotPermitted => AuthError::Refused(AuthRejection::NotPermitted),
        Failure::Unavailable => unavailable("resolver plugin unavailable"),
    }
}

fn unavailable(reason: &str) -> AuthError {
    AuthError::Unavailable {
        reason: reason.into(),
    }
}

fn malformed(reason: &str) -> AuthError {
    AuthError::Malformed {
        reason: reason.into(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{ServerId, TopologyGates};

    fn grant(replicas: usize) -> super::Grant {
        let backend = |host: &str| super::abi::exports::pgprox::resolver::provider::Backend {
            address: super::Endpoint {
                host: host.into(),
                port: 5432,
            },
            database: "db".into(),
            user: "role".into(),
            password: "pw".into(),
            plaintext: false,
        };
        super::AuthGrant {
            tenant: "t".into(),
            primary: backend("p"),
            replicas: (0..replicas).map(|i| backend(&format!("r{i}"))).collect(),
            ttl_seconds: 60,
            subject: None,
            expires_at_unix: None,
            issued_at_unix: None,
            max_upstream: None,
            session_pooling: false,
            statement_timeout_ms: None,
        }
        .try_into()
        .unwrap()
    }

    #[test]
    fn a_placement_sets_the_source_and_zones_by_position() {
        use pgprox_core::auth::ReplicaSource;
        let mut grant = grant(3);
        assert_eq!(grant.replica_source, ReplicaSource::Unspecified);
        super::apply_placement(
            &mut grant,
            super::Placement {
                replica_source: super::PlacementSource::Explicit,
                primary_zone: Some("az-c".into()),
                replica_zones: vec![Some("az-a".into()), Some(String::new())],
            },
        );
        assert_eq!(grant.replica_source, ReplicaSource::Explicit);
        assert_eq!(grant.primary.zone.as_deref(), Some("az-c"));
        assert_eq!(grant.replicas[0].zone.as_deref(), Some("az-a"));
        // Empty is unknown, and a short list leaves the rest unknown.
        assert_eq!(grant.replicas[1].zone, None);
        assert_eq!(grant.replicas[2].zone, None);
        for (source, expected) in [
            (super::PlacementSource::Discover, ReplicaSource::Discover),
            (
                super::PlacementSource::Unspecified,
                ReplicaSource::Unspecified,
            ),
        ] {
            super::apply_placement(
                &mut grant,
                super::Placement {
                    replica_source: source,
                    primary_zone: Some("bad\nzone".into()),
                    replica_zones: vec![],
                },
            );
            assert_eq!(grant.replica_source, expected);
            assert_eq!(grant.primary.zone, None, "a control character is unknown");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_native_reply_carries_placement_as_json() {
        let json = r#"{"tenant":"t","primary":{"address":{"host":"p","port":5432},
            "database":"db","user":"role","password":"pw","plaintext":false},
            "replicas":[],"ttl_seconds":60,"subject":null,"expires_at_unix":null,
            "issued_at_unix":null,"max_upstream":null,"session_pooling":false,
            "statement_timeout_ms":null,
            "placement":{"replica_source":"Discover","primary_zone":"az-a","replica_zones":[]}}"#;
        let reply: super::NativeGrant = serde_json::from_str(json).unwrap();
        let mut grant: super::Grant = reply.grant.try_into().unwrap();
        super::apply_placement(&mut grant, reply.placement.unwrap());
        assert_eq!(
            grant.replica_source,
            pgprox_core::auth::ReplicaSource::Discover
        );
        assert_eq!(grant.primary.zone.as_deref(), Some("az-a"));
    }

    #[tokio::test]
    async fn topology_gate_is_per_primary() {
        let gates = TopologyGates::default();
        let a = ServerId::new("db-a", 5432);
        let b = ServerId::new("db-b", 5432);
        let first = gates.get(&a).lock_owned().await;
        assert!(gates.get(&a).try_lock_owned().is_err());
        assert!(gates.get(&b).try_lock_owned().is_ok());
        drop(first);
        assert!(gates.get(&a).try_lock_owned().is_ok());
    }
}
