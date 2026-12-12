//! What the admin surfaces read.
//!
//! ADR 0018 says the HTTP API and the `SHOW` pseudo-database cannot drift into
//! different answers, because both read one contract. This is that contract's
//! only real implementation, and until now the only one was a fake.
//!
//! # Cluster-scoped by default
//!
//! Every aggregate answers from the local gossip digest, so hitting any pod
//! gives the fleet's answer with no fan-out. `?scope=local` narrows to the node
//! that answered. Only [`Observatory::clients`] fans out, because a node knows
//! only its own clients, and its signature says so.
//!
//! # What a live node knows that a fake cannot
//!
//! A pool exists because a client of that database connected, not because the
//! configuration mentions it. So `pools` reads the pool map rather than the
//! document, and a node serving nobody reports no pools rather than reporting
//! every pool it might one day hold.

use std::sync::Arc;
use std::time::Duration;

use pgprox_cluster::service::GossipCoordinator;
use pgprox_core::admin::{
    AdminError, CacheView, ClientView, ClusterView, Observatory, PoolView, Scope, ServerView,
    Stats, TenantView,
};
use pgprox_core::clock::Clock;
use pgprox_core::cluster::{ClusterCoordinator, NodeMode};
use pgprox_core::config::{Config, ConfigSource};
use pgprox_core::ids::{NodeId, PoolKey, ServerId, TenantId};
use pgprox_core::pool::PoolStats;
use pgprox_pool::reap::ReapConfig;

use crate::sessions::Sessions;
use crate::wiring::{NodePool, SharedDrain};

const CLIENT_PEERS_IN_FLIGHT: usize = 8;

/// The live [`Observatory`].
#[derive(Debug)]
pub struct NodeObservatory {
    node: NodeId,
    clock: Arc<dyn Clock>,
    config: Arc<dyn ConfigSource>,
    cluster: Arc<GossipCoordinator>,
    pool: Arc<NodePool>,
    sessions: Arc<Sessions>,
    /// The imperative drain overlay, shared with the node that owns it.
    ///
    /// Shared rather than owned, because `/readyz` and this API have to be
    /// reading the same fact. They were two `DrainState`s until `M6.26`, which
    /// meant a drain posted here left the probe passing and the node kept
    /// taking traffic it had just been told to stop taking.
    ///
    /// A `std` mutex despite the trait's write methods being async: no guard
    /// here is held across an await, and a `tokio` mutex could not be read from
    /// the probe path, which is sync.
    drain: SharedDrain,
    /// Where the other nodes are, for the one read that fans out.
    ///
    /// Set after construction, because a peer table is a deployment fact and
    /// `App::build` opens no sockets. Empty until it is, which reads as a node
    /// that is alone: the same answer it gave before the fan-out existed.
    peers: std::sync::OnceLock<std::sync::Arc<dyn pgprox_core::cluster::PeerSource>>,
    /// The query cache, for the one view that is local by definition.
    ///
    /// The concrete store rather than `dyn QueryCache`, because what this
    /// reports is the store's counters and the trait deliberately has no
    /// accessor for them: a cache a session can read its own statistics out of
    /// is a cache a session could report on, and nothing on the relay path
    /// should be able to.
    cache: Arc<pgprox_cache::Store>,
    /// Answers the recorder gave up on for exceeding the per-answer cap.
    ///
    /// Not on the store, because the store never saw them. See
    /// `crate::recording`.
    recordings: Arc<crate::recording::Recordings>,
}

/// The live components an observatory reads.
///
/// A struct rather than eight parameters, for the reason the exporter's
/// `Sources` is one: the list grew a field at a time and each addition was
/// reasonable on its own, which is how a signature ends up unreadable. Every
/// field is shared with the node that owns it, so nothing here is a second
/// copy of a number somebody else is also keeping.
#[derive(Debug)]
pub struct NodeParts {
    /// This node.
    pub node: NodeId,
    /// Time, for the age a client view reports.
    pub clock: Arc<dyn Clock>,
    /// Where the configuration comes from, read live rather than at startup.
    pub config: Arc<dyn ConfigSource>,
    /// Membership, quota and leases.
    pub cluster: Arc<GossipCoordinator>,
    /// The upstream connections this node holds.
    pub pool: Arc<NodePool>,
    /// Who this node is serving.
    pub sessions: Arc<Sessions>,
    /// The imperative drain overlay.
    pub drain: SharedDrain,
    /// The query cache.
    pub cache: Arc<pgprox_cache::Store>,
    /// Answers the recorder gave up on, which the store never saw. `M25.1`.
    pub recordings: Arc<crate::recording::Recordings>,
}

impl NodeObservatory {
    /// An observatory over one node's live components.
    #[must_use]
    pub fn new(parts: NodeParts) -> Self {
        let NodeParts {
            node,
            clock,
            config,
            cluster,
            pool,
            sessions,
            drain,
            cache,
            recordings,
        } = parts;
        Self {
            cache,
            recordings,
            node,
            clock,
            config,
            cluster,
            pool,
            sessions,
            drain,
            peers: std::sync::OnceLock::new(),
        }
    }

    /// Tells this observatory where to find out who its peers are.
    ///
    /// Set once, and what is set is the *source* rather than the answer. The
    /// `OnceLock` used to hold the table, with a comment saying a second call
    /// would mean two answers to "who is in the fleet". That was right while
    /// the answer could not change, and `M19.3` is the commit where it stops
    /// being: a fan-out that read a table taken at startup would miss every
    /// node that joined afterwards and would keep calling every node that
    /// left. Holding the source keeps the original property, since there is
    /// still exactly one thing being asked.
    pub fn set_peers(&self, peers: std::sync::Arc<dyn pgprox_core::cluster::PeerSource>) -> bool {
        self.peers.set(peers).is_ok()
    }

    pub(crate) fn sessions(&self) -> &Sessions {
        self.sessions.as_ref()
    }

    /// What this node holds against one server, across its own pools.
    ///
    /// A free function rather than a closure inside `servers`, because it is
    /// the one decision that function makes and it was untestable where it
    /// was: `M17.4` found `==` and `!=` interchangeable in the filter, since
    /// every test's pool map was either empty or held a single server. A node
    /// that counted the other servers' connections against this one would
    /// report headroom on a server that has none, which is the number the
    /// quota layer is there to keep honest.
    fn local_in_use(pools: &[PoolView], server: &ServerId) -> u32 {
        pools
            .iter()
            .filter(|pool| pool.key.server() == server)
            .map(|pool| pool.stats.total())
            .sum()
    }

    /// The pools this node holds, as views.
    fn local_pools(&self) -> Vec<PoolView> {
        self.pool
            .all_stats()
            .into_iter()
            .map(|(key, stats)| PoolView {
                node: self.node,
                key,
                stats,
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl Observatory for NodeObservatory {
    fn cluster(&self) -> ClusterView {
        ClusterView {
            node: self.node,
            membership: self.cluster.membership(),
            digests: self.cluster.digests(),
            view_hash: self.cluster.view_hash(),
        }
    }

    fn config(&self) -> Arc<Config> {
        // From the watch rather than from a copy taken at startup, so a
        // reloaded document is what an operator sees rather than what the node
        // booted with.
        self.config.watch().borrow().clone()
    }

    fn config_is_current(&self) -> bool {
        self.config.is_healthy()
    }

    fn pools(&self, scope: Scope) -> Vec<PoolView> {
        let mut pools = self.local_pools();
        if matches!(scope, Scope::Local) {
            return pools;
        }

        // Peers report totals per server rather than per pool, because
        // gossiping every pool would put one message per database on the wire
        // every second. So a cluster-scoped answer carries this node's pools in
        // full and one summarising row per peer, which is the honest shape of
        // what gossip actually knows.
        for digest in self.cluster.digests() {
            if digest.node == self.node {
                continue;
            }
            for (server, count) in digest.upstream_conns {
                pools.push(PoolView {
                    node: digest.node,
                    key: PoolKey::new(server, "*", "*"),
                    stats: PoolStats {
                        active: count,
                        ..PoolStats::default()
                    },
                });
            }
        }
        pools
    }

    fn servers(&self, scope: Scope) -> Vec<ServerView> {
        let config = self.config();
        config
            .servers
            .iter()
            .map(|server| {
                let allowance = self.cluster.allowance(&server.server);
                let in_use = if matches!(scope, Scope::Local) {
                    Self::local_in_use(&self.local_pools(), &server.server)
                } else {
                    self.cluster.cluster_usage(&server.server)
                };

                ServerView {
                    server: server.server.clone(),
                    cap: server.max_connections,
                    in_use,
                    guaranteed: allowance.guaranteed,
                    leased: allowance.leased,
                }
            })
            .collect()
    }

    fn tenants(&self, scope: Scope) -> Vec<TenantView> {
        let membership = self.cluster.membership();
        let mut tenants: std::collections::BTreeMap<TenantId, TenantView> =
            std::collections::BTreeMap::new();

        for digest in self.cluster.digests() {
            if matches!(scope, Scope::Local) && digest.node != self.node {
                continue;
            }
            for (tenant, count) in digest.tenant_usage {
                let entry = tenants.entry(tenant.clone()).or_insert_with(|| TenantView {
                    home: membership.home_node(&tenant),
                    tenant,
                    client_conns: 0,
                    upstream_conns: 0,
                });
                entry.upstream_conns += count;
            }
        }

        for (tenant, clients) in self.sessions.per_tenant() {
            let entry = tenants.entry(tenant.clone()).or_insert_with(|| TenantView {
                home: membership.home_node(&tenant),
                tenant,
                client_conns: 0,
                upstream_conns: 0,
            });
            entry.client_conns += clients;
        }

        tenants.into_values().collect()
    }

    fn tenant(&self, tenant: &TenantId) -> Option<TenantView> {
        // Cluster scope, because a tenant an operator asks about by name is
        // rarely one they believe is on the pod they happened to reach.
        self.tenants(Scope::Cluster)
            .into_iter()
            .find(|view| &view.tenant == tenant)
    }

    fn stats(&self, scope: Scope) -> Stats {
        let pools = self.local_pools();
        // `total()` rather than the sum written out, which is what it is for.
        // `M17.4`: `active + idle` open-coded here and in `servers` gave four
        // survivors, all of them the same arithmetic core already owns and
        // already tests.
        let local_upstream: u32 = pools.iter().map(|p| p.stats.total()).sum();

        Stats {
            client_conns: match scope {
                Scope::Local => self.sessions.len(),
                _ => self.cluster.cluster_clients(),
            },
            upstream_conns: match scope {
                Scope::Local => local_upstream,
                _ => self
                    .cluster
                    .digests()
                    .iter()
                    .flat_map(|digest| digest.upstream_conns.iter().map(|(_, count)| *count))
                    .sum(),
            },
            transactions: self.sessions.transactions(),
            pins: self.sessions.pins(),
            sheds: self.sessions.sheds(),
            waiting: pools.iter().map(|p| p.stats.waiting).sum(),
        }
    }

    fn cache(&self) -> CacheView {
        // How many tenants the *live* configuration serves, rather than a
        // count the store keeps: the store's copy and the document's are the
        // same thing, and reading it here means one of them cannot go stale
        // while the other is what an operator is looking at.
        let tenants = self.config.watch().borrow().query_cache.tenants.len();
        let stats = self.cache.stats();

        CacheView {
            tenants: tenants as u64,
            entries: stats.entries,
            bytes: stats.bytes,
            max_bytes: self.cache.max_bytes() as u64,
            hits: stats.hits,
            misses: stats.misses,
            expired: stats.expired,
            evicted: stats.evicted,
            invalidated: stats.invalidated,
            rejected: stats.rejected,
            // From the proxy rather than the store, because the store never
            // saw this answer: it was given up on before `put` was called. See
            // `crate::recording`.
            abandoned: self.recordings.abandoned(),
        }
    }

    async fn clients(&self, scope: Scope) -> Result<Vec<ClientView>, AdminError> {
        let mut clients = self.sessions.views(self.clock.now());
        if matches!(scope, Scope::Local) {
            return Ok(clients);
        }

        // The only read that costs a round trip, and its signature says so.
        // Aggregates answer from the digest every node already holds; a client
        // list is one row per connection, and gossiping those every second
        // would put a hundred thousand rows on the wire.
        let peers = self
            .peers
            .get()
            .map(|source| source.peers())
            .unwrap_or_default();
        let mut remaining = peers.iter().filter(|(node, _)| **node != self.node);
        let mut requests = tokio::task::JoinSet::new();
        let mut missed = Vec::new();
        loop {
            while requests.len() < CLIENT_PEERS_IN_FLIGHT {
                let Some((&node, address)) = remaining.next() else {
                    break;
                };
                let address = address.clone();
                requests.spawn(async move { (node, crate::gossip::clients_of(&address).await) });
            }
            let Some(result) = requests.join_next().await else {
                break;
            };
            match result {
                Ok((_, Ok(theirs))) => clients.extend(theirs),
                Ok((node, Err(reason))) => missed.push(format!("{node}: {reason}")),
                Err(error) => missed.push(format!("client list task failed: {error}")),
            }
        }

        if missed.is_empty() {
            clients.sort_by_key(|view| (view.node, view.conn));
            return Ok(clients);
        }

        // Partial rather than short. An operator seeing a list with a node
        // silently missing from it concludes that node has no clients, which
        // is the one failure ADR 0018 singles out.
        missed.sort_unstable();
        Err(AdminError::Partial {
            reason: format!(
                "{} peer(s) did not answer: {}",
                missed.len(),
                missed.join("; ")
            ),
        })
    }

    async fn drain(&self, ttl: Duration) -> Result<Duration, AdminError> {
        let now = self.clock.now();
        let mut drain = crate::wiring::lock(&self.drain);
        let expires_at = drain.set(NodeMode::Draining, Some(ttl), now);
        Ok(expires_at.saturating_duration_since(now))
    }

    async fn undrain(&self) -> Result<(), AdminError> {
        let now = self.clock.now();
        let config = self.config();
        let mut drain = crate::wiring::lock(&self.drain);

        // Refused rather than silently ineffective. The next config poll would
        // put the drain back, so the node would oscillate and the operator
        // would be told it had worked.
        if matches!(
            drain.mode(&config, now),
            (
                NodeMode::Draining,
                pgprox_config::drain::ModeSource::Document
            )
        ) {
            return Err(AdminError::Refused {
                reason: "this node is draining because the config document says so; \
                         change the document instead"
                    .to_owned(),
            });
        }

        drain.clear();
        Ok(())
    }

    async fn reset_pool(&self, key: &PoolKey) -> Result<u32, AdminError> {
        // Idle only, which is what ReapConfig with a zero idle timeout does.
        // An operator asking for a reset is not asking for live transactions
        // to fail.
        let closed = self
            .pool
            .reap_idle_for(
                &ReapConfig {
                    idle_timeout: Duration::ZERO,
                    ..ReapConfig::default()
                },
                key,
            )
            .ok_or_else(|| AdminError::NotFound {
                kind: "pool",
                name: format!("{}/{}", key.database(), key.user()),
            })?;
        let count = closed.len();
        crate::dial::retire(closed).await;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {

    /// A slab for a test wire.
    fn test_slab() -> std::sync::Arc<pgprox_core::buf::BufferSlab> {
        pgprox_core::buf::BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8)
    }
    use super::*;
    use pgprox_cluster::coordinator::CoordinatorConfig;
    use pgprox_core::clock::FakeClock;
    use pgprox_core::cluster::ClusterDigest;
    use pgprox_core::config::{FakeConfigSource, NodeOverride, ServerConfig};
    use pgprox_core::ids::ServerId;
    use pgprox_core::pool::UpstreamPool;
    use pgprox_pool::live::LivePool;
    use pgprox_pool::pool::PoolConfig;
    use pgprox_session::connect::PgConnector;
    use std::time::Instant;

    use crate::dial::TcpUpstream;

    fn server() -> ServerId {
        ServerId::new("db-1", 5432)
    }

    fn config() -> Config {
        Config {
            servers: vec![ServerConfig {
                server: server(),
                max_connections: 100,
                guaranteed_fraction: 0.5,
            }],
            ..Config::default()
        }
    }

    fn digest(node: u16) -> ClusterDigest {
        ClusterDigest {
            node: NodeId::new(node),
            mode: NodeMode::Active,
            client_conns: u32::from(node),
            upstream_conns: vec![(server(), u32::from(node) * 2)],
            tenant_usage: vec![(TenantId::new("acme"), u32::from(node))],
            paused: Vec::new(),
        }
    }

    struct Fixture {
        observatory: NodeObservatory,
        sessions: Arc<Sessions>,
        pool: Arc<NodePool>,
        /// Where upstream connections come from, so a test can teach it a
        /// backend and have the pool actually open one. `M17.4`.
        connector: crate::wiring::NodeConnector,
        clock: FakeClock,
        source: Arc<FakeConfigSource>,
        cache: Arc<pgprox_cache::Store>,
        /// Shared with the observatory, so a test can abandon an answer.
        recordings: Arc<crate::recording::Recordings>,
    }

    fn fixture(config: Config) -> Fixture {
        let clock = FakeClock::new();
        let shared: Arc<dyn Clock> = Arc::new(clock.clone());
        let source = FakeConfigSource::new(config).expect("the test config is valid");
        let cluster = GossipCoordinator::new(
            NodeId::new(1),
            CoordinatorConfig::default(),
            Arc::clone(&shared),
        );
        cluster.set_cap(
            server(),
            pgprox_cluster::coordinator::ServerQuota {
                cap: 100,
                guaranteed_fraction: 0.5,
            },
        );
        for node in [1_u16, 2] {
            cluster.gossip(pgprox_cluster::digest::VersionedDigest {
                digest: digest(node),
                version: 1,
            });
        }
        cluster.tick();

        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let connector = Arc::new(PgConnector::new(TcpUpstream::new(tls), test_slab()));
        let pool = LivePool::new(
            Arc::clone(&connector),
            Arc::clone(&shared),
            Arc::new(pgprox_pool::jitter::FixedJitter(0.0)),
            PoolConfig::default(),
        );
        let sessions = Sessions::new();
        // Configured from the same document the fixture serves, so a test that
        // opts a tenant in gets a store that agrees with the view.
        let cache = pgprox_cache::Store::new(Arc::clone(&shared));
        cache.reconfigure(&source.watch().borrow().query_cache);
        let recordings = Arc::new(crate::recording::Recordings::new());
        let observatory = NodeObservatory::new(NodeParts {
            node: NodeId::new(1),
            clock: Arc::clone(&shared),
            config: Arc::clone(&source) as Arc<dyn ConfigSource>,
            cluster,
            pool: Arc::clone(&pool),
            sessions: Arc::clone(&sessions),
            drain: Arc::new(std::sync::Mutex::new(
                pgprox_config::drain::DrainState::new(
                    "pgprox-1",
                    pgprox_config::drain::DrainConfig::default(),
                ),
            )),
            cache: Arc::clone(&cache),
            recordings: Arc::clone(&recordings),
        });

        Fixture {
            observatory,
            sessions,
            pool,
            connector,
            clock,
            source,
            cache,
            recordings,
        }
    }

    #[test]
    fn the_cluster_view_carries_every_nodes_digest_and_a_hash() {
        // Answered from gossip with no fan-out, which is what lets an operator
        // ask any pod. The hash is what makes two pods' answers comparable
        // without reading two lists side by side.
        let fixture = fixture(config());
        let view = fixture.observatory.cluster();

        assert_eq!(view.node, NodeId::new(1));
        assert_eq!(view.digests.len(), 2);
        assert_ne!(view.view_hash, 0);
    }

    #[test]
    fn the_configuration_reported_is_the_live_one() {
        // Not the copy taken at startup. An operator checking whether a reload
        // landed is asking exactly this.
        let fixture = fixture(config());
        assert_eq!(fixture.observatory.config().max_client_conns, 10_000);

        let mut reloaded = config();
        reloaded.max_client_conns = 500;
        fixture.source.publish(reloaded).unwrap();

        assert_eq!(fixture.observatory.config().max_client_conns, 500);
    }

    #[tokio::test]
    async fn a_node_serving_nobody_reports_no_pools() {
        // A pool exists because a client connected, not because the document
        // mentions a server. Reporting one per configured server would show an
        // operator pools that hold nothing.
        let fixture = fixture(config());
        assert_eq!(
            fixture.observatory.pools(Scope::Local),
            [] as [pgprox_core::admin::PoolView; 0]
        );
    }

    #[tokio::test]
    async fn a_pool_appears_once_a_client_has_used_it() {
        let fixture = fixture(config());
        let key = PoolKey::new(server(), "acme", "acme_app");
        // Fails to dial, which is fine: the pool records the attempt, and what
        // is under test is that the observatory reads the pool map.
        let _ = fixture
            .pool
            .acquire(&key, fixture.clock.now() + Duration::from_millis(1))
            .await;

        let pools = fixture.observatory.pools(Scope::Local);
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].key, key);
        assert_eq!(pools[0].node, NodeId::new(1));
    }

    #[test]
    fn a_cluster_scoped_pool_read_includes_the_peers_totals() {
        // Gossip carries totals per server rather than per pool, so a
        // cluster-scoped answer is this node's pools plus one summarising row
        // per peer. Pretending otherwise would invent pools nobody holds.
        let fixture = fixture(config());
        let pools = fixture.observatory.pools(Scope::Cluster);

        assert_eq!(pools.len(), 1, "the peer's total was not included");
        assert_eq!(pools[0].node, NodeId::new(2));
        assert_eq!(pools[0].stats.active, 4);
    }

    #[test]
    fn a_server_reports_the_fleets_usage_and_this_nodes_allowance() {
        let fixture = fixture(config());
        let servers = fixture.observatory.servers(Scope::Cluster);

        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].cap, 100);
        // Two nodes gossiping two and four.
        assert_eq!(servers[0].in_use, 6);
        assert_eq!(servers[0].headroom(), 94);
        assert!(servers[0].guaranteed > 0);
    }

    #[test]
    fn a_local_server_read_counts_only_what_this_node_holds() {
        let fixture = fixture(config());
        assert_eq!(fixture.observatory.servers(Scope::Local)[0].in_use, 0);
    }

    #[test]
    fn a_local_server_count_is_that_servers_pools_and_no_others() {
        // `M17.4`. The filter inside `servers` was untestable through the
        // observatory, because a node's pool map in a unit test is either
        // empty or one server's, so `==` and `!=` gave the same answer. The
        // decision is now its own function and this asks it directly, with two
        // servers and connections that are neither zero nor one.
        let held = |server: ServerId, active: u32, idle: u32| PoolView {
            node: NodeId::new(1),
            key: PoolKey::new(server, "acme", "acme_app"),
            stats: PoolStats {
                active,
                idle,
                ..PoolStats::default()
            },
        };
        let pools = vec![
            held(server(), 3, 4),
            held(ServerId::new("db-2", 5432), 9, 9),
            held(server(), 2, 0),
        ];

        assert_eq!(NodeObservatory::local_in_use(&pools, &server()), 9);
        assert_eq!(
            NodeObservatory::local_in_use(&pools, &ServerId::new("db-2", 5432)),
            18
        );
        assert_eq!(
            NodeObservatory::local_in_use(&pools, &ServerId::new("db-3", 5432)),
            0,
            "a server this node holds no pools for counted something"
        );
    }

    #[test]
    fn whether_the_configuration_is_current_is_the_sources_answer() {
        // `M17.4`: both `true` and `false` survived, so this could have
        // reported either for every node in the fleet. It is the one thing
        // that distinguishes a node serving the document an operator just
        // pushed from one serving what it booted with, and a node that always
        // says "current" makes a failed reload invisible.
        #[derive(Debug)]
        struct Stale(Arc<FakeConfigSource>);

        #[async_trait::async_trait]
        impl ConfigSource for Stale {
            fn is_healthy(&self) -> bool {
                false
            }
            async fn load(&self) -> Result<Config, pgprox_core::config::ConfigError> {
                self.0.load().await
            }
            fn watch(&self) -> tokio::sync::watch::Receiver<Arc<Config>> {
                self.0.watch()
            }
        }

        let fresh = fixture(config());
        assert!(fresh.observatory.config_is_current());

        let stale = fixture(config());
        let observatory = NodeObservatory::new(NodeParts {
            node: NodeId::new(1),
            clock: Arc::new(FakeClock::new()),
            config: Arc::new(Stale(Arc::clone(&stale.source))) as Arc<dyn ConfigSource>,
            cluster: GossipCoordinator::new(
                NodeId::new(1),
                CoordinatorConfig::default(),
                Arc::new(FakeClock::new()),
            ),
            pool: Arc::clone(&stale.pool),
            sessions: Arc::clone(&stale.sessions),
            drain: Arc::new(std::sync::Mutex::new(
                pgprox_config::drain::DrainState::new(
                    "pgprox-1",
                    pgprox_config::drain::DrainConfig::default(),
                ),
            )),
            cache: Arc::clone(&stale.cache),
            recordings: Arc::new(crate::recording::Recordings::new()),
        });
        assert!(!observatory.config_is_current());
    }

    #[test]
    fn a_tenant_carries_its_client_and_upstream_counts_and_its_home() {
        let fixture = fixture(config());
        let now = Instant::now();
        let _held = fixture.sessions.register(
            pgprox_core::ids::ConnId::new(NodeId::new(1), 1),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            crate::run::Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        let view = fixture.observatory.tenant(&TenantId::new("acme")).unwrap();
        assert_eq!(view.client_conns, 1);
        assert_eq!(view.upstream_conns, 3, "the peers' usage was not counted");
        assert!(view.home.is_some());
    }

    #[test]
    fn a_tenant_nobody_has_heard_of_is_not_invented() {
        let fixture = fixture(config());
        assert!(fixture.observatory.tenant(&TenantId::new("nope")).is_none());
    }

    #[tokio::test]
    async fn the_cache_view_reports_the_store_this_node_actually_has() {
        use pgprox_core::cache::QueryCache;
        use pgprox_core::config::{QueryCacheConfig, TenantCache};

        // Off, because the fixture's document says nothing about a cache.
        let fixture = fixture(config());
        let off = fixture.observatory.cache();
        assert!(off.is_off());
        assert_eq!(off.entries, 0);

        // On, through the document, which is the only way it goes on. Both
        // halves move: the store starts serving, and the view's tenant count
        // comes from the same document rather than from a copy.
        let mut with_cache = config();
        with_cache.query_cache = QueryCacheConfig {
            tenants: [(
                TenantId::new("acme"),
                TenantCache {
                    ttl: Duration::from_secs(5),
                },
            )]
            .into_iter()
            .collect(),
            ..QueryCacheConfig::default()
        };
        fixture.source.publish(with_cache.clone()).unwrap();
        fixture.cache.reconfigure(&with_cache.query_cache);

        let on = fixture.observatory.cache();
        assert!(!on.is_off());
        assert_eq!(on.tenants, 1);
        assert_eq!(on.max_bytes, 64 * 1024 * 1024);

        // And the counters are the store's rather than zeroes standing in for
        // them, which is the failure that would leave every dashboard flat.
        fixture.cache.get(&pgprox_core::cache::CacheKey {
            tenant: TenantId::new("acme"),
            database: Arc::from("tenant_db"),
            user: Arc::from("app"),
            normalized_sql: Arc::from("select 1"),
            params: Arc::from(&[][..]),
            result_formats: Arc::from(&[][..]),
            settings: Arc::from("public"),
        });
        assert_eq!(fixture.observatory.cache().misses, 1);
    }

    #[tokio::test]
    async fn the_cache_view_reports_answers_the_store_never_saw() {
        // `M25.1`. An answer given up on for exceeding the per-answer cap
        // never reaches `put`, so `rejected` cannot count it and the lookup
        // that started it already counted a plain miss. A tenant whose results
        // sit just over the cap therefore reported a hit rate of zero with
        // nothing anywhere saying why.
        //
        // The two are apart on purpose: `rejected` says the budget is too
        // small for one result, this says the results are too big for the
        // cache to be the right tool, and raising the budget fixes only one of
        // them.
        let fixture = fixture(config());
        let before = fixture.observatory.cache();
        assert_eq!(before.abandoned, 0);
        assert_eq!(before.rejected, 0);

        fixture.recordings.abandon();
        fixture.recordings.abandon();

        let after = fixture.observatory.cache();
        assert_eq!(after.abandoned, 2, "the view does not read the counter");
        assert_eq!(
            after.rejected, 0,
            "an abandoned answer was counted as one the store rejected"
        );
    }

    #[test]
    fn stats_count_the_fleet_by_default_and_this_node_on_request() {
        let fixture = fixture(config());
        let now = Instant::now();
        let _held = fixture.sessions.register(
            pgprox_core::ids::ConnId::new(NodeId::new(1), 1),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            crate::run::Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        assert_eq!(fixture.observatory.stats(Scope::Local).client_conns, 1);
        assert_eq!(
            fixture.observatory.stats(Scope::Cluster).client_conns,
            3,
            "the cluster count did not come from gossip"
        );

        // And the upstream count scopes the same way. `M17.4`: deleting the
        // `Scope::Local` arm of that match survived, because nothing ever
        // asked a local-scoped read for it, so a `?scope=local` answer could
        // have been reporting the whole fleet's upstream connections against
        // one node. This node holds no pools; its two gossiping peers report
        // two and four.
        assert_eq!(fixture.observatory.stats(Scope::Local).upstream_conns, 0);
        assert_eq!(
            fixture.observatory.stats(Scope::Cluster).upstream_conns,
            6,
            "the cluster count did not come from gossip"
        );
    }

    #[test]
    fn a_local_tenant_read_counts_this_nodes_digest_and_not_its_peers() {
        // `M17.4`: `!=` and `==` were interchangeable in the scope filter,
        // which is the difference between "this node's tenants" and "every
        // node's except this one". Only `tenant()` read this, and it reads at
        // cluster scope, so the local branch had no test at all. The fixture
        // gossips one upstream connection for `acme` from node 1 and two from
        // node 2.
        let fixture = fixture(config());

        let local = fixture.observatory.tenants(Scope::Local);
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].tenant, TenantId::new("acme"));
        assert_eq!(
            local[0].upstream_conns, 1,
            "a local read counted a peer's connections"
        );

        assert_eq!(
            fixture.observatory.tenants(Scope::Cluster)[0].upstream_conns,
            3
        );
    }

    #[tokio::test]
    async fn the_fan_out_reaches_a_peer_added_after_construction() {
        // `M19.3`. The `OnceLock` here used to hold the table, and its comment
        // said a second call would mean two answers to who is in the fleet.
        // That was right while the answer could not change. A fan-out reading a
        // table taken at startup reports a node that joined later as having no
        // clients, and `clients` is the one read whose whole job is to be
        // complete: a list with a node silently absent reads as that node
        // serving nobody.
        let fixture = fixture(config());
        let source = pgprox_core::cluster::FakePeerSource::new(std::collections::BTreeMap::new());
        assert!(fixture.observatory.set_peers(source.clone()));

        // Alone at first: no peers, so nothing is missed and nothing is asked.
        let alone = fixture.observatory.clients(Scope::Cluster).await;
        assert!(
            alone.is_ok(),
            "a node that is alone reported a fan-out error"
        );

        // A node joins, and is unreachable. Reserved for documentation, so
        // nothing answers and nothing on this machine is disturbed.
        source.publish(std::collections::BTreeMap::from([(
            NodeId::new(2),
            "192.0.2.1:6433".to_owned(),
        )]));

        // Now the read has somewhere to fan out to, and says so by failing
        // rather than by returning a short list. That it changed at all is the
        // assertion: before `M19.3` the source could publish all it liked and
        // this call would still believe it was alone.
        let joined = fixture.observatory.clients(Scope::Cluster).await;
        assert!(
            joined.is_err(),
            "a peer added after construction was not asked, so the fan-out is still reading a copy"
        );
    }

    #[tokio::test]
    async fn a_local_client_read_answers_and_a_cluster_one_says_what_is_missing() {
        // The failure ADR 0018 singles out is an incomplete answer presented as
        // complete. The fan-out does not exist yet, so a cluster-scoped read
        // says so rather than reporting one node's clients as the fleet's.
        let fixture = fixture(config());
        let now = Instant::now();
        let _held = fixture.sessions.register(
            pgprox_core::ids::ConnId::new(NodeId::new(1), 1),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            crate::run::Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        assert_eq!(
            fixture
                .observatory
                .clients(Scope::Local)
                .await
                .unwrap()
                .len(),
            1
        );
        // A node that knows of no peers is alone, and a cluster-scoped read
        // is its own clients. Being told "partial" by a node with nobody to
        // ask would send an operator looking for a peer that is not missing.
        assert_eq!(
            fixture
                .observatory
                .clients(Scope::Cluster)
                .await
                .unwrap()
                .len(),
            1
        );

        // With a peer it cannot reach, the answer is partial rather than
        // short: a list with a node silently absent reads as that node having
        // no clients.
        fixture
            .observatory
            .set_peers(pgprox_core::cluster::StaticPeers::new(
                std::collections::BTreeMap::from([(
                    NodeId::new(2),
                    // Reserved for documentation, so nothing answers and nothing on
                    // the machine running this is disturbed by the attempt.
                    "192.0.2.1:6433".to_owned(),
                )]),
            ));

        assert!(matches!(
            fixture.observatory.clients(Scope::Cluster).await,
            Err(AdminError::Partial { .. })
        ));
    }

    #[tokio::test]
    async fn a_slow_client_listing_peer_does_not_delay_the_next_peer() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let fixture = fixture(config());
        let slow = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fast = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peers = std::collections::BTreeMap::from([
            (NodeId::new(2), slow.local_addr().unwrap().to_string()),
            (NodeId::new(3), fast.local_addr().unwrap().to_string()),
        ]);
        fixture
            .observatory
            .set_peers(pgprox_core::cluster::StaticPeers::new(peers));
        let reading =
            tokio::spawn(async move { fixture.observatory.clients(Scope::Cluster).await });
        let (slow_socket, fast_socket) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(slow.accept(), fast.accept())
        })
        .await
        .expect("the first peer blocked a request to the second peer");
        let (mut fast_socket, _) = fast_socket.unwrap();
        let mut fast_socket = tokio::io::BufReader::new(&mut fast_socket);
        let mut request = String::new();
        fast_socket.read_line(&mut request).await.unwrap();
        fast_socket
            .get_mut()
            .write_all(b"{\"kind\":\"clients_page\",\"version\":1,\"clients\":[],\"next\":null}\n")
            .await
            .unwrap();
        drop(slow_socket.unwrap());
        assert!(
            matches!(reading.await.unwrap(), Err(AdminError::Partial { reason }) if reason.starts_with("1 peer(s)"))
        );
    }

    #[tokio::test]
    async fn a_drain_through_the_api_expires_on_its_own() {
        let fixture = fixture(config());
        let applied = fixture
            .observatory
            .drain(Duration::from_secs(60))
            .await
            .unwrap();

        assert_eq!(applied, Duration::from_secs(60));
        fixture.observatory.undrain().await.unwrap();
    }

    #[tokio::test]
    async fn undraining_a_node_the_document_drains_is_refused() {
        // Silently ineffective is the failure here: the next config poll would
        // put the drain back, so the node would oscillate while the operator
        // was told it had worked.
        let mut drained = config();
        drained.nodes.insert(
            "pgprox-1".to_owned(),
            NodeOverride {
                mode: NodeMode::Draining,
            },
        );
        let fixture = fixture(drained);

        let err = fixture.observatory.undrain().await.unwrap_err();
        assert!(matches!(err, AdminError::Refused { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn resetting_a_pool_that_does_not_exist_says_so() {
        let fixture = fixture(config());
        let err = fixture
            .observatory
            .reset_pool(&PoolKey::new(server(), "nope", "nobody"))
            .await
            .unwrap_err();

        assert!(matches!(err, AdminError::NotFound { kind: "pool", .. }));
    }

    #[tokio::test]
    async fn resetting_a_pool_closes_a_connection_the_default_reap_would_keep() {
        // `M17.4`. Deleting `idle_timeout: Duration::ZERO` from the `ReapConfig`
        // this builds survived every run, because no test in this file could
        // put a real connection in a pool: `reap_idle` closes what is idle, a
        // pool holds nothing until something opens one, and opening one means
        // completing the startup handshake. `crate::fakepg` exists so it can.
        //
        // The assertion turns on the difference between the two configs. A
        // connection released a moment ago has been idle for nothing, so a
        // reset with a zero timeout closes it and the default thirty seconds
        // keeps it. An operator asking for a reset and being told "0" while the
        // pool still holds the connections they wanted gone is the failure, and
        // the number reported is the one they read.
        use pgprox_core::pool::UpstreamPool as _;

        let addr = crate::fakepg::fake_postgres().await;
        let backend = pgprox_core::auth::Backend {
            server: ServerId::new("127.0.0.1", addr.port()),
            database: "acme".into(),
            user: "acme_app".into(),
            password: pgprox_core::secret::SecretString::new("hunter2"),
            tls: pgprox_core::auth::TlsMode::Disabled,
        };
        let fixture = fixture(config());
        fixture.connector.learn(&backend);

        let key = backend.pool_key();
        let mut guard = fixture
            .pool
            .acquire(&key, fixture.clock.now() + Duration::from_secs(5))
            .await
            .expect("the fake server did not answer a connection");
        // Clean, so it goes back to the pool rather than being discarded. A
        // discarded connection is closed on release and there would be nothing
        // left to reset.
        guard.release_clean();
        drop(guard);
        assert_eq!(
            pgprox_core::pool::UpstreamPool::stats(fixture.pool.as_ref(), &key).idle,
            1,
            "the connection did not go back to the pool"
        );

        assert_eq!(
            fixture.observatory.reset_pool(&key).await.unwrap(),
            1,
            "a reset left the pool's idle connection open"
        );
        assert_eq!(
            pgprox_core::pool::UpstreamPool::stats(fixture.pool.as_ref(), &key).idle,
            0
        );
    }

    #[tokio::test]
    async fn resetting_a_pool_that_exists_closes_its_idle_connections() {
        let fixture = fixture(config());
        let key = PoolKey::new(server(), "acme", "acme_app");
        let _ = fixture
            .pool
            .acquire(&key, fixture.clock.now() + Duration::from_millis(1))
            .await;

        // Nothing is idle, because nothing connected. What is asserted is that
        // a known pool is reset rather than reported missing, which is the
        // branch an operator hits.
        assert_eq!(fixture.observatory.reset_pool(&key).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_public_pool_reset_closes_all_its_bindings_and_leaves_other_pools() {
        let addr = crate::fakepg::fake_postgres().await;
        let backend = pgprox_core::auth::Backend {
            server: ServerId::new("127.0.0.1", addr.port()),
            database: "acme".into(),
            user: "acme_app".into(),
            password: pgprox_core::secret::SecretString::new("fixture"),
            tls: pgprox_core::auth::TlsMode::Disabled,
        };
        let other = pgprox_core::auth::Backend {
            user: "another_role".into(),
            ..backend.clone()
        };
        let fixture = fixture(config());
        fixture.connector.learn(&other);
        let first = fixture.connector.learn_binding(&backend, 1);
        let second = fixture.connector.learn_binding(&backend, 2);
        for key in [&first, &second, &other.pool_key()] {
            let mut guard = fixture
                .pool
                .acquire(key, fixture.clock.now() + Duration::from_secs(5))
                .await
                .unwrap();
            guard.release_clean();
        }

        assert_eq!(
            fixture
                .observatory
                .reset_pool(&backend.pool_key())
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            fixture.pool.stats(&first).idle + fixture.pool.stats(&second).idle,
            0
        );
        assert_eq!(fixture.pool.stats(&other.pool_key()).idle, 1);
    }
}
