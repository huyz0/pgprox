//! Detecting a primary's own demotion, fast and locally.
//!
//! # What this is for
//!
//! `features.md` says automatic failover of a primary is decided against: an
//! upstream that goes away is reported to the client rather than silently
//! retried against something else. That stands. What this closes is a
//! narrower gap next to it: the grant cache can serve a client a primary that
//! has *already been* demoted for up to `grant_ttl_cap`, 300 seconds by
//! default, because nothing told it to stop.
//!
//! A demoted primary is a replica that answers `pg_is_in_recovery()` with
//! `true`, which is the same signal [`crate::replicas`] already polls every
//! replica for. This asks the same question of the primary, on the same
//! interval, and on the transition to `true` invalidates every cached grant
//! naming it, through [`pgprox_core::auth::GrantInvalidation`].
//!
//! # What this does not do
//!
//! It does not discover the new primary. Nothing here or in the sidecar
//! contract names one; that is the control plane's to know. Invalidating
//! forces the *next* client presenting an affected token to ask the sidecar
//! again, which is where the new primary comes from.
//!
//! A session already connected to the demoted host is moved, but not
//! instantly and not by force. `M72.0`, ADR 0028: on the same edge that
//! invalidates the cache, this also asks the sidecar's `RefreshTopology` RPC
//! where the primary is now — a second RPC that needs no token, because an
//! established session holds a `Grant` rather than one. A successful answer
//! is stored keyed by the *original* primary, and `crate::replicas::backend_for` checks it
//! before falling back to the grant's own value. A session picks up the
//! correction at its next connection acquire, which is the next transaction
//! boundary for a well-behaved client, without needing a new grant at all.
//!
//! The refresh is best-effort and is never the only thing that happens: if it
//! fails, invalidation still ran, so a new client is no worse off than under
//! `M71.0` alone, and an already-connected session simply keeps failing
//! writes until it reconnects, exactly as it would have before this existed.
//!
//! # A primary that vanishes instead
//!
//! A host that is down answers no probe at all, so it never reports
//! recovery and nothing above fires for it. `M111.1`, ADR 0034: a run of
//! [`SUSPECT_AFTER`] failed probes makes the primary *suspect*, and the
//! sidecar's `RefreshTopology` is asked where it is, again with backoff while
//! the suspicion lasts. A single failed probe still means nothing, for the
//! reason `handle` gives. And an answer is acted on only when it names a
//! *different* server: then the override is stored and the cached grants
//! naming the old one dropped, exactly as a demotion does. An answer naming
//! the same server changes nothing, so a network blip the control plane does
//! not confirm costs one RPC per backoff step and moves nobody. The proxy
//! never chooses a primary; it only asks the one place that knows.
//!
//! # Why this stays a boolean rather than reusing `Replicas`
//!
//! `pgprox_route::replica::Replicas` answers "is this replica eligible right
//! now", aged out on a freshness window because a stale reading must not look
//! healthy. Demotion has no such window: once `pg_is_in_recovery()` has
//! answered `true` for a primary, that answer does not need refreshing to stay
//! true, and there is no route decision reading this that a staleness bug
//! could corrupt. A plain flag says everything a probe needs to say.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use pgprox_core::auth::{Backend, GrantInvalidation, TopologyRefresh};
use pgprox_core::buf::BufferSlab;
use pgprox_core::ids::{Lsn, ServerId};
use pgprox_route::poller::Probe;
use pgprox_session::probe::{ProbeError, SqlReplicaProbe};

use crate::dial::TcpUpstream;
use crate::run::Shutdown;

/// The same cadence [`crate::replicas`] polls at. Demotion is not chasing a
/// freshness window the way replica eligibility is, but a slower probe would
/// mean a slower `M69`-style budget on how fast this can possibly notice.
pub const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Consecutive failed probes before a primary is suspect: one second at
/// [`POLL_INTERVAL`]. Long enough that a dropped packet or a probe racing a
/// restart is not a suspicion, short enough that a vanished host is asked
/// about well inside a client's acquire timeout.
pub const SUSPECT_AFTER: u32 = 4;

/// How long one probe may take before it counts as failed: room for a
/// connect, a login and a query across a region, and no more. With probes
/// in sequence, a host that drops every packet is suspect within
/// `SUSPECT_AFTER` of these.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// How many polls' worth of silence a probe cut off at [`PROBE_TIMEOUT`]
/// counts for: eight, so one such probe makes a primary suspect. `M113.2`.
#[allow(clippy::cast_possible_truncation)]
const TIMED_OUT_POLLS: u32 = (PROBE_TIMEOUT.as_millis() / POLL_INTERVAL.as_millis()) as u32;

/// Polls between the first refresh of a suspicion and the second; each later
/// wait doubles, up to [`REFRESH_EVERY_AT_MOST`]. One second, then two, four,
/// up to thirty: a control plane that takes a while to promote is asked again
/// soon, and one that never answers differently is not hammered.
const REFRESH_BACKOFF_FIRST: u32 = 4;

/// The longest wait between refreshes while a primary stays suspect, in
/// polls: thirty seconds.
const REFRESH_EVERY_AT_MOST: u32 = 120;

/// What one probe result asks of a primary's suspicion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Suspected {
    /// Nothing to do.
    Nothing,
    /// Ask the control plane where this primary is.
    Refresh,
    /// The primary answered again after being suspect.
    Cleared,
}

/// Counts failed probes and says when to ask where a primary went.
///
/// Pure: it is given each result and answers what to do, so the backoff is
/// tested without a socket or a clock.
#[derive(Debug, Default)]
struct Suspicion {
    failures: u32,
    backoff: u32,
    wait: u32,
}

impl Suspicion {
    #[cfg(test)]
    fn on_probe(&mut self, answered: bool) -> Suspected {
        self.on_probe_spanning(answered, 1)
    }

    /// One probe's result, where a failed probe counts as `polls` failures.
    ///
    /// `M113.2`. A probe that fails at once, a refused connection, is one
    /// poll's worth of silence. A probe cut off at [`PROBE_TIMEOUT`] is
    /// `PROBE_TIMEOUT / POLL_INTERVAL` polls' worth, and was counted as one:
    /// a host that drops packets took four timeouts, eight seconds, to become
    /// suspect, where a refusing one took one second. What suspicion
    /// measures is how long the primary has not answered, so it is counted
    /// in that unit. The backoff between refreshes is in polls too, and is
    /// run down by the same amount.
    fn on_probe_spanning(&mut self, answered: bool, polls: u32) -> Suspected {
        if answered {
            let was = self.failures >= SUSPECT_AFTER;
            *self = Self::default();
            return if was {
                Suspected::Cleared
            } else {
                Suspected::Nothing
            };
        }

        let before = self.failures;
        self.failures = self.failures.saturating_add(polls.max(1));
        if self.failures < SUSPECT_AFTER {
            return Suspected::Nothing;
        }
        if before < SUSPECT_AFTER {
            self.backoff = REFRESH_BACKOFF_FIRST;
            self.wait = self.backoff;
            return Suspected::Refresh;
        }
        self.wait = self.wait.saturating_sub(polls.max(1));
        if self.wait > 0 {
            return Suspected::Nothing;
        }
        self.backoff = self.backoff.saturating_mul(2).min(REFRESH_EVERY_AT_MOST);
        self.wait = self.backoff;
        Suspected::Refresh
    }

    const fn is_suspect(&self) -> bool {
        self.failures >= SUSPECT_AFTER
    }
}

/// One primary's last known status.
struct Watched {
    probe: Arc<SqlReplicaProbe<TcpUpstream>>,
    binding: Option<u64>,
    password_rejected: Arc<AtomicBool>,
    /// Set once, on the transition into recovery, and never cleared.
    ///
    /// A primary that comes back is a new grant with a new primary as far as
    /// this process is concerned; nothing here un-demotes an entry, because
    /// nothing here is qualified to decide a demoted host is trustworthy
    /// again.
    demoted: Arc<AtomicBool>,
    /// Whether the last [`SUSPECT_AFTER`] probes or more all failed. Cleared
    /// by the next one that answers.
    suspect: Arc<AtomicBool>,
    /// The primary's WAL position at its last answer, and when; `None` after
    /// a probe that failed or found it in recovery. ADR 0036.
    position: Arc<Mutex<Option<(Lsn, Instant)>>>,
}

/// What one probe says about a primary's WAL position.
///
/// Only a server that answered and is not in recovery has one. A failed probe
/// clears it rather than leaving the last one, because a stale position makes
/// every replica look less behind than it is.
fn position_of(result: &Result<Probe, String>, at: Instant) -> Option<(Lsn, Instant)> {
    match result {
        Ok(probe) if !probe.in_recovery => Some((probe.replayed, at)),
        _ => None,
    }
}

/// Every primary this node has been told about, and whether it has demoted.
pub struct PrimaryWatches {
    watched: Mutex<HashMap<ServerId, Watched>>,
    /// Accepted refreshes, keyed by the *original* primary a grant still
    /// names. `crate::replicas::backend_for` is the one reader.
    overrides: Arc<Mutex<HashMap<ServerId, Replacement>>>,
    /// Bumped every time an override is stored, so a session can tell with
    /// one load per frame that the topology moved since it last looked.
    /// `M111.3`.
    generation: Arc<Generation>,
    /// How many watched primaries are suspect right now.
    suspects: Arc<AtomicUsize>,
    /// Servers paused by an operator: here (`.0`), and by live peers (`.1`).
    /// `M111.7`. Read only while `pauses` is non-zero.
    paused: Mutex<(Vec<ServerId>, Vec<ServerId>)>,
    /// How many entries `paused` holds, both halves, so an acquire skips the
    /// lock when there is no pause anywhere.
    pauses: AtomicUsize,
    upstream: TcpUpstream,
    shutdown: Shutdown,
    slab: Arc<BufferSlab>,
    invalidation: Option<Arc<dyn GrantInvalidation>>,
    topology: Option<Arc<dyn TopologyRefresh>>,
    local: Option<Arc<crate::resolver::Refresh>>,
    /// Replica discovery, asked which replica was promoted when a suspect
    /// primary's resolver names no other. Set once, after the replica sets
    /// that own it are built. ADR 0043.
    follower: Follower,
}

/// Where a gone primary's promoted replica is asked about, once set.
type Follower = Arc<std::sync::OnceLock<Arc<crate::discovery::Discovery>>>;

impl std::fmt::Debug for PrimaryWatches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrimaryWatches")
            .field("watched", &self.lock().len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct Generation {
    epoch: AtomicU64,
    changed: tokio::sync::Notify,
}

impl PrimaryWatches {
    /// Create before reading the epoch so a concurrent move cannot be missed.
    pub(crate) fn changed(&self) -> impl Future<Output = ()> + '_ {
        self.generation.changed.notified()
    }

    /// A registry that has been told about nothing yet.
    ///
    /// `invalidation` and `topology` are each `None` for a node built with a
    /// resolver that is not a caching one, which today is only a test
    /// fixture: `entry.rs` always wraps the real sidecar client in
    /// `CachingResolver`, which is also the `SidecarResolver` implementing
    /// `TopologyRefresh`. A `None` here means probing still runs; only the
    /// action taken on what it finds is skipped.
    #[must_use]
    pub fn new(
        upstream: TcpUpstream,
        shutdown: Shutdown,
        slab: Arc<BufferSlab>,
        invalidation: Option<Arc<dyn GrantInvalidation>>,
        topology: Option<Arc<dyn TopologyRefresh>>,
    ) -> Self {
        Self {
            watched: Mutex::new(HashMap::new()),
            overrides: Arc::new(Mutex::new(HashMap::new())),
            generation: Arc::new(Generation::default()),
            suspects: Arc::new(AtomicUsize::new(0)),
            paused: Mutex::new((Vec::new(), Vec::new())),
            pauses: AtomicUsize::new(0),
            upstream,
            shutdown,
            slab,
            invalidation,
            topology,
            local: None,
            follower: Follower::default(),
        }
    }

    /// Lets every watch ask `discovery` which replica a gone primary's
    /// cluster promoted. Only the first call counts. ADR 0043.
    pub(crate) fn follow_with(&self, discovery: Arc<crate::discovery::Discovery>) {
        let _ = self.follower.set(discovery);
    }

    /// Where `original`'s sessions go after a followed promotion, keeping
    /// their own credentials, or [`None`] when no promotion was followed for
    /// it. ADR 0043.
    pub(crate) fn followed(&self, original: &ServerId) -> Option<ServerId> {
        self.overrides
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(original)
            .filter(|entry| entry.followed)
            .map(|entry| entry.server.clone())
    }

    pub(crate) fn with_local(
        mut self,
        resolver: Option<Arc<crate::resolver::LocalResolver>>,
    ) -> Self {
        self.local = resolver.map(crate::resolver::Refresh::new).map(Arc::new);
        self
    }

    /// The backend to use for `original` now, if a refresh has replaced it.
    ///
    /// `None` means nothing has overridden it, which is what every primary
    /// answers until its first demotion; `crate::replicas::backend_for` falls back to the
    /// grant's own value in that case.
    ///
    /// One lookup, because `Overrides::store` keeps the table flat: when
    /// the primary a refresh moved sessions to vanishes in turn (`M111.1`),
    /// every entry pointing at it is rewritten to the newest.
    #[must_use]
    pub fn current_backend(&self, original: &ServerId) -> Option<Backend> {
        self.overrides
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(original)
            .and_then(|entry| entry.sidecar.clone())
    }

    /// What a session holding a grant for `primary` dials instead, if
    /// anything: the backend a topology refresh named, or `primary`'s own
    /// login at the replica discovery followed after it went, which keeps
    /// the grant's credentials and changes only the server. One lock either
    /// way. ADR 0043.
    pub(crate) fn replacing(&self, primary: &Backend) -> Option<Backend> {
        let table = self
            .overrides
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = table.get(&primary.server)?;
        if entry.followed {
            return Some(Backend {
                server: entry.server.clone(),
                ..primary.clone()
            });
        }
        entry.sidecar.clone()
    }

    pub(crate) fn current_server(&self, original: &ServerId) -> Option<ServerId> {
        self.overrides
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(original)
            .map(|entry| entry.server.clone())
    }

    pub(crate) fn is_live_endpoint(&self, server: &ServerId) -> bool {
        self.watched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(server)
            || self
                .overrides
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
                .any(|entry| entry.server == *server)
    }

    pub(crate) fn local_move(
        &self,
        original: &ServerId,
        issued_at: u64,
    ) -> Option<(ServerId, u64)> {
        let table = self
            .overrides
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = table.get(original)?;
        entry
            .epoch
            .filter(|epoch| entry.server != *original || *epoch > issued_at)
            .map(|epoch| (entry.server.clone(), epoch))
    }

    pub(crate) fn local(&self) -> Option<&crate::resolver::Refresh> {
        self.local.as_deref()
    }

    pub(crate) fn waiting_for_local_primary(&self, server: &ServerId) -> bool {
        self.local.is_some() && self.is_demoted(server) && self.position(server).is_none()
    }

    /// How many overrides have been stored since this node started.
    ///
    /// A session compares it with the value it last saw before each frame;
    /// equal, which is nearly always, means nothing moved and costs one load.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.epoch.load(Ordering::Acquire)
    }

    /// Whether `server` is suspect: its last [`SUSPECT_AFTER`] probes or more
    /// all failed. `false` for a primary nobody watches.
    #[must_use]
    pub fn is_suspect(&self, server: &ServerId) -> bool {
        // One load on every primary acquire, and the lock only while some
        // primary somewhere is suspect. Found in review.
        if self.suspects.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.lock()
            .get(server)
            .is_some_and(|watched| watched.suspect.load(Ordering::Acquire))
    }

    /// A binding can be renewed when a suspect primary still answers logins.
    pub(crate) fn hold_primary(&self, server: &ServerId, can_renew: bool) -> bool {
        let waits = self.is_suspect(server) || self.waiting_for_local_primary(server);
        waits
            && !(can_renew
                && self
                    .lock()
                    .get(server)
                    .is_some_and(|watched| watched.password_rejected.load(Ordering::Acquire)))
    }

    /// Pauses new acquires for `server` on this node, and through gossip on
    /// every node. `M111.7`. Idempotent.
    pub fn pause(&self, server: ServerId) {
        let mut paused = self.lock_paused();
        if !paused.0.contains(&server) {
            paused.0.push(server);
        }
        self.pauses
            .store(paused.0.len() + paused.1.len(), Ordering::Release);
    }

    /// Lifts a pause this node holds. Returns whether it held one: a pause
    /// another node issued is lifted there, not here.
    pub fn resume(&self, server: &ServerId) -> bool {
        let mut paused = self.lock_paused();
        let before = paused.0.len();
        paused.0.retain(|held| held != server);
        self.pauses
            .store(paused.0.len() + paused.1.len(), Ordering::Release);
        paused.0.len() != before
    }

    /// Asks the control plane where `server` is now, and moves sessions if it
    /// names another server: what a suspicion does, done at once. Returns
    /// whether anything moved.
    ///
    /// `M113.1`. `RESUME` calls it before lifting a pause. A switchover
    /// stops the old primary and promotes the new one while acquires wait;
    /// released before anything had asked, they dialled the old primary,
    /// which is not yet suspect because it stopped half a second ago, and
    /// some were refused. The answer is acted on exactly as a suspicion's
    /// is: only one naming a different server moves anybody, so a `RESUME`
    /// of a server that did not move changes nothing.
    pub async fn ask_where(&self, server: &ServerId) -> bool {
        // A server that still answers its probes may still be finishing work
        // for its sessions, so only a suspect one has its connections ended.
        let overrides = Overrides {
            table: Arc::clone(&self.overrides),
            generation: Arc::clone(&self.generation),
            severing: self.is_suspect(server).then(|| self.upstream.clone()),
            local: self.local.clone(),
            follower: Arc::clone(&self.follower),
        };
        refresh_if_moved(
            server,
            self.topology.as_deref(),
            self.invalidation.as_deref(),
            &overrides,
        )
        .await
    }

    /// Whether this node holds a pause for `server`: one its own `RESUME`
    /// would lift.
    #[must_use]
    pub fn is_paused_here(&self, server: &ServerId) -> bool {
        self.lock_paused().0.contains(server)
    }

    /// The pauses this node holds, for its digest.
    #[must_use]
    pub fn local_pauses(&self) -> Vec<ServerId> {
        self.lock_paused().0.clone()
    }

    /// Records the pauses live peers gossiped.
    pub fn set_peer_pauses(&self, peers: Vec<ServerId>) {
        let mut paused = self.lock_paused();
        paused.1 = peers;
        self.pauses
            .store(paused.0.len() + paused.1.len(), Ordering::Release);
    }

    /// Whether new acquires for `server` wait: paused here or by a live peer.
    /// One load while nothing is paused anywhere.
    #[must_use]
    pub fn is_paused(&self, server: &ServerId) -> bool {
        if self.pauses.load(Ordering::Acquire) == 0 {
            return false;
        }
        let paused = self.lock_paused();
        paused.0.contains(server) || paused.1.contains(server)
    }

    fn lock_paused(&self) -> std::sync::MutexGuard<'_, (Vec<ServerId>, Vec<ServerId>)> {
        self.paused.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many primaries are being watched.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether none are.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Where `server`'s WAL stood at its last probe, and when, for measuring a
    /// replica's lag against. `None` for a primary nobody watches, one whose
    /// last probe failed, and one in recovery. ADR 0036.
    #[must_use]
    pub fn position(&self, server: &ServerId) -> Option<(Lsn, Instant)> {
        // The registry's lock is released before the position's is taken.
        let position = Arc::clone(&self.lock().get(server)?.position);
        position
            .lock()
            .map_or_else(|poisoned| *poisoned.into_inner(), |reading| *reading)
    }

    /// Whether `server` has been seen in recovery since it was first watched.
    ///
    /// For tests and for `SHOW`-style introspection later; nothing on the
    /// route decision path reads this.
    #[must_use]
    pub fn is_demoted(&self, server: &ServerId) -> bool {
        self.lock()
            .get(server)
            .is_some_and(|watched| watched.demoted.load(Ordering::Acquire))
    }

    /// How many connections the demotion probe holds to `server`: one if it is
    /// watched, otherwise none.
    ///
    /// Counted whether or not the probe's connection is open at this instant,
    /// because it reopens on the next poll, a quarter second later, and the
    /// quota loop that reads this runs once a second: a count that followed
    /// the socket would hand the slot to a pool between two polls and take it
    /// back at the next tick, one past the cap in between. `M109.6`.
    #[must_use]
    pub fn probes_to(&self, server: &ServerId) -> u32 {
        u32::from(self.lock().contains_key(server))
    }

    /// Starts watching `primary`, unless it already is.
    ///
    /// Idempotent and cheap to call on every session: the common case is a
    /// primary this node already watches, which costs one lookup under the
    /// lock.
    pub fn ensure_watched(&self, primary: &Backend) {
        self.watch_backend(primary, None);
    }

    pub(crate) fn ensure_watched_binding(&self, primary: &Backend, binding: u64) {
        self.watch_backend(primary, Some(binding));
    }

    fn watch_backend(&self, primary: &Backend, binding: Option<u64>) {
        let key = primary.server.clone();
        let mut watched = self.lock();
        if let Some(watched) = watched.get_mut(&key) {
            if binding > watched.binding {
                watched.probe.refresh_backend(0, primary);
                watched.binding = binding;
            }
            return;
        }

        let demoted = Arc::new(AtomicBool::new(false));
        let suspect = Arc::new(AtomicBool::new(false));
        let password_rejected = Arc::new(AtomicBool::new(false));
        let position = Arc::new(Mutex::new(None));
        let probe = Arc::new(SqlReplicaProbe::new(
            self.upstream.clone(),
            vec![primary.clone()],
            Arc::clone(&self.slab),
        ));
        watched.insert(
            key,
            Watched {
                probe: Arc::clone(&probe),
                binding,
                password_rejected: Arc::clone(&password_rejected),
                demoted: Arc::clone(&demoted),
                suspect: Arc::clone(&suspect),
                position: Arc::clone(&position),
            },
        );
        drop(watched);

        tokio::spawn(poll(
            primary.server.clone(),
            Flags {
                demoted,
                suspect,
                suspects: Arc::clone(&self.suspects),
                password_rejected,
                position,
            },
            probe,
            self.invalidation.clone(),
            self.topology.clone(),
            Overrides {
                table: Arc::clone(&self.overrides),
                generation: Arc::clone(&self.generation),
                // A poll asks only once its primary is suspect.
                severing: Some(self.upstream.clone()),
                local: self.local.clone(),
                follower: Arc::clone(&self.follower),
            },
            self.shutdown.clone(),
        ));
    }

    /// Stores an override as a refresh would, for tests of what a session
    /// does when the topology moves under it.
    #[cfg(test)]
    pub(crate) fn override_for_test(&self, original: ServerId, now: Backend) {
        Overrides {
            table: Arc::clone(&self.overrides),
            generation: Arc::clone(&self.generation),
            severing: None,
            local: None,
            follower: Follower::default(),
        }
        .store(original, now);
    }

    /// Marks a watched primary suspect or not, as its probes would, for tests
    /// of what an acquire does meanwhile.
    #[cfg(test)]
    pub(crate) fn suspect_for_test(&self, server: &ServerId, suspect: bool) {
        if let Some(watched) = self.lock().get(server)
            && watched.suspect.swap(suspect, Ordering::AcqRel) != suspect
        {
            if suspect {
                self.suspects.fetch_add(1, Ordering::AcqRel);
            } else {
                self.suspects.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ServerId, Watched>> {
        self.watched.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Polls one primary until the node stops.
///
/// No eviction, unlike [`crate::replicas::ReplicaSets`]. That registry keys on
/// the replica list and mints a generation on every topology change, which
/// makes eviction load-bearing rather than tidiness. A primary is one
/// `ServerId`, and the number of distinct primaries a node's tenants use is
/// the number of upstream databases in the fleet: bounded by the operator, not
/// by session count or by how often a replica set is reshuffled. If that stops
/// being true for some deployment, the fix is here rather than in every
/// session paying for eviction machinery today's doesn't need.
/// The override table and the counter bumped with every store into it.
struct Overrides {
    table: Arc<Mutex<HashMap<ServerId, Replacement>>>,
    generation: Arc<Generation>,
    /// The dialer whose connections to a suspect primary are ended once the
    /// control plane names another (`M114.1`). `None` where the server is not
    /// known to have stopped answering, so a move ends nothing.
    severing: Option<TcpUpstream>,
    local: Option<Arc<crate::resolver::Refresh>>,
    follower: Follower,
}

#[derive(Clone)]
struct Replacement {
    server: ServerId,
    sidecar: Option<Backend>,
    epoch: Option<u64>,
    /// A promotion replica discovery followed: sessions keep their grant's
    /// credentials and go to `server`. ADR 0043.
    followed: bool,
}

impl Overrides {
    /// Records that `server`'s sessions now go to `backend`, keeping the
    /// table flat: every entry maps a grant's server straight to where it goes
    /// now, and no destination is itself a key.
    ///
    /// Found in review: chained entries, followed hop by hop, went wrong after
    /// a failover, a failback and a second failover, where `a -> b` and
    /// `b -> a` made a cycle that resolved by hop count and a second move of
    /// `a` to `b` compared equal to a stale entry and was dropped.
    fn store(&self, server: ServerId, backend: Backend) {
        let replacement = Replacement {
            server: backend.server.clone(),
            sidecar: Some(backend),
            epoch: None,
            followed: false,
        };
        self.store_replacement(server, replacement);
    }

    /// Whether `server`'s sessions go where a promotion was followed.
    fn followed(&self, server: &ServerId) -> bool {
        self.table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(server)
            .is_some_and(|entry| entry.followed)
    }

    /// Ends a followed promotion for `server`, which answers as a primary
    /// again: its sessions go back to it. ADR 0043.
    fn unfollow(&self, server: &ServerId) {
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = table.get(server).filter(|entry| entry.followed) else {
            return;
        };
        let promoted = entry.server.clone();
        table.remove(server);
        self.generation.epoch.fetch_add(1, Ordering::AcqRel);
        drop(table);
        self.generation.changed.notify_waiters();
        tracing::warn!(
            %server,
            %promoted,
            "a primary whose promoted replica was followed answers as a primary again: \
             its sessions go back to it"
        );
    }

    fn store_replacement(&self, server: ServerId, replacement: Replacement) {
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        self.publish(&mut table, server, replacement);
        drop(table);
        self.generation.changed.notify_waiters();
    }

    fn publish(
        &self,
        table: &mut HashMap<ServerId, Replacement>,
        server: ServerId,
        mut replacement: Replacement,
    ) {
        let local = replacement.sidecar.is_none() && !replacement.followed;
        if local {
            // A failback to the original address still requires fresh credentials.
            replacement.epoch = Some(self.generation.epoch.load(Ordering::Relaxed) + 1);
        }
        // Whatever went to `server` goes to `backend` now. A followed
        // promotion changes only the server, so an entry the resolver gave
        // its own login keeps that login. ADR 0043.
        for target in table.values_mut() {
            if target.server == server {
                *target = match (&target.sidecar, replacement.followed) {
                    (Some(sidecar), true) => Replacement {
                        server: replacement.server.clone(),
                        sidecar: Some(Backend {
                            server: replacement.server.clone(),
                            ..sidecar.clone()
                        }),
                        epoch: target.epoch,
                        followed: false,
                    },
                    _ => replacement.clone(),
                };
            }
        }
        // The control plane names `backend` as a primary: a grant naming it
        // goes to it, whatever an older move said.
        if local {
            if let Some(failback) = table.get_mut(&replacement.server) {
                *failback = replacement.clone();
            }
            table.insert(server, replacement);
        } else {
            table.remove(&replacement.server);
            table.retain(|key, target| *key != target.server);
            if replacement.server != server {
                table.insert(server, replacement);
            }
        }
        self.generation.epoch.fetch_add(1, Ordering::AcqRel);
    }
}

/// Which postmaster a primary's probes last reached, and a mark taken when
/// it last answered. `M114.3`.
///
/// A grant may name an address rather than a server: a virtual IP or a DNS
/// name that the control plane moves to the promoted replica. Asked where
/// the primary is, it names the same address, so nothing moves, and the
/// connections opened to the old server through it wait out
/// `TCP_USER_TIMEOUT`. The postmaster's start time is what tells the two
/// servers apart: it differs between hosts and changes on a restart, and a
/// blip that leaves the same server in place leaves it unchanged.
#[derive(Debug, Default)]
struct Identity {
    started: Option<u64>,
    mark: u64,
}

impl Identity {
    /// Records a probe's answer, with `opened` the dialer's connection mark
    /// now. When a different postmaster answers than last time, returns the
    /// mark of that last answer: connections opened before it reached the
    /// old one. A connection opened since may have reached either, and is
    /// kept. An answer that does not say which postmaster it is changes
    /// nothing.
    fn on_answer(&mut self, started: Option<u64>, opened: u64) -> Option<u64> {
        let now = started?;
        let was = self.started.replace(now);
        let mark = std::mem::replace(&mut self.mark, opened);
        was.filter(|was| *was != now).map(|_| mark)
    }
}

/// The two things a poll records about its primary.
struct Flags {
    demoted: Arc<AtomicBool>,
    suspect: Arc<AtomicBool>,
    password_rejected: Arc<AtomicBool>,
    /// How many watched primaries are suspect, node-wide, so an acquire can
    /// skip the lookup when the answer is none.
    suspects: Arc<AtomicUsize>,
    /// Where its WAL stood at the last answer. ADR 0036.
    position: Arc<Mutex<Option<(Lsn, Instant)>>>,
}

async fn poll(
    server: ServerId,
    flags: Flags,
    probe: Arc<SqlReplicaProbe<TcpUpstream>>,
    invalidation: Option<Arc<dyn GrantInvalidation>>,
    topology: Option<Arc<dyn TopologyRefresh>>,
    overrides: Overrides,
    shutdown: Shutdown,
) {
    let mut ticks = tokio::time::interval(POLL_INTERVAL);
    let mut suspicion = Suspicion::default();
    let mut identity = Identity::default();
    let mut retry_local = false;
    loop {
        tokio::select! {
            () = shutdown.waited() => return,
            _ = ticks.tick() => {}
        }

        // Index 0: the probe was built with exactly one backend, this
        // primary, so there is no second index to confuse it with.
        // Bounded, so a host that drops packets fails its probe rather than
        // hanging it on SYN retries for minutes. Found in review. A probe cut
        // off here drops the connection it was using, so the next one dials
        // afresh (`M113.2`, `SqlReplicaProbe::diagnostic_probe`).
        let (result, polls) =
            match tokio::time::timeout(PROBE_TIMEOUT, probe.diagnostic_probe(0)).await {
                Ok(result) => (result, 1),
                Err(_) => (
                    Err(ProbeError::Other(format!(
                        "no answer within {PROBE_TIMEOUT:?}"
                    ))),
                    TIMED_OUT_POLLS,
                ),
            };
        // Local admission pressure says nothing about the primary's health.
        if matches!(result, Err(ProbeError::AtCap)) {
            continue;
        }
        flags.password_rejected.store(
            matches!(result, Err(ProbeError::PasswordRejected(_))),
            Ordering::Release,
        );
        let result = result.map_err(|err| err.to_string());
        *flags
            .position
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            position_of(&result, tokio::time::Instant::now().into_std());
        let just_demoted = handle(&server, &result, &flags.demoted, invalidation.as_deref());
        if let (Ok(answer), Some(dialer)) = (&result, overrides.severing.as_ref())
            && let Some(mark) = identity.on_answer(answer.started, dialer.opened())
        {
            let severed = dialer.sever_opened_before(&server, mark);
            tracing::warn!(
                %server,
                severed_connections = severed,
                "a different postmaster answers at this address: connections opened to \
                 the one before it ended, so nothing waits on a server that is gone"
            );
        }

        let step = suspicion.on_probe_spanning(result.is_ok(), polls);
        let now = suspicion.is_suspect();
        if flags.suspect.swap(now, Ordering::AcqRel) != now {
            if now {
                flags.suspects.fetch_add(1, Ordering::AcqRel);
            } else {
                flags.suspects.fetch_sub(1, Ordering::AcqRel);
            }
        }
        match step {
            Suspected::Nothing => {}
            Suspected::Refresh => {
                let moved = refresh_if_moved(
                    &server,
                    topology.as_deref(),
                    invalidation.as_deref(),
                    &overrides,
                )
                .await;
                if !moved {
                    follow(&server, &overrides).await;
                }
            }
            Suspected::Cleared => {
                tracing::info!(%server, "primary answers probes again: no longer suspect");
            }
        }
        if matches!(&result, Ok(answer) if !answer.in_recovery) {
            overrides.unfollow(&server);
        }

        // Only the poll that performed the transition asks for a refresh.
        // Every later poll while still demoted finds `just_demoted` false and
        // does nothing here, which is `handle`'s edge-trigger reaching this
        // step too: one refresh attempt per demotion, not one per poll.
        if overrides.local.is_some() && (just_demoted || retry_local) {
            // A control plane can still advertise the old address while it is
            // promoting the replacement. Wait for an actual move or for the
            // same address to answer as a primary again.
            let in_recovery = !matches!(&result, Ok(answer) if !answer.in_recovery);
            retry_local =
                refresh_local(&server, &overrides, in_recovery).await == LocalRefresh::Unresolved;
            if !retry_local && let Some(invalidation) = invalidation.as_ref() {
                invalidation.invalidate_primary(&server);
            }
        } else if just_demoted {
            refresh(&server, topology.as_deref(), &overrides).await;
        }
    }
}

/// Acts on one poll's result. Split from [`poll`] so the decision is testable
/// without a socket, a clock tick, or a spawned task.
///
/// Returns whether *this call* performed the transition into demoted, which is
/// distinct from `demoted`'s final value: a later call on an already-demoted
/// primary returns `false` even though the primary is still demoted, because
/// nothing changed on this call.
fn handle(
    server: &ServerId,
    result: &Result<Probe, String>,
    demoted: &AtomicBool,
    invalidation: Option<&dyn GrantInvalidation>,
) -> bool {
    let Ok(Probe { in_recovery, .. }) = *result else {
        // A failed probe is inconclusive, not a demotion. The most common
        // cause is the host being briefly unreachable, and invalidating a
        // primary's grants on every network blip would turn a poll interval
        // into a resolve storm on the sidecar for a server that never
        // actually changed. `crate::replicas` ages a reading out instead,
        // which has no equivalent here because nothing routes on this value;
        // a probe that starts succeeding again finds the same `demoted` flag
        // it left, still false.
        return false;
    };

    if !in_recovery {
        return false;
    }

    // Edge-triggered: the first probe to see recovery fires the invalidation,
    // and `swap` makes "was it already true" and "mark it true" one atomic
    // step, so two polls racing on a slow tick cannot both fire.
    if demoted.swap(true, Ordering::AcqRel) {
        return false;
    }

    let dropped = invalidation.map_or(0, |handle| handle.invalidate_primary(server));
    tracing::warn!(
        %server,
        dropped_grants = dropped,
        "primary reports pg_is_in_recovery(): demoted, cached grants naming it dropped"
    );
    true
}

/// Asks where `server`'s topology stands now, and stores a usable answer.
///
/// Best-effort. `topology` is `None` on a node whose resolver is not a caching
/// one, which today is only a test fixture, and a real failure just means the
/// override table stays as it was: a session that could not be helped is
/// exactly as unhelped as it would have been without this. See ADR 0028.
async fn refresh(server: &ServerId, topology: Option<&dyn TopologyRefresh>, overrides: &Overrides) {
    let Some(topology) = topology else { return };

    match topology.refresh_topology(server).await {
        Ok(answer) => {
            let moved = answer.primary.server != *server;
            if !moved && overrides.followed(server) {
                // The old primary came back as a standby of the promoted
                // one, and the resolver still names it: stay where the
                // promotion was followed to. ADR 0043.
                tracing::info!(
                    %server,
                    "topology refreshed and still names a primary whose promoted replica \
                     is followed: nothing moved"
                );
                return;
            }
            overrides.store(server.clone(), answer.primary.clone());
            tracing::info!(
                %server,
                new_primary = %answer.primary.server,
                replicas = answer.replicas.len(),
                moved,
                "topology refreshed: sessions still connected pick up the correction \
                 at their next connection acquire"
            );
        }
        Err(reason) => {
            tracing::warn!(
                %server,
                %reason,
                "topology refresh failed: a session already connected keeps failing \
                 until it reconnects, same as before this existed"
            );
        }
    }
}

/// Asks where a suspect primary is, and acts only on an answer that moved it.
///
/// `M111.1`. The difference from [`refresh`] is the condition: a demotion is
/// already proof the primary changed, so any answer is stored. A primary that
/// merely stopped answering may come back as it was, so an answer naming the
/// server already in use is not acted on at all, and only a different one
/// stores the override and drops the cached grants naming the old primary.
/// Returns whether it moved.
async fn refresh_if_moved(
    server: &ServerId,
    topology: Option<&dyn TopologyRefresh>,
    invalidation: Option<&dyn GrantInvalidation>,
    overrides: &Overrides,
) -> bool {
    if overrides.local.is_some() {
        let moved = refresh_local(server, overrides, true).await == LocalRefresh::Moved;
        if moved {
            if let Some(invalidation) = invalidation {
                invalidation.invalidate_primary(server);
            }
            if let Some(dialer) = &overrides.severing {
                dialer.sever(server);
            }
        }
        return moved;
    }
    let Some(topology) = topology else {
        return false;
    };

    let answer = match topology.refresh_topology(server).await {
        Ok(answer) => answer,
        Err(reason) => {
            tracing::warn!(
                %server,
                %reason,
                "primary is suspect and the topology refresh failed: asking again later"
            );
            return false;
        }
    };

    let same = {
        let table = overrides
            .table
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = table.get(server);
        let current = entry.map_or(server, |backend| &backend.server);
        // A followed promotion stands against a resolver that still names
        // the server that is gone: that answer is what it was followed past.
        // ADR 0043.
        answer.primary.server == *current
            || (entry.is_some_and(|entry| entry.followed) && answer.primary.server == *server)
    };
    if same {
        tracing::info!(
            %server,
            "primary is suspect and the control plane still names it: nothing moved"
        );
        return false;
    }
    overrides.store(server.clone(), answer.primary.clone());

    let dropped = invalidation.map_or(0, |handle| handle.invalidate_primary(server));
    // `M114.1`. After the store, so a session woken by its connection ending
    // finds the new primary on its next acquire rather than the old one.
    let severed = overrides
        .severing
        .as_ref()
        .map_or(0, |dialer| dialer.sever(server));
    tracing::warn!(
        %server,
        new_primary = %answer.primary.server,
        dropped_grants = dropped,
        severed_connections = severed,
        "primary stopped answering and the control plane names another: sessions move \
         at their next connection acquire, cached grants naming it dropped, and requests \
         still waiting on it answered now"
    );
    true
}

/// Follows the replica discovery says was promoted, when the primary has
/// missed every probe of its suspect window and the resolver named no other.
/// Sessions keep their own credentials and go to it at their next acquire;
/// connections to the old primary are ended. Asked again at each refresh
/// step while the primary stays suspect, so a promotion that takes the
/// control plane a while is still found. Returns whether it moved. ADR 0043.
async fn follow(server: &ServerId, overrides: &Overrides) -> bool {
    let Some(discovery) = overrides.follower.get() else {
        return false;
    };
    let Some(promoted) = discovery.promoted(server).await else {
        return false;
    };
    // Checked and stored under one lock: an answer the resolver gave while
    // the replicas were being asked is the one that stands.
    let mut table = overrides
        .table
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if promoted == *server
        || table.get(server).is_some_and(|entry| {
            entry.server == promoted || (!entry.followed && entry.server != *server)
        })
    {
        return false;
    }
    overrides.publish(
        &mut table,
        server.clone(),
        Replacement {
            server: promoted.clone(),
            sidecar: None,
            epoch: None,
            followed: true,
        },
    );
    drop(table);
    overrides.generation.changed.notify_waiters();
    let severed = overrides
        .severing
        .as_ref()
        .map_or(0, |dialer| dialer.sever(server));
    tracing::warn!(
        %server,
        promoted = %promoted,
        severed_connections = severed,
        "primary stopped answering, the resolver named no other, and one discovered \
         replica was promoted: sessions move to it at their next connection acquire"
    );
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalRefresh {
    Moved,
    Current,
    Unresolved,
}

fn local_destination(
    server: &ServerId,
    current: Option<&ServerId>,
    proposed: &ServerId,
    only_if_moved: bool,
) -> LocalRefresh {
    if only_if_moved && proposed == server {
        return if current.is_some_and(|target| target != server) {
            LocalRefresh::Current
        } else {
            LocalRefresh::Unresolved
        };
    }
    if current == Some(proposed) && (only_if_moved || proposed != server) {
        return LocalRefresh::Current;
    }
    LocalRefresh::Moved
}

async fn refresh_local(
    server: &ServerId,
    overrides: &Overrides,
    only_if_moved: bool,
) -> LocalRefresh {
    let Some(local) = &overrides.local else {
        return LocalRefresh::Unresolved;
    };
    let _lookup = local.lock_topology(server).await;
    let before = overrides.generation.epoch.load(Ordering::Acquire);
    let replacement = match local.resolver.replacement(server).await {
        Ok(replacement) => replacement,
        Err(reason) => {
            tracing::warn!(%server, %reason, "local resolver topology lookup failed");
            return LocalRefresh::Unresolved;
        }
    };
    let resolution = publish_local(overrides, server, &replacement, before, only_if_moved);
    if resolution == LocalRefresh::Moved {
        tracing::info!(%server, new_primary = %replacement, "local resolver topology refreshed");
    }
    resolution
}

fn publish_local(
    overrides: &Overrides,
    server: &ServerId,
    replacement: &ServerId,
    before: u64,
    only_if_moved: bool,
) -> LocalRefresh {
    let mut table = overrides
        .table
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if [server, replacement].into_iter().any(|endpoint| {
        table
            .get(endpoint)
            .and_then(|entry| entry.epoch)
            .is_some_and(|epoch| epoch > before)
    }) {
        return LocalRefresh::Unresolved;
    }
    let resolution = local_destination(
        server,
        table.get(server).map(|entry| &entry.server),
        replacement,
        only_if_moved,
    );
    if resolution == LocalRefresh::Moved {
        overrides.publish(
            &mut table,
            server.clone(),
            Replacement {
                server: replacement.clone(),
                sidecar: None,
                epoch: None,
                followed: false,
            },
        );
        drop(table);
        overrides.generation.changed.notify_waiters();
    }
    resolution
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use pgprox_core::auth::{FakeInvalidation, TlsMode};
    use pgprox_core::ids::Lsn;

    fn empty_overrides() -> Overrides {
        Overrides {
            table: Arc::new(Mutex::new(HashMap::new())),
            generation: Arc::new(Generation::default()),
            severing: None,
            local: None,
            follower: Follower::default(),
        }
    }

    #[test]
    fn independent_refreshes_publish_even_if_another_primary_moved() {
        let overrides = empty_overrides();
        let a = ServerId::new("db-a", 5432);
        let b = ServerId::new("db-b", 5432);
        let c = ServerId::new("db-c", 5432);
        let d = ServerId::new("db-d", 5432);
        assert!(publish_local(&overrides, &b, &c, 0, false) == LocalRefresh::Moved);
        assert!(publish_local(&overrides, &a, &b, 0, false) == LocalRefresh::Unresolved);
        assert!(publish_local(&overrides, &a, &d, 0, false) == LocalRefresh::Moved);
        assert_eq!(overrides.table.lock().unwrap()[&b].server, c);
    }

    #[test]
    fn local_failback_issues_a_new_credential_epoch_even_at_the_original_address() {
        let overrides = empty_overrides();
        let a = ServerId::new("db-a", 5432);
        let b = ServerId::new("db-b", 5432);
        let destination = |server| Replacement {
            server,
            sidecar: None,
            epoch: None,
            followed: false,
        };
        overrides.store_replacement(a.clone(), destination(b.clone()));
        let first_epoch = overrides.table.lock().unwrap()[&a].epoch.unwrap();
        overrides.store_replacement(b.clone(), destination(a.clone()));
        let table = overrides.table.lock().unwrap();
        assert_eq!(table[&a].server, a);
        assert_eq!(table[&b].server, a);
        assert_eq!(table[&a].epoch, table[&b].epoch);
        assert!(table[&a].epoch.unwrap() > first_epoch);
        assert!(table.values().all(|entry| entry.sidecar.is_none()));
    }

    #[test]
    fn a_demoted_primary_cannot_replace_its_published_successor() {
        let old = ServerId::new("old", 5432);
        let next = ServerId::new("next", 5432);
        assert!(local_destination(&old, Some(&next), &old, true) == LocalRefresh::Current);
        assert!(local_destination(&old, Some(&next), &next, true) == LocalRefresh::Current);
        assert!(local_destination(&old, None, &old, true) == LocalRefresh::Unresolved);
        assert!(local_destination(&old, Some(&next), &old, false) == LocalRefresh::Moved);
    }

    fn backend(host: &str) -> Backend {
        Backend {
            zone: None,
            server: ServerId::new(host, 5432),
            database: "acme".into(),
            user: "acme_app".into(),
            password: pgprox_core::secret::SecretString::new("hunter2"),
            tls: TlsMode::Disabled,
        }
    }

    /// A backend naming a real, already-listening address.
    fn backend_at(addr: std::net::SocketAddr) -> Backend {
        Backend {
            server: ServerId::new("127.0.0.1", addr.port()),
            ..backend("127.0.0.1")
        }
    }

    /// What one `.await` writes to the log.
    ///
    /// Same idea as `run.rs`'s helper of the same name, adapted for an async
    /// callee: `set_default`'s guard lives across the `.await` rather than
    /// wrapping a synchronous call, which is sound because these tests run
    /// on `#[tokio::test]`'s single-threaded flavour and never hop threads
    /// mid-future. `refresh`'s `moved` field is computed and logged but
    /// never stored, so this is the only way a test can observe it.
    async fn logged(f: impl std::future::Future<Output = ()>) -> String {
        use std::sync::Mutex as StdMutex;

        #[derive(Clone)]
        struct Sink(Arc<StdMutex<Vec<u8>>>);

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

        let buffer = Arc::new(StdMutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Sink(Arc::clone(&buffer)))
            .with_ansi(false)
            .finish();

        let guard = tracing::subscriber::set_default(subscriber);
        f.await;
        drop(guard);

        let held = buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        String::from_utf8_lossy(&held).into_owned()
    }

    #[test]
    fn only_a_primary_that_answered_out_of_recovery_has_a_position() {
        // ADR 0036. A failed probe and a demoted primary both clear it: a
        // stale or demoted position would understate every replica's lag.
        let at = std::time::Instant::now();
        let answer = |in_recovery| {
            Ok(Probe {
                transactions: None,
                replayed: Lsn::new(4_096),
                in_recovery,
                started: None,
            })
        };
        assert_eq!(position_of(&answer(false), at), Some((Lsn::new(4_096), at)));
        assert_eq!(position_of(&answer(true), at), None);
        assert_eq!(position_of(&Err("refused".to_owned()), at), None);
    }

    #[tokio::test]
    async fn a_primary_nobody_watches_or_that_never_answered_has_no_position() {
        let gone = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap()
        };
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            None,
        );
        let primary = backend_at(gone);
        assert_eq!(watches.position(&primary.server), None);
        watches.ensure_watched(&primary);
        tokio::time::sleep(POLL_INTERVAL * 2).await;
        assert_eq!(watches.position(&primary.server), None);
    }

    // Both fixtures return `Ok`, unlike a real probe: `handle` takes
    // `Result<Probe, String>` and the failure case is written inline at its
    // one call site instead, so keeping these `Result`-shaped is what lets a
    // reader compare the three fixtures at a glance.
    #[allow(clippy::unnecessary_wraps)]
    fn healthy() -> Result<Probe, String> {
        Ok(Probe {
            transactions: None,
            replayed: Lsn::new(0),
            in_recovery: false,
            started: None,
        })
    }

    #[allow(clippy::unnecessary_wraps)]
    fn demoted_probe() -> Result<Probe, String> {
        Ok(Probe {
            transactions: None,
            replayed: Lsn::new(0),
            in_recovery: true,
            started: None,
        })
    }

    #[test]
    fn a_healthy_primary_invalidates_nothing() {
        let flag = AtomicBool::new(false);
        let invalidation = FakeInvalidation::new();
        handle(
            &ServerId::new("db-1", 5432),
            &healthy(),
            &flag,
            Some(&invalidation),
        );
        assert!(!flag.load(Ordering::Acquire));
        assert_eq!(invalidation.calls(), [] as [pgprox_core::ServerId; 0]);
    }

    #[test]
    fn a_failed_probe_is_inconclusive_rather_than_a_demotion() {
        let flag = AtomicBool::new(false);
        let invalidation = FakeInvalidation::new();
        handle(
            &ServerId::new("db-1", 5432),
            &Err("connection refused".to_owned()),
            &flag,
            Some(&invalidation),
        );
        assert!(
            !flag.load(Ordering::Acquire),
            "a network failure was read as a demotion"
        );
        assert_eq!(invalidation.calls(), [] as [pgprox_core::ServerId; 0]);
    }

    #[test]
    fn a_demoted_primary_flips_the_flag_and_invalidates_it() {
        let flag = AtomicBool::new(false);
        let invalidation = FakeInvalidation::new();
        let server = ServerId::new("db-1", 5432);

        handle(&server, &demoted_probe(), &flag, Some(&invalidation));

        assert!(flag.load(Ordering::Acquire));
        assert_eq!(invalidation.calls(), vec![server]);
    }

    #[test]
    fn a_second_demoted_reading_does_not_invalidate_again() {
        // The edge-trigger. A demoted primary keeps answering `true` on every
        // subsequent poll, and invalidating on each one would mean a demoted
        // primary that stays demoted for an hour asks the sidecar to
        // re-invalidate a cache that is already empty of it 14,400 times.
        let flag = AtomicBool::new(false);
        let invalidation = FakeInvalidation::new();
        let server = ServerId::new("db-1", 5432);

        handle(&server, &demoted_probe(), &flag, Some(&invalidation));
        handle(&server, &demoted_probe(), &flag, Some(&invalidation));
        handle(&server, &demoted_probe(), &flag, Some(&invalidation));

        assert_eq!(
            invalidation.calls().len(),
            1,
            "a primary that stayed demoted was invalidated more than once"
        );
    }

    #[test]
    fn only_the_transition_reports_true() {
        // `poll` asks for a refresh only on a `true` return, so this is the
        // property that keeps a demoted-for-an-hour primary from being asked
        // about 14,400 times: the same reason the invalidation count above is
        // one rather than three, seen at the boundary that decides it.
        let flag = AtomicBool::new(false);
        let server = ServerId::new("db-1", 5432);

        assert!(
            handle(&server, &demoted_probe(), &flag, None),
            "the first demoted reading did not report a transition"
        );
        assert!(
            !handle(&server, &demoted_probe(), &flag, None),
            "a repeat reading reported a transition that did not happen"
        );
        assert!(
            !handle(&server, &healthy(), &flag, None),
            "a healthy reading reported a transition"
        );
    }

    #[tokio::test]
    async fn a_successful_refresh_stores_the_new_primary() {
        let server = ServerId::new("db-1", 5432);
        let fresh = pgprox_core::auth::FakeTopologyRefresh::new().with_topology(
            server.clone(),
            pgprox_core::auth::Topology {
                primary: backend("db-2"),
                replicas: vec![backend("db-2-replica")],
            },
        );
        let overrides = empty_overrides();

        let noisy = logged(refresh(&server, Some(&fresh), &overrides)).await;

        let stored = overrides
            .table
            .lock()
            .unwrap()
            .get(&server)
            .cloned()
            .expect("the successful refresh stored nothing");
        assert_eq!(stored.server, ServerId::new("db-2", 5432));
        assert!(
            noisy.contains("moved=true"),
            "a refresh that changed the primary did not say so: {noisy}"
        );
    }

    #[tokio::test]
    async fn a_refresh_that_confirms_the_same_primary_says_so() {
        // The other side of `moved`: the sidecar can answer a `RefreshTopology`
        // call with the primary a session already has, and that is not a
        // move. Both branches write to the same `overrides` entry either way,
        // so `moved` is the one place this distinction is visible at all.
        let server = ServerId::new("db-1", 5432);
        let fresh = pgprox_core::auth::FakeTopologyRefresh::new().with_topology(
            server.clone(),
            pgprox_core::auth::Topology {
                primary: backend("db-1"),
                replicas: vec![backend("db-1-replica")],
            },
        );
        let overrides = empty_overrides();

        let noisy = logged(refresh(&server, Some(&fresh), &overrides)).await;

        assert!(
            noisy.contains("moved=false"),
            "a refresh confirming the same primary reported a move: {noisy}"
        );
    }

    #[tokio::test]
    async fn a_failed_refresh_stores_nothing() {
        // Best-effort: a session already connected gets no relief in this
        // case, and that is the same outcome as before this existed, not a
        // worse one. Nothing here should make that look like progress.
        let server = ServerId::new("db-1", 5432);
        let fresh = pgprox_core::auth::FakeTopologyRefresh::new();
        fresh.set_unavailable(true);
        let overrides = empty_overrides();

        refresh(&server, Some(&fresh), &overrides).await;

        assert!(overrides.table.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn no_topology_handle_does_nothing_and_does_not_panic() {
        let overrides = empty_overrides();
        refresh(&ServerId::new("db-1", 5432), None, &overrides).await;
        assert!(overrides.table.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn current_backend_is_none_until_something_overrides_it() {
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            None,
        );
        let server = ServerId::new("db-1", 5432);

        assert!(watches.current_backend(&server).is_none());
    }

    #[test]
    fn no_invalidation_handle_still_flips_the_flag() {
        // A node whose resolver is not a caching one, which today is only a
        // test fixture, still gets the visible signal even though nothing
        // acts on it.
        let flag = AtomicBool::new(false);
        handle(&ServerId::new("db-1", 5432), &demoted_probe(), &flag, None);
        assert!(flag.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn asking_where_before_a_resume_moves_sessions_only_if_the_server_moved() {
        // `M113.1`. `RESUME` asks the control plane where a paused server is
        // before releasing anyone. An answer naming another server stores
        // the override at once, without waiting for the old one to fail its
        // probes; one naming the same server changes nothing.
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let old = ServerId::new("db-1", 5432);
        let topology = pgprox_core::auth::FakeTopologyRefresh::new()
            .with_topology(old.clone(), topology_naming("db-2"));
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            Some(Arc::new(topology) as Arc<dyn TopologyRefresh>),
        );
        watches.pause(old.clone());
        assert!(watches.is_paused_here(&old));
        let before = watches.generation();

        assert!(watches.ask_where(&old).await);
        assert_eq!(
            watches.current_backend(&old).map(|b| b.server),
            Some(ServerId::new("db-2", 5432))
        );
        assert!(watches.generation() > before);

        // Asked again, the answer is where sessions already go: nothing new.
        let settled = watches.generation();
        assert!(!watches.ask_where(&old).await);
        assert_eq!(watches.generation(), settled);
    }

    #[tokio::test]
    async fn ensure_watched_is_idempotent() {
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            None,
        );
        let primary = backend("db-1");

        watches.ensure_watched(&primary);
        watches.ensure_watched(&primary);
        watches.ensure_watched(&primary);

        assert_eq!(
            watches.len(),
            1,
            "watching the same primary three times started three loops"
        );
        assert!(!watches.is_demoted(&primary.server));
        // One loop is one standing connection, however many sessions asked.
        assert_eq!(watches.probes_to(&primary.server), 1);
    }

    #[tokio::test]
    async fn a_primary_nobody_watches_has_no_probe_connection_to_count() {
        // `M109.6`. The quota loop subtracts this from a server's allowance,
        // so an answer of one for every server would cost each of them a
        // connection the probe never opened.
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            None,
        );
        assert_eq!(watches.probes_to(&ServerId::new("db-1", 5432)), 0);
        watches.ensure_watched(&backend("db-1"));
        assert_eq!(watches.probes_to(&ServerId::new("db-2", 5432)), 0);
    }

    #[tokio::test]
    async fn a_demoted_primary_is_detected_and_invalidated_within_two_seconds() {
        // The end-to-end claim, proved against a real socket and a real clock
        // rather than the unit-level `handle` above: connect a primary,
        // resolve a grant naming it into a real `CachingResolver`, and prove
        // the entry is gone well inside the two-second budget this module
        // exists to meet.
        //
        // `fakepg::fake_postgres` answers `pg_is_in_recovery()` with `t`
        // unconditionally, which is documented as modelling a replica. Used
        // as a primary here, that is exactly the demoted-primary case, and it
        // demotes from the very first poll rather than partway through, which
        // is what makes the two-second bound the whole of what this measures.
        let primary_addr = crate::fakepg::fake_postgres().await;
        let primary = backend_at(primary_addr);

        let grant = pgprox_core::auth::Grant {
            replica_source: pgprox_core::auth::ReplicaSource::default(),
            shadow: None,
            tenant: pgprox_core::ids::TenantId::new("acme"),
            primary: primary.clone(),
            replicas: Vec::new(),
            pool: pgprox_core::auth::PoolHints::default(),
            ttl: Duration::from_secs(300),
            claims: pgprox_core::auth::ClaimSet::default(),
        };
        // A well-formed header, so the algorithm allowlist lets it through to
        // the fake resolver rather than refusing it before the cache is ever
        // touched.
        let token = format!(
            "{}.{}.{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(r#"{"alg":"RS256","typ":"JWT"}"#),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"sub":"acme"}"#),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("signature"),
        );
        let inner = Arc::new(
            pgprox_core::auth::FakeCredentialResolver::new().with_grant(&token, grant.clone()),
        );
        let caching = pgprox_auth::cache::CachingResolver::new(
            inner,
            Arc::new(pgprox_core::clock::SystemClock) as Arc<dyn pgprox_core::clock::Clock>,
            pgprox_auth::cache::CacheConfig::default(),
        );
        pgprox_core::auth::CredentialResolver::resolve(
            caching.as_ref(),
            pgprox_core::auth::AuthRequest {
                token: pgprox_core::secret::SecretString::new(&token),
                startup_database: "acme".into(),
                startup_user: "acme_app".into(),
                client_addr: "10.0.0.1".parse().unwrap(),
            },
        )
        .await
        .unwrap();
        assert_eq!(caching.len(), 1, "the grant did not populate the cache");

        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            Some(Arc::clone(&caching) as Arc<dyn GrantInvalidation>),
            None,
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        watches.ensure_watched(&primary);

        while tokio::time::Instant::now() < deadline {
            if caching.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert_eq!(
            caching.len(),
            0,
            "the demoted primary's grant was not invalidated within two seconds"
        );
        assert!(watches.is_demoted(&primary.server));
    }

    #[tokio::test]
    async fn an_established_sessions_next_acquire_finds_the_corrected_primary() {
        // The claim ADR 0028 makes for a session that already authenticated:
        // it holds a `Grant` naming the old primary for its whole life, and
        // this proves the one place that matters — `backend_for`, which is
        // what every connection acquire calls — resolves the corrected
        // backend from that same, unmodified `Grant`, with no new grant and
        // no reconnect involved.
        let primary_addr = crate::fakepg::fake_postgres().await;
        let primary = backend_at(primary_addr);
        let new_primary = backend("db-2-after-failover");

        let grant = pgprox_core::auth::Grant {
            replica_source: pgprox_core::auth::ReplicaSource::default(),
            shadow: None,
            tenant: pgprox_core::ids::TenantId::new("acme"),
            primary: primary.clone(),
            replicas: Vec::new(),
            pool: pgprox_core::auth::PoolHints::default(),
            ttl: Duration::from_secs(300),
            claims: pgprox_core::auth::ClaimSet::default(),
        };

        let topology = pgprox_core::auth::FakeTopologyRefresh::new().with_topology(
            primary.server.clone(),
            pgprox_core::auth::Topology {
                primary: new_primary.clone(),
                replicas: vec![],
            },
        );

        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            Some(Arc::new(topology) as Arc<dyn TopologyRefresh>),
        );

        // Before the demotion is even detected, `backend_for` resolves the
        // grant's own primary: nothing has overridden it yet.
        assert_eq!(
            crate::replicas::backend_for(
                &grant,
                pgprox_core::route::RouteTarget::Primary,
                &watches
            )
            .server,
            primary.server
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        watches.ensure_watched(&primary);
        while tokio::time::Instant::now() < deadline {
            if watches.current_backend(&primary.server).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let resolved = crate::replicas::backend_for(
            &grant,
            pgprox_core::route::RouteTarget::Primary,
            &watches,
        );
        assert_eq!(
            resolved.server, new_primary.server,
            "the session's next acquire still resolved the demoted primary"
        );
    }

    #[tokio::test]
    async fn two_primaries_are_watched_independently() {
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            None,
        );

        watches.ensure_watched(&backend("db-1"));
        watches.ensure_watched(&backend("db-2"));

        assert_eq!(watches.len(), 2);
        assert!(!watches.is_empty());
    }

    #[tokio::test]
    async fn a_freshly_built_registry_is_empty_and_says_so_in_its_debug_form() {
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            None,
        );

        assert_eq!(watches.len(), 0);
        assert!(watches.is_empty());
        assert!(
            format!("{watches:?}").contains("watched: 0"),
            "Debug did not report the count it holds"
        );

        watches.ensure_watched(&backend("db-1"));

        assert!(!watches.is_empty());
        assert!(
            format!("{watches:?}").contains("watched: 1"),
            "Debug did not track a watch added after construction"
        );
    }

    // `M111.1`: a primary that vanishes rather than demotes.

    fn suspect_after_threshold() -> Suspicion {
        let mut suspicion = Suspicion::default();
        for _ in 1..SUSPECT_AFTER {
            assert_eq!(suspicion.on_probe(false), Suspected::Nothing);
        }
        assert_eq!(suspicion.on_probe(false), Suspected::Refresh);
        suspicion
    }

    #[test]
    fn failed_probes_under_the_threshold_change_nothing() {
        let mut suspicion = Suspicion::default();
        for _ in 1..SUSPECT_AFTER {
            assert_eq!(suspicion.on_probe(false), Suspected::Nothing);
            assert!(!suspicion.is_suspect());
        }
        // One that answers resets the run, so a blip every few polls never
        // adds up to a suspicion.
        assert_eq!(suspicion.on_probe(true), Suspected::Nothing);
        for _ in 1..SUSPECT_AFTER {
            assert_eq!(suspicion.on_probe(false), Suspected::Nothing);
        }
        assert!(!suspicion.is_suspect());
    }

    #[test]
    fn the_threshold_asks_once_then_backs_off_doubling_to_a_cap() {
        let mut suspicion = suspect_after_threshold();
        assert!(suspicion.is_suspect());

        // Count the polls between successive refreshes.
        let mut gaps = Vec::new();
        let mut since = 0;
        while gaps.len() < 8 {
            since += 1;
            if suspicion.on_probe(false) == Suspected::Refresh {
                gaps.push(since);
                since = 0;
            }
        }
        assert_eq!(
            gaps,
            vec![4, 8, 16, 32, 64, 120, 120, 120],
            "first wait is REFRESH_BACKOFF_FIRST, each doubles, capped"
        );
        assert_eq!(REFRESH_BACKOFF_FIRST, 4);
    }

    #[test]
    fn a_probe_that_timed_out_is_as_much_silence_as_the_time_it_took() {
        // `M113.2`: one probe cut off at PROBE_TIMEOUT is longer without an
        // answer than SUSPECT_AFTER quick refusals, so it is a suspicion.
        const { assert!(TIMED_OUT_POLLS >= SUSPECT_AFTER) };
        let mut suspicion = Suspicion::default();
        assert_eq!(
            suspicion.on_probe_spanning(false, TIMED_OUT_POLLS),
            Suspected::Refresh
        );
        assert!(suspicion.is_suspect());
        // The backoff runs down in polls too: REFRESH_BACKOFF_FIRST is four,
        // so the next timed-out probe, eight polls later, asks again.
        assert_eq!(
            suspicion.on_probe_spanning(false, TIMED_OUT_POLLS),
            Suspected::Refresh
        );
        // And quick refusals still need SUSPECT_AFTER of them.
        let mut quick = Suspicion::default();
        assert_eq!(quick.on_probe_spanning(false, 1), Suspected::Nothing);
        assert_eq!(quick.on_probe_spanning(true, 1), Suspected::Nothing);
    }

    #[test]
    fn an_answer_after_a_suspicion_clears_it_and_starts_over() {
        let mut suspicion = suspect_after_threshold();
        assert_eq!(suspicion.on_probe(true), Suspected::Cleared);
        assert!(!suspicion.is_suspect());
        assert_eq!(suspicion.on_probe(true), Suspected::Nothing);
        // The next suspicion asks at the threshold again, not on the old
        // backoff.
        let _ = suspect_after_threshold();
    }

    fn topology_naming(host: &str) -> pgprox_core::auth::Topology {
        pgprox_core::auth::Topology {
            primary: backend(host),
            replicas: Vec::new(),
        }
    }

    #[test]
    fn a_different_postmaster_at_the_same_address_ends_what_reached_the_old_one() {
        // `M114.3`. The first answer only learns; the same postmaster again
        // moves the mark and ends nothing; a different one ends the
        // connections opened before the old one's last answer; an answer
        // that does not say leaves everything as it was.
        let mut identity = Identity::default();
        assert_eq!(identity.on_answer(Some(1), 3), None);
        assert_eq!(identity.on_answer(Some(1), 7), None);
        assert_eq!(identity.on_answer(None, 9), None);
        assert_eq!(identity.on_answer(Some(2), 12), Some(7));
        assert_eq!(identity.on_answer(Some(2), 15), None);
        assert_eq!(identity.on_answer(Some(1), 20), Some(15), "and back again");
    }

    #[tokio::test]
    async fn a_suspect_primary_the_control_plane_replaced_has_its_connections_ended() {
        // `M114.1`. A read blocked on the old primary returns at once when
        // the refresh moves it, rather than after `TCP_USER_TIMEOUT`; and
        // only a refresh that may sever does, which `ask_where` grants only
        // to a suspect server.
        use pgprox_session::connect::Upstream as _;
        use tokio::io::AsyncReadExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let dialer = TcpUpstream::new(tls);
        let old = backend_at(addr);
        let server = old.server.clone();
        let fresh = pgprox_core::auth::FakeTopologyRefresh::new()
            .with_topology(server.clone(), topology_naming("db-2"));

        // Not allowed to sever: the connection stays.
        let mut kept = dialer.dial(&old).await.unwrap();
        let overrides = empty_overrides();
        assert!(refresh_if_moved(&server, Some(&fresh), None, &overrides).await);
        let mut byte = [0_u8; 1];
        assert!(
            tokio::time::timeout(Duration::from_millis(200), kept.read(&mut byte))
                .await
                .is_err(),
            "a move that was not allowed to sever ended a connection"
        );

        // Allowed: the blocked read ends.
        let overrides = Overrides {
            severing: Some(dialer.clone()),
            ..empty_overrides()
        };
        let reading = tokio::spawn(async move { kept.read(&mut byte).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(refresh_if_moved(&server, Some(&fresh), None, &overrides).await);
        let read = tokio::time::timeout(Duration::from_secs(2), reading)
            .await
            .expect("a read on the replaced primary still waits")
            .unwrap();
        assert!(matches!(read, Ok(0) | Err(_)), "read {read:?}");
        accepted.abort();
    }

    #[tokio::test]
    async fn a_suspect_refresh_naming_the_same_server_moves_nobody() {
        let server = ServerId::new("db-1", 5432);
        let fresh = pgprox_core::auth::FakeTopologyRefresh::new()
            .with_topology(server.clone(), topology_naming("db-1"));
        let invalidation = FakeInvalidation::new();
        let overrides = empty_overrides();

        let moved = refresh_if_moved(&server, Some(&fresh), Some(&invalidation), &overrides).await;

        assert!(!moved);
        assert!(
            overrides.table.lock().unwrap().is_empty(),
            "stored an override that changed nothing"
        );
        assert!(
            invalidation.calls().is_empty(),
            "dropped grants for a primary that did not move"
        );
        assert_eq!(fresh.call_count(), 1);
    }

    #[tokio::test]
    async fn a_suspect_refresh_naming_another_server_moves_sessions_and_drops_grants() {
        let server = ServerId::new("db-1", 5432);
        let fresh = pgprox_core::auth::FakeTopologyRefresh::new()
            .with_topology(server.clone(), topology_naming("db-2"));
        let invalidation = FakeInvalidation::new();
        let overrides = empty_overrides();

        let moved = refresh_if_moved(&server, Some(&fresh), Some(&invalidation), &overrides).await;

        assert!(moved);
        assert_eq!(
            overrides
                .table
                .lock()
                .unwrap()
                .get(&server)
                .map(|b| b.server.clone()),
            Some(ServerId::new("db-2", 5432))
        );
        assert_eq!(invalidation.calls(), vec![server.clone()]);
        assert_eq!(
            overrides.generation.epoch.load(Ordering::Acquire),
            1,
            "a stored override did not bump the generation sessions watch"
        );

        // Asked again while still suspect, the same answer is now the server
        // in use, so nothing is dropped twice.
        let again = refresh_if_moved(&server, Some(&fresh), Some(&invalidation), &overrides).await;
        assert!(!again);
        assert_eq!(invalidation.calls().len(), 1);
        assert_eq!(overrides.generation.epoch.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn a_suspect_refresh_that_fails_or_cannot_ask_moves_nobody() {
        let server = ServerId::new("db-1", 5432);
        let fresh = pgprox_core::auth::FakeTopologyRefresh::new()
            .with_topology(server.clone(), topology_naming("db-2"));
        fresh.set_unavailable(true);
        let invalidation = FakeInvalidation::new();
        let overrides = empty_overrides();

        let noisy = logged(async {
            assert!(
                !refresh_if_moved(&server, Some(&fresh), Some(&invalidation), &overrides).await
            );
        })
        .await;
        assert!(noisy.contains("asking again later"), "{noisy}");
        assert!(!refresh_if_moved(&server, None, Some(&invalidation), &overrides).await);
        assert!(overrides.table.lock().unwrap().is_empty());
        assert!(invalidation.calls().is_empty());
    }

    #[test]
    fn current_backend_follows_a_replacement_that_was_itself_replaced() {
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            None,
        );
        let at = |host: &str| {
            watches
                .current_backend(&ServerId::new(host, 5432))
                .map(|b| b.server)
        };
        let named = |host: &str| Some(ServerId::new(host, 5432));
        let overrides = Overrides {
            table: Arc::clone(&watches.overrides),
            generation: Arc::clone(&watches.generation),
            severing: None,
            local: None,
            follower: Follower::default(),
        };

        // db-1 fails over to db-2, and db-2 in turn to db-3.
        overrides.store(ServerId::new("db-1", 5432), backend("db-2"));
        overrides.store(ServerId::new("db-2", 5432), backend("db-3"));
        assert_eq!(at("db-1"), named("db-3"));
        assert_eq!(at("db-2"), named("db-3"));
        assert_eq!(at("db-3"), None);
    }

    #[test]
    fn a_pause_holds_here_or_from_a_peer_and_resume_lifts_only_its_own() {
        // `M111.7`.
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            None,
        );
        let (a, b) = (ServerId::new("db-a", 5432), ServerId::new("db-b", 5432));
        assert!(!watches.is_paused(&a));

        watches.pause(a.clone());
        watches.pause(a.clone());
        assert!(watches.is_paused(&a));
        assert!(!watches.is_paused(&b));
        assert_eq!(
            watches.local_pauses(),
            vec![a.clone()],
            "a second pause is the same pause"
        );

        watches.set_peer_pauses(vec![b.clone()]);
        assert!(watches.is_paused(&b));
        assert!(!watches.resume(&b), "a peer's pause is lifted on that peer");
        assert!(watches.is_paused(&b));
        assert!(watches.resume(&a));
        assert!(!watches.is_paused(&a));
        watches.set_peer_pauses(Vec::new());
        assert!(!watches.is_paused(&b));
    }

    #[test]
    fn a_failover_a_failback_and_a_second_failover_all_land() {
        // Found in review. With entries chained hop by hop, `a -> b` then
        // `b -> a` made a cycle, and a second move of `a` to `b` compared equal
        // to the stale `a -> b` and was dropped: sessions stayed on a dead host.
        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            None,
        );
        let at = |host: &str| {
            watches
                .current_backend(&ServerId::new(host, 5432))
                .map(|b| b.server)
        };
        let overrides = Overrides {
            table: Arc::clone(&watches.overrides),
            generation: Arc::clone(&watches.generation),
            severing: None,
            local: None,
            follower: Follower::default(),
        };
        let (a, b) = (ServerId::new("db-a", 5432), ServerId::new("db-b", 5432));

        overrides.store(a.clone(), backend("db-b"));
        assert_eq!(at("db-a"), Some(b.clone()));
        // Failback: db-b is demoted and the control plane names db-a again.
        overrides.store(b.clone(), backend("db-a"));
        assert_eq!(at("db-a"), None, "a grant naming db-a goes to db-a");
        assert_eq!(at("db-b"), Some(a.clone()));
        // db-a fails again and the control plane names db-b.
        let before = watches.generation();
        overrides.store(a.clone(), backend("db-b"));
        assert_eq!(at("db-a"), Some(b.clone()));
        assert_eq!(at("db-b"), None);
        assert_ne!(watches.generation(), before);
        assert!(
            watches
                .overrides
                .lock()
                .unwrap()
                .iter()
                .all(|(key, to)| *key != to.server),
            "an entry names itself"
        );
    }

    #[tokio::test]
    async fn a_vanished_primary_is_suspected_and_sessions_moved_within_three_seconds() {
        // A port nothing listens on: every probe fails with a refusal, which
        // is the vanished host with the reset the kernel sends for it.
        let gone = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap()
        };
        let primary = backend_at(gone);
        let fresh = Arc::new(
            pgprox_core::auth::FakeTopologyRefresh::new()
                .with_topology(primary.server.clone(), topology_naming("db-new")),
        );
        let invalidation = Arc::new(FakeInvalidation::new());

        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            Some(Arc::clone(&invalidation) as Arc<dyn GrantInvalidation>),
            Some(Arc::clone(&fresh) as Arc<dyn TopologyRefresh>),
        );
        watches.ensure_watched(&primary);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline
            && watches.current_backend(&primary.server).is_none()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert_eq!(
            watches.current_backend(&primary.server).map(|b| b.server),
            Some(ServerId::new("db-new", 5432)),
            "a primary that stopped answering was not moved within three seconds"
        );
        assert!(watches.is_suspect(&primary.server));
        assert!(
            !watches.is_demoted(&primary.server),
            "a vanished primary is not a demoted one"
        );
        assert_eq!(invalidation.calls(), vec![primary.server.clone()]);
    }

    #[tokio::test]
    async fn a_vanished_primary_with_no_resolver_answer_follows_its_promoted_replica() {
        // ADR 0043. Nothing names a new primary, and discovery found one
        // replica that now says it is primary on a later timeline: sessions
        // go there with their own credentials.
        let gone = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap()
        };
        let replica = crate::fakepg::fake_postgres().await;
        crate::fakepg::set_promoted(replica, "f", Some("00000003"));
        let primary = backend_at(gone);
        let promoted = ServerId::new("127.0.0.1", replica.port());
        let (discovery, _upstream, _clock, shutdown) = crate::discovery::tests::discovery_with(
            pgprox_core::config::DiscoveredTlsName::Primary,
            None,
        );
        discovery.seed(&primary, std::slice::from_ref(&promoted), 2);

        let tls = pgprox_tls::client_config(tokio_rustls::rustls::RootCertStore::empty()).unwrap();
        let watches = PrimaryWatches::new(
            TcpUpstream::new(tls),
            Shutdown::new(),
            BufferSlab::new(pgprox_core::buf::DEFAULT_BUFFER_SIZE, 8),
            None,
            None,
        );
        watches.follow_with(Arc::new(discovery));
        let before = watches.generation();
        watches.ensure_watched(&primary);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && watches.followed(&primary.server).is_none()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(watches.followed(&primary.server), Some(promoted.clone()));
        assert!(watches.generation() > before, "sessions were not told");
        let goes_to = watches.replacing(&primary).unwrap();
        assert_eq!(goes_to.server, promoted);
        assert_eq!(goes_to.user, primary.user, "the grant's own login");
        assert_eq!(goes_to.database, primary.database);
        assert!(
            watches.current_backend(&primary.server).is_none(),
            "no sidecar answer was stored"
        );
        assert_eq!(watches.current_server(&primary.server), Some(promoted));
        shutdown.fire();
    }

    #[test]
    fn a_resolver_answer_replaces_a_followed_promotion() {
        let overrides = empty_overrides();
        let old = ServerId::new("db-1", 5432);
        overrides.store_replacement(
            old.clone(),
            Replacement {
                server: ServerId::new("10.0.0.2", 5432),
                sidecar: None,
                epoch: None,
                followed: true,
            },
        );
        {
            let table = overrides.table.lock().unwrap();
            assert!(table[&old].followed);
            assert_eq!(table[&old].epoch, None, "no fresh credentials asked for");
        }
        overrides.store(old.clone(), backend("db-3"));
        let table = overrides.table.lock().unwrap();
        assert!(!table[&old].followed);
        assert_eq!(table[&old].server, ServerId::new("db-3", 5432));
    }

    #[tokio::test]
    async fn without_discovery_nothing_is_followed() {
        let overrides = empty_overrides();
        assert!(!follow(&ServerId::new("db-1", 5432), &overrides).await);
        assert!(overrides.table.lock().unwrap().is_empty());
    }

    fn followed_to(server: &str) -> Replacement {
        Replacement {
            server: ServerId::new(server, 5432),
            sidecar: None,
            epoch: None,
            followed: true,
        }
    }

    #[tokio::test]
    async fn a_resolver_still_naming_the_gone_primary_does_not_undo_a_follow() {
        // Found in review: the stale answer was taken as a move back.
        let server = ServerId::new("db-1", 5432);
        let fresh = pgprox_core::auth::FakeTopologyRefresh::new()
            .with_topology(server.clone(), topology_naming("db-1"));
        let overrides = empty_overrides();
        overrides.store_replacement(server.clone(), followed_to("db-2"));

        assert!(!refresh_if_moved(&server, Some(&fresh), None, &overrides).await);
        // The old primary back as a standby: the demotion refresh too.
        refresh(&server, Some(&fresh), &overrides).await;
        assert_eq!(
            overrides.table.lock().unwrap()[&server].server,
            ServerId::new("db-2", 5432)
        );

        // A third server is an answer that stands.
        let elsewhere = pgprox_core::auth::FakeTopologyRefresh::new()
            .with_topology(server.clone(), topology_naming("db-3"));
        assert!(refresh_if_moved(&server, Some(&elsewhere), None, &overrides).await);
        assert!(!overrides.followed(&server));
    }

    #[test]
    fn a_followed_primary_answering_as_primary_again_gets_its_sessions_back() {
        let overrides = empty_overrides();
        let server = ServerId::new("db-1", 5432);
        overrides.unfollow(&server);
        assert_eq!(overrides.generation.epoch.load(Ordering::Acquire), 0);

        overrides.store_replacement(server.clone(), followed_to("db-2"));
        let before = overrides.generation.epoch.load(Ordering::Acquire);
        overrides.unfollow(&server);
        assert!(overrides.table.lock().unwrap().is_empty());
        assert!(overrides.generation.epoch.load(Ordering::Acquire) > before);

        // A resolver's answer is not a follow, and stays.
        overrides.store(server.clone(), backend("db-3"));
        overrides.unfollow(&server);
        assert_eq!(overrides.table.lock().unwrap().len(), 1);
    }

    #[test]
    fn an_entry_the_resolver_gave_a_login_keeps_it_through_a_follow() {
        let overrides = empty_overrides();
        let a = ServerId::new("db-a", 5432);
        let p = ServerId::new("db-p", 5432);
        let mut given = backend("db-p");
        given.user = Arc::from("cluster_login");
        overrides.store(a.clone(), given);
        overrides.store_replacement(p, followed_to("db-r"));
        let table = overrides.table.lock().unwrap();
        let entry = &table[&a];
        assert_eq!(entry.server, ServerId::new("db-r", 5432));
        assert!(!entry.followed);
        let sidecar = entry.sidecar.as_ref().unwrap();
        assert_eq!(sidecar.server, entry.server);
        assert_eq!(&*sidecar.user, "cluster_login");
    }

    #[tokio::test]
    async fn a_follow_never_replaces_a_resolver_answer() {
        let replica = crate::fakepg::fake_postgres().await;
        crate::fakepg::set_promoted(replica, "f", Some("00000003"));
        let primary = backend("db-1");
        let promoted = ServerId::new("127.0.0.1", replica.port());
        let (discovery, _upstream, _clock, shutdown) = crate::discovery::tests::discovery_with(
            pgprox_core::config::DiscoveredTlsName::Primary,
            None,
        );
        discovery.seed(&primary, std::slice::from_ref(&promoted), 2);
        let overrides = empty_overrides();
        let _ = overrides.follower.set(Arc::new(discovery));

        overrides.store(primary.server.clone(), backend("db-3"));
        assert!(!follow(&primary.server, &overrides).await);
        assert_eq!(
            overrides.table.lock().unwrap()[&primary.server].server,
            ServerId::new("db-3", 5432)
        );

        // With nothing stored it follows, once.
        overrides.table.lock().unwrap().clear();
        assert!(follow(&primary.server, &overrides).await);
        assert!(!follow(&primary.server, &overrides).await, "already there");
        shutdown.fire();
    }
}
