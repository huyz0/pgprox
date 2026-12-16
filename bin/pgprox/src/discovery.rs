//! Replica discovery: a primary's replicas read from `pg_stat_replication`
//! rather than listed by the resolver. ADR 0043.
//!
//! # Once per cluster
//!
//! One loop per primary, keyed by the primary's address, however many
//! databases and sessions name it. Five thousand tenants on one cluster are
//! one query every [`DiscoveryConfig::interval`], not five thousand: the
//! answer is a property of the cluster, and asking per database is the
//! detection storm the design was asked to avoid.
//!
//! # One monitoring login, not the tenant's
//!
//! A role without `pg_monitor` (or `pg_read_all_stats`) sees every standby's
//! address as NULL, and granting that to tenant roles would let each see
//! every other tenant's queries. So discovery logs in with one role of its
//! own, read from [`DiscoveryConfig::login_file`] at startup, to the
//! `postgres` database. A row whose address is hidden is counted and logged,
//! never guessed at.
//!
//! # Found by address, verified by name
//!
//! `pg_stat_replication` gives the address a standby connected from, which
//! is the address it serves on in the setups this is for: pods on one
//! network, each reachable by its IP. The port is the primary's own unless
//! [`DiscoveryConfig::port`] says otherwise. A certificate does not name an
//! IP, so a replica dialled by address is verified as something else, per
//! [`DiscoveredTlsName`]: the primary's own host name (one certificate for
//! the cluster, as Patroni and `CloudNativePG` issue), or any name under the
//! primary's parent domain (one certificate per instance, as a cloud issues).
//!
//! # A list that stays put
//!
//! The replicas are sorted by address, so the same standbys in a different
//! order are the same list, and a session's grant and its replica watch stay
//! one generation (see `crate::replicas`). A failed poll keeps the last list:
//! whether a replica can serve is the replica poller's question, asked four
//! times a second, and a primary that blinked does not take its replicas
//! out of service with it.
//!
//! # Sessions follow the list between transactions
//!
//! Every change bumps one node-wide counter. A session that discovers its
//! replicas checks it while it holds no connection, and only when it moved
//! looks its cluster up and takes the new list. A session in a transaction
//! finishes it on the list it started with.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use pgprox_core::auth::{Backend, Grant, ReplicaSource};
use pgprox_core::clock::Clock;
use pgprox_core::config::{DiscoveredTlsName, DiscoveryConfig};
use pgprox_core::ids::ServerId;
use pgprox_core::secret::SecretString;
use pgprox_session::probe::{Row, SqlReplicaProbe};

use crate::dial::{TcpUpstream, TlsIdentity};
use crate::run::Shutdown;

/// What discovery asks a primary. `host()` drops the `/32` an `inet` prints
/// with, and `state` tells a hidden row (both NULL) from a standby that is
/// still catching up.
pub const STANDBY_QUERY: &str = "SELECT host(client_addr), state FROM pg_stat_replication";

/// The database the monitoring login connects to.
const MONITOR_DATABASE: &str = "postgres";

/// How long a cluster keeps its loop once no grant has asked about it and
/// its primary has stopped answering: a primary replaced by failover, whose
/// sessions have moved on. A primary that answers is never dropped, since a
/// session reads its list for as long as it lives without asking again.
const UNUSED_GRACE: Duration = Duration::from_secs(600);

/// The role and password discovery logs in with.
#[derive(Clone)]
pub struct Login {
    role: Arc<str>,
    password: SecretString,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

impl Login {
    /// Reads `role:password` from the first line of `path`. The password is
    /// everything after the first colon, so it may hold colons itself.
    ///
    /// # Errors
    ///
    /// When the file cannot be read or its first line is not `role:password`
    /// with both halves present. The message never holds the file's text.
    pub fn read(path: &std::path::Path) -> Result<Self, String> {
        let text =
            std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        Self::parse(&text)
            .ok_or_else(|| format!("{}: the first line is not role:password", path.display()))
    }

    fn parse(text: &str) -> Option<Self> {
        let line = text.lines().next()?.trim_end_matches('\r');
        let (role, password) = line.split_once(':')?;
        let role = role.trim();
        if role.is_empty() || password.is_empty() {
            return None;
        }
        Some(Self {
            role: Arc::from(role),
            password: SecretString::new(password),
        })
    }
}

/// One replica discovery found.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Found {
    server: ServerId,
    zone: Option<Arc<str>>,
}

/// What one poll of a primary read.
#[derive(Debug, Default, PartialEq, Eq)]
struct Standbys {
    /// Streaming standbys' addresses, sorted, without repeats.
    streaming: Vec<IpAddr>,
    /// Rows whose address and state were both hidden: the login lacks
    /// `pg_monitor`.
    hidden: usize,
}

/// Reads [`STANDBY_QUERY`]'s rows. A standby still catching up, or one
/// connected over a Unix socket (no address), is left out; one this login
/// cannot see is counted as hidden.
fn standbys(rows: &[Row]) -> Standbys {
    let mut found = Standbys::default();
    for row in rows {
        let address = row.first().and_then(Option::as_deref);
        let state = row.get(1).and_then(Option::as_deref);
        match (address, state) {
            (None, None) => found.hidden += 1,
            (Some(address), Some("streaming")) => {
                if let Ok(ip) = address.parse::<IpAddr>() {
                    found.streaming.push(ip);
                }
            }
            _ => {}
        }
    }
    found.streaming.sort_unstable();
    found.streaming.dedup();
    found
}

/// The domain a `domain` policy accepts names under: the primary's host
/// without its first label. [`None`] for an address, or a host whose parent
/// would be a single label, which would accept nearly any certificate.
fn parent_domain(host: &str) -> Option<&str> {
    if host.parse::<IpAddr>().is_ok() || host.starts_with('[') {
        return None;
    }
    let (_, parent) = host.trim_end_matches('.').split_once('.')?;
    parent.contains('.').then_some(parent)
}

/// A tenant's backend on a discovered replica: the primary's credentials,
/// database and TLS mode, at the replica's address and in its zone.
fn replica_backend(primary: &Backend, found: &Found) -> Backend {
    Backend {
        server: found.server.clone(),
        zone: found.zone.clone(),
        ..primary.clone()
    }
}

/// One primary's discovered replicas.
#[derive(Debug)]
struct Cluster {
    /// What the last successful poll found, or [`None`] before one has.
    found: RwLock<Option<Arc<[Found]>>>,
    /// When a grant last asked.
    asked: Mutex<Instant>,
}

impl Cluster {
    fn found(&self) -> Option<Arc<[Found]>> {
        self.found
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// What every clone of [`Discovery`] and every loop share.
struct Shared {
    clusters: Mutex<HashMap<ServerId, Arc<Cluster>>>,
    /// Bumped by every change to any cluster's list.
    generation: AtomicU64,
}

/// Every primary this node discovers replicas for.
pub struct Discovery {
    config: DiscoveryConfig,
    login: Login,
    shared: Arc<Shared>,
    upstream: TcpUpstream,
    clock: Arc<dyn Clock>,
    shutdown: Shutdown,
    slab: Arc<pgprox_core::buf::BufferSlab>,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discovery")
            .field("clusters", &self.lock().len())
            .finish_non_exhaustive()
    }
}

impl Discovery {
    /// Discovery as `config` says, logging in as `login`.
    #[must_use]
    pub fn new(
        config: DiscoveryConfig,
        login: Login,
        upstream: TcpUpstream,
        clock: Arc<dyn Clock>,
        shutdown: Shutdown,
        slab: Arc<pgprox_core::buf::BufferSlab>,
    ) -> Self {
        Self {
            config,
            login,
            shared: Arc::new(Shared {
                clusters: Mutex::default(),
                generation: AtomicU64::new(1),
            }),
            upstream,
            clock,
            shutdown,
            slab,
        }
    }

    /// Bumped whenever any cluster's list changes. Starts at 1, so a session
    /// holding 0 has never looked.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    /// The replicas found for `grant`'s primary, as the tenant's backends,
    /// starting that primary's loop if this is the first grant to name it.
    /// Empty until the first poll succeeds.
    #[must_use]
    pub fn replicas_for(&self, grant: &Grant) -> Vec<Backend> {
        let primary = &grant.primary;
        let now = self.clock.now();
        let cluster = {
            let mut clusters = self.lock();
            if let Some(cluster) = clusters.get(&primary.server) {
                *cluster.asked.lock().unwrap_or_else(PoisonError::into_inner) = now;
                Arc::clone(cluster)
            } else {
                let cluster = Arc::new(Cluster {
                    found: RwLock::new(None),
                    asked: Mutex::new(now),
                });
                clusters.insert(primary.server.clone(), Arc::clone(&cluster));
                drop(clusters);
                tokio::spawn(watch(self.loop_for(primary), Arc::clone(&cluster)));
                cluster
            }
        };
        cluster
            .found()
            .map(|found| {
                found
                    .iter()
                    .map(|found| replica_backend(primary, found))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn loop_for(&self, primary: &Backend) -> Loop {
        let monitor = Backend {
            server: primary.server.clone(),
            database: Arc::from(MONITOR_DATABASE),
            user: Arc::clone(&self.login.role),
            password: self.login.password.clone(),
            tls: primary.tls,
            zone: None,
        };
        let identity = match self.config.tls_name {
            DiscoveredTlsName::Domain => parent_domain(primary.server.host())
                .and_then(|domain| self.upstream.domain_config(domain))
                .map(TlsIdentity::UnderDomain),
            _ => None,
        }
        .unwrap_or_else(|| TlsIdentity::Named(Arc::from(primary.server.host())));
        Loop {
            primary: primary.server.clone(),
            probe: SqlReplicaProbe::new(
                self.upstream.clone(),
                vec![monitor],
                Arc::clone(&self.slab),
            ),
            upstream: self.upstream.clone(),
            identity,
            config: self.config.clone(),
            shared: Arc::clone(&self.shared),
            clock: Arc::clone(&self.clock),
            shutdown: self.shutdown.clone(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ServerId, Arc<Cluster>>> {
        self.shared
            .clusters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Everything one primary's loop needs.
struct Loop {
    primary: ServerId,
    probe: SqlReplicaProbe<TcpUpstream>,
    upstream: TcpUpstream,
    identity: TlsIdentity,
    config: DiscoveryConfig,
    shared: Arc<Shared>,
    clock: Arc<dyn Clock>,
    shutdown: Shutdown,
}

impl Loop {
    /// The list `standbys` describes, with ports and zones.
    fn found(&self, standbys: &Standbys) -> Arc<[Found]> {
        let port = self.config.port.unwrap_or_else(|| self.primary.port());
        standbys
            .streaming
            .iter()
            .map(|ip| Found {
                server: ServerId::new(ip.to_string(), port),
                zone: self.config.zone_of(*ip).map(Arc::from),
            })
            .collect()
    }

    /// Takes `found` as the cluster's list, if it differs: registers how each
    /// new replica is verified, forgets the ones gone, and bumps the
    /// generation. Returns whether anything changed.
    fn take(&self, cluster: &Cluster, found: Arc<[Found]>) -> bool {
        let mut slot = cluster
            .found
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.as_deref() == Some(&*found) {
            return false;
        }
        let before = slot.take();
        for gone in before.iter().flat_map(|before| before.iter()) {
            if !found.iter().any(|now| now.server == gone.server) {
                self.upstream.forget_identity(&gone.server, &self.primary);
            }
        }
        for replica in found.iter() {
            self.upstream.verify_as(
                replica.server.clone(),
                self.primary.clone(),
                self.identity.clone(),
            );
        }
        tracing::info!(
            primary = %self.primary,
            replicas = found.len(),
            "replica discovery found a changed list"
        );
        *slot = Some(found);
        drop(slot);
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        true
    }

    /// Whether this cluster's loop should stop: no grant has asked about it
    /// for [`UNUSED_GRACE`], and its primary has not answered for as long.
    /// A primary that answers keeps its loop however quiet its logins are,
    /// since long-lived sessions read its list without asking again. If so,
    /// removes the cluster, empties its list for every session and withdraws
    /// its TLS claims, so a later grant starts a fresh loop.
    fn unused(&self, cluster: &Arc<Cluster>, failing_since: Option<Instant>) -> bool {
        let now = self.clock.now();
        let Some(since) = failing_since else {
            return false;
        };
        if now.saturating_duration_since(since) < UNUSED_GRACE {
            return false;
        }
        // Under the map's lock, so a grant cannot ask in between the check
        // and the removal and be handed a cluster whose loop is ending.
        let mut clusters = self
            .shared
            .clusters
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let asked = *cluster.asked.lock().unwrap_or_else(PoisonError::into_inner);
        if now.saturating_duration_since(asked) < UNUSED_GRACE {
            return false;
        }
        if clusters
            .get(&self.primary)
            .is_some_and(|held| Arc::ptr_eq(held, cluster))
        {
            clusters.remove(&self.primary);
        }
        drop(clusters);
        let found = cluster
            .found
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(found) = found {
            for replica in found.iter() {
                self.upstream
                    .forget_identity(&replica.server, &self.primary);
            }
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
        }
        true
    }
}

/// Polls one primary for its standbys until the node stops, or until nothing
/// has asked about the cluster and its primary has not answered, both for
/// [`UNUSED_GRACE`].
async fn watch(work: Loop, cluster: Arc<Cluster>) {
    let mut ticks = tokio::time::interval(work.config.interval);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Said once per run of failures, not once per poll.
    let mut failing = false;
    let mut failing_since: Option<Instant> = None;
    let mut hidden_said = false;
    loop {
        tokio::select! {
            () = work.shutdown.waited() => return,
            _ = ticks.tick() => {}
        }
        if work.unused(&cluster, failing_since) {
            return;
        }
        let asked = tokio::time::timeout(
            work.config.interval.max(Duration::from_secs(1)),
            work.probe.rows(0, STANDBY_QUERY),
        );
        let rows = tokio::select! {
            () = work.shutdown.waited() => return,
            rows = asked => rows,
        };
        match rows {
            Ok(Ok(rows)) => {
                failing = false;
                failing_since = None;
                let standbys = standbys(&rows);
                if standbys.hidden > 0 && !hidden_said {
                    hidden_said = true;
                    tracing::warn!(
                        primary = %work.primary,
                        hidden = standbys.hidden,
                        "replica discovery cannot see standby addresses: grant the discovery login pg_monitor"
                    );
                }
                work.take(&cluster, work.found(&standbys));
            }
            Ok(Err(err)) => {
                failing_since.get_or_insert_with(|| work.clock.now());
                if !failing {
                    failing = true;
                    tracing::warn!(
                        primary = %work.primary,
                        error = %err,
                        "replica discovery could not ask the primary; keeping the last list"
                    );
                }
            }
            Err(_) => {
                failing_since.get_or_insert_with(|| work.clock.now());
                if !failing {
                    failing = true;
                    tracing::warn!(
                        primary = %work.primary,
                        "replica discovery timed out asking the primary; keeping the last list"
                    );
                }
            }
        }
    }
}

/// Whether a grant's replicas come from discovery, by
/// [`ReplicaSource::discovers`]. Marks a grant that does as
/// [`ReplicaSource::Discover`], so the answer no longer depends on how long
/// its list is once discovery has filled it.
pub fn claims(grant: &mut Grant) -> bool {
    if grant.replica_source.discovers(grant.replicas.len()) {
        grant.replica_source = ReplicaSource::Discover;
        true
    } else {
        false
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
pub(crate) mod tests {
    use super::*;

    /// A login for a test discovery.
    pub(crate) fn login() -> Login {
        Login::parse("monitor:secret").unwrap()
    }

    fn row(address: Option<&str>, state: Option<&str>) -> Row {
        vec![address.map(str::to_owned), state.map(str::to_owned)]
    }

    #[test]
    fn a_login_file_names_a_role_and_a_password_with_colons() {
        let login = Login::parse("monitor:pa:ss\nignored\n").unwrap();
        assert_eq!(&*login.role, "monitor");
        assert_eq!(login.password.expose(), "pa:ss");
        assert!(Login::parse("").is_none());
        assert!(Login::parse("monitor").is_none());
        assert!(Login::parse(":secret").is_none());
        assert!(Login::parse("monitor:").is_none());
        assert!(
            !format!("{login:?}").contains("pa:ss"),
            "the password reached Debug"
        );
    }

    #[test]
    fn a_login_file_that_cannot_be_read_says_where_and_not_what() {
        let dir = std::env::temp_dir().join(format!("pgprox-login-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good");
        std::fs::write(&good, "monitor:secret\r\n").unwrap();
        assert_eq!(Login::read(&good).unwrap().password.expose(), "secret");

        let bad = dir.join("bad");
        std::fs::write(&bad, "secret-without-a-role\n").unwrap();
        let err = Login::read(&bad).unwrap_err();
        assert!(err.contains("role:password") && !err.contains("secret-without"));
        assert!(Login::read(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_streaming_standbys_with_an_address_are_found() {
        let found = standbys(&[
            row(Some("10.0.2.7"), Some("streaming")),
            row(Some("10.0.1.5"), Some("streaming")),
            row(Some("10.0.1.5"), Some("streaming")),
            row(Some("10.0.3.9"), Some("catchup")),
            row(None, Some("streaming")),
            row(Some("not-an-address"), Some("streaming")),
            row(None, None),
            vec![],
        ]);
        assert_eq!(
            found.streaming,
            [
                "10.0.1.5".parse::<IpAddr>().unwrap(),
                "10.0.2.7".parse().unwrap()
            ],
            "sorted, without repeats"
        );
        assert_eq!(found.hidden, 2, "an empty row is as hidden as a NULL one");
    }

    #[test]
    fn the_parent_domain_is_the_host_without_its_first_label() {
        assert_eq!(
            parent_domain("db.c1.eu-west-1.rds.amazonaws.com"),
            Some("c1.eu-west-1.rds.amazonaws.com")
        );
        assert_eq!(parent_domain("db.cluster.test."), Some("cluster.test"));
        assert_eq!(parent_domain("db.local"), None, "a single-label parent");
        assert_eq!(parent_domain("localhost"), None);
        assert_eq!(parent_domain("10.0.0.1"), None);
        assert_eq!(parent_domain("[fd00::1]"), None);
    }

    #[test]
    fn a_grant_claims_discovery_as_its_source_says() {
        let mut grant = crate::replicas::tests::grant_in(&[]);
        assert!(claims(&mut grant), "no list and no say: discovered");
        assert_eq!(grant.replica_source, ReplicaSource::Discover);
        grant.replicas = vec![grant.primary.clone()];
        assert!(
            claims(&mut grant),
            "once claimed, a filled list stays claimed"
        );

        let mut listed = crate::replicas::tests::grant_in(&[None]);
        assert!(!claims(&mut listed), "a list given is taken as given");
        listed.replica_source = ReplicaSource::Explicit;
        listed.replicas.clear();
        assert!(!claims(&mut listed), "explicit, even empty");
    }

    fn discovery_with(
        tls_name: DiscoveredTlsName,
        port: Option<u16>,
    ) -> (
        Discovery,
        TcpUpstream,
        Arc<pgprox_core::clock::FakeClock>,
        Shutdown,
    ) {
        // One real root: a configuration over no roots at all cannot be built.
        let generated = rcgen::generate_simple_self_signed(vec!["ca.test".into()]).unwrap();
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        roots
            .add(tokio_rustls::rustls::pki_types::CertificateDer::from(
                generated.cert.der().to_vec(),
            ))
            .unwrap();
        let upstream =
            TcpUpstream::new(pgprox_tls::client_config(roots.clone()).unwrap()).with_roots(roots);
        let clock = Arc::new(pgprox_core::clock::FakeClock::new());
        let shutdown = Shutdown::new();
        let config = DiscoveryConfig {
            login_file: "unused".into(),
            tls_name,
            port,
            interval: Duration::from_millis(20),
            zones: vec![(
                pgprox_core::config::Subnet::parse("127.0.0.0/24").unwrap(),
                "az-a".to_owned(),
            )],
        };
        let discovery = Discovery::new(
            config,
            Login::parse("monitor:secret").unwrap(),
            upstream.clone(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            shutdown.clone(),
            pgprox_core::buf::BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
        );
        (discovery, upstream, clock, shutdown)
    }

    fn grant_on(primary: std::net::SocketAddr) -> Grant {
        let mut grant = crate::replicas::tests::grant_in(&[]);
        grant.primary.server = ServerId::new(primary.ip().to_string(), primary.port());
        grant
    }

    /// Asks until the generation moves past `from`, or gives up.
    async fn changed(discovery: &Discovery, from: u64) -> u64 {
        for _ in 0..200 {
            let now = discovery.generation();
            if now != from {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("discovery never changed its list");
    }

    #[tokio::test]
    async fn a_primary_s_streaming_standbys_become_the_tenant_s_replicas() {
        let primary = crate::fakepg::fake_postgres().await;
        crate::fakepg::set_standbys(
            primary,
            &[
                (Some("127.0.0.3"), Some("streaming")),
                (Some("10.9.0.2"), Some("streaming")),
                (Some("127.0.0.4"), Some("catchup")),
            ],
        );
        let (discovery, upstream, _clock, shutdown) =
            discovery_with(DiscoveredTlsName::Primary, None);
        let grant = grant_on(primary);

        let start = discovery.generation();
        assert!(
            discovery.replicas_for(&grant).is_empty(),
            "nothing is known before the first poll"
        );
        changed(&discovery, start).await;

        let replicas = discovery.replicas_for(&grant);
        let servers: Vec<&str> = replicas.iter().map(|r| r.server.as_str()).collect();
        let port = primary.port();
        assert_eq!(
            servers,
            [format!("10.9.0.2:{port}"), format!("127.0.0.3:{port}")],
            "sorted, on the primary's port, catching up left out"
        );
        assert_eq!(replicas[0].zone, None, "outside every subnet");
        assert_eq!(replicas[1].zone.as_deref(), Some("az-a"));
        assert_eq!(
            replicas[1].user, grant.primary.user,
            "the tenant's own login"
        );
        assert_eq!(replicas[1].database, grant.primary.database);
        assert!(matches!(
            upstream.identity(&replicas[1].server),
            Some(TlsIdentity::Named(name)) if name.as_ref() == primary.ip().to_string()
        ));
        // Discovery asked as its own login, once per poll, on one connection.
        assert!(
            crate::fakepg::statements_seen(primary)
                .iter()
                .any(|sql| sql == STANDBY_QUERY)
        );

        // A standby goes: the list follows, and its identity is forgotten.
        let before = discovery.generation();
        crate::fakepg::set_standbys(primary, &[(Some("127.0.0.3"), Some("streaming"))]);
        changed(&discovery, before).await;
        assert_eq!(discovery.replicas_for(&grant).len(), 1);
        assert!(upstream.identity(&replicas[0].server).is_none());

        // An unchanged answer is no change.
        let settled = discovery.generation();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(discovery.generation(), settled);
        shutdown.fire();
    }

    #[tokio::test]
    async fn one_loop_per_primary_however_many_grants_name_it() {
        let primary = crate::fakepg::fake_postgres().await;
        crate::fakepg::set_standbys(primary, &[(Some("127.0.0.5"), Some("streaming"))]);
        let (discovery, _upstream, _clock, shutdown) =
            discovery_with(DiscoveredTlsName::Primary, Some(6543));
        for _ in 0..50 {
            let _ = discovery.replicas_for(&grant_on(primary));
        }
        assert_eq!(discovery.lock().len(), 1);
        changed(&discovery, 1).await;
        assert_eq!(
            discovery.replicas_for(&grant_on(primary))[0]
                .server
                .as_str(),
            "127.0.0.5:6543",
            "the configured port"
        );
        shutdown.fire();
    }

    #[tokio::test]
    async fn a_primary_that_cannot_be_asked_keeps_the_last_list() {
        let primary = crate::fakepg::fake_postgres().await;
        crate::fakepg::set_standbys(primary, &[(Some("127.0.0.6"), Some("streaming"))]);
        let (discovery, _upstream, _clock, shutdown) =
            discovery_with(DiscoveredTlsName::Primary, None);
        let grant = grant_on(primary);
        let _ = discovery.replicas_for(&grant);
        let found = changed(&discovery, 1).await;

        // Hidden rows: the login lacks pg_monitor. Nothing is guessed, so the
        // streaming list is now empty and that is a change.
        crate::fakepg::set_standbys(primary, &[(None, None)]);
        changed(&discovery, found).await;
        assert!(discovery.replicas_for(&grant).is_empty());

        // A primary nobody can reach: no change, however long.
        let unreachable = grant_on("127.0.0.1:1".parse().unwrap());
        let _ = discovery.replicas_for(&unreachable);
        let settled = discovery.generation();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(discovery.generation(), settled);
        assert!(discovery.replicas_for(&unreachable).is_empty());
        shutdown.fire();
    }

    #[tokio::test]
    async fn a_domain_policy_verifies_under_the_primary_s_parent() {
        let (discovery, _upstream, _clock, shutdown) =
            discovery_with(DiscoveredTlsName::Domain, None);
        let mut grant = grant_on("127.0.0.1:1".parse().unwrap());
        grant.primary.server = ServerId::new("db.cluster.test", 1);
        let work = discovery.loop_for(&grant.primary);
        assert!(matches!(work.identity, TlsIdentity::UnderDomain(_)));

        // No parent to speak of: the primary's own name.
        grant.primary.server = ServerId::new("10.0.0.1", 1);
        let work = discovery.loop_for(&grant.primary);
        assert!(matches!(work.identity, TlsIdentity::Named(name) if &*name == "10.0.0.1"));
        shutdown.fire();
        assert!(format!("{discovery:?}").contains("Discovery"));
    }

    #[tokio::test]
    async fn a_quiet_cluster_whose_primary_answers_keeps_its_loop() {
        // Long-lived sessions read the list without asking again, so a
        // cluster no login has named for a while is still in use.
        let primary = crate::fakepg::fake_postgres().await;
        crate::fakepg::set_standbys(primary, &[(Some("127.0.0.8"), Some("streaming"))]);
        let (discovery, upstream, clock, shutdown) =
            discovery_with(DiscoveredTlsName::Primary, None);
        let grant = grant_on(primary);
        let _ = discovery.replicas_for(&grant);
        let found = changed(&discovery, 1).await;
        let server = discovery.replicas_for(&grant)[0].server.clone();
        clock.advance(UNUSED_GRACE * 2);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            discovery.lock().len(),
            1,
            "an answering primary lost its loop"
        );
        assert_eq!(discovery.generation(), found);
        assert!(upstream.identity(&server).is_some());
        shutdown.fire();
    }

    #[tokio::test]
    async fn a_cluster_gone_quiet_and_unreachable_stops_and_forgets() {
        let primary = crate::fakepg::fake_postgres().await;
        crate::fakepg::set_standbys(primary, &[(Some("127.0.0.7"), Some("streaming"))]);
        let (discovery, upstream, clock, shutdown) =
            discovery_with(DiscoveredTlsName::Primary, None);
        let grant = grant_on(primary);
        let _ = discovery.replicas_for(&grant);
        let found = changed(&discovery, 1).await;
        let server = discovery.replicas_for(&grant)[0].server.clone();
        assert!(upstream.identity(&server).is_some());

        // The primary stops answering: the list is kept, at first.
        crate::fakepg::fail_standbys(primary);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            discovery.generation(),
            found,
            "a failed poll dropped the list"
        );

        clock.advance(UNUSED_GRACE);
        for _ in 0..200 {
            if discovery.lock().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(discovery.lock().is_empty(), "the loop outlived its grace");
        assert!(upstream.identity(&server).is_none());
        assert!(
            discovery.generation() > found,
            "sessions were not told the list is gone"
        );
        shutdown.fire();
    }
}
