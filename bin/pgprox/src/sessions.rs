//! What this node is serving right now.
//!
//! A node knows only its own clients. Everything else the admin surfaces
//! report comes from gossip, which carries totals rather than connections,
//! because gossiping one entry per client would put a hundred thousand rows on
//! the wire every second.
//!
//! # Why it holds no session
//!
//! Only what a report needs: who, what state, since when. The session itself
//! is a task with a socket, and a registry that owned one would decide when it
//! ended. Registering and deregistering is the session's own job, which is why
//! [`Registration`] deregisters on drop: a session that panicked mid-query
//! would otherwise be listed forever.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use pgprox_core::admin::{ClientState, ClientView};
use pgprox_core::hash::IssuedIds;
use pgprox_core::ids::{ConnId, NodeId, TenantId};
use pgprox_session::cancel::Registry;

/// One client, as a report sees it.
#[derive(Debug)]
struct Entry {
    // Stable until this tenant's last client deregisters under the same lock.
    tenant_slot: usize,
    tenant: TenantId,
    node: NodeId,
    state: ClientState,
    since: Instant,
    pinned: Option<String>,
    /// How many upstream connections this tenant's grant allows.
    ///
    /// Kept per session because it arrives with the grant and the registry is
    /// the only thing that outlives one. A shed decision weighs the home
    /// node's usage against the tenant's share of this, so a made-up number
    /// here is a client bounced to a node with no room for it.
    budget: u32,
    grant_epoch: u64,
    closing: bool,
    /// Fired to ask this one session to leave, for tenant affinity or for
    /// having been idle past the configured timeout.
    ///
    /// The registry holds the signal rather than the session, because both
    /// decisions are the node's and a session is a task on a socket. The
    /// session watches it at the same place it watches a drain, so a client
    /// mid-transaction is not cut off by any of the three.
    ///
    /// One signal for both reasons rather than two: `M74.0` tried two, each
    /// watched by its own `select!` branch, and measured what that cost. A
    /// `tokio::sync::watch::Receiver`'s `changed()` future held across a
    /// relay loop's awaits is not a cheap type, and a second one added 240
    /// bytes to the per-connection future against a budget of 72 remaining,
    /// worse than a `tokio::time::Sleep` held directly would have been. See
    /// `idle` below and ADR 0030.
    close: crate::run::Shutdown,
    /// Which of the two reasons `close` was fired for.
    ///
    /// A plain flag read synchronously when `close` fires, rather than a
    /// second signal awaited alongside it: the session already has to wake up
    /// and decide what to tell the client, so asking "which" costs one atomic
    /// load rather than one more future in the `select!`'s union.
    idle: Arc<std::sync::atomic::AtomicBool>,
}

impl Entry {
    fn expiry_key(&self, conn: ConnId) -> Option<(Instant, ConnId)> {
        (self.state == ClientState::Idle).then_some((self.since, conn))
    }

    fn idle_key(&self, conn: ConnId) -> Option<(Instant, ConnId)> {
        (self.state == ClientState::Idle && self.pinned.is_none()).then_some((self.since, conn))
    }

    fn view(&self, conn: ConnId, now: Instant) -> ClientView {
        ClientView {
            conn,
            tenant: self.tenant.clone(),
            node: self.node,
            state: self.state,
            since: now.saturating_duration_since(self.since),
            pinned: self.pinned.clone(),
        }
    }
}

type IdleKey = (Instant, ConnId);

/// Keep a bounded, sorted suffix for clients cycling between idle and active.
/// A monotonic return appends, and a FIFO checkout pops the front. Older
/// entries stay in the tree, so arbitrary removal moves at most 64 keys even
/// with thousands of idle clients. Ties are ordered by connection ID.
#[derive(Debug, Default)]
struct IdleIndex {
    older: BTreeSet<IdleKey>,
    recent: VecDeque<IdleKey>,
}

impl IdleIndex {
    const LIMIT: usize = 128;

    fn insert(&mut self, key: IdleKey) {
        // Timestamps are taken before locking. A delayed worker can insert
        // anywhere, including before all of the recent keys.
        if self.recent.front().map_or_else(
            || self.older.last().is_some_and(|last| key <= *last),
            |first| key < *first,
        ) {
            self.older.insert(key);
            return;
        }
        let mut at = self.recent.len();
        if self.recent.back().is_some_and(|last| key <= *last) {
            let Err(index) = self.recent.binary_search(&key) else {
                return;
            };
            at = index;
        }
        if self.recent.len() == Self::LIMIT
            && let Some(first) = self.recent.pop_front()
        {
            self.older.insert(first);
            // A key before the front or equal to it returned above.
            at -= 1;
        }
        self.recent.insert(at, key);
    }

    fn remove(&mut self, key: &IdleKey) -> bool {
        match self.recent.front() {
            Some(first) if key == first => self.recent.pop_front().is_some(),
            Some(first) if key > first => self
                .recent
                .binary_search(key)
                .ok()
                .and_then(|at| self.recent.remove(at))
                .is_some(),
            _ => self.older.remove(key),
        }
    }

    fn first(&self) -> Option<&IdleKey> {
        self.older.first().or_else(|| self.recent.front())
    }

    fn iter(&self) -> impl Iterator<Item = &IdleKey> {
        self.older.iter().chain(&self.recent)
    }
}

#[derive(Debug, Default)]
struct TenantSessions {
    counts: StateCounts,
    /// Grants may disagree on a budget during a rollout. Removing the largest
    /// must restore the next largest budget without walking the tenant's clients.
    budgets: BTreeMap<u32, u32>,
    /// Only unpinned idle clients, oldest idle first. A bounded shed can stop
    /// at the first recent client without touching any other session.
    idle: IdleIndex,
}

#[derive(Clone, Copy, Debug, Default)]
struct StateCounts([u32; 3]);

impl StateCounts {
    const STATES: [ClientState; 3] = [ClientState::Active, ClientState::Idle, ClientState::Waiting];

    const fn index(state: ClientState) -> usize {
        match state {
            ClientState::Active => 0,
            ClientState::Waiting => 2,
            _ => 1,
        }
    }

    fn add(&mut self, state: ClientState) {
        self.0[Self::index(state)] += 1;
    }

    fn remove(&mut self, state: ClientState) {
        self.0[Self::index(state)] -= 1;
    }

    fn total(self) -> u32 {
        self.0.into_iter().sum()
    }

    fn active(self) -> u32 {
        self.0[Self::index(ClientState::Active)]
    }

    fn subtract(&mut self, named: Self) {
        for (total, named) in self.0.iter_mut().zip(named.0) {
            *total -= named;
        }
    }

    fn samples(self) -> impl Iterator<Item = (&'static str, u32)> {
        Self::STATES
            .into_iter()
            .zip(self.0)
            .filter_map(|(state, count)| (count > 0).then_some((state.as_str(), count)))
    }
}

#[derive(Debug, Default)]
struct Live {
    clients: HashMap<ConnId, Entry, IssuedIds>,
    tenants: Tenants,
    counts: StateCounts,
    /// All idle sessions, including pinned sessions eligible for idle timeout.
    idle_expiry: IdleIndex,
}

/// Keep ordered admin output and resolve a tenant name just once per login.
#[derive(Debug, Default)]
struct Tenants {
    names: BTreeMap<TenantId, usize>,
    slots: slab::Slab<TenantSessions>,
}

impl Tenants {
    fn register(&mut self, id: &TenantId) -> usize {
        *self
            .names
            .entry(id.clone())
            .or_insert_with(|| self.slots.insert(TenantSessions::default()))
    }

    fn get(&self, id: &TenantId) -> Option<&TenantSessions> {
        self.slots.get(*self.names.get(id)?)
    }

    fn iter(&self) -> impl Iterator<Item = (&TenantId, &TenantSessions)> {
        self.names.iter().map(|(id, slot)| (id, &self.slots[*slot]))
    }
}

impl Live {
    fn remove_indexes(&mut self, conn: ConnId, entry: &Entry) {
        self.counts.remove(entry.state);
        if let Some(key) = entry.expiry_key(conn) {
            self.idle_expiry.remove(&key);
        }
        if let Some(tenant) = self.tenants.slots.get_mut(entry.tenant_slot) {
            tenant.counts.remove(entry.state);
            if tenant.counts.total() == 0 {
                self.tenants.names.remove(&entry.tenant);
                self.tenants.slots.remove(entry.tenant_slot);
                return;
            }
            if let Some(key) = entry.idle_key(conn) {
                tenant.idle.remove(&key);
            }
            if let Some(count) = tenant.budgets.get_mut(&entry.budget) {
                *count -= 1;
                if *count == 0 {
                    tenant.budgets.remove(&entry.budget);
                }
            }
        }
    }

    fn claim_timeout(&mut self, key: (Instant, ConnId)) -> Option<crate::run::Shutdown> {
        if !self.idle_expiry.remove(&key) {
            return None;
        }
        let (_, conn) = key;
        let entry = self.clients.get_mut(&conn)?;
        if entry.expiry_key(conn) != Some(key) || entry.closing || entry.close.fired() {
            return None;
        }
        entry.closing = true;
        if let Some(tenant) = self.tenants.slots.get_mut(entry.tenant_slot) {
            tenant.idle.remove(&key);
        }
        // Publish the reason before the session can wake on the close signal.
        entry.idle.store(true, Ordering::Release);
        Some(entry.close.clone())
    }
}

/// Every client this node is serving.
#[derive(Debug, Default)]
pub struct Sessions {
    // Entries and their tenant indexes change under one lock, including when
    // a registration drops mid-transaction.
    live: Mutex<Live>,
    /// A handle to this registry's own `Arc`, so a [`Registration`] can
    /// deregister without the caller having to remember to.
    me: Mutex<Weak<Self>>,
    transactions: AtomicU64,
    pins: AtomicU64,
    sheds: AtomicU64,
    idle_timeouts: AtomicU64,
    /// When each tenant was last shed, most recent last.
    ///
    /// The window the per-tenant rate limit is measured over. Kept here
    /// because this is where a shed happens, and a limit counted anywhere else
    /// would be counting something other than what it limits.
    recent: Mutex<HashMap<TenantId, VecDeque<Instant>>>,
    /// The cancel-key registry, wired in once by [`Sessions::wire_cancels`].
    ///
    /// `M90.5`. `Registration` already deregisters its client on drop so a
    /// session that panicked mid-query is not listed forever — see the
    /// module doc. A cancel key wants the identical guarantee and gets it for
    /// free by reusing this same drop: one `Arc` on this shared, once-per-node
    /// registry costs nothing on the per-connection future `Registration`
    /// lives inside, where a field of its own would have. `Option` rather
    /// than required at construction because `Sessions::new()` has no
    /// argument list to keep test code — the great majority of the crate's
    /// own tests — from having to build a `Registry` it does not otherwise
    /// need.
    cancels: Mutex<Option<Arc<Registry>>>,
}

/// How far back the shed rate limit looks.
///
/// A minute, matching `ShedConfig::max_per_tenant_per_minute`. The two are one
/// rule in two crates, and a window that disagreed with the limit would
/// enforce a number nobody configured.
pub const SHED_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// A client's place in the registry, removed when dropped.
///
/// Drop rather than an explicit call, because the explicit call is the one
/// that gets skipped on the path where a session ended badly, which is exactly
/// when a stale row is most confusing.
#[derive(Debug)]
pub struct Registration {
    sessions: Weak<Sessions>,
    conn: ConnId,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(sessions) = self.sessions.upgrade() {
            {
                let mut live = sessions.lock();
                if let Some(entry) = live.clients.remove(&self.conn) {
                    live.remove_indexes(self.conn, &entry);
                }
            }
            // `M90.5`. The connection this client held, if any, may still be
            // in the cancel registry: the clean transaction-boundary release
            // in `serve.rs` only reaches it between transactions, and a
            // session that disconnects mid-transaction never gets there. This
            // is the same guard this drop already is for the row above,
            // applied to the second registry a session can go stale in.
            if let Some(cancels) = sessions
                .cancels
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                cancels.release(self.conn);
            }
        }
    }
}

impl Sessions {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Arc<Self> {
        let sessions = Arc::new(Self::default());
        *sessions.me.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&sessions);
        sessions
    }

    /// Wires the cancel-key registry a [`Registration`] releases from on
    /// drop.
    ///
    /// `M90.5`. Separate from [`Sessions::new`] rather than a constructor
    /// argument so the many tests that need a `Sessions` but never touch a
    /// cancel key do not also need a `Registry`. Not wiring it is safe:
    /// [`Registration::drop`] simply finds nothing to release, the same as
    /// before this existed.
    pub fn wire_cancels(&self, cancels: Arc<Registry>) {
        *self.cancels.lock().unwrap_or_else(PoisonError::into_inner) = Some(cancels);
    }

    /// Registers a client, until the returned value is dropped.
    ///
    /// `idle` is the flag `close` firing asks the session to read; the caller
    /// holds its own clone to pass into the session alongside `close` itself,
    /// the same way it already holds its own clone of `close` to watch. See
    /// the field's own docs for why this is a flag next to one signal rather
    /// than a second signal.
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self,
        conn: ConnId,
        tenant: TenantId,
        node: NodeId,
        now: Instant,
        budget: u32,
        close: crate::run::Shutdown,
        idle: Arc<std::sync::atomic::AtomicBool>,
    ) -> Registration {
        {
            let mut live = self.lock();
            if let Some(previous) = live.clients.remove(&conn) {
                live.remove_indexes(conn, &previous);
            }
            let tenant_slot = live.tenants.register(&tenant);
            live.clients.insert(
                conn,
                Entry {
                    tenant_slot,
                    tenant,
                    node,
                    state: ClientState::Idle,
                    since: now,
                    pinned: None,
                    budget,
                    grant_epoch: 0,
                    closing: false,
                    close,
                    idle,
                },
            );
            live.idle_expiry.insert((now, conn));
            live.counts.add(ClientState::Idle);
            let tenant = &mut live.tenants.slots[tenant_slot];
            tenant.counts.add(ClientState::Idle);
            *tenant.budgets.entry(budget).or_default() += 1;
            tenant.idle.insert((now, conn));
        }
        Registration {
            sessions: self
                .me
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            conn,
        }
    }

    pub(crate) fn record_grant_epoch(&self, conn: ConnId, epoch: u64) {
        if let Some(entry) = self.lock().clients.get_mut(&conn) {
            entry.grant_epoch = epoch;
        }
    }

    pub(crate) fn grant_epoch(&self, conn: ConnId) -> u64 {
        self.lock()
            .clients
            .get(&conn)
            .map_or(0, |entry| entry.grant_epoch)
    }

    /// Wakes every session waiting on its own signal, so it asks the
    /// node-wide ones again. What a drain or a close does on top of firing
    /// its own flag; see `Shutdown::ringing`. `M109.2`.
    ///
    /// The signals are copied out first and rung with the registry unlocked,
    /// so a drain on a node with a hundred thousand sessions does not hold up
    /// every `set_state` and every deregistration for the length of the walk.
    /// A session registered after the copy reads the node-wide flags itself
    /// before it waits, so it needs no ring. Found in review.
    pub fn ring_all(&self) {
        let signals: Vec<crate::run::Shutdown> = self
            .lock()
            .clients
            .values()
            .map(|entry| entry.close.clone())
            .collect();
        for signal in signals {
            signal.ring();
        }
    }

    /// Records what a client is doing now.
    ///
    /// The timestamp moves only when the state does, because `SHOW CLIENTS`
    /// reports how long a client has been in its current state and an operator
    /// looking for a stuck session is reading exactly that column.
    pub fn set_state(&self, conn: ConnId, state: ClientState, now: Instant) {
        let Live {
            clients,
            tenants,
            idle_expiry,
            counts,
        } = &mut *self.lock();
        if let Some(entry) = clients.get_mut(&conn)
            && entry.state != state
            && let Some(tenant) = tenants.slots.get_mut(entry.tenant_slot)
        {
            if let Some(key) = entry.idle_key(conn) {
                tenant.idle.remove(&key);
            }
            if let Some(key) = entry.expiry_key(conn) {
                idle_expiry.remove(&key);
            }
            tenant.counts.remove(entry.state);
            counts.remove(entry.state);
            tenant.counts.add(state);
            counts.add(state);
            entry.state = state;
            entry.since = now;
            if let Some(key) = entry.expiry_key(conn)
                && !entry.closing
                && !entry.close.fired()
            {
                idle_expiry.insert(key);
                if entry.pinned.is_none() {
                    tenant.idle.insert(key);
                }
            }
        }
    }

    /// Records that a client became pinned, and why.
    ///
    /// Counts only when there is a client to record it against. A session that
    /// ended between the decision and this call is normal, and counting it
    /// would report a pin nobody could find the client for. `shed` has said
    /// exactly that since it was written; this said the opposite until
    /// `M17.4`, so `pgprox_pin_total` could climb while `SHOW CLIENTS` showed
    /// nothing pinned.
    pub fn set_pinned(&self, conn: ConnId, reason: &str) {
        let Live {
            clients, tenants, ..
        } = &mut *self.lock();
        if let Some(entry) = clients.get_mut(&conn) {
            if let Some(key) = entry.idle_key(conn)
                && let Some(tenant) = tenants.slots.get_mut(entry.tenant_slot)
            {
                tenant.idle.remove(&key);
            }
            entry.pinned = Some(reason.to_owned());
            self.pins.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Asks an idle client to disconnect in tests that drive its relay.
    #[cfg(test)]
    pub fn shed(&self, conn: ConnId, now: Instant) -> bool {
        self.shed_client(conn, Duration::ZERO, now)
    }

    /// Claims a candidate only if it is still eligible. Its session may have
    /// started a transaction, become pinned or closed since selection.
    fn shed_client(&self, conn: ConnId, minimum_idle: Duration, now: Instant) -> bool {
        let (close, tenant) = {
            let Live {
                clients,
                tenants,
                idle_expiry,
                ..
            } = &mut *self.lock();
            let Some(entry) = clients.get_mut(&conn) else {
                return false;
            };
            let Some(key) = entry.idle_key(conn) else {
                return false;
            };
            if now.saturating_duration_since(entry.since) < minimum_idle
                || entry.closing
                || entry.close.fired()
                || !tenants
                    .slots
                    .get_mut(entry.tenant_slot)
                    .is_some_and(|tenant| tenant.idle.remove(&key))
            {
                return false;
            }
            idle_expiry.remove(&key);
            entry.closing = true;
            (entry.close.clone(), entry.tenant.clone())
        };
        // The client leaves at a transaction boundary. Ring outside the
        // registry lock so the awakened task can immediately read its state.
        close.fire();
        self.sheds.fetch_add(1, Ordering::Relaxed);
        self.recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(tenant)
            .or_default()
            .push_back(now);
        true
    }

    /// Signals one idle client in tests that drive its relay directly.
    #[cfg(test)]
    pub fn close_idle(&self, conn: ConnId) -> bool {
        let close = {
            let mut live = self.lock();
            let Some(key) = live
                .clients
                .get(&conn)
                .and_then(|entry| entry.expiry_key(conn))
            else {
                return false;
            };
            live.claim_timeout(key)
        };
        if let Some(close) = close {
            close.fire();
            self.idle_timeouts.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Claims and signals sessions in idle-age order until the first fresh one.
    /// The claim records the timeout reason before waking the session.
    pub fn close_expired(&self, timeout: Duration, now: Instant) -> usize {
        let mut closed = 0;
        loop {
            let close = {
                let mut live = self.lock();
                let Some(&key) = live.idle_expiry.first() else {
                    break;
                };
                if now.saturating_duration_since(key.0) < timeout {
                    break;
                }
                live.claim_timeout(key)
            };
            if let Some(close) = close {
                close.fire();
                closed += 1;
            }
        }
        self.idle_timeouts
            .fetch_add(closed as u64, Ordering::Relaxed);
        closed
    }

    /// Whether `conn`'s `close` signal, if it has fired, was for having been
    /// idle rather than for tenant affinity.
    ///
    /// A lookup at the moment `close` wakes a session, rather than a
    /// reference the session holds across every await in its loop: `conn` and
    /// the registry are already part of the relay loop's captured state, so
    /// this adds nothing to it. See `M74.0`.
    #[must_use]
    pub fn was_idle_timeout(&self, conn: ConnId) -> bool {
        self.lock()
            .clients
            .get(&conn)
            .is_some_and(|entry| entry.idle.load(Ordering::Acquire))
    }

    /// Clients closed for having been idle past the configured timeout, since
    /// start.
    #[must_use]
    pub fn idle_timeouts(&self) -> u64 {
        self.idle_timeouts.load(Ordering::Relaxed)
    }

    /// How many times this tenant has been shed in the last minute.
    ///
    /// What feeds the rate limit M3.7 named. Without it the limit is handed a
    /// zero and can never refuse, which turns "move this client once" into
    /// "move this client every time the tick runs".
    #[must_use]
    pub fn recent_sheds(&self, tenant: &TenantId, now: Instant) -> u32 {
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(times) = recent.get_mut(tenant) else {
            return 0;
        };

        // Trimmed on read rather than on a timer: the map is touched only when
        // a shed happens or a decision is taken, and a timer would be a second
        // thing to get wrong.
        while times
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > SHED_WINDOW)
        {
            times.pop_front();
        }
        u32::try_from(times.len()).unwrap_or(u32::MAX)
    }

    /// Counts one completed transaction.
    pub fn count_transaction(&self) {
        self.transactions.fetch_add(1, Ordering::Relaxed);
    }

    /// How many clients this node is serving.
    #[must_use]
    pub fn len(&self) -> u32 {
        u32::try_from(self.lock().clients.len()).unwrap_or(u32::MAX)
    }

    /// Whether it is serving none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().clients.is_empty()
    }

    /// Transactions served since start.
    #[must_use]
    pub fn transactions(&self) -> u64 {
        self.transactions.load(Ordering::Relaxed)
    }

    /// Sessions pinned since start.
    #[must_use]
    pub fn pins(&self) -> u64 {
        self.pins.load(Ordering::Relaxed)
    }

    /// Clients shed since start.
    #[must_use]
    pub fn sheds(&self) -> u64 {
        self.sheds.load(Ordering::Relaxed)
    }

    /// Client counts per tenant.
    #[must_use]
    pub fn per_tenant(&self) -> Vec<(TenantId, u32)> {
        self.lock()
            .tenants
            .iter()
            .map(|(id, tenant)| (id.clone(), tenant.counts.total()))
            .collect()
    }

    /// Upstream connections held per tenant, not client connections.
    ///
    /// `ClientState::Active` is documented as "holding an upstream
    /// connection" and nothing else is, so counting only that state gives
    /// exactly one per connection actually held rather than one per client
    /// waiting on or multiplexed behind it. `M90`, cycle 6: `report_tenants`
    /// was fed [`Self::per_tenant`] instead, which in a proxy built to
    /// multiplex many clients onto few connections reported a number
    /// dominated by idle clients rather than by the upstream budget it was
    /// compared against — `ClusterDigest::tenant_usage`'s own doc says
    /// "upstream connections it holds per tenant".
    ///
    /// Callers still need to restrict this to tenants the node homes before
    /// gossiping it, which is `tenant_usage`'s other documented restriction;
    /// this crate does not know about cluster membership, so that filter
    /// stays at the call site, the same as `per_tenant`'s callers already
    /// filter for their own purposes.
    #[must_use]
    pub fn per_tenant_upstream(&self) -> Vec<(TenantId, u32)> {
        self.lock()
            .tenants
            .iter()
            .filter(|(_, tenant)| tenant.counts.active() != 0)
            .map(|(id, tenant)| (id.clone(), tenant.counts.active()))
            .collect()
    }

    /// Counts by state for the named tenant labels and their aggregate remainder.
    pub fn metric_counts<'a>(
        &self,
        allowlist: &'a pgprox_observe::tenants::TenantAllowlist,
    ) -> BTreeMap<(&'static str, &'a str), u32> {
        let live = self.lock();
        let mut other = live.counts;
        let mut result = BTreeMap::new();
        for tenant in allowlist.iter() {
            if let Some(retained) = live.tenants.get(tenant) {
                let counts = retained.counts;
                other.subtract(counts);
                result.extend(
                    counts
                        .samples()
                        .map(|(state, count)| ((state, tenant.as_str()), count)),
                );
            }
        }
        result.extend(
            other
                .samples()
                .map(|(state, count)| ((state, pgprox_observe::tenants::OTHER), count)),
        );
        result
    }

    /// Every client, as `SHOW CLIENTS` and `GET /v1/clients` render them.
    #[must_use]
    pub fn views(&self, now: Instant) -> Vec<ClientView> {
        let mut views: Vec<ClientView> = self
            .lock()
            .clients
            .iter()
            .map(|(&conn, entry)| entry.view(conn, now))
            .collect();
        // Sorted so two reads of an unchanged node agree, which is what makes
        // diffing two of them worth anything.
        views.sort_by_key(|view| view.conn);
        views
    }

    /// Tenants with a client old enough to shed, with their largest live grant.
    pub fn shedding_tenants(&self, minimum_idle: Duration, now: Instant) -> Vec<(TenantId, u32)> {
        self.lock()
            .tenants
            .iter()
            .filter(|(_, tenant)| {
                tenant
                    .idle
                    .first()
                    .is_some_and(|(since, _)| now.saturating_duration_since(*since) >= minimum_idle)
            })
            .filter_map(|(id, tenant)| {
                tenant
                    .budgets
                    .last_key_value()
                    .map(|(&budget, _)| (id.clone(), budget))
            })
            .collect()
    }

    /// Sheds up to this tenant's remaining rate allowance, oldest idle first.
    /// The candidate copy is bounded by the allowance, and each client is
    /// rechecked when claimed.
    pub fn shed_idle_clients(
        &self,
        tenant: &TenantId,
        minimum_idle: Duration,
        limit: u32,
        now: Instant,
    ) -> usize {
        let candidates: Vec<_> = self
            .lock()
            .tenants
            .get(tenant)
            .map_or_else(Vec::new, |tenant| {
                tenant
                    .idle
                    .iter()
                    .take_while(|(since, _)| now.saturating_duration_since(*since) >= minimum_idle)
                    .take(limit as usize)
                    .map(|&(_, conn)| conn)
                    .collect()
            });
        candidates
            .into_iter()
            .filter(|&conn| self.shed_client(conn, minimum_idle, now))
            .count()
    }

    fn lock(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn conn(n: u64) -> ConnId {
        ConnId::new(NodeId::new(1), n)
    }

    #[test]
    fn idle_index_matches_tree_across_spills_ties_and_late_updates() {
        let mut index = IdleIndex::default();
        let mut tree = BTreeSet::new();
        let now = Instant::now();
        let key = |i| (now + Duration::from_micros(i / 5), conn(i));
        for i in (1..=512).chain([1, 500, 512, 0]) {
            index.insert(key(i));
            tree.insert(key(i));
        }
        for i in (1..=512).rev().step_by(3) {
            assert_eq!(index.remove(&key(i)), tree.remove(&key(i)));
        }
        for i in (1..=512).rev().step_by(3) {
            index.insert(key(i));
            tree.insert(key(i));
        }
        assert!(index.iter().eq(tree.iter()));
        for i in (385..=512).chain(0..=384) {
            assert_eq!(index.first(), tree.first());
            assert_eq!(index.remove(&key(i)), tree.remove(&key(i)));
            assert!(!index.remove(&key(i)));
            if i == 512 {
                index.insert(key(1));
                assert!(index.iter().eq(tree.iter()));
            }
        }
        assert!(index.first().is_none());
    }

    #[test]
    fn recycling_a_tenant_slot_preserves_other_waiters_and_order() {
        let sessions = Sessions::new();
        let now = Instant::now();
        let register = |id, name: &str| {
            sessions.register(
                conn(id),
                TenantId::new(name),
                NodeId::new(1),
                now,
                60,
                crate::run::Shutdown::new(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
        };
        let first = register(1, "b");
        let _second = register(2, "c");
        sessions.set_state(conn(2), ClientState::Waiting, now);
        drop(first);
        let _third = register(3, "a");
        sessions.set_state(conn(2), ClientState::Active, now);
        assert_eq!(
            sessions.per_tenant_upstream(),
            vec![(TenantId::new("c"), 1)]
        );
        assert_eq!(
            sessions.per_tenant(),
            vec![(TenantId::new("a"), 1), (TenantId::new("c"), 1)]
        );
    }

    #[test]
    fn rotating_recent_idle_sessions_reuses_index_storage() {
        let sessions = Sessions::new();
        let mut now = Instant::now();
        let _held: Vec<_> = (1..=1100)
            .map(|id| {
                sessions.register(
                    conn(id),
                    TenantId::new("acme"),
                    NodeId::new(1),
                    now,
                    60,
                    crate::run::Shutdown::new(),
                    Arc::new(std::sync::atomic::AtomicBool::new(false)),
                )
            })
            .collect();
        let mut rotate = || {
            for id in 1001..=1100 {
                sessions.set_state(conn(id), ClientState::Active, now);
                now += Duration::from_micros(1);
                sessions.set_state(conn(id), ClientState::Idle, now);
            }
        };
        rotate();
        let measured = allocation_counter::measure(|| {
            for _ in 0..10 {
                rotate();
            }
        });
        assert_eq!(measured.count_total, 0, "{measured:?}");
        assert_eq!(sessions.views(now).len(), 1100);
    }

    #[test]
    fn a_registered_client_is_reported() {
        let sessions = Sessions::new();
        let now = Instant::now();
        let _held = sessions.register(
            conn(1),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            crate::run::Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        let views = sessions.views(now);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].tenant, TenantId::new("acme"));
        assert_eq!(views[0].state, ClientState::Idle);
    }

    #[test]
    fn shedding_uses_the_largest_budget_of_each_tenants_current_clients() {
        let sessions = Sessions::new();
        let now = Instant::now();
        let register = |id, tenant, budget| {
            sessions.register(
                conn(id),
                TenantId::new(tenant),
                NodeId::new(1),
                now,
                budget,
                crate::run::Shutdown::new(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
        };
        let higher = register(3, "acme", 16);
        let lower = register(1, "acme", 4);
        let _other = register(2, "globex", 8);
        let acme = TenantId::new("acme");
        let globex = TenantId::new("globex");

        assert_eq!(
            sessions.shedding_tenants(Duration::ZERO, now),
            vec![(acme.clone(), 16), (globex.clone(), 8)]
        );

        drop(higher);
        assert_eq!(
            sessions.shedding_tenants(Duration::ZERO, now),
            vec![(acme, 4), (globex.clone(), 8)]
        );

        drop(lower);
        assert_eq!(
            sessions.shedding_tenants(Duration::ZERO, now),
            vec![(globex, 8)]
        );
    }

    #[test]
    fn tenant_indexes_follow_state_pin_and_disconnect() {
        let sessions = Sessions::new();
        let start = Instant::now();
        let threshold = Duration::from_secs(30);
        let now = start + threshold;
        let tenant = TenantId::new("acme");
        let register = |id, at| {
            let signal = crate::run::Shutdown::new();
            let registration = sessions.register(
                conn(id),
                tenant.clone(),
                NodeId::new(1),
                at,
                16,
                signal.clone(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            );
            (registration, signal)
        };

        let (active, active_signal) = register(1, start);
        let (_pinned, pinned_signal) = register(2, start);
        let (_younger, younger_signal) = register(3, start + Duration::from_secs(1));
        let (_oldest, oldest_signal) = register(4, start);
        sessions.set_state(conn(1), ClientState::Active, start);
        sessions.set_pinned(conn(2), "listen");

        assert_eq!(sessions.per_tenant(), vec![(tenant.clone(), 4)]);
        assert_eq!(sessions.per_tenant_upstream(), vec![(tenant.clone(), 1)]);
        assert_eq!(sessions.shed_idle_clients(&tenant, threshold, 1, now), 1);
        assert!(oldest_signal.fired());
        assert!(!active_signal.fired());
        assert!(!pinned_signal.fired());
        assert!(!younger_signal.fired());
        assert!(sessions.shedding_tenants(threshold, now).is_empty());

        sessions.set_state(conn(3), ClientState::Active, now);
        sessions.set_state(conn(3), ClientState::Idle, now);
        drop(active);
        assert!(sessions.per_tenant_upstream().is_empty());
        assert_eq!(sessions.per_tenant(), vec![(tenant.clone(), 3)]);
        assert!(sessions.shedding_tenants(threshold, now).is_empty());
        assert_eq!(
            sessions.shed_idle_clients(&tenant, threshold, 1, now + threshold),
            1
        );
        assert!(younger_signal.fired());
    }

    #[test]
    fn a_client_disappears_when_its_registration_drops() {
        // Drop rather than an explicit call, because the explicit call is the
        // one skipped on the path where a session ended badly, and that is
        // when a stale row is most misleading.
        let sessions = Sessions::new();
        let now = Instant::now();

        let held = sessions.register(
            conn(1),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            crate::run::Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        assert_eq!(sessions.len(), 1);

        // A second, so that the count is a count rather than a constant.
        // `M17.4`: `len` returning 1 survived every test, because one was the
        // only number anything asked for, and a node reporting one client
        // while serving thousands is the number the shed decision divides.
        let also = sessions.register(
            conn(2),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            crate::run::Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        assert_eq!(sessions.len(), 2);
        drop(also);
        assert_eq!(sessions.len(), 1);

        drop(held);
        assert_eq!(sessions.len(), 0);
        assert!(sessions.is_empty(), "a finished session was still listed");
    }

    #[test]
    fn the_state_timestamp_moves_only_when_the_state_does() {
        // SHOW CLIENTS reports how long a client has been in its current
        // state, which is the column an operator reads to find a stuck
        // session. Resetting it on every touch would hide exactly that.
        let sessions = Sessions::new();
        let start = Instant::now();
        let _held = sessions.register(
            conn(1),
            TenantId::new("acme"),
            NodeId::new(1),
            start,
            16,
            crate::run::Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        let later = start + Duration::from_secs(10);
        sessions.set_state(conn(1), ClientState::Active, later);
        sessions.set_state(conn(1), ClientState::Active, later + Duration::from_secs(5));

        let views = sessions.views(later + Duration::from_secs(5));
        assert_eq!(views[0].since, Duration::from_secs(5));
    }

    #[test]
    fn a_pinned_client_says_why() {
        let sessions = Sessions::new();
        let now = Instant::now();
        let _held = sessions.register(
            conn(1),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            crate::run::Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        sessions.set_pinned(conn(1), "listen");

        assert_eq!(sessions.views(now)[0].pinned.as_deref(), Some("listen"));
        assert_eq!(sessions.pins(), 1);
    }

    #[test]
    fn updates_for_a_client_that_has_gone_are_ignored() {
        // A session that ended between a decision and its report is normal,
        // and resurrecting its row would list a client nobody could find.
        let sessions = Sessions::new();
        let now = Instant::now();

        sessions.set_state(conn(9), ClientState::Active, now);
        sessions.set_pinned(conn(9), "listen");

        assert!(sessions.is_empty());
        // And the counter says so too. `M17.4`: `pins` returning a constant 1
        // survived because no test ever saw it hold zero, and under it lived
        // the defect that the increment ran whether or not there was a client
        // to pin. `sheds` is asserted to stay at zero three lines up in its
        // own test; this asks the same question of the same shape.
        assert_eq!(sessions.pins(), 0, "a client that is gone was counted");
    }

    #[test]
    fn clients_are_counted_per_tenant() {
        let sessions = Sessions::new();
        let now = Instant::now();
        let signal = crate::run::Shutdown::new;
        let _a = sessions.register(
            conn(1),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            signal(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let _b = sessions.register(
            conn(2),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            signal(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let _c = sessions.register(
            conn(3),
            TenantId::new("globex"),
            NodeId::new(1),
            now,
            16,
            signal(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        assert_eq!(
            sessions.per_tenant(),
            vec![(TenantId::new("acme"), 2), (TenantId::new("globex"), 1)]
        );
    }

    #[test]
    fn only_connection_holding_clients_count_toward_upstream_usage() {
        // `M90`, cycle 6. `ClusterDigest::tenant_usage` is documented as
        // upstream connections, and `ClientState::Active` is the one state
        // documented as holding one. Idle and waiting clients are the
        // multiplexing this proxy exists for and must not inflate a number a
        // peer compares against an upstream budget.
        let sessions = Sessions::new();
        let now = Instant::now();
        let signal = crate::run::Shutdown::new;
        let acme = TenantId::new("acme");
        let globex = TenantId::new("globex");

        let _active = sessions.register(
            conn(1),
            acme.clone(),
            NodeId::new(1),
            now,
            16,
            signal(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        sessions.set_state(conn(1), ClientState::Active, now);

        let _idle = sessions.register(
            conn(2),
            acme.clone(),
            NodeId::new(1),
            now,
            16,
            signal(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        sessions.set_state(conn(2), ClientState::Idle, now);

        let _waiting = sessions.register(
            conn(3),
            globex.clone(),
            NodeId::new(1),
            now,
            16,
            signal(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        sessions.set_state(conn(3), ClientState::Waiting, now);

        // Every client counts here, which is `per_tenant`'s own contract and
        // is unaffected by this fix.
        assert_eq!(sessions.per_tenant(), vec![(acme.clone(), 2), (globex, 1)]);

        // Only the one actually holding a connection counts here: globex's
        // waiting client has none yet, and acme's idle one gave hers back.
        assert_eq!(sessions.per_tenant_upstream(), vec![(acme, 1)]);
    }

    #[test]
    fn two_reads_of_an_unchanged_node_agree() {
        // Which is what makes diffing two of them worth anything.
        let sessions = Sessions::new();
        let now = Instant::now();
        let signal = crate::run::Shutdown::new;
        let _a = sessions.register(
            conn(3),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            signal(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let _b = sessions.register(
            conn(1),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            signal(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        assert_eq!(sessions.views(now), sessions.views(now));
        assert_eq!(sessions.views(now)[0].conn, conn(1));
    }

    #[test]
    fn shedding_a_client_asks_it_to_leave_and_counts_it() {
        // A request rather than a socket being cut: the session closes itself
        // at its next boundary, which is what makes a shed invisible to an
        // application that reconnects.
        let sessions = Sessions::new();
        let close = crate::run::Shutdown::new();
        let _held = sessions.register(
            conn(1),
            TenantId::new("acme"),
            NodeId::new(1),
            Instant::now(),
            16,
            close.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        assert!(sessions.shed(conn(1), Instant::now()));
        assert!(close.fired(), "the session was never asked to leave");
        assert_eq!(sessions.sheds(), 1);
    }

    #[test]
    fn shedding_a_client_that_has_gone_does_nothing() {
        // A session that ended between the decision and the request is normal,
        // and counting it would report a shed that never happened.
        let sessions = Sessions::new();

        assert!(!sessions.shed(conn(9), Instant::now()));
        assert_eq!(sessions.sheds(), 0);
    }

    #[test]
    fn closing_an_idle_client_fires_the_same_signal_shed_does() {
        // One signal for both reasons, which is `M74.0`'s whole point: the
        // session watches one `select!` branch rather than two.
        let sessions = Sessions::new();
        let close = crate::run::Shutdown::new();
        let _held = sessions.register(
            conn(1),
            TenantId::new("acme"),
            NodeId::new(1),
            Instant::now(),
            16,
            close.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        assert!(sessions.close_idle(conn(1)));
        assert!(close.fired(), "the session was never asked to leave");
        assert_eq!(sessions.idle_timeouts(), 1);
        assert_eq!(sessions.sheds(), 0, "an idle close was counted as a shed");
    }

    #[test]
    fn was_idle_timeout_tells_the_two_reasons_apart() {
        let sessions = Sessions::new();
        let shed_close = crate::run::Shutdown::new();
        let idle_close = crate::run::Shutdown::new();
        let _shed_session = sessions.register(
            conn(1),
            TenantId::new("acme"),
            NodeId::new(1),
            Instant::now(),
            16,
            shed_close,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let _idle_session = sessions.register(
            conn(2),
            TenantId::new("acme"),
            NodeId::new(1),
            Instant::now(),
            16,
            idle_close,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        sessions.shed(conn(1), Instant::now());
        sessions.close_idle(conn(2));

        assert!(
            !sessions.was_idle_timeout(conn(1)),
            "a shed read back as an idle timeout"
        );
        assert!(
            sessions.was_idle_timeout(conn(2)),
            "an idle timeout read back as a shed"
        );
    }

    #[test]
    fn was_idle_timeout_of_a_client_that_has_gone_is_false_rather_than_a_panic() {
        let sessions = Sessions::new();
        assert!(!sessions.was_idle_timeout(conn(9)));
    }

    #[test]
    fn closing_an_idle_client_that_has_gone_does_nothing() {
        let sessions = Sessions::new();
        assert!(!sessions.close_idle(conn(9)));
        assert_eq!(sessions.idle_timeouts(), 0);
    }

    #[test]
    fn an_idle_session_can_only_be_claimed_once() {
        let sessions = Sessions::new();
        let now = Instant::now();
        let _held = sessions.register(
            conn(1),
            TenantId::new("acme"),
            NodeId::new(1),
            now,
            16,
            crate::run::Shutdown::new(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        assert!(sessions.close_idle(conn(1)));
        assert!(!sessions.close_idle(conn(1)));
        assert!(!sessions.shed(conn(1), now));
        assert_eq!(sessions.idle_timeouts(), 1);
    }

    #[test]
    #[allow(
        clippy::print_stdout,
        reason = "reports measurements when run as a benchmark"
    )]
    fn idle_timeout_only_visits_expired_clients_in_a_large_registry() {
        let sessions = Sessions::new();
        let start = Instant::now();
        let now = start + Duration::from_secs(30);
        let tenant = TenantId::new("acme");
        let mut registered = Vec::with_capacity(100_000);
        for index in 0..100_000 {
            registered.push(sessions.register(
                conn(index),
                tenant.clone(),
                NodeId::new(1),
                if index < 2 { start } else { now },
                16,
                crate::run::Shutdown::new(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ));
        }
        sessions.set_state(conn(0), ClientState::Active, start);
        let baseline_start = Instant::now();
        let snapshot = allocation_counter::measure(|| {
            assert_eq!(sessions.views(now).len(), registered.len());
        });
        let snapshot_time = baseline_start.elapsed();
        let indexed_start = Instant::now();
        let indexed = allocation_counter::measure(|| {
            assert_eq!(sessions.close_expired(Duration::from_secs(30), now), 1);
            assert_eq!(sessions.close_expired(Duration::from_secs(30), now), 0);
        });
        let indexed_time = indexed_start.elapsed();

        println!(
            "100,000 sessions: snapshot allocated {} bytes in {snapshot_time:?}, \
             two indexed passes allocated {} bytes in {indexed_time:?}",
            snapshot.bytes_total, indexed.bytes_total,
        );
        assert_eq!(indexed.bytes_total, 0);
        assert!(sessions.was_idle_timeout(conn(1)));
        assert!(!sessions.was_idle_timeout(conn(0)));
        assert!(!sessions.was_idle_timeout(conn(2)));
        assert_eq!(sessions.idle_timeouts(), 1);
    }

    #[test]
    fn recent_sheds_are_counted_per_tenant_and_expire() {
        // The rate limit's only input. A tenant shed once must not be shed
        // again immediately, and a tenant shed a minute ago is not recent.
        let sessions = Sessions::new();
        let start = Instant::now();
        let acme = TenantId::new("acme");
        let _held = sessions.register(
            conn(1),
            acme.clone(),
            NodeId::new(1),
            start,
            16,
            crate::run::Shutdown::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        assert_eq!(sessions.recent_sheds(&acme, start), 0);
        sessions.shed(conn(1), start);
        assert_eq!(sessions.recent_sheds(&acme, start), 1);

        // Another tenant's sheds are not this one's.
        assert_eq!(sessions.recent_sheds(&TenantId::new("globex"), start), 0);

        // The window's own edge. `M17.4`: `>` and `>=` were interchangeable
        // here, because the only two times asked about were the instant of
        // the shed and a full second past the window. A shed exactly
        // `SHED_WINDOW` old is still inside a window that long.
        assert_eq!(sessions.recent_sheds(&acme, start + SHED_WINDOW), 1);

        // And the window moves.
        assert_eq!(
            sessions.recent_sheds(&acme, start + SHED_WINDOW + Duration::from_secs(1)),
            0
        );
    }

    #[test]
    fn the_counters_count() {
        let sessions = Sessions::new();
        sessions.count_transaction();
        sessions.count_transaction();

        assert_eq!(sessions.transactions(), 2);
        assert_eq!(sessions.sheds(), 0, "nothing was shed");
    }
}
