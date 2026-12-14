//! The pool: which connections exist, who holds them, and when they come back.
//!
//! # The release rule
//!
//! A connection is returned to the pool only at a genuine transaction
//! boundary: `ReadyForQuery` with status `I`, no extended query sequence
//! outstanding, and the session unpinned. Never on SQL text, never on a
//! heuristic.
//!
//! Anything else is closed rather than returned. That is not tidiness: handing
//! a connection sitting inside someone else's transaction to a second client
//! gives them a session already holding locks, mid-way through a unit of work
//! they know nothing about, which is the worst failure this crate can produce
//! because nothing about it looks like an error.
//!
//! [`pgprox_core::pool::UpstreamGuard`] enforces the direction by defaulting to
//! discard, so a guard dropped by a cancelled future, an early return or a
//! panic closes its connection. Reuse takes an explicit call at a point the
//! caller has established is safe.
//!
//! # Sans-I/O
//!
//! This module opens no sockets. It decides which connection a caller should
//! use, whether a new one may be opened, and who waits; the caller does the
//! connecting. That is what lets the release rule and the cap arithmetic be
//! tested exhaustively without a Postgres anywhere.
//!
//! The async [`pgprox_core::pool::UpstreamPool`] implementation wraps this and
//! adds the waiting, in [`crate::live`].

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use pgprox_core::hash::IssuedIds;
use pgprox_core::ids::{PoolKey, ServerId};
use pgprox_core::pool::{PoolError, PoolStats, ReleaseOutcome, UpstreamId};

use crate::statements::{ConnectionStatements, StatementConfig};

/// How a pool is tuned.
///
/// # No floor here
///
/// `M88.13`. This once also had `min_size`, read from config, stored, and
/// consulted by nothing that opens or reaps a connection — a second,
/// unwired place an operator could set a number that silently had no
/// effect. `ReapConfig::keep_warm`, in `crate::reap`, is the field this
/// crate actually uses for a floor, always zero by design: idle upstream
/// connections are what stops a tenant's fan-out across nodes from
/// collapsing on its own, and a node holding a floor for every tenant it
/// ever saw would hold the whole fleet's worth. See the crate's
/// `AGENTS.md` and ADR 0005.
#[derive(Clone, Copy, Debug)]
pub struct PoolConfig {
    /// Connections this pool may hold at once.
    pub max_size: u32,
    /// The limit a new pool starts at, before anything has set one.
    ///
    /// Apart from `max_size` since `M109.4`. The two were one number, so the
    /// ceiling a pool could ever be raised to was also what it could open
    /// before the cluster layer's first allowance reached it, and keeping the
    /// second small held the first at 50 against a cap of 60. Never above
    /// `max_size`; the default leaves a pool starting at its ceiling, as it
    /// did before the split.
    pub initial_limit: u32,
    /// Statement map tuning for connections this pool opens.
    pub statements: StatementConfig,
    /// How a failed attempt to open a new connection is retried.
    ///
    /// Off by default. See [`pgprox_core::retry::RetryConfig`] and ADR 0029:
    /// nothing has been sent to any server when this applies, which is what
    /// makes retrying here safe regardless of what the statement behind the
    /// acquire is.
    pub retry: pgprox_core::retry::RetryConfig,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_size: 20,
            initial_limit: u32::MAX,
            statements: StatementConfig::default(),
            retry: pgprox_core::retry::RetryConfig::default(),
        }
    }
}

/// One upstream connection the pool knows about.
#[derive(Clone, Debug)]
pub struct Connection {
    id: UpstreamId,
    /// Prepared statements this connection holds.
    pub statements: ConnectionStatements,
    /// When it last went idle, for the reaper.
    idle_since: Option<Instant>,
    /// When this connection was opened, for `ReapConfig::max_lifetime`.
    opened_at: Instant,
    /// Set once this connection has outlived `max_lifetime` while checked
    /// out, so [`Pool::release`] discards it instead of returning it.
    ///
    /// A flag read at release rather than `max_lifetime` itself being passed
    /// to `release`: marking happens on `LivePool::reap_idle`'s own cadence,
    /// against whatever `ReapConfig` a caller supplies that tick, and the
    /// mark is the only fact `release` — called from every guard drop, on
    /// the hot path — needs to carry forward.
    expired: bool,
}

impl Connection {
    /// Which connection this is.
    #[must_use]
    pub const fn id(&self) -> UpstreamId {
        self.id
    }

    /// When it went idle, or [`None`] if it is checked out.
    #[must_use]
    pub const fn idle_since(&self) -> Option<Instant> {
        self.idle_since
    }

    /// When this connection was opened.
    #[must_use]
    pub const fn opened_at(&self) -> Instant {
        self.opened_at
    }
}

/// What a caller should do to satisfy an acquire.
#[derive(Clone, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum Acquired {
    /// Use this connection. It is already open and now checked out.
    Reused(UpstreamId),
    /// Open a new connection and call [`Pool::opened`] with it.
    ///
    /// The slot is reserved before the caller starts connecting, so two
    /// callers racing at the cap cannot both be told to open. A caller that
    /// fails to connect must call [`Pool::open_failed`] to give the slot back.
    OpenNew,
    /// The pool is full and every connection is busy. Wait, or give up at the
    /// deadline.
    Wait,
}

/// A pool of upstream connections for one key.
///
/// Sans-I/O: it decides, the caller connects.
#[derive(Debug)]
pub struct Pool {
    config: PoolConfig,
    key: PoolKey,
    /// Connections not currently checked out, most recently used last.
    ///
    /// Reused from the back, so a busy pool keeps a small set of connections
    /// warm and the rest age out. Reusing from the front would touch every
    /// connection in turn and keep them all just barely alive.
    idle: VecDeque<Connection>,
    /// Connections currently checked out.
    ///
    /// [`IssuedIds`] rather than the default hasher. `UpstreamId` is a counter
    /// this node increments, so there is nobody to defend against, and `SipHash`
    /// over it was 39% of `acquire_and_release`. See `pgprox_core::hash` for
    /// the rule and for the keys it does not cover. `M30.3`.
    checked_out: HashMap<UpstreamId, Connection, IssuedIds>,
    /// Slots reserved for connections being opened right now.
    opening: u32,
    /// Callers waiting for a connection.
    waiting: u32,
    /// The cap in force, which the cluster layer may lower below `max_size`.
    limit: u32,
    next_id: u64,
}

impl Pool {
    /// An empty pool for one key.
    #[must_use]
    pub fn new(key: PoolKey, config: PoolConfig) -> Self {
        Self {
            config,
            key,
            idle: VecDeque::new(),
            checked_out: HashMap::default(),
            opening: 0,
            waiting: 0,
            limit: config.initial_limit.min(config.max_size),
            next_id: 1,
        }
    }

    /// Which pool this is.
    #[must_use]
    pub const fn key(&self) -> &PoolKey {
        &self.key
    }

    /// The server this pool connects to.
    #[must_use]
    pub const fn server(&self) -> &ServerId {
        self.key.server()
    }

    /// The cap currently in force.
    #[must_use]
    pub const fn limit(&self) -> u32 {
        self.limit
    }

    /// Lowers or raises the cap, within `max_size`.
    ///
    /// This is how the cluster layer's allowance reaches the pool. Lowering it
    /// below what is already open closes nothing here and now: connections in
    /// use are finishing real transactions, and killing them would turn a quota
    /// change into a client-visible error.
    ///
    /// It drains at the boundaries instead. Nothing new opens above the limit,
    /// and a connection handed back cleanly above it is closed rather than kept
    /// ([`Pool::release`]). So the pool reaches the new cap at the rate its
    /// clients finish transactions, which is as fast as it can be reached
    /// without breaking one.
    pub fn set_limit(&mut self, limit: u32) {
        self.limit = limit.min(self.config.max_size);
    }

    /// Free an idle server slot immediately when the quota moves to another key.
    pub(crate) fn take_excess_idle(&mut self) -> Option<UpstreamId> {
        if self.total() <= self.limit {
            return None;
        }
        self.idle.pop_front().map(|connection| connection.id)
    }

    /// Connections open or being opened.
    #[must_use]
    pub fn total(&self) -> u32 {
        let idle = u32::try_from(self.idle.len()).unwrap_or(u32::MAX);
        let busy = u32::try_from(self.checked_out.len()).unwrap_or(u32::MAX);
        idle.saturating_add(busy).saturating_add(self.opening)
    }

    /// Connections this pool is holding rather than lending: idle, plus the
    /// slots reserved for connections on their way to being opened.
    ///
    /// What [`Pool::release`] measures a returning connection against. Apart
    /// from [`Pool::total`] because the two answer different questions: `total`
    /// is what the server is counting, and this is what this pool would still
    /// have if every client let go at once.
    fn retained(&self) -> u32 {
        let idle = u32::try_from(self.idle.len()).unwrap_or(u32::MAX);
        idle.saturating_add(self.opening)
    }

    /// A snapshot for the admin surface.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        PoolStats {
            active: u32::try_from(self.checked_out.len()).unwrap_or(u32::MAX),
            idle: u32::try_from(self.idle.len()).unwrap_or(u32::MAX),
            waiting: self.waiting,
            limit: self.limit,
        }
    }

    /// Decides how to satisfy an acquire.
    ///
    /// Prefers a warm connection, then opening a new one, then waiting.
    pub fn acquire(&mut self) -> Acquired {
        if let Some(id) = self.reuse() {
            return Acquired::Reused(id);
        }

        if self.total() < self.limit {
            // Reserved before the caller starts connecting. Two callers racing
            // at the cap must not both be told to open, or the pool briefly
            // exceeds a limit the cluster layer promised the server.
            self.opening += 1;
            return Acquired::OpenNew;
        }

        Acquired::Wait
    }

    /// Checks out a warm connection if one is idle, and does nothing else.
    ///
    /// The first preference of [`Self::acquire`] on its own, for a caller
    /// that wants to try it before committing to the rest: it reserves no
    /// slot when there is nothing idle, so declining costs nothing. `M102.4`.
    pub fn reuse(&mut self) -> Option<UpstreamId> {
        // After a cap cut, keep clean returns idle until there is room
        // to lend again. FIFO grants already count as checked out.
        let busy = u32::try_from(self.checked_out.len()).unwrap_or(u32::MAX);
        if busy.saturating_add(self.opening) >= self.limit {
            return None;
        }
        let mut connection = self.idle.pop_back()?;
        connection.idle_since = None;
        let id = connection.id;
        self.checked_out.insert(id, connection);
        Some(id)
    }

    /// Records that a connection the caller was told to open is now open.
    ///
    /// Returns its id, already checked out to the caller that opened it.
    pub fn opened(&mut self, now: Instant) -> UpstreamId {
        self.opening = self.opening.saturating_sub(1);
        let id = UpstreamId(self.next_id);
        self.next_id += 1;
        self.checked_out.insert(
            id,
            Connection {
                id,
                statements: ConnectionStatements::new(self.config.statements),
                idle_since: None,
                opened_at: now,
                expired: false,
            },
        );
        id
    }

    /// Records that opening failed, giving the reserved slot back.
    ///
    /// Without this a failing upstream would permanently shrink the pool: every
    /// attempt would hold a slot no connection ever occupies.
    pub fn open_failed(&mut self) {
        self.opening = self.opening.saturating_sub(1);
    }

    /// Returns a connection according to the outcome its guard carried.
    ///
    /// [`ReleaseOutcome::Discard`] drops it, which is what a release outside a
    /// transaction boundary must do. Returns whether the connection went back
    /// into the pool.
    pub fn release(&mut self, id: UpstreamId, outcome: ReleaseOutcome, now: Instant) -> bool {
        let Some(mut connection) = self.checked_out.remove(&id) else {
            // Not ours, or already released. Releasing twice must not
            // resurrect a connection or corrupt the count.
            return false;
        };

        match outcome {
            // Clean, and there is room for it.
            //
            // Measured against what the pool would be *keeping*, not against
            // its current total. Connections still checked out are in use and
            // are not this decision's to make: counting them would discard a
            // healthy connection because two others happened to be mid
            // transaction, and a pool told to hold one while three were busy
            // would drain to nothing and make the next client reconnect.
            //
            // Bounding the idle set is enough to bound the pool. Nothing new is
            // opened above the limit, and every connection in use eventually
            // comes back through here, so the steady state is at most `limit`
            // whatever the transient was.
            //
            // `!connection.expired` is `M90.12`: a connection marked by
            // `LivePool::reap_idle` for having outlived `max_lifetime` while
            // it was checked out is exactly as clean a release as any other,
            // but returning it to the pool anyway is the bug `max_lifetime`
            // exists to prevent — a rolling restart of the database waiting
            // on a connection that never goes idle long enough for the
            // reaper's `idle_timeout` to reach it.
            ReleaseOutcome::Reusable if self.retained() < self.limit && !connection.expired => {
                connection.idle_since = Some(now);
                self.idle.push_back(connection);
                true
            }
            // Everything else is dropped, and the socket is the caller's to
            // close. Four cases arrive here and all four want the same
            // answer.
            //
            // A clean release the guard above refused, which is a pool over its
            // limit. `M76.1`: returning it regardless is what made a lowered
            // allowance take effect only on a pool that went quiet. Under
            // steady traffic a connection was reused before the reaper's idle
            // timeout could reach it, so a node whose lease was refused held
            // its old count for up to `max_lifetime` while the leader had
            // already handed that capacity to a peer. The ledger's arithmetic
            // was right and the sockets were the problem. A connection this
            // pool is not allowed to have is one the server is still counting.
            //
            // A clean release of a connection marked expired.
            //
            // A `Discard`, which is the release rule at the top of this file.
            //
            // And anything else: `ReleaseOutcome` is `#[non_exhaustive]`, so a
            // variant added later lands here, which is the safe direction. An
            // outcome nobody has taught this pool about must not recycle a
            // connection.
            _ => false,
        }
    }

    /// Marks every checked-out connection that has outlived `max_lifetime`,
    /// so [`Pool::release`] discards it at its next clean release instead of
    /// returning it to the pool.
    ///
    /// Marks rather than closes: a checked-out connection is mid-transaction
    /// as far as this crate can tell, and closing its socket out from under
    /// a running one is the exact failure this crate exists to prevent (see
    /// this module's own doc comment). The release rule already in force —
    /// `ReadyForQuery('I')`, no extended query outstanding, unpinned — is
    /// what makes the *next* release the first point closing it is safe.
    ///
    /// Idempotent: a connection already marked, or one `max_lifetime` has not
    /// yet reached, is left alone. Zero effect when `max_lifetime` is zero,
    /// matching [`crate::reap::is_expired`]'s own "zero means no limit".
    pub fn expire_in_use(&mut self, max_lifetime: Duration, now: Instant) {
        if max_lifetime.is_zero() {
            return;
        }
        for connection in self.checked_out.values_mut() {
            if !connection.expired
                && crate::reap::is_expired(connection.opened_at, max_lifetime, now)
            {
                connection.expired = true;
            }
        }
    }

    /// Records a caller starting to wait.
    pub fn begin_wait(&mut self) {
        self.waiting = self.waiting.saturating_add(1);
    }

    /// Records a caller finishing its wait, successfully or not.
    pub fn end_wait(&mut self) {
        self.waiting = self.waiting.saturating_sub(1);
    }

    /// The error a caller that has given up should report.
    #[must_use]
    pub fn give_up(&self, waited: std::time::Duration) -> PoolError {
        // At the cap and timed out are different things to an operator: one
        // says the server is full, the other says this node is. Reporting the
        // cap when the pool has headroom would send them to the wrong place.
        if self.total() >= self.limit {
            PoolError::AtCap {
                server: self.key.server().clone(),
                cap: self.limit,
            }
        } else {
            PoolError::Timeout {
                server: self.key.server().clone(),
                waited,
            }
        }
    }

    /// A checked-out connection, for its statement map.
    #[must_use]
    pub fn checked_out(&self, id: UpstreamId) -> Option<&Connection> {
        self.checked_out.get(&id)
    }

    /// A checked-out connection, mutably.
    pub fn checked_out_mut(&mut self, id: UpstreamId) -> Option<&mut Connection> {
        self.checked_out.get_mut(&id)
    }

    /// Idle connections, oldest first.
    pub fn idle(&self) -> impl Iterator<Item = &Connection> {
        self.idle.iter()
    }

    /// Whether nothing at all is happening here.
    ///
    /// Nothing open, nothing being opened, nothing checked out, nobody waiting.
    /// A pool in this state is indistinguishable from one that has never
    /// existed, which is what lets the reaper forget it: the next client of the
    /// key builds another. `M24.8`.
    ///
    /// The waiter count is the part that is easy to leave out and the part that
    /// matters, because a pool with a zero limit answers every acquire with
    /// `Wait` while holding nothing at all.
    #[must_use]
    pub fn is_unused(&self) -> bool {
        self.total() == 0 && self.waiting == 0
    }

    /// Decide and remove under one exclusive borrow. Preserve the order of
    /// both the survivors and the oldest-first list returned to the caller.
    pub(crate) fn reap_idle(
        &mut self,
        config: &crate::reap::ReapConfig,
        now: Instant,
    ) -> Vec<UpstreamId> {
        let close = crate::reap::reap(self, config, now).close;
        match close.as_slice() {
            [] => {}
            ids if ids.len() == self.idle.len() => self.idle.clear(),
            [id] => {
                self.close_idle(*id);
            }
            ids => {
                let selected: std::collections::HashSet<_, IssuedIds> =
                    ids.iter().copied().collect();
                self.idle
                    .retain(|connection| !selected.contains(&connection.id));
            }
        }
        close
    }

    /// Drops an idle connection, after the reaper has named it and the caller
    /// has closed its socket.
    ///
    /// Only touches idle connections. A caller passing the id of one that has
    /// since been checked out gets `false` rather than having it removed from
    /// under a running transaction, which is the race between a reap decision
    /// and a client arriving.
    pub fn close_idle(&mut self, id: UpstreamId) -> bool {
        let before = self.idle.len();
        self.idle.retain(|connection| connection.id != id);
        self.idle.len() != before
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn key() -> PoolKey {
        PoolKey::new(ServerId::new("db-1", 5432), "tenant_acme", "acme_app")
    }

    fn pool(max: u32) -> Pool {
        Pool::new(
            key(),
            PoolConfig {
                max_size: max,
                ..PoolConfig::default()
            },
        )
    }

    /// Acquires and completes an open, as a caller would.
    fn open(pool: &mut Pool) -> UpstreamId {
        assert_eq!(pool.acquire(), Acquired::OpenNew);
        pool.opened(Instant::now())
    }

    #[test]
    fn an_empty_pool_opens_rather_than_waiting() {
        let mut pool = pool(4);
        assert_eq!(pool.acquire(), Acquired::OpenNew);
        let id = pool.opened(Instant::now());
        assert_eq!(pool.stats().active, 1);
        assert_eq!(pool.stats().idle, 0);
        assert_eq!(pool.checked_out(id).unwrap().id(), id);
    }

    #[test]
    fn a_connection_is_never_released_mid_transaction() {
        // The rule this milestone is named for. A connection released outside a
        // transaction boundary is closed, not returned: handing one sitting
        // inside someone else's transaction to a second client would give them
        // a session already holding locks, part-way through work they know
        // nothing about, and nothing about it would look like an error.
        let now = Instant::now();
        let mut pool = pool(4);
        let id = open(&mut pool);

        assert!(
            !pool.release(id, ReleaseOutcome::Discard, now),
            "a connection released mid-transaction went back into the pool"
        );
        assert_eq!(pool.stats().idle, 0);
        assert_eq!(pool.stats().active, 0);
        assert_eq!(pool.total(), 0);

        // And the clean case, so the test is not passing by refusing every
        // release.
        let id = open(&mut pool);
        assert!(pool.release(id, ReleaseOutcome::Reusable, now));
        assert_eq!(pool.stats().idle, 1);
    }

    #[test]
    fn a_connection_marked_expired_is_discarded_rather_than_reused() {
        // `M90.12`. `expire_in_use` marks; `release` is what actually acts
        // on the mark, at the first clean release after it, which is the
        // point `Pool`'s own doc says closing a connection is safe.
        let start = Instant::now();
        let mut pool = pool(4);
        let id = pool.opened(start);

        pool.expire_in_use(Duration::from_secs(60), start + Duration::from_secs(60));
        assert!(
            !pool.release(
                id,
                ReleaseOutcome::Reusable,
                start + Duration::from_secs(60)
            ),
            "a connection marked expired went back into the pool"
        );
        assert_eq!(pool.stats().idle, 0);
        assert_eq!(pool.total(), 0);
    }

    #[test]
    fn expire_in_use_leaves_a_young_connection_alone() {
        let start = Instant::now();
        let mut pool = pool(4);
        let id = pool.opened(start);

        pool.expire_in_use(Duration::from_secs(60), start + Duration::from_secs(1));
        assert!(
            pool.release(id, ReleaseOutcome::Reusable, start + Duration::from_secs(1)),
            "a connection well within its lifetime was discarded"
        );
        assert_eq!(pool.stats().idle, 1);
    }

    #[test]
    fn a_zero_max_lifetime_marks_nothing() {
        // Zero means no limit, matching `is_expired`'s own rule -- the
        // disabling value must not be the most destructive one.
        let start = Instant::now();
        let mut pool = pool(4);
        let id = pool.opened(start);

        pool.expire_in_use(Duration::ZERO, start + Duration::from_secs(86_400));
        assert!(pool.release(
            id,
            ReleaseOutcome::Reusable,
            start + Duration::from_secs(86_400)
        ));
        assert_eq!(pool.stats().idle, 1);
    }

    #[test]
    fn expire_in_use_never_touches_an_idle_connection() {
        // The reaper's own job, not this method's: an idle connection is not
        // in `checked_out` at all, so marking it here would be a no-op that
        // could only ever be confused for coverage of the wrong path.
        let start = Instant::now();
        let mut pool = pool(4);
        let id = open(&mut pool);
        pool.release(id, ReleaseOutcome::Reusable, start);
        assert_eq!(pool.stats().idle, 1);

        pool.expire_in_use(Duration::from_secs(1), start + Duration::from_secs(60));
        assert_eq!(
            pool.stats().idle,
            1,
            "an idle connection was closed by expire_in_use rather than left to the reaper"
        );
    }

    #[test]
    fn a_released_connection_is_reused_rather_than_reopened() {
        let now = Instant::now();
        let mut pool = pool(4);
        let first = open(&mut pool);
        pool.release(first, ReleaseOutcome::Reusable, now);

        assert_eq!(
            pool.acquire(),
            Acquired::Reused(first),
            "a warm connection was left idle while a new one was opened"
        );
        assert_eq!(pool.total(), 1);
    }

    #[test]
    fn the_most_recently_used_connection_is_reused_first() {
        // A busy pool keeps a small set warm and lets the rest age out.
        // Reusing the oldest would touch every connection in turn and keep them
        // all just barely alive, which is the opposite of what the reaper
        // wants.
        let now = Instant::now();
        let mut pool = pool(4);
        let a = open(&mut pool);
        let b = open(&mut pool);
        pool.release(a, ReleaseOutcome::Reusable, now);
        pool.release(b, ReleaseOutcome::Reusable, now);

        assert_eq!(pool.acquire(), Acquired::Reused(b));
        assert_eq!(pool.acquire(), Acquired::Reused(a));
    }

    #[test]
    fn the_pool_waits_rather_than_opening_past_its_limit() {
        let mut pool = pool(2);
        open(&mut pool);
        open(&mut pool);

        assert_eq!(pool.acquire(), Acquired::Wait);
        assert_eq!(pool.total(), 2);
    }

    #[test]
    fn a_slot_is_reserved_before_the_caller_connects() {
        // Two callers racing at the cap must not both be told to open, or the
        // pool briefly exceeds a limit the cluster layer promised the server.
        let mut pool = pool(1);
        assert_eq!(pool.acquire(), Acquired::OpenNew);
        assert_eq!(
            pool.acquire(),
            Acquired::Wait,
            "two callers were told to open a single remaining slot"
        );
        assert_eq!(pool.total(), 1, "a reserved slot did not count");
    }

    #[test]
    fn a_failed_open_gives_the_slot_back() {
        // Without this a failing upstream permanently shrinks the pool: every
        // attempt holds a slot no connection ever occupies.
        let mut pool = pool(1);
        assert_eq!(pool.acquire(), Acquired::OpenNew);
        pool.open_failed();

        assert_eq!(pool.total(), 0);
        assert_eq!(
            pool.acquire(),
            Acquired::OpenNew,
            "a failed connection attempt cost the pool a slot forever"
        );
    }

    #[test]
    fn releasing_an_unknown_connection_changes_nothing() {
        // Releasing twice must not resurrect a connection or corrupt the count.
        let now = Instant::now();
        let mut pool = pool(4);
        let id = open(&mut pool);
        assert!(pool.release(id, ReleaseOutcome::Reusable, now));

        assert!(!pool.release(id, ReleaseOutcome::Reusable, now));
        assert_eq!(pool.stats().idle, 1, "a double release duplicated it");
        assert!(!pool.release(UpstreamId(999), ReleaseOutcome::Reusable, now));
        assert_eq!(pool.stats().idle, 1);
    }

    #[test]
    fn the_cluster_layers_allowance_lowers_the_limit() {
        let mut pool = pool(10);
        assert_eq!(pool.limit(), 10);

        pool.set_limit(3);
        assert_eq!(pool.limit(), 3);
        for _ in 0..3 {
            open(&mut pool);
        }
        assert_eq!(pool.acquire(), Acquired::Wait);
    }

    #[test]
    fn the_limit_never_rises_above_max_size() {
        // max_size is the operator's configuration. A cluster allowance may
        // narrow it and must not widen it.
        let mut pool = pool(4);
        pool.set_limit(100);
        assert_eq!(pool.limit(), 4);
    }

    #[test]
    fn lowering_the_limit_does_not_close_connections_in_use() {
        // They are finishing real transactions. Killing them would turn a
        // quota change into a client-visible error.
        let now = Instant::now();
        let mut pool = pool(10);
        let a = open(&mut pool);
        let b = open(&mut pool);
        let c = open(&mut pool);

        pool.set_limit(1);
        assert_eq!(pool.stats().active, 3, "in-flight work was killed");
        assert_eq!(pool.acquire(), Acquired::Wait);

        // It drains under the new cap as work finishes.
        pool.release(a, ReleaseOutcome::Reusable, now);
        pool.release(b, ReleaseOutcome::Discard, now);
        pool.release(c, ReleaseOutcome::Discard, now);
        assert_eq!(pool.total(), 1);
    }

    #[test]
    fn a_clean_release_above_the_limit_is_not_kept() {
        // `M76.1`. Every release here is clean, which is the case that used to
        // never drain: a connection returned at a transaction boundary went
        // back into `idle` whatever the limit said, and under steady traffic it
        // was reused again before the reaper's idle timeout could reach it. A
        // node whose lease was refused therefore held its old count for up to
        // `max_lifetime` while the leader had already freed that capacity for
        // somebody else to lease.
        let now = Instant::now();
        let mut pool = pool(10);
        let open_five: Vec<_> = (0..5).map(|_| open(&mut pool)).collect();

        pool.set_limit(2);
        for id in open_five {
            pool.release(id, ReleaseOutcome::Reusable, now);
        }

        assert_eq!(
            pool.total(),
            2,
            "a pool over its limit kept every connection a client handed back"
        );
        assert_eq!(pool.stats().idle, 2);
    }

    #[test]
    fn steady_traffic_under_a_lowered_limit_converges_on_it() {
        // The shape of the bug rather than one release of it. A busy pool
        // acquires and releases continuously, so nothing is ever idle long
        // enough for the reaper, which is why this had to be the release path.
        let now = Instant::now();
        let mut pool = pool(10);
        let mut held: Vec<_> = (0..6).map(|_| open(&mut pool)).collect();
        pool.set_limit(2);

        for _ in 0..50 {
            for id in held.drain(..) {
                pool.release(id, ReleaseOutcome::Reusable, now);
            }
            // And straight back out again, the way a warm pool is used.
            while let Acquired::Reused(id) = pool.acquire() {
                held.push(id);
            }
        }
        for id in held.drain(..) {
            pool.release(id, ReleaseOutcome::Reusable, now);
        }

        assert_eq!(
            pool.total(),
            2,
            "reuse kept the pool above a limit it had been given"
        );
    }

    #[test]
    fn a_clean_release_inside_the_limit_is_still_kept() {
        // The direction that must not change. Discarding a healthy connection
        // costs a reconnect on the next statement, and the whole point of a
        // pool is not paying that.
        let now = Instant::now();
        let mut pool = pool(10);
        let a = open(&mut pool);
        let b = open(&mut pool);

        pool.release(a, ReleaseOutcome::Reusable, now);
        pool.release(b, ReleaseOutcome::Reusable, now);
        assert_eq!(
            pool.stats().idle,
            2,
            "a pool under its limit threw work away"
        );
        assert_eq!(
            pool.acquire(),
            Acquired::Reused(b),
            "the warm one was not reused"
        );
    }

    #[test]
    fn stats_report_what_the_admin_surface_needs() {
        let now = Instant::now();
        let mut pool = pool(5);
        let a = open(&mut pool);
        open(&mut pool);
        pool.release(a, ReleaseOutcome::Reusable, now);
        pool.begin_wait();
        pool.begin_wait();

        let stats = pool.stats();
        assert_eq!(stats.active, 1);
        assert_eq!(stats.idle, 1);
        assert_eq!(stats.waiting, 2);
        assert_eq!(stats.limit, 5);
        assert_eq!(stats.total(), 2);
        assert!(stats.has_headroom());

        pool.end_wait();
        assert_eq!(pool.stats().waiting, 1);
    }

    #[test]
    fn the_waiter_count_does_not_go_negative() {
        // It is a metric an operator reads. Wrapping to four billion waiters
        // would look like an incident.
        let mut pool = pool(1);
        pool.end_wait();
        assert_eq!(pool.stats().waiting, 0);
    }

    #[test]
    fn giving_up_at_the_cap_and_on_a_timeout_are_different_errors() {
        // One says the server is full, the other says this node is slow.
        // Reporting the cap when the pool has headroom sends an operator to
        // the wrong place entirely.
        let mut pool = pool(1);
        open(&mut pool);
        assert!(matches!(
            pool.give_up(Duration::from_secs(1)),
            PoolError::AtCap { cap: 1, .. }
        ));

        let mut roomy = Pool::new(
            key(),
            PoolConfig {
                max_size: 4,
                ..PoolConfig::default()
            },
        );
        open(&mut roomy);
        assert!(matches!(
            roomy.give_up(Duration::from_secs(1)),
            PoolError::Timeout { .. }
        ));
    }

    #[test]
    fn a_connection_carries_its_own_statement_map() {
        // Which is what makes replay-on-acquire possible: the pool hands back a
        // connection that remembers what it has prepared.
        use crate::statements::{GlobalName, Preparation};

        let now = Instant::now();
        let mut pool = pool(4);
        let id = open(&mut pool);
        let global = GlobalName::for_sql("SELECT $1");

        let connection = pool.checked_out_mut(id).unwrap();
        assert_eq!(
            connection.statements.prepare_for(&global),
            Preparation::Replay { evict: Vec::new() }
        );

        pool.release(id, ReleaseOutcome::Reusable, now);
        assert_eq!(pool.acquire(), Acquired::Reused(id));
        assert_eq!(
            pool.checked_out_mut(id)
                .unwrap()
                .statements
                .prepare_for(&global),
            Preparation::AlreadyHeld,
            "a reused connection forgot what it had prepared"
        );
    }

    #[test]
    fn an_idle_connection_records_when_it_went_idle() {
        let now = Instant::now();
        let mut pool = pool(4);
        let id = open(&mut pool);
        assert_eq!(pool.checked_out(id).unwrap().idle_since(), None);

        pool.release(id, ReleaseOutcome::Reusable, now);
        assert_eq!(pool.idle().next().unwrap().idle_since(), Some(now));

        // Checking it out again clears the mark, so the reaper cannot close a
        // connection that is in use.
        pool.acquire();
        assert_eq!(pool.checked_out(id).unwrap().idle_since(), None);
    }

    #[test]
    fn pool_config_has_no_floor_field() {
        // `M88.13`. `min_size` was read from config, stored, and consulted by
        // nothing that opens or reaps a connection: `ReapConfig::keep_warm`
        // is the field this crate actually uses for a floor, and it is
        // always zero by design (see the module docs and the crate's
        // `AGENTS.md`). A field that duplicates a concept the crate already
        // implements correctly elsewhere, under a different name, and does
        // nothing itself is worse than no field: it is a second place an
        // operator could set a number that silently has no effect.
        //
        // Named exhaustively rather than with `..PoolConfig::default()`, so
        // a field added back here — under this name or another that meant
        // the same unwired thing — would be a compile error in this test
        // rather than a silent pass. That is also this test's whole proof:
        // it does not compile against a `PoolConfig` that still requires a
        // `min_size` to be named.
        let _ = PoolConfig {
            max_size: 20,
            initial_limit: 20,
            statements: StatementConfig::default(),
            retry: pgprox_core::retry::RetryConfig::default(),
        };
    }

    #[test]
    fn a_new_pool_starts_at_its_initial_limit_and_may_be_raised_to_its_ceiling() {
        // `M109.4`. The ceiling and the starting limit are two numbers, so a
        // pool can be allowed the whole cap without opening it before the
        // cluster layer has said so.
        let mut pool = Pool::new(
            key(),
            PoolConfig {
                max_size: 60,
                initial_limit: 30,
                ..PoolConfig::default()
            },
        );
        assert_eq!(
            pool.limit(),
            30,
            "a new pool started above its initial limit"
        );
        pool.set_limit(60);
        assert_eq!(pool.limit(), 60, "the ceiling was not reachable");
        pool.set_limit(u32::MAX);
        assert_eq!(pool.limit(), 60, "the limit rose past the ceiling");

        // And an initial limit above the ceiling is the ceiling.
        let capped = Pool::new(
            key(),
            PoolConfig {
                max_size: 4,
                initial_limit: 10,
                ..PoolConfig::default()
            },
        );
        assert_eq!(capped.limit(), 4);
    }

    #[test]
    fn a_pool_reports_its_key_and_server() {
        let pool = pool(1);
        assert_eq!(pool.key(), &key());
        assert_eq!(pool.server(), &ServerId::new("db-1", 5432));
    }

    #[test]
    fn a_zero_limit_pool_only_waits() {
        // What a node with no cluster allowance looks like. It must refuse
        // rather than open, since the allowance is the cap promise.
        let mut pool = pool(4);
        pool.set_limit(0);
        assert_eq!(pool.acquire(), Acquired::Wait);
        assert_eq!(pool.total(), 0);
    }
}
