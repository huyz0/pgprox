//! The run loop: what a built node actually does.
//!
//! [`crate::wiring::App::build`] assembles a node and opens nothing. This binds
//! the two ports, starts the work that has to happen on a timer, and returns
//! when it is told to stop.
//!
//! # Two ports, on purpose
//!
//! Clients speak Postgres on one and operators speak HTTP on the other, and a
//! deployment is expected to expose them differently: the client port to the
//! world, the admin port to a cluster-internal Service. Serving both on one
//! port would make that a decision nobody can take later.
//!
//! # Stopping is a signal rather than an abort
//!
//! Every long-lived task here selects on the same [`Shutdown`], so stopping is
//! something each of them observes at a point it chose. Aborting the tasks
//! instead would cut a relay mid-frame, which is the one thing a proxy holding
//! somebody's transaction must not do. `M6.22` builds the ordered sequence on
//! top of this; what is here is the mechanism it needs.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use pgprox_core::ids::{PoolKey, ServerId};
use pgprox_core::pool::PoolStats;
use pgprox_session::cancel::Registry;
use pgprox_session::probe::ParameterCache;
use pgprox_session::state::HandshakeConfig;
use tokio::sync::Notify;

use crate::entropy::SystemEntropy;
use crate::http::{self, Probes};
use crate::serve::{Context, Gate, accept_loop};
use crate::sessions::Sessions;
use pgprox_pool::reap::ReapConfig;

use crate::wiring::App;

/// How often the periodic work runs.
///
/// One second: gossip freshness and the liveness heartbeat are both measured in
/// tens of seconds, so this is frequent enough to be invisible in both and
/// cheap enough to ignore.
const TICK: Duration = Duration::from_secs(1);

/// The most peer quota requests one tick keeps in flight.
const MAX_QUOTA_REQUESTS: usize = 16;

/// How long a client waits for an upstream connection before being refused.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a client has to finish authenticating.
///
/// Generous against a real handshake, which is two round trips and a sidecar
/// call, and short against a socket that will never say anything. pgbouncer's
/// `client_login_timeout` defaults to a minute; this is tighter because the
/// ceiling here is the thing being protected.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);

/// The stop signal every long-lived task watches.
///
/// A flag and a waker rather than a `CancellationToken` from a new dependency, and
/// rather than dropping a sender, because a task has to be able to ask whether
/// the signal has fired as well as wait for it: the drain sequence checks it at
/// a transaction boundary rather than at an await point of its own choosing.
///
/// The flag beside the channel is `M102.2`. Every session asks whether three
/// of these have fired at every frame boundary, and the channel's own answer
/// takes a read lock on a line every session on the node shares. An atomic
/// load gives the same answer without writing to it. The waiting, which needs
/// a waker, was a `watch` channel until `M107.11` and is a `Notify` now.
#[derive(Clone, Debug)]
pub struct Shutdown(Arc<ShutdownInner>);

#[derive(Debug)]
struct ShutdownInner {
    /// The value, for asking. Written before the channel is, so a waiter that
    /// the channel wakes always finds it already set.
    fired: AtomicBool,
    /// Woken on every change, for waiting.
    ///
    /// A `Notify` rather than the `watch` channel this was until `M107.11`:
    /// the value is the flag's, so the channel only ever woke waiters, and
    /// each wait paid for a subscription, a version check and a shard of a
    /// shared notifier on top of what a `Notify` does. An idle session waits
    /// on three of these once a transaction.
    changes: Notify,
    /// Every session's own signal, rung on each change of a node-wide one.
    ///
    /// `M109.2`. An idle session waits on its own signal alone, with the
    /// node-wide conditions asked of their flags when it wakes, so a wait
    /// registers one waker rather than three. A drain or a close is rare and
    /// already wakes every session, so ringing each one from here costs
    /// nothing a session pays for. `None` for a session's own signal and for
    /// every task's that nothing waits on per session.
    rings: Option<Arc<crate::sessions::Sessions>>,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self::new()
    }
}

impl Shutdown {
    /// A signal that has not fired.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(ShutdownInner {
            fired: AtomicBool::new(false),
            changes: Notify::new(),
            rings: None,
        }))
    }

    /// A node-wide signal that also rings every session in `sessions` when it
    /// changes, for [`Shutdown::waited_until`] to hear. `M109.2`.
    #[must_use]
    pub fn ringing(sessions: Arc<crate::sessions::Sessions>) -> Self {
        Self(Arc::new(ShutdownInner {
            fired: AtomicBool::new(false),
            changes: Notify::new(),
            rings: Some(sessions),
        }))
    }

    /// Fires it. Idempotent, because two things asking a node to stop is
    /// normal: a `SIGTERM` and a drain that ran out of grace.
    pub fn fire(&self) {
        self.set(true);
    }

    /// Unfires it.
    ///
    /// For the drain signals only, which an undrain has to be able to take
    /// back: a node whose drain expired or was cancelled goes back to serving.
    /// The process shutdown is never cleared, because a process that has begun
    /// stopping does not un-stop.
    pub fn clear(&self) {
        self.set(false);
    }

    fn set(&self, fired: bool) {
        self.0.fired.store(fired, Ordering::Release);
        self.0.changes.notify_waiters();
        // After the flag, so a session this wakes finds it set, and a session
        // that registers after the ring has passed it reads the flag instead.
        if let Some(sessions) = &self.0.rings {
            sessions.ring_all();
        }
    }

    /// Wakes whatever waits on this signal without changing it.
    ///
    /// What a node-wide signal does to each session's own one, so a session
    /// parked in [`Shutdown::waited_until`] asks its condition again.
    pub fn ring(&self) {
        self.0.changes.notify_waiters();
    }

    /// Resolves once `stop` answers true, asking it at the start and again
    /// every time this signal is fired, cleared or rung.
    ///
    /// For a session's own signal, with `stop` reading the node-wide flags as
    /// well as this one: the node-wide signals ring every session when they
    /// change, so one registration here hears all of them. `M109.2`.
    pub async fn waited_until(&self, stop: impl Fn() -> bool) {
        // The same order as `waited`, for the same reason: registered before
        // the condition is read, so a change landing between the two is either
        // seen by the read or wakes the registration.
        loop {
            let notified = self.0.changes.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            if stop() {
                return;
            }
            notified.await;
        }
    }

    /// Whether it has fired.
    #[must_use]
    pub fn fired(&self) -> bool {
        self.0.fired.load(Ordering::Acquire)
    }

    /// Resolves when it fires, immediately if it already has.
    pub async fn waited(&self) {
        // Registered before the flag is read, so a `fire` landing between the
        // two is either seen by the read or wakes the registration: a
        // `notify_waiters` reaches every `Notified` made before it.
        //
        // It loops on the flag rather than returning on the first wake,
        // because `clear` wakes waiters too (`M102.7`): an undrain clears both
        // drain signals whether or not they fired, and a session parked in a
        // read that woke for that would refuse its client as draining.
        loop {
            let notified = self.0.changes.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            if self.fired() {
                return;
            }
            notified.await;
        }
    }
}

/// Where a node listens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Addrs {
    /// The Postgres port.
    pub client: SocketAddr,
    /// The HTTP port: the probes and the admin API.
    pub admin: SocketAddr,
    /// The gossip port, where peers arrive.
    pub gossip: SocketAddr,
}

/// Both ports, already bound.
///
/// Bound before anything is served so a port already in use is a failed start
/// rather than a node that came up serving half its surface.
#[derive(Debug)]
pub struct Listeners {
    /// Where clients arrive.
    pub client: tokio::net::TcpListener,
    /// Where operators and kubelet arrive.
    pub admin: tokio::net::TcpListener,
    /// Where peers arrive.
    pub gossip: tokio::net::TcpListener,
}

impl Listeners {
    /// Binds both ports.
    ///
    /// # Errors
    ///
    /// Fails when either port cannot be bound.
    pub async fn bind(addrs: Addrs) -> std::io::Result<Self> {
        Ok(Self {
            client: bind_client(addrs.client)?,
            admin: tokio::net::TcpListener::bind(addrs.admin).await?,
            gossip: tokio::net::TcpListener::bind(addrs.gossip).await?,
        })
    }

    /// The addresses actually bound, which is what a test needs when it asked
    /// for port zero.
    ///
    /// # Errors
    ///
    /// Fails when a socket cannot report its own address.
    pub fn addrs(&self) -> std::io::Result<Addrs> {
        Ok(Addrs {
            client: self.client.local_addr()?,
            admin: self.admin.local_addr()?,
            gossip: self.gossip.local_addr()?,
        })
    }
}

/// Descriptors a node needs beyond its client connections.
///
/// Three listeners, the sidecar socket, the upstream pool, the peers, and the
/// usual handful. Deliberately generous: the point is to warn early rather
/// than to predict exactly.
const DESCRIPTOR_HEADROOM: u64 = 256;

/// Says so when the client ceiling exceeds what the process may open.
///
/// A node configured for twenty thousand clients under a soft limit of 1024
/// fails at `accept`, and the failure reads as a network fault to whoever is
/// looking. This turns it into a line in the log at start, before any client
/// arrives.
///
/// A warning rather than a refusal to start: the ceiling is a maximum, not a
/// promise, and a node that serves nine hundred clients under a limit of 1024
/// is working. Refusing to start would take a running deployment down on a
/// configuration change that had not hurt it yet.
/// How many descriptors a node with this ceiling needs, and whether it has them.
///
/// Separated from the warning so the arithmetic can be tested. `M17.4` found
/// every mutant of it surviving, including replacing the whole function with
/// nothing: a warning is invisible to a test that does not read logs, so the
/// decision had to stop being wrapped in one.
fn descriptors_are_short(limit: u64, ceiling: u32) -> Option<u64> {
    let needed = u64::from(ceiling) + DESCRIPTOR_HEADROOM;
    (limit < needed).then_some(needed)
}

fn warn_about_descriptors(ceiling: u32) {
    let Some(limit) = descriptor_limit() else {
        return;
    };
    if let Some(needed) = descriptors_are_short(limit, ceiling) {
        tracing::warn!(
            soft_limit = limit,
            max_client_conns = ceiling,
            needed,
            "the file descriptor limit is below this node's client ceiling: \
             connections past it will fail at accept, which reads as a network fault"
        );
    }
}

/// How much more quota to ask for, or `None` when this node is inside its own.
///
/// The guaranteed share needs no coordination; more than that is the leader's
/// to grant. Asking for one past what is held is deliberate: it is the smallest
/// request that changes anything, and a refusal leaves the node on its share,
/// which is the direction that cannot breach the cap.
///
/// `outside` is what this node holds to the server outside any pool: the
/// demotion and replica probes' standing connections. They occupy the cap as
/// much as a pooled one does, so they count as held. `M109.6`.
///
/// Extracted by `M17.4`, which found five mutants of this arithmetic surviving
/// inside an async function nothing could call without a cluster.
fn wants_more_quota(held: u32, outside: u32, guaranteed: u32, leased: u32) -> Option<u32> {
    let held = held.saturating_add(outside);
    (held >= guaranteed.saturating_add(leased))
        .then(|| held.saturating_sub(guaranteed).saturating_add(1))
}

/// What this node's allowance for a server leaves its pools to share.
///
/// The allowance is every connection the node may hold to that server, and a
/// probe's standing connection is one of them, so it comes off the top before
/// the pools divide the rest. `M109.6`: it used to sit outside both the pool
/// and the arithmetic, so a node whose pools reached their whole allowance
/// held one past it per probe, and a fleet at its cap held one past the cap
/// per node. Never below zero: an allowance the probes use up leaves the pools
/// nothing, which is the direction that cannot breach the cap, and the node
/// asks for more because [`wants_more_quota`] counts the probes too.
fn left_for_pools(guaranteed: u32, leased: u32, outside: u32) -> u32 {
    guaranteed.saturating_add(leased).saturating_sub(outside)
}

/// Connections and waiting clients both count as demand for an upstream slot.
fn pool_demand(stats: &PoolStats) -> u32 {
    stats
        .active
        .saturating_add(stats.idle)
        .saturating_add(stats.waiting)
}

/// `all_stats` sorts by `PoolKey`, whose first ordering field is the server.
fn pools_by_server(
    all: &mut [(PoolKey, PoolStats)],
) -> impl Iterator<Item = &mut [(PoolKey, PoolStats)]> {
    all.chunk_by_mut(|(left, _), (right, _)| left.server() == right.server())
}

/// The cap and split the document declares for a server, directly or inherited.
///
/// Direct first. Failing that, the entry for the primary this server is a
/// replica of, because a replica set is learned from a grant and an operator
/// has no way to list a host the sidecar has not named yet. Replicas of a
/// primary are provisioned alike often enough that its cap is the right guess,
/// and guessing here is bounded: the fleet still coordinates on whatever number
/// this returns.
///
/// `None` means nothing declares a cap for this server, which is a
/// misconfiguration rather than a default to invent.
pub(crate) fn declared_quota(
    config: &pgprox_core::config::Config,
    replicas: Option<&crate::replicas::ReplicaSets>,
    server: &pgprox_core::ids::ServerId,
) -> Option<pgprox_cluster::coordinator::ServerQuota> {
    let entry = config.server(server).or_else(|| {
        let primary = replicas?.primary_of(server)?;
        config.server(&primary)
    })?;
    Some(pgprox_cluster::coordinator::ServerQuota {
        cap: entry.max_connections,
        guaranteed_fraction: entry.guaranteed_fraction,
    })
}

/// Whether `server` had a pool open above zero, going into this pass.
///
/// A predicate rather than the filter inline, same reason as
/// [`something_happened`]: `M87.13`'s sweep found `&&` interchangeable with
/// `||`, `==` interchangeable with `!=`, and `>` interchangeable with `==`,
/// `<` and `>=`, all four silent because the only thing downstream of this is
/// a log line. `||` warns about every server the pool has ever heard of,
/// `!=` warns about every server except the one that just lost its cap, and
/// the three broken comparisons either warn on a pool already at zero or
/// never warn on one that was not.
fn was_previously_open(group: &[(PoolKey, PoolStats)]) -> bool {
    group.iter().any(|(_, stats)| stats.limit > 0)
}

/// Holds every pool for a server nothing declares a cap for at zero.
///
/// Refusing rather than defaulting, because the cap is the one property the
/// mission gives no graceful degradation to and a number nobody wrote down is
/// not a cap. A zero-limit pool waits rather than opening, so the symptom is
/// clients queueing on that server and the log line says which and why.
///
/// Logged on the transition rather than every tick. `apply_quota` runs once a
/// second and a misconfiguration that persists would otherwise write a line a
/// second for as long as it lasts.
fn hold_at_nothing(app: &App, group: &mut [(PoolKey, PoolStats)], server: &ServerId) {
    if was_previously_open(group) {
        tracing::warn!(
            %server,
            "no cap is declared for this server, so its pools are held at zero: \
             add it to `servers:` in the configuration document, or give the \
             primary it replicates an entry for it to inherit"
        );
    }
    apply_pool_limits(app, group, 0);
}

/// How an allowance is split across the pools it has to cover.
///
/// Max-min fairness across busy keys. Stable ordering except when capacity
/// cannot cover even one connection per key, where turns rotate each tick.
fn fair_limits(total: u32, demand: &[u32], round: usize) -> Vec<u32> {
    let mut order: Vec<_> = (0..demand.len()).filter(|&i| demand[i] > 0).collect();
    let mut shares = vec![0; demand.len()];
    if (total as usize) < order.len() {
        let start = round % order.len();
        for &i in order.iter().cycle().skip(start).take(total as usize) {
            shares[i] = 1;
        }
        return shares;
    }
    order.sort_unstable_by_key(|&i| (std::cmp::Reverse(demand[i]), i));
    let mut left = total;
    while let Some(&i) = order.last() {
        let n = u32::try_from(order.len()).unwrap_or(u32::MAX);
        if demand[i] > left / n {
            for (rank, &j) in (0_u32..).zip(&order) {
                shares[j] = left / n + u32::from(rank < left % n);
            }
            return shares;
        }
        shares[i] = demand[i];
        left -= shares[i];
        order.pop();
    }
    for (s, extra) in shares.iter_mut().zip(shares_across_pools(left, demand)) {
        *s += extra;
    }
    shares
}

#[test]
fn scarce_keys_take_turns_even_with_unequal_pressure() {
    for i in 0..6 {
        let s = fair_limits(1, &[5, 0, 50, 1], i);
        assert_eq!(s[[0, 2, 3][i % 3]], 1);
        assert_eq!(s.iter().sum::<u32>(), 1);
    }
}

/// Returns one limit per pool, in the order the demands arrived, and the sum is
/// never more than the allowance. That last clause is the whole function.
///
/// # Why this is not a division
///
/// It was `(guaranteed + leased) / keys`, floored, with `.max(1)` under it so a
/// node whose allowance divided to nothing still served somebody. The floor is
/// where the cap went. With more pools than allowance every pool got a limit of
/// 1, so a node allowed 100 connections and holding pools for 300 tenant
/// databases would open 300. The comment beside its test called that
/// "overshooting a division by one"; it overshoots by `keys - total`, which is
/// unbounded and, on the fleet this is written for, routinely a multiple.
///
/// The mission gives the cap no graceful degradation, and this is the one place
/// in the binary that could breach it while every layer beneath reported itself
/// correct: `pgprox-cluster` hands out an entitlement and holds its own
/// invariant, and the pool holds whatever limit it is given. Only the
/// arithmetic between them was wrong.
///
/// # Whole connections, handed to whoever is asking
///
/// A connection cannot be divided, so an allowance smaller than the pool count
/// cannot reach every pool. Each pool gets the floor, and the remainder goes one
/// at a time to the pools with the most demand behind them. Under an allowance
/// of 1 across 8 pools that is a single connection at whichever pool has clients
/// waiting, and zero at the other seven.
///
/// A pool given zero waits rather than opening, which is the same thing that
/// happens at a cap today and is reported the same way. It is not permanent:
/// this runs every tick, waiting clients are demand, and demand is what the
/// remainder follows. The alternative is the one the mission forbids.
///
/// Ties break by position so a fleet reading the same state twice makes the same
/// decision, rather than shuffling limits between pools each tick.
///
/// `total` is what [`left_for_pools`] says the pools may share, rather than
/// the allowance itself, since `M109.6`.
fn shares_across_pools(total: u32, demand: &[u32]) -> Vec<u32> {
    let Ok(count) = u32::try_from(demand.len()) else {
        return vec![0; demand.len()];
    };
    if count == 0 {
        return Vec::new();
    }

    let base = total / count;
    let mut shares = vec![base; demand.len()];

    // What the floor left over, handed out whole. Never more than `count - 1`
    // by construction, so this cannot loop past the end of the order below.
    let remainder = (total % count) as usize;
    if remainder == 0 {
        return shares;
    }

    let mut order: Vec<usize> = (0..demand.len()).collect();
    order.select_nth_unstable_by(remainder, |a, b| demand[*b].cmp(&demand[*a]).then(a.cmp(b)));
    for index in order.into_iter().take(remainder) {
        shares[index] += 1;
    }

    shares
}

/// The process's soft descriptor limit, if it can be read.
///
/// From `/proc`, because reading `RLIMIT_NOFILE` needs libc and this binary
/// has none: a proc read is a smaller thing to own than a new dependency on a
/// connection path. Returns `None` where the file is absent, which is every
/// platform that is not Linux and is not a reason to fail.
fn descriptor_limit() -> Option<u64> {
    parse_descriptor_limit(&std::fs::read_to_string("/proc/self/limits").ok()?)
}

/// The soft limit out of the text `/proc/self/limits` holds.
///
/// Split from the read by `M17.4`, so the column arithmetic has something to
/// assert against. The soft limit is the fourth whitespace-separated field of
/// the `Max open files` line, and the hard limit is the fifth: reading the
/// wrong one reports a ceiling this process cannot actually reach, which turns
/// the warning this feeds into the opposite of a warning.
fn parse_descriptor_limit(limits: &str) -> Option<u64> {
    limits
        .lines()
        .find(|line| line.starts_with("Max open files"))
        .and_then(|line| line.split_whitespace().nth(3))
        .and_then(|soft| soft.parse().ok())
}

/// How many connections may sit in the kernel's accept queue.
///
/// The default is 1024, and a scale run at a thousand connections overflowed
/// it: `ListenOverflows` on the node counted the drops, and the clients saw a
/// socket that closed with nothing on it, which looks exactly like a proxy
/// bug and is not one. A reconnect storm after a node restarts is the same
/// shape and is the case that matters in production.
///
/// The kernel caps this at `net.core.somaxconn`, so a deployment aiming at the
/// roadmap's 100k raises that too; asking for more than the cap is not an
/// error, it is silently trimmed.
const LISTEN_BACKLOG: u32 = 8192;

/// Binds the client port with a backlog deep enough for a connection storm.
///
/// `TcpListener::bind` does not take one, so the socket is built explicitly.
fn bind_client(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    let socket = match addr {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
    };
    // Same as `TcpListener::bind` does, and for the same reason: a node that
    // restarts must not wait out `TIME_WAIT` before it can serve again.
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    socket.listen(LISTEN_BACKLOG)
}

/// What one session needs, built from a node.
///
/// Here rather than in `serve`, because it is the one place the node's parts
/// and a session's needs meet, and two places building it would be two nodes.
#[must_use]
pub fn context(app: &App, shutdown: &Shutdown) -> Context {
    // Built here rather than inline in the struct literal below so
    // `Sessions` can be wired to it: `M90.5`, a `Registration` dropped on an
    // unclean exit releases this session's cancel key the same way it
    // already deregisters the client, and it needs a handle to do that with.
    let cancels = Arc::new(Registry::new(app.deps.node, Box::new(SystemEntropy)));
    app.sessions.wire_cancels(Arc::clone(&cancels));
    // Built before the replica sets, which read each primary's WAL position
    // from it to measure lag against `max_replica_lag`. ADR 0036.
    let primaries = Arc::new(
        crate::primary_watch::PrimaryWatches::new(
            app.deps.upstream.clone(),
            shutdown.clone(),
            Arc::clone(&app.slab),
            app.deps.invalidation.clone(),
            app.deps.topology.clone(),
        )
        .with_local(app.local_resolver.clone()),
    );
    let replicas = Arc::new(
        crate::replicas::ReplicaSets::new(
            app.deps.upstream.clone(),
            Arc::clone(&app.deps.clock),
            shutdown.clone(),
            Arc::clone(&app.slab),
        )
        .with_lag_ceiling(app.config.max_replica_lag, Arc::clone(&primaries)),
    );
    app.deps.upstream.watch_replica_caps(&replicas);

    Context {
        shadow: Some(crate::shadow::Manager::new(
            app.deps.config.watch(),
            app.deps.upstream.without_admission(),
            Arc::clone(&app.slab),
            Arc::clone(&primaries),
            Arc::clone(&replicas),
        )),
        // Present on every node and serving nobody until a document names a
        // tenant. ADR 0021 makes off the default; what makes it off is an
        // empty tenant list rather than an absent store, so an operator can
        // turn it on without a restart.
        cache: Some(Arc::clone(&app.cache) as Arc<dyn pgprox_core::cache::QueryCache>),
        slab: Arc::clone(&app.slab),
        routes: Arc::clone(&app.routes),
        recordings: Arc::clone(&app.recordings),
        statics: app.statics.clone(),
        observatory: Arc::clone(&app.observatory) as Arc<dyn pgprox_core::admin::Observatory>,
        // A node with certificates terminates TLS; one without answers `N` and
        // the handshake config decides whether that is allowed.
        tls: app
            .listener_tls
            .clone()
            .map(tokio_rustls::TlsAcceptor::from),
        // Ringing every session when they change: a session waits on its own
        // signal and asks these flags when woken. `M109.2`.
        draining: Shutdown::ringing(Arc::clone(&app.sessions)),
        closing: Shutdown::ringing(Arc::clone(&app.sessions)),
        node: app.deps.node,
        clock: Arc::clone(&app.deps.clock),
        handshake: HandshakeConfig {
            tls: app.tls_posture(),
            // The names the handshake answers with SASL rather than a token
            // request. A user not in this list is a tenant, whatever it is
            // called.
            static_users: app
                .statics
                .as_ref()
                .map(|statics| vec![statics.user().to_owned()])
                .unwrap_or_default(),
            tenant_scram: app.deps.tenant_scram,
        },
        resolver: Arc::clone(&app.deps.resolver),
        connector: Arc::clone(&app.connector),
        cancel_upstream: app.deps.upstream.without_admission(),
        pool: Arc::clone(&app.pool),
        parameters: Arc::new(ParameterCache::new()),
        sessions: Arc::clone(&app.sessions),
        cancels,
        acquire_timeout: ACQUIRE_TIMEOUT,
        login_timeout: LOGIN_TIMEOUT,
        client_idle_timeout: app.config.client_idle_timeout,
        replay_refused: app.config.replay_refused,
        unnamed_prepare_threshold: app.config.unnamed_prepare_threshold,
        unnamed_plan_slots: app.config.unnamed_plan_slots,
        peers: pgprox_core::cluster::StaticPeers::new(BTreeMap::new()),
        replicas,
        primaries,
    }
}

/// The probes for a node.
#[must_use]
pub fn probes(app: &App) -> Arc<Probes> {
    Arc::new(Probes::new(
        Arc::clone(&app.health),
        Arc::clone(&app.drain),
        Arc::clone(&app.deps.config),
        Arc::clone(&app.deps.clock),
    ))
}

/// Runs the node until the signal fires.
///
/// # Errors
///
/// Fails when a listening socket does, which means there is nothing left to
/// serve. A failure serving one client is that client's and never reaches here.
pub async fn run(app: App, listeners: Listeners, shutdown: Shutdown) -> std::io::Result<()> {
    run_with_peers(
        app,
        listeners,
        pgprox_core::cluster::StaticPeers::new(BTreeMap::new()),
        shutdown,
    )
    .await
}

type AcceptTask = tokio::task::JoinHandle<std::io::Result<()>>;
fn worker_count(value: Option<std::ffi::OsString>) -> std::io::Result<usize> {
    let Some(value) = value else { return Ok(1) };
    value
        .to_str()
        .and_then(|s| s.parse().ok())
        .filter(|n| (1..=32).contains(n))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "PGPROX_IO_WORKERS must be 1 to 32",
            )
        })
}

fn start_accepting(
    count: usize,
    listener: tokio::net::TcpListener,
    context: &Arc<Context>,
    gate: &Arc<Gate>,
    shutdown: &Shutdown,
) -> std::io::Result<(AcceptTask, crate::serve::Threads)> {
    if count > 1 {
        tracing::info!(count, "experimental current-thread I/O workers");
    }
    let (queues, threads) = crate::serve::start_workers(context, gate, count, shutdown)?;
    let accepting = tokio::spawn({
        let shutdown = shutdown.clone();
        let context = Arc::clone(context);
        let gate = Arc::clone(gate);
        async move {
            tokio::select! {
                // Accepting stops the moment the signal fires. The sessions
                // already accepted keep running: they hold transactions, and
                // ending them here is what the drain sequence exists to avoid.
                result = async {
                    if queues.is_empty() { accept_loop(listener, context, gate).await }
                    else { crate::serve::distribute(listener, queues).await }
                } => { shutdown.fire(); result },
                () = shutdown.waited() => Ok(()),
            }
        }
    });

    Ok((accepting, threads))
}

async fn join_workers(threads: crate::serve::Threads) -> std::io::Result<()> {
    if !threads.is_empty() {
        tokio::task::spawn_blocking(move || {
            for worker in threads {
                worker
                    .join()
                    .map_err(|_| std::io::Error::other("worker panicked"))??;
            }
            Ok::<(), std::io::Error>(())
        })
        .await
        .map_err(std::io::Error::other)??;
    }

    Ok(())
}

/// Runs the node, gossiping to `peers`, until the signal fires.
///
/// # Errors
///
/// As [`run`].
pub async fn run_with_peers(
    app: App,
    listeners: Listeners,
    source: Arc<dyn pgprox_core::cluster::PeerSource>,
    shutdown: Shutdown,
) -> std::io::Result<()> {
    // Set here rather than at build time: the peer table is a deployment fact
    // and `App::build` opens no sockets. A node with no peers keeps the
    // fallback it had, which is its guaranteed share.
    app.cluster
        .set_transport(Arc::new(crate::gossip::GossipTransport::new(Arc::clone(
            &source,
        ))));
    // The same source, to the one read that fans out.
    app.observatory.set_peers(Arc::clone(&source));
    warn_about_descriptors(app.config.max_client_conns);
    let gate = Arc::new(Gate::new(app.config.max_client_conns));
    let context = Arc::new(Context {
        peers: Arc::clone(&source),
        ..context(&app, &shutdown)
    });
    let count = worker_count(std::env::var_os("PGPROX_IO_WORKERS"))?;
    let (accepting, threads) =
        start_accepting(count, listeners.client, &context, &gate, &shutdown)?;
    let probes = probes(&app);
    let recovering_shadow = context
        .shadow
        .clone()
        .map(|manager| tokio::spawn(manager.recover()));

    let admin = tokio::spawn(http::serve(
        listeners.admin,
        http::router_with_shadow(
            Arc::clone(&app.observatory),
            Arc::clone(&probes),
            app.deps.node,
            Arc::clone(&app.tenants),
            Arc::clone(&app.slab),
            Arc::clone(&app.routes),
            context.shadow.clone(),
        ),
        {
            let shutdown = shutdown.clone();
            async move { shutdown.waited().await }
        },
    ));

    // The configuration is polled rather than watched, and this is the loop
    // that does it. Without it a `ConfigMap` edit reaches a running node never:
    // M4.3 built the poll and M4.4 built the validate-then-swap rule, and both
    // were reachable only from their own tests.
    let reloading = tokio::spawn({
        let source = Arc::clone(&app.deps.config);
        let shutdown = shutdown.clone();
        async move {
            tokio::select! {
                () = source.run_loop() => {}
                () = shutdown.waited() => {}
            }
        }
    });

    let gossiping = tokio::spawn({
        let shutdown = shutdown.clone();
        let cluster = Arc::clone(&app.cluster);
        // The session context is the cancel sink: it holds the registry that
        // knows which upstream connection a key names, and a second registry
        // would be a second answer to that question.
        let cancels = Arc::clone(&context) as Arc<dyn crate::gossip::CancelSink>;
        crate::gossip::serve(listeners.gossip, cluster, cancels, async move {
            shutdown.waited().await;
        })
    });

    let _ticks = ticker(
        &app,
        &context.replicas,
        &probes,
        &source,
        &Drainer {
            context: &context,
            gate: &gate,
            peers: &source,
            grace: app.config.drain_grace,
        },
        &shutdown,
    )
    .await;

    // Whatever the run loop is stopping for, the clients that are still here
    // are told rather than cut: the signal fires, and their sockets close on a
    // frame boundary in `session` rather than mid-frame.
    context.closing.fire();
    join_workers(threads).await?;

    // Both were told to stop by the same signal, so this is waiting rather than
    // stopping. A task that panicked is reported as an error rather than
    // silently ignored: the node is going away either way, but which way is the
    // difference between a clean rollout and a bug nobody saw.
    if let Ok(Err(err)) = accepting.await {
        return Err(err);
    }
    if let Ok(Err(err)) = admin.await {
        return Err(err);
    }
    if let Ok(Err(err)) = gossiping.await {
        return Err(err);
    }
    reloading.abort();
    if let Some(task) = recovering_shadow {
        task.abort();
    }
    Ok(())
}

/// The work that happens on a timer, until the signal fires.
///
/// Returns how many ticks it ran. A count rather than nothing, because the
/// work it does is reported to peers and to probes rather than returned, and a
/// loop that silently never ran would look exactly like one that did.
/// Ticks between certificate reloads.
///
/// Derived from the two constants rather than written a third time, so
/// `pgprox_tls::RELOAD_INTERVAL` is the one place the interval is decided. A
/// floor of one, because a `TICK` longer than the interval would otherwise
/// produce zero and a modulo by zero.
const TICKS_PER_RELOAD: u64 = {
    let ticks = pgprox_tls::RELOAD_INTERVAL.as_secs() / TICK.as_secs();
    if ticks == 0 { 1 } else { ticks }
};

/// Whether this tick is one that re-reads the certificate.
///
/// A pure function of the tick count so it can be tested without a runtime, a
/// clock or a file. `M24.9`.
const fn due_for_reload(ran: u64) -> bool {
    ran.is_multiple_of(TICKS_PER_RELOAD)
}

/// Re-reads the listener's certificate, if there is one.
///
/// A node with no certificate has nothing to reload, and a node whose files
/// have not changed does nothing visible. Both are silent; only a rotation and
/// a failure say anything, because a log line a minute is a log nobody reads.
///
/// A failure is logged and swallowed. Certificates are rotated by machines and
/// a half-written file is a normal thing to read: `CertReloader::reload` leaves
/// the previous certificate serving, and the next tick tries again. The same
/// is true of one outside its validity window: `M88.11`.
fn reload_certificate(
    reloader: Option<&Arc<pgprox_tls::CertReloader>>,
    now: std::time::SystemTime,
) {
    let Some(reloader) = reloader else {
        return;
    };
    match reloader.reload(now) {
        Ok(true) => tracing::info!("the listener certificate was rotated"),
        Ok(false) => {}
        Err(err) => tracing::warn!(
            %err,
            "could not re-read the listener certificate; the previous one is still serving"
        ),
    }
}

/// Moves eligible clients toward their tenant's home, within its rate limit.
fn shed_pass(app: &App, sessions: &Arc<Sessions>) -> usize {
    use pgprox_cluster::shed::{self, ShedCtx};
    use pgprox_core::cluster::ClusterCoordinator as _;

    let membership = app.cluster.membership();
    if membership.active().all(|node| node == membership.local()) {
        return 0;
    }

    let config = shed::ShedConfig::default();
    let now = app.deps.clock.now();
    let mut shed_count = 0;

    for (tenant, budget) in sessions.shedding_tenants(config.idle_threshold, now) {
        let placement = app.cluster.placement(&tenant, budget);
        let recent_sheds = sessions.recent_sheds(&tenant, now);
        // The index guarantees an idle, unpinned candidate at this age. The
        // registry checks those session conditions again when claiming it.
        let decision = shed::decide(
            &config,
            &ShedCtx {
                idle_for: config.idle_threshold,
                on_home_node: placement.on_home_node,
                home_has_headroom: placement.home_has_headroom,
                home_draining: placement.home_draining,
                pinned: false,
                in_transaction: false,
                since_membership_change: placement.since_membership_change,
                recent_sheds,
            },
        );

        if decision.is_shed() {
            let remaining = config
                .max_per_tenant_per_minute
                .saturating_sub(recent_sheds);
            shed_count +=
                sessions.shed_idle_clients(&tenant, config.idle_threshold, remaining, now);
        }
    }
    shed_count
}

/// Holds every pool to what the cluster layer says this node may have.
///
/// The invariant the whole of `pgprox-cluster` exists to protect is that
/// guaranteed plus leased never exceeds a server's cap. It was enforced in a
/// ledger nothing consulted: the pool's limit came from the configuration
/// document and the allowance was read only by the admin surface, so three
/// nodes could each open fifty connections to a server capped at sixty.
///
/// Divided between the pools that exist for that server, because a pool is one
/// database and user and the cap is per server. A node with no pool for a
/// server sets nothing: there is nothing to hold.
///
/// Less what the node holds to the server outside its pools, which is the
/// primary demotion probe and the replica poller: each keeps one connection
/// open per server it watches, and the cap counts it like any other. `M109.6`.
async fn apply_quota(
    app: &App,
    replicas: &crate::replicas::ReplicaSets,
    primaries: &crate::primary_watch::PrimaryWatches,
) {
    let config = app.deps.config.watch().borrow().clone();
    app.pool.advance_round();
    let mut all = app.pool.all_stats();
    let mut pressure = app.deps.upstream.take_quota_pressure();
    let mut requests = Vec::new();
    let mut offset = 0;
    for group in pools_by_server(&mut all) {
        let range = offset..offset + group.len();
        offset = range.end;
        let server = group[0].0.server().clone();
        let opening = pressure.remove(&server).unwrap_or_default();
        let outside = primaries
            .probes_to(&server)
            .saturating_add(replicas.probes_to(&server));

        let Some(quota) = declared_quota(&config, Some(replicas), &server) else {
            hold_at_nothing(app, group, &server);
            continue;
        };

        // Every tick, from the document currently loaded. Caps used to be
        // registered once during `App::build`, so a reload that raised or
        // lowered one never reached the cluster layer at all and the fleet went
        // on dividing the number it started with. `M70.0`.
        app.cluster.set_cap(server.clone(), quota);

        let allowance = app.cluster.allowance(&server);
        let held = group
            .iter()
            .map(|(_, stats)| pool_demand(stats))
            .fold(0, u32::saturating_add)
            .max(opening.saturating_sub(outside));
        let total = left_for_pools(allowance.guaranteed, allowance.leased, outside);
        apply_pool_limits(app, group, total);
        if let Some(want) = wants_more_quota(held, outside, allowance.guaranteed, allowance.leased)
        {
            requests.push(QuotaRequest {
                server,
                range,
                outside,
                held,
                want,
                total,
            });
        }
    }

    // Startup probes and replication can need a connection before any pool
    // exists. A zero guaranteed share must still be able to acquire a lease.
    for (server, held) in pressure {
        let Some(quota) = declared_quota(&config, Some(replicas), &server) else {
            continue;
        };
        app.cluster.set_cap(server.clone(), quota);
        let allowance = app.cluster.allowance(&server);
        if let Some(want) = wants_more_quota(held, 0, allowance.guaranteed, allowance.leased) {
            requests.push(QuotaRequest {
                server,
                range: 0..0,
                outside: 0,
                held,
                want,
                total: allowance.total(),
            });
        }
    }

    let mut requests = requests.into_iter();
    let mut pending = tokio::task::JoinSet::new();
    for request in requests.by_ref().take(MAX_QUOTA_REQUESTS) {
        pending.spawn(request_quota(Arc::clone(&app.cluster), request));
    }
    while let Some(result) = pending.join_next().await {
        if let Ok(Some((range, total))) = result
            && !range.is_empty()
        {
            apply_pool_limits(app, &mut all[range], total);
        }
        if let Some(request) = requests.next() {
            pending.spawn(request_quota(Arc::clone(&app.cluster), request));
        }
    }
}

fn apply_pool_limits(app: &App, group: &mut [(PoolKey, PoolStats)], total: u32) {
    let set = |(key, stats): &mut (PoolKey, PoolStats), limit| {
        if stats.limit != limit || app.pool.is_partitioned() {
            app.pool.set_limit(key, limit);
            stats.limit = limit;
        }
    };
    if total == 0 || group.len() == 1 {
        for entry in group {
            set(entry, total);
        }
        return;
    }
    let limits = if app.pool.is_partitioned() {
        let demand: Vec<_> = group
            .iter()
            .map(|(key, _)| app.pool.worker_demand(key))
            .collect();
        fair_limits(total, &demand, app.pool.quota_round())
    } else {
        let policy = std::env::var("PGPROX_EXPERIMENT").unwrap_or_default();
        if matches!(policy.as_str(), "adaptive" | "latency" | "narrow") {
            let demand: Vec<_> = group
                .iter()
                .map(|(key, _)| app.pool.worker_demand(key))
                .collect();
            let slow: Vec<_> = group
                .iter()
                .zip(&demand)
                .map(|((key, _), &need)| {
                    let delayed = app.pool.take_delays(key);
                    if policy == "narrow" {
                        need > total / (group.len() as u32)
                    } else {
                        delayed
                    }
                })
                .collect();
            lend(
                total,
                &demand,
                (policy != "adaptive").then_some(&slow),
                app.pool.quota_round(),
            )
        } else {
            let demand: Vec<_> = group.iter().map(|(_, stats)| pool_demand(stats)).collect();
            shares_across_pools(total, &demand)
        }
    };
    for shrink in [true, false] {
        for (entry, &limit) in group.iter_mut().zip(&limits) {
            if (limit < entry.1.limit) == shrink {
                set(entry, limit);
            }
        }
    }
}

struct QuotaRequest {
    server: ServerId,
    range: Range<usize>,
    outside: u32,
    held: u32,
    want: u32,
    total: u32,
}

async fn request_quota(
    cluster: Arc<pgprox_cluster::service::GossipCoordinator>,
    request: QuotaRequest,
) -> Option<(Range<usize>, u32)> {
    use pgprox_core::cluster::ClusterCoordinator as _;

    let QuotaRequest {
        server,
        range,
        outside,
        held,
        want,
        total,
    } = request;
    let result = cluster.request_quota(&server, want).await;
    let allowance = cluster.allowance(&server);
    match result {
        Ok(lease) => tracing::info!(
            %server,
            want,
            granted = lease.nominal_count(),
            guaranteed = allowance.guaranteed,
            leased = allowance.leased,
            "quota lease granted"
        ),
        Err(reason) => tracing::warn!(
            %server,
            want,
            held,
            outside,
            guaranteed = allowance.guaranteed,
            leased = allowance.leased,
            %reason,
            "quota lease refused: this node stays on its share"
        ),
    }
    let updated = left_for_pools(allowance.guaranteed, allowance.leased, outside);
    (updated != total).then_some((range, updated))
}

/// The tenants tracked last tick that this node no longer serves.
///
/// The live tenant census is sorted by tenant ID, so each previous tenant can
/// be checked without walking the census again.
fn tenants_to_forget(
    tracked: &[pgprox_core::ids::TenantId],
    serving: &[(pgprox_core::ids::TenantId, u32)],
) -> Vec<pgprox_core::ids::TenantId> {
    tracked
        .iter()
        .filter(|tenant| {
            serving
                .binary_search_by(|(seen, _)| seen.cmp(*tenant))
                .is_err()
        })
        .cloned()
        .collect()
}

/// What this node may gossip in `ClusterDigest::tenant_usage`.
///
/// `upstream` is already restricted to connections actually held, by
/// [`Sessions::per_tenant_upstream`]; this is the other half of the same
/// doc's restriction, to tenants this node homes. A tenant this node serves
/// clients for without being its home still needs its usage reported by
/// *its* home node, not by every node a client happened to land on — that
/// is the whole reason `home_node` exists rather than every node reporting
/// everything it sees. `M90`, cycle 6.
fn tenants_to_report(
    upstream: Vec<(pgprox_core::ids::TenantId, u32)>,
    membership: &pgprox_core::cluster::MembershipView,
) -> Vec<(pgprox_core::ids::TenantId, u32)> {
    upstream
        .into_iter()
        .filter(|(tenant, _)| membership.is_home_for(tenant))
        .collect()
}

/// Whether a gossip round left a peer unanswered.
///
/// A predicate rather than the comparison inline, for the reason
/// [`descriptors_are_short`] is one: `M17.4` found `<` interchangeable with
/// `>`, `==` and `<=` here, and a log line is still behaviour. `<=` warns
/// every round of a healthy fleet, which trains an operator to ignore the one
/// round that mattered; `>` never warns at all, and a node that has lost sight
/// of its peers falls back to its guaranteed share with nothing said.
const fn peers_went_unanswered(reached: usize, peers: usize) -> bool {
    reached < peers
}

/// Whether a shed pass did anything worth a line.
///
/// Same shape and same reason: `>=` reports "shed 0 clients" once a second on
/// every node in the fleet, and `<` never reports a shed at all, which is the
/// event an operator is looking for when a tenant's clients move.
const fn something_happened(shed: usize) -> bool {
    shed > 0
}

/// Whether an idle-timeout pass closed anything worth a line.
///
/// Same shape and same reason as [`something_happened`], kept separate
/// because `M87.13` found `>` interchangeable with `==` and `>=` here too:
/// `==` reports only when nothing closed, which is backwards, and `>=`
/// reports "closed 0 clients" every tick a client-idle timeout is configured.
const fn some_were_closed(closed: usize) -> bool {
    closed > 0
}

/// Moves clients toward their home nodes, unless this node is draining.
///
/// Never while draining: a draining node's clients are leaving anyway, and
/// shedding them toward a home node would move work twice, which is the one
/// thing a drain is supposed to avoid doing to a client that is already going.
///
/// The guard sits here rather than around the call, because `M17.4` found the
/// `!` deletable inside the tick with nothing to notice, and what that leaves
/// is the exact inversion: a draining node that sheds and a healthy one that
/// never does. Beside the operation it guards, it has something to assert.
fn shed_pass_unless_draining(app: &App, sessions: &Arc<Sessions>, draining: bool) -> usize {
    if draining {
        return 0;
    }
    shed_pass(app, sessions)
}

/// Closes clients that have been idle longer than `timeout`.
///
/// A tick-loop pass rather than a per-connection timer, for the size budget
/// `M9.23` set and `M74.0` would otherwise have spent: a `tokio::time::Sleep`
/// held across the relay loop's awaits costs roughly 176 bytes per connection,
/// whether or not that connection ever configures a timeout, because the
/// state machine's size is the union of every branch a `select!` can take.
/// The registry is inspected only when an idle timeout is configured.
///
/// Only between transactions, the same guard `shed_pass` uses and for the same
/// reason: a session holding a connection is doing something, whatever the
/// client on the other end of it is doing, and closing it mid-transaction is
/// the one thing this proxy does not do for a reason under its own control.
/// See ADR 0030.
fn idle_timeout_pass(sessions: &Arc<Sessions>, timeout: Duration, now: Instant) -> usize {
    sessions.close_expired(timeout, now)
}

/// Says so when the document in force is not the one on disk.
///
/// A node serving a stale document looks exactly like one serving the current
/// document, which is when an operator most needs to be told which they have.
/// Every tick, because the condition persists until somebody fixes the file,
/// and a single line at the moment it broke would have scrolled away.
///
/// A function for the reason [`warn_about_descriptors`] is one: `M17.4` found
/// the `!` deletable, and the inversion warns on every healthy tick and stays
/// silent on the one that matters.
fn warn_about_stale_config(healthy: bool) {
    if !healthy {
        tracing::warn!("the configuration could not be re-read: serving the last good one");
    }
}

/// What the tick needs to start or reverse a drain.
struct Drainer<'a> {
    context: &'a Arc<Context>,
    /// The admission gate, so the tick can follow the document's ceiling.
    gate: &'a Arc<Gate>,
    /// Read at the moment a drain actually starts, not at construction: a
    /// peer added after the node came up must still hear the announcement.
    /// `M90.7`.
    peers: &'a Arc<dyn pgprox_core::cluster::PeerSource>,
    grace: Duration,
}

/// Starts or reverses the drain sequence when the node's mode changes.
///
/// Driven from the tick rather than from each caller, because a drain can
/// arrive three ways: the admin API, the configuration document, and a drain
/// TTL expiring underneath both. One place that notices the state changed is
/// what stops those three paths behaving differently.
/// What a tick should do about the drain state, if anything.
///
/// Two facts and four combinations, and only the two where they disagree do
/// anything: the sequence runs when the node has been told to drain and has
/// not yet been, and reverses when it has been drained and no longer should
/// be. The other two are a node that is already in the state it should be in.
///
/// Extracted by `M17.4`. All three mutants of the conditions survived, and
/// each is a fleet-level failure with no local symptom: `||` for `&&` reruns
/// the whole drain sequence every tick of a draining node, and dropping the
/// `!` never starts it at all, so a node told to drain keeps taking traffic
/// while the operator watches for it to go quiet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainStep {
    /// Run the drain sequence.
    Start,
    /// Undo one that ran.
    Reverse,
    /// The node is already where it should be.
    Nothing,
}

const fn drain_step(draining: bool, signalled: bool) -> DrainStep {
    match (draining, signalled) {
        (true, false) => DrainStep::Start,
        (false, true) => DrainStep::Reverse,
        _ => DrainStep::Nothing,
    }
}

async fn follow_drain(app: &App, probes: &Arc<Probes>, drainer: &Drainer<'_>) {
    let step = drain_step(probes.is_draining(), drainer.context.draining.fired());

    if matches!(step, DrainStep::Start) {
        tracing::warn!(node_id = app.deps.node.get(), "draining");
        // Read now rather than once at `Drainer`'s construction: a peer added
        // after the node came up must still hear this announcement, the same
        // property `M19.3` gave `GossipTransport`, `NodeObservatory` and
        // `Context`'s cancel forwarding. `M90.7`.
        let peers: Vec<String> = drainer.peers.peers().values().cloned().collect();
        let steps = crate::drain::Drain {
            cluster: &app.cluster,
            sessions: &app.sessions,
            peers: &peers,
            draining: &drainer.context.draining,
            closing: &drainer.context.closing,
            grace: drainer.grace,
        }
        .run()
        .await;
        // The order is the property the sequence guarantees, so it is what the
        // line carries: an operator reading it afterwards can see whether the
        // fleet was told before anyone was closed.
        tracing::info!(steps = ?steps, "drained");
    } else if matches!(step, DrainStep::Reverse) {
        tracing::info!(node_id = app.deps.node.get(), "undraining");
        crate::drain::undrain(
            &app.cluster,
            &drainer.context.draining,
            &drainer.context.closing,
        );
    }
}

async fn ticker(
    app: &App,
    replicas: &Arc<crate::replicas::ReplicaSets>,
    probes: &Arc<Probes>,
    peer_source: &Arc<dyn pgprox_core::cluster::PeerSource>,
    drainer: &Drainer<'_>,
    shutdown: &Shutdown,
) -> u64 {
    let gate = &drainer.gate;
    let mut ticks = tokio::time::interval(TICK);
    let mut ran = 0;
    // The tenants reported last tick, so one that has gone can be forgotten.
    let mut tracked: Vec<pgprox_core::ids::TenantId> = Vec::new();
    loop {
        tokio::select! {
            () = shutdown.waited() => return ran,
            _ = ticks.tick() => ran += 1,
        }

        // Liveness first: a node whose gossip is failing is still alive, and
        // restarting it would drop every client on it.
        probes.beat();

        // The ceiling follows the document, because an operator raising it is
        // usually doing so while the node is refusing connections. The cache
        // follows it for the same reason and in the same place: a tenant added
        // to a ConfigMap starts being served on the next tick, and one removed
        // has its results dropped on it.
        {
            let live = app.deps.config.watch();
            let live = live.borrow();
            gate.set_ceiling(live.max_client_conns);
            app.cache.reconfigure(&live.query_cache);
            // The other half of the same section, and it goes to a different
            // place because it bounds a different resource: `max_bytes` is one
            // figure for the store, `max_entry_bytes` is a buffer held per
            // session while an answer is in flight. `M25.2`.
            app.recordings
                .set_max_bytes(live.query_cache.max_entry_bytes);
        }
        app.cluster.tick();
        app.cluster.report(
            app.sessions.len(),
            app.pool.server_usage().into_iter().collect(),
        );
        // Pauses both ways: this node's own go out in its digest, and the
        // ones live peers gossiped come back in. `M111.7`.
        let primaries = &drainer.context.primaries;
        app.cluster.report_paused(primaries.local_pauses());
        primaries.set_peer_pauses(app.cluster.paused_by_peers());
        let per_tenant = app.sessions.per_tenant();

        // `ClusterDigest::tenant_usage` is documented as upstream connections
        // per tenant this node homes, not client connections per tenant with
        // any client here — the first is what a peer compares against the
        // upstream budget it reserved for this node, and the second is
        // dominated by whatever this node happens to be multiplexing.
        // `M90`, cycle 6.
        let membership = pgprox_core::cluster::ClusterCoordinator::membership(&app.cluster);
        app.cluster.report_tenants(tenants_to_report(
            app.sessions.per_tenant_upstream(),
            &membership,
        ));

        // A tenant this node no longer serves is one it should stop reserving
        // for. Without this the tracked set only ever grows, which in a proxy
        // built for five thousand tenants is a leak with a slow fuse, and the
        // reservations it holds are capacity peers could have used.
        for tenant in tenants_to_forget(&tracked, &per_tenant) {
            app.cluster.forget_tenant(&tenant);
        }
        // Reservation tracking follows the census even if there is no peer
        // to shed toward or none of this tenant's clients is idle.
        for (tenant, _) in &per_tenant {
            if tracked.binary_search(tenant).is_err() {
                app.cluster.track_tenant(tenant.clone());
            }
        }
        tracked.clear();
        tracked.extend(per_tenant.into_iter().map(|(tenant, _)| tenant));

        warn_about_stale_config(app.deps.config.is_healthy());

        // Before the reap, so a limit that just dropped is what the reaper
        // measures against.
        replicas.reap_unused();
        apply_quota(app, replicas, &drainer.context.primaries).await;

        // Idle connections cost the database a slot for as long as the node
        // runs, so this is not housekeeping: it is the other half of the
        // promise that a quiet node holds nothing. `reap_idle` has existed
        // since M5.13 with no caller on a timer.
        // Said goodbye to rather than dropped: `M20.4`. The reaper decides
        // under a lock it may not await inside, so it hands the sockets back
        // and this is where they are told.
        crate::dial::retire(app.pool.reap_idle(&ReapConfig::default())).await;
        if let Some(local) = drainer.context.primaries.local() {
            local.forget_drained_bindings(&app.pool, &app.connector);
        }

        // After reporting, so a peer hears this tick's numbers rather than the
        // last one's, and awaited rather than spawned: a round that took longer
        // than a tick would otherwise pile up one task per second against a
        // peer that is already too slow to answer.
        //
        // Read fresh every tick rather than once at the top of `run_with_peers`:
        // a peer added after this node came up must be gossiped with too,
        // the same property `M19.3` gave the other three consumers of a
        // `PeerSource`. `M90.7`.
        let peers: Vec<String> = peer_source.peers().values().cloned().collect();
        let reached = crate::gossip::round(&peers, &app.cluster).await;
        if peers_went_unanswered(reached, peers.len()) {
            // A node that cannot see its peers falls back to its guaranteed
            // share and stops being able to lead, which shows up as capacity
            // that has gone missing. Saying so once a second is noisy; saying
            // nothing leaves the operator to infer it from a quota error.
            tracing::warn!(
                reached,
                peers = peers.len(),
                "some peers did not answer the gossip round"
            );
        }

        let shed = shed_pass_unless_draining(app, &app.sessions, probes.is_draining());
        if something_happened(shed) {
            tracing::info!(shed, "shed clients toward their home nodes");
        }

        if let Some(timeout) = app.config.client_idle_timeout {
            let closed = idle_timeout_pass(&app.sessions, timeout, app.deps.clock.now());
            if some_were_closed(closed) {
                tracing::info!(closed, "closed clients idle past the configured timeout");
            }
        }

        // Not every tick. A certificate is rotated on the order of weeks and
        // two files read a minute is a cost nobody has to reason about, where
        // two files read a second for a file that changes monthly is a thing
        // somebody eventually asks about.
        if due_for_reload(ran) {
            reload_certificate(
                app.deps.listener_certificate.as_ref(),
                app.deps.clock.wall(),
            );
        }

        // Last, so a node that has just been told to drain has already
        // reported its final numbers to the fleet.
        follow_drain(app, probes, drainer).await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    /// How long a test waits for something real to happen across a socket.
    ///
    /// Not a threshold and not a measurement. It is how long a test is willing
    /// to wait before calling a hang a hang, and every use of it drives real
    /// I/O between spawned nodes, so `start_paused` cannot help: tokio only
    /// auto-advances virtual time when every task is idle, and a socket keeps
    /// them awake.
    ///
    /// Five seconds was chosen on a twenty-core developer machine. On a
    /// two-core runner under llvm-cov instrumentation it is not enough:
    /// `a_cancel_for_a_peers_connection_is_forwarded_from_a_running_node`
    /// failed at 5.085s in CI having asserted nothing wrong, and three tests
    /// in this file had already been raised to ten seconds one at a time,
    /// which is the shape of a number nobody owns.
    ///
    /// Thirty is generous on purpose. Being generous costs one genuinely hung
    /// test thirty seconds instead of five, once. Being tight costs a red
    /// build on work that was correct, which is the expensive kind of wrong.
    const PATIENCE: Duration = Duration::from_secs(30);

    /// Waits until `check` holds, or fails after [`PATIENCE`] saying what did
    /// not happen.
    ///
    /// The alternative, and what several tests here used to do, is to sleep
    /// past a tick and then assert. That is two bets at once: that the work
    /// takes less than the guess, and that the guess is short enough to be
    /// worth paying on every run. `M81.1` lost the second one everywhere and
    /// was one loaded machine away from losing the first: `M56.0` is this
    /// repository's own record of a five-second timeout that was not enough on
    /// a two-core runner.
    ///
    /// Waiting for the event instead is faster when the machine is fast and
    /// patient when it is not, which is the only combination that is not a
    /// guess.
    async fn until<F, Fut>(what: &str, mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let deadline = std::time::Instant::now() + PATIENCE;
        while !check().await {
            assert!(std::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A peer source with nobody in it, for a `Drainer`/`ticker` under test
    /// that has no fleet to gossip with.
    fn no_peers() -> Arc<dyn pgprox_core::cluster::PeerSource> {
        pgprox_core::cluster::StaticPeers::new(std::collections::BTreeMap::new())
    }

    #[test]
    fn a_ceiling_above_the_descriptor_limit_is_reported_with_what_it_needs() {
        // `M17.4`. Every mutant of this survived, including replacing the whole
        // function with nothing, because a warning is invisible to a test that
        // does not read logs. The decision is separate from the warning now, so
        // there is something to assert.
        //
        // The headroom is the point: a node does not need one descriptor per
        // client, it needs those plus what the process already holds, so a
        // ceiling exactly equal to the limit is already short.
        assert_eq!(
            descriptors_are_short(1024, 1024),
            Some(1024 + DESCRIPTOR_HEADROOM),
            "a ceiling equal to the limit was called sufficient"
        );
        assert_eq!(
            descriptors_are_short(1024, 900),
            Some(900 + DESCRIPTOR_HEADROOM)
        );

        // And a limit with room to spare says nothing.
        assert_eq!(descriptors_are_short(65_536, 1024), None);
        assert_eq!(
            descriptors_are_short(1024 + DESCRIPTOR_HEADROOM, 1024),
            None,
            "exactly enough was reported as short"
        );
    }

    /// What one call writes to the log.
    ///
    /// `M17.4`. Every branch in this crate whose only effect is a log line was
    /// untestable, so each one's mutants survived and the argument for
    /// accepting them would have been "it only logs" — which
    /// `docs/internal/standards/observability.md` does not allow, because the line is the
    /// contract. A scoped subscriber is thread-local, so it captures the
    /// calling thread's events and leaves the process-wide one alone.
    fn logged(f: impl FnOnce()) -> String {
        use std::sync::Mutex;

        #[derive(Clone)]
        struct Sink(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
            type Writer = Self;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buffer = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Sink(Arc::clone(&buffer)))
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, f);

        let held = buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        String::from_utf8_lossy(&held).into_owned()
    }

    #[test]
    fn a_ceiling_the_process_cannot_reach_is_warned_about_and_a_reachable_one_is_not() {
        // `M17.4`: replacing this whole function with nothing survived. What
        // it does is emit one line at startup, and that line is the only
        // thing standing between an operator and a node that fails at
        // `accept` for a reason that reads as a network fault.
        let noisy = logged(|| warn_about_descriptors(u32::MAX));
        assert!(
            noisy.contains("file descriptor limit"),
            "a ceiling of four billion clients said nothing: {noisy}"
        );
        // The numbers an operator acts on, not just the prose.
        assert!(noisy.contains("max_client_conns"), "{noisy}");
        assert!(noisy.contains("needed"), "{noisy}");

        // And a ceiling this process can serve says nothing at all. A warning
        // that fires either way is one an operator learns to ignore.
        let quiet = logged(|| warn_about_descriptors(1));
        assert!(quiet.is_empty(), "a ceiling of one client warned: {quiet}");
    }

    #[test]
    fn a_node_serving_a_stale_document_says_so_and_one_serving_the_current_one_does_not() {
        // `M17.4`: the `!` on this was deletable inside the tick, and the
        // inversion warns on every healthy tick of every node in the fleet
        // while staying silent on the one node that is serving a document
        // somebody thought they had replaced. A stale node looks exactly like
        // a current one, which is why the line exists at all.
        let stale = logged(|| warn_about_stale_config(false));
        assert!(
            stale.contains("could not be re-read"),
            "a stale document said nothing: {stale}"
        );

        let current = logged(|| warn_about_stale_config(true));
        assert!(
            current.is_empty(),
            "a node serving the current document warned: {current}"
        );
    }

    #[test]
    fn a_node_asks_for_quota_only_once_it_is_at_its_allowance() {
        // The guaranteed share needs no coordination, so asking below it would
        // be a round trip for capacity the node already has.
        assert_eq!(wants_more_quota(3, 0, 10, 0), None);
        assert_eq!(wants_more_quota(9, 0, 10, 0), None);

        // At the allowance, and past it, it asks for one more than it holds
        // beyond its guarantee. One, because that is the smallest request that
        // changes anything.
        assert_eq!(wants_more_quota(10, 0, 10, 0), Some(1));
        assert_eq!(wants_more_quota(14, 0, 10, 0), Some(5));

        // A lease already granted counts toward the allowance, so a node that
        // has been given room does not immediately ask for more.
        assert_eq!(wants_more_quota(10, 0, 10, 5), None);
        assert_eq!(wants_more_quota(15, 0, 10, 5), Some(6));
    }

    #[test]
    fn a_probes_standing_connection_counts_as_held_when_asking_for_quota() {
        // `M109.6`. Pools at nine of an allowance of ten, with the demotion
        // probe holding the tenth, are at the allowance: the node asks, and
        // asks for the one past it as it would for a tenth pooled connection.
        assert_eq!(wants_more_quota(9, 1, 10, 0), Some(1));
        assert_eq!(wants_more_quota(8, 1, 10, 0), None);
        // Two probes, a primary's and a replica poller's, count as two.
        assert_eq!(wants_more_quota(8, 2, 10, 0), Some(1));
        assert_eq!(wants_more_quota(12, 2, 10, 5), None);
        assert_eq!(wants_more_quota(13, 2, 10, 5), Some(6));
    }

    #[test]
    fn the_probes_come_off_the_allowance_before_the_pools_divide_it() {
        // `M109.6`. The pools share what is left once each standing probe
        // connection has its slot, so pools plus probes never pass the
        // allowance.
        assert_eq!(left_for_pools(10, 0, 0), 10);
        assert_eq!(left_for_pools(10, 0, 1), 9);
        assert_eq!(left_for_pools(10, 5, 1), 14);
        assert_eq!(left_for_pools(10, 5, 2), 13);
        // An allowance the probes use up leaves the pools nothing rather than
        // wrapping to four billion.
        assert_eq!(left_for_pools(1, 0, 1), 0);
        assert_eq!(left_for_pools(0, 0, 1), 0);
        assert_eq!(left_for_pools(u32::MAX, 1, 0), u32::MAX);
    }

    #[test]
    fn skew_moves_unused_shares_to_busy_pools() {
        assert_eq!(fair_limits(59, &[470, 10, 10, 10], 0), vec![29, 10, 10, 10]);
        assert_eq!(fair_limits(60, &[400, 50, 40, 10], 0), vec![17, 17, 16, 10]);
    }

    #[test]
    fn an_allowance_spread_across_pools_never_sums_past_itself() {
        // The invariant, and the reason this function exists rather than a
        // division. Exhaustive where exhaustive is cheap, the way the quota
        // split's own test is, because this is the arithmetic that stands
        // between an entitlement and the cap.
        for total in 0_u32..=40 {
            for pools in 1_usize..=12 {
                // Demand varied so the remainder lands somewhere different
                // each time, since where it lands is the only thing that
                // moves between these cases.
                let demand: Vec<u32> = (0..pools)
                    .map(|i| u32::try_from(i * 7 % 5).unwrap_or(0))
                    .collect();
                let shares = shares_across_pools(total, &demand);
                assert_eq!(shares.len(), pools);
                let sum: u32 = shares.iter().sum();
                assert!(
                    sum <= total,
                    "total={total} pools={pools}: {shares:?} sums to {sum}"
                );
            }
        }
    }

    #[test]
    fn an_allowance_smaller_than_the_pool_count_goes_where_the_clients_are() {
        // `M76.0`. This case used to give every pool a limit of one, so a node
        // allowed a single connection opened eight. A connection cannot be
        // divided, so the honest answer is that seven pools wait, and the one
        // that gets it is the one with somebody queued behind it.
        let shares = shares_across_pools(1, &[0, 0, 3, 0, 0, 0, 0, 0]);
        assert_eq!(shares, vec![0, 0, 1, 0, 0, 0, 0, 0]);

        // And with nothing to choose between them it is the first, rather than
        // whichever the map happened to yield: a limit that moves between pools
        // every tick is a pool that never gets to open anything.
        assert_eq!(shares_across_pools(2, &[0, 0, 0, 0]), vec![1, 1, 0, 0]);
    }

    #[test]
    fn an_allowance_divides_evenly_where_it_can_and_strands_nothing() {
        assert_eq!(shares_across_pools(10, &[0]), vec![10]);
        assert_eq!(shares_across_pools(20, &[0, 0]), vec![10, 10]);

        // The old division floored and stranded the remainder: nine across two
        // pools was four each, and the ninth connection was allowed by the
        // cluster and offered to nobody. It goes to the busier pool now.
        assert_eq!(shares_across_pools(9, &[1, 6]), vec![4, 5]);

        // Nothing to hand out is a node that opens nothing, which is what the
        // cap says when it has nothing left. Refusing is the safe direction and
        // the only honest one.
        assert_eq!(shares_across_pools(0, &[9, 9]), vec![0, 0]);

        // No pools at all is not a special case, it is an empty answer.
        assert_eq!(shares_across_pools(50, &[]), [] as [u32; 0]);
    }

    #[test]
    fn a_servers_pools_are_its_own_and_its_count_includes_the_waiters() {
        // `M17.4`. Both loops inside `apply_quota` were untestable, and five
        // mutants lived there: either `==` filter could become `!=`, and
        // either `+` in the sum could become `-` or `*`.
        let stats = |active, idle, waiting| pgprox_core::pool::PoolStats {
            active,
            idle,
            waiting,
            limit: 50,
        };
        let key = |server, database| pgprox_core::ids::PoolKey::new(server, database, "acme_app");
        let db1 = pgprox_core::ids::ServerId::new("db-1", 5432);
        let db2 = pgprox_core::ids::ServerId::new("db-2", 5432);
        let mut all = vec![
            (key(db1.clone(), "acme"), stats(3, 4, 5)),
            (key(db2.clone(), "globex"), stats(90, 90, 90)),
            (key(db1.clone(), "initech"), stats(2, 0, 1)),
        ];
        all.sort_by(|left, right| left.0.cmp(&right.0));
        let mut groups = pools_by_server(&mut all);

        let keys = groups.next().unwrap();
        assert_eq!(keys.len(), 2, "the other server's pool was counted");
        assert!(keys.iter().all(|(key, _)| *key.server() == db1));
        // Three, four and five, then two and one. Waiters included: a caller
        // queued behind the cap is demand the leader has to hear about.
        assert_eq!(
            keys.iter()
                .map(|(_, stats)| pool_demand(stats))
                .sum::<u32>(),
            15
        );
        // And per pool as well as summed, since `M76.0` spends the allowance
        // where the demand is and cannot do that from the total alone.
        assert_eq!(
            keys.iter()
                .map(|(_, stats)| pool_demand(stats))
                .collect::<Vec<_>>(),
            vec![12, 3]
        );

        let keys = groups.next().unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0.server(), &db2);
        assert_eq!(pool_demand(&keys[0].1), 270);

        assert!(groups.next().is_none());
    }

    #[test]
    fn was_previously_open_is_this_servers_pool_and_only_above_zero() {
        // The warning belongs only to the server whose pool was above zero.
        let stats = |limit| pgprox_core::pool::PoolStats {
            active: 0,
            idle: 0,
            waiting: 0,
            limit,
        };
        let key = |server| pgprox_core::ids::PoolKey::new(server, "acme", "acme_app");
        let db1 = pgprox_core::ids::ServerId::new("db-1", 5432);
        let db2 = pgprox_core::ids::ServerId::new("db-2", 5432);

        assert!(!was_previously_open(&[]), "a missing group was open");
        let mut all = [(key(db1), stats(0)), (key(db2), stats(50))];
        let mut groups = pools_by_server(&mut all);
        assert!(
            !was_previously_open(groups.next().unwrap()),
            "a pool already at zero was open"
        );
        assert!(was_previously_open(groups.next().unwrap()));
    }

    #[test]
    fn quota_groups_10000_sorted_pools_without_allocating() {
        let mut all: Vec<_> = (0..1000)
            .flat_map(|server| {
                let endpoint = ServerId::new(format!("db-{server:04}"), 5432);
                (0..10).map(move |database| {
                    (
                        PoolKey::new(endpoint.clone(), format!("db-{database}"), "role"),
                        PoolStats::default(),
                    )
                })
            })
            .collect();
        let measured = allocation_counter::measure(|| {
            let mut visited = 0;
            for group in pools_by_server(&mut all) {
                assert_eq!(group.len(), 10);
                visited += group.len();
            }
            assert_eq!(visited, 10_000);
        });
        assert_eq!(measured.bytes_total, 0);
    }

    #[derive(Debug, Default)]
    struct SlowQuotaEndpoint {
        entered: Notify,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl pgprox_cluster::service::QuotaTransport for SlowQuotaEndpoint {
        async fn request(
            &self,
            _leader: NodeId,
            server: &ServerId,
            _holder: NodeId,
            want: u32,
        ) -> Result<pgprox_core::cluster::QuotaLease, pgprox_core::cluster::QuotaError> {
            if server.host() == "db-1" {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(pgprox_core::cluster::QuotaLease::new(
                server.clone(),
                want,
                Instant::now() + Duration::from_secs(30),
            ))
        }
    }

    #[tokio::test]
    async fn an_idle_key_yields_to_a_waiter_on_a_different_worker() {
        use pgprox_core::pool::UpstreamPool as _;
        let app = App::build(deps()).await.unwrap();
        let workers = app.pool.split_workers(2);
        let server = ServerId::new("db", 5432);
        let idle = PoolKey::new(server.clone(), "a", "role");
        let busy = PoolKey::new(server, "b", "role");
        workers[0].set_limit(&idle, 2);
        workers[1].set_limit(&busy, 0);
        let deadline = app.deps.clock.now() + Duration::from_secs(10);
        let mut request = workers[1].acquire(&busy, deadline);
        assert!(
            request
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        apply_pool_limits(&app, &mut app.pool.all_stats(), 2);
        assert_eq!(workers[0].stats(&idle).limit, 0);
        assert_eq!(workers[1].stats(&busy).limit, 2);
        drop(request);
        apply_pool_limits(&app, &mut app.pool.all_stats(), 2);
        assert_eq!(workers[0].stats(&idle).limit, 1);
        assert_eq!(workers[1].stats(&busy).limit, 1);
    }

    #[tokio::test]
    async fn a_slow_quota_endpoint_does_not_hold_back_another_pool() {
        let servers = [ServerId::new("db-1", 5432), ServerId::new("db-2", 5432)];
        let app = App::build(Deps {
            node: NodeId::new(2),
            node_name: "pgprox-2".into(),
            config: FakeConfigSource::new(Config {
                servers: servers
                    .iter()
                    .cloned()
                    .map(|server| ServerConfig {
                        server,
                        max_connections: 8,
                        guaranteed_fraction: 0.0,
                    })
                    .collect(),
                ..Config::default()
            })
            .unwrap(),
            ..deps()
        })
        .await
        .unwrap();
        let leader = pgprox_cluster::service::GossipCoordinator::new(
            NodeId::new(1),
            pgprox_cluster::coordinator::CoordinatorConfig::default(),
            Arc::new(SystemClock),
        );
        app.cluster.gossip(leader.outgoing());
        app.cluster.tick();
        let transport = Arc::new(SlowQuotaEndpoint::default());
        assert!(app.cluster.set_transport(transport.clone()));

        let [slow, fast] = servers.map(|server| PoolKey::new(server, "db", "role"));
        app.pool.set_limit(&slow, 0);
        app.pool.set_limit(&fast, 0);
        let pool = Arc::clone(&app.pool);
        let pass = tokio::spawn(async move {
            let ctx = context(&app, &Shutdown::new());
            apply_quota(&app, &ctx.replicas, &ctx.primaries).await;
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            use pgprox_core::pool::UpstreamPool as _;
            transport.entered.notified().await;
            while pool.stats(&fast).limit == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(pool.stats(&slow).limit, 0);
            assert_eq!(pool.stats(&fast).limit, 1);
        })
        .await
        .expect("the slow quota request delayed the other pool");
        transport.release.notify_one();
        pass.await.unwrap();
    }

    #[test]
    fn a_drain_step_is_taken_only_when_the_two_facts_disagree() {
        // `M17.4`: three mutants of the conditions this replaces survived.
        assert_eq!(drain_step(true, false), DrainStep::Start);
        assert_eq!(drain_step(false, true), DrainStep::Reverse);

        // Already there, both ways. Rerunning the sequence every tick is what
        // `||` for `&&` does, and the sequence tells the fleet and closes
        // clients.
        assert_eq!(drain_step(true, true), DrainStep::Nothing);
        assert_eq!(drain_step(false, false), DrainStep::Nothing);
    }

    #[test]
    fn a_tenant_that_has_gone_is_forgotten_and_one_still_here_is_not() {
        // `M17.4`. The inverted forms of this forget every tenant the node is
        // serving, which drops the reservations holding capacity for their
        // clients while those clients are still connected.
        let tenant = pgprox_core::ids::TenantId::new;
        let tracked = vec![tenant("acme"), tenant("globex"), tenant("initech")];
        let serving = vec![(tenant("globex"), 4)];

        assert_eq!(
            tenants_to_forget(&tracked, &serving),
            vec![tenant("acme"), tenant("initech")]
        );

        // Nothing tracked, nothing to forget, whatever is being served.
        assert_eq!(
            tenants_to_forget(&[], &serving),
            [] as [pgprox_core::TenantId; 0]
        );
        // And a node still serving all of them forgets none.
        let all_served: Vec<_> = tracked.iter().cloned().map(|t| (t, 1)).collect();
        assert_eq!(
            tenants_to_forget(&tracked, &all_served),
            [] as [pgprox_core::TenantId; 0]
        );
    }

    #[test]
    fn only_the_tenants_this_node_homes_are_reported() {
        // `M90`, cycle 6. `ClusterDigest::tenant_usage`'s other documented
        // restriction: gossiping every tenant this node has any client for,
        // rather than only the ones it homes, is exactly what the doc says
        // the restriction exists to avoid — a fleet's whole tenant count on
        // the wire instead of roughly `tenants / nodes`.
        let members = vec![
            pgprox_core::cluster::Member {
                id: pgprox_core::ids::NodeId::new(1),
                mode: pgprox_core::cluster::NodeMode::Active,
            },
            pgprox_core::cluster::Member {
                id: pgprox_core::ids::NodeId::new(2),
                mode: pgprox_core::cluster::NodeMode::Active,
            },
        ];
        let view =
            pgprox_core::cluster::MembershipView::new(pgprox_core::ids::NodeId::new(1), members);

        // Found rather than guessed: `home_node` is a hash, so which of two
        // fixed names lands on which node is not something to hardcode.
        let mut homed = None;
        let mut not_homed = None;
        for name in ["acme", "globex", "initech", "umbrella", "wayne", "stark"] {
            let tenant = pgprox_core::ids::TenantId::new(name);
            if view.is_home_for(&tenant) {
                homed.get_or_insert(tenant);
            } else {
                not_homed.get_or_insert(tenant);
            }
            if homed.is_some() && not_homed.is_some() {
                break;
            }
        }
        let homed = homed.expect("no candidate name landed on node 1 in a two-node fleet");
        let not_homed = not_homed.expect("every candidate name landed on node 1");

        let upstream = vec![(homed.clone(), 3), (not_homed, 1)];
        assert_eq!(tenants_to_report(upstream, &view), vec![(homed, 3)]);
    }

    #[test]
    fn the_ticks_log_gates_fire_on_the_event_and_not_on_the_quiet_case() {
        // `M17.4` found six mutants across the first two gates, every
        // relational operator interchangeable with every other, because a log
        // line is invisible to a test that does not read logs. `M87.13` added
        // a third, extracted the same way once its own sweep found the inline
        // comparison had the same three live mutants. A gate that fires on
        // the quiet case is a line a second per node, and one that never
        // fires loses the event.
        assert!(peers_went_unanswered(0, 1));
        assert!(peers_went_unanswered(2, 3));
        assert!(!peers_went_unanswered(3, 3), "a full round warned");
        assert!(!peers_went_unanswered(0, 0), "a node alone warned");

        assert!(something_happened(1));
        assert!(something_happened(9));
        assert!(!something_happened(0), "a pass that shed nothing spoke");

        assert!(some_were_closed(1));
        assert!(some_were_closed(9));
        assert!(!some_were_closed(0), "a pass that closed nothing spoke");
    }

    #[test]
    fn the_soft_descriptor_limit_is_the_fourth_column_and_not_the_hard_one() {
        // `M17.4`: `descriptor_limit` returning `Some(1)` survived, because
        // nothing had ever parsed a `/proc/self/limits` at all. The line's
        // shape is what matters: name, then soft, then hard, then units, and
        // reading the hard limit would report a ceiling this process cannot
        // reach, which turns the warning it feeds into the opposite of one.
        let limits = "Limit                     Soft Limit           Hard Limit           Units\n\
             Max open files            1024                 524288               files\n\
             Max locked memory         8388608              8388608              bytes\n";
        assert_eq!(parse_descriptor_limit(limits), Some(1024));

        // `unlimited` does not parse as a number, and a limit that cannot be
        // read is `None` rather than a guess.
        let unlimited =
            "Max open files            unlimited            unlimited            files\n";
        assert_eq!(parse_descriptor_limit(unlimited), None);
        assert_eq!(parse_descriptor_limit(""), None);
        assert_eq!(parse_descriptor_limit("Max open files\n"), None);
    }

    use super::*;
    use crate::wiring::Deps;
    use pgprox_core::auth::FakeCredentialResolver;
    use pgprox_core::clock::SystemClock;
    use pgprox_core::config::{Config, FakeConfigSource, ServerConfig};
    use pgprox_core::ids::{NodeId, ServerId};

    /// A backend on `host`, with the fields a quota test does not care about.
    fn test_backend(host: &str) -> pgprox_core::auth::Backend {
        pgprox_core::auth::Backend {
            server: ServerId::new(host, 5432),
            database: "acme".into(),
            user: "acme_app".into(),
            password: pgprox_core::secret::SecretString::new("hunter2"),
            tls: pgprox_core::auth::TlsMode::Disabled,
        }
    }

    fn deps() -> Deps {
        Deps {
            listener_tls: None,
            listener_certificate: None,
            require_tls: false,
            statics: None,
            tenant_scram: false,
            node: NodeId::new(1),
            node_name: "pgprox-1".to_owned(),
            clock: Arc::new(SystemClock),
            upstream: crate::dial::TcpUpstream::new(
                pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap(),
            ),
            config: FakeConfigSource::new(Config {
                servers: vec![ServerConfig {
                    server: ServerId::new("db-1", 5432),
                    max_connections: 10,
                    guaranteed_fraction: 0.5,
                }],
                max_client_conns: 10,
                ..Config::default()
            })
            .unwrap(),
            resolver: Arc::new(FakeCredentialResolver::new()),
            invalidation: None,
            topology: None,
        }
    }

    #[test]
    fn idle_timeout_pass_closes_only_what_has_been_idle_long_enough() {
        use pgprox_core::clock::Clock as _;
        let sessions = Sessions::new();
        let clock = pgprox_core::clock::FakeClock::new();
        let start = clock.now();

        // Idle since the start, so once the clock moves past the timeout this
        // one is a candidate.
        let stale_close = Shutdown::new();
        let _stale = sessions.register(
            pgprox_core::ids::ConnId::new(NodeId::new(1), 1),
            pgprox_core::ids::TenantId::new("acme"),
            NodeId::new(1),
            start,
            16,
            stale_close.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        clock.advance(Duration::from_secs(30));

        // Registered after the clock moved, so it has not been idle long
        // enough even though the stale one has: this is the case that proves
        // the pass reads each client's own age rather than a fleet-wide clock.
        let fresh_close = Shutdown::new();
        let _fresh = sessions.register(
            pgprox_core::ids::ConnId::new(NodeId::new(1), 2),
            pgprox_core::ids::TenantId::new("acme"),
            NodeId::new(1),
            clock.now(),
            16,
            fresh_close.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        let closed = idle_timeout_pass(&sessions, Duration::from_secs(30), clock.now());

        assert_eq!(
            closed, 1,
            "the pass closed {closed}, expected exactly the stale one"
        );
        assert!(
            stale_close.fired(),
            "the client idle long enough was not closed"
        );
        assert!(
            !fresh_close.fired(),
            "a client idle for less than the timeout was closed anyway"
        );
        assert_eq!(sessions.idle_timeouts(), 1);
    }

    #[test]
    fn idle_timeout_pass_leaves_a_session_holding_a_connection_alone() {
        // The same guard `shed_pass` uses, and for the same reason: a session
        // is doing something, whatever the client on the other end of it is
        // doing, and closing it mid-transaction is the one thing this proxy
        // does not do for a reason under its own control.
        use pgprox_core::clock::Clock as _;
        let sessions = Sessions::new();
        let clock = pgprox_core::clock::FakeClock::new();
        let conn = pgprox_core::ids::ConnId::new(NodeId::new(1), 1);
        let close = Shutdown::new();
        let _held = sessions.register(
            conn,
            pgprox_core::ids::TenantId::new("acme"),
            NodeId::new(1),
            clock.now(),
            16,
            close.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        sessions.set_state(conn, pgprox_core::admin::ClientState::Active, clock.now());
        clock.advance(Duration::from_secs(3_600));

        let closed = idle_timeout_pass(&sessions, Duration::from_secs(30), clock.now());

        assert_eq!(closed, 0);
        assert!(
            !close.fired(),
            "an active session was closed for being idle"
        );
    }

    fn loopback() -> Addrs {
        Addrs {
            client: "127.0.0.1:0".parse().unwrap(),
            admin: "127.0.0.1:0".parse().unwrap(),
            gossip: "127.0.0.1:0".parse().unwrap(),
        }
    }

    #[tokio::test]
    async fn a_running_node_serves_both_ports_and_stops_when_told() {
        let app = App::build(deps()).await.unwrap();
        let listeners = Listeners::bind(loopback()).await.unwrap();
        let addrs = listeners.addrs().unwrap();
        let shutdown = Shutdown::new();

        let running = tokio::spawn(run(app, listeners, shutdown.clone()));

        // The admin port answers.
        let mut probe = tokio::net::TcpStream::connect(addrs.admin).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(
            &mut probe,
            b"GET /readyz HTTP/1.1\r\nHost: p\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut answer = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut probe, &mut answer)
            .await
            .unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

        // And the client port is accepting, which is what a driver's connect
        // succeeding means.
        tokio::net::TcpStream::connect(addrs.client).await.unwrap();

        shutdown.fire();
        tokio::time::timeout(PATIENCE, running)
            .await
            .expect("the run loop did not return when signalled")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_signal_that_already_fired_is_observed_rather_than_waited_for() {
        // The drain sequence fires the signal before the tasks that watch it
        // have necessarily reached their await, and one that missed it would
        // hang until the grace timer.
        let shutdown = Shutdown::new();
        assert!(!shutdown.fired());
        shutdown.fire();
        assert!(shutdown.fired());

        tokio::time::timeout(PATIENCE, shutdown.waited())
            .await
            .expect("a signal that had already fired was waited on forever");
    }

    #[tokio::test]
    async fn a_signal_cleared_without_firing_does_not_wake_its_waiters() {
        // An undrain clears both drain signals whether or not they fired, and
        // every idle session waits on one of them; one woken by the clear
        // would refuse its client as draining.
        let signal = Shutdown::new();
        let waiter = tokio::spawn({
            let signal = signal.clone();
            async move { signal.waited().await }
        });
        tokio::task::yield_now().await;
        signal.clear();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "a clear woke a waiter");

        signal.fire();
        tokio::time::timeout(PATIENCE, waiter)
            .await
            .expect("a fire after a clear was not seen")
            .unwrap();
    }

    #[tokio::test]
    async fn a_node_signal_rings_every_session_waiting_on_its_own() {
        // `M109.2`. A session waits on its own signal alone and reads the
        // node-wide flags when woken, so a drain has to reach it through the
        // registry. A clear rings too, and must not finish the wait.
        let sessions = crate::sessions::Sessions::new();
        let own = Shutdown::new();
        let _registered = sessions.register(
            pgprox_core::ids::ConnId::new(pgprox_core::ids::NodeId::new(1), 1),
            pgprox_core::ids::TenantId::new("acme"),
            pgprox_core::ids::NodeId::new(1),
            Instant::now(),
            0,
            own.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        let draining = Shutdown::ringing(Arc::clone(&sessions));
        let waiter = tokio::spawn({
            let (own, draining) = (own.clone(), draining.clone());
            async move { own.waited_until(|| draining.fired()).await }
        });
        tokio::task::yield_now().await;

        draining.clear();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "a clear finished the wait");

        draining.fire();
        tokio::time::timeout(PATIENCE, waiter)
            .await
            .expect("the node's signal never reached the session's own")
            .unwrap();
        assert!(!own.fired(), "ringing a session fired its own signal");
    }

    #[tokio::test]
    async fn a_condition_already_true_is_not_waited_for() {
        let own = Shutdown::new();
        tokio::time::timeout(PATIENCE, own.waited_until(|| true))
            .await
            .expect("a condition that already held was waited on");
    }

    #[tokio::test]
    async fn a_port_already_in_use_fails_the_start() {
        // Rather than a node that came up serving half its surface.
        let held = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let taken = held.local_addr().unwrap();

        let clash = Addrs {
            client: taken,
            ..loopback()
        };
        assert!(Listeners::bind(clash).await.is_err());
    }

    #[tokio::test]
    async fn the_periodic_work_runs_and_stops_with_the_signal() {
        // A node that never ticks stops observing liveness and lease expiry,
        // and looks dead to its peers while believing itself healthy.
        let app = App::build(deps()).await.unwrap();
        let probes = probes(&app);
        let shutdown = Shutdown::new();

        let ticked = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                let context = Arc::new(context(&app, &shutdown));
                let gate = Arc::new(Gate::new(10));
                let drainer = Drainer {
                    context: &context,
                    gate: &gate,
                    peers: &no_peers(),
                    grace: Duration::from_millis(50),
                };
                ticker(
                    &app,
                    &context.replicas,
                    &probes,
                    &no_peers(),
                    &drainer,
                    &shutdown,
                )
                .await
            }
        });

        tokio::time::sleep(Duration::from_millis(1200)).await;
        shutdown.fire();

        let ran = tokio::time::timeout(PATIENCE, ticked)
            .await
            .expect("the ticker did not stop when signalled")
            .unwrap();
        assert!(ran >= 2, "the periodic work ran {ran} times in 1.2 seconds");
    }

    #[tokio::test]
    async fn two_running_nodes_learn_about_each_other() {
        // The acceptance for M6.29, driven through the run loop rather than
        // through the transport, because the failure it fixes was that nothing
        // called the transport at all.
        let first = App::build(deps()).await.unwrap();
        let second = App::build(Deps {
            node: NodeId::new(2),
            node_name: "pgprox-2".to_owned(),
            ..deps()
        })
        .await
        .unwrap();

        let (one, two) = (
            Listeners::bind(loopback()).await.unwrap(),
            Listeners::bind(loopback()).await.unwrap(),
        );
        let (one_at, two_at) = (one.addrs().unwrap(), two.addrs().unwrap());
        let shutdown = Shutdown::new();

        let cluster = Arc::clone(&first.cluster);
        let running = tokio::spawn(run_with_peers(
            first,
            one,
            pgprox_core::cluster::StaticPeers::new(BTreeMap::from([(
                NodeId::new(2),
                two_at.gossip.to_string(),
            )])),
            shutdown.clone(),
        ));
        let peer = tokio::spawn(run_with_peers(
            second,
            two,
            pgprox_core::cluster::StaticPeers::new(BTreeMap::from([(
                NodeId::new(1),
                one_at.gossip.to_string(),
            )])),
            shutdown.clone(),
        ));

        // Waited for rather than slept past. The old comment here said the
        // margin was "for a loaded machine rather than for the protocol", which
        // is the tell: a margin chosen for a machine is a number that is too
        // long on a fast one and too short on the machine it was chosen for.
        let heard = tokio::time::timeout(PATIENCE, async {
            until("", || async {
                cluster
                    .digests()
                    .iter()
                    .any(|digest| digest.node == NodeId::new(2))
            })
            .await;
        })
        .await;

        shutdown.fire();
        let _ = tokio::time::timeout(PATIENCE, running).await;
        let _ = tokio::time::timeout(PATIENCE, peer).await;

        assert!(heard.is_ok(), "a running node never heard from its peer");
    }

    #[test]
    fn worker_selection_is_explicit_and_bounded() {
        assert_eq!(worker_count(None).unwrap(), 1);
        for n in [1, 2, 32] {
            assert_eq!(worker_count(Some(n.to_string().into())).unwrap(), n);
        }
        for v in ["", "bad", "0", "33"] {
            assert!(worker_count(Some(v.into())).is_err());
        }
    }

    #[tokio::test]
    async fn stopping_the_listener_preserves_worker_sessions_until_forced_close() {
        let app = App::build(deps()).await.unwrap();
        let shutdown = Shutdown::new();
        let ctx = Arc::new(context(&app, &shutdown));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let gate = Arc::new(Gate::new(1));
        let (accepting, threads) = start_accepting(2, listener, &ctx, &gate, &shutdown).unwrap();
        // An incomplete startup keeps the session pending without a real backend.
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        until("worker did not admit the client", || async {
            gate.live() == 1
        })
        .await;
        ctx.draining.fire();
        shutdown.fire();
        accepting.await.unwrap().unwrap();
        // The process signal closed dispatch, but the drain still owns its grace.
        tokio::time::sleep(Duration::from_millis(1300)).await;
        let live = gate.live();
        ctx.closing.fire();
        tokio::time::timeout(PATIENCE, join_workers(threads))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(live, 1);
        assert_eq!(gate.live(), 0);
        drop(client);
    }

    #[tokio::test]
    async fn both_workers_share_the_client_gate_and_stop_with_the_listener() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let app = App::build(deps()).await.unwrap();
        let shutdown = Shutdown::new();
        let ctx = Arc::new(context(&app, &shutdown));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let gate = Arc::new(Gate::new(0));
        let (accepting, threads) = start_accepting(2, listener, &ctx, &gate, &shutdown).unwrap();
        assert_eq!(threads.len(), 2);
        for (round, code) in ["53300", "53300", "57P01", "57P01", "53300", "53300"]
            .into_iter()
            .enumerate()
        {
            if round == 2 {
                ctx.draining.fire();
                ctx.closing.fire();
            } else if round == 4 {
                crate::drain::undrain(&app.cluster, &ctx.draining, &ctx.closing);
            }
            assert!(!shutdown.fired());
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut packet = Vec::new();
            pgprox_proto::encode_frontend::startup_message(
                &mut packet,
                pgprox_proto::encode::PROTOCOL_3_0,
                &[("user", "acme_app")],
            );
            client.write_all(&packet).await.unwrap();
            let mut body = Vec::new();
            tokio::time::timeout(PATIENCE, client.read_to_end(&mut body))
                .await
                .unwrap()
                .unwrap();
            assert!(String::from_utf8_lossy(&body).contains(code));
        }
        shutdown.fire();
        accepting.await.unwrap().unwrap();
        ctx.closing.fire();
        tokio::time::timeout(PATIENCE, join_workers(threads))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_drain_through_the_admin_api_takes_the_node_out_of_service() {
        // End to end and in order: the probe fails, gossip says draining, and
        // the listener refuses the next client with 57P01 rather than dropping
        // its socket. Driven through the API because that is one of the three
        // ways a drain arrives, and the run loop is what makes all three
        // behave the same.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let app = App::build(deps()).await.unwrap();
        let cluster = Arc::clone(&app.cluster);
        let listeners = Listeners::bind(loopback()).await.unwrap();
        let addrs = listeners.addrs().unwrap();
        let shutdown = Shutdown::new();
        let running = tokio::spawn(run(app, listeners, shutdown.clone()));

        assert_eq!(probe(addrs.admin, "GET", "/readyz").await.0, 200);
        assert_eq!(probe(addrs.admin, "POST", "/v1/drain").await.0, 200);

        // The tick is what notices, so this waits for it to have noticed
        // rather than for long enough that it probably has.
        let admin = addrs.admin;
        until(
            "a drained node never failed its readiness probe",
            || async move { probe(admin, "GET", "/readyz").await.0 == 503 },
        )
        .await;

        let (status, body) = probe(addrs.admin, "GET", "/readyz").await;
        assert_eq!(status, 503, "{body}");

        // A second wait, and the reason it is second is the reason this test
        // says "in order". Readiness flips as soon as the API sets the state;
        // the fleet learns on the next gossip round. One wait for the first
        // event was enough to see readiness fail and too early to see the
        // digest move, which the first attempt at this conversion discovered by
        // failing here with `left: Active`.
        until("the fleet was never told", || async {
            cluster.outgoing().digest.mode == pgprox_core::cluster::NodeMode::Draining
        })
        .await;

        // A client arriving now is told why rather than having its socket
        // dropped, which every driver reports as a network fault instead.
        let mut late = tokio::net::TcpStream::connect(addrs.client).await.unwrap();
        let mut packet = Vec::new();
        pgprox_proto::encode_frontend::startup_message(
            &mut packet,
            pgprox_proto::encode::PROTOCOL_3_0,
            &[("user", "acme_app")],
        );
        late.write_all(&packet).await.unwrap();

        let mut header = [0_u8; 5];
        late.read_exact(&mut header).await.unwrap();
        let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
        let mut body = vec![0; len - 4];
        late.read_exact(&mut body).await.unwrap();

        assert_eq!(header[0], pgprox_proto::frame::Tag::ERROR_RESPONSE.get());
        let rendered = String::from_utf8_lossy(&body);
        assert!(rendered.contains("57P01"), "{rendered}");

        shutdown.fire();
        let _ = tokio::time::timeout(PATIENCE, running).await;
    }

    /// One HTTP request against the admin port.
    async fn probe(addr: SocketAddr, method: &str, path: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        socket
            .write_all(
                format!("{method} {path} HTTP/1.1\r\nHost: p\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).await.unwrap();

        let status = answer
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        (status, answer)
    }

    #[test]
    fn the_descriptor_limit_is_read_from_the_process() {
        // A node configured for more clients than it has descriptors fails at
        // `accept`, and that failure reads as a network fault. The check has
        // to see a real number for the warning to mean anything.
        let limit = descriptor_limit().expect("no /proc/self/limits on this machine");
        // `M17.4`: `> 0` let `descriptor_limit -> Some(1)` survive, and a
        // ceiling of one descriptor would warn on every node in the fleet
        // forever. Loose on purpose: what is asserted is that a real number
        // came back, not which one. No supported target sets this below 64.
        assert!(limit >= 64, "an implausible soft limit: {limit}");

        // Neither of these asserts a log line; they assert the arithmetic runs
        // on both sides of the comparison without panicking.
        warn_about_descriptors(1);
        warn_about_descriptors(u32::MAX);
    }

    #[tokio::test]
    async fn the_tick_reaps_idle_upstream_connections() {
        // M5.13 made a quiet pool drop to zero and nothing called it on a
        // timer, so it was true of the type and false of the process. A proxy
        // that never lets go holds the database's connection budget for as
        // long as it runs.
        let app = App::build(deps()).await.unwrap();
        let probes = probes(&app);
        let shutdown = Shutdown::new();
        let context = Arc::new(context(&app, &shutdown));
        let gate = Arc::new(Gate::new(10));
        let drainer = Drainer {
            context: &context,
            gate: &gate,
            peers: &no_peers(),
            grace: Duration::from_millis(50),
        };

        // Nothing to reap, which is the case worth checking here: the tick has
        // to survive an empty pool rather than the reaper being exercised
        // twice. `pgprox-pool` owns what reaping decides.
        tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                shutdown.fire();
            }
        });

        let ran = tokio::time::timeout(
            Duration::from_secs(5),
            ticker(
                &app,
                &context.replicas,
                &probes,
                &no_peers(),
                &drainer,
                &shutdown,
            ),
        )
        .await
        .expect("the tick stopped when the reaper was added");

        assert!(ran >= 1);
    }

    #[tokio::test]
    async fn a_document_that_adds_a_tenant_turns_the_cache_on_without_a_restart() {
        // `M9.13`'s acceptance. The store is built once, at startup, when no
        // tenant has opted in; what a document changes is who it serves, and
        // the tick loop is what carries that across. A node that had to be
        // restarted to start caching would make every opt-in a deploy.
        use pgprox_core::cache::QueryCache;

        let acme = pgprox_core::ids::TenantId::new("acme");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "max_client_conns: 100\n").unwrap();

        let source = pgprox_config::provider::FileSource::new(
            pgprox_config::provider::FileConfig::at(&path),
        )
        .unwrap();
        let app = App::build(Deps {
            config: Arc::clone(&source) as Arc<dyn pgprox_core::config::ConfigSource>,
            ..deps()
        })
        .await
        .unwrap();

        assert!(
            !app.cache.serves(&acme),
            "a document with no query_cache section built a node that caches"
        );

        let probes = probes(&app);
        let shutdown = Shutdown::new();
        let context = Arc::new(context(&app, &shutdown));
        let gate = Arc::new(Gate::new(10));
        let peers = no_peers();
        let drainer = Drainer {
            context: &context,
            gate: &gate,
            peers: &peers,
            grace: Duration::from_millis(50),
        };

        // The poll is what notices the file, and nothing starts it here: in a
        // running node `run` does, and this test drives the tick loop alone.
        let polling = tokio::spawn(pgprox_core::config::ConfigSource::run_loop(Arc::clone(
            &source,
        )));

        std::fs::write(
            &path,
            "max_client_conns: 100\nquery_cache:\n  tenants:\n    acme: { ttl: 5s }\n",
        )
        .unwrap();

        let turned_on = tokio::time::timeout(PATIENCE, async {
            tokio::select! {
                () = async {
                    loop {
                        if app.cache.serves(&acme) {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                } => {}
                _ = ticker(&app, &context.replicas, &probes, &peers, &drainer, &shutdown) => {}
            }
        })
        .await;

        shutdown.fire();
        polling.abort();
        turned_on.expect("a tenant added to the document never reached the running cache");
        assert!(app.cache.serves(&acme));
    }

    #[tokio::test]
    async fn the_per_answer_cap_reaches_a_running_node_from_the_document() {
        // `M25.2`. It was a `const` in `serve.rs` while `max_bytes`, the budget
        // it interacts with, was configuration that reloads live. An operator
        // who raised the budget still could not cache a larger result, and
        // nothing they could read said why.
        //
        // The same route `max_client_conns` takes to the gate, because the
        // reason is the same: `Context` is built once, and a value that only
        // reached it at startup is a value an operator restarts a pod to change.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "max_client_conns: 100\n").unwrap();

        let source = pgprox_config::provider::FileSource::new(
            pgprox_config::provider::FileConfig::at(&path),
        )
        .unwrap();
        let app = App::build(Deps {
            config: Arc::clone(&source) as Arc<dyn pgprox_core::config::ConfigSource>,
            ..deps()
        })
        .await
        .unwrap();

        let default = pgprox_core::config::QueryCacheConfig::default().max_entry_bytes;
        assert_eq!(
            app.recordings.max_bytes(),
            default,
            "a document with no query_cache section changed the bound"
        );

        let probes = probes(&app);
        let shutdown = Shutdown::new();
        let context = Arc::new(context(&app, &shutdown));
        let gate = Arc::new(Gate::new(10));
        let peers = no_peers();
        let drainer = Drainer {
            context: &context,
            gate: &gate,
            peers: &peers,
            grace: Duration::from_millis(50),
        };

        let polling = tokio::spawn(pgprox_core::config::ConfigSource::run_loop(Arc::clone(
            &source,
        )));

        std::fs::write(
            &path,
            "max_client_conns: 100\nquery_cache:\n  max_bytes: 64MiB\n  max_entry_bytes: 4MiB\n",
        )
        .unwrap();

        let raised = tokio::time::timeout(PATIENCE, async {
            tokio::select! {
                () = async {
                    loop {
                        if app.recordings.max_bytes() == 4 * 1024 * 1024 {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                } => {}
                _ = ticker(&app, &context.replicas, &probes, &peers, &drainer, &shutdown) => {}
            }
        })
        .await;

        shutdown.fire();
        polling.abort();
        raised.expect("a raised per-answer cap never reached the running recorder");
        assert_eq!(app.recordings.max_bytes(), 4 * 1024 * 1024);
    }

    #[tokio::test]
    async fn a_document_rewritten_on_disk_reaches_a_running_node() {
        // M4.3 built the poll and M4.4 built validate-then-swap, and nothing
        // started either, so a ConfigMap edit reached a running node never.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "max_client_conns: 100\n").unwrap();

        let source = pgprox_config::provider::FileSource::new(
            pgprox_config::provider::FileConfig::at(&path),
        )
        .unwrap();
        let app = App::build(Deps {
            config: Arc::clone(&source) as Arc<dyn pgprox_core::config::ConfigSource>,
            ..deps()
        })
        .await
        .unwrap();

        let watching = app.deps.config.watch();
        let listeners = Listeners::bind(loopback()).await.unwrap();
        let shutdown = Shutdown::new();
        let running = tokio::spawn(run(app, listeners, shutdown.clone()));

        std::fs::write(&path, "max_client_conns: 250\n").unwrap();

        let reloaded = tokio::time::timeout(PATIENCE, async {
            let mut watching = watching;
            loop {
                if watching.borrow_and_update().max_client_conns == 250 {
                    return;
                }
                let _ = watching.changed().await;
            }
        })
        .await;

        shutdown.fire();
        let _ = tokio::time::timeout(PATIENCE, running).await;
        reloaded.expect("a rewritten document never reached the running node");
    }

    #[tokio::test]
    async fn a_broken_document_leaves_the_previous_one_serving() {
        // A typo in a ConfigMap is routine. Taking a node with clients on it
        // down for one would make every config edit a deploy.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "max_client_conns: 100\n").unwrap();

        let source = pgprox_config::provider::FileSource::new(
            pgprox_config::provider::FileConfig::at(&path),
        )
        .unwrap();
        let app = App::build(Deps {
            config: Arc::clone(&source) as Arc<dyn pgprox_core::config::ConfigSource>,
            ..deps()
        })
        .await
        .unwrap();

        let watching = app.deps.config.watch();
        let listeners = Listeners::bind(loopback()).await.unwrap();
        let shutdown = Shutdown::new();
        let running = tokio::spawn(run(app, listeners, shutdown.clone()));

        std::fs::write(&path, "max_client_conns: not a number\n").unwrap();

        // Waited for rather than slept past. The moment worth checking is the
        // one just after the node has read the broken document and refused it,
        // and the node is what knows when that was: `is_healthy` going false is
        // the reload having been attempted and failed. Sleeping a guess instead
        // asserted "the good config survived" at a moment that might have been
        // before the bad one was ever read, which is a test that passes because
        // nothing has happened yet.
        until("a broken document was never noticed", || async {
            !source.is_healthy()
        })
        .await;

        assert_eq!(
            watching.borrow().max_client_conns,
            100,
            "a broken document replaced a good one"
        );

        shutdown.fire();
        let _ = tokio::time::timeout(PATIENCE, running).await;
    }

    #[tokio::test]
    async fn a_tenant_that_has_gone_is_forgotten_by_the_next_tick() {
        // Without this the tracked set only ever grows, which in a proxy built
        // for five thousand tenants is a leak with a slow fuse, and the
        // reservations it holds are capacity peers could have used.
        let app = App::build(deps()).await.unwrap();
        let probes = probes(&app);
        let shutdown = Shutdown::new();
        let context = Arc::new(context(&app, &shutdown));
        let gate = Arc::new(Gate::new(10));
        let drainer = Drainer {
            context: &context,
            gate: &gate,
            peers: &no_peers(),
            grace: Duration::from_millis(50),
        };

        let tenant = pgprox_core::ids::TenantId::new("acme");
        let held = app.sessions.register(
            pgprox_core::ids::ConnId::new(NodeId::new(1), 1),
            tenant.clone(),
            NodeId::new(1),
            app.deps.clock.now(),
            16,
            Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                // Two ticks: the first sees the tenant, the second sees it
                // gone. One tick could not tell the two states apart.
                tokio::time::sleep(Duration::from_millis(1100)).await;
                drop(held);
                tokio::time::sleep(Duration::from_millis(1100)).await;
                shutdown.fire();
            }
        });

        let ran = tokio::time::timeout(
            Duration::from_secs(10),
            ticker(
                &app,
                &context.replicas,
                &probes,
                &no_peers(),
                &drainer,
                &shutdown,
            ),
        )
        .await
        .expect("the tick did not stop");

        assert!(ran >= 2, "the tick ran {ran} times");
        assert!(
            !app.cluster
                .outgoing()
                .digest
                .tenant_usage
                .iter()
                .any(|(seen, _)| seen == &tenant),
            "a tenant with no sessions was still being reported"
        );
    }

    #[tokio::test]
    async fn a_peer_published_after_the_tick_loop_started_is_gossiped_with() {
        // `M90.7`. `run_with_peers` used to read the peer table once, before
        // the tick loop even started, and hand that frozen list to the
        // periodic gossip round and the drain announcement -- despite an
        // adjacent comment claiming both read "the current one... per tick".
        // A peer added after the node came up, the exact case `PeerSource`
        // exists for, was never gossiped with until a restart. `ticker` now
        // takes the source itself and reads it fresh every tick, the same
        // property `M19.3` already gave `GossipTransport`, `NodeObservatory`
        // and `Context`'s cancel forwarding.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = listener.local_addr().unwrap();
        let (caught_tx, caught_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            // A byte at all is enough: it proves this node dialled the peer,
            // whether or not a full gossip exchange follows.
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0_u8; 1];
                let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            }
            let _ = caught_tx.send(());
        });

        let app = App::build(deps()).await.unwrap();
        let probes = probes(&app);
        let shutdown = Shutdown::new();
        let context = Arc::new(context(&app, &shutdown));
        let gate = Arc::new(Gate::new(10));
        let source = pgprox_core::cluster::FakePeerSource::new(std::collections::BTreeMap::new());
        let peers: Arc<dyn pgprox_core::cluster::PeerSource> = source.clone();
        let drainer = Drainer {
            context: &context,
            gate: &gate,
            peers: &peers,
            grace: Duration::from_millis(50),
        };

        tokio::spawn({
            let source = Arc::clone(&source);
            async move {
                // After the loop has already ticked once against an empty
                // table, so this proves a later tick re-reads it live rather
                // than reusing whatever it saw on its first pass.
                tokio::time::sleep(Duration::from_millis(1100)).await;
                source.publish(std::collections::BTreeMap::from([(
                    NodeId::new(2),
                    peer_addr.to_string(),
                )]));
            }
        });

        let reached = tokio::time::timeout(PATIENCE, async {
            tokio::select! {
                _ = caught_rx => true,
                _ = ticker(&app, &context.replicas, &probes, &peers, &drainer, &shutdown) => false,
            }
        })
        .await
        .expect("neither the peer was reached nor did the tick loop stop");

        assert!(
            reached,
            "a peer published after the tick loop started was never gossiped with"
        );
    }

    #[tokio::test]
    async fn the_pools_are_held_to_what_the_cluster_layer_allows() {
        // The invariant the whole of pgprox-cluster exists to protect, which
        // was enforced in a ledger nothing consulted: the pool's limit came
        // from the configuration document and the allowance was read only by
        // the admin surface.
        let app = App::build(deps()).await.unwrap();
        let key = pgprox_core::ids::PoolKey::new(
            pgprox_core::ids::ServerId::new("db-1", 5432),
            "acme",
            "acme_app",
        );

        // A pool with a limit far above anything the cluster would allow,
        // which is what the configuration document alone would have given it.
        app.pool.set_limit(&key, 999);
        let ctx = context(&app, &Shutdown::new());
        apply_quota(&app, &ctx.replicas, &ctx.primaries).await;

        let allowance = app
            .cluster
            .allowance(&pgprox_core::ids::ServerId::new("db-1", 5432));
        let limit = app
            .pool
            .all_stats()
            .into_iter()
            .find(|(held, _)| held == &key)
            .map(|(_, stats)| stats.limit)
            .expect("the pool vanished");

        assert!(
            limit <= allowance.guaranteed + allowance.leased,
            "a pool was allowed {limit} against an allowance of {allowance:?}"
        );
        assert!(limit > 0, "a pool was allowed nothing at all");
    }

    /// One node, one server with a cap of `cap` all guaranteed to it, and the
    /// node's limit for one pool on it after a quota pass.
    async fn pool_limit_at_full_share(
        cap: u32,
        watch: impl FnOnce(&crate::serve::Context),
    ) -> (u32, u32) {
        let server = pgprox_core::ids::ServerId::new("db-1", 5432);
        let app = App::build(Deps {
            config: FakeConfigSource::new(Config {
                servers: vec![ServerConfig {
                    server: server.clone(),
                    max_connections: cap,
                    guaranteed_fraction: 1.0,
                }],
                max_client_conns: 10,
                ..Config::default()
            })
            .unwrap(),
            ..deps()
        })
        .await
        .unwrap();
        let key = pgprox_core::ids::PoolKey::new(server.clone(), "acme", "acme_app");
        app.pool.set_limit(&key, u32::MAX);

        let shutdown = Shutdown::new();
        let ctx = context(&app, &shutdown);
        watch(&ctx);
        apply_quota(&app, &ctx.replicas, &ctx.primaries).await;
        let probes = ctx.primaries.probes_to(&server) + ctx.replicas.probes_to(&server);
        shutdown.fire();

        let allowance = app.cluster.allowance(&server);
        assert_eq!(
            allowance.guaranteed + allowance.leased,
            cap,
            "the whole cap was not this node's, so the test proves nothing about it"
        );
        let limit = app
            .pool
            .all_stats()
            .into_iter()
            .find(|(held, _)| held == &key)
            .map(|(_, stats)| stats.limit)
            .expect("the pool vanished");
        (limit, probes)
    }

    #[tokio::test]
    async fn a_node_at_its_whole_cap_with_the_demotion_probe_running_holds_the_cap() {
        // `M109.6`. The probe held one connection per primary outside the
        // pool and outside the arithmetic, so a pool allowed the whole cap
        // put the server one past it. With the probe watching, the pool gets
        // the cap less one and the two together are the cap exactly.
        let (limit, probes) = pool_limit_at_full_share(10, |ctx| {
            ctx.primaries.ensure_watched(&test_backend("db-1"));
        })
        .await;
        assert_eq!(probes, 1);
        assert_eq!(limit, 9, "the pool was not left room for the probe");
        assert_eq!(limit + probes, 10);

        // The control: no probe, and the pool has the whole cap, so the one
        // above is the probe's and not a share lost somewhere else.
        let (limit, probes) = pool_limit_at_full_share(10, |_| {}).await;
        assert_eq!((limit, probes), (10, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_probe_refused_by_local_quota_does_not_make_the_primary_suspect() {
        let primary = test_backend("db-1");
        let app = App::build(Deps {
            config: FakeConfigSource::new(Config {
                servers: vec![ServerConfig {
                    server: primary.server.clone(),
                    max_connections: 1,
                    guaranteed_fraction: 0.0,
                }],
                ..Config::default()
            })
            .unwrap(),
            ..deps()
        })
        .await
        .unwrap();
        let shutdown = Shutdown::new();
        let ctx = context(&app, &shutdown);
        ctx.primaries.ensure_watched(&primary);
        for _ in 0..=crate::primary_watch::SUSPECT_AFTER {
            tokio::time::advance(crate::primary_watch::POLL_INTERVAL).await;
            tokio::task::yield_now().await;
        }
        assert!(!ctx.primaries.is_suspect(&primary.server));
        shutdown.fire();
    }

    #[tokio::test]
    async fn a_cold_dial_can_request_a_lease_before_any_pool_exists() {
        use pgprox_session::connect::Upstream as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut primary = test_backend("127.0.0.1");
        primary.server = ServerId::new("127.0.0.1", listener.local_addr().unwrap().port());
        let clock = Arc::new(pgprox_core::clock::FakeClock::new());
        let app = App::build(Deps {
            clock: Arc::clone(&clock) as Arc<dyn pgprox_core::clock::Clock>,
            config: FakeConfigSource::new(Config {
                servers: vec![ServerConfig {
                    server: primary.server.clone(),
                    max_connections: 10,
                    guaranteed_fraction: 0.0,
                }],
                ..Config::default()
            })
            .unwrap(),
            ..deps()
        })
        .await
        .unwrap();
        let shutdown = Shutdown::new();
        let ctx = context(&app, &shutdown);
        app.cluster.tick();
        clock.advance(
            pgprox_cluster::coordinator::CoordinatorConfig::default()
                .effective_lease()
                .takeover_wait
                + Duration::from_secs(1),
        );
        app.cluster.tick();

        assert!(matches!(
            app.deps.upstream.dial(&primary).await,
            Err(pgprox_core::pool::PoolError::AtCap { cap: 0, .. })
        ));
        assert!(app.pool.all_stats().is_empty());
        apply_quota(&app, &ctx.replicas, &ctx.primaries).await;
        assert_eq!(app.cluster.allowance(&primary.server).leased, 1);
        assert!(app.deps.upstream.dial(&primary).await.is_ok());
        assert!(app.deps.upstream.take_quota_pressure().is_empty());
        shutdown.fire();
    }

    #[tokio::test]
    async fn a_replica_pollers_connection_counts_against_the_replicas_cap() {
        // `M109.6`, the same overshoot on the other probe: the replica poller
        // holds a connection per replica in each generation it watches, and
        // a replica's pools share its inherited cap with it.
        let app = App::build(deps()).await.unwrap();
        let shutdown = Shutdown::new();
        let ctx = context(&app, &shutdown);
        let replica = pgprox_core::ids::ServerId::new("db-replica", 5432);
        let grant = pgprox_core::auth::Grant {
            shadow: None,
            tenant: pgprox_core::ids::TenantId::new("acme"),
            primary: test_backend("db-1"),
            replicas: vec![test_backend("db-replica")],
            pool: pgprox_core::auth::PoolHints::default(),
            ttl: Duration::from_secs(60),
            claims: pgprox_core::auth::ClaimSet::default(),
        };
        let _watch = ctx.replicas.watch_for(&grant).expect("a watch");
        let key = pgprox_core::ids::PoolKey::new(replica.clone(), "acme", "acme_app");
        app.pool.set_limit(&key, u32::MAX);

        apply_quota(&app, &ctx.replicas, &ctx.primaries).await;
        shutdown.fire();

        let allowance = app.cluster.allowance(&replica);
        let limit = app
            .pool
            .all_stats()
            .into_iter()
            .find(|(seen, _)| seen == &key)
            .map(|(_, stats)| stats.limit)
            .expect("the pool vanished");
        assert_eq!(ctx.replicas.probes_to(&replica), 1);
        assert_eq!(limit + 1, allowance.guaranteed + allowance.leased);
    }

    #[tokio::test]
    async fn a_pool_for_a_server_the_document_never_named_is_held_at_zero() {
        // `M70.0`. The loop iterated `config.servers`, so a pool whose server
        // the document does not name was never passed to `set_limit` at all: it
        // kept the default `PoolConfig` gave it and no allowance ever reached
        // it. Three nodes each holding that default is a cap nobody declared
        // being exceeded by a factor nobody chose.
        let app = App::build(deps()).await.unwrap();
        let stranger = pgprox_core::ids::PoolKey::new(
            pgprox_core::ids::ServerId::new("db-unknown", 5432),
            "acme",
            "acme_app",
        );
        app.pool.set_limit(&stranger, 50);

        let ctx = context(&app, &Shutdown::new());
        apply_quota(&app, &ctx.replicas, &ctx.primaries).await;

        let limit = app
            .pool
            .all_stats()
            .into_iter()
            .find(|(key, _)| key == &stranger)
            .map(|(_, stats)| stats.limit)
            .expect("the pool vanished");
        assert_eq!(
            limit, 0,
            "a server with no declared cap was allowed {limit} connections"
        );
    }

    #[tokio::test]
    async fn a_replica_inherits_the_cap_of_the_primary_it_replicates() {
        // The other half, and the reason zero is not simply the answer.
        // Replicas arrive from the sidecar at runtime, so an operator cannot
        // list a host it has not been told about. Holding every replica at
        // zero would make read routing configuration-impossible rather than
        // safe.
        let app = App::build(deps()).await.unwrap();
        let ctx = context(&app, &Shutdown::new());

        // A grant naming db-1, which the document does declare, and a replica
        // it does not.
        let grant = pgprox_core::auth::Grant {
            shadow: None,
            tenant: pgprox_core::ids::TenantId::new("acme"),
            primary: test_backend("db-1"),
            replicas: vec![test_backend("db-replica")],
            pool: pgprox_core::auth::PoolHints::default(),
            ttl: Duration::from_secs(60),
            claims: pgprox_core::auth::ClaimSet::default(),
        };
        let _watch = ctx.replicas.watch_for(&grant).expect("a watch");

        let key = pgprox_core::ids::PoolKey::new(
            pgprox_core::ids::ServerId::new("db-replica", 5432),
            "acme",
            "acme_app",
        );
        app.pool.set_limit(&key, 50);
        apply_quota(&app, &ctx.replicas, &ctx.primaries).await;

        let limit = app
            .pool
            .all_stats()
            .into_iter()
            .find(|(seen, _)| seen == &key)
            .map(|(_, stats)| stats.limit)
            .expect("the pool vanished");
        assert!(
            limit > 0,
            "a replica of a declared primary inherited no cap, so read routing cannot open one"
        );
        let allowance = app
            .cluster
            .allowance(&pgprox_core::ids::ServerId::new("db-replica", 5432));
        assert!(
            limit <= allowance.guaranteed + allowance.leased,
            "an inherited cap was not coordinated: {limit} against {allowance:?}"
        );
    }

    #[tokio::test]
    async fn a_cap_the_document_changes_reaches_the_cluster() {
        // Caps were registered once, during `App::build`. A reload that raised
        // or lowered one never reached the cluster layer, so the fleet went on
        // dividing the number it started with while the admin surface reported
        // the new one. `M70.0`.
        let server = pgprox_core::ids::ServerId::new("db-1", 5432);
        let source = FakeConfigSource::new(Config {
            servers: vec![ServerConfig {
                server: server.clone(),
                max_connections: 10,
                guaranteed_fraction: 0.5,
            }],
            max_client_conns: 10,
            ..Config::default()
        })
        .unwrap();
        let app = App::build(Deps {
            config: Arc::clone(&source) as Arc<dyn pgprox_core::ConfigSource>,
            ..deps()
        })
        .await
        .unwrap();
        let key = pgprox_core::ids::PoolKey::new(server.clone(), "acme", "acme_app");
        app.pool.set_limit(&key, 1);

        let before = app.cluster.allowance(&server);
        source
            .publish(Config {
                servers: vec![ServerConfig {
                    server: server.clone(),
                    max_connections: 200,
                    guaranteed_fraction: 0.5,
                }],
                max_client_conns: 10,
                ..Config::default()
            })
            .unwrap();

        let ctx = context(&app, &Shutdown::new());
        apply_quota(&app, &ctx.replicas, &ctx.primaries).await;

        let after = app.cluster.allowance(&server);
        assert!(
            after.guaranteed > before.guaranteed,
            "a raised cap did not reach the cluster: {before:?} then {after:?}"
        );
    }

    #[tokio::test]
    async fn a_client_whose_tenant_belongs_elsewhere_is_shed() {
        // M3.7 built the decision and every guard rail on it, and nothing in
        // the binary ever took one, so tenant affinity was a property of one
        // crate's tests rather than of a running fleet.
        let clock = pgprox_core::clock::FakeClock::new();
        let app = App::build(Deps {
            clock: Arc::new(clock.clone()),
            ..deps()
        })
        .await
        .unwrap();
        let close = Shutdown::new();

        // A peer, gossiping every second as the real loop does. A membership
        // of one homes every tenant here, and advancing the clock in one jump
        // would let the peer go silent and take the membership back to one.
        let peer = |round: u64| pgprox_cluster::digest::VersionedDigest {
            digest: pgprox_core::cluster::ClusterDigest {
                node: NodeId::new(2),
                ..pgprox_core::cluster::ClusterDigest::default()
            },
            version: round,
        };
        app.cluster.gossip(peer(1));
        // Ticked before anything is chosen, so the membership the selection
        // sees is the membership the assertion sees. Without it the fleet is
        // one node during selection and two after the first tick, and the
        // entitlement each node gets is divided by a different number in the
        // two places.
        app.cluster.tick();

        // Homed elsewhere *and* with room at that home, which are two
        // conditions and not one: a client is not shed toward a node that
        // cannot take it. Selecting on the first alone passed only while
        // `active_count` undercounted the fleet by one, which is the bug the
        // self-heartbeat fixed.
        let tenant = (1..200)
            .map(|n| pgprox_core::ids::TenantId::new(format!("tenant-{n}")))
            .find(|tenant| {
                // Tracked first, as in the ticker: an untracked
                // tenant has no reservation at its home and reads as having no
                // room there, which would make this loop reject every
                // candidate for a reason that has nothing to do with placement.
                app.cluster.track_tenant(tenant.clone());
                let placement = app.cluster.placement(tenant, 16);
                !placement.on_home_node && placement.home_has_headroom
            })
            .expect("no tenant of two hundred homed elsewhere with room, which is not hashing");

        let _held = app.sessions.register(
            pgprox_core::ids::ConnId::new(NodeId::new(1), 1),
            tenant,
            NodeId::new(1),
            app.deps.clock.now(),
            16,
            close.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        // Past the idle threshold and past the settle window: both guard rails
        // are about time, and a test that did not move it would be asserting
        // that they refuse rather than that the decision works.
        for round in 2..=45 {
            app.cluster.gossip(peer(round));
            clock.advance(Duration::from_secs(1));
        }
        app.cluster.tick();

        let view = app.sessions.views(app.deps.clock.now()).remove(0);
        let placement = app.cluster.placement(&view.tenant, 1);

        // A draining node leaves it alone, and this is the only place the two
        // can be compared: the same client, the same instant, the same
        // placement. `M17.4` found the `!` on this guard deletable inside the
        // tick, and the inversion is a draining node shedding clients that
        // were already leaving while a healthy one moves nobody.
        assert_eq!(
            shed_pass_unless_draining(&app, &app.sessions, true),
            0,
            "a draining node shed a client that was on its way out anyway"
        );
        assert!(!close.fired(), "a draining node asked a client to leave");
        assert_eq!(app.sessions.sheds(), 0);

        let shed = shed_pass_unless_draining(&app, &app.sessions, false);

        assert_eq!(
            shed, 1,
            "an idle client of another node's tenant was kept: idle_for={:?}, {placement:?}",
            view.since
        );
        assert!(close.fired(), "the session was never asked to leave");
        assert_eq!(app.sessions.sheds(), 1);
        assert_eq!(shed_pass(&app, &app.sessions), 0, "already closing");

        // And the next tick sees that it happened, which is what the rate
        // limit weighs. Before M6.46 this was always zero and the limit could
        // never refuse.
        assert_eq!(
            app.sessions
                .recent_sheds(&view.tenant, app.deps.clock.now()),
            1
        );
    }

    #[tokio::test]
    async fn shedding_on_a_single_node_does_not_allocate_a_client_snapshot() {
        let app = App::build(deps()).await.unwrap();
        let node = pgprox_core::cluster::ClusterCoordinator::membership(&app.cluster).local();
        let now = app.deps.clock.now();
        let tenant = pgprox_core::TenantId::new("acme");
        let _held: Vec<_> = (0..2_000)
            .map(|id| {
                app.sessions.register(
                    pgprox_core::ConnId::new(node, id),
                    tenant.clone(),
                    node,
                    now,
                    16,
                    Shutdown::new(),
                    Arc::new(AtomicBool::new(false)),
                )
            })
            .collect();

        let allocations = allocation_counter::measure(|| {
            assert_eq!(shed_pass(&app, &app.sessions), 0);
        });
        assert!(
            allocations.bytes_total <= 1_024,
            "one tenant's placement allocated {} bytes for 2,000 clients",
            allocations.bytes_total
        );
    }

    #[tokio::test]
    async fn a_client_of_a_tenant_this_node_homes_is_kept() {
        // Moving it achieves nothing, and every move costs a reconnect.
        let app = App::build(deps()).await.unwrap();
        let close = Shutdown::new();
        // A node is in the membership because somebody gossiped about it, and
        // a node does not gossip to itself, so without this the fleet has no
        // members and no tenant has a home at all.
        app.cluster.gossip(pgprox_cluster::digest::VersionedDigest {
            digest: pgprox_core::cluster::ClusterDigest {
                node: NodeId::new(1),
                ..pgprox_core::cluster::ClusterDigest::default()
            },
            version: 1,
        });

        let tenant = (1..200)
            .map(|n| pgprox_core::ids::TenantId::new(format!("tenant-{n}")))
            .find(|tenant| app.cluster.placement(tenant, 16).on_home_node)
            .expect("a fleet of one homes every tenant");

        let _held = app.sessions.register(
            pgprox_core::ids::ConnId::new(NodeId::new(1), 1),
            tenant,
            NodeId::new(1),
            app.deps.clock.now(),
            16,
            close.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        assert_eq!(shed_pass(&app, &app.sessions), 0);
        assert!(!close.fired());
    }

    #[tokio::test]
    async fn a_session_context_carries_the_node_s_own_parts() {
        // Two pools or two connectors would mean the grant path teaching one
        // and the sessions using the other.
        let app = App::build(deps()).await.unwrap();
        let context = context(&app, &Shutdown::new());

        assert!(Arc::ptr_eq(&context.pool, &app.pool));
        assert!(Arc::ptr_eq(&context.connector, &app.connector));
        assert!(Arc::ptr_eq(&context.sessions, &app.sessions));
    }

    #[tokio::test]
    async fn a_cancel_for_a_peers_connection_is_forwarded_from_a_running_node() {
        // `M17.4`: deleting `peers` from the `Context` this builds survived.
        // The peer table reaches three places from here, and two of them are
        // separate calls that a test could see: the quota transport and the
        // observatory. The third is this field, and it is the one the serving
        // path reads, so a node built without it accepts a cancel for another
        // pod and drops it. Cancelling a query then works one time in N, which
        // is the exact defect `M6.30` fixed and nothing would have caught its
        // return.
        //
        // The peer is a plain listener rather than a second node: what is
        // under test is that this node forwards at all, and the forwarded
        // message is a line on the gossip socket.
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_at = peer.local_addr().unwrap();
        // Every connection, not the first. The node's own gossip round dials
        // this same address once a tick, so the first thing to arrive is
        // whichever of the two the scheduler ran: taking one connection and
        // asserting on one line made this test fail about one run in eight,
        // with a digest where the cancel should have been. `M17.5` is the
        // reason that was checked rather than shipped.
        let (caught, catch) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((socket, _)) = peer.accept().await {
                let caught = caught.clone();
                tokio::spawn(async move {
                    let (read, mut write) = tokio::io::split(socket);
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        // Recorded before answering, and the order is the whole
                        // point. `gossip::forward` connects, writes the cancel,
                        // flushes and drops the stream, so by the time this
                        // replies the far end is often already gone and the
                        // write fails with a broken pipe. Answering first meant
                        // returning on that failure and discarding the line
                        // just read, which is the one the test is waiting for.
                        //
                        // It passed locally because a write to a socket the
                        // peer has closed succeeds until the RST lands, and it
                        // failed every time on a GitHub runner, where it does
                        // not. `M56.0` raised the timeout from five seconds to
                        // thirty on the theory that the runner was slow; the
                        // test then failed at exactly thirty, which is what
                        // ruled slowness out and pointed here. `M57.0`.
                        if caught.send(line).is_err() {
                            return;
                        }
                        // Answered like a peer, not just recorded. A listener
                        // that accepts and says nothing makes every gossip
                        // round wait out `PEER_TIMEOUT`, and the node is inside
                        // one when the shutdown lands: that alone was two to
                        // five seconds of this test, which is `M17.7`'s whole
                        // subject.
                        //
                        // A failed reply ends this connection and nothing else.
                        // The cancel path never reads one, and a digest round
                        // whose peer has hung up has no answer to wait for.
                        let digest = br#"{"kind":"digest","node":2,"mode":"active","version":1,"client_conns":0,"upstream_conns":[],"tenant_usage":[]}"#;
                        if write.write_all(digest).await.is_err()
                            || write.write_all(b"\n").await.is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });

        let app = App::build(deps()).await.unwrap();
        let listeners = Listeners::bind(loopback()).await.unwrap();
        let addrs = listeners.addrs().unwrap();
        let shutdown = Shutdown::new();
        let running = tokio::spawn(run_with_peers(
            app,
            listeners,
            pgprox_core::cluster::StaticPeers::new(BTreeMap::from([(
                NodeId::new(2),
                peer_at.to_string(),
            )])),
            shutdown.clone(),
        ));

        // A key node 2 issued, arriving at node 1. A `CancelRequest` carries
        // no startup packet and gets no answer, so the socket is all it is.
        let conn = pgprox_core::ids::ConnId::new(NodeId::new(2), 0x00AB_CDEF);
        let (process_id, secret) = pgprox_proto::backend::key_from_conn_id(conn);
        let mut packet = Vec::new();
        pgprox_proto::encode_frontend::cancel_request(&mut packet, process_id, secret);

        let mut client = tokio::net::TcpStream::connect(addrs.client).await.unwrap();
        client.write_all(&packet).await.unwrap();

        let mut catch = catch;
        let forwarded = tokio::time::timeout(PATIENCE, async {
            while let Some(line) = catch.recv().await {
                if line.contains(r#""kind":"cancel""#) {
                    return line;
                }
            }
            unreachable!("the peer listener stopped before the cancel arrived")
        })
        .await
        .expect("the cancel was never forwarded to the peer");

        assert_eq!(
            forwarded, r#"{"kind":"cancel","node":2,"secret":11259375}"#,
            "the forwarded cancel named the wrong connection"
        );

        drop(client);
        shutdown.fire();
        let _ = tokio::time::timeout(PATIENCE, running).await;
    }
    #[test]
    fn the_certificate_is_re_read_on_a_minute_rather_than_a_tick() {
        // `M24.9`. Two small files a minute is a cost nobody has to reason
        // about; two files a second, for a file that changes monthly, is a
        // thing somebody eventually asks about.
        assert_eq!(
            TICKS_PER_RELOAD,
            pgprox_tls::RELOAD_INTERVAL.as_secs() / TICK.as_secs(),
            "the two constants disagree, so the interval is decided twice"
        );
        const {
            assert!(TICKS_PER_RELOAD > 1, "every tick re-reads the certificate");
        }

        assert!(due_for_reload(0));
        assert!(due_for_reload(TICKS_PER_RELOAD));
        assert!(due_for_reload(TICKS_PER_RELOAD * 2));
        for ran in 1..TICKS_PER_RELOAD {
            assert!(!due_for_reload(ran), "tick {ran} re-read the certificate");
        }
    }

    #[tokio::test]
    async fn a_rotated_certificate_reaches_a_running_listener() {
        // The wiring half. `pgprox-tls` proves the reloader notices a rewrite;
        // this proves the node asks it to. Until `M24.9` nothing did, and
        // architecture.md had credited the crate with hot reload since M-1.
        let dir = std::env::temp_dir().join(format!("pgprox-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        write_cert(&cert_path, &key_path, "before.example");

        let reloader =
            pgprox_tls::CertReloader::new(&cert_path, &key_path, std::time::SystemTime::now())
                .unwrap();
        let before = reloader.serving();

        // What the tick does, on a tick that is due.
        reload_certificate(Some(&reloader), std::time::SystemTime::now());
        assert_eq!(reloader.serving(), before, "nothing changed and it changed");

        write_cert(&cert_path, &key_path, "after.example");
        reload_certificate(Some(&reloader), std::time::SystemTime::now());
        assert_ne!(
            reloader.serving(),
            before,
            "the tick did not carry the rotation to the listener"
        );

        // A node with no certificate has nothing to reload, and must not
        // panic on the tick that would have.
        reload_certificate(None, std::time::SystemTime::now());

        // A half-written file leaves the previous certificate serving rather
        // than taking the listener down.
        let rotated = reloader.serving();
        std::fs::write(&cert_path, b"-----BEGIN CERTIFICATE-----\nhalf").unwrap();
        reload_certificate(Some(&reloader), std::time::SystemTime::now());
        assert_eq!(
            reloader.serving(),
            rotated,
            "a half-written rotation took the live certificate with it"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Writes a self-signed certificate and its key to two paths.
    fn write_cert(cert_path: &std::path::Path, key_path: &std::path::Path, name: &str) {
        let cert = rcgen::generate_simple_self_signed(vec![name.into()]).unwrap();
        std::fs::write(cert_path, cert.cert.pem()).unwrap();
        std::fs::write(key_path, cert.signing_key.serialize_pem()).unwrap();
    }
}

#[test]
fn lending_preserves_reserves_and_reclaims_on_latency() {
    let d = [470, 10, 10, 10];
    assert_eq!(lend(60, &d, None, 0), [24, 12, 12, 12]);
    assert_eq!(lend(60, &d, Some(&[false; 4]), 0), [15; 4]);
    assert_eq!(
        lend(60, &d, Some(&[true, false, false, false]), 0),
        [18, 14, 14, 14]
    );
    assert_eq!(
        lend(60, &d, Some(&[true, true, false, false]), 0),
        [17, 15, 14, 14]
    );
    assert_eq!(lend(60, &[125; 4], None, 0), [15; 4]);
    for total in 0..100 {
        for mode in [None, Some(&[true, false, false, false][..])] {
            let a = lend(total, &d, mode, 0);
            assert_eq!(a.iter().sum::<u32>(), total);
            if total >= 4 {
                assert!(a.iter().all(|n| *n > 0));
            }
        }
    }
}

fn lend(total: u32, d: &[u32], slow: Option<&[bool]>, round: usize) -> Vec<u32> {
    let mut base = shares_across_pools(total, d);
    if d.is_empty() || (total as usize) < d.len() {
        return fair_limits(total, d, round);
    }
    let mut excess = Vec::with_capacity(d.len());
    let mut spare = 0;
    for (i, &need) in d.iter().enumerate() {
        let allowance = base[i];
        let delayed = slow.is_some_and(|v| v[i]);
        let budget = if slow.is_some() {
            u32::from(!delayed && allowance > 1)
        } else {
            allowance / 4
        };
        let donate = allowance.saturating_sub(need).min(budget);
        spare += donate;
        base[i] -= donate;
        excess.push(if slow.is_none() || delayed {
            need.saturating_sub(allowance)
        } else {
            0
        });
    }
    if spare == 0 || !excess.iter().any(|&v| v > 0) {
        return shares_across_pools(total, d);
    }
    let wanted = excess.iter().copied().fold(0u32, u32::saturating_add);
    // Leave equal limits when aggregate shortage is too small for a full loan.
    if wanted < spare {
        return shares_across_pools(total, d);
    }
    for (b, add) in base.iter_mut().zip(fair_limits(spare, &excess, round)) {
        *b += add;
    }
    base
}
