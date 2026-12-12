//! A local resolver fixture that reads a fresh operator-provided snapshot.

use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};

wit_bindgen::generate!({ path: "../wit", world: "resolver-with-shadow" });

use exports::pgprox::resolver::provider::{
    AuthGrant, AuthRequest, Backend, CredentialRequest, Endpoint, Failure, Guest,
};
use exports::pgprox::resolver::shadow_provider::{self, Destination, ShadowOffer};

struct Example;
static AUTHENTICATED: AtomicBool = AtomicBool::new(false);

#[derive(Deserialize)]
struct Snapshot {
    primary: Address,
    previous: Address,
    tenants: Vec<Tenant>,
}

#[derive(Deserialize)]
struct Address {
    host: String,
    port: u16,
}

#[derive(Deserialize)]
struct Tenant {
    tenant: String,
    database: String,
    role: String,
    token: String,
    password: String,
    #[serde(default)]
    physical_replication: bool,
    shadow: Option<Shadow>,
}

#[derive(Deserialize)]
struct Shadow {
    server: Address,
    password: String,
    transaction_sampling: bool,
    ready_file: Option<String>,
}

fn snapshot() -> Result<Snapshot, Failure> {
    let path = std::env::var("PGPROX_EXAMPLE_SNAPSHOT").map_err(|_| Failure::Unavailable)?;
    let snapshot = std::fs::read(path).map_err(|_| Failure::Unavailable)?;
    serde_json::from_slice(&snapshot).map_err(|_| Failure::Unavailable)
}

impl Address {
    fn matches(&self, endpoint: &Endpoint) -> bool {
        self.host == endpoint.host && self.port == endpoint.port
    }
}

impl From<Address> for Endpoint {
    fn from(address: Address) -> Self {
        Self {
            host: address.host,
            port: address.port,
        }
    }
}

impl Guest for Example {
    fn resolve(request: AuthRequest) -> Result<AuthGrant, Failure> {
        let snapshot = snapshot()?;
        let tenant = snapshot
            .tenants
            .into_iter()
            .find(|tenant| {
                tenant.role == request.startup_user
                    && (tenant.database == request.startup_database
                        || (tenant.physical_replication
                            && request.startup_database == "replication"))
            })
            .ok_or(Failure::NotPermitted)?;
        // This fixture compares an operator-provided token. A production
        // plugin validates the token's signature, claims, and authorization.
        if tenant.token != request.token {
            return Err(Failure::TokenRejected);
        }
        AUTHENTICATED.store(true, Ordering::Relaxed);
        Ok(AuthGrant {
            tenant: tenant.tenant,
            primary: Backend {
                address: snapshot.primary.into(),
                database: tenant.database,
                user: tenant.role,
                password: tenant.password,
                plaintext: true,
            },
            replicas: Vec::new(),
            ttl_seconds: 0,
            subject: None,
            expires_at_unix: None,
            issued_at_unix: None,
            max_upstream: None,
            session_pooling: false,
            statement_timeout_ms: None,
        })
    }

    fn refresh_topology(previous: Endpoint) -> Result<Endpoint, Failure> {
        let snapshot = snapshot()?;
        if !snapshot.previous.matches(&previous) && !snapshot.primary.matches(&previous) {
            return Err(Failure::Unavailable);
        }
        Ok(snapshot.primary.into())
    }

    fn refresh_credential(request: CredentialRequest) -> Result<String, Failure> {
        let snapshot = snapshot()?;
        if !snapshot.primary.matches(&request.new_primary) {
            return Err(Failure::Unavailable);
        }
        snapshot
            .tenants
            .into_iter()
            .find(|tenant| {
                tenant.tenant == request.tenant
                    && tenant.database == request.database
                    && tenant.role == request.user
            })
            .map(|tenant| tenant.password)
            .ok_or(Failure::NotPermitted)
    }
}

impl shadow_provider::Guest for Example {
    fn resolve_shadow(
        token: String,
        startup_database: String,
        startup_user: String,
        _client_address: String,
    ) -> Option<ShadowOffer> {
        let tenant = snapshot().ok()?.tenants.into_iter().find(|tenant| {
            tenant.token == token
                && tenant.database == startup_database
                && tenant.role == startup_user
        })?;
        let shadow = tenant.shadow?;
        // The same guest receives the optional proposal after authenticating.
        if !AUTHENTICATED.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(path) = shadow.ready_file {
            while !std::path::Path::new(&path).exists() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        Some(ShadowOffer {
            destination: Some(Destination {
                host: shadow.server.host,
                port: shadow.server.port,
                database: tenant.database,
                role: tenant.role,
                password: shadow.password,
                plaintext: true,
            }),
            transaction_sampling: shadow.transaction_sampling,
        })
    }
}

export!(Example);
