//! How far each replica has replayed, and how far each session needs it to.
//!
//! # Read-your-writes
//!
//! A session that has written records an LSN floor. A replica may serve that
//! session only once it has replayed at least that far. Without the floor, a
//! client writes a row, reads it back from a replica that has not caught up
//! yet, and sees its own write missing. That is the failure this whole module
//! exists to prevent, and it is worse than the latency it was meant to save.
//!
//! # Why the router never awaits
//!
//! A background poller asks each replica for `pg_last_wal_replay_lsn()` and
//! `pg_is_in_recovery()` every few hundred milliseconds and writes the answers
//! here. The router reads them with no lock held across an await and no I/O of
//! its own, because the route decision is a declared hot path taken once per
//! transaction on every connection.
//!
//! The I/O lives in the caller. This module is the state it writes into and the
//! rules for reading it, which is what makes both testable without a socket.
//!
//! # Staleness of the staleness data
//!
//! A poll result is itself out of date the moment it is taken, so a replica
//! that has not been heard from recently is treated as ineligible rather than
//! as last seen. Trusting an old reading is how a replica that fell over
//! quietly keeps serving reads.
//!
//! # A ceiling on lag
//!
//! The watermark covers a session's own writes and nothing else, so a session
//! that has never written accepts a replica however far behind it is. With
//! [`ReplicaConfig::max_lag`] set, a replica more than that many WAL bytes
//! behind the primary is ineligible for every session. The primary's position
//! comes from the probe the primary's own watch already runs, recorded here
//! with [`Replicas::observe_primary`]. When it is unknown or stale, no replica
//! can be shown to be inside the ceiling, so none is eligible: reads go to the
//! primary, the same direction every other unknown in this module resolves.
//! ADR 0036.
//!
//! # Zones: a preference, never a rule
//!
//! A node may say which zone it is in, and a replica may say which it is in.
//! A replica in the node's own zone ranks ahead of the others, through
//! [`pgprox_core::route::ReplicaState::rank`], so reads stay in the zone while
//! a replica there can take them and go to another zone when none can. The
//! zone never widens eligibility: everything above still decides which
//! replicas may serve a read, and the zone only orders them.
//!
//! "Can take them" has a third meaning beside healthy and caught up: not
//! much busier than a replica elsewhere. Each poll's round trip is timed, and
//! a replica that answers its probe far slower than the best replica in
//! another zone, past an absolute floor, is taken to be overloaded. The node
//! then moves a share of its reads away, a step at a time each poll, and
//! moves it back a smaller step at a time once the replica recovers. Spilling
//! a share rather than everything is what stops every node flipping all of
//! its reads between zones together. The round trip is used because every
//! node measures the same replica, so it reflects the load of the whole fleet
//! where this node's own connection counts would reflect only its own.
//! ADR 0043.

use std::time::{Duration, Instant};

use pgprox_core::ids::Lsn;
use pgprox_core::route::{ReadSpread, ReplicaState};

/// How stale a poll result may be before its replica stops being eligible.
#[derive(Clone, Copy, Debug)]
pub struct ReplicaConfig {
    /// How long a poll result stays usable.
    ///
    /// Should be a small multiple of the poll interval, so a single missed poll
    /// does not take a replica out of service but a stopped poller does.
    pub freshness: Duration,
    /// How many WAL bytes behind the primary a replica may be and still serve
    /// reads, or [`None`] for no ceiling, which is the default.
    ///
    /// Measured from two polls up to one interval apart, so the figure is off
    /// by up to a poll's worth of the primary's write rate either way. The
    /// ceiling is meant for "this replica is minutes behind", not for
    /// distinguishing a few kilobytes.
    pub max_lag: Option<u64>,
    /// How reads are spread across the replicas that may serve them. Round
    /// robin by default. ADR 0042.
    pub spread: ReadSpread,
    /// How a replica in the node's own zone hands reads to the others when it
    /// is much slower than they are. ADR 0043.
    pub spill: SpillConfig,
}

/// When reads leave the node's own zone for another, and how fast they move.
///
/// Two triggers, either of which moves a share of reads away:
///
/// - **Skew.** The zone's replica commits transactions faster than the
///   average replica by more than [`Self::skew`] percent. Every node reads
///   the same counter on the same replica, so this is the whole fleet's
///   load, and it fires before a queue forms rather than after.
/// - **Overload.** Its probe answers [`Self::ratio`] times slower than the
///   best replica elsewhere, past [`Self::floor`]. Catches what a count of
///   transactions cannot: a replica that is smaller, or running heavier
///   queries, than the others.
///
/// Constants rather than settings for now: the defaults are what the
/// simulation in ADR 0043 settled on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpillConfig {
    /// How many percent above the average replica's transaction rate the
    /// zone's own may run before reads spill.
    pub skew: u32,
    /// Transactions per second under which skew is ignored: a replica doing
    /// almost nothing is not worth a cross-zone hop however lopsided.
    pub min_rate: u32,
    /// A smoothed probe round trip under this never counts as overloaded.
    pub floor: Duration,
    /// How many times slower than the best replica in another zone the zone's
    /// own replica must answer to count as overloaded.
    pub ratio: u32,
    /// Percentage points of reads moved away per poll while overloaded.
    pub step_out: u8,
    /// Percentage points moved back per poll once neither trigger is near.
    pub step_back: u8,
}

impl Default for SpillConfig {
    fn default() -> Self {
        Self {
            skew: 25,
            min_rate: 100,
            floor: Duration::from_millis(5),
            ratio: 3,
            step_out: 5,
            step_back: 2,
        }
    }
}

impl Default for ReplicaConfig {
    fn default() -> Self {
        // Four times the 250ms poll interval in ADR 0009: three consecutive
        // missed polls before a replica is set aside.
        Self {
            freshness: Duration::from_secs(1),
            max_lag: None,
            spread: ReadSpread::RoundRobin,
            spill: SpillConfig::default(),
        }
    }
}

/// The last thing a poller learned about one replica.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Observation {
    replayed: Lsn,
    /// Whether it answered and is still in recovery.
    ///
    /// A replica that has been promoted is no longer a replica: it is a second
    /// primary, and sending reads to it is how a split brain starts serving
    /// two versions of the truth.
    in_recovery: bool,
    at: Instant,
}

/// What every replica has replayed, as the poller last saw it.
///
/// Positions are fixed: index `n` here is index `n` in the grant's replica
/// list, which is what [`pgprox_core::route::RouteTarget::Replica`] names. A
/// replica never polled yet occupies its slot as unhealthy rather than being
/// absent, so the indices cannot shift under a caller.
#[derive(Clone, Debug)]
pub struct Replicas {
    config: ReplicaConfig,
    observations: Vec<Option<Observation>>,
    /// Each replica's [`pgprox_core::route::stable_hash`] identity, for
    /// [`pgprox_core::route::ReadSpread::ByDatabase`]. Slot `n` is replica `n`.
    seeds: Vec<u64>,
    /// The primary's WAL position as its own watch last read it, and when.
    primary: Option<(Lsn, Instant)>,
    /// Whether each replica is in the node's own zone. Empty, or all false,
    /// is no preference. ADR 0043.
    near: Vec<bool>,
    /// Each replica's probe round trip, smoothed, in microseconds. [`None`]
    /// until it first answers, and again once it fails.
    rtt: Vec<Option<u32>>,
    /// Each replica's transaction counter as last read, and when.
    counted: Vec<Option<(u64, Instant)>>,
    /// Each replica's transactions per second, smoothed.
    rate: Vec<Option<u32>>,
    /// The percentage of reads that prefer another zone's replicas to the
    /// node's own, because the node's own are overloaded.
    spill: u8,
}

impl Replicas {
    /// Tracking for `count` replicas, none of them yet polled.
    #[must_use]
    ///
    /// Each replica's identity is its position. [`Self::with_seeds`] gives
    /// them the identities that keep a database on the same replica when the
    /// list changes.
    pub fn new(count: usize, config: ReplicaConfig) -> Self {
        let seeds = (0..count)
            .map(|index| pgprox_core::route::stable_hash(&(index as u64).to_le_bytes()))
            .collect();
        Self::with_seeds(seeds, config)
    }

    /// Tracking for one replica per seed, none of them yet polled.
    ///
    /// A seed is the [`pgprox_core::route::stable_hash`] of what identifies the
    /// replica across nodes and across topology changes, which is its
    /// address. ADR 0042.
    #[must_use]
    pub fn with_seeds(seeds: Vec<u64>, config: ReplicaConfig) -> Self {
        Self {
            config,
            observations: vec![None; seeds.len()],
            rtt: vec![None; seeds.len()],
            counted: vec![None; seeds.len()],
            rate: vec![None; seeds.len()],
            near: Vec::new(),
            seeds,
            primary: None,
            spill: 0,
        }
    }

    /// Marks which replicas are in the node's own zone: slot `n` of `near` is
    /// replica `n`. Those rank ahead of the rest. A list of the wrong length
    /// is ignored, leaving no preference, rather than ranking the wrong
    /// servers. ADR 0043.
    #[must_use]
    pub fn with_near(mut self, near: Vec<bool>) -> Self {
        if near.len() == self.observations.len() && near.iter().any(|&n| n) {
            self.near = near;
        }
        self
    }

    /// Whether any replica is in the node's own zone, which is the only case
    /// where zones change anything.
    #[must_use]
    pub fn prefers_zone(&self) -> bool {
        !self.near.is_empty()
    }

    /// The percentage of reads currently sent past the node's own zone
    /// because its replicas are overloaded.
    #[must_use]
    pub const fn spilling(&self) -> u8 {
        self.spill
    }

    /// How reads are spread across these replicas.
    #[must_use]
    pub const fn spread(&self) -> ReadSpread {
        self.config.spread
    }

    /// Replica `index`'s identity for rendezvous hashing, or 0 past the end.
    #[must_use]
    pub fn seed(&self, index: usize) -> u64 {
        self.seeds.get(index).copied().unwrap_or(0)
    }

    /// Records where the primary's WAL stands, or [`None`] when its watch
    /// could not read it.
    ///
    /// `None` clears the reading rather than keeping the last one, for the
    /// reason [`Self::observe_failure`] gives: a stale primary position makes
    /// every replica look less behind than it is.
    pub fn observe_primary(&mut self, position: Option<(Lsn, Instant)>) {
        self.primary = position;
    }

    /// How many replicas are tracked.
    #[must_use]
    pub fn len(&self) -> usize {
        self.observations.len()
    }

    /// Whether there are no replicas at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.observations.is_empty()
    }

    /// Records a poll result.
    ///
    /// Out-of-range indices are ignored rather than panicking: the replica list
    /// comes from a grant and can change under a poller mid-flight, and a
    /// racing poll must not take the process down.
    pub fn observe(&mut self, index: usize, replayed: Lsn, in_recovery: bool, at: Instant) {
        if let Some(slot) = self.observations.get_mut(index) {
            *slot = Some(Observation {
                replayed,
                in_recovery,
                at,
            });
        }
    }

    /// Records how long a successful probe of replica `index` took, with no
    /// transaction count. See [`Self::observe_sample`].
    pub fn observe_rtt(&mut self, index: usize, rtt: Duration) {
        self.observe_sample(index, rtt, None);
    }

    /// Records what a successful probe of replica `index` measured besides
    /// its position: how long it took, and, when the probe reads it, the
    /// replica's count of committed and rolled-back transactions at `at`.
    /// Then moves the zone's spill share, if that replica is in the zone.
    ///
    /// Both are smoothed, so one odd poll moves little.
    pub fn observe_sample(&mut self, index: usize, rtt: Duration, load: Option<(u64, Instant)>) {
        let sample = u32::try_from(rtt.as_micros()).unwrap_or(u32::MAX);
        let Some(slot) = self.rtt.get_mut(index) else {
            return;
        };
        *slot = Some(slot.map_or(sample, |smoothed| toward(smoothed, sample, 4)));
        if let Some((count, at)) = load {
            self.count(index, count, at);
        }
        if self.near.get(index).copied().unwrap_or(false) {
            self.steer();
        }
    }

    /// Turns a transaction counter reading into a rate.
    fn count(&mut self, index: usize, count: u64, at: Instant) {
        let previous = self
            .counted
            .get_mut(index)
            .and_then(|slot| slot.replace((count, at)));
        let Some((before, then)) = previous else {
            return;
        };
        let elapsed = at.saturating_duration_since(then).as_micros();
        // A counter that went backwards is a restarted replica, and a
        // reading with no time between is no rate at all.
        if count < before || elapsed == 0 {
            return;
        }
        let per_second = u128::from(count - before) * 1_000_000 / elapsed;
        let sample = u32::try_from(per_second).unwrap_or(u32::MAX);
        if let Some(slot) = self.rate.get_mut(index) {
            *slot = Some(slot.map_or(sample, |smoothed| toward(smoothed, sample, 2)));
        }
    }

    /// One step of the spill share. See [`SpillConfig`].
    fn steer(&mut self) {
        let spill = self.config.spill;
        let polled = |index: &usize| self.observations[*index].is_some();
        let indices = || (0..self.near.len()).filter(polled);
        let near = |index: &usize| self.near[*index];

        // Skew, from the transaction rates.
        let mean = |values: &mut dyn Iterator<Item = u32>| {
            let (sum, count) = values.fold((0_u64, 0_u64), |(sum, count), value| {
                (sum + u64::from(value), count + 1)
            });
            (count > 0).then(|| sum / count)
        };
        let own_rate = mean(&mut indices().filter(near).filter_map(|i| self.rate[i]));
        let all_rate = mean(&mut indices().filter_map(|i| self.rate[i]));
        let elsewhere = indices().any(|i| !self.near[i]);
        let (skewed, settled) = match (own_rate, all_rate) {
            (Some(own), Some(all)) if elsewhere && own >= u64::from(spill.min_rate) => {
                let line = all * u64::from(100 + spill.skew) / 100;
                let calm = all * u64::from(100 + spill.skew / 2) / 100;
                // The share of the zone's own load over the line, which is
                // about the share every node in the zone moving at once must
                // send away. Half of it per poll, so nodes that all see the
                // same numbers do not all overshoot together.
                let over = own.saturating_sub(line) * 100 / own.max(1) / 2;
                (u8::try_from(over).unwrap_or(100), own <= calm)
            }
            _ => (0, true),
        };

        // Overload, from the probe round trips.
        let best = |want: bool| {
            indices()
                .filter(|&i| self.near[i] == want)
                .filter_map(|i| self.rtt[i])
                .min()
        };
        let floor = u32::try_from(spill.floor.as_micros()).unwrap_or(u32::MAX);
        let (overloaded, quiet) = match (best(true), best(false)) {
            (Some(own), Some(other)) => {
                let line = floor.max(other.saturating_mul(spill.ratio));
                (own > line, own < line / 2)
            }
            _ => (false, true),
        };
        // Slow, but taking less than the replicas it would spill to: the
        // load came from another zone's spill, or it is slow for some other
        // reason, and sending reads to the busier replicas would only start
        // two zones trading load back and forth.
        let others_rate = mean(
            &mut indices()
                .filter(|i| !self.near[*i])
                .filter_map(|i| self.rate[i]),
        );
        let overloaded = overloaded
            && match (own_rate, others_rate) {
                (Some(own), Some(others)) => own >= others,
                _ => true,
            };

        if !elsewhere {
            // Nowhere to spill to: reads go where rank and eligibility send
            // them, and the share drains back.
            self.spill = self.spill.saturating_sub(spill.step_back);
        } else if skewed > 0 || overloaded {
            let step = if overloaded { spill.step_out } else { 0 };
            self.spill = self.spill.saturating_add(step.max(skewed).max(1)).min(100);
        } else if settled && quiet {
            self.spill = self.spill.saturating_sub(spill.step_back);
        }
    }

    /// Records that a replica did not answer.
    ///
    /// Clears the reading rather than keeping the old one. A replica that has
    /// stopped answering has an unknown position, and the last known one is the
    /// most misleading thing available.
    pub fn observe_failure(&mut self, index: usize) {
        if let Some(slot) = self.observations.get_mut(index) {
            *slot = None;
        }
        if let Some(slot) = self.rtt.get_mut(index) {
            *slot = None;
        }
        if let Some(slot) = self.rate.get_mut(index) {
            *slot = None;
        }
        if let Some(slot) = self.counted.get_mut(index) {
            *slot = None;
        }
    }

    /// The state of every replica, in the order the router expects.
    ///
    /// Anything unpolled, stale, promoted or failed reports as unhealthy, so a
    /// caller cannot accidentally treat missing data as a healthy replica at
    /// LSN zero.
    ///
    /// Allocates. On the route decision, which is a declared hot path taken per
    /// statement for autocommit workloads, use [`Self::fill_states`] with a
    /// buffer the caller keeps.
    #[must_use]
    pub fn states(&self, now: Instant) -> Vec<ReplicaState> {
        let mut out = Vec::with_capacity(self.observations.len());
        self.fill_states(&mut out, now);
        out
    }

    /// Writes the state of every replica into `out`, replacing its contents.
    ///
    /// The allocation-free form. A router holding one buffer for the life of a
    /// session pays for it once rather than once per statement, which is what
    /// the hot-path budget for the route decision is about.
    pub fn fill_states(&self, out: &mut Vec<ReplicaState>, now: Instant) {
        self.fill_states_for(out, now, 0);
    }

    /// [`Self::fill_states`] for one read, ranked for the node's zone.
    ///
    /// `key` decides whether this read is among the share spilling past the
    /// zone while its replicas are overloaded: a read whose key falls in the
    /// share prefers the other zones' replicas, and every other read prefers
    /// the zone's own. A database's hash keeps a database on one side, which
    /// is what spreading by database wants; anything that varies per read
    /// spreads the share evenly. Unused when no replica is in the zone.
    pub fn fill_states_for(&self, out: &mut Vec<ReplicaState>, now: Instant, key: u32) {
        out.clear();
        out.extend((0..self.observations.len()).map(|index| self.state(index, now)));
        if self.near.is_empty() {
            return;
        }
        let spilled = self.spill > 0 && spill_bucket(key) < self.spill;
        for (state, &near) in out.iter_mut().zip(&self.near) {
            state.rank = u8::from(near == spilled);
        }
    }

    /// The state of one replica.
    #[must_use]
    pub fn state(&self, index: usize, now: Instant) -> ReplicaState {
        let unhealthy = ReplicaState {
            replayed: Lsn::new(0),
            healthy: false,
            rank: 0,
        };

        let Some(Some(observation)) = self.observations.get(index) else {
            return unhealthy;
        };
        if !observation.in_recovery {
            // Promoted, so no longer a replica.
            return unhealthy;
        }
        // `saturating_duration_since` because a reading stamped in the future
        // is fresh, not impossibly old.
        if now.saturating_duration_since(observation.at) > self.config.freshness {
            return unhealthy;
        }
        if let Some(ceiling) = self.config.max_lag
            && self
                .lag_behind_primary(observation.replayed, now)
                .is_none_or(|lag| lag > ceiling)
        {
            // Too far behind, or the primary's position is unknown and so is
            // whether it is too far behind.
            return unhealthy;
        }

        ReplicaState {
            replayed: observation.replayed,
            healthy: true,
            rank: 0,
        }
    }

    /// How far `replayed` is behind the primary's last fresh reading.
    fn lag_behind_primary(&self, replayed: Lsn, now: Instant) -> Option<u64> {
        let (primary, at) = self.primary?;
        (now.saturating_duration_since(at) <= self.config.freshness)
            .then(|| primary.get().saturating_sub(replayed.get()))
    }

    /// How far behind the furthest-ahead replica a replica is, for
    /// `pgprox_replica_lag_bytes`.
    ///
    /// [`None`] when either end is unknown, since a lag figure invented from
    /// missing data would read as healthy.
    #[must_use]
    pub fn lag_behind(&self, index: usize, primary: Lsn, now: Instant) -> Option<u64> {
        let state = self.state(index, now);
        state
            .healthy
            .then(|| primary.get().saturating_sub(state.replayed.get()))
    }
}

/// `weight - 1` parts `smoothed` to one part `sample`.
fn toward(smoothed: u32, sample: u32, weight: i64) -> u32 {
    let step = (i64::from(sample) - i64::from(smoothed)) / weight;
    u32::try_from(i64::from(smoothed) + step).unwrap_or(smoothed)
}

/// Which of 100 buckets `key` falls in, evenly for keys that are close
/// together, such as consecutive counters.
fn spill_bucket(key: u32) -> u8 {
    let mixed = u64::from(key).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32;
    // `mixed` < 2^32, so the product fits and the quotient is under 100.
    #[allow(clippy::cast_possible_truncation)]
    {
        ((mixed * 100) >> 32) as u8
    }
}

/// A session's read-your-writes floor.
///
/// Only ever moves forward. A watermark that went backwards would let a session
/// read from a replica it had already outrun, which is the bug this type exists
/// to make impossible rather than merely unlikely.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Watermark(Option<Lsn>);

impl Watermark {
    /// A session that has not written.
    #[must_use]
    pub const fn new() -> Self {
        Self(None)
    }

    /// The floor, or [`None`] if the session has never written.
    #[must_use]
    pub const fn get(self) -> Option<Lsn> {
        self.0
    }

    /// Whether this session has written at all.
    #[must_use]
    pub const fn is_set(self) -> bool {
        self.0.is_some()
    }

    /// Records the LSN a write committed at.
    ///
    /// Monotonic. An out-of-order or replayed report cannot lower the floor,
    /// which matters because the commit LSN arrives on a separate round trip
    /// and nothing guarantees the order two of them are processed in.
    pub fn advance(&mut self, lsn: Lsn) {
        self.0 = Some(match self.0 {
            Some(current) if current >= lsn => current,
            _ => lsn,
        });
    }

    /// Clears the floor, as ending a session does.
    ///
    /// Not called at the end of a transaction: the whole point is that it
    /// outlives one, so a session's later reads still see its earlier writes.
    pub const fn reset(&mut self) {
        self.0 = None;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use pgprox_core::route::{RouteCtx, RouteTarget, StmtClass, decide};

    fn config() -> ReplicaConfig {
        ReplicaConfig::default()
    }

    fn read_only(watermark: Option<Lsn>) -> RouteCtx {
        RouteCtx {
            class: StmtClass::ReadOnly,
            watermark,
            ..RouteCtx::default()
        }
    }

    #[test]
    fn an_unpolled_replica_is_unhealthy_rather_than_at_zero() {
        // The dangerous default. A replica reported healthy at LSN 0 would
        // serve every session that has never written.
        let replicas = Replicas::new(2, config());
        let now = Instant::now();
        assert_eq!(replicas.len(), 2);
        assert!(!replicas.is_empty());
        for state in replicas.states(now) {
            assert!(!state.healthy, "an unpolled replica reported healthy");
        }
        assert_eq!(
            decide(&read_only(None), &replicas.states(now)),
            RouteTarget::Primary
        );
    }

    #[test]
    fn no_replicas_at_all_is_not_an_error() {
        let replicas = Replicas::new(0, config());
        assert!(replicas.is_empty());
        assert_eq!(
            replicas.states(Instant::now()),
            [] as [pgprox_core::ReplicaState; 0]
        );
    }

    #[test]
    fn a_freshly_polled_replica_in_recovery_is_healthy() {
        let now = Instant::now();
        let mut replicas = Replicas::new(1, config());
        replicas.observe(0, Lsn::new(500), true, now);

        let state = replicas.state(0, now);
        assert!(state.healthy);
        assert_eq!(state.replayed, Lsn::new(500));
    }

    #[test]
    fn a_stale_reading_stops_being_trusted() {
        // A poll result is out of date the moment it is taken. Trusting an old
        // one is how a replica that fell over quietly keeps serving reads.
        let config = config();
        let start = Instant::now();
        let mut replicas = Replicas::new(1, config);
        replicas.observe(0, Lsn::new(500), true, start);

        assert!(replicas.state(0, start + config.freshness).healthy);
        assert!(
            !replicas
                .state(0, start + config.freshness + Duration::from_millis(1))
                .healthy,
            "a stale reading was still trusted"
        );
    }

    #[test]
    fn a_promoted_replica_stops_being_a_replica() {
        // It is a second primary now. Sending reads to it is how a split brain
        // starts serving two versions of the truth.
        let now = Instant::now();
        let mut replicas = Replicas::new(1, config());
        replicas.observe(0, Lsn::new(9_999), false, now);
        assert!(
            !replicas.state(0, now).healthy,
            "a promoted replica still took reads"
        );
    }

    #[test]
    fn a_failed_poll_clears_the_reading_rather_than_keeping_it() {
        // The last known position is the most misleading thing available once
        // a replica stops answering.
        let now = Instant::now();
        let mut replicas = Replicas::new(1, config());
        replicas.observe(0, Lsn::new(500), true, now);
        assert!(replicas.state(0, now).healthy);

        replicas.observe_failure(0);
        assert!(!replicas.state(0, now).healthy);
        assert_eq!(replicas.state(0, now).replayed, Lsn::new(0));
    }

    #[test]
    fn an_out_of_range_index_is_ignored_rather_than_panicking() {
        // The replica list comes from a grant and can change under a poller
        // mid-flight. A racing poll must not take the process down.
        let now = Instant::now();
        let mut replicas = Replicas::new(1, config());
        replicas.observe(5, Lsn::new(500), true, now);
        replicas.observe_failure(5);
        assert_eq!(replicas.len(), 1);
        assert!(!replicas.state(5, now).healthy);
    }

    #[test]
    fn positions_do_not_shift_when_a_replica_is_unhealthy() {
        // Index n here is index n in the grant's replica list, which is what
        // RouteTarget::Replica names. Compacting the list would silently
        // redirect reads to a different server.
        let now = Instant::now();
        let mut replicas = Replicas::new(3, config());
        replicas.observe(2, Lsn::new(500), true, now);

        let states = replicas.states(now);
        assert_eq!(states.len(), 3);
        assert!(!states[0].healthy);
        assert!(!states[1].healthy);
        assert!(states[2].healthy);
        assert_eq!(
            decide(&read_only(None), &states),
            RouteTarget::Replica(2),
            "the healthy replica was found at the wrong index"
        );
    }

    #[test]
    fn a_replica_behind_the_watermark_is_never_chosen() {
        // The property this module exists for. A session reads its own write
        // back, or it reads from the primary; it never reads a version of the
        // world from before its own commit.
        let now = Instant::now();
        let mut replicas = Replicas::new(1, config());
        let mut watermark = Watermark::new();
        watermark.advance(Lsn::new(500));

        replicas.observe(0, Lsn::new(499), true, now);
        assert_eq!(
            decide(&read_only(watermark.get()), &replicas.states(now)),
            RouteTarget::Primary,
            "a session read from a replica behind its own write"
        );

        replicas.observe(0, Lsn::new(500), true, now);
        assert_eq!(
            decide(&read_only(watermark.get()), &replicas.states(now)),
            RouteTarget::Replica(0),
            "a caught-up replica was refused"
        );
    }

    #[test]
    fn a_session_that_has_never_written_accepts_any_healthy_replica() {
        let now = Instant::now();
        let mut replicas = Replicas::new(1, config());
        replicas.observe(0, Lsn::new(0), true, now);

        let watermark = Watermark::new();
        assert!(!watermark.is_set());
        assert_eq!(watermark.get(), None);
        assert_eq!(
            decide(&read_only(watermark.get()), &replicas.states(now)),
            RouteTarget::Replica(0)
        );
    }

    #[test]
    fn a_watermark_only_moves_forward() {
        // The commit LSN arrives on a separate round trip and nothing
        // guarantees the order two of them are processed in. A watermark that
        // went backwards would let a session read from a replica it had
        // already outrun.
        let mut watermark = Watermark::new();
        watermark.advance(Lsn::new(500));
        watermark.advance(Lsn::new(400));
        assert_eq!(watermark.get(), Some(Lsn::new(500)), "the floor dropped");

        watermark.advance(Lsn::new(500));
        assert_eq!(watermark.get(), Some(Lsn::new(500)));

        watermark.advance(Lsn::new(600));
        assert_eq!(watermark.get(), Some(Lsn::new(600)));
    }

    #[test]
    fn a_watermark_outlives_a_transaction_and_ends_with_the_session() {
        // Clearing it per transaction would break read-your-writes for
        // everything after the transaction that wrote.
        let mut watermark = Watermark::new();
        watermark.advance(Lsn::new(500));
        assert!(watermark.is_set());

        watermark.reset();
        assert!(!watermark.is_set());
        assert_eq!(Watermark::default(), Watermark::new());
    }

    #[test]
    fn filling_a_buffer_matches_allocating_a_fresh_one() {
        // The allocation-free form is on the route decision's hot path, so it
        // must not be a second implementation that can drift from the first.
        let now = Instant::now();
        let mut replicas = Replicas::new(3, config());
        replicas.observe(0, Lsn::new(500), true, now);
        replicas.observe(2, Lsn::new(700), false, now);

        let mut buffer = vec![
            ReplicaState {
                replayed: Lsn::new(9_999),
                healthy: true,
                rank: 0,
            };
            9
        ];
        replicas.fill_states(&mut buffer, now);
        assert_eq!(
            buffer,
            replicas.states(now),
            "the buffered form disagreed with the allocating one"
        );
        assert_eq!(buffer.len(), 3, "the buffer kept its previous contents");
    }

    #[test]
    fn lag_is_reported_only_when_it_is_known() {
        // A lag figure invented from missing data would read as healthy.
        let now = Instant::now();
        let mut replicas = Replicas::new(2, config());
        replicas.observe(0, Lsn::new(900), true, now);

        assert_eq!(replicas.lag_behind(0, Lsn::new(1_000), now), Some(100));
        assert_eq!(
            replicas.lag_behind(1, Lsn::new(1_000), now),
            None,
            "lag was reported for a replica that has never answered"
        );
        assert_eq!(replicas.lag_behind(9, Lsn::new(1_000), now), None);
    }

    fn capped(max_lag: u64) -> ReplicaConfig {
        ReplicaConfig {
            max_lag: Some(max_lag),
            ..config()
        }
    }

    #[test]
    fn with_no_ceiling_a_replica_far_behind_still_serves_a_session_that_never_wrote() {
        // The default, and the behaviour before ADR 0036.
        let now = Instant::now();
        let mut replicas = Replicas::new(1, config());
        replicas.observe(0, Lsn::new(10), true, now);
        replicas.observe_primary(Some((Lsn::new(1_000_000_000), now)));
        assert!(replicas.state(0, now).healthy);
    }

    #[test]
    fn a_replica_past_the_ceiling_serves_nobody() {
        let now = Instant::now();
        let mut replicas = Replicas::new(3, capped(1_000));
        replicas.observe(0, Lsn::new(9_000), true, now); // 1,000 behind: at the ceiling
        replicas.observe(1, Lsn::new(8_999), true, now); // 1,001 behind: past it
        replicas.observe(2, Lsn::new(10_500), true, now); // ahead of the reading
        replicas.observe_primary(Some((Lsn::new(10_000), now)));

        let states = replicas.states(now);
        assert!(
            states[0].healthy,
            "a replica exactly at the ceiling was refused"
        );
        assert!(
            !states[1].healthy,
            "a replica past the ceiling was admitted"
        );
        assert!(
            states[2].healthy,
            "a replica ahead of a slightly old reading was refused"
        );
        // Not even for a session that has never written, which is who the
        // ceiling is for: the watermark already covers the rest.
        for start in 0..3 {
            assert_ne!(
                pgprox_core::route::decide_from(&read_only(None), &states, start),
                RouteTarget::Replica(1)
            );
        }
    }

    #[test]
    fn with_a_ceiling_an_unknown_primary_position_admits_no_replica() {
        let now = Instant::now();
        let mut replicas = Replicas::new(1, capped(1_000));
        replicas.observe(0, Lsn::new(10_000), true, now);
        assert!(!replicas.state(0, now).healthy, "never read");

        replicas.observe_primary(Some((Lsn::new(10_000), now)));
        assert!(replicas.state(0, now).healthy);

        let later = now + config().freshness + Duration::from_millis(1);
        replicas.observe(0, Lsn::new(10_000), true, later);
        assert!(!replicas.state(0, later).healthy, "a stale primary reading");

        replicas.observe_primary(Some((Lsn::new(10_000), later)));
        assert!(replicas.state(0, later).healthy);
        replicas.observe_primary(None);
        assert!(
            !replicas.state(0, later).healthy,
            "a cleared primary reading"
        );
    }

    #[test]
    fn a_replica_ahead_of_the_primary_reading_reports_no_lag() {
        // The two readings are taken at different moments, so the replica's can
        // legitimately be the newer one. Saturating means that reads as caught
        // up rather than as an enormous negative lag.
        let now = Instant::now();
        let mut replicas = Replicas::new(1, config());
        replicas.observe(0, Lsn::new(1_100), true, now);
        assert_eq!(replicas.lag_behind(0, Lsn::new(1_000), now), Some(0));
    }

    #[test]
    fn a_reading_stamped_in_the_future_is_fresh_rather_than_impossibly_old() {
        let now = Instant::now();
        let mut replicas = Replicas::new(1, config());
        replicas.observe(0, Lsn::new(500), true, now + Duration::from_secs(60));
        assert!(replicas.state(0, now).healthy);
    }

    #[test]
    fn seeds_name_each_replica_and_default_to_its_position() {
        let by_position = Replicas::new(2, config());
        assert_eq!(
            by_position.seed(1),
            pgprox_core::route::stable_hash(&1_u64.to_le_bytes())
        );
        assert_ne!(by_position.seed(0), by_position.seed(1));
        let named = Replicas::with_seeds(vec![7, 9], config());
        assert_eq!((named.len(), named.seed(0), named.seed(1)), (2, 7, 9));
        assert_eq!(named.seed(2), 0, "past the end");
        assert_eq!(named.spread(), ReadSpread::RoundRobin);
    }

    /// Two replicas, 0 in the node's zone and 1 elsewhere, both caught up.
    fn zoned(now: Instant) -> Replicas {
        let mut replicas = Replicas::new(2, config()).with_near(vec![true, false]);
        replicas.observe(0, Lsn::new(100), true, now);
        replicas.observe(1, Lsn::new(100), true, now);
        replicas
    }

    fn ranks(replicas: &Replicas, now: Instant, key: u32) -> Vec<u8> {
        let mut out = Vec::new();
        replicas.fill_states_for(&mut out, now, key);
        out.iter().map(|state| state.rank).collect()
    }

    #[test]
    fn the_node_s_own_zone_ranks_first() {
        let now = Instant::now();
        let replicas = zoned(now);
        assert!(replicas.prefers_zone());
        assert_eq!(ranks(&replicas, now, 7), [0, 1]);
        assert_eq!(
            decide(&read_only(None), &replicas.states(now)),
            RouteTarget::Replica(0)
        );
    }

    #[test]
    fn no_zone_or_a_wrong_length_list_is_no_preference() {
        let now = Instant::now();
        for near in [vec![false, false], vec![true], vec![]] {
            let replicas = Replicas::new(2, config()).with_near(near);
            assert!(!replicas.prefers_zone());
            assert_eq!(ranks(&replicas, now, 7), [0, 0]);
        }
    }

    #[test]
    fn a_zone_s_replica_much_slower_than_another_zone_s_spills_a_share() {
        let now = Instant::now();
        let mut replicas = zoned(now);
        replicas.observe_rtt(1, Duration::from_millis(1));
        replicas.observe_rtt(0, Duration::from_millis(40));
        assert_eq!(replicas.spilling(), 5);
        for _ in 0..20 {
            replicas.observe_rtt(0, Duration::from_millis(40));
        }
        assert_eq!(replicas.spilling(), 100, "the share is capped at all");
        // Every read prefers the other zone, and still falls back to the
        // zone's own when the other cannot serve it.
        assert_eq!(ranks(&replicas, now, 3), [1, 0]);
        replicas.observe_failure(1);
        assert_eq!(
            decide(&read_only(None), &replicas.states(now)),
            RouteTarget::Replica(0)
        );
    }

    #[test]
    fn the_share_comes_back_slower_than_it_went() {
        let now = Instant::now();
        let mut replicas = zoned(now);
        replicas.observe_rtt(1, Duration::from_millis(1));
        for _ in 0..3 {
            replicas.observe(0, Lsn::new(100), true, now);
            replicas.observe_rtt(0, Duration::from_millis(40));
        }
        assert_eq!(replicas.spilling(), 15);
        // Recovered: the smoothing takes a few polls to fall, then the share
        // drains two points a poll.
        let mut polls = 0;
        while replicas.spilling() > 0 {
            replicas.observe_rtt(0, Duration::from_micros(500));
            polls += 1;
            assert!(polls < 100, "the share never drained");
        }
        assert!(polls >= 6, "drained in {polls} polls");
    }

    #[test]
    fn between_the_lines_the_share_holds() {
        // Over half the line and under it: neither overloaded nor clearly
        // recovered, so nothing moves. That band is the hysteresis.
        let now = Instant::now();
        let mut replicas = zoned(now);
        replicas.observe_rtt(1, Duration::from_millis(1));
        replicas.observe_rtt(0, Duration::from_millis(40));
        assert_eq!(replicas.spilling(), 5);
        let mut held = zoned(now);
        held.spill = 10;
        held.observe_rtt(1, Duration::from_millis(1));
        held.observe_rtt(0, Duration::from_millis(4));
        assert_eq!(held.spilling(), 10);
    }

    #[test]
    fn slow_everywhere_is_not_skew() {
        // Both zones answer slowly: the zone's own is not worse than the
        // ratio, so reads stay home rather than adding cross-zone hops to a
        // fleet that is simply busy.
        let now = Instant::now();
        let mut replicas = zoned(now);
        replicas.observe_rtt(1, Duration::from_millis(30));
        for _ in 0..10 {
            replicas.observe_rtt(0, Duration::from_millis(60));
        }
        assert_eq!(replicas.spilling(), 0);
    }

    #[test]
    fn under_the_floor_nothing_spills() {
        let now = Instant::now();
        let mut replicas = zoned(now);
        replicas.observe_rtt(1, Duration::from_micros(100));
        for _ in 0..10 {
            replicas.observe_rtt(0, Duration::from_millis(4));
        }
        assert_eq!(replicas.spilling(), 0);
    }

    #[test]
    fn with_nowhere_to_go_the_share_drains() {
        let now = Instant::now();
        let mut replicas = zoned(now);
        replicas.observe_rtt(1, Duration::from_millis(1));
        replicas.observe_rtt(0, Duration::from_millis(40));
        replicas.observe_rtt(0, Duration::from_millis(40));
        assert_eq!(replicas.spilling(), 10);
        replicas.observe_failure(1);
        replicas.observe_rtt(0, Duration::from_millis(40));
        assert_eq!(replicas.spilling(), 8);
        // A probe of a replica outside the zone does not steer, and an index
        // past the end is ignored.
        replicas.observe_rtt(1, Duration::from_millis(1));
        replicas.observe_rtt(9, Duration::from_millis(1));
        assert_eq!(replicas.spilling(), 8);
    }

    #[test]
    fn the_spill_share_splits_keys_evenly() {
        let now = Instant::now();
        let mut replicas = zoned(now);
        replicas.spill = 30;
        let spilled = (0..10_000_u32)
            .filter(|&key| ranks(&replicas, now, key) == [1, 0])
            .count();
        assert!((2_800..=3_200).contains(&spilled), "{spilled} of 10,000");
        let buckets: std::collections::HashSet<u8> = (0..1_000).map(spill_bucket).collect();
        assert_eq!(buckets.len(), 100);
        assert!(buckets.iter().all(|&bucket| bucket < 100));
    }

    #[test]
    fn spill_defaults_are_stated() {
        let spill = SpillConfig::default();
        assert_eq!(spill.floor, Duration::from_millis(5));
        assert_eq!((spill.ratio, spill.step_out, spill.step_back), (3, 5, 2));
        assert_eq!((spill.skew, spill.min_rate), (25, 100));
    }

    /// Feeds one poll of transaction counts: replica `i` has committed
    /// `per_second[i]` more transactions than a second before. The zone's
    /// replica is polled last, so the step sees every rate.
    fn poll_rates(
        replicas: &mut Replicas,
        at: &mut Instant,
        totals: &mut [u64],
        per_second: &[u64],
    ) {
        *at += Duration::from_secs(1);
        let order = (0..totals.len())
            .filter(|&i| !replicas.near[i])
            .chain((0..totals.len()).filter(|&i| replicas.near[i]));
        for index in order.collect::<Vec<_>>() {
            totals[index] += per_second[index];
            replicas.observe_sample(index, Duration::from_millis(1), Some((totals[index], *at)));
        }
    }

    #[test]
    fn a_counter_becomes_a_smoothed_rate() {
        let now = Instant::now();
        let mut replicas = zoned(now);
        replicas.observe_sample(1, Duration::from_millis(1), Some((1_000, now)));
        assert_eq!(replicas.rate[1], None, "one reading is no rate");
        replicas.observe_sample(
            1,
            Duration::from_millis(1),
            Some((1_400, now + Duration::from_secs(2))),
        );
        assert_eq!(replicas.rate[1], Some(200));
        replicas.observe_sample(
            1,
            Duration::from_millis(1),
            Some((2_000, now + Duration::from_secs(3))),
        );
        assert_eq!(replicas.rate[1], Some(400), "halfway toward 600");
        // A counter that went back is a restart, and no time is no rate:
        // neither moves the rate, and the next reading counts from them.
        replicas.observe_sample(
            1,
            Duration::from_millis(1),
            Some((10, now + Duration::from_secs(4))),
        );
        replicas.observe_sample(
            1,
            Duration::from_millis(1),
            Some((20, now + Duration::from_secs(4))),
        );
        assert_eq!(replicas.rate[1], Some(400));
        replicas.observe_failure(1);
        assert_eq!((replicas.rate[1], replicas.counted[1]), (None, None));
    }

    #[test]
    fn a_zone_taking_far_more_than_its_share_spills_until_it_is_even() {
        // The whole fleet's reads land 9:1 on the zone's replica. Skew is
        // seen from the counters before any probe slows down, and the share
        // rises until the zone's replica is within the line, then holds.
        let mut at = Instant::now();
        let mut replicas = zoned(at);
        let mut totals = [0_u64; 2];
        let total = 10_000_u64;
        let mut history = Vec::new();
        for _ in 0..60 {
            replicas.observe(0, Lsn::new(100), true, at);
            replicas.observe(1, Lsn::new(100), true, at);
            // What every node in the zone moving the same way would send.
            let moved = total * 9 / 10 * u64::from(replicas.spilling()) / 100;
            let own = total * 9 / 10 - moved;
            poll_rates(&mut replicas, &mut at, &mut totals, &[own, total - own]);
            history.push(replicas.spilling());
        }
        let settled = *history.last().unwrap();
        assert!(
            (25..=50).contains(&settled),
            "settled at {settled}%: {history:?}"
        );
        assert!(
            history[40..]
                .iter()
                .all(|&share| share.abs_diff(settled) <= 6),
            "the share kept swinging: {history:?}"
        );
    }

    #[test]
    fn a_quiet_replica_is_not_skewed() {
        // 90 a second against 10: lopsided, but under the minimum rate.
        let mut at = Instant::now();
        let mut replicas = zoned(at);
        let mut totals = [0_u64; 2];
        for _ in 0..10 {
            replicas.observe(0, Lsn::new(100), true, at);
            replicas.observe(1, Lsn::new(100), true, at);
            poll_rates(&mut replicas, &mut at, &mut totals, &[90, 10]);
        }
        assert_eq!(replicas.spilling(), 0);
    }

    #[test]
    fn a_slow_replica_carrying_less_than_the_others_does_not_spill() {
        // Slow, but the zone's replica is taking fewer transactions than the
        // replica it would spill to: its slowness came from somewhere else,
        // and spilling would only start two zones trading load.
        let mut at = Instant::now();
        let mut replicas = zoned(at);
        let mut totals = [0_u64; 2];
        for _ in 0..3 {
            poll_rates(&mut replicas, &mut at, &mut totals, &[1_000, 2_000]);
        }
        for _ in 0..10 {
            replicas.observe_rtt(1, Duration::from_millis(1));
            replicas.observe_rtt(0, Duration::from_millis(40));
        }
        assert_eq!(replicas.spilling(), 0);
    }
}
