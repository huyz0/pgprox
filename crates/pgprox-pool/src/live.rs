//! The async pool: waiting, deadlines, and the [`UpstreamPool`]
//! implementation.
//!
//! [`crate::pool::Pool`] decides; this waits. Keeping them apart is what lets
//! every rule about caps and releases be tested without a runtime, and leaves
//! this layer small enough to reason about on its own.
//!
//! # Woken, not polled
//!
//! A returned connection is reserved for the oldest queued request
//! before waking its task. Cold opens also listen for idle connections
//! while waiting for a per-server handshake permit.

//! # The lock is never held across an await
//!
//! It is a `std::sync::Mutex`, taken to make a decision and released before
//! anything suspends. That is not just a deadlock argument: holding it across a
//! connect would serialise every acquire on the node behind one slow upstream.
//!
//! # Cancellation
//!
//! A client that disconnects mid-wait drops the acquire future. Everything a
//! waiter touches is therefore restored by a guard rather than by code after
//! the await, because that code does not run. The waiter count is the visible
//! case, and a reserved connection slot is the expensive one.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};
use std::time::Instant;

use pgprox_core::clock::Clock;
use pgprox_core::hash::{IssuedIds, Prehashed};
use pgprox_core::ids::{PoolKey, ServerId};
use pgprox_core::pool::{
    ConnectionRelease, PoolError, PoolStats, ReleaseOutcome, UpstreamGuard, UpstreamId,
    UpstreamPool,
};
use tokio::sync::{Notify, Semaphore, SemaphorePermit};

use crate::pool::{Acquired, Pool, PoolConfig};
use crate::reap::ReapConfig;

/// Opens upstream connections.
///
/// The one piece of real I/O, kept behind a trait so the pool's own behaviour
/// is testable against a fake that fails, hangs or succeeds on demand.
#[async_trait::async_trait]
pub trait Connector: Send + Sync + fmt::Debug {
    /// What an open connection is. A socket in production.
    type Connection: Send + 'static;

    /// Opens one.
    ///
    /// # Errors
    ///
    /// Fails when the upstream refuses, is unreachable, or rejects the
    /// credentials.
    async fn connect(&self, key: &PoolKey) -> Result<Self::Connection, PoolError>;

    /// Closes a connection the pool has taken back to make room for another
    /// key. `M141.2`. The default drops it; a connector that can say goodbye
    /// to its server first should, so the server does not log a vanished
    /// client for what is routine housekeeping.
    async fn retire(&self, connection: Self::Connection) {
        drop(connection);
    }
}

/// So a caller can hold its own handle on the connector while the pool holds
/// one too.
///
/// The composition root needs both: the pool opens connections through it, and
/// the grant path teaches it which backend a key means. Without this the two
/// would need two connectors and only one of them would know anything.
#[async_trait::async_trait]
impl<C: Connector> Connector for Arc<C> {
    type Connection = C::Connection;

    async fn connect(&self, key: &PoolKey) -> Result<Self::Connection, PoolError> {
        (**self).connect(key).await
    }

    async fn retire(&self, connection: Self::Connection) {
        (**self).retire(connection).await;
    }
}

/// Per-key state: the decisions and the payloads.
struct Keyed<C> {
    turn: usize,
    epoch: usize,
    peak: u32,
    previous: u32,
    pool: Pool,
    /// Open connections by id. The pool tracks that they exist; this holds
    /// them.
    ///
    /// [`IssuedIds`] rather than the default hasher. `UpstreamId` is a counter
    /// `Pool` increments, so no peer chooses a key here and there is nothing
    /// for `SipHash`'s per-process seed to defend against. `pgprox_core::hash`
    /// states the rule and names the keys it does not cover, `PoolKey` among
    /// them. `M30.3`.
    connections: HashMap<UpstreamId, C, IssuedIds>,
    queue: Queue<C>,
}

impl<C> Keyed<C> {
    /// Whether this key holds nothing and nobody is in it.
    ///
    /// Both halves, because the two maps can disagree: a payload the reaper
    /// took out leaves the pool's own count at zero a moment before the
    /// connection map is empty.
    fn is_unused(&self) -> bool {
        self.pool.is_unused() && self.connections.is_empty()
    }
}

/// What [`LivePool::take_warm`] hands over: the guard, and the payload when
/// it was still there to take.
pub type Warm<C> = (UpstreamGuard, Option<C>);

/// A relay checkout. Discard on drop unless explicitly recycled at idle.
#[derive(Debug)]
pub struct Lease<C> {
    bucket: Arc<Bucket<C>>,
    id: Option<UpstreamId>,
}

impl<C> Lease<C> {
    /// Pool identity for cancellation and routing.
    pub fn key(&self) -> &PoolKey {
        &self.bucket.key
    }

    /// Return a clean socket only at a reusable transaction boundary.
    pub fn recycle(mut self, socket: C) {
        if let Some(id) = self.id.take() {
            let now = self.bucket.clock.now();
            let mut entry = self.bucket.lock();
            let kept = entry.give_back(id, ReleaseOutcome::Reusable, now);
            self.bucket.dispatch(entry, kept.then_some((id, socket)));
        }
    }
}

impl<C> Drop for Lease<C> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let now = self.bucket.clock.now();
            let mut entry = self.bucket.lock();
            entry.give_back(id, ReleaseOutcome::Discard, now);
            self.bucket.dispatch(entry, None);
        }
    }
}

// A lost batch of idle sockets can make many tenant pools redial the same
// PostgreSQL server together. Bound simultaneous startup and authentication
// so the burst does not crowd out work on healthy sockets.
const MAX_OPENING_PER_SERVER: usize = 16;

enum OpenAdmission<'a> {
    Warm(UpstreamId),
    Permit(SemaphorePermit<'a>),
}

type Directory<C> = HashMap<PoolKey, Arc<Bucket<C>>, Prehashed>;

/// An idle connection chosen for eviction: when it went idle, its bucket and
/// its id. `M141.2`.
type Victim<C> = (Instant, Arc<Bucket<C>>, UpstreamId);

/// Guards return directly to the originating bucket.
struct Bucket<C> {
    key: PoolKey,
    state: Mutex<Keyed<C>>,
    available: Notify,
    clock: Arc<dyn Clock>,
}

impl<C> Bucket<C> {
    fn lock(&self) -> MutexGuard<'_, Keyed<C>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<C> fmt::Debug for Bucket<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PoolBucket")
    }
}

/// An upstream pool over a connector.
pub struct LivePool<K: Connector> {
    round: std::sync::atomic::AtomicUsize,
    shards: std::sync::OnceLock<Vec<Arc<Self>>>,
    quota_managed: bool,
    connector: K,
    clock: Arc<dyn Clock>,
    /// Draws the roll `pgprox_core::retry::backoff` turns into a delay.
    /// Never read when `config.retry.attempts` is zero, which is the default.
    jitter: Arc<dyn crate::jitter::Jitter>,
    config: PoolConfig,
    /// On [`Prehashed`]: a `PoolKey` carries the seeded hash it was built
    /// with, so a lookup here hashes nothing. `M103`.
    keyed: RwLock<Directory<K::Connection>>,
    /// How many keys `keyed` holds, stored under its write lock, so a reader
    /// that only needs the count takes no lock. `M108.6`.
    keys: std::sync::atomic::AtomicUsize,
    /// Independent of the per-key connection cap, and only consulted on a
    /// cold open. The server handles startup for all its databases.
    opening_by_server: OpeningBudget,
    /// Waiters woken that found nothing and parked again.
    ///
    /// The number that says whether the pool is doing wasted work, and the
    /// only way to see the difference between waking one waiter per released
    /// connection and waking all of them: both leave the same number of
    /// callers queued afterwards, and only this says how many were disturbed
    /// getting there. See `M7.58`.
    futile: std::sync::atomic::AtomicU64,
    /// Idle connections closed to make room for another key. `M141.2`.
    evicted: std::sync::atomic::AtomicU64,
}

/// Hand-written rather than derived, because deriving would require the
/// caller's connection type to be `Debug` and a socket has no business being
/// printable. It also keeps a payload out of any log line by construction.
impl<K: Connector + 'static> fmt::Debug for LivePool<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keys = self.directory().len();
        f.debug_struct("LivePool")
            .field("connector", &self.connector)
            .field("pools", &keys)
            .finish_non_exhaustive()
    }
}

type OpeningBudget = Arc<Mutex<HashMap<ServerId, Arc<Semaphore>>>>;

// Reserve one per busy worker, then apportion by residual demand.
fn worker_limits(limit: u32, demand: &[u32], turn: &mut usize) -> Vec<u32> {
    let mut busy: Vec<_> = (0..demand.len()).filter(|&i| demand[i] > 0).collect();
    let mut shares = vec![0; demand.len()];
    if busy.is_empty() {
        let count = u32::try_from(demand.len()).unwrap_or(32);
        for (i, share) in (0_u32..).zip(&mut shares) {
            *share = limit / count + u32::from(i < limit % count);
        }
        return shares;
    }
    let count = u32::try_from(busy.len()).unwrap_or(32);
    if limit < count {
        for _ in 0..limit {
            shares[busy[*turn % busy.len()]] = 1;
            *turn = (*turn + 1) % busy.len();
        }
        return shares;
    }
    let left = limit - count;
    let weight = |i: usize| u64::from(demand[i] - 1);
    let sum: u64 = busy.iter().map(|&i| weight(i)).sum();
    if let Some(extra) = u64::from(left).checked_sub(sum) {
        let spare = u32::try_from(extra).unwrap_or(left);
        for (rank, &i) in (0_u32..).zip(&busy) {
            shares[i] = demand[i] + spare / count + u32::from(rank < spare % count);
        }
        return shares;
    }
    let product = |i: usize| u64::from(left) * weight(i);
    let mut spare = left;
    for &i in &busy {
        let extra = u32::try_from(product(i) / sum).unwrap_or(left);
        shares[i] = 1 + extra;
        spare -= extra;
    }
    busy.sort_by_key(|&i| std::cmp::Reverse(product(i) % sum));
    for i in busy.into_iter().take(spare as usize) {
        shares[i] += 1;
    }
    shares
}

#[test]
fn pressure_split_respects_worker_skew() {
    assert_eq!(worker_limits(11, &[10, 2, 0], &mut 0), [9, 2, 0]);
    for n in [0, 1, 2, 7, 31, u32::MAX] {
        for demand in [[0, 0, 0], [1, 1, 1], [u32::MAX, 3, 0]] {
            assert_eq!(worker_limits(n, &demand, &mut 0).iter().sum::<u32>(), n);
        }
    }
}

impl<K: Connector + 'static> LivePool<K> {
    /// A pool over `connector`.
    #[must_use]
    pub fn new(
        connector: K,
        clock: Arc<dyn Clock>,
        jitter: Arc<dyn crate::jitter::Jitter>,
        config: PoolConfig,
    ) -> Arc<Self> {
        Self::build(
            connector,
            clock,
            jitter,
            config,
            false,
            OpeningBudget::default(),
        )
    }

    /// A pool whose per-key allowances are periodically reconciled by the
    /// server quota controller. A refused opening can wait for that next pass.
    #[must_use]
    pub fn quota_managed(
        connector: K,
        clock: Arc<dyn Clock>,
        jitter: Arc<dyn crate::jitter::Jitter>,
        config: PoolConfig,
    ) -> Arc<Self> {
        Self::build(
            connector,
            clock,
            jitter,
            config,
            true,
            OpeningBudget::default(),
        )
    }

    fn build(
        connector: K,
        clock: Arc<dyn Clock>,
        jitter: Arc<dyn crate::jitter::Jitter>,
        config: PoolConfig,
        quota_managed: bool,
        opening_by_server: OpeningBudget,
    ) -> Arc<Self> {
        Arc::new(Self {
            round: std::sync::atomic::AtomicUsize::new(0),
            shards: std::sync::OnceLock::new(),
            quota_managed,
            connector,
            clock,
            jitter,
            config,
            keyed: RwLock::new(HashMap::default()),
            keys: std::sync::atomic::AtomicUsize::new(0),
            opening_by_server,
            futile: std::sync::atomic::AtomicU64::new(0),
            evicted: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// This pool's own configuration, as it was built with.
    ///
    /// Test-only: nothing in the accept path reads a pool's configuration
    /// back, only the values it was already given. Exists so a caller
    /// wiring one up, such as `bin/pgprox`'s `App::build`, can be tested for
    /// whether it actually passed a field through rather than silently
    /// falling back to [`PoolConfig::default`]. `M87.13` found `retry` was
    /// exactly such a field, dropped by a mutant with no test noticing.
    #[cfg(any(test, feature = "test-fakes"))]
    #[must_use]
    pub fn config(&self) -> PoolConfig {
        self.config
    }

    /// Waits for either an idle connection for this key or permission to dial.
    async fn wait_to_open<'a>(
        &self,
        key: &PoolKey,
        doorbell: &Notify,
        opening: &'a Semaphore,
        started: Instant,
        deadline: Instant,
    ) -> Result<OpenAdmission<'a>, PoolError> {
        let _waiting = WaitGuard::new(self, key);
        let idle = async {
            loop {
                let notified = doorbell.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(id) = self.with_pool(key, Pool::reuse) {
                    return id;
                }
                notified.await;
            }
        };
        let admission = async {
            tokio::select! {
                biased;
                id = idle => Some(OpenAdmission::Warm(id)),
                permit = opening.acquire() => permit.ok().map(OpenAdmission::Permit),
            }
        };
        tokio::time::timeout_at(deadline.into(), admission)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| PoolError::Timeout {
                server: key.server().clone(),
                waited: self.clock.now().saturating_duration_since(started),
            })
    }

    // Clone before waiting on a busy pool. The handle pins its registration.
    fn directory(&self) -> RwLockReadGuard<'_, Directory<K::Connection>> {
        self.keyed.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn lookup(&self, key: &PoolKey) -> Option<Arc<Bucket<K::Connection>>> {
        self.directory().get(key).cloned()
    }

    fn bucket(&self, key: &PoolKey) -> Arc<Bucket<K::Connection>> {
        if let Some(bucket) = self.lookup(key) {
            return bucket;
        }
        let mut keys = self.keyed.write().unwrap_or_else(PoisonError::into_inner);
        let bucket = keys
            .entry(key.clone())
            .or_insert_with(|| {
                Arc::new(Bucket {
                    key: key.clone(),
                    state: Mutex::new(self.new_keyed(key)),
                    available: Notify::new(),
                    clock: Arc::clone(&self.clock),
                })
            })
            .clone();
        self.keys
            .store(keys.len(), std::sync::atomic::Ordering::Relaxed);
        bucket
    }

    fn snapshot(&self) -> Vec<(PoolKey, Arc<Bucket<K::Connection>>)> {
        self.directory()
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect()
    }

    /// Waiters this pool has woken that found nothing and parked again.
    ///
    /// Zero is a pool waking exactly the callers it has connections for. It
    /// climbs when a release wakes more waiters than it freed connections, and
    /// it is the measurement `M7.58` turns on: the queue length afterwards is
    /// identical either way.
    #[must_use]
    pub fn futile_wakeups(&self) -> u64 {
        self.futile.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Idle connections this pool, and its workers, closed to make room for
    /// another key on the same server. `M141.2`.
    #[must_use]
    pub fn evictions(&self) -> u64 {
        self.members()
            .map(|pool| pool.evicted.load(std::sync::atomic::Ordering::Relaxed))
            .sum()
    }

    /// Takes the longest-idle connection to `key`'s server that belongs to
    /// any other key, in this pool or its workers. `M141.2`.
    ///
    /// For an open the server's allowance refused. Without it, a node whose
    /// allowance is held by idle connections of databases that are done for
    /// now makes the next database wait out their idle timeout, thirty
    /// seconds, while the server sits idle: the fleet model's cliff once
    /// warm databases outnumber the allowance. Longest idle first is LRU,
    /// the best a node can do without knowing which database comes next.
    fn evict_idle_for(&self, key: &PoolKey) -> Option<K::Connection> {
        let mut oldest: Option<Victim<K::Connection>> = None;
        for pool in self.members() {
            // No other database to take from: skipped without the directory
            // lock or a key comparison, on the path every refused open on a
            // one-database server takes. `M108.6`. In this pool one key is
            // the caller's own, since it holds that bucket while it opens and
            // the reaper never removes a bucket someone holds; in a worker's
            // pool any key may be another database's.
            let own = usize::from(std::ptr::eq(pool, self));
            if pool.keys.load(std::sync::atomic::Ordering::Relaxed) <= own {
                continue;
            }
            for (other, bucket) in pool.directory().iter() {
                if other.server() != key.server() || other == key {
                    continue;
                }
                let entry = bucket.lock();
                let Some((since, id)) = entry
                    .pool
                    .idle()
                    .filter_map(|connection| Some((connection.idle_since()?, connection.id())))
                    .min_by_key(|(since, _)| *since)
                else {
                    continue;
                };
                if oldest.as_ref().is_none_or(|(best, _, _)| since < *best) {
                    oldest = Some((since, Arc::clone(bucket), id));
                }
            }
        }
        let (_, bucket, id) = oldest?;
        let mut entry = bucket.lock();
        // Checked out again since the scan: not idle, so not ours to take.
        if !entry.pool.close_idle(id) {
            return None;
        }
        let connection = entry.connections.remove(&id)?;
        self.evicted
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(connection)
    }

    // A cold key must not claim a full server allowance on every worker
    // before the first quota sample. The next tick sizes it from demand.
    fn worker_config(&self) -> PoolConfig {
        PoolConfig {
            initial_limit: self.config.initial_limit.min(1),
            ..self.config
        }
    }

    fn new_keyed(&self, key: &PoolKey) -> Keyed<K::Connection> {
        Keyed {
            turn: 0,
            epoch: 0,
            peak: 0,
            previous: 0,
            pool: Pool::new(
                key.clone(),
                if self.is_partitioned() {
                    self.worker_config()
                } else {
                    self.config
                },
            ),
            connections: HashMap::default(),
            queue: Queue {
                slots: slab::Slab::new(),
                head: None,
                tail: None,
            },
        }
    }

    /// Spawn worker-local directories sharing only the connector and its
    /// hard server admission, handshake budget, clock and jitter.
    ///
    /// # Panics
    /// Call once before accepting with a count between 1 and 32.
    pub fn split_workers(self: &Arc<Self>, count: usize) -> Vec<Arc<Self>>
    where
        K: Clone,
    {
        assert!((1..=32).contains(&count));
        let extra = (1..count)
            .map(|_| {
                Self::build(
                    self.connector.clone(),
                    self.clock.clone(),
                    self.jitter.clone(),
                    self.worker_config(),
                    self.quota_managed,
                    self.opening_by_server.clone(),
                )
            })
            .collect();
        assert!(self.shards.set(extra).is_ok());
        std::iter::once(self.clone())
            .chain(self.others().iter().cloned())
            .collect()
    }

    fn others(&self) -> &[Arc<Self>] {
        self.shards.get().map_or(&[], Vec::as_slice)
    }

    fn members(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(self.others().iter().map(AsRef::as_ref))
    }

    /// Advance once per quota tick, including ticks with multiple lease responses.
    pub fn advance_round(&self) {
        self.round
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Current rotation for oversubscribed pool keys.
    pub fn quota_round(&self) -> usize {
        self.round.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sum current pressure and recent use per shard for a single pool key.
    pub fn worker_demand(&self, key: &PoolKey) -> u32 {
        let round = self.quota_round();
        self.members()
            .filter_map(|pool| pool.lookup(key))
            .map(|bucket| bucket.lock().pressure(round))
            .fold(0, u32::saturating_add)
    }

    /// Reconcile even an unchanged aggregate when clients change workers.
    #[must_use]
    pub fn is_partitioned(&self) -> bool {
        !self.others().is_empty()
    }

    /// Sets the cap for a key, as the cluster layer's allowance changes.
    ///
    /// Wakes at most one caller for each new slot that can be reserved now.
    pub fn set_limit(&self, key: &PoolKey, limit: u32) {
        if !self.is_partitioned() {
            return self.local_limit(key, limit);
        }
        let active: Vec<_> = self
            .members()
            .filter_map(|pool| {
                let bucket = pool.lookup(key)?;
                let stats = bucket.lock().pool.stats();
                Some((pool, bucket, stats))
            })
            .collect();
        let Some((_, first, _)) = active.first() else {
            return self.local_limit(key, limit);
        };
        let demand: Vec<_> = active
            .iter()
            .map(|(_, bucket, _)| bucket.lock().pressure(self.quota_round()))
            .collect();
        let shares = worker_limits(limit, &demand, &mut first.lock().turn);
        for shrink in [true, false] {
            for ((pool, _, stats), &share) in active.iter().zip(&shares) {
                if (share < stats.limit) == shrink && share != stats.limit {
                    pool.local_limit(key, share);
                }
            }
        }
    }

    fn local_limit(&self, key: &PoolKey, limit: u32) {
        let bucket = self.bucket(key);
        let mut wake = Vec::new();
        let mut excess = Vec::new();
        {
            let mut entry = bucket.lock();
            entry.pool.set_limit(limit);
            while let Some(id) = entry.pool.take_excess_idle() {
                if let Some(socket) = entry.connections.remove(&id) {
                    excess.push(socket);
                }
            }
            while let Some(waker) = entry.assign() {
                wake.push(waker);
            }
        }
        drop(excess);
        for waker in wake {
            waker.wake();
        }
    }

    /// Runs `f` against one key's pool, creating it if needed.
    fn with_pool<T>(&self, key: &PoolKey, f: impl FnOnce(&mut Pool) -> T) -> T {
        f(&mut self.bucket(key).lock().pool)
    }

    /// Every pool this node holds, with its counts.
    ///
    /// For the admin surfaces, which have no other way to learn which pools
    /// exist: a pool is created by the first client of a database, so the list
    /// is not derivable from configuration.
    #[must_use]
    pub fn all_stats(&self) -> Vec<(PoolKey, PoolStats)> {
        if self.is_partitioned() {
            let mut result = BTreeMap::new();
            for (key, bucket) in self.members().flat_map(Self::snapshot) {
                let stats = bucket.lock().pool.stats();
                let t: &mut PoolStats = result.entry(key).or_default();
                t.active = t.active.saturating_add(stats.active);
                t.idle = t.idle.saturating_add(stats.idle);
                t.waiting = t.waiting.saturating_add(stats.waiting);
                t.limit = t.limit.saturating_add(stats.limit);
            }
            return result.into_iter().collect();
        }
        let mut all: Vec<_> = self
            .snapshot()
            .into_iter()
            .map(|(key, bucket)| (key, bucket.lock().pool.stats()))
            .collect();
        // Sorted so two pods rendering the same node agree on the order, and so
        // a dashboard's rows do not shuffle between refreshes.
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    /// One count per server for gossip and admin snapshots. Preserve the
    /// server order without cloning and sorting every database and role.
    #[must_use]
    pub fn server_usage(&self) -> BTreeMap<ServerId, u32> {
        let mut totals = BTreeMap::new();
        for (server, usage) in self.members().flat_map(Self::server_counts) {
            let count = totals.entry(server).or_insert(0_u32);
            *count = count.saturating_add(usage);
        }
        totals
    }

    // Keep tree insertion and string comparisons outside the checkout lock.
    fn server_counts(&self) -> Vec<(ServerId, u32)> {
        let entries: Vec<_> = self
            .directory()
            .iter()
            .map(|(key, bucket)| (key.server().clone(), Arc::clone(bucket)))
            .collect();
        entries
            .into_iter()
            .map(|(server, bucket)| (server, bucket.lock().pool.stats().total()))
            .collect()
    }

    /// Whether a pool key still has a live registration.
    #[must_use]
    pub fn contains_pool(&self, key: &PoolKey) -> bool {
        self.members()
            .any(|worker| worker.directory().contains_key(key))
    }

    /// Closes idle connections that have outstayed their welcome.
    ///
    /// Called from a background task on a timer. Returns the payloads it took
    /// out, so `pgprox_upstream_conns` moves by their count.
    ///
    /// Handing them back rather than dropping them here is `M20.4`: a socket
    /// deserves a `Terminate` before it goes, and writing one is an await this
    /// function cannot do. It holds a `std::sync::Mutex`, and the rule at the
    /// top of this file is that the lock is never held across an await. So the
    /// reaper decides under the lock and the caller says goodbye outside it.
    ///
    /// Dropping the payload is still the point: the pool forgets a connection
    /// the moment it is named, but until the payload goes the socket is open
    /// and the upstream is counting it against its cap. A caller that ignores
    /// the return value drops them immediately, which is the old behaviour.
    #[must_use]
    pub fn reap_idle(&self, config: &ReapConfig) -> Vec<K::Connection> {
        self.members()
            .flat_map(|worker| worker.reap_idle_matching(config, |_| true).1)
            .collect()
    }

    /// Reaps every credential binding for the requested public pool identity.
    ///
    /// Returns `None` if no such pool exists, even if other pools are idle.
    #[must_use]
    pub fn reap_idle_for(
        &self,
        config: &ReapConfig,
        requested: &PoolKey,
    ) -> Option<Vec<K::Connection>> {
        let mut result = None;
        for worker in self.members() {
            let (exists, closed) = worker.reap_idle_matching(config, |key| {
                key.server() == requested.server()
                    && key.database() == requested.database()
                    && key.user() == requested.user()
            });
            if exists {
                result.get_or_insert_with(Vec::new).extend(closed);
            }
        }
        result
    }

    fn reap_idle_matching(
        &self,
        config: &ReapConfig,
        includes: impl Fn(&PoolKey) -> bool,
    ) -> (bool, Vec<K::Connection>) {
        let now = self.clock.now();
        let mut closed = Vec::new();
        let mut exists = false;

        for (key, bucket) in self.snapshot() {
            if !includes(&key) {
                continue;
            }
            let mut entry = bucket.lock();
            exists = true;
            for id in entry.pool.reap_idle(config, now) {
                if let Some(payload) = entry.connections.remove(&id) {
                    closed.push(payload);
                }
            }
            // `M90.12`. Marks connections still checked out once they have
            // outlived `max_lifetime`, so the next clean release discards
            // them instead of returning them to the pool. Not closed here,
            // same reason `reap` above only ever sees idle ones: one is
            // mid-transaction, and closing its socket out from under a
            // running one is the failure this crate exists to prevent. This
            // is what makes `max_lifetime` apply to a connection that never
            // goes idle long enough for `idle_timeout` to reach it, riding
            // the same tick this method already runs on.
            entry.pool.expire_in_use(config.max_lifetime, now);
        }

        // And the pools themselves. A `Keyed` was created by the first client
        // of a key and dropped never, so a node that served a tenant which no
        // longer exists held its pool until the process ended: small per key
        // and unbounded in the number of keys. `M24.8`.
        //
        // Safe because `with_pool` creates on demand, so forgetting a key costs
        // the next client of it one map insert and nothing else.
        // A lone reference under the exclusive directory lock means no
        // other operation can hold the bucket lock or start using this entry.
        {
            let mut keys = self.keyed.write().unwrap_or_else(PoisonError::into_inner);
            keys.retain(|key, bucket| {
                !includes(key) || Arc::strong_count(bucket) != 1 || !bucket.lock().is_unused()
            });
            self.keys
                .store(keys.len(), std::sync::atomic::Ordering::Relaxed);
        }

        // Holders and waiters both own an Arc. Keep their semaphore until
        // neither remains so the next open observes the same admission cap.
        self.opening_by_server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, opening| Arc::strong_count(opening) > 1);
        (exists, closed)
    }

    /// Each live registration owns exactly one notification for cold opens.
    #[must_use]
    pub fn doorbells_held(&self) -> usize {
        self.directory().len()
    }

    /// The open connection behind a guard, for the caller to actually use.
    ///
    /// Returns [`None`] once the guard has been dropped, which is what makes
    /// using a released connection a compile-or-runtime miss rather than a
    /// silent share.
    pub fn with_connection<T>(
        &self,
        key: &PoolKey,
        id: UpstreamId,
        f: impl FnOnce(&mut K::Connection) -> T,
    ) -> Option<T> {
        let bucket = self.lookup(key)?;
        let mut entry = bucket.lock();
        entry.connections.get_mut(&id).map(f)
    }

    /// Takes the connection behind a guard out of the pool.
    ///
    /// [`Self::with_connection`] runs its closure while the pool's lock is
    /// held, which is fine for a peek and impossible for a relay: a relay
    /// awaits on the socket it borrowed, and awaiting under a `std` mutex is
    /// the deadlock this project's async standard forbids.
    ///
    /// So a session takes the connection out, uses it for as long as it holds
    /// the guard, and gives it back with [`Self::return_connection`]. While it
    /// is out the pool still counts the slot as checked out, so nothing else
    /// can be handed the same socket.
    ///
    /// Returns [`None`] if the guard has been released or the connection was
    /// already taken.
    pub fn take_connection(&self, key: &PoolKey, id: UpstreamId) -> Option<K::Connection> {
        self.lookup(key)?.lock().connections.remove(&id)
    }

    /// Gives a taken connection back.
    ///
    /// Called before the guard is dropped. A connection that is not returned is
    /// closed rather than leaked: the guard's release frees the slot either
    /// way, and a socket nobody holds is one the upstream is still counting
    /// until it notices.
    pub fn return_connection(&self, key: &PoolKey, id: UpstreamId, connection: K::Connection) {
        if let Some(bucket) = self.lookup(key) {
            bucket.lock().connections.insert(id, connection);
        }
    }

    /// Checks out a warm connection and takes its payload, if one is idle,
    /// without waiting and without opening anything.
    ///
    /// The common case of [`UpstreamPool::acquire`] then
    /// [`Self::take_connection`], done under one lock and with no future:
    /// a warm connection is checked out and its payload taken in one visit
    /// to the map, with no doorbell fetched and no waker registered, because
    /// a caller that does not wait needs neither. `M102.4`: the two calls and
    /// the doorbell were three locked lookups, each hashing the `PoolKey`, on
    /// every transaction, and the trait's boxed future an allocation.
    ///
    /// [`None`] when nothing is idle, having changed nothing, so the caller
    /// goes on to `acquire` exactly as it would have. The payload inside is
    /// [`None`] exactly when `take_connection` would have returned it.
    ///
    /// Synchronous on purpose: an `async fn` here is laid into the session
    /// future of every caller, and this one pushed it over its ceiling.
    ///
    /// # Errors
    ///
    /// As [`UpstreamPool::acquire`], when the pool is shutting down.
    pub fn take_warm(&self, key: &PoolKey) -> Option<Result<Warm<K::Connection>, PoolError>> {
        let bucket = self.lookup(key)?;
        let (id, taken) = {
            let mut entry = bucket.lock();
            let id = entry.pool.reuse()?;
            (id, entry.connections.remove(&id))
        };
        Some(Ok((UpstreamGuard::new(id, key.clone(), bucket), taken)))
    }

    /// Acquire the guard and remove its socket in one visit when woken.
    /// Only the cold dial is boxed. Dropping the future returns its reservation.
    ///
    /// # Errors
    /// Reports admission timeouts or connector failures as in [`UpstreamPool::acquire`].
    pub async fn checkout(
        &self,
        key: &PoolKey,
        deadline: Instant,
    ) -> Result<Warm<K::Connection>, PoolError> {
        self.acquire_inner(key, deadline, true).await
    }

    /// Try warm reuse and enqueue on a miss in the same critical section.
    /// Only a miss needs the caller to publish waiting state and a deadline.
    ///
    /// # Errors
    /// Reports admission timeouts and connector failures.
    pub async fn lease(
        &self,
        key: &PoolKey,
        mut on_miss: impl FnMut() -> Instant,
    ) -> Result<(Lease<K::Connection>, Option<K::Connection>), PoolError> {
        use std::task::Poll;
        let bucket = self.bucket(key);
        let mut timing = None;
        let (grant, mut socket) = {
            let mut ticket = Ticket {
                bucket: &bucket,
                index: None,
            };
            let mut timer = std::pin::pin!(None::<tokio::time::Sleep>);
            std::future::poll_fn(|cx| {
                if let Some(sleep) = timer.as_mut().as_pin_mut()
                    && sleep.poll(cx).is_ready()
                {
                    return Poll::Ready(None);
                }
                if let Poll::Ready(grant) = ticket.poll(cx, true, &self.futile) {
                    return Poll::Ready(Some(grant));
                }
                if timer.is_none() {
                    let deadline = on_miss();
                    timing = Some((self.clock.now(), deadline));
                    timer.set(Some(tokio::time::sleep_until(deadline.into())));
                    if let Some(sleep) = timer.as_mut().as_pin_mut()
                        && sleep.poll(cx).is_ready()
                    {
                        return Poll::Ready(None);
                    }
                }
                Poll::Pending
            })
            .await
            .ok_or_else(|| {
                let elapsed = timing.map_or(std::time::Duration::ZERO, |(start, _)| {
                    self.clock.now().saturating_duration_since(start)
                });
                bucket.lock().pool.give_up(elapsed)
            })?
        };
        let id = if let Acquired::Reused(id) = grant {
            id
        } else {
            let slot = SlotGuard::new(self, key);
            let (started, deadline) = timing.unwrap_or_else(|| (self.clock.now(), on_miss()));
            if self.clock.now() >= deadline {
                drop(slot);
                return Err(bucket
                    .lock()
                    .pool
                    .give_up(self.clock.now().saturating_duration_since(started)));
            }
            let id = Box::pin(self.open(key, &bucket.available, started, deadline, slot)).await?;
            socket = bucket.lock().connections.remove(&id);
            id
        };
        Ok((
            Lease {
                bucket,
                id: Some(id),
            },
            socket,
        ))
    }

    async fn acquire_inner(
        &self,
        key: &PoolKey,
        deadline: Instant,
        take: bool,
    ) -> Result<Warm<K::Connection>, PoolError> {
        let started = self.clock.now();
        let bucket = self.bucket(key);
        let (grant, payload) = {
            let mut ticket = Ticket {
                bucket: &bucket,
                index: None,
            };
            let acquire = std::future::poll_fn(|cx| ticket.poll(cx, take, &self.futile));
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline.into()) => {
                    let elapsed = self.clock.now().saturating_duration_since(started);
                    return Err(bucket.lock().pool.give_up(elapsed));
                }
                acquired = acquire => acquired,
            }
        };
        if let Acquired::Reused(id) = grant {
            return Ok((UpstreamGuard::new(id, key.clone(), bucket), payload));
        }
        let id = Box::pin(self.open(
            key,
            &bucket.available,
            started,
            deadline,
            SlotGuard::new(self, key),
        ))
        .await?;
        let guard = UpstreamGuard::new(
            id,
            key.clone(),
            Arc::clone(&bucket) as Arc<dyn ConnectionRelease>,
        );
        let socket = if take {
            bucket.lock().connections.remove(&guard.id())
        } else {
            None
        };
        Ok((guard, socket))
    }

    /// Opens a connection against a slot the pool has already reserved.
    ///
    /// A failed dial is retried under `self.config.retry`, off by default.
    /// Safe unconditionally rather than needing the "nothing sent yet"
    /// bookkeeping a mid-statement retry would: this method is the whole of
    /// what it means to open a connection, so a failure here means the byte
    /// count sent to any server is zero, on every attempt. See ADR 0029.
    async fn open(
        &self,
        key: &PoolKey,
        doorbell: &Notify,
        started: Instant,
        deadline: Instant,
        mut slot: SlotGuard<'_, K>,
    ) -> Result<UpstreamId, PoolError> {
        let opening = {
            let mut servers = self
                .opening_by_server
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            servers
                .entry(key.server().clone())
                .or_insert_with(|| Arc::new(Semaphore::new(MAX_OPENING_PER_SERVER)))
                .clone()
        };
        let mut attempt = 0;
        let connection = loop {
            let permit = if let Ok(permit) = opening.try_acquire() {
                permit
            } else {
                match self
                    .wait_to_open(key, doorbell, &opening, started, deadline)
                    .await?
                {
                    OpenAdmission::Warm(id) => return Ok(id),
                    OpenAdmission::Permit(permit) => permit,
                }
            };
            let connected = self.connector.connect(key).await;
            // The permit covers one handshake. A retry can park without
            // withholding an opening slot from another tenant.
            drop(permit);
            match connected {
                Ok(connection) => break connection,
                Err(PoolError::AtCap { cap: 1.., .. })
                    if self.quota_managed
                        && let Some(evicted) = self.evict_idle_for(key) =>
                {
                    // Its socket closes here, and with it the slot the
                    // server's allowance counted, so the retry has room.
                    self.connector.retire(evicted).await;
                }
                Err(err @ PoolError::AtCap { cap: 1.., .. }) if self.quota_managed => {
                    let bucket = self.bucket(key);
                    {
                        let mut entry = bucket.lock();
                        // Roll back before dispatch. Otherwise each queued client
                        // immediately inherits the same unfillable opening.
                        entry.pool.open_failed();
                        slot.consume();
                        let usable = entry.pool.total().min(entry.pool.limit());
                        entry.pool.set_limit(usable);
                    }
                    let mut ticket = Ticket {
                        bucket: &bucket,
                        index: None,
                    };
                    let acquire = std::future::poll_fn(|cx| ticket.poll(cx, false, &self.futile));
                    tokio::select! {
                        biased;
                        () = tokio::time::sleep_until(deadline.into()) => return Err(err),
                        (grant, _) = acquire => {
                            if let Acquired::Reused(id) = grant {
                                return Ok(id);
                            }
                            slot = SlotGuard::new(self, key);
                        }
                    }
                }
                Err(err) => {
                    let Some(delay) = pgprox_core::retry::backoff(
                        &self.config.retry,
                        attempt,
                        self.jitter.roll(),
                    ) else {
                        return Err(err);
                    };
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
            }
        };

        slot.consume();
        let now = self.clock.now();
        let bucket = self.bucket(key);
        let mut entry = bucket.lock();
        let id = entry.pool.opened(now);
        entry.connections.insert(id, connection);
        drop(entry);
        Ok(id)
    }
}

/// Queued slots are linked by slab index. A ticket stays live until its
/// owner takes the reservation or cancels, even after unlinking from FIFO.
struct Queue<C> {
    slots: slab::Slab<Waiter<C>>,
    head: Option<usize>,
    tail: Option<usize>,
}

struct Waiter<C> {
    take: bool,
    payload: Option<C>,
    prev: Option<usize>,
    next: Option<usize>,
    waker: Option<std::task::Waker>,
    grant: Acquired,
}

impl<C> Queue<C> {
    fn push(&mut self, waker: &std::task::Waker, take: bool) -> usize {
        let index = self.slots.insert(Waiter {
            prev: self.tail,
            take,
            payload: None,
            next: None,
            waker: Some(waker.clone()),
            grant: Acquired::Wait,
        });
        if let Some(last) = self.tail {
            self.slots[last].next = Some(index);
        } else {
            self.head = Some(index);
        }
        self.tail = Some(index);
        index
    }

    fn unlink(&mut self, index: usize) {
        let Waiter { prev, next, .. } = self.slots[index];
        if let Some(left) = prev {
            self.slots[left].next = next;
        } else {
            self.head = next;
        }
        if let Some(right) = next {
            self.slots[right].prev = prev;
        } else {
            self.tail = prev;
        }
    }
}

impl<C> Keyed<C> {
    /// Reserve under the same lock as release. A warm-path arrival cannot
    /// steal the payload between notification and the waiter's next poll.
    fn assign(&mut self) -> Option<std::task::Waker> {
        let index = self.queue.head?;
        let grant = self.pool.acquire();
        if grant == Acquired::Wait {
            return None;
        }
        self.queue.unlink(index);
        let waiter = &mut self.queue.slots[index];
        waiter.grant = grant;
        waiter.waker.take()
    }

    fn pressure(&mut self, round: usize) -> u32 {
        if self.epoch != round {
            self.epoch = round;
            self.previous = std::mem::take(&mut self.peak);
        }
        let s = self.pool.stats();
        self.previous.max(s.active.saturating_add(s.waiting))
    }

    fn give_back(&mut self, id: UpstreamId, outcome: ReleaseOutcome, now: Instant) -> bool {
        // A returned socket can otherwise remain idle indefinitely while the
        // remaining active sockets circulate through the FIFO at the new cap.
        let outcome = if self.pool.total() > self.pool.limit() {
            ReleaseOutcome::Discard
        } else {
            outcome
        };
        // A quota tick can land between batches, when every socket is idle.
        // Keep one interval of activity without counting unused idle sockets.
        self.peak = self.peak.max(self.pool.stats().active);
        let kept = self.pool.release(id, outcome, now);
        if !kept {
            self.connections.remove(&id);
        }
        kept
    }
}

struct Ticket<'a, C> {
    bucket: &'a Bucket<C>,
    index: Option<usize>,
}

impl<C> Ticket<'_, C> {
    fn poll(
        &mut self,
        cx: &std::task::Context<'_>,
        take: bool,
        futile: &std::sync::atomic::AtomicU64,
    ) -> std::task::Poll<(Acquired, Option<C>)> {
        let mut entry = self.bucket.lock();
        let grant = if let Some(index) = self.index {
            let slot = &mut entry.queue.slots[index];
            if let Some(waker) = &mut slot.waker {
                futile.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                waker.clone_from(cx.waker());
                return std::task::Poll::Pending;
            }
            self.index = None;
            entry.pool.end_wait();
            let slot = entry.queue.slots.remove(index);
            if slot.payload.is_some() {
                return std::task::Poll::Ready((slot.grant, slot.payload));
            }
            slot.grant
        } else {
            let grant = entry.pool.acquire();
            if grant == Acquired::Wait {
                entry.pool.begin_wait();
                self.index = Some(entry.queue.push(cx.waker(), take));
                return std::task::Poll::Pending;
            }
            grant
        };
        let payload = match grant {
            Acquired::Reused(id) if take => entry.connections.remove(&id),
            _ => None,
        };
        std::task::Poll::Ready((grant, payload))
    }
}

impl<C> Drop for Ticket<'_, C> {
    fn drop(&mut self) {
        let Some(index) = self.index else { return };
        let mut entry = self.bucket.lock();
        entry.pool.end_wait();
        if entry.queue.slots[index].grant == Acquired::Wait {
            entry.queue.unlink(index);
        }
        let slot = entry.queue.slots.remove(index);
        match slot.grant {
            Acquired::Wait => {
                drop(entry);
                return;
            }
            Acquired::OpenNew => entry.pool.open_failed(),
            Acquired::Reused(id) => {
                let kept = entry.give_back(id, ReleaseOutcome::Reusable, self.bucket.clock.now());
                self.bucket.dispatch(
                    entry,
                    slot.payload.filter(|_| kept).map(|socket| (id, socket)),
                );
                return;
            }
        }
        self.bucket.dispatch(entry, None);
    }
}

impl<C> Bucket<C> {
    // Only callers waiting for a dial permit still use Notify.
    fn dispatch(&self, mut entry: MutexGuard<'_, Keyed<C>>, returned: Option<(UpstreamId, C)>) {
        let head = entry.queue.head;
        let wake = entry.assign();
        if let Some((id, socket)) = returned {
            // Only the ticket granted this exact socket may bypass the map.
            if let Some(index) = head
                && entry.queue.slots[index].take
                && entry.queue.slots[index].grant == Acquired::Reused(id)
            {
                entry.queue.slots[index].payload = Some(socket);
            } else {
                entry.connections.insert(id, socket);
            }
        }
        let idle = wake.is_none() && entry.pool.stats().idle != 0;
        drop(entry);
        if let Some(waker) = wake {
            waker.wake();
        } else if idle {
            self.available.notify_one();
        }
    }
}

/// Counts a cold opener while waiting on the per-server semaphore.
struct WaitGuard<'a, K: Connector + 'static> {
    pool: &'a LivePool<K>,
    key: &'a PoolKey,
}

impl<'a, K: Connector + 'static> WaitGuard<'a, K> {
    fn new(pool: &'a LivePool<K>, key: &'a PoolKey) -> Self {
        pool.with_pool(key, Pool::begin_wait);
        Self { pool, key }
    }
}

impl<K: Connector + 'static> Drop for WaitGuard<'_, K> {
    fn drop(&mut self) {
        self.pool.with_pool(self.key, Pool::end_wait);
    }
}

/// Holds a reserved connection slot until it is either used or given back.
struct SlotGuard<'a, K: Connector + 'static> {
    pool: &'a LivePool<K>,
    key: &'a PoolKey,
    consumed: bool,
}

impl<'a, K: Connector + 'static> SlotGuard<'a, K> {
    const fn new(pool: &'a LivePool<K>, key: &'a PoolKey) -> Self {
        Self {
            pool,
            key,
            consumed: false,
        }
    }

    /// The connection opened, so the slot is now a real connection.
    fn consume(mut self) {
        self.consumed = true;
    }
}

impl<K: Connector + 'static> Drop for SlotGuard<'_, K> {
    fn drop(&mut self) {
        if !self.consumed {
            let bucket = self.pool.bucket(self.key);
            let mut entry = bucket.lock();
            entry.pool.open_failed();
            bucket.dispatch(entry, None);
        }
    }
}

impl<K: Connector + 'static> ConnectionRelease for LivePool<K> {
    fn release(&self, id: UpstreamId, key: &PoolKey, outcome: ReleaseOutcome) {
        if let Some(bucket) = self.lookup(key) {
            bucket.release(id, key, outcome);
        }
    }
}

impl<C: Send + 'static> ConnectionRelease for Bucket<C> {
    fn release(&self, id: UpstreamId, _key: &PoolKey, outcome: ReleaseOutcome) {
        let now = self.clock.now();
        let mut entry = self.lock();
        entry.give_back(id, outcome, now);
        self.dispatch(entry, None);
    }
}

#[async_trait::async_trait]
impl<K: Connector + 'static> UpstreamPool for LivePool<K> {
    async fn acquire(&self, key: &PoolKey, deadline: Instant) -> Result<UpstreamGuard, PoolError> {
        self.acquire_inner(key, deadline, false)
            .await
            .map(|(guard, _)| guard)
    }

    fn stats(&self, key: &PoolKey) -> PoolStats {
        self.lookup(key)
            .map_or_else(PoolStats::default, |bucket| bucket.lock().pool.stats())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use pgprox_core::clock::FakeClock;
    use pgprox_core::ids::ServerId;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    /// `M14.22`. Two mutants survived in this file.
    #[tokio::test]
    async fn the_debug_rendering_says_what_it_holds() {
        // The `Debug` impl is hand-written so that a socket is never printable
        // and no payload can reach a log by construction, and it could be
        // replaced wholesale by `Ok(Default::default())`: an empty rendering,
        // every time. Nothing asked, so `LivePool` would have printed as
        // nothing in every diagnostic that ever formatted it.
        let (pool, clock) = pool(4);

        let empty = format!("{pool:?}");
        assert!(
            empty.contains("LivePool"),
            "the type name is missing: {empty}"
        );
        assert!(
            empty.contains("pools"),
            "the pool count is missing: {empty}"
        );
        assert!(
            empty.contains('0'),
            "an empty pool did not report zero: {empty}"
        );

        // Once a key exists the count follows it, so the rendering is derived
        // rather than a fixed string that happens to contain the right words.
        let _guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        let one = format!("{pool:?}");
        assert!(
            one.contains('1'),
            "a pool holding one key did not report it: {one}"
        );
        assert_ne!(empty, one, "the rendering did not change with the contents");
    }

    #[tokio::test]
    async fn holding_a_connection_callback_does_not_block_another_tenant() {
        let (pool, clock) = pool(1);
        let a = key();
        let b = PoolKey::new(a.server().clone(), "other", "app");
        let first = pool.acquire(&a, never(&clock)).await.unwrap();
        let mut second = pool.acquire(&b, never(&clock)).await.unwrap();
        second.release_clean();
        drop(second);
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            pool.with_connection(&a, first.id(), |_| {
                let other = Arc::clone(&pool);
                scope.spawn(move || {
                    let warm = other.take_warm(&b).unwrap().unwrap();
                    let _ = sent.send(warm.1);
                });
                assert_eq!(received.recv_timeout(Duration::from_secs(2)), Ok(Some(2)));
            })
            .unwrap();
        });
    }

    #[test]
    fn config_reports_what_the_pool_was_built_with() {
        // `M87.15`: this accessor exists only so a caller wiring a pool
        // together, such as `bin/pgprox`'s `App::build`, can be tested for
        // whether it actually passed a field through. That property is
        // useless if `config` itself is untested: it could be replaced with
        // `PoolConfig::default()` and nothing in this crate would know.
        let retry = pgprox_core::retry::RetryConfig {
            attempts: 3,
            base: Duration::from_millis(20),
            max: Duration::from_secs(1),
        };
        let pool = pool_with_retry(retry, 0.0);

        assert_eq!(pool.config().retry, retry);
        assert_eq!(pool.config().max_size, 4);
    }

    #[tokio::test]
    async fn a_waiter_woken_with_nothing_to_take_is_counted() {
        // `futile_wakeups` could return `0` unconditionally, and the existing
        // test asserts it *is* zero, which the mutant satisfies exactly. That
        // test is the measurement `M7.58` rests on: waking one waiter per
        // released connection rather than all of them. A counter frozen at zero
        // makes that measurement unfalsifiable, which is worse than not having
        // it, because the assertion still reads as evidence.
        //
        // A futile wakeup is a waiter that wakes and finds nothing, so ringing
        // the doorbell without releasing anything produces one deliberately.
        let (pool, clock) = pool(1);
        let held = pool.acquire(&key(), never(&clock)).await.unwrap();

        let waiting = {
            let pool = pool.clone();
            let deadline = never(&clock);
            tokio::spawn(async move { pool.acquire(&key(), deadline).await })
        };
        while pool.stats(&key()).waiting == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(pool.futile_wakeups(), 0, "nothing has been woken yet");

        // Wake it with no connection available. It must find nothing, count the
        // wakeup, and park again.
        let ring = || {
            let bucket = pool.bucket(&key());
            let entry = bucket.lock();
            let waker = entry.queue.slots[entry.queue.head.unwrap()]
                .waker
                .clone()
                .unwrap();
            drop(entry);
            waker.wake();
        };
        ring();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            pool.futile_wakeups(),
            1,
            "a waiter woken with no connection available was not counted"
        );
        assert_eq!(pool.stats(&key()).waiting, 1, "it should have parked again");

        // A second futile wakeup counts again, so the counter accumulates
        // rather than latching at one.
        ring();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(pool.futile_wakeups(), 2);

        // And a real release still moves the waiter on.
        drop(held);
        assert!(waiting.await.unwrap().is_ok());
    }

    fn key() -> PoolKey {
        PoolKey::new(ServerId::new("db-1", 5432), "tenant_acme", "acme_app")
    }

    /// A connector that counts opens and can be told to fail or to hang.
    #[derive(Debug, Default)]
    struct FakeConnector {
        cap: AtomicU32,
        opens: AtomicU32,
        fail: AtomicU32,
    }

    impl FakeConnector {
        fn opens(&self) -> u32 {
            self.opens.load(Ordering::SeqCst)
        }

        /// Makes the next `n` connection attempts fail.
        fn fail_next(&self, n: u32) {
            self.fail.store(n, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl Connector for FakeConnector {
        type Connection = u32;

        async fn connect(&self, key: &PoolKey) -> Result<u32, PoolError> {
            let cap = self.cap.load(Ordering::SeqCst);
            if cap != 0 {
                return Err(PoolError::AtCap {
                    server: key.server().clone(),
                    cap,
                });
            }
            // Deprecated from 1.100; `try_update` is unstable on the 1.94
            // MSRV. See `pgprox-core`'s `buf.rs`. `M101.0`.
            #[allow(deprecated)]
            let failing = self
                .fail
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            if failing {
                return Err(PoolError::ConnectFailed {
                    server: key.server().clone(),
                    reason: "refused by the fake".into(),
                });
            }
            Ok(self.opens.fetch_add(1, Ordering::SeqCst) + 1)
        }
    }

    /// A server allowance shared by every key: a connection counts against
    /// it until it is retired. `M141.2`.
    #[derive(Debug)]
    struct SharedAllowance {
        cap: u32,
        live: AtomicU32,
        next: AtomicU32,
        retired: std::sync::Mutex<Vec<u32>>,
    }

    impl SharedAllowance {
        fn new(cap: u32) -> Self {
            Self {
                cap,
                live: AtomicU32::new(0),
                next: AtomicU32::new(0),
                retired: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl Connector for SharedAllowance {
        type Connection = u32;

        async fn connect(&self, key: &PoolKey) -> Result<u32, PoolError> {
            if self.live.load(Ordering::SeqCst) >= self.cap {
                return Err(PoolError::AtCap {
                    server: key.server().clone(),
                    cap: self.cap,
                });
            }
            self.live.fetch_add(1, Ordering::SeqCst);
            Ok(self.next.fetch_add(1, Ordering::SeqCst) + 1)
        }

        async fn retire(&self, connection: u32) {
            self.live.fetch_sub(1, Ordering::SeqCst);
            self.retired.lock().unwrap().push(connection);
        }
    }

    #[derive(Debug, Default)]
    struct HeldOpens {
        started: AtomicU32,
        return_first: bool,
    }

    #[async_trait::async_trait]
    impl Connector for HeldOpens {
        type Connection = ();

        async fn connect(&self, _key: &PoolKey) -> Result<(), PoolError> {
            let started = self.started.fetch_add(1, Ordering::SeqCst);
            if self.return_first && started == 0 {
                return Ok(());
            }
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn cold_pool_keys_share_the_servers_open_budget_and_release_it_on_cancel() {
        use std::task::Poll;

        let clock = FakeClock::new();
        let pool = LivePool::new(
            HeldOpens::default(),
            Arc::new(clock.clone()),
            Arc::new(crate::jitter::FixedJitter(0.0)),
            PoolConfig::default(),
        );
        let keys: Vec<_> = (0..32)
            .map(|n| {
                PoolKey::new(
                    ServerId::new("same-server", 5432),
                    format!("tenant-{n}"),
                    "app",
                )
            })
            .collect();
        let mut requests = Vec::new();
        for key in &keys {
            let mut request = pool.acquire(key, never(&clock));
            std::future::poll_fn(|cx| {
                assert!(request.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            requests.push(Some(request));
        }

        let active = pool.connector.started.load(Ordering::SeqCst);
        assert!(
            (1..=16).contains(&active),
            "{active} concurrent server handshakes"
        );
        let other = PoolKey::new(ServerId::new("another-server", 5432), "tenant", "app");
        let mut independent = pool.acquire(&other, never(&clock));
        std::future::poll_fn(|cx| {
            assert!(independent.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(pool.connector.started.load(Ordering::SeqCst), active + 1);

        let expired = PoolKey::new(keys[0].server().clone(), "expired", "app");
        assert!(matches!(
            pool.acquire(&expired, clock.now()).await,
            Err(PoolError::Timeout { .. })
        ));
        assert_eq!(pool.stats(&expired).waiting, 0);

        drop(requests[0].take());
        let queued = requests[active as usize].as_mut().unwrap();
        std::future::poll_fn(|cx| {
            assert!(queued.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(pool.connector.started.load(Ordering::SeqCst), active + 2);
    }

    #[tokio::test]
    async fn waiting_to_open_can_take_a_warm_connection_that_returns() {
        use std::task::Poll;

        let clock = FakeClock::new();
        let pool = LivePool::new(
            HeldOpens {
                return_first: true,
                ..HeldOpens::default()
            },
            Arc::new(clock.clone()),
            Arc::new(crate::jitter::FixedJitter(0.0)),
            PoolConfig::default(),
        );
        let warm_key = key();
        let mut held = pool.acquire(&warm_key, never(&clock)).await.unwrap();
        let warm_id = held.id();

        let other_keys: Vec<_> = (0..MAX_OPENING_PER_SERVER)
            .map(|n| PoolKey::new(warm_key.server().clone(), format!("cold-{n}"), "app"))
            .collect();
        let mut opening = Vec::new();
        for key in &other_keys {
            let mut request = pool.acquire(key, never(&clock));
            std::future::poll_fn(|cx| {
                assert!(request.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            opening.push(request);
        }

        let mut waiting = pool.acquire(&warm_key, never(&clock));
        std::future::poll_fn(|cx| {
            assert!(waiting.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        held.release_clean();
        drop(held);

        let resumed = std::future::poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx))).await;
        let acquired = match resumed {
            Poll::Ready(result) => result.ok(),
            Poll::Pending => None,
        };
        assert_eq!(
            acquired.as_ref().map(UpstreamGuard::id),
            Some(warm_id),
            "client still waiting for a dial although its warm connection returned"
        );
        assert_eq!(
            pool.connector.started.load(Ordering::SeqCst),
            u32::try_from(MAX_OPENING_PER_SERVER + 1).unwrap()
        );
        assert_eq!(pool.stats(&warm_key).waiting, 0);
    }

    #[tokio::test]
    async fn cancelling_a_pending_open_wakes_the_caller_without_a_pool_slot() {
        use std::task::{Context, Wake, Waker};

        #[derive(Default)]
        struct Woken(std::sync::atomic::AtomicBool);
        impl Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let (pool, clock) = pool(2);
        let key = key();
        pool.opening_by_server
            .lock()
            .unwrap()
            .insert(key.server().clone(), Arc::new(Semaphore::new(0)));

        let opening_woken = Arc::new(Woken::default());
        let opening_waker = Waker::from(Arc::clone(&opening_woken));
        let mut first = pool.acquire(&key, never(&clock));
        assert!(
            first
                .as_mut()
                .poll(&mut Context::from_waker(&opening_waker))
                .is_pending()
        );
        let mut cancelled = pool.acquire(&key, never(&clock));
        assert!(
            cancelled
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );

        let waiting_woken = Arc::new(Woken::default());
        let waiting_waker = Waker::from(Arc::clone(&waiting_woken));
        let mut waiting = pool.acquire(&key, never(&clock));
        assert!(
            waiting
                .as_mut()
                .poll(&mut Context::from_waker(&waiting_waker))
                .is_pending()
        );
        drop(cancelled);

        assert!(waiting_woken.0.load(Ordering::SeqCst));
        assert!(!opening_woken.0.load(Ordering::SeqCst));
    }

    fn pool(max: u32) -> (Arc<LivePool<FakeConnector>>, FakeClock) {
        let clock = FakeClock::new();
        let pool = LivePool::quota_managed(
            FakeConnector::default(),
            Arc::new(clock.clone()),
            Arc::new(crate::jitter::FixedJitter(0.0)),
            PoolConfig {
                max_size: max,
                ..PoolConfig::default()
            },
        );
        (pool, clock)
    }

    fn never(clock: &FakeClock) -> Instant {
        clock.now() + Duration::from_secs(3_600)
    }

    /// A pool whose retry policy is real, backed by real (but microsecond-
    /// scale) delays, so a test that exercises it does not sit for seconds.
    /// `jitter` fixes the roll rather than drawing one, so a test can assert
    /// on the exact number of attempts made and, where it matters, the
    /// resulting connection count, rather than only on a bound.
    fn pool_with_retry(
        retry: pgprox_core::retry::RetryConfig,
        jitter: f64,
    ) -> Arc<LivePool<FakeConnector>> {
        let clock = FakeClock::new();
        LivePool::new(
            FakeConnector::default(),
            Arc::new(clock),
            Arc::new(crate::jitter::FixedJitter(jitter)),
            PoolConfig {
                max_size: 4,
                retry,
                ..PoolConfig::default()
            },
        )
    }

    #[tokio::test]
    async fn acquiring_from_an_empty_pool_opens_a_connection() {
        let (pool, clock) = pool(4);
        let guard = pool.acquire(&key(), never(&clock)).await.unwrap();

        assert_eq!(pool.stats(&key()).active, 1);
        assert_eq!(
            pool.with_connection(&key(), guard.id(), |c| *c),
            Some(1),
            "the guard does not reach its connection"
        );
    }

    #[tokio::test]
    async fn a_dial_that_fails_once_is_retried_and_then_succeeds() {
        // The safe case ADR 0029 is about: a dial that never opened a
        // connection has sent nothing to any server, so trying again costs
        // nothing and needs no bookkeeping about what a statement did.
        let pool = pool_with_retry(
            pgprox_core::retry::RetryConfig {
                attempts: 2,
                base: Duration::from_micros(1),
                max: Duration::from_millis(1),
            },
            0.0,
        );
        pool.connector.fail_next(1);

        let guard = pool.acquire(&key(), never(&FakeClock::new())).await;
        assert!(
            guard.is_ok(),
            "the pool gave up after one failure against a policy allowing two retries"
        );
        assert_eq!(
            pool.connector.opens(),
            1,
            "exactly one dial succeeded, after exactly one failed"
        );
    }

    #[tokio::test]
    async fn retry_off_by_default_reports_the_first_failure() {
        // The default is `attempts: 0`. Nothing here opts in, so the first
        // failure must be the only one, exactly as it was before this
        // existed.
        let pool = pool_with_retry(pgprox_core::retry::RetryConfig::default(), 0.0);
        pool.connector.fail_next(1);

        let err = pool
            .acquire(&key(), never(&FakeClock::new()))
            .await
            .unwrap_err();
        assert!(
            matches!(err, PoolError::ConnectFailed { .. }),
            "the default policy retried when it is documented not to"
        );
    }

    #[tokio::test]
    async fn a_dial_that_never_recovers_is_reported_once_the_policy_is_exhausted() {
        let pool = pool_with_retry(
            pgprox_core::retry::RetryConfig {
                attempts: 3,
                base: Duration::from_micros(1),
                max: Duration::from_millis(1),
            },
            0.0,
        );
        // More failures than the policy allows attempts to survive: the
        // dial never succeeds, so the connection count staying at zero is
        // part of what this proves.
        pool.connector.fail_next(10);

        let err = pool
            .acquire(&key(), never(&FakeClock::new()))
            .await
            .unwrap_err();
        assert!(matches!(err, PoolError::ConnectFailed { .. }));
        assert_eq!(
            pool.connector.opens(),
            0,
            "a dial that never succeeds must never report a connection open"
        );
    }

    #[tokio::test]
    async fn a_clean_release_is_reused_and_a_dirty_one_is_closed() {
        let (pool, clock) = pool(4);

        let mut guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        let first = guard.id();
        guard.release_clean();
        drop(guard);
        assert_eq!(pool.stats(&key()).idle, 1);

        let guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        assert_eq!(guard.id(), first, "a warm connection was not reused");
        assert_eq!(pool.connector.opens(), 1);

        // Dropped without a clean release, as a cancelled transaction would be.
        drop(guard);
        assert_eq!(pool.stats(&key()).idle, 0);
        assert_eq!(pool.stats(&key()).active, 0);
        assert_eq!(
            pool.with_connection(&key(), first, |c| *c),
            None,
            "a discarded connection's socket was kept"
        );
    }

    #[tokio::test]
    async fn take_warm_hands_over_a_warm_connection_and_its_payload_together() {
        // `M102.4`. The relay tries this before `acquire` then
        // `take_connection`. With nothing idle it must change nothing, so the
        // caller's `acquire` behaves as if it had not been asked; with a warm
        // connection it must leave the pool as the two calls would have.
        let (pool, clock) = pool(1);
        assert!(
            pool.take_warm(&key()).is_none(),
            "a pool with no key handed something over"
        );

        let mut guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        let first = guard.id();
        assert!(
            pool.take_warm(&key()).is_none(),
            "a checked-out connection was handed over"
        );
        assert_eq!(pool.stats(&key()).active, 1, "declining changed the pool");
        assert_eq!(pool.stats(&key()).waiting, 0);
        let payload = pool.take_connection(&key(), first).unwrap();
        pool.return_connection(&key(), first, payload);
        guard.release_clean();
        drop(guard);
        assert_eq!(pool.stats(&key()).idle, 1);

        let (guard, taken) = pool.take_warm(&key()).unwrap().unwrap();
        assert_eq!(guard.id(), first, "a warm connection was not reused");
        assert_eq!(
            taken,
            Some(payload),
            "the warm connection's payload was not taken"
        );
        assert_eq!(
            pool.with_connection(&key(), first, |c| *c),
            None,
            "the payload was left behind"
        );
        assert_eq!(pool.connector.opens(), 1);
        assert_eq!(pool.stats(&key()).active, 1);
        assert_eq!(pool.stats(&key()).idle, 0);

        // At the cap there is nothing to take, and a waiter queued behind the
        // held connection is still woken by its release, which now rings the
        // doorbell from the entry rather than from the map.
        assert!(pool.take_warm(&key()).is_none());
        let waiter = {
            let pool = Arc::clone(&pool);
            let deadline = never(&clock);
            tokio::spawn(async move { pool.acquire(&key(), deadline).await })
        };
        while pool.stats(&key()).waiting == 0 {
            tokio::task::yield_now().await;
        }
        let mut guard = guard;
        pool.return_connection(&key(), first, payload);
        guard.release_clean();
        drop(guard);
        let woken = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("a waiter was not woken by a release")
            .unwrap()
            .unwrap();
        assert_eq!(woken.id(), first);
    }

    #[tokio::test]
    async fn a_waiter_is_woken_by_a_release_rather_than_by_polling() {
        // At a hundred thousand client connections a poll interval is not a
        // small number of wakeups, and the latency it trades against is the
        // one an operator notices first.
        let (pool, clock) = pool(1);
        let mut held = pool.acquire(&key(), never(&clock)).await.unwrap();
        held.release_clean();

        let waiter = {
            let pool = Arc::clone(&pool);
            let deadline = never(&clock);
            tokio::spawn(async move { pool.acquire(&key(), deadline).await })
        };

        // Let the waiter reach the point of parking.
        tokio::task::yield_now().await;
        assert_eq!(pool.stats(&key()).waiting, 1);

        drop(held);
        let acquired = waiter.await.unwrap();
        assert!(acquired.is_ok(), "the waiter was never woken");
        assert_eq!(pool.stats(&key()).waiting, 0);
    }

    #[tokio::test]
    async fn one_release_wakes_one_waiter_rather_than_all_of_them() {
        // `M7.58`. `notify_waiters` woke every waiter for every release, and
        // at five hundred clients against sixty connections that was four
        // hundred and forty tasks woken to hand out one. Each took the pool's
        // mutex to be told to wait, then twice more building and dropping a
        // `WaitGuard`, which is what `M9.10`'s profile is a picture of.
        //
        // The count is what this checks, because "it still works" was already
        // true of the herd.
        let (pool, clock) = pool(1);
        let mut held = pool.acquire(&key(), never(&clock)).await.unwrap();
        held.release_clean();

        let mut waiters = Vec::new();
        for _ in 0..8 {
            let pool = Arc::clone(&pool);
            let deadline = never(&clock);
            waiters.push(tokio::spawn(
                async move { pool.acquire(&key(), deadline).await },
            ));
        }
        // Let all eight reach the point of parking.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(pool.stats(&key()).waiting, 8);

        // One connection back. Exactly one waiter may leave the queue, and the
        // other seven must still be parked rather than having woken, taken the
        // lock, and gone back to sleep.
        drop(held);
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(pool.stats(&key()).waiting, 7);

        // The queue length is 7 either way, which is why it cannot be the
        // assertion: with the herd, all eight woke, one won, and seven took
        // the lock to be told to wait again. Only the wakeup count sees that.
        assert_eq!(
            pool.futile_wakeups(),
            0,
            "a release woke waiters it had no connection for"
        );

        // And the rest are not stranded: each release moves exactly one on.
        for expected in (0..7).rev() {
            let mut next = None;
            for waiter in &mut waiters {
                if waiter.is_finished() {
                    next = Some(waiter);
                    break;
                }
            }
            let mut guard = next
                .expect("no waiter finished")
                .await
                .unwrap()
                .expect("a woken waiter failed to acquire");
            guard.release_clean();
            drop(guard);
            waiters.retain(|w| !w.is_finished());
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            assert_eq!(pool.stats(&key()).waiting, expected);
        }
    }

    #[tokio::test]
    async fn a_direct_handoff_survives_cancellation_and_respects_the_cap() {
        let (pool, clock) = pool(1);
        let key = key();
        let deadline = never(&clock);
        let (held, socket) = pool.lease(&key, || deadline).await.unwrap();
        let mut first = Box::pin(pool.lease(&key, || deadline));
        let mut second = Box::pin(pool.lease(&key, || deadline));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        held.recycle(socket.unwrap());
        assert!(pool.bucket(&key).lock().connections.is_empty());
        drop(first);
        assert!(pool.bucket(&key).lock().connections.is_empty());
        let (held, socket) = second.await.unwrap();
        assert_eq!(socket, Some(1));
        held.recycle(socket.unwrap());
        let (held, socket) = pool.lease(&key, || unreachable!("warm")).await.unwrap();
        pool.set_limit(&key, 0);
        held.recycle(socket.unwrap());
        assert_eq!(pool.stats(&key).total(), 0);
        assert!(pool.bucket(&key).lock().connections.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_server_takes_the_longest_idle_connection_of_another_database() {
        // `M141.2`. Idle connections of databases that are done for now held
        // the server's whole allowance, so the next database waited out their
        // idle timeout while the server sat idle. The fleet model's cliff.
        let clock = FakeClock::new();
        let pool = LivePool::quota_managed(
            Arc::new(SharedAllowance::new(2)),
            Arc::new(clock.clone()),
            Arc::new(crate::jitter::FixedJitter(0.0)),
            PoolConfig::default(),
        );
        let db = |name: &str| PoolKey::new(ServerId::new("db-1", 5432), name, "app");
        let elsewhere = PoolKey::new(ServerId::new("db-2", 5432), "old", "app");
        let (old, new, next) = (db("old"), db("new"), db("next"));

        // On another server: older than anything, and never a candidate.
        let (lease, socket) = pool.lease(&elsewhere, || never(&clock)).await.unwrap();
        lease.recycle(socket.unwrap());
        pool.connector.live.store(0, Ordering::SeqCst);
        clock.advance(Duration::from_secs(1));
        for key in [&old, &new] {
            let (lease, socket) = pool.lease(key, || never(&clock)).await.unwrap();
            lease.recycle(socket.unwrap());
            clock.advance(Duration::from_secs(1));
        }

        let (held, socket) = pool.lease(&next, || never(&clock)).await.unwrap();
        assert!(socket.is_some(), "the third database got no connection");
        assert_eq!(
            *pool.connector.retired.lock().unwrap(),
            [2],
            "not the oldest"
        );
        assert_eq!(pool.evictions(), 1);
        assert_eq!(pool.stats(&old).total(), 0);
        assert_eq!(pool.stats(&new).idle, 1);
        assert_eq!(pool.stats(&elsewhere).idle, 1);

        // A connection in use is never taken: with nothing idle on the
        // server the open parks and fails at its deadline as before.
        let (busy, _socket) = pool.lease(&new, || never(&clock)).await.unwrap();
        let deadline = clock.now() + Duration::from_millis(20);
        let refused = pool.lease(&db("last"), || deadline).await;
        assert!(
            matches!(refused, Err(PoolError::AtCap { cap: 2, .. })),
            "{:?}",
            refused.map(|_| ())
        );
        assert_eq!(pool.evictions(), 1);
        drop((held, busy));
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_server_takes_an_idle_connection_from_a_worker_holding_one_other_database() {
        // `M108.6`. The scan skips a pool with no other database in it
        // without locking its directory. In the caller's own pool one key is
        // the caller's; in a worker's pool one key may be the only victim.
        let clock = FakeClock::new();
        let pool = LivePool::quota_managed(
            Arc::new(SharedAllowance::new(1)),
            Arc::new(clock.clone()),
            Arc::new(crate::jitter::FixedJitter(0.0)),
            PoolConfig::default(),
        );
        let workers = pool.split_workers(2);
        let db = |name: &str| PoolKey::new(ServerId::new("db-1", 5432), name, "app");
        let (old, new) = (db("old"), db("new"));

        let (lease, socket) = workers[1].lease(&old, || never(&clock)).await.unwrap();
        lease.recycle(socket.unwrap());
        clock.advance(Duration::from_secs(1));

        let (held, socket) = workers[0].lease(&new, || never(&clock)).await.unwrap();
        assert!(
            socket.is_some(),
            "the worker's idle connection was not taken"
        );
        assert_eq!(*pool.connector.retired.lock().unwrap(), [1]);
        assert_eq!(pool.evictions(), 1);

        // Alone on its server with the allowance full and nothing idle: no
        // eviction, the open parks and fails at its deadline as before.
        let deadline = clock.now() + Duration::from_millis(20);
        let refused = workers[0].lease(&new, || deadline).await;
        assert!(matches!(refused, Err(PoolError::AtCap { cap: 1, .. })));
        assert_eq!(pool.evictions(), 1);
        drop(held);
    }

    #[tokio::test]
    async fn workers_share_the_server_handshake_budget() {
        let clock = FakeClock::new();
        let pool = LivePool::quota_managed(
            Arc::new(FakeConnector::default()),
            Arc::new(clock.clone()),
            Arc::new(crate::jitter::FixedJitter(0.0)),
            PoolConfig::default(),
        );
        let key = key();
        let workers = pool.split_workers(2);
        let budget = Arc::new(Semaphore::new(0));
        pool.opening_by_server
            .lock()
            .unwrap()
            .insert(key.server().clone(), budget.clone());
        let mut pending = workers[1].acquire(&key, never(&clock));
        assert!(
            pending
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        budget.add_permits(1);
        assert!(pending.await.is_ok());
        assert_eq!(workers[1].stats(&key).limit, 1);
    }

    #[tokio::test]
    async fn scarce_worker_capacity_rotates_over_all_waiting_shards() {
        let clock = FakeClock::new();
        let pool = LivePool::quota_managed(
            Arc::new(FakeConnector::default()),
            Arc::new(clock.clone()),
            Arc::new(crate::jitter::FixedJitter(0.0)),
            PoolConfig::default(),
        );
        let workers = pool.split_workers(3);
        let key = key();
        for worker in &workers {
            worker.local_limit(&key, 0);
            worker.with_pool(&key, Pool::begin_wait);
        }
        let mut turns = [0; 3];
        for _ in 0..6 {
            pool.set_limit(&key, 1);
            assert_eq!(pool.all_stats()[0].1.limit, 1);
            for (i, worker) in workers.iter().enumerate() {
                turns[i] += worker.stats(&key).limit;
            }
        }
        assert_eq!(turns, [2, 2, 2]);
    }

    #[tokio::test]
    async fn a_quiet_sample_keeps_recent_work_but_expires_unused_capacity() {
        let clock = FakeClock::new();
        let pool = LivePool::quota_managed(
            Arc::new(FakeConnector::default()),
            Arc::new(clock.clone()),
            Arc::new(crate::jitter::FixedJitter(0.0)),
            PoolConfig::default(),
        );
        let workers = pool.split_workers(2);
        let key = key();
        let (a, x) = workers[1].lease(&key, || never(&clock)).await.unwrap();
        a.recycle(x.unwrap());
        pool.advance_round();
        assert_eq!(pool.worker_demand(&key), 1);
        assert_eq!(pool.worker_demand(&key), 1);
        pool.advance_round();
        assert_eq!(pool.worker_demand(&key), 0);
    }

    #[tokio::test]
    async fn workers_isolate_sockets_and_share_one_allowance() {
        let clock = FakeClock::new();
        let pool = LivePool::quota_managed(
            Arc::new(FakeConnector::default()),
            Arc::new(clock.clone()),
            Arc::new(crate::jitter::FixedJitter(0.0)),
            PoolConfig::default(),
        );
        let workers = pool.split_workers(2);
        let key = key();
        let (a, x) = workers[0].lease(&key, || never(&clock)).await.unwrap();
        let (b, y) = workers[1].lease(&key, || never(&clock)).await.unwrap();
        assert_ne!(x, y);
        pool.set_limit(&key, 3);
        assert_eq!(pool.all_stats()[0].1.limit, 3);
        assert_eq!(pool.server_usage()[key.server()], 2);
        a.recycle(x.unwrap());
        b.recycle(y.unwrap());
        for (worker, expected) in workers.iter().zip([x, y]) {
            let (guard, socket) = worker.lease(&key, || unreachable!()).await.unwrap();
            assert_eq!(socket, expected);
            guard.recycle(socket.unwrap());
        }
        assert_eq!(
            pool.reap_idle_for(
                &ReapConfig {
                    idle_timeout: Duration::ZERO,
                    ..ReapConfig::default()
                },
                &key
            )
            .unwrap()
            .len(),
            2
        );
    }

    #[tokio::test]
    async fn a_shared_cap_refusal_waits_for_reuse_without_another_dial() {
        let (pool, clock) = pool(2);
        let key = key();
        let (held, socket) = pool.lease(&key, || never(&clock)).await.unwrap();
        pool.connector.cap.store(60, Ordering::SeqCst);
        let mut request = Box::pin(pool.lease(&key, || never(&clock)));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(request.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pool.stats(&key).waiting, 1);
        held.recycle(socket.unwrap());
        let (lease, socket) = request.await.unwrap();
        assert_eq!(socket, Some(1));
        assert_eq!(pool.stats(&key).waiting, 0);
        lease.recycle(socket.unwrap());
        pool.set_limit(&key, 0);
        assert_eq!(pool.stats(&key).idle, 0);
    }

    #[tokio::test]
    async fn a_cold_tenant_retries_only_when_quota_returns() {
        let (pool, clock) = pool(2);
        let key = key();
        pool.connector.cap.store(60, Ordering::SeqCst);
        let mut request = Box::pin(pool.lease(&key, || never(&clock)));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(request.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pool.stats(&key).limit, 0);
        pool.set_limit(&key, 1);
        assert!(request.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pool.stats(&key).waiting, 1);
        pool.connector.cap.store(0, Ordering::SeqCst);
        pool.set_limit(&key, 1);
        let (guard, socket) = request.await.unwrap();
        assert_eq!(socket, Some(1));
        assert_eq!(pool.stats(&key).waiting, 0);
        guard.recycle(socket.unwrap());
        assert_eq!(pool.stats(&key).idle, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn renewed_quota_does_not_restart_the_deadline_or_leak_cancelled_slots() {
        let (pool, clock) = pool(2);
        let key = key();
        pool.connector.cap.store(60, Ordering::SeqCst);
        let deadline = clock.now() + Duration::from_secs(3);
        let mut request = Box::pin(pool.acquire(&key, deadline));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(request.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(Duration::from_secs(2)).await;
        pool.set_limit(&key, 1);
        assert!(request.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(matches!(
            request.as_mut().poll(&mut cx),
            std::task::Poll::Ready(Err(PoolError::AtCap { cap: 60, .. }))
        ));
        assert_eq!(pool.stats(&key).waiting, 0);
        pool.set_limit(&key, 1);
        let mut cancelled = Box::pin(pool.lease(&key, || never(&clock)));
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        pool.set_limit(&key, 1);
        drop(cancelled);
        assert_eq!(pool.stats(&key).waiting, 0);
        pool.connector.cap.store(0, Ordering::SeqCst);
        assert!(pool.acquire(&key, never(&clock)).await.is_ok());
    }

    #[tokio::test]
    async fn excess_sockets_drain_at_the_first_boundary_under_continuous_load() {
        let (pool, clock) = pool(3);
        let key = key();
        let mut busy = Vec::new();
        for _ in 0..3 {
            busy.push(pool.lease(&key, || never(&clock)).await.unwrap());
        }
        pool.set_limit(&key, 2);
        let (held, socket) = busy.pop().unwrap();
        held.recycle(socket.unwrap());
        assert_eq!(pool.stats(&key).total(), 2);
        for (held, socket) in busy {
            held.recycle(socket.unwrap());
        }
        pool.set_limit(&key, 1);
        assert_eq!(pool.stats(&key).idle, 1);
    }

    #[tokio::test]
    async fn expired_cold_checkout_returns_the_opening_slot() {
        let (pool, clock) = pool(1);
        assert!(matches!(
            pool.lease(&key(), || clock.now()).await,
            Err(PoolError::Timeout { .. })
        ));
        assert_eq!(pool.stats(&key()).total(), 0);
        let (_, socket) = pool.lease(&key(), || never(&clock)).await.unwrap();
        assert_eq!(socket, Some(1));
    }

    #[tokio::test]
    async fn direct_checkout_reuses_queue_storage() {
        let (pool, clock) = pool(1);
        let key = key();
        let deadline = never(&clock);
        let mut held = Some(pool.lease(&key, || deadline).await.unwrap());
        let mut cycle = || {
            let mut next = std::pin::pin!(pool.lease(&key, || deadline));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(next.as_mut().poll(&mut cx).is_pending());
            let (guard, socket) = held.take().unwrap();
            guard.recycle(socket.unwrap());
            let std::task::Poll::Ready(Ok(result)) = next.as_mut().poll(&mut cx) else {
                unreachable!("missing direct handoff");
            };
            held = Some(result);
        };
        cycle();
        let measured = allocation_counter::measure(cycle);
        assert_eq!(measured.count_total, 0, "{measured:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_direct_handoff_past_deadline_goes_back_to_the_pool() {
        let (pool, clock) = pool(1);
        let key = key();
        let (held, socket) = pool.lease(&key, || never(&clock)).await.unwrap();
        let mut first = Box::pin(pool.lease(&key, || clock.now() + Duration::from_secs(2)));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        held.recycle(socket.unwrap());
        tokio::time::advance(Duration::from_secs(3)).await;
        assert!(matches!(first.await, Err(PoolError::AtCap { .. })));
        assert_eq!(pool.stats(&key).waiting, 0);
        let (guard, socket) = pool.lease(&key, || unreachable!("warm")).await.unwrap();
        assert_eq!(socket, Some(1));
        drop(guard);
        assert_eq!(pool.stats(&key).total(), 0);
    }

    #[tokio::test]
    async fn queued_handoffs_drain_to_a_lowered_limit() {
        let (pool, clock) = pool(3);
        let key = key();
        let mut held = Vec::new();
        let mut waiting = Vec::new();
        for _ in 0..3 {
            held.push(pool.acquire(&key, never(&clock)).await.unwrap());
        }
        for _ in 0..3 {
            let mut waiter = pool.acquire(&key, never(&clock));
            assert!(
                waiter
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                    .is_pending()
            );
            waiting.push(waiter);
        }
        pool.set_limit(&key, 1);
        for mut guard in held {
            guard.release_clean();
        }
        assert_eq!(pool.stats(&key).active, 1);
        assert_eq!(pool.stats(&key).idle, 0);
        for waiter in waiting {
            let mut guard = waiter.await.unwrap();
            guard.release_clean();
        }
        assert_eq!(pool.stats(&key).idle, 1);
    }

    #[tokio::test]
    async fn a_pool_limit_only_wakes_waiters_for_new_slots() {
        let (pool, clock) = pool(8);
        pool.set_limit(&key(), 0);
        let mut waiting = Vec::new();
        for _ in 0..8 {
            let pool = Arc::clone(&pool);
            let deadline = never(&clock);
            waiting.push(tokio::spawn(
                async move { pool.acquire(&key(), deadline).await },
            ));
        }
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(pool.stats(&key()).waiting, 8);

        pool.set_limit(&key(), 0);
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(pool.futile_wakeups(), 0, "an unchanged limit woke waiters");

        pool.set_limit(&key(), 2);
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            waiting.iter().filter(|waiter| waiter.is_finished()).count(),
            2
        );
        assert_eq!(pool.stats(&key()).waiting, 6);
        assert_eq!(
            pool.futile_wakeups(),
            0,
            "more waiters woke than there were new slots"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_deadline_after_handoff_returns_the_socket_to_the_next_waiter() {
        let (pool, clock) = pool(1);
        let key = key();
        let mut held = pool.acquire(&key, never(&clock)).await.unwrap();
        let mut first = Box::pin(pool.checkout(&key, clock.now() + Duration::from_secs(5)));
        let mut second = Box::pin(pool.checkout(&key, never(&clock)));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        held.release_clean();
        drop(held);
        tokio::time::advance(Duration::from_secs(6)).await;
        assert!(matches!(first.await, Err(PoolError::AtCap { .. })));
        let (guard, socket) = second.await.unwrap();
        assert_eq!(socket, Some(1));
        assert_eq!(pool.stats(&key).waiting, 0);
        drop(guard);
    }

    #[tokio::test]
    async fn cancelling_a_reserved_open_passes_the_slot_on() {
        let (pool, clock) = pool(1);
        let key = key();
        pool.set_limit(&key, 0);
        let mut first = Box::pin(pool.checkout(&key, never(&clock)));
        let mut next = Box::pin(pool.checkout(&key, never(&clock)));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(next.as_mut().poll(&mut cx).is_pending());
        pool.set_limit(&key, 1);
        drop(first);
        let (guard, socket) = next.await.unwrap();
        assert_eq!(socket, Some(1));
        assert!(pool.take_connection(&key, guard.id()).is_none());
        drop(guard);
        assert_eq!(pool.stats(&key).total(), 0);
        assert_eq!(pool.stats(&key).waiting, 0);
    }

    #[tokio::test]
    async fn a_repeated_queued_checkout_needs_no_heap_allocation() {
        let (pool, clock) = pool(1);
        let key = key();
        let deadline = never(&clock);
        let mut held = Some(pool.acquire(&key, deadline).await.unwrap());
        let mut cycle = || {
            let mut next = std::pin::pin!(pool.checkout(&key, deadline));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(next.as_mut().poll(&mut cx).is_pending());
            let mut old = held.take().unwrap();
            old.release_clean();
            drop(old);
            let std::task::Poll::Ready(Ok((guard, Some(socket)))) = next.as_mut().poll(&mut cx)
            else {
                unreachable!("missing reservation");
            };
            assert_eq!(socket, 1);
            pool.return_connection(&key, guard.id(), socket);
            held = Some(guard);
        };
        cycle();
        let measured = allocation_counter::measure(cycle);
        assert_eq!(measured.count_total, 0, "{measured:?}");
    }

    #[tokio::test]
    async fn fifo_reservations_survive_middle_and_woken_cancellation() {
        let (pool, clock) = pool(1);
        let key = key();
        let mut held = pool.acquire(&key, never(&clock)).await.unwrap();
        let id = held.id();
        let queued = || {
            let mut request = pool.acquire(&key, never(&clock));
            assert!(
                request
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                    .is_pending()
            );
            request
        };
        let first = queued();
        let middle = queued();
        let next = queued();
        drop(middle);
        held.release_clean();
        drop(held);
        assert!(
            pool.take_warm(&key).is_none(),
            "a new arrival stole the reservation"
        );
        drop(first);
        assert!(pool.take_warm(&key).is_none());
        let guard = next.await.unwrap();
        assert_eq!(guard.id(), id);
        assert_eq!(pool.stats(&key).waiting, 0);
        assert_eq!(pool.futile_wakeups(), 0);
    }

    #[tokio::test]
    async fn a_newcomer_taking_the_connection_does_not_strand_the_waiter() {
        // Previously this test let the newcomer steal a connection and
        // required the waiter to recover. Enforce the stronger FIFO rule.
        let (pool, clock) = pool(1);
        let key = key();
        let mut held = pool.acquire(&key, never(&clock)).await.unwrap();
        let mut first = pool.acquire(&key, never(&clock));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        held.release_clean();
        drop(held);
        let mut barger = pool.acquire(&key, never(&clock));
        assert!(barger.as_mut().poll(&mut cx).is_pending());
        let mut guard = first.await.unwrap();
        guard.release_clean();
        drop(guard);
        assert!(barger.as_mut().poll(&mut cx).is_ready());
        assert_eq!(pool.stats(&key).waiting, 0);
    }

    #[tokio::test]
    async fn a_waiter_that_misses_its_deadline_gives_up() {
        let clock = FakeClock::new();
        let pool = LivePool::new(
            FakeConnector::default(),
            Arc::new(clock.clone()),
            Arc::new(crate::jitter::FixedJitter(0.0)),
            PoolConfig {
                max_size: 1,
                ..PoolConfig::default()
            },
        );

        let _held = pool.acquire(&key(), never(&clock)).await.unwrap();
        let deadline = Instant::now() + Duration::from_millis(50);

        let err = pool.acquire(&key(), deadline).await.unwrap_err();
        assert!(
            matches!(err, PoolError::AtCap { cap: 1, .. }),
            "a full pool reported the wrong error: {err:?}"
        );
        assert_eq!(
            pool.stats(&key()).waiting,
            0,
            "a waiter that gave up still occupied a slot"
        );
    }

    #[tokio::test]
    async fn a_deadline_already_past_does_not_wait_at_all() {
        let (pool, clock) = pool(1);
        let _held = pool.acquire(&key(), never(&clock)).await.unwrap();

        let err = pool
            .acquire(
                &key(),
                clock.now().checked_sub(Duration::from_secs(1)).unwrap(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PoolError::AtCap { .. }), "{err:?}");
        assert_eq!(pool.stats(&key()).waiting, 0);
    }

    #[tokio::test]
    async fn a_cancelled_waiter_stops_occupying_a_slot() {
        // A client that disconnects mid-wait drops the future, so code after
        // the await never runs. The count has to be restored by a guard.
        let (pool, clock) = pool(1);
        let _held = pool.acquire(&key(), never(&clock)).await.unwrap();

        let waiter = {
            let pool = Arc::clone(&pool);
            let deadline = never(&clock);
            tokio::spawn(async move { pool.acquire(&key(), deadline).await })
        };
        tokio::task::yield_now().await;
        assert_eq!(pool.stats(&key()).waiting, 1);

        waiter.abort();
        let _ = waiter.await;
        assert_eq!(
            pool.stats(&key()).waiting,
            0,
            "a cancelled waiter leaked its place in the count"
        );
    }

    #[tokio::test]
    async fn a_failed_connect_gives_the_slot_back() {
        // Without this a failing upstream would permanently shrink the pool,
        // and a pool that leaked its whole cap would refuse every caller after.
        let (pool, clock) = pool(2);
        pool.connector.fail_next(1);

        let err = pool.acquire(&key(), never(&clock)).await.unwrap_err();
        assert!(matches!(err, PoolError::ConnectFailed { .. }), "{err:?}");
        assert_eq!(pool.stats(&key()).total(), 0, "a failed open kept its slot");

        assert!(
            pool.acquire(&key(), never(&clock)).await.is_ok(),
            "the pool never recovered from a failed connect"
        );
    }

    #[tokio::test]
    async fn a_failed_connect_wakes_the_waiters() {
        // The slot it gives back is room that did not exist a moment ago, and
        // nothing else would tell them.
        let (pool, clock) = pool(1);
        pool.connector.fail_next(1);

        let waiter = {
            let pool = Arc::clone(&pool);
            let deadline = never(&clock);
            tokio::spawn(async move { pool.acquire(&key(), deadline).await })
        };
        let first = pool.acquire(&key(), never(&clock)).await;
        assert!(first.is_err());

        assert!(
            waiter.await.unwrap().is_ok(),
            "a waiter slept through a slot being freed"
        );
    }

    #[tokio::test]
    async fn raising_the_limit_wakes_the_waiters() {
        let (pool, clock) = pool(4);
        pool.set_limit(&key(), 1);
        let _held = pool.acquire(&key(), never(&clock)).await.unwrap();

        let waiter = {
            let pool = Arc::clone(&pool);
            let deadline = never(&clock);
            tokio::spawn(async move { pool.acquire(&key(), deadline).await })
        };
        tokio::task::yield_now().await;
        assert_eq!(pool.stats(&key()).waiting, 1);

        pool.set_limit(&key(), 2);
        assert!(
            waiter.await.unwrap().is_ok(),
            "a waiter slept through the cap being raised"
        );
    }

    #[tokio::test]
    async fn several_waiters_are_all_served_as_connections_return() {
        let (pool, clock) = pool(1);
        let mut held = pool.acquire(&key(), never(&clock)).await.unwrap();
        held.release_clean();

        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let pool = Arc::clone(&pool);
                let deadline = never(&clock);
                tokio::spawn(async move {
                    let mut guard = pool.acquire(&key(), deadline).await?;
                    guard.release_clean();
                    Ok::<(), PoolError>(())
                })
            })
            .collect();

        tokio::task::yield_now().await;
        assert_eq!(pool.stats(&key()).waiting, 3);
        drop(held);

        for waiter in waiters {
            assert!(waiter.await.unwrap().is_ok(), "a waiter was never served");
        }
        assert_eq!(pool.stats(&key()).waiting, 0);
        assert_eq!(
            pool.connector.opens(),
            1,
            "the cap was exceeded while serving waiters"
        );
    }

    #[tokio::test]
    async fn pools_are_kept_apart_by_key() {
        // Two roles on one server are different pools: a connection
        // authenticated as one cannot be handed to the other.
        let (pool, clock) = pool(1);
        let server = ServerId::new("db-1", 5432);
        let a = PoolKey::new(server.clone(), "d", "role_a");
        let b = PoolKey::new(server, "d", "role_b");

        let _first = pool.acquire(&a, never(&clock)).await.unwrap();
        // Bound, not dropped: `is_ok()` would release it before the assertion
        // below could see it.
        let _second = pool
            .acquire(&b, never(&clock))
            .await
            .expect("one role's cap blocked another's");
        assert_eq!(pool.stats(&a).active, 1);
        assert_eq!(pool.stats(&b).active, 1);
    }

    #[tokio::test]
    async fn stats_for_an_unknown_key_are_empty_rather_than_absent() {
        // The admin surface asks about pools that may not exist yet, and an
        // error there would be noise rather than information.
        let (pool, _clock) = pool(1);
        let stats = pool.stats(&key());
        assert_eq!(stats.total(), 0);
        assert_eq!(stats.limit, 0);
    }

    #[test]
    #[allow(clippy::print_stderr)] // The manual benchmark reports its median.
    #[ignore = "manual high-cardinality pool reporting benchmark"]
    fn benchmark_server_snapshot() {
        for servers in [1, 32, 8192] {
            let (pool, _) = pool(4);
            for id in 0..8192 {
                let server = ServerId::new(format!("db-{}", id % servers), 5432);
                pool.set_limit(&PoolKey::new(server, format!("t{id}"), "app"), 4);
            }
            let mut snapshots = Vec::new();
            let mut reports = Vec::new();
            for _ in 0..41 {
                let start = Instant::now();
                let counts = std::hint::black_box(pool.server_counts());
                snapshots.push(start.elapsed());
                assert_eq!(counts.len(), 8192);
                drop(counts);
                let start = Instant::now();
                let totals = std::hint::black_box(pool.server_usage());
                reports.push(start.elapsed());
                assert_eq!(totals.len(), servers);
            }
            snapshots.sort_unstable();
            reports.sort_unstable();
            eprintln!(
                "servers={servers} snapshot={:?} report={:?}",
                snapshots[20], reports[20]
            );
        }
    }

    #[tokio::test]
    async fn a_local_server_count_is_that_servers_pools_and_no_others() {
        let (pool, clock) = pool(32);
        let mut held = Vec::new();
        for (host, db, active, idle) in [
            ("db-1", "a", 3, 4),
            ("db-2", "a", 9, 9),
            ("db-1", "b", 2, 0),
        ] {
            let key = PoolKey::new(ServerId::new(host, 5432), db, "app");
            for _ in 0..active + idle {
                held.push(pool.acquire(&key, never(&clock)).await.unwrap());
            }
            for _ in 0..idle {
                held.pop().unwrap().release_clean();
            }
        }
        let totals = pool.server_usage();
        let usage = |host| {
            totals
                .get(&ServerId::new(host, 5432))
                .copied()
                .unwrap_or_default()
        };
        assert_eq!(usage("db-1"), 9);
        assert_eq!(usage("db-2"), 18);
        assert_eq!(usage("db-3"), 0);
        assert_eq!(totals.len(), 2);
    }

    #[tokio::test]
    async fn reaping_a_batch_keeps_recent_and_checked_out_connections() {
        let (pool, clock) = pool(64);
        let config = ReapConfig {
            keep_warm: 3,
            ..ReapConfig::default()
        };
        let mut held = Vec::new();
        for _ in 0..64 {
            held.push(pool.acquire(&key(), never(&clock)).await.unwrap());
        }
        let active = held.pop().unwrap();
        for mut guard in held.into_iter().rev() {
            guard.release_clean();
        }
        clock.advance(config.idle_timeout);
        let closed = pool.reap_idle(&config);
        assert_eq!(closed, (1..=60).collect::<Vec<_>>());
        assert_eq!(pool.stats(&key()).idle, 3);
        assert_eq!(pool.with_connection(&key(), active.id(), |c| *c), Some(64));
        let reused = pool.acquire(&key(), never(&clock)).await.unwrap();
        assert_eq!(pool.with_connection(&key(), reused.id(), |c| *c), Some(61));
    }

    #[tokio::test]
    async fn a_quiet_pool_reaps_itself_and_lets_go_of_its_sockets() {
        // The reaper names connections and the pool forgets them, but until the
        // payload goes the socket is still open and the upstream is still
        // counting it against its cap.
        let (pool, clock) = pool(4);
        let reaping = ReapConfig::default();

        let mut guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        let id = guard.id();
        guard.release_clean();
        drop(guard);
        assert_eq!(pool.stats(&key()).idle, 1);
        assert_eq!(pool.with_connection(&key(), id, |c| *c), Some(1));

        assert_eq!(
            pool.reap_idle(&reaping).len(),
            0,
            "a freshly idle connection was reaped"
        );

        clock.advance(reaping.idle_timeout);
        assert_eq!(pool.reap_idle(&reaping).len(), 1);
        assert_eq!(pool.stats(&key()).total(), 0, "a quiet pool stayed open");
        assert_eq!(
            pool.with_connection(&key(), id, |c| *c),
            None,
            "a reaped connection's socket was kept open"
        );
    }

    #[tokio::test]
    async fn a_pool_nobody_is_using_is_forgotten_rather_than_kept_forever() {
        // `M24.8`. A `Keyed` was created by the first client of a key and
        // dropped never: `reap_idle` closed the connections and left the
        // `Pool`, and the doorbell map only ever grew. A node that served a
        // tenant which no longer exists held its pool until the process ended,
        // which is small per key and unbounded in the number of keys.
        let (pool, clock) = pool(4);
        let reaping = ReapConfig::default();

        let mut guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        guard.release_clean();
        drop(guard);
        assert_eq!(pool.all_stats().len(), 1);

        clock.advance(reaping.idle_timeout);
        assert_eq!(pool.reap_idle(&reaping).len(), 1);

        assert!(
            pool.all_stats().is_empty(),
            "a pool with nothing open, nobody waiting and nothing checked out \
             was kept: {:?}",
            pool.all_stats()
        );
        assert_eq!(pool.doorbells_held(), 0, "its doorbell outlived it");

        // And it comes back on demand, which is what makes forgetting safe:
        // a pool is created by the first client of a key either way.
        let guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        assert_eq!(pool.all_stats().len(), 1);
        drop(guard);
    }

    #[tokio::test]
    async fn a_pool_still_holding_something_is_not_forgotten() {
        // The other half. Forgetting a key with a connection checked out would
        // lose the connection; forgetting one with an idle connection that is
        // not yet old enough would close it early. Neither is reachable through
        // `reap_idle`, and this is what says so.
        let (pool, clock) = pool(4);
        let reaping = ReapConfig::default();

        // Checked out.
        let mut guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        clock.advance(reaping.idle_timeout * 100);
        assert_eq!(pool.reap_idle(&reaping).len(), 0);
        assert_eq!(pool.all_stats().len(), 1, "a pool in use was forgotten");

        // Idle, and younger than the timeout.
        guard.release_clean();
        drop(guard);
        assert_eq!(pool.reap_idle(&reaping).len(), 0);
        assert_eq!(
            pool.all_stats().len(),
            1,
            "a pool holding a warm connection was forgotten"
        );
    }

    #[tokio::test]
    async fn a_doorbell_somebody_is_holding_is_not_dropped() {
        // The hazard in forgetting a key. A waiter parks on the `Notify` it
        // took out of the map; if the map then drops it, the next release
        // creates a fresh one and rings that, and the waiter sleeps until its
        // own deadline instead.
        //
        // A zero limit is the way to reach it: `acquire` answers `Wait` with
        // nothing open at all, so the pool looks unused while somebody is in it.
        let (pool, clock) = pool(4);
        pool.set_limit(&key(), 0);

        let waiter = {
            let pool = Arc::clone(&pool);
            let deadline = clock.now() + Duration::from_secs(30);
            tokio::spawn(async move { pool.acquire(&key(), deadline).await })
        };
        while pool.stats(&key()).waiting == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        clock.advance(ReapConfig::default().idle_timeout * 100);
        assert_eq!(pool.reap_idle(&ReapConfig::default()), [] as [u32; 0]);

        assert_eq!(
            pool.all_stats().len(),
            1,
            "a pool with a caller waiting in it was forgotten"
        );
        assert_eq!(
            pool.doorbells_held(),
            1,
            "the waiter's doorbell was dropped"
        );

        // And it is still the doorbell that wakes them.
        pool.set_limit(&key(), 4);
        let guard = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("the waiter was never woken")
            .unwrap()
            .unwrap();
        drop(guard);
    }

    #[tokio::test]
    async fn the_reaper_leaves_a_connection_in_use_alone() {
        let (pool, clock) = pool(4);
        let reaping = ReapConfig::default();
        let guard = pool.acquire(&key(), never(&clock)).await.unwrap();

        clock.advance(reaping.idle_timeout * 100);
        assert_eq!(
            pool.reap_idle(&reaping).len(),
            0,
            "a connection in use was closed underneath its transaction"
        );
        assert_eq!(pool.stats(&key()).active, 1);
        drop(guard);
    }

    #[tokio::test]
    async fn a_connection_kept_busy_past_its_lifetime_is_discarded_at_its_next_release() {
        // `M90.12`. A connection released and immediately reused, over and
        // over, never sits idle long enough for `idle_timeout` to reach it --
        // exactly the shape transaction pooling makes ordinary, and exactly
        // the shape `max_lifetime` exists to bound ("gives a rolling restart
        // of the database a way to actually finish"). Before this fix
        // nothing ever marked such a connection, and it lived forever.
        let (pool, clock) = pool(4);
        let reaping = ReapConfig::default();

        let mut guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        let id = guard.id();

        // Aged past `max_lifetime` while still checked out. `reap_idle` is
        // what a background tick calls; it must not close the socket out
        // from under a running transaction, only mark it.
        clock.advance(reaping.max_lifetime);
        assert_eq!(
            pool.reap_idle(&reaping).len(),
            0,
            "a connection in use was closed underneath its transaction"
        );
        assert_eq!(pool.stats(&key()).active, 1, "the mark closed it early");
        assert_eq!(
            pool.with_connection(&key(), id, |c| *c),
            Some(1),
            "the socket was closed before the caller released it"
        );

        // The caller's own boundary rule says this release is clean and safe
        // to reuse -- and would be, if not for the mark reap_idle left.
        guard.release_clean();
        drop(guard);

        assert_eq!(
            pool.stats(&key()).idle,
            0,
            "a connection past its lifetime was returned to the pool anyway"
        );
        assert_eq!(pool.stats(&key()).total(), 0);
        assert_eq!(
            pool.with_connection(&key(), id, |c| *c),
            None,
            "an expired connection's socket was kept open"
        );
    }

    #[tokio::test]
    async fn a_connection_well_within_its_lifetime_is_reused_normally() {
        // The other half: `expire_in_use` must not mark everything, only what
        // has actually outlived `max_lifetime`.
        let (pool, clock) = pool(4);
        let reaping = ReapConfig::default();

        let mut guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        clock.advance(Duration::from_secs(1));
        assert_eq!(pool.reap_idle(&reaping).len(), 0);

        guard.release_clean();
        drop(guard);

        assert_eq!(
            pool.stats(&key()).idle,
            1,
            "a fresh connection was discarded as though it were expired"
        );
    }

    #[tokio::test]
    async fn reaping_frees_room_for_a_caller_at_the_cap() {
        // The reaper is not only housekeeping. A pool full of idle connections
        // for tenants nobody is using is a pool that refuses the tenant who is.
        let (pool, clock) = pool(1);
        let reaping = ReapConfig::default();

        let server = ServerId::new("db-1", 5432);
        let quiet = PoolKey::new(server.clone(), "d", "quiet_role");
        let mut guard = pool.acquire(&quiet, never(&clock)).await.unwrap();
        guard.release_clean();
        drop(guard);

        clock.advance(reaping.idle_timeout);
        assert_eq!(pool.reap_idle(&reaping).len(), 1);
        assert_eq!(pool.stats(&quiet).total(), 0);
    }

    #[tokio::test]
    async fn the_pool_works_through_the_trait_object() {
        // A trait-object acquire returns to the same per-key bucket.
        let (pool, clock) = pool(2);
        let dynamic: Arc<dyn UpstreamPool> = pool;

        let mut guard = dynamic.acquire(&key(), never(&clock)).await.unwrap();
        assert_eq!(dynamic.stats(&key()).active, 1);

        guard.release_clean();
        drop(guard);
        assert_eq!(
            dynamic.stats(&key()).idle,
            1,
            "a guard from the trait object did not return its connection"
        );
    }

    #[tokio::test]
    async fn releasing_a_connection_for_an_unknown_key_is_harmless() {
        let (pool, _clock) = pool(1);
        pool.release(UpstreamId(1), &key(), ReleaseOutcome::Reusable);
        assert_eq!(pool.stats(&key()).total(), 0);
    }

    #[tokio::test]
    async fn every_pool_the_node_holds_is_reportable() {
        // The admin surfaces have no other way to learn which pools exist: one
        // is created by the first client of a database, not by configuration.
        let (pool, clock) = pool(4);
        let other = PoolKey::new(ServerId::new("db-1", 5432), "tenant_globex", "globex_app");

        let _first = pool.acquire(&key(), never(&clock)).await.unwrap();
        let _second = pool.acquire(&other, never(&clock)).await.unwrap();

        let all = pool.all_stats();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].0, key(), "the pools came back in an unstable order");
        assert_eq!(all[0].1.active, 1);
    }

    #[tokio::test]
    async fn a_session_can_take_its_connection_out_and_give_it_back() {
        // The relay awaits on the socket it borrowed, so it cannot borrow it
        // under the pool's lock. Taking it out is what makes that possible.
        let (pool, clock) = pool(4);
        let guard = pool.acquire(&key(), never(&clock)).await.unwrap();

        let taken = pool.take_connection(&key(), guard.id()).expect("taken");
        assert!(
            pool.take_connection(&key(), guard.id()).is_none(),
            "the same connection was handed out twice"
        );

        pool.return_connection(&key(), guard.id(), taken);
        assert!(pool.take_connection(&key(), guard.id()).is_some());
    }

    #[tokio::test]
    async fn a_connection_out_on_loan_is_still_counted_as_checked_out() {
        // Otherwise the pool would open a second connection to serve the next
        // caller while the first was still using the one it took, and the cap
        // would mean nothing.
        let (pool, clock) = pool(1);
        let guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        let _taken = pool.take_connection(&key(), guard.id()).expect("taken");

        assert_eq!(pool.stats(&key()).active, 1);
        assert!(
            pool.acquire(&key(), clock.now() + Duration::from_millis(1))
                .await
                .is_err(),
            "a pool of one handed out a second connection"
        );
    }

    #[tokio::test]
    async fn returning_a_connection_to_a_pool_that_has_gone_drops_it() {
        // Rather than resurrecting the pool. A key with no pool means the
        // node stopped serving that database, and re-creating it here would
        // put a connection somewhere nothing will ever reap it from.
        let (pool, clock) = pool(4);
        let guard = pool.acquire(&key(), never(&clock)).await.unwrap();
        let taken = pool.take_connection(&key(), guard.id()).expect("taken");

        let elsewhere = PoolKey::new(ServerId::new("db-9", 5432), "nope", "nobody");
        pool.return_connection(&elsewhere, guard.id(), taken);

        assert!(pool.take_connection(&elsewhere, guard.id()).is_none());
    }
}
