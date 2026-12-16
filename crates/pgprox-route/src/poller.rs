//! Keeping [`Replicas`] up to date.
//!
//! # Where the I/O is
//!
//! Behind [`ReplicaProbe`]. Asking a replica how far it has replayed means
//! running `pg_last_wal_replay_lsn()` and `pg_is_in_recovery()` on it, which
//! needs a connection this crate has no business owning. The trait keeps the
//! question here and the socket in the composition root, and lets every rule
//! below be tested against a probe that fails, lies or hangs on demand.
//!
//! # The router never waits for this
//!
//! Polling happens on its own schedule and writes into shared state. The route
//! decision reads that state with no await and no I/O, because it is taken once
//! per transaction on every connection and a route decision that could block
//! would make every replica's latency everyone's latency.
//!
//! # Failure is information
//!
//! A probe that fails clears the replica's reading rather than leaving the last
//! one in place. A replica that has stopped answering has an unknown position,
//! and its last known one is the most misleading thing available. Silence is
//! handled the same way by the freshness window in [`Replicas`], so a poller
//! that dies entirely takes every replica out of service rather than freezing
//! the fleet's view at the moment it stopped.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use pgprox_core::clock::Clock;
use pgprox_core::ids::Lsn;
use pgprox_core::route::ReplicaState;

use crate::replica::{ReplicaConfig, Replicas};

/// A probe must finish within one production polling interval.
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// What a replica reported about itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Probe {
    /// How far it has replayed, from `pg_last_wal_replay_lsn()`; or, on a
    /// server not in recovery, how far it has written, from
    /// `pg_current_wal_lsn()`, which is what a primary's watch reads.
    pub replayed: Lsn,
    /// Whether it is still a replica, from `pg_is_in_recovery()`.
    pub in_recovery: bool,
    /// Which postmaster answered, as a digest of `pg_postmaster_start_time()`:
    /// it changes when the server restarts, or when a different server
    /// answers at the same address, as after a virtual IP or a DNS name
    /// moves. `None` when the server did not say. `M114.3`.
    pub started: Option<u64>,
    /// How many transactions it has committed and rolled back since its
    /// statistics were last reset, summed over every database, when the probe
    /// was asked to read it. Every node reads the same counter on the same
    /// server, so its rate is the whole fleet's load on that server, which
    /// is what keeping reads in a zone weighs. ADR 0043.
    pub transactions: Option<u64>,
}

/// Asks a replica where it has got to.
#[async_trait::async_trait]
pub trait ReplicaProbe: Send + Sync + fmt::Debug {
    /// Probes the replica at `index` in the grant's replica list.
    ///
    /// # Errors
    ///
    /// Fails when the replica is unreachable, refuses, or does not answer in
    /// time. The caller treats every failure the same way, so the error type is
    /// only for the operator.
    async fn probe(&self, index: usize) -> Result<Probe, String>;
}

/// Shared replica state, written by the poller and read by the router.
#[derive(Debug)]
pub struct ReplicaWatch {
    replicas: Mutex<Replicas>,
    clock: Arc<dyn Clock>,
}

impl ReplicaWatch {
    /// A watch over `count` replicas, none of them polled yet.
    #[must_use]
    pub fn new(count: usize, config: ReplicaConfig, clock: Arc<dyn Clock>) -> Arc<Self> {
        Self::over(Replicas::new(count, config), clock)
    }

    /// A watch over one replica per seed, none of them polled yet. See
    /// [`Replicas::with_seeds`].
    #[must_use]
    pub fn with_seeds(seeds: Vec<u64>, config: ReplicaConfig, clock: Arc<dyn Clock>) -> Arc<Self> {
        Self::over(Replicas::with_seeds(seeds, config), clock)
    }

    /// A watch over a tracker built elsewhere, such as one that knows which
    /// replicas are in the node's zone. See [`Replicas::with_near`].
    #[must_use]
    pub fn over(replicas: Replicas, clock: Arc<dyn Clock>) -> Arc<Self> {
        Arc::new(Self {
            replicas: Mutex::new(replicas),
            clock,
        })
    }

    /// How many replicas are watched.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether there are no replicas.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// The current state of every replica, for the router.
    ///
    /// Takes the lock and releases it. Never held across an await, and never
    /// held while the router is deciding.
    #[must_use]
    pub fn states(&self) -> Vec<ReplicaState> {
        let now = self.clock.now();
        self.lock().states(now)
    }

    /// Runs `f` against the tracker without copying it.
    ///
    /// How a router reads the watch. The lock is held for the call, so `f` must
    /// not await and must not be slow; deciding a route is neither.
    pub fn with_replicas<T>(&self, f: impl FnOnce(&Replicas) -> T) -> T {
        f(&self.lock())
    }

    /// A copy of the tracker, for a caller that wants a fixed view rather than
    /// one that can move between statements.
    ///
    /// Copies. [`Self::with_replicas`] is the one to reach for on the route
    /// decision's hot path.
    #[must_use]
    pub fn snapshot(&self) -> Replicas {
        self.lock().clone()
    }

    /// Records where the primary's WAL stands, as its own watch read it, or
    /// [`None`] when it could not. See [`Replicas::observe_primary`].
    pub fn observe_primary(&self, position: Option<(Lsn, Instant)>) {
        self.lock().observe_primary(position);
    }

    /// Lag behind a known primary position, for `pgprox_replica_lag_bytes`.
    #[must_use]
    pub fn lag_behind(&self, index: usize, primary: Lsn) -> Option<u64> {
        let now = self.clock.now();
        self.lock().lag_behind(index, primary, now)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Replicas> {
        self.replicas.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records one probe result, and how long it took when it answered.
    fn record(&self, index: usize, result: Option<Probe>, started: Instant, at: Instant) {
        let mut replicas = self.lock();
        match result {
            Some(probe) => {
                replicas.observe(index, probe.replayed, probe.in_recovery, at);
                replicas.observe_sample(
                    index,
                    at.saturating_duration_since(started),
                    probe.transactions.map(|count| (count, at)),
                );
            }
            // Cleared rather than left in place: a replica that has stopped
            // answering has an unknown position, and its last known one is the
            // most misleading thing available.
            None => replicas.observe_failure(index),
        }
    }

    /// Probes every replica once and records the answers.
    ///
    /// Concurrently, because one unreachable replica must not delay the
    /// readings for the healthy ones. A replica that hangs until its connect
    /// timeout would otherwise stall the whole round, and at a freshness window
    /// of a second that takes every replica out of service, turning one sick
    /// replica into no replicas at all.
    ///
    /// Each worker publishes and timestamps its own result as soon as it
    /// finishes. A timeout clears that replica's reading. Dropping the round
    /// cancels the probes that are still pending.
    ///
    /// Returns how many replicas answered.
    pub async fn poll_once<P>(self: &Arc<Self>, probe: &Arc<P>) -> usize
    where
        P: ReplicaProbe + 'static,
    {
        let mut probes = tokio::task::JoinSet::new();
        for index in 0..self.len() {
            let probe = Arc::clone(probe);
            let watch = Arc::clone(self);
            probes.spawn(async move {
                let started = watch.clock.now();
                let result = tokio::time::timeout(PROBE_TIMEOUT, probe.probe(index))
                    .await
                    .ok()
                    .and_then(Result::ok);
                watch.record(index, result, started, watch.clock.now());
                result.is_some()
            });
        }

        let mut answered = 0;
        while let Some(result) = probes.join_next().await {
            answered += usize::from(result.unwrap_or(false));
        }
        answered
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use pgprox_core::clock::FakeClock;
    use pgprox_core::route::{RouteCtx, RouteTarget, StmtClass, decide};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    /// A probe that answers from a script and counts calls.
    #[derive(Debug)]
    struct FakeProbe {
        /// Per replica: replayed LSN, or `None` to fail.
        answers: Mutex<Vec<Option<(u64, bool)>>>,
        calls: AtomicU32,
    }

    impl FakeProbe {
        fn new(answers: Vec<Option<(u64, bool)>>) -> Self {
            Self {
                answers: Mutex::new(answers),
                calls: AtomicU32::new(0),
            }
        }

        fn set(&self, index: usize, answer: Option<(u64, bool)>) {
            self.answers.lock().unwrap()[index] = answer;
        }

        fn calls(&self) -> u32 {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl ReplicaProbe for FakeProbe {
        async fn probe(&self, index: usize) -> Result<Probe, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.answers.lock().unwrap().get(index).copied().flatten() {
                Some((replayed, in_recovery)) => Ok(Probe {
                    transactions: None,
                    replayed: Lsn::new(replayed),
                    in_recovery,
                    started: None,
                }),
                None => Err("unreachable".to_owned()),
            }
        }
    }

    fn watch(count: usize) -> (Arc<ReplicaWatch>, FakeClock) {
        let clock = FakeClock::new();
        let watch = ReplicaWatch::new(count, ReplicaConfig::default(), Arc::new(clock.clone()));
        (watch, clock)
    }

    fn read_only(watermark: Option<Lsn>) -> RouteCtx {
        RouteCtx {
            class: StmtClass::ReadOnly,
            watermark,
            ..RouteCtx::default()
        }
    }

    #[tokio::test]
    async fn a_poll_records_what_each_replica_reported() {
        let (watch, _clock) = watch(2);
        let probe = Arc::new(FakeProbe::new(vec![Some((500, true)), Some((400, true))]));

        assert_eq!(watch.poll_once(&probe).await, 2);
        let states = watch.states();
        assert!(states[0].healthy);
        assert_eq!(states[0].replayed, Lsn::new(500));
        assert_eq!(states[1].replayed, Lsn::new(400));
    }

    #[tokio::test]
    async fn every_replica_is_probed_once_per_round() {
        let (watch, _clock) = watch(3);
        let probe = Arc::new(FakeProbe::new(vec![Some((1, true)); 3]));

        watch.poll_once(&probe).await;
        assert_eq!(probe.calls(), 3);
        watch.poll_once(&probe).await;
        assert_eq!(probe.calls(), 6);
    }

    #[tokio::test]
    async fn a_failing_replica_does_not_stop_the_others_being_read() {
        // One unreachable replica must not cost the healthy ones their
        // readings, which is why the round probes concurrently rather than in
        // sequence.
        let (watch, _clock) = watch(3);
        let probe = Arc::new(FakeProbe::new(vec![
            Some((500, true)),
            None,
            Some((600, true)),
        ]));

        assert_eq!(watch.poll_once(&probe).await, 2);
        let states = watch.states();
        assert!(states[0].healthy);
        assert!(!states[1].healthy);
        assert!(states[2].healthy);
    }

    #[derive(Debug)]
    struct HungFirst;

    #[async_trait::async_trait]
    impl ReplicaProbe for HungFirst {
        async fn probe(&self, index: usize) -> Result<Probe, String> {
            if index == 0 {
                return std::future::pending().await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            Ok(Probe {
                transactions: None,
                replayed: Lsn::new(if index == 1 { 600 } else { 599 }),
                in_recovery: true,
                started: None,
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_first_replica_does_not_hold_back_later_readings() {
        let (watch, _clock) = watch(64);
        let initial = Arc::new(FakeProbe::new(vec![Some((550, true)), None]));
        watch.poll_once(&initial).await;

        let round = tokio::spawn({
            let watch = Arc::clone(&watch);
            async move { watch.poll_once(&Arc::new(HungFirst)).await }
        });
        let visible = tokio::time::timeout(Duration::from_millis(20), async {
            while !watch.states().iter().skip(1).all(|state| state.healthy) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        assert!(
            visible.await.is_ok(),
            "a healthy result waited for replica zero"
        );
        assert!(
            !round.is_finished(),
            "the hung probe did not get its deadline"
        );
        assert_eq!(
            decide(&read_only(Some(Lsn::new(600))), &watch.states()),
            RouteTarget::Replica(1),
        );
        assert_eq!(
            decide(&read_only(Some(Lsn::new(601))), &watch.states()),
            RouteTarget::Primary,
        );

        let answered = tokio::time::timeout(Duration::from_millis(500), round).await;
        assert!(
            matches!(answered, Ok(Ok(63))),
            "unexpected poll result {answered:?}"
        );
        let states = watch.states();
        assert!(!states[0].healthy, "the timed-out reading was retained");
        assert!(states[1].healthy);
    }

    #[tokio::test]
    async fn a_failed_probe_clears_the_reading_rather_than_keeping_it() {
        // Once a replica stops answering its last known position is the most
        // misleading thing available.
        let (watch, _clock) = watch(1);
        let probe = Arc::new(FakeProbe::new(vec![Some((500, true))]));
        watch.poll_once(&probe).await;
        assert!(watch.states()[0].healthy);

        probe.set(0, None);
        watch.poll_once(&probe).await;
        assert!(!watch.states()[0].healthy);
        assert_eq!(
            watch.states()[0].replayed,
            Lsn::new(0),
            "a failed probe left a stale position behind"
        );
    }

    #[tokio::test]
    async fn a_promoted_replica_stops_taking_reads() {
        let (watch, _clock) = watch(1);
        let probe = Arc::new(FakeProbe::new(vec![Some((500, true))]));
        watch.poll_once(&probe).await;
        assert!(watch.states()[0].healthy);

        // pg_is_in_recovery() goes false: it is a primary now.
        probe.set(0, Some((500, false)));
        watch.poll_once(&probe).await;
        assert!(
            !watch.states()[0].healthy,
            "a promoted replica kept serving reads"
        );
    }

    #[tokio::test]
    async fn a_poller_that_stops_takes_the_replicas_out_of_service() {
        // Rather than freezing the fleet's view at the moment it died, which
        // would keep routing reads at a position nobody is confirming.
        let config = ReplicaConfig::default();
        let (watch, clock) = watch(1);
        let probe = Arc::new(FakeProbe::new(vec![Some((500, true))]));
        watch.poll_once(&probe).await;
        assert!(watch.states()[0].healthy);

        clock.advance(config.freshness + Duration::from_millis(1));
        assert!(
            !watch.states()[0].healthy,
            "a dead poller left its last readings serving traffic"
        );
    }

    #[tokio::test]
    async fn the_router_reads_the_watch_without_waiting() {
        // The whole point of the split. A route decision is taken once per
        // transaction on every connection, and one that could block would make
        // every replica's latency everyone's latency.
        let (watch, _clock) = watch(1);
        let probe = Arc::new(FakeProbe::new(vec![Some((500, true))]));
        watch.poll_once(&probe).await;

        assert_eq!(
            decide(&read_only(Some(Lsn::new(500))), &watch.states()),
            RouteTarget::Replica(0)
        );
        assert_eq!(
            decide(&read_only(Some(Lsn::new(501))), &watch.states()),
            RouteTarget::Primary,
            "a session read from a replica behind its own write"
        );
    }

    #[test]
    fn a_watch_passes_the_primary_s_position_to_the_ceiling() {
        let clock = FakeClock::new();
        let config = ReplicaConfig {
            max_lag: Some(100),
            ..ReplicaConfig::default()
        };
        let watch = ReplicaWatch::new(1, config, Arc::new(clock.clone()));
        let now = clock.now();
        watch.record(
            0,
            Some(Probe {
                transactions: None,
                replayed: Lsn::new(1_000),
                in_recovery: true,
                started: None,
            }),
            now,
            now,
        );
        assert!(!watch.states()[0].healthy, "no primary position yet");
        watch.observe_primary(Some((Lsn::new(1_100), now)));
        assert!(watch.states()[0].healthy);
        watch.observe_primary(Some((Lsn::new(1_101), now)));
        assert!(!watch.states()[0].healthy, "one byte past the ceiling");
    }

    #[tokio::test]
    async fn a_watch_with_no_replicas_polls_nothing() {
        // Built first, because the binding below shadows the helper that makes
        // one. And asserted at all because nothing did until `M10.6`:
        // `is_empty` returning true unconditionally survived every test here,
        // and it is what decides whether a grant's replicas are polled.
        let (populated, _) = watch(2);
        assert!(!populated.is_empty());

        let (watch, _clock) = watch(0);
        let probe = Arc::new(FakeProbe::new(Vec::new()));

        assert!(watch.is_empty());
        assert_eq!(watch.poll_once(&probe).await, 0);
        assert_eq!(probe.calls(), 0);
        assert_eq!(watch.states(), [] as [pgprox_core::ReplicaState; 0]);
    }

    #[tokio::test]
    async fn a_snapshot_routes_against_a_fixed_view() {
        // For a caller that wants every statement of a transaction judged
        // against the same readings rather than a moving target.
        let (watch, _clock) = watch(1);
        let probe = Arc::new(FakeProbe::new(vec![Some((500, true))]));
        watch.poll_once(&probe).await;

        let snapshot = watch.snapshot();
        assert_eq!(watch.len(), 1);

        probe.set(0, None);
        watch.poll_once(&probe).await;
        assert!(!watch.states()[0].healthy, "the live view did not move");
        assert!(
            snapshot.state(0, Instant::now()).healthy,
            "the snapshot moved under its holder"
        );
    }

    #[tokio::test]
    async fn lag_is_reported_from_the_watch() {
        let (watch, _clock) = watch(2);
        let probe = Arc::new(FakeProbe::new(vec![Some((900, true)), None]));
        watch.poll_once(&probe).await;

        assert_eq!(watch.lag_behind(0, Lsn::new(1_000)), Some(100));
        assert_eq!(
            watch.lag_behind(1, Lsn::new(1_000)),
            None,
            "lag was invented for a replica that never answered"
        );
    }

    #[test]
    fn a_watch_built_with_seeds_keeps_them() {
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let watch = ReplicaWatch::with_seeds(vec![3, 4, 5], ReplicaConfig::default(), clock);
        assert_eq!(watch.len(), 3);
        assert_eq!(watch.with_replicas(|replicas| replicas.seed(2)), 5);
    }
}
