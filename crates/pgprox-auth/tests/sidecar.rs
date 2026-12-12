//! The client against the mock sidecar, over a real Unix socket.
//!
//! Gated behind the `integration` feature so tier 1 never spawns a process.

#![cfg(feature = "integration")]
// An integration test is a separate crate target, so the workspace lints that
// ban these in production code apply here too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use pgprox_auth::cache::{CacheConfig, CachingResolver, ClientCredential};
use pgprox_auth::client::{SidecarConfig, SidecarResolver};
use pgprox_core::auth::{AuthError, AuthRequest, CredentialResolver, RoleRequest, TopologyRefresh};
use pgprox_core::clock::{Clock, FakeClock};
use pgprox_core::error::AuthRejection;
use pgprox_core::ids::ServerId;
use pgprox_core::secret::SecretString;

/// The mock sidecar process and its socket, cleaned up on drop.
struct Sidecar {
    child: Child,
    path: std::path::PathBuf,
}

impl Sidecar {
    fn start() -> Self {
        Self::start_with_env(&[])
    }

    /// Starts the mock with extra environment, such as a password-mode role
    /// table.
    fn start_with_env(env: &[(&str, &str)]) -> Self {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        // A per-process socket name: nextest runs each test in its own process,
        // and a shared path would collide exactly as the Postgres container
        // name did in M1.
        let path = std::env::temp_dir().join(format!("pgprox-mock-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        // Built by the same cargo invocation that built this test, because the
        // binary is feature-gated on `integration`. Shelling out to cargo here
        // instead made every test contend on the build lock.
        let binary = format!("{root}/target/debug/mock_sidecar");
        assert!(
            std::path::Path::new(&binary).exists(),
            "{binary} is missing; run with --features integration"
        );

        let child = Command::new(&binary)
            .arg(&path)
            .envs(env.iter().copied())
            .stdout(Stdio::piped())
            .spawn()
            .expect("could not start the mock sidecar");

        let sidecar = Self { child, path };
        sidecar.wait_ready();
        sidecar
    }

    /// Waits for the socket to accept a connection.
    ///
    /// Polling rather than sleeping, for the same reason the Postgres probe in
    /// M1 does: a fixed sleep is how a suite becomes red under load.
    fn wait_ready(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if self.path.exists() && std::os::unix::net::UnixStream::connect(&self.path).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "mock sidecar did not start listening on {}",
            self.path.display()
        );
    }

    fn config(&self) -> SidecarConfig {
        SidecarConfig {
            socket_path: self.path.clone(),
            timeout: Duration::from_secs(3),
        }
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.path);
    }
}

fn request(token: &str) -> AuthRequest {
    AuthRequest {
        token: SecretString::new(token),
        startup_database: "tenant_acme".into(),
        startup_user: "acme_app".into(),
        client_addr: "10.0.0.7".parse().unwrap(),
    }
}

#[tokio::test]
async fn resolves_a_grant_over_a_real_socket() {
    let sidecar = Sidecar::start();
    let resolver = SidecarResolver::connect(&sidecar.config()).await.unwrap();

    let grant = resolver.resolve(request("good-token")).await.unwrap();
    assert_eq!(grant.primary.server.as_str(), "db-1.internal:5432");
    assert_eq!(&*grant.primary.database, "tenant_acme");
    assert_eq!(grant.replicas.len(), 1);
    assert_eq!(grant.ttl, Duration::from_secs(60));
}

/// A login in password mode: the role and the password it sent.
fn login(role: &str, password: &str) -> AuthRequest {
    AuthRequest {
        token: SecretString::new(password),
        startup_database: "whatever_the_client_typed".into(),
        startup_user: role.into(),
        client_addr: "10.0.0.7".parse().unwrap(),
    }
}

#[tokio::test]
async fn in_password_mode_the_role_names_its_database_and_the_password_is_checked() {
    // `M117.0`, ADR 0037, end to end through the cache a node puts in front
    // of the sidecar: a role and its password, and nothing else, reach the
    // right database.
    let sidecar = Sidecar::start_with_env(&[(
        "PGPROX_MOCK_ROLES",
        "acme_app:hunter2:tenant_acme,globex_app:swordfish:tenant_globex",
    )]);
    let inner = SidecarResolver::connect(&sidecar.config()).await.unwrap();
    let resolver = CachingResolver::new(
        inner,
        Arc::new(FakeClock::new()) as Arc<dyn Clock>,
        CacheConfig {
            credential: ClientCredential::Password,
            ..CacheConfig::default()
        },
    );

    let acme = resolver
        .resolve(login("acme_app", "hunter2"))
        .await
        .unwrap();
    assert_eq!(&*acme.primary.database, "tenant_acme");
    assert_eq!(acme.tenant.as_str(), "acme_app");
    assert_eq!(&*acme.primary.user, "acme_app");
    assert!(acme.primary.password.expose().eq("hunter2"));

    let globex = resolver
        .resolve(login("globex_app", "swordfish"))
        .await
        .unwrap();
    assert_eq!(&*globex.primary.database, "tenant_globex");
    assert!(globex.primary.password.expose().eq("swordfish"));

    // Another role's password, a wrong one, and a role that does not exist
    // all get the same refusal.
    for (role, password) in [
        ("acme_app", "swordfish"),
        ("acme_app", "hunter3"),
        ("nobody", "hunter2"),
    ] {
        let err = resolver.resolve(login(role, password)).await.unwrap_err();
        assert!(
            matches!(err, AuthError::Refused(AuthRejection::TokenRejected)),
            "{role}/{password}: {err:?}"
        );
    }
}

#[tokio::test]
async fn a_role_s_verifier_and_grant_cross_the_wire_and_check_a_real_proof() {
    use base64::Engine as _;

    // `M118.0`, ADR 0038: what `ResolveRole` returns is enough to verify a
    // SCRAM proof made from the role's password, and nothing else.
    let sidecar = Sidecar::start_with_env(&[("PGPROX_MOCK_ROLES", "acme_app:hunter2:tenant_acme")]);
    let resolver = SidecarResolver::connect(&sidecar.config()).await.unwrap();
    let request = |role: &str| RoleRequest {
        role: role.to_owned(),
        startup_database: "whatever".to_owned(),
        client_addr: "10.0.0.7".parse().unwrap(),
    };

    let role = resolver.resolve_role(request("acme_app")).await.unwrap();
    assert_eq!(&*role.grant.primary.database, "tenant_acme");
    assert!(role.grant.primary.password.expose().eq("hunter2"));
    let stored_key = role.verifier.stored_key.expose().to_owned();
    let printed = format!("{role:?}");
    assert!(
        !printed.contains(&stored_key),
        "a verifier key reached Debug"
    );

    let b64 = base64::engine::general_purpose::STANDARD;
    let salt = b64.decode(&role.verifier.salt).unwrap();
    let stored: [u8; 32] = b64
        .decode(role.verifier.stored_key.expose())
        .unwrap()
        .try_into()
        .unwrap();
    let auth_message = "n=,r=a,r=ab,s=x,i=4096,c=biws,r=ab";
    for (password, passes) in [("hunter2", true), ("hunter3", false)] {
        let keys = pgprox_auth::scram::ScramKeys::derive(
            password.as_bytes(),
            &salt,
            role.verifier.iterations,
        )
        .unwrap();
        let proof = pgprox_auth::scram::client_proof(&keys, auth_message);
        assert_eq!(
            pgprox_auth::scram::verify_client_proof(&proof, &stored, auth_message).is_ok(),
            passes,
            "{password}"
        );
    }

    let err = resolver.resolve_role(request("nobody")).await.unwrap_err();
    assert!(
        matches!(err, AuthError::Refused(AuthRejection::TokenRejected)),
        "{err:?}"
    );
}

#[tokio::test]
async fn the_password_survives_the_wire_as_a_secret() {
    let sidecar = Sidecar::start();
    let resolver = SidecarResolver::connect(&sidecar.config()).await.unwrap();

    let grant = resolver.resolve(request("good-token")).await.unwrap();
    assert_eq!(grant.primary.password.expose(), "mock-password");
    // The whole grant, as someone would log it.
    assert!(!format!("{grant:#?}").contains("mock-password"));
}

#[tokio::test]
async fn pool_hints_and_claims_arrive() {
    let sidecar = Sidecar::start();
    let resolver = SidecarResolver::connect(&sidecar.config()).await.unwrap();

    let grant = resolver.resolve(request("good-token")).await.unwrap();
    assert_eq!(grant.pool.max_upstream, Some(16));
    assert_eq!(grant.pool.statement_timeout, Some(Duration::from_secs(30)));
    assert_eq!(grant.claims.subject.as_deref(), Some("mock-user"));
    // Zero timestamps mean absent, not the epoch.
    assert!(grant.claims.expires_at.is_none());
}

#[tokio::test]
async fn a_refused_token_is_a_refusal_not_a_failure() {
    let sidecar = Sidecar::start();
    let resolver = SidecarResolver::connect(&sidecar.config()).await.unwrap();

    let err = resolver.resolve(request("refuse-me")).await.unwrap_err();
    assert!(
        matches!(err, AuthError::Refused(AuthRejection::TokenRejected)),
        "{err:?}"
    );

    let err = resolver.resolve(request("denied-me")).await.unwrap_err();
    assert!(
        matches!(err, AuthError::Refused(AuthRejection::NotPermitted)),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_sidecar_failure_is_not_a_refusal() {
    // The distinction the cache depends on: only a refusal is cached, because
    // caching a failure keeps tenants locked out after recovery.
    let sidecar = Sidecar::start();
    let resolver = SidecarResolver::connect(&sidecar.config()).await.unwrap();

    let err = resolver.resolve(request("boom-now")).await.unwrap_err();
    assert!(matches!(err, AuthError::Unavailable { .. }), "{err:?}");
}

#[tokio::test]
async fn a_malformed_grant_is_rejected_by_the_client() {
    let sidecar = Sidecar::start();
    let resolver = SidecarResolver::connect(&sidecar.config()).await.unwrap();

    let err = resolver.resolve(request("broken-grant")).await.unwrap_err();
    assert!(matches!(err, AuthError::Malformed { .. }), "{err:?}");
}

#[tokio::test]
async fn a_stalled_sidecar_times_out_rather_than_hanging() {
    // This call sits on the connection path. Hanging means the client's
    // connection attempt hangs too.
    let sidecar = Sidecar::start();
    let resolver = SidecarResolver::connect(&SidecarConfig {
        timeout: Duration::from_millis(300),
        ..sidecar.config()
    })
    .await
    .unwrap();

    let started = std::time::Instant::now();
    let err = resolver.resolve(request("stall-please")).await.unwrap_err();
    let elapsed = started.elapsed();

    assert!(matches!(err, AuthError::Unavailable { .. }), "{err:?}");
    assert!(
        elapsed < Duration::from_secs(5),
        "waited {elapsed:?}, so the timeout did not apply"
    );
}

#[tokio::test]
async fn refresh_topology_answers_over_the_same_socket_with_no_token() {
    // The other half of ADR 0028: no `AuthRequest`, no token at all, and
    // exercised over a real socket rather than only against the fake, because
    // the thing this test earns its keep on is that the wire encoding of the
    // new RPC actually round-trips.
    let sidecar = Sidecar::start();
    let resolver = SidecarResolver::connect(&sidecar.config()).await.unwrap();

    let topology = TopologyRefresh::refresh_topology(&resolver, &ServerId::new("db-1", 5432))
        .await
        .unwrap();

    assert_eq!(topology.primary.server.as_str(), "db-1.internal:5432");
    assert_eq!(topology.replicas.len(), 1);
}

#[tokio::test]
async fn connecting_to_a_socket_that_is_not_there_fails_fast() {
    let config = SidecarConfig::new("/nonexistent/pgprox/sidecar.sock");
    let err = SidecarResolver::connect(&config).await.unwrap_err();
    assert!(matches!(err, AuthError::Unavailable { .. }), "{err:?}");
}

#[tokio::test]
async fn the_cache_wraps_the_real_client() {
    // The composition the proxy actually uses, over a real socket rather than
    // against the fake.
    let sidecar = Sidecar::start();
    let inner = SidecarResolver::connect(&sidecar.config()).await.unwrap();
    let clock = FakeClock::new();
    let cache = CachingResolver::new(
        inner,
        Arc::new(clock.clone()) as Arc<dyn Clock>,
        CacheConfig::default(),
    );

    // A token whose header names an allowed algorithm, since the cache checks
    // before resolving.
    let token = {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!(
            "{}.{}.{}",
            b64.encode(r#"{"alg":"RS256"}"#),
            b64.encode(r#"{"sub":"u"}"#),
            b64.encode("sig")
        )
    };

    let first = cache.resolve(request(&token)).await.unwrap();
    let second = cache.resolve(request(&token)).await.unwrap();
    assert_eq!(first.tenant, second.tenant);
    assert_eq!(cache.len(), 1, "the second call was not served from cache");

    clock.advance(Duration::from_secs(61));
    cache.resolve(request(&token)).await.unwrap();
}

#[tokio::test]
async fn a_banned_algorithm_never_reaches_the_socket() {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let none_token = format!(
        "{}.{}.{}",
        b64.encode(r#"{"alg":"none"}"#),
        b64.encode("{}"),
        b64.encode("")
    );

    let sidecar = Sidecar::start();
    let inner = SidecarResolver::connect(&sidecar.config()).await.unwrap();
    let cache = CachingResolver::new(
        inner,
        Arc::new(FakeClock::new()) as Arc<dyn Clock>,
        CacheConfig::default(),
    );

    let err = cache.resolve(request(&none_token)).await.unwrap_err();
    assert!(
        matches!(err, AuthError::Refused(AuthRejection::AlgorithmNotAllowed)),
        "{err:?}"
    );
    assert!(cache.is_empty(), "a banned token occupied a cache entry");
}
