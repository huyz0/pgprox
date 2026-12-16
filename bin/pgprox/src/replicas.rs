//! The replicas a node is watching, and the loops that watch them.
//!
//! # Why this is keyed by the primary and the list together
//!
//! A grant names a primary and its replicas together, and the set is a
//! property of the database rather than of the client that happened to
//! present the grant. Two tenants on the same primary therefore share one
//! watch and one poll loop, which is what stops a thousand sessions becoming a
//! thousand `pg_last_wal_replay_lsn()` queries per second.
//!
//! The key is the primary **and the ordered replica list**, and the second half
//! is `M69.0`. It was the primary alone, so the first grant to name a primary
//! fixed its replica set for the life of the process: `watch_for` returned the
//! existing watch and discarded the new grant's list. A replica added later was
//! never polled and never routed to, and a set that came back in a different
//! order was worse than that.
//!
//! `RouteTarget::Replica` is an index. The eligibility check reads slot `i` of
//! the watch and [`backend_for`] resolves `i` against the session's own grant,
//! so the two agree only while both lists are the same. The proto is explicit
//! that they need not be: *"Read replicas, in no particular order."* Under a
//! reordering, the router would clear a read against one host's replay position
//! and then send it to another. Keying on the list makes a changed list a
//! different watch, so the pair a session holds is always one generation.
//!
//! # The watch is created by the first grant that names it
//!
//! Nothing in the configuration document lists replicas: they arrive from the
//! sidecar with the credentials to reach them. So the set is learned, and the
//! poll loop for it starts the first time a session presents one.
//!
//! # A replica nobody has polled yet is not eligible
//!
//! `Replicas::new` starts every entry unhealthy, and a session routing before
//! the first poll completes therefore goes to the primary. That is the safe
//! direction and it is why the watch is registered before its loop is spawned
//! rather than after.
//!
//! # Generations are evicted, or keying on the list would be a leak
//!
//! One key per primary was self-limiting. One key per list is not: every
//! topology change adds a generation that nothing would ever remove, and its
//! poll loop would go on querying hosts no session can reach. So a watch that
//! no session holds and that no grant has asked for in `WATCH_GRACE` is
//! dropped, and its loop notices and stops.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use pgprox_core::auth::{Backend, Grant};
use pgprox_core::clock::Clock;
use pgprox_core::ids::ServerId;
use pgprox_core::route::{ReadSpread, stable_hash};
use pgprox_route::poller::ReplicaWatch;
use pgprox_route::replica::ReplicaConfig;
use pgprox_session::probe::SqlReplicaProbe;

use crate::dial::TcpUpstream;
use crate::run::Shutdown;

/// How often each replica is asked where it has got to.
///
/// A quarter second: the freshness window in `ReplicaConfig` is what decides
/// when a reading goes stale, and polling must be comfortably inside it or a
/// healthy replica drops out between polls.
pub const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// How long an unused generation is kept before it is dropped.
///
/// Long enough that a primary whose sessions all reconnect at once does not
/// rebuild its watch from cold and route to the primary for a poll interval
/// while it warms. Short enough that a topology that changes every few minutes
/// does not accumulate loops. It is not a correctness bound in either
/// direction: a watch rebuilt too eagerly starts unhealthy, which routes to the
/// primary, and one kept too long is only a query nobody reads.
const WATCH_GRACE: Duration = Duration::from_secs(60);

/// One generation of one primary's replica set.
///
/// The list is part of the key rather than of the value, so a grant naming a
/// different list cannot find this entry. See the module docs.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct WatchKey {
    primary: ServerId,
    replicas: Box<[ServerId]>,
    /// Each replica's zone, which decides the watch's preference: two grants
    /// placing the same servers differently get their own. ADR 0043.
    zones: Box<[Option<Arc<str>>]>,
}

impl WatchKey {
    /// The key a grant asks for.
    fn of(grant: &Grant) -> Self {
        Self {
            primary: grant.primary.server.clone(),
            replicas: grant
                .replicas
                .iter()
                .map(|replica| replica.server.clone())
                .collect(),
            zones: grant
                .replicas
                .iter()
                .map(|replica| replica.zone.clone())
                .collect(),
        }
    }
}

/// A watch and when a grant last asked for it.
struct Watched {
    watch: Arc<ReplicaWatch>,
    last_used: Instant,
}

#[derive(Default)]
struct Endpoint {
    probes: u32,
    primaries: HashMap<ServerId, u32>,
}

#[derive(Default)]
struct Watches {
    sets: HashMap<WatchKey, Watched>,
    endpoints: HashMap<ServerId, Endpoint>,
    last_reap: Option<Instant>,
}

/// Every replica set this node has been told about.
pub struct ReplicaSets {
    watches: Mutex<Watches>,
    topology: tokio::sync::watch::Sender<()>,
    upstream: TcpUpstream,
    clock: Arc<dyn Clock>,
    shutdown: Shutdown,
    /// The node's buffer slab, which a probe's connection borrows from like
    /// any other.
    slab: Arc<pgprox_core::buf::BufferSlab>,
    /// `max_replica_lag`, in WAL bytes behind the primary. ADR 0036.
    max_lag: Option<u64>,
    /// Where each primary's WAL stands, which the ceiling measures against.
    primaries: Option<Arc<crate::primary_watch::PrimaryWatches>>,
    /// `read_spread`: how each watch's reads are spread. ADR 0042.
    spread: ReadSpread,
    /// This node's zone, which reads prefer. ADR 0043.
    zone: Option<Arc<str>>,
    /// Replica discovery, when the document turns it on. ADR 0043.
    discovery: Option<crate::discovery::Discovery>,
}

impl std::fmt::Debug for ReplicaSets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplicaSets")
            .field("sets", &self.lock().sets.len())
            .finish_non_exhaustive()
    }
}

impl ReplicaSets {
    /// A registry that has been told about nothing yet.
    #[must_use]
    pub fn new(
        upstream: TcpUpstream,
        clock: Arc<dyn Clock>,
        shutdown: Shutdown,
        slab: Arc<pgprox_core::buf::BufferSlab>,
    ) -> Self {
        Self {
            watches: Mutex::default(),
            topology: tokio::sync::watch::Sender::new(()),
            slab,
            upstream,
            clock,
            shutdown,
            max_lag: None,
            primaries: None,
            spread: ReadSpread::RoundRobin,
            zone: None,
            discovery: None,
        }
    }

    /// Discovers replicas for every grant that asks for it. ADR 0043.
    #[must_use]
    pub fn with_discovery(mut self, discovery: Option<crate::discovery::Discovery>) -> Self {
        self.discovery = discovery;
        self
    }

    /// Fills `grant`'s replicas from discovery when its source says to, at
    /// login. With discovery off, or before the first poll of its primary
    /// has answered, that is no replicas: reads go to the primary rather
    /// than to a list the resolver said not to use. ADR 0043.
    pub fn discover(&self, grant: &mut Grant) {
        if crate::discovery::claims(grant) {
            grant.replicas = self
                .discovery
                .as_ref()
                .map(|discovery| discovery.replicas_for(grant))
                .unwrap_or_default();
        }
    }

    /// The replicas a discovering session should move to, when discovery's
    /// list for its primary changed since `seen`, which this updates. Cheap
    /// when nothing changed anywhere: one atomic load. ADR 0043.
    #[must_use]
    pub fn rediscover(&self, grant: &Grant, seen: &mut u64) -> Option<Vec<Backend>> {
        if grant.replica_source != pgprox_core::auth::ReplicaSource::Discover {
            return None;
        }
        let discovery = self.discovery.as_ref()?;
        let generation = discovery.generation();
        if generation == *seen {
            return None;
        }
        *seen = generation;
        let fresh = discovery.replicas_for(grant);
        let same = fresh.len() == grant.replicas.len()
            && fresh
                .iter()
                .zip(&grant.replicas)
                .all(|(new, old)| new.server == old.server && new.zone == old.zone);
        (!same).then_some(fresh)
    }

    /// Prefers replicas in `zone`, this node's own, for every watch made
    /// from here on. ADR 0043.
    #[must_use]
    pub fn with_zone(mut self, zone: Option<Arc<str>>) -> Self {
        self.zone = zone;
        self
    }

    /// Which of `replicas` are in this node's zone, or [`None`] when no
    /// zone preference applies to them.
    fn near(&self, replicas: &[Backend]) -> Option<Vec<bool>> {
        let zone = self.zone.as_deref()?;
        let near: Vec<bool> = replicas
            .iter()
            .map(|replica| replica.zone.as_deref() == Some(zone))
            .collect();
        near.contains(&true).then_some(near)
    }

    /// Spreads every watch's reads this way, rather than round robin. A
    /// node-wide choice, made once, so every session on a database and every
    /// node agree. ADR 0042.
    #[must_use]
    pub const fn with_spread(mut self, spread: ReadSpread) -> Self {
        self.spread = spread;
        self
    }

    /// How reads are spread across every watch's replicas.
    #[must_use]
    pub const fn spread(&self) -> ReadSpread {
        self.spread
    }

    /// Takes replicas more than `max_lag` WAL bytes behind their primary out
    /// of service, measured against the position `primaries` reads. `None`
    /// is no ceiling. ADR 0036.
    ///
    /// The primaries are passed in even with no ceiling, so the lag reading
    /// they feed is there for whatever comes to need it.
    #[must_use]
    pub fn with_lag_ceiling(
        mut self,
        max_lag: Option<u64>,
        primaries: Arc<crate::primary_watch::PrimaryWatches>,
    ) -> Self {
        self.max_lag = max_lag;
        self.primaries = Some(primaries);
        self
    }

    /// How many sets are being watched.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().sets.len()
    }

    /// Whether none are.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().sets.is_empty()
    }

    /// The watch for this grant's replicas, starting its poll loop if this is
    /// the first grant to name them.
    ///
    /// Returns `None` for a grant with no replicas, which is most of them: a
    /// tenant with one database has nothing to route to.
    pub fn watch_for(&self, grant: &Grant) -> Option<Arc<ReplicaWatch>> {
        if grant.replicas.is_empty() {
            return None;
        }

        let key = WatchKey::of(grant);
        let now = self.clock.now();
        let mut watches = self.lock();

        if let Some(existing) = watches.sets.get_mut(&key) {
            existing.last_used = now;
            return Some(Arc::clone(&existing.watch));
        }

        // Each replica named by its address, so a database ranks a replica the
        // same way on every node and in every generation of the list, and a
        // replica added or removed moves only the databases it wins or loses.
        // ADR 0042.
        let seeds = grant
            .replicas
            .iter()
            .map(|replica| stable_hash(replica.server.as_str().as_bytes()))
            .collect();
        let near = self.near(&grant.replicas);
        let zoned = near.is_some();
        let tracker = pgprox_route::replica::Replicas::with_seeds(
            seeds,
            ReplicaConfig {
                max_lag: self.max_lag,
                spread: self.spread,
                ..ReplicaConfig::default()
            },
        )
        .with_near(near.unwrap_or_default());
        let watch = ReplicaWatch::over(tracker, Arc::clone(&self.clock));
        Self::evict_unused(&mut watches, now);
        for server in &key.replicas {
            let endpoint = watches.endpoints.entry(server.clone()).or_default();
            endpoint.probes += 1;
            *endpoint.primaries.entry(key.primary.clone()).or_default() += 1;
        }
        watches.sets.insert(
            key,
            Watched {
                watch: Arc::clone(&watch),
                last_used: now,
            },
        );
        // Registered before the loop starts, so a session that routes in
        // between reads a watch where nothing is eligible yet and goes to the
        // primary.
        drop(watches);
        self.topology.send_replace(());

        tokio::spawn(poll(
            // Weak, so the map's own reference is the one that decides whether
            // this generation is still wanted. A loop holding a strong one
            // would keep every generation it ever polled alive and make the
            // eviction below unable to fire.
            Arc::downgrade(&watch),
            Arc::new({
                let probe = SqlReplicaProbe::new(
                    self.upstream.clone(),
                    grant.replicas.clone(),
                    Arc::clone(&self.slab),
                );
                // The transaction count only matters where a zone is
                // preferred, and summing it is not free on a server with
                // thousands of databases. ADR 0043.
                if zoned { probe.with_load() } else { probe }
            }),
            self.primaries
                .clone()
                .map(|primaries| (primaries, grant.primary.server.clone())),
            self.shutdown.clone(),
        ));
        Some(watch)
    }

    pub(crate) fn topology_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.topology.subscribe()
    }

    /// The primary a server is a replica of, as some live grant named it.
    ///
    /// Exists so the quota loop can give a replica the cap of the primary it
    /// replicates. Nothing in the configuration document lists replicas, so
    /// without this a replica has no declared cap and no way to acquire one.
    ///
    /// Ambiguity resolves to nothing. A host that appears under two primaries
    /// is not a replica of either in any sense this can act on, and inheriting
    /// one of the two caps arbitrarily would be a cap chosen by iteration
    /// order.
    #[must_use]
    pub fn primary_of(&self, server: &ServerId) -> Option<ServerId> {
        let watches = self.lock();
        let endpoint = watches.endpoints.get(server)?;
        if endpoint.primaries.len() == 1 {
            endpoint.primaries.keys().next().cloned()
        } else {
            None
        }
    }

    /// How many connections the replica pollers hold to `server`.
    ///
    /// One per place it appears in a live generation's list, because each
    /// generation's probe holds its own connection per index (see
    /// [`SqlReplicaProbe`]). Counted from the map rather than the sockets, for
    /// the reason `PrimaryWatches::probes_to` gives: a probe reopens within a
    /// poll, and the slot has to stay reserved in between. One undercount is
    /// left: an evicted generation leaves the map at once, but its loop only
    /// notices at its next poll, so its connections outlive the count by up
    /// to a poll interval and one query. `M109.6`.
    #[must_use]
    pub fn probes_to(&self, server: &ServerId) -> u32 {
        self.lock()
            .endpoints
            .get(server)
            .map_or(0, |entry| entry.probes)
    }

    pub(crate) fn reap_unused(&self) {
        Self::evict_unused(&mut self.lock(), self.clock.now());
    }

    /// Drops generations no session holds and no grant has asked for lately.
    ///
    /// Both conditions, not either. A session keeps its watch for its whole
    /// life and may sit idle far longer than the grace period, so the strong
    /// count is what says whether anybody would notice; the timestamp only
    /// stops a set from being rebuilt from cold between two sessions that
    /// arrive back to back.
    fn evict_unused(watches: &mut Watches, now: Instant) {
        if watches
            .last_reap
            .is_some_and(|last| now.duration_since(last) < POLL_INTERVAL)
        {
            return;
        }
        watches.last_reap = Some(now);
        watches.sets.retain(|key, watched| {
            if Arc::strong_count(&watched.watch) > 1
                || now.duration_since(watched.last_used) < WATCH_GRACE
            {
                return true;
            }
            for server in &key.replicas {
                watches
                    .endpoints
                    .entry(server.clone())
                    .and_modify(|endpoint| {
                        endpoint.probes -= 1;
                        if let Some(probes) = endpoint.primaries.get_mut(&key.primary) {
                            *probes -= 1;
                            if *probes == 0 {
                                endpoint.primaries.remove(&key.primary);
                            }
                        }
                    });
                if watches
                    .endpoints
                    .get(server)
                    .is_some_and(|endpoint| endpoint.probes == 0)
                {
                    watches.endpoints.remove(server);
                }
            }
            false
        });
    }

    fn lock(&self) -> MutexGuard<'_, Watches> {
        self.watches.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Polls one replica set until the node stops or the set is superseded.
///
/// A failed probe is a stale reading with an age rather than a silent zero:
/// `ReplicaWatch::poll_once` records the failure, and a replica whose reading
/// has aged out stops being eligible on its own.
///
/// The watch is held weakly and the loop ends when it can no longer be
/// upgraded, which is how a generation dropped by `evict_unused` stops
/// querying. Upgrading per tick rather than holding a strong reference across
/// the await is the whole mechanism: a strong one would mean no generation is
/// ever evictable and the map would grow with every topology change.
async fn poll(
    watch: Weak<ReplicaWatch>,
    probe: Arc<SqlReplicaProbe<TcpUpstream>>,
    primary: Option<(Arc<crate::primary_watch::PrimaryWatches>, ServerId)>,
    shutdown: Shutdown,
) {
    let mut ticks = tokio::time::interval(POLL_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = shutdown.waited() => return,
            _ = ticks.tick() => {}
        }
        let Some(watch) = watch.upgrade() else { return };
        // The primary's watch polls on its own schedule, so the two readings
        // are up to an interval apart; `ReplicaConfig::max_lag` says what
        // that costs. ADR 0036.
        if let Some((primaries, server)) = &primary {
            watch.observe_primary(primaries.position(&measured_against(primaries, server)));
        }
        tokio::select! {
            () = shutdown.waited() => return,
            _ = watch.poll_once(&probe) => {}
        }
    }
}

/// The primary a set's lag is measured against: the one its grant named, or
/// the one a topology refresh has since moved that grant's sessions to.
///
/// A session keeps its grant, and so its watch, for its whole life. Measuring
/// against the grant's own primary after a failover would compare with a
/// demoted server that has no position, and with a ceiling set the set would
/// serve nobody until every session had reconnected. ADR 0036.
fn measured_against(
    primaries: &crate::primary_watch::PrimaryWatches,
    original: &ServerId,
) -> ServerId {
    primaries
        .current_server(original)
        .unwrap_or_else(|| original.clone())
}

/// Which backend a routing decision names.
///
/// A `RouteTarget` is an index into the grant's replica list, and the pool is
/// keyed by backend. This is the one place the two meet, so a replica index
/// that does not exist resolves to the primary rather than to a panic.
///
/// Owned rather than borrowed, since `M72.0`: the primary case may answer with
/// a refreshed backend `primaries` holds rather than with the grant's own, and
/// the two live in different places. `grant.primary` is checked first only in
/// the sense that `primaries` is asked about *it* — the lookup key is always
/// the grant's own primary, because that is the server every session's
/// `PrimaryWatches` entry was started against, whatever it currently maps to.
#[must_use]
pub fn backend_for<'a>(
    grant: &'a Grant,
    target: pgprox_core::route::RouteTarget,
    primaries: &crate::primary_watch::PrimaryWatches,
) -> std::borrow::Cow<'a, Backend> {
    use std::borrow::Cow;

    // Borrowed from the grant unless a topology refresh replaced it. `M102.5`:
    // this cloned a `Backend` on every acquire, and its password is a
    // `String`, so every transaction allocated and freed a copy of a
    // credential it never read.
    match target {
        pgprox_core::route::RouteTarget::Replica(index) => grant
            .replicas
            .get(index)
            .map_or_else(|| primary_or_override(grant, primaries), Cow::Borrowed),
        _ => primary_or_override(grant, primaries),
    }
}

/// The grant's primary, or the backend a topology refresh replaced it with.
fn primary_or_override<'a>(
    grant: &'a Grant,
    primaries: &crate::primary_watch::PrimaryWatches,
) -> std::borrow::Cow<'a, Backend> {
    primaries.current_backend(&grant.primary.server).map_or(
        std::borrow::Cow::Borrowed(&grant.primary),
        std::borrow::Cow::Owned,
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
pub(crate) mod tests {
    //! `M90.6`. ADR 0009 and `plan.md` both described `replica_poll_interval`
    //! as a configured setting with a stated default, and both described a
    //! `max_replica_lag` bounded-staleness opt-in for replica routing.
    //! Neither is true: the interval is `POLL_INTERVAL`, a constant with no
    //! config field behind it, and the opt-in mode does not exist anywhere in
    //! `pgprox-route`. These `include_str!` the two documents so the
    //! overclaim cannot come back silently, the same mechanism `M88.15` used
    //! for `pgprox-config`'s "three providers" claim.

    const ADR_0009: &str = include_str!(
        "../../../docs/internal/product/decisions/0009-replica-routing-with-lsn-watermarks.md"
    );
    const PLAN_MD: &str = include_str!("../../../docs/internal/product/plan.md");

    #[test]
    fn neither_document_calls_the_poll_interval_configured() {
        for (name, doc) in [("ADR 0009", ADR_0009), ("plan.md", PLAN_MD)] {
            assert!(
                !doc.contains("replica_poll_interval` (default"),
                "{name} still describes replica_poll_interval as a configured \
                 setting with a default; it is POLL_INTERVAL, a constant"
            );
        }
    }

    #[test]
    fn adr_0009_records_that_bounded_staleness_routing_is_not_built() {
        assert!(
            ADR_0009.contains("## Outstanding"),
            "ADR 0009 should record that its max_replica_lag opt-in was never \
             implemented"
        );
    }

    #[test]
    fn adr_0009_names_the_watermark_query_the_code_actually_runs() {
        // `M90.15`. The Decision section named `pg_current_wal_lsn()`, the
        // function the code deliberately did not choose — `probe.rs`'s own
        // comment explains why the insert position is the conservative one.
        // Tied to the real constant, not a second copy of the string, so the
        // two cannot drift apart again without one of them turning red.
        assert!(
            ADR_0009.contains(pgprox_session::probe::PRIMARY_LSN_QUERY),
            "ADR 0009 should name the exact query {} runs, not a different one",
            pgprox_session::probe::PRIMARY_LSN_QUERY
        );
    }

    /// A slab for a test wire. Small on purpose: the bound is what makes an
    /// exhausted slab reachable in a test at all.
    fn test_slab() -> std::sync::Arc<pgprox_core::buf::BufferSlab> {
        pgprox_core::buf::BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8)
    }
    use super::*;
    use pgprox_core::auth::{ClaimSet, PoolHints, TlsMode};
    use pgprox_core::clock::FakeClock;
    use pgprox_core::ids::TenantId;
    use pgprox_core::route::RouteTarget;
    use pgprox_core::secret::SecretString;

    fn backend(host: &str) -> Backend {
        Backend {
            zone: None,
            server: ServerId::new(host, 5432),
            database: "acme".into(),
            user: "acme_app".into(),
            password: SecretString::new("hunter2"),
            tls: TlsMode::Disabled,
        }
    }

    fn grant(replicas: usize) -> Grant {
        Grant {
            replica_source: pgprox_core::auth::ReplicaSource::default(),
            shadow: None,
            tenant: TenantId::new("acme"),
            primary: backend("db-1"),
            replicas: (0..replicas)
                .map(|n| backend(&format!("db-r{n}")))
                .collect(),
            pool: PoolHints::default(),
            ttl: Duration::from_secs(60),
            claims: ClaimSet::default(),
        }
    }

    fn sets() -> ReplicaSets {
        sets_with_clock().0
    }

    /// A registry and the clock it reads, for the tests about eviction.
    fn sets_with_clock() -> (ReplicaSets, Arc<FakeClock>) {
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let clock = Arc::new(FakeClock::new());
        (
            ReplicaSets::new(
                TcpUpstream::new(tls),
                Arc::clone(&clock) as Arc<dyn Clock>,
                Shutdown::new(),
                test_slab(),
            ),
            clock,
        )
    }

    /// A grant naming exactly these replica hosts, in this order.
    fn grant_with(hosts: &[&str]) -> Grant {
        Grant {
            replicas: hosts.iter().map(|host| backend(host)).collect(),
            ..grant(0)
        }
    }

    /// A grant naming a specific primary and replica hosts.
    fn grant_from(primary: &str, replicas: &[&str]) -> Grant {
        Grant {
            primary: backend(primary),
            replicas: replicas.iter().map(|host| backend(host)).collect(),
            ..grant(0)
        }
    }

    /// A grant whose replicas are in these zones, `None` for unknown.
    pub(crate) fn grant_in(zones: &[Option<&str>]) -> Grant {
        Grant {
            replicas: zones
                .iter()
                .enumerate()
                .map(|(n, zone)| Backend {
                    zone: zone.map(Arc::from),
                    ..backend(&format!("db-z{n}"))
                })
                .collect(),
            ..grant(0)
        }
    }

    #[test]
    fn without_discovery_a_discovering_grant_has_no_replicas() {
        // ADR 0043: a resolver that said `Discover` said not to trust its
        // list, so a node not running discovery reads from the primary.
        let sets = sets();
        let mut told = grant(2);
        told.replica_source = pgprox_core::auth::ReplicaSource::Discover;
        sets.discover(&mut told);
        assert!(told.replicas.is_empty());

        let mut listed = grant(2);
        sets.discover(&mut listed);
        assert_eq!(listed.replicas.len(), 2, "a list given is taken as given");

        let mut seen = 0;
        assert!(sets.rediscover(&told, &mut seen).is_none(), "no discovery");
        assert!(
            sets.rediscover(&listed, &mut seen).is_none(),
            "not discovering"
        );
        assert_eq!(seen, 0);
    }

    #[tokio::test]
    async fn a_node_with_a_zone_prefers_the_replicas_in_it() {
        let sets = sets().with_zone(Some(Arc::from("az-a")));
        let watch = sets
            .watch_for(&grant_in(&[Some("az-b"), Some("az-a"), None]))
            .unwrap();
        assert!(watch.with_replicas(pgprox_route::replica::Replicas::prefers_zone));
        let mut states = Vec::new();
        watch.with_replicas(|replicas| {
            replicas.fill_states_for(&mut states, std::time::Instant::now(), 0);
        });
        let ranks: Vec<u8> = states.iter().map(|state| state.rank).collect();
        assert_eq!(ranks, [1, 0, 1]);
    }

    #[tokio::test]
    async fn no_zone_on_the_node_or_none_in_it_is_no_preference() {
        let zoned = grant_in(&[Some("az-b"), Some("az-a")]);
        let watch = sets().watch_for(&zoned).unwrap();
        assert!(!watch.with_replicas(pgprox_route::replica::Replicas::prefers_zone));
        let elsewhere = sets()
            .with_zone(Some(Arc::from("az-c")))
            .watch_for(&zoned)
            .unwrap();
        assert!(!elsewhere.with_replicas(pgprox_route::replica::Replicas::prefers_zone));
    }

    #[test]
    fn an_empty_set_registry_counts_zero_and_says_so() {
        // `M17.4`. `len` returning 1 and `is_empty` returning true both
        // survived: nothing asked either question of an empty registry, and a
        // registry that always claims to hold one set would start a poll loop
        // for replicas nobody configured.
        let sets = sets();
        assert_eq!(sets.len(), 0);
        assert!(sets.is_empty());

        // And `Debug` says how many rather than returning nothing, which is
        // what an operator reading a panic message needs.
        let rendered = format!("{sets:?}");
        assert!(
            rendered.contains("ReplicaSets"),
            "the debug output names nothing: {rendered}"
        );
    }

    #[tokio::test]
    async fn a_grant_with_no_replicas_gets_no_watch() {
        // Which is most grants. A watch with nothing in it would still cost a
        // poll loop.
        let sets = sets();
        assert!(sets.watch_for(&grant(0)).is_none());
        assert!(sets.is_empty());
    }

    #[tokio::test]
    async fn two_tenants_on_one_primary_share_one_watch() {
        // Otherwise a thousand sessions become a thousand
        // pg_last_wal_replay_lsn() queries a second, which is a login storm
        // the database sees as an incident.
        let sets = sets();
        let first = sets.watch_for(&grant(2)).unwrap();
        let second = sets
            .watch_for(&Grant {
                shadow: None,
                tenant: TenantId::new("globex"),
                ..grant(2)
            })
            .unwrap();

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(sets.len(), 1);
        // `M17.4`: `is_empty` returning true survived, because the two tests
        // that call it both hold an empty registry. A registry that always
        // claims to be empty reports no replica polling on a node doing it.
        assert!(!sets.is_empty());
    }

    #[tokio::test]
    async fn a_reordered_replica_list_is_a_different_watch() {
        // The correctness case, and the reason the list is in the key at all.
        // `RouteTarget::Replica` is an index: the eligibility check reads slot
        // `i` of the watch and `backend_for` resolves `i` against the session's
        // grant. Sharing one watch across two orderings would clear a read
        // against one host's replay position and then send it to another. The
        // proto says the order means nothing, so this is a shape the sidecar is
        // allowed to produce.
        let sets = sets();
        let forward = sets.watch_for(&grant_with(&["db-r0", "db-r1"])).unwrap();
        let reversed = sets.watch_for(&grant_with(&["db-r1", "db-r0"])).unwrap();

        assert!(
            !Arc::ptr_eq(&forward, &reversed),
            "two orderings of one replica set shared a watch, so an index means two hosts"
        );
        assert_eq!(sets.len(), 2);
    }

    #[tokio::test]
    async fn a_replica_added_later_is_watched_rather_than_ignored() {
        // Until `M69.0` the first grant fixed the set for the life of the
        // process, so this returned the two-slot watch and the third replica
        // was never polled and never routed to.
        let sets = sets();
        let two = sets.watch_for(&grant(2)).unwrap();
        let three = sets.watch_for(&grant(3)).unwrap();

        assert!(!Arc::ptr_eq(&two, &three));
        assert_eq!(two.len(), 2);
        assert_eq!(
            three.len(),
            3,
            "the new replica has no slot to be polled in"
        );
    }

    #[tokio::test]
    async fn a_replica_holds_one_probe_connection_per_generation_that_lists_it() {
        // `M109.6`. Each generation's probe keeps its own connection per
        // index, so a replica in two live generations holds two, and the
        // quota loop has to leave both slots out of its pools' share.
        let sets = sets();
        let r0 = ServerId::new("db-r0", 5432);
        assert_eq!(sets.probes_to(&r0), 0);

        sets.watch_for(&grant_from("db-1", &["db-r0", "db-r1"]));
        assert_eq!(sets.probes_to(&r0), 1);

        // Two tenants on the same set share one generation and one probe.
        sets.watch_for(&grant_from("db-1", &["db-r0", "db-r1"]));
        assert_eq!(sets.probes_to(&r0), 1);

        // A reordered list is a second generation with its own connections.
        sets.watch_for(&grant_from("db-1", &["db-r1", "db-r0"]));
        assert_eq!(sets.probes_to(&r0), 2);
        assert_eq!(sets.probes_to(&ServerId::new("db-r1", 5432)), 2);

        // The primary is not polled by this registry, and a host nobody
        // lists holds nothing.
        assert_eq!(sets.probes_to(&ServerId::new("db-1", 5432)), 0);
        assert_eq!(sets.probes_to(&ServerId::new("db-r9", 5432)), 0);
    }

    #[tokio::test]
    async fn primary_of_answers_none_for_a_host_nobody_watches() {
        let sets = sets();
        sets.watch_for(&grant_from("db-1", &["db-r0"]));
        assert_eq!(sets.primary_of(&ServerId::new("db-r9", 5432)), None);
    }

    #[tokio::test]
    async fn primary_of_finds_the_one_primary_a_replica_belongs_to() {
        let sets = sets();
        sets.watch_for(&grant_from("db-1", &["db-r0"]));
        assert_eq!(
            sets.primary_of(&ServerId::new("db-r0", 5432)),
            Some(ServerId::new("db-1", 5432))
        );
    }

    #[tokio::test]
    async fn primary_of_is_not_confused_by_a_replica_seen_in_two_generations_of_the_same_primary() {
        // Two different `WatchKey`s (the replica lists differ), same primary,
        // both naming `db-r0`. Not ambiguous: every sighting agrees, and the
        // guard's job is to notice disagreement, not repetition.
        let sets = sets();
        sets.watch_for(&grant_from("db-1", &["db-r0"]));
        sets.watch_for(&grant_from("db-1", &["db-r0", "db-r1"]));

        assert_eq!(
            sets.primary_of(&ServerId::new("db-r0", 5432)),
            Some(ServerId::new("db-1", 5432)),
            "two generations agreeing on the primary were read as a conflict"
        );
    }

    #[tokio::test]
    async fn primary_of_refuses_to_guess_between_two_disagreeing_primaries() {
        // The actual ambiguity: the same host named as a replica of two
        // different primaries. Nothing here can act on that, so it answers
        // "unknown" rather than picking one.
        let sets = sets();
        sets.watch_for(&grant_from("db-1", &["db-r0"]));
        sets.watch_for(&grant_from("db-2", &["db-r0"]));

        assert_eq!(sets.primary_of(&ServerId::new("db-r0", 5432)), None);
    }

    #[tokio::test]
    async fn a_generation_a_session_still_holds_outlives_the_grace_period() {
        // A session keeps its watch for its whole life and may be idle for
        // hours. Evicting on age alone would take the set out from under it and
        // route its reads to the primary until something rebuilt the watch.
        let (sets, clock) = sets_with_clock();
        let held = sets.watch_for(&grant(2)).unwrap();

        clock.advance(WATCH_GRACE * 2);
        let other = sets.watch_for(&grant(3)).unwrap();

        assert_eq!(sets.len(), 2, "a generation in use was evicted");
        drop(held);
        drop(other);
    }

    #[tokio::test]
    async fn a_generation_nobody_holds_is_dropped_once_it_is_old() {
        // The other half. Keying on the list means a topology that changes
        // every few minutes mints a generation every few minutes, and without
        // this each one keeps a poll loop querying hosts no session can reach.
        let (sets, clock) = sets_with_clock();
        drop(sets.watch_for(&grant(2)).unwrap());
        assert_eq!(sets.len(), 1);

        // Not yet: inside the grace period, a set that is briefly unused is
        // kept so back-to-back sessions do not rebuild it from cold.
        clock.advance(WATCH_GRACE / 2);
        let kept = sets.watch_for(&grant(2)).unwrap();
        assert_eq!(sets.len(), 1);
        assert_eq!(kept.len(), 2);
        drop(kept);

        clock.advance(WATCH_GRACE * 2);
        drop(sets.watch_for(&grant(3)).unwrap());
        assert_eq!(sets.len(), 1, "the stale generation was not dropped");
    }

    #[tokio::test]
    async fn warm_lookup_leaves_retirement_to_maintenance_and_updates_endpoint_counts() {
        let (sets, clock) = sets_with_clock();
        let a = grant_from("db-1", &["db-r0"]);
        let b = grant_from("db-2", &["db-r1"]);
        drop(sets.watch_for(&a));
        let warm = sets.watch_for(&b).unwrap();

        clock.advance(WATCH_GRACE);
        assert!(Arc::ptr_eq(&warm, &sets.watch_for(&b).unwrap()));
        assert_eq!(sets.len(), 2);
        sets.reap_unused();
        assert_eq!(sets.len(), 1);
        assert_eq!(sets.probes_to(&ServerId::new("db-r0", 5432)), 0);
        assert_eq!(sets.probes_to(&ServerId::new("db-r1", 5432)), 1);
    }

    #[tokio::test]
    async fn the_grace_period_is_exclusive_at_its_own_boundary() {
        // `evict_unused` guards on `now.duration_since(last_used) < WATCH_GRACE`.
        // The other two tests advance by half and by double, neither of which
        // can tell `<` apart from `<=` or `==`. `FakeClock` makes the boundary
        // itself reachable, unlike a real clock: the offset is arithmetic, so
        // advancing by exactly `WATCH_GRACE` produces a duration equal to it
        // on the nanosecond, not almost equal to it.
        let (sets, clock) = sets_with_clock();
        drop(sets.watch_for(&grant(2)).unwrap());
        assert_eq!(sets.len(), 1);

        clock.advance(WATCH_GRACE);
        drop(sets.watch_for(&grant(3)).unwrap());
        assert_eq!(
            sets.len(),
            1,
            "a generation exactly WATCH_GRACE old was kept rather than dropped"
        );
    }

    #[tokio::test]
    async fn a_replica_nobody_has_polled_is_not_eligible() {
        // The safe direction, and why the watch is registered before its loop
        // starts rather than after.
        let sets = sets();
        let watch = sets.watch_for(&grant(2)).unwrap();

        assert_eq!(watch.len(), 2);
        assert!(
            watch.states().iter().all(|state| !state.healthy),
            "a replica was eligible before anything had asked it anything"
        );
    }

    /// A registry that has no override for anything, so `backend_for` always
    /// falls back to the grant's own primary.
    fn no_overrides() -> crate::primary_watch::PrimaryWatches {
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        crate::primary_watch::PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            test_slab(),
            None,
            None,
        )
    }

    #[test]
    fn a_replica_index_the_grant_does_not_have_resolves_to_the_primary() {
        // The two sides of this were built by different milestones against
        // different types. The primary is the answer that cannot be wrong.
        let grant = grant(1);
        let primaries = no_overrides();

        assert_eq!(
            backend_for(&grant, RouteTarget::Replica(0), &primaries).server,
            ServerId::new("db-r0", 5432)
        );
        assert_eq!(
            backend_for(&grant, RouteTarget::Replica(7), &primaries).server,
            ServerId::new("db-1", 5432)
        );
        assert_eq!(
            backend_for(&grant, RouteTarget::Primary, &primaries).server,
            ServerId::new("db-1", 5432)
        );
    }

    #[test]
    fn lag_is_measured_against_the_primary_a_failover_moved_sessions_to() {
        // ADR 0036. A session keeps its grant for life, so after a failover
        // its watch still names the old primary; the ceiling must compare
        // with the new one, or a set with a ceiling serves nobody.
        let primaries = no_overrides();
        let old = ServerId::new("db-1", 5432);
        assert_eq!(measured_against(&primaries, &old), old);
        primaries.override_for_test(old.clone(), backend("db-2"));
        assert_eq!(
            measured_against(&primaries, &old),
            ServerId::new("db-2", 5432)
        );
    }

    #[tokio::test]
    async fn a_set_with_a_ceiling_builds_watches_that_need_the_primary_s_position() {
        let primaries = Arc::new(no_overrides());
        let sets = sets().with_lag_ceiling(Some(1_000), Arc::clone(&primaries));
        let watch = sets.watch_for(&grant(1)).unwrap();
        // Nothing has polled anything, so nothing is eligible either way; the
        // primary's position arriving does not by itself make a replica so.
        watch.observe_primary(Some((
            pgprox_core::ids::Lsn::new(5),
            std::time::Instant::now(),
        )));
        assert!(watch.states().iter().all(|state| !state.healthy));
    }

    #[tokio::test]
    async fn a_watch_names_its_replicas_by_address_and_spreads_as_configured() {
        let sets = sets().with_spread(ReadSpread::ByDatabase);
        assert_eq!(sets.spread(), ReadSpread::ByDatabase);
        let grant = grant_with(&["db-r7", "db-r9"]);
        let watch = sets.watch_for(&grant).unwrap();
        watch.with_replicas(|replicas| {
            assert_eq!(replicas.spread(), ReadSpread::ByDatabase);
            for (index, replica) in grant.replicas.iter().enumerate() {
                assert_eq!(
                    replicas.seed(index),
                    stable_hash(replica.server.as_str().as_bytes())
                );
            }
        });
        // The same replica named in another order keeps its seed, which is
        // what keeps a database on it.
        let reordered = grant_with(&["db-r9", "db-r7"]);
        let other = sets.watch_for(&reordered).unwrap();
        assert_eq!(
            other.with_replicas(|replicas| replicas.seed(0)),
            watch.with_replicas(|replicas| replicas.seed(1))
        );
        assert_eq!(
            super::ReplicaSets::spread(&self::sets()),
            ReadSpread::RoundRobin
        );
    }
}
