//! A local resolver fixture that reads a fresh operator-provided snapshot.

use serde::Deserialize;

wit_bindgen::generate!({ path: "../wit", world: "resolver" });

use exports::pgprox::resolver::provider::{
    AuthGrant, AuthRequest, Backend, CredentialRequest, Endpoint, Failure, Guest,
};

struct Example;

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
                tenant.database == request.startup_database && tenant.role == request.startup_user
            })
            .ok_or(Failure::NotPermitted)?;
        // This fixture compares an operator-provided token. A production
        // plugin validates the token's signature, claims, and authorization.
        if tenant.token != request.token {
            return Err(Failure::TokenRejected);
        }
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

export!(Example);
