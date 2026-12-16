//! A mock credential sidecar, for testing everything that depends on one.
//!
//! Behaves like the real thing rather than recording calls: it resolves tokens
//! it knows, refuses ones it does not, and can be told to stall or return a
//! malformed grant so callers' error paths are reachable.
//!
//! Usage: `mock_sidecar <socket-path>`, printing `ready` on stdout once it is
//! listening.
//!
//! Behaviour is chosen by the token, so a test needs no control channel:
//!
//! | Token prefix | Behaviour |
//! | --- | --- |
//! | `refuse-`    | `Unauthenticated`, which the client maps to a refusal |
//! | `denied-`    | `PermissionDenied` |
//! | `stall-`     | Sleeps past any sane timeout |
//! | `broken-`    | Returns a response with no primary backend |
//! | `boom-`      | `Internal`, a sidecar failure rather than a refusal |
//! | anything else| A valid grant naming the token in its tenant id |
//!
//! Where that grant points is read from the environment, so the same binary
//! serves a unit test (defaults, which resolve to nothing) and the e2e stack
//! (the compose services). A mock that hard-coded its backends could only ever
//! be used by tests that never connect to one.
//!
//! | Variable | Default |
//! | --- | --- |
//! | `PGPROX_MOCK_PRIMARY`   | `db-1.internal:5432` |
//! | `PGPROX_MOCK_REPLICAS`  | `db-1-replica.internal:5432`, comma separated |
//! | `PGPROX_MOCK_DATABASE`  | the startup database the client asked for |
//! | `PGPROX_MOCK_USER`      | the startup user the client asked for |
//! | `PGPROX_MOCK_PASSWORD`  | `mock-password` |
//! | `PGPROX_MOCK_TLS`       | `verified`, or `disabled` |
//! | `PGPROX_MOCK_TENANT`    | `tenant-for-<the token's first eight bytes>` |
//! | `PGPROX_MOCK_TOPOLOGY_FILE` | unset |
//! | `PGPROX_MOCK_REPLICA_SOURCE` | unspecified, or `explicit`, `discover` |
//!
//! Any backend may end in `@zone`, as in `db-2:5432@us-east-1a`, to name the
//! zone it is in (ADR 0043).
//!
//! `PGPROX_MOCK_ROLES` turns on password mode, for a node started with
//! `--client-auth password` (ADR 0037). It lists `role:password:database`
//! entries, comma separated. The startup role is looked up in it and the
//! credential compared with that role's password; an unknown role and a wrong
//! password are both `Unauthenticated`, with the same message, so the answer
//! does not say which roles exist. The grant names the role's database
//! whatever the client asked for, its tenant is the role, and the backend user
//! is the role unless `PGPROX_MOCK_USER` says otherwise. The backend password
//! is the role password unless `PGPROX_MOCK_PASSWORD` is set. The prefixes above do
//! not apply in this mode: a password is not a behaviour switch.
//!
//! The same table answers `ResolveRole`, for a node started with
//! `--client-auth scram` (ADR 0038): the role's SCRAM verifier, derived from
//! its password with a salt fixed per role, in Postgres's own format, and the
//! same grant. An unknown role is `Unauthenticated`.
//!
//! `PGPROX_MOCK_TOPOLOGY_FILE` names a file whose first line is the primary
//! and whose optional second line is the replicas, comma separated. It is read
//! on every call, and where it names a primary it wins over the two variables
//! above. That makes the mock a control plane that can change its mind: the
//! failover run (`scripts/failover.sh`) promotes a replica and rewrites the
//! file, as a real control plane would update its record, and the proxy
//! learns the new primary only by asking. Environment variables cannot do
//! that, because a running process never sees them change.
//!
//! The tenant is derived from the token by default because a test wanting two
//! tenants gets them by sending two tokens, with nothing to configure. That
//! stops working the moment something has to *name* the tenant somewhere else:
//! the query cache is opted into per tenant in the config document, and a
//! document naming a tenant derived from a base64 prefix is a document nobody
//! can write. `PGPROX_MOCK_TENANT` is for that, and only that.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::io::Write as _;
use std::time::Duration;

use pgprox_auth::client::pb;
use tokio::net::UnixListener;
use tonic::{Request, Response, Status};

#[derive(Default)]
struct MockSidecar;

/// Splits a `host:port` into its parts, falling back to 5432.
fn address(text: &str) -> (String, u32) {
    match text.rsplit_once(':') {
        Some((host, port)) => (host.to_owned(), port.parse().unwrap_or(5432)),
        None => (text.to_owned(), 5432),
    }
}

/// One backend, as the environment describes it.
fn backend(text: &str, database: &str, user: &str) -> pb::Backend {
    backend_with_password(text, database, user, "mock-password")
}

fn backend_with_password(text: &str, database: &str, user: &str, password: &str) -> pb::Backend {
    // `host:port@zone` names the server's zone. ADR 0043.
    let (text, zone) = text.split_once('@').unwrap_or((text, ""));
    let (host, port) = address(text);
    pb::Backend {
        zone: zone.to_owned(),
        host,
        port,
        database: database.to_owned(),
        user: user.to_owned(),
        password: std::env::var("PGPROX_MOCK_PASSWORD").unwrap_or_else(|_| password.into()),
        tls: if std::env::var("PGPROX_MOCK_TLS").as_deref() == Ok("disabled") {
            pb::TlsMode::Disabled as i32
        } else {
            pb::TlsMode::Verified as i32
        },
    }
}

/// `PGPROX_MOCK_REPLICA_SOURCE`: `explicit` or `discover`, anything else
/// unspecified. ADR 0043.
fn replica_source() -> i32 {
    match std::env::var("PGPROX_MOCK_REPLICA_SOURCE").as_deref() {
        Ok("explicit") => pb::ReplicaSource::Explicit as i32,
        Ok("discover") => pb::ReplicaSource::Discover as i32,
        _ => pb::ReplicaSource::Unspecified as i32,
    }
}

/// Where the primary and the replicas are now: the topology file if one is
/// named and readable and names a primary, the environment otherwise.
fn topology() -> (String, String) {
    let from_env = || {
        (
            std::env::var("PGPROX_MOCK_PRIMARY").unwrap_or_else(|_| "db-1.internal:5432".into()),
            std::env::var("PGPROX_MOCK_REPLICAS")
                .unwrap_or_else(|_| "db-1-replica.internal:5432".into()),
        )
    };
    let Some(text) = std::env::var("PGPROX_MOCK_TOPOLOGY_FILE")
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
    else {
        return from_env();
    };
    let mut lines = text.lines().map(str::trim);
    match lines.next() {
        Some(primary) if !primary.is_empty() => {
            (primary.to_owned(), lines.next().unwrap_or("").to_owned())
        }
        _ => from_env(),
    }
}

/// Compares without stopping at the first difference, as a real sidecar must:
/// an early exit tells a patient caller how much of a guess was right.
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// A role's password and database from the `PGPROX_MOCK_ROLES` table.
fn role_entry<'a>(roles: &'a str, role: &str) -> Option<(&'a str, &'a str)> {
    roles.split(',').find_map(|entry| {
        let mut parts = entry.trim().splitn(3, ':');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(name), Some(password), Some(database)) if name == role => {
                Some((password, database))
            }
            _ => None,
        }
    })
}

/// The grant for a role, pointing at its database.
fn role_response(role: &str, database: &str, password: &str) -> pb::ResolveResponse {
    let user = std::env::var("PGPROX_MOCK_USER").unwrap_or_else(|_| role.to_owned());
    let (primary, replicas) = topology();
    pb::ResolveResponse {
        replica_source: replica_source(),
        shadow: None,
        tenant_id: role.to_owned(),
        primary: Some(backend_with_password(&primary, database, &user, password)),
        replicas: replicas
            .split(',')
            .filter(|entry| !entry.trim().is_empty())
            .map(|entry| backend_with_password(entry.trim(), database, &user, password))
            .collect(),
        ttl_seconds: 60,
        pool: Some(pb::PoolHints {
            max_upstream: 16,
            mode: pb::PoolMode::Transaction as i32,
            statement_timeout_ms: 30_000,
        }),
        claims: Some(pb::ClaimSet {
            subject: role.to_owned(),
            expires_at_unix: 0,
            issued_at_unix: 0,
        }),
    }
}

/// Password mode: find the role, check its password, answer with its database.
fn password_mode(
    roles: &str,
    req: &pb::ResolveRequest,
) -> Result<Response<pb::ResolveResponse>, Status> {
    let Some((password, database)) = role_entry(roles, &req.startup_user)
        .filter(|(password, _)| same_secret(password, &req.token))
    else {
        return Err(Status::unauthenticated("password authentication failed"));
    };
    Ok(Response::new(role_response(
        &req.startup_user,
        database,
        password,
    )))
}

/// The verifier Postgres would store for `password`, with a salt fixed per
/// role so repeated lookups agree, as they would against `pg_authid`.
fn postgres_verifier(role: &str, password: &str) -> String {
    use base64::Engine as _;
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let salt = format!("mock-salt-{role}");
    let keys = pgprox_auth::scram::ScramKeys::derive(password.as_bytes(), salt.as_bytes(), 4096)
        .expect("4096 iterations is a valid count");
    format!(
        "SCRAM-SHA-256$4096:{}${}:{}",
        b64(salt.as_bytes()),
        b64(&keys.stored_key),
        b64(&keys.server_key)
    )
}

#[tonic::async_trait]
impl pb::credential_resolver_server::CredentialResolver for MockSidecar {
    async fn resolve(
        &self,
        request: Request<pb::ResolveRequest>,
    ) -> Result<Response<pb::ResolveResponse>, Status> {
        let req = request.into_inner();
        if let Ok(roles) = std::env::var("PGPROX_MOCK_ROLES") {
            return password_mode(&roles, &req);
        }
        let token = req.token.as_str();

        if token.starts_with("refuse-") {
            return Err(Status::unauthenticated("token refused by mock"));
        }
        if token.starts_with("denied-") {
            return Err(Status::permission_denied("tenant not permitted"));
        }
        if token.starts_with("boom-") {
            return Err(Status::internal("mock sidecar exploded"));
        }
        if token.starts_with("stall-") {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
        if token.starts_with("broken-") {
            // A response the client must reject: our bug, not the client's.
            return Ok(Response::new(pb::ResolveResponse {
                replica_source: replica_source(),
                shadow: None,
                tenant_id: "acme".into(),
                primary: None,
                replicas: vec![],
                ttl_seconds: 60,
                pool: None,
                claims: None,
            }));
        }

        let database =
            std::env::var("PGPROX_MOCK_DATABASE").unwrap_or_else(|_| req.startup_database.clone());
        let user = std::env::var("PGPROX_MOCK_USER").unwrap_or_else(|_| req.startup_user.clone());
        let (primary, replicas) = topology();

        Ok(Response::new(pb::ResolveResponse {
            replica_source: replica_source(),
            shadow: None,
            tenant_id: std::env::var("PGPROX_MOCK_TENANT")
                .unwrap_or_else(|_| format!("tenant-for-{}", &token[..token.len().min(8)])),
            primary: Some(backend(&primary, &database, &user)),
            replicas: replicas
                .split(',')
                .filter(|entry| !entry.trim().is_empty())
                .map(|entry| backend(entry.trim(), &database, &user))
                .collect(),
            ttl_seconds: 60,
            pool: Some(pb::PoolHints {
                max_upstream: 16,
                mode: pb::PoolMode::Transaction as i32,
                statement_timeout_ms: std::env::var("PGPROX_MOCK_STATEMENT_TIMEOUT_MS")
                    .ok()
                    .and_then(|ms| ms.parse().ok())
                    .unwrap_or(30_000),
            }),
            claims: Some(pb::ClaimSet {
                subject: "mock-user".into(),
                expires_at_unix: 0,
                issued_at_unix: 0,
            }),
        }))
    }

    async fn resolve_role(
        &self,
        request: Request<pb::ResolveRoleRequest>,
    ) -> Result<Response<pb::ResolveRoleResponse>, Status> {
        // Only from the role table: a mock with no roles knows none, which is
        // the answer a real sidecar without this mode would give too.
        let req = request.into_inner();
        let roles = std::env::var("PGPROX_MOCK_ROLES").unwrap_or_default();
        let Some((password, database)) = role_entry(&roles, &req.role) else {
            return Err(Status::unauthenticated("unknown role"));
        };
        Ok(Response::new(pb::ResolveRoleResponse {
            scram_verifier: postgres_verifier(&req.role, password),
            grant: Some(role_response(&req.role, database, password)),
        }))
    }

    async fn refresh_topology(
        &self,
        request: Request<pb::RefreshTopologyRequest>,
    ) -> Result<Response<pb::RefreshTopologyResponse>, Status> {
        // Same environment the token-bearing path reads, because this mock
        // has exactly one topology and answers both questions about it. What
        // it does not do is pretend the request named the wrong primary: an
        // e2e stack asking this at all is asking it about the one this mock
        // knows.
        let _ = request.into_inner();
        let database = std::env::var("PGPROX_MOCK_DATABASE").unwrap_or_else(|_| "postgres".into());
        let user = std::env::var("PGPROX_MOCK_USER").unwrap_or_else(|_| "postgres".into());
        let (primary, replicas) = topology();

        Ok(Response::new(pb::RefreshTopologyResponse {
            primary: Some(backend(&primary, &database, &user)),
            replicas: replicas
                .split(',')
                .filter(|entry| !entry.trim().is_empty())
                .map(|entry| backend(entry.trim(), &database, &user))
                .collect(),
        }))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .expect("usage: mock_sidecar <socket-path>");

    // A stale socket from a crashed run would make bind fail.
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;

    println!("ready");
    std::io::stdout().flush()?;

    tonic::transport::Server::builder()
        .add_service(pb::credential_resolver_server::CredentialResolverServer::new(MockSidecar))
        .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener))
        .await?;
    Ok(())
}
