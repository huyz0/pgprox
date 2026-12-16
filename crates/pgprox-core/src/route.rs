//! Routing contract.
//!
//! # The rule
//!
//! When the classifier is not confident, route to the primary. A false negative
//! costs a little throughput. A false positive is a stale read, which is a data
//! correctness bug from the tenant's perspective and worse than the slowness it
//! was meant to fix.

use std::fmt;
use std::sync::Arc;

use crate::ids::Lsn;

/// What a statement does, as far as the classifier can tell.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[non_exhaustive]
pub enum StmtClass {
    /// Provably reads nothing but committed data and takes no locks.
    ReadOnly,
    /// Writes, takes locks, or calls something volatile.
    Write,
    /// Could not be classified with confidence. The default, so a new
    /// construct the classifier has not learned yet is treated as a write.
    #[default]
    Unknown,
}

impl StmtClass {
    /// Whether a statement of this class may go to a replica.
    ///
    /// Only [`StmtClass::ReadOnly`] may. [`StmtClass::Unknown`] may not, which
    /// is the whole point of having three classes rather than two.
    #[must_use]
    pub const fn replica_eligible(self) -> bool {
        matches!(self, Self::ReadOnly)
    }
}

/// An explicit routing instruction from the client.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[non_exhaustive]
pub enum RouteHint {
    /// Decide from the statement class.
    #[default]
    Auto,
    /// Force the primary.
    Primary,
    /// Prefer a replica, if one is eligible. Never overrides consistency:
    /// a replica behind the session watermark is still refused.
    Replica,
}

/// Where a statement should go.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum RouteTarget {
    /// The primary.
    Primary,
    /// The replica at this index in the grant's replica list.
    Replica(usize),
}

/// What a replica poller last observed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ReplicaState {
    /// How far this replica has replayed.
    pub replayed: Lsn,
    /// Whether it answered the last poll and is still in recovery.
    pub healthy: bool,
    /// How strongly this replica is preferred: an eligible replica of a lower
    /// rank is always chosen over one of a higher rank, and the spread only
    /// chooses among the eligible replicas of the lowest rank present.
    ///
    /// Zero everywhere is no preference, which is what every replica had
    /// before zones. A replica in the node's own zone ranks below one in
    /// another, so reads stay in the zone while a replica there can take them
    /// and spill to another zone when none can. Rank never makes a replica
    /// eligible: a replica behind the watermark or unhealthy is skipped
    /// whatever its rank. ADR 0043.
    pub rank: u8,
}

impl ReplicaState {
    /// Whether this replica can serve a read at `watermark`.
    ///
    /// A session with no watermark has never written, so any healthy replica
    /// will do.
    #[must_use]
    pub fn can_serve(&self, watermark: Option<Lsn>) -> bool {
        self.healthy && watermark.is_none_or(|floor| self.replayed >= floor)
    }
}

/// Everything the router needs to decide.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct RouteCtx {
    /// What the statement does.
    pub class: StmtClass,
    /// The session's write floor: a replica must have replayed at least this
    /// far. `None` means the session has never written.
    pub watermark: Option<Lsn>,
    /// Whether a transaction is already open, in which case the target was
    /// fixed at its first statement.
    pub in_transaction: bool,
    /// Whether the session is pinned to an upstream connection.
    pub pinned: bool,
    /// Whether an earlier write in this session committed but its LSN is not
    /// yet known.
    ///
    /// True between a write committing and the caller learning where it
    /// landed (a probe that can itself fail). `watermark` cannot be trusted
    /// to reflect that write until then, so this must fix the primary the
    /// same way `pinned` does rather than let a stale or absent watermark
    /// wave a replica through.
    pub wrote: bool,
    /// An explicit instruction from the client.
    pub hint: RouteHint,
}

/// Chooses where a statement goes.
pub trait Router: Send + Sync + fmt::Debug {
    /// Picks a target.
    ///
    /// Implementations must return [`RouteTarget::Primary`] whenever they
    /// cannot prove a replica is safe.
    fn route(&self, ctx: &RouteCtx, replicas: &[ReplicaState]) -> RouteTarget;
}

impl<T: Router + ?Sized> Router for Arc<T> {
    fn route(&self, ctx: &RouteCtx, replicas: &[ReplicaState]) -> RouteTarget {
        (**self).route(ctx, replicas)
    }
}

/// The routing rule, as a pure function.
///
/// Lives here rather than in `pgprox-route` so the real router and every fake
/// share one implementation. Two implementations of a consistency rule is two
/// chances to get it wrong.
///
/// Picks the first eligible replica in list order. [`decide_from`] is the same
/// rule starting the search somewhere else, which is how a caller spreads
/// reads rather than sending every one of them to replica 0.
#[must_use]
pub fn decide(ctx: &RouteCtx, replicas: &[ReplicaState]) -> RouteTarget {
    decide_from(ctx, replicas, 0)
}

/// The routing rule, searching for an eligible replica from `start` onwards
/// and wrapping round to the front of the list.
///
/// Which replicas are eligible is exactly what [`decide`] says: `start` only
/// chooses among them, and can never make a replica behind the session's
/// watermark, unhealthy, or promoted serve a read. A caller that advances
/// `start` past each replica it was given gets round-robin across the
/// replicas that are caught up, skipping the ones that are not. ADR 0035.
///
/// `start` may be any value; it is taken modulo the list length.
#[must_use]
pub fn decide_from(ctx: &RouteCtx, replicas: &[ReplicaState], start: usize) -> RouteTarget {
    decide_with_replicas(ctx, start, || replicas)
}

/// Supplies replica state only when it can affect the target.
#[must_use]
pub fn decide_with_replicas<'a>(
    ctx: &RouteCtx,
    start: usize,
    replicas: impl FnOnce() -> &'a [ReplicaState],
) -> RouteTarget {
    if !ctx.may_use_replica() {
        return RouteTarget::Primary;
    }
    let replicas = replicas();
    if replicas.is_empty() {
        return RouteTarget::Primary;
    }
    let start = start % replicas.len();
    let (front, back) = replicas.split_at(start);
    // The first eligible replica from `start`. Of rank zero, which is every
    // replica when no zones are configured, it is the answer, and that case
    // costs what it did before ranks existed. Otherwise a lower rank may sit
    // further on, and the rest of the list is searched for it.
    let mut ordered = back.iter().zip(start..).chain(front.iter().zip(0..));
    let Some((first, index)) = ordered.find(|(replica, _)| replica.can_serve(ctx.watermark)) else {
        return RouteTarget::Primary;
    };
    if first.rank == 0 {
        return RouteTarget::Replica(index);
    }
    let lowest = ordered
        .filter(|(replica, _)| replica.can_serve(ctx.watermark))
        .fold((first.rank, index), |best, (replica, index)| {
            if replica.rank < best.0 {
                (replica.rank, index)
            } else {
                best
            }
        });
    RouteTarget::Replica(lowest.1)
}

/// The routing rule for replicas of more than one rank: the `turn`-th
/// eligible replica of the lowest rank present, counting in list order and
/// wrapping.
///
/// [`decide_with_replicas`] searches from a starting point, which spreads
/// evenly only when the replicas it rotates over sit next to each other in
/// the list. With zones they need not: the zone's own replica can sit
/// between two others, and the one after it would take every read that
/// starts on it. Counting among the eligible replicas of the chosen rank
/// spreads evenly however they are placed. Eligibility is exactly what
/// [`decide`] says. ADR 0043.
#[must_use]
pub fn decide_ranked<'a>(
    ctx: &RouteCtx,
    turn: usize,
    replicas: impl FnOnce() -> &'a [ReplicaState],
) -> RouteTarget {
    if !ctx.may_use_replica() {
        return RouteTarget::Primary;
    }
    let replicas = replicas();
    let eligible = || {
        replicas
            .iter()
            .enumerate()
            .filter(|(_, replica)| replica.can_serve(ctx.watermark))
    };
    let Some(rank) = eligible().map(|(_, replica)| replica.rank).min() else {
        return RouteTarget::Primary;
    };
    let count = eligible()
        .filter(|(_, replica)| replica.rank == rank)
        .count();
    eligible()
        .filter(|(_, replica)| replica.rank == rank)
        .nth(turn % count)
        .map_or(RouteTarget::Primary, |(index, _)| {
            RouteTarget::Replica(index)
        })
}

/// How reads that may use a replica are spread across the replicas.
///
/// Either way only an eligible replica serves a read: this chooses among them
/// and never widens them. ADR 0035 for round robin, ADR 0042 for by database.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[non_exhaustive]
pub enum ReadSpread {
    /// Each session takes the caught-up replicas in turn. The default.
    #[default]
    RoundRobin,
    /// Every session on a database reads from the same replica, on every
    /// node, chosen by rendezvous hashing of the database against each
    /// replica's address. When that replica is not eligible, the next one in
    /// the database's own ranking is, so the reads of a replica that is down
    /// or behind spread over the others rather than all landing on one.
    ///
    /// Each replica then keeps upstream connections for a share of the
    /// databases rather than for all of them, which is what a fleet of many
    /// small databases runs out of first. ADR 0042.
    ByDatabase,
}

/// A hash of `bytes` that is the same in every process, on every node, in
/// every build.
///
/// For choices that several proxy nodes must make alike without talking to
/// each other, such as which replica a database reads from. Not for maps a
/// peer can fill: it is unkeyed, so anyone can choose colliding inputs, which
/// is harmless for spreading reads and is exactly why the keyed hasher in
/// `crate::hash` is used everywhere else.
#[must_use]
pub fn stable_hash(bytes: &[u8]) -> u64 {
    // FNV-1a, then a finaliser so that inputs differing only in their last
    // byte, such as `db1` and `db2`, land far apart in every bit.
    let fnv = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    mix(fnv)
}

/// The rendezvous score of a database against a replica: the replica with the
/// highest score among the eligible ones serves the database's reads.
///
/// Both inputs are [`stable_hash`]es, so every node ranks every replica the
/// same way for a database, and removing one replica moves only the databases
/// that ranked it first.
#[must_use]
pub fn rendezvous_score(database: u64, replica: u64) -> u64 {
    mix(database ^ replica.rotate_left(32))
}

/// `SplitMix64`'s finaliser: every input bit reaches every output bit.
const fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The routing rule, choosing among the eligible replicas the one `score`
/// ranks highest.
///
/// Which replicas are eligible is exactly what [`decide`] says; rank, then
/// `score`, only orders them. Ties go to the lower index. With [`rendezvous_score`] this is
/// [`ReadSpread::ByDatabase`]. ADR 0042.
#[must_use]
pub fn decide_by_score<'a>(
    ctx: &RouteCtx,
    replicas: impl FnOnce() -> &'a [ReplicaState],
    score: impl Fn(usize) -> u64,
) -> RouteTarget {
    if !ctx.may_use_replica() {
        return RouteTarget::Primary;
    }
    replicas()
        .iter()
        .enumerate()
        .filter(|(_, replica)| replica.can_serve(ctx.watermark))
        .map(|(index, replica)| {
            (
                std::cmp::Reverse(replica.rank),
                score(index),
                std::cmp::Reverse(index),
            )
        })
        .max()
        .map_or(RouteTarget::Primary, |(_, _, std::cmp::Reverse(index))| {
            RouteTarget::Replica(index)
        })
}

impl RouteCtx {
    fn may_use_replica(&self) -> bool {
        // A pinned session, an open transaction, an unconfirmed earlier write, or
        // an explicit Primary hint all fix the answer regardless of what the
        // statement does.
        if self.pinned || self.in_transaction || self.wrote || self.hint == RouteHint::Primary {
            return false;
        }

        // A hint asks for a replica; it does not assert the statement is safe on
        // one. Consistency still decides.
        match self.hint {
            RouteHint::Replica => self.class != StmtClass::Write,
            _ => self.class.replica_eligible(),
        }
    }
}

#[cfg(any(test, feature = "test-fakes"))]
pub use fake::FakeRouter;

#[cfg(any(test, feature = "test-fakes"))]
mod fake {
    use super::{Arc, ReplicaState, RouteCtx, RouteTarget, Router, decide};

    /// A [`Router`] applying the real rule.
    ///
    /// Deliberately not configurable to return arbitrary answers. A fake router
    /// that could be told to send a write to a replica would let a caller's
    /// tests pass against behaviour the real router will never produce.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct FakeRouter;

    impl FakeRouter {
        /// Builds one.
        #[must_use]
        pub fn new() -> Arc<Self> {
            Arc::new(Self)
        }
    }

    impl Router for FakeRouter {
        fn route(&self, ctx: &RouteCtx, replicas: &[ReplicaState]) -> RouteTarget {
            decide(ctx, replicas)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn replica(lsn: u64) -> ReplicaState {
        ReplicaState {
            replayed: Lsn::new(lsn),
            healthy: true,
            rank: 0,
        }
    }

    fn read_only() -> RouteCtx {
        RouteCtx {
            class: StmtClass::ReadOnly,
            ..RouteCtx::default()
        }
    }

    #[test]
    fn an_unknown_statement_goes_to_the_primary() {
        // The default class is Unknown, so a construct the classifier has not
        // learned yet is treated as a write rather than guessed at.
        assert_eq!(StmtClass::default(), StmtClass::Unknown);
        assert!(!StmtClass::Unknown.replica_eligible());
        assert_eq!(
            decide(&RouteCtx::default(), &[replica(100)]),
            RouteTarget::Primary
        );
    }

    #[test]
    fn a_write_goes_to_the_primary() {
        let ctx = RouteCtx {
            class: StmtClass::Write,
            ..RouteCtx::default()
        };
        assert_eq!(decide(&ctx, &[replica(100)]), RouteTarget::Primary);
    }

    #[test]
    fn a_read_only_statement_may_use_a_replica() {
        assert_eq!(
            decide(&read_only(), &[replica(100)]),
            RouteTarget::Replica(0)
        );
    }

    #[test]
    fn a_replica_behind_the_watermark_is_not_eligible() {
        // Read-your-writes. This is the test that stops a session seeing its own
        // write vanish.
        let ctx = RouteCtx {
            watermark: Some(Lsn::new(500)),
            ..read_only()
        };
        assert_eq!(decide(&ctx, &[replica(499)]), RouteTarget::Primary);
        assert_eq!(decide(&ctx, &[replica(500)]), RouteTarget::Replica(0));
        assert_eq!(decide(&ctx, &[replica(501)]), RouteTarget::Replica(0));
    }

    #[test]
    fn the_first_caught_up_replica_is_chosen() {
        let ctx = RouteCtx {
            watermark: Some(Lsn::new(500)),
            ..read_only()
        };
        let replicas = [replica(100), replica(499), replica(600), replica(700)];
        assert_eq!(decide(&ctx, &replicas), RouteTarget::Replica(2));
    }

    #[test]
    fn a_search_from_a_later_index_wraps_round_to_the_front() {
        let ctx = RouteCtx {
            watermark: Some(Lsn::new(500)),
            ..read_only()
        };
        let replicas = [replica(600), replica(499), replica(700), replica(100)];
        assert_eq!(decide_from(&ctx, &replicas, 0), RouteTarget::Replica(0));
        assert_eq!(decide_from(&ctx, &replicas, 1), RouteTarget::Replica(2));
        assert_eq!(decide_from(&ctx, &replicas, 2), RouteTarget::Replica(2));
        assert_eq!(decide_from(&ctx, &replicas, 3), RouteTarget::Replica(0));
        // Any start is taken modulo the length, so a counter may wrap freely.
        assert_eq!(decide_from(&ctx, &replicas, 5), RouteTarget::Replica(2));
        assert_eq!(
            decide_from(&ctx, &replicas, usize::MAX),
            decide_from(&ctx, &replicas, usize::MAX % 4)
        );
    }

    #[test]
    fn no_start_can_reach_a_replica_behind_the_watermark() {
        // The start chooses among the eligible; it never widens them.
        let ctx = RouteCtx {
            watermark: Some(Lsn::new(500)),
            ..read_only()
        };
        let behind = [replica(100), replica(499), replica(0)];
        for start in 0..behind.len() * 2 {
            assert_eq!(decide_from(&ctx, &behind, start), RouteTarget::Primary);
        }
        assert_eq!(decide_from(&read_only(), &[], 7), RouteTarget::Primary);
        let write = RouteCtx {
            class: StmtClass::Write,
            ..RouteCtx::default()
        };
        assert_eq!(
            decide_from(&write, &[replica(900)], 3),
            RouteTarget::Primary
        );
    }

    #[test]
    fn an_unhealthy_replica_is_skipped_however_far_ahead_it_is() {
        let unhealthy = ReplicaState {
            replayed: Lsn::new(9_999),
            healthy: false,
            rank: 0,
        };
        assert_eq!(decide(&read_only(), &[unhealthy]), RouteTarget::Primary);
        assert!(!unhealthy.can_serve(None));
    }

    #[test]
    fn a_session_that_has_never_written_accepts_any_healthy_replica() {
        assert!(replica(0).can_serve(None));
        assert_eq!(decide(&read_only(), &[replica(0)]), RouteTarget::Replica(0));
    }

    #[test]
    fn no_replicas_means_the_primary() {
        assert_eq!(decide(&read_only(), &[]), RouteTarget::Primary);
    }

    #[test]
    fn an_open_transaction_stays_on_its_target() {
        // A transaction spanning two servers has no coherent semantics, so the
        // decision made at its first statement is final.
        let ctx = RouteCtx {
            in_transaction: true,
            ..read_only()
        };
        assert_eq!(decide(&ctx, &[replica(100)]), RouteTarget::Primary);
    }

    #[test]
    fn a_pinned_session_stays_on_the_primary() {
        let ctx = RouteCtx {
            pinned: true,
            ..read_only()
        };
        assert_eq!(decide(&ctx, &[replica(100)]), RouteTarget::Primary);
    }

    #[test]
    fn an_unconfirmed_write_stays_on_the_primary_even_with_no_watermark() {
        // `wrote` is exactly the case a watermark cannot express: the write
        // committed but the caller never learned its LSN (the probe that
        // would have set it failed), so `watermark` is still `None` — the
        // same value a session that never wrote anything has. Without this
        // flag the two are indistinguishable and the first one reads its own
        // write off a replica that never saw it.
        let ctx = RouteCtx {
            wrote: true,
            ..read_only()
        };
        assert_eq!(decide(&ctx, &[replica(100)]), RouteTarget::Primary);
    }

    #[test]
    fn a_primary_hint_overrides_a_read_only_statement() {
        let ctx = RouteCtx {
            hint: RouteHint::Primary,
            ..read_only()
        };
        assert_eq!(decide(&ctx, &[replica(100)]), RouteTarget::Primary);
    }

    #[test]
    fn a_replica_hint_never_overrides_consistency() {
        // A hint asks for a replica. It does not assert the read is safe there,
        // and it must not be able to.
        let stale = RouteCtx {
            hint: RouteHint::Replica,
            watermark: Some(Lsn::new(500)),
            ..read_only()
        };
        assert_eq!(decide(&stale, &[replica(499)]), RouteTarget::Primary);

        let write = RouteCtx {
            hint: RouteHint::Replica,
            class: StmtClass::Write,
            ..RouteCtx::default()
        };
        assert_eq!(
            decide(&write, &[replica(9_999)]),
            RouteTarget::Primary,
            "a hint must never send a write to a replica"
        );
    }

    #[test]
    fn a_replica_hint_admits_an_unknown_statement() {
        // The one thing the hint does buy: the client asserting it knows better
        // than the classifier, which is only allowed for Unknown, never Write.
        let ctx = RouteCtx {
            hint: RouteHint::Replica,
            class: StmtClass::Unknown,
            ..RouteCtx::default()
        };
        assert_eq!(decide(&ctx, &[replica(100)]), RouteTarget::Replica(0));
    }

    #[test]
    fn the_fake_applies_the_real_rule() {
        // A fake that could be told to send a write to a replica would let a
        // caller's tests pass against behaviour the real router never produces.
        let router: Arc<dyn Router> = FakeRouter::new();
        assert_eq!(
            router.route(&read_only(), &[replica(100)]),
            RouteTarget::Replica(0)
        );
        let write = RouteCtx {
            class: StmtClass::Write,
            ..RouteCtx::default()
        };
        assert_eq!(router.route(&write, &[replica(100)]), RouteTarget::Primary);
    }

    #[test]
    fn the_highest_scoring_eligible_replica_is_chosen() {
        let ctx = read_only();
        let replicas = [replica(100), replica(100), replica(100)];
        let scores = [5_u64, 9, 7];
        assert_eq!(
            decide_by_score(&ctx, || &replicas, |i| scores[i]),
            RouteTarget::Replica(1)
        );
        // Behind the watermark, the best is passed over for the next best.
        let ctx = RouteCtx {
            watermark: Some(Lsn::new(500)),
            ..read_only()
        };
        let replicas = [replica(600), replica(499), replica(600)];
        assert_eq!(
            decide_by_score(&ctx, || &replicas, |i| scores[i]),
            RouteTarget::Replica(2)
        );
        // A tie goes to the lower index, so the answer never depends on
        // iteration details.
        assert_eq!(
            decide_by_score(&read_only(), || &replicas, |_| 1),
            RouteTarget::Replica(0)
        );
    }

    #[test]
    fn scoring_never_widens_who_may_serve() {
        let behind = [replica(1), replica(2)];
        let ctx = RouteCtx {
            watermark: Some(Lsn::new(500)),
            ..read_only()
        };
        assert_eq!(
            decide_by_score(&ctx, || &behind, |i| i as u64),
            RouteTarget::Primary
        );
        assert_eq!(
            decide_by_score(&read_only(), || &[], |_| 0),
            RouteTarget::Primary
        );
        let write = RouteCtx {
            class: StmtClass::Write,
            ..RouteCtx::default()
        };
        // A write never even reads the replica states.
        assert_eq!(
            decide_by_score(&write, || unreachable!("states read for a write"), |_| 0),
            RouteTarget::Primary
        );
    }

    #[test]
    fn the_stable_hash_is_the_same_everywhere() {
        // Pinned values: every node, every build and every release must rank
        // replicas alike for a database, or the nodes would pin one database
        // to different replicas and each replica would again hold connections
        // for every database. A changed value here is a fleet-wide reshuffle.
        assert_eq!(stable_hash(b""), mix(0xcbf2_9ce4_8422_2325));
        assert_eq!(stable_hash(b"tenant_1"), stable_hash(b"tenant_1"));
        assert_ne!(stable_hash(b"tenant_1"), stable_hash(b"tenant_2"));
        assert_eq!(stable_hash(b"a"), 0x02c0_bdbf_4814_20f8);
        assert_ne!(
            rendezvous_score(stable_hash(b"db"), stable_hash(b"r1:5432")),
            rendezvous_score(stable_hash(b"db"), stable_hash(b"r2:5432"))
        );
    }

    #[test]
    fn rendezvous_spreads_databases_evenly_and_moves_only_a_lost_replica_s() {
        let replicas: Vec<u64> = (0..3)
            .map(|i| stable_hash(format!("replica-{i}:5432").as_bytes()))
            .collect();
        let best = |db: u64, among: &[usize]| {
            *among
                .iter()
                .max_by_key(|&&r| rendezvous_score(db, replicas[r]))
                .unwrap()
        };
        let mut counts = [0_u32; 3];
        let mut moved_wrongly = 0;
        for db in 0..3_000 {
            let db = stable_hash(format!("tenant_{db}").as_bytes());
            let first = best(db, &[0, 1, 2]);
            counts[first] += 1;
            // Replica 0 goes away: only its databases may move.
            let after = best(db, &[1, 2]);
            if first != 0 && after != first {
                moved_wrongly += 1;
            }
        }
        assert_eq!(moved_wrongly, 0);
        for count in counts {
            assert!((900..=1_100).contains(&count), "uneven spread {counts:?}");
        }
    }

    #[test]
    fn round_robin_is_the_default_spread() {
        assert_eq!(ReadSpread::default(), ReadSpread::RoundRobin);
    }

    fn ranked(lsn: u64, rank: u8) -> ReplicaState {
        ReplicaState {
            rank,
            ..replica(lsn)
        }
    }

    #[test]
    fn a_lower_rank_wins_wherever_the_search_starts() {
        // Replica 1 is in the node's own zone. Round robin only rotates among
        // replicas of the lowest rank present.
        let replicas = [ranked(10, 1), ranked(10, 0), ranked(10, 1)];
        for start in 0..6 {
            assert_eq!(
                decide_from(&read_only(), &replicas, start),
                RouteTarget::Replica(1),
                "start {start}"
            );
        }
    }

    #[test]
    fn rotation_holds_within_a_rank() {
        let replicas = [ranked(10, 0), ranked(10, 1), ranked(10, 0)];
        assert_eq!(
            decide_from(&read_only(), &replicas, 1),
            RouteTarget::Replica(2)
        );
        assert_eq!(
            decide_from(&read_only(), &replicas, 3),
            RouteTarget::Replica(0)
        );
    }

    #[test]
    fn an_ineligible_preferred_replica_spills_to_the_next_rank() {
        // The zone's replica is behind the session's write: the other zone's
        // takes the read, and the primary only when neither can.
        let ctx = RouteCtx {
            watermark: Some(Lsn::new(50)),
            ..read_only()
        };
        let replicas = [ranked(10, 0), ranked(60, 1), ranked(70, 2)];
        assert_eq!(decide(&ctx, &replicas), RouteTarget::Replica(1));
        let replicas = [ranked(10, 0), ranked(10, 1), ranked(70, 2)];
        assert_eq!(decide(&ctx, &replicas), RouteTarget::Replica(2));
        let replicas = [ranked(10, 0), ranked(10, 1)];
        assert_eq!(decide(&ctx, &replicas), RouteTarget::Primary);
    }

    #[test]
    fn rank_never_makes_a_replica_eligible() {
        let unhealthy = ReplicaState {
            healthy: false,
            ..ranked(9_999, 0)
        };
        assert_eq!(decide(&read_only(), &[unhealthy]), RouteTarget::Primary);
        let write = RouteCtx {
            class: StmtClass::Write,
            ..RouteCtx::default()
        };
        assert_eq!(decide(&write, &[ranked(9_999, 0)]), RouteTarget::Primary);
    }

    #[test]
    fn by_score_ranks_before_it_scores() {
        // Whatever the database's hash prefers, a replica of a lower rank
        // that is eligible is chosen first.
        let replicas = [ranked(10, 1), ranked(10, 0), ranked(10, 1)];
        for database in 0..200_u64 {
            assert_eq!(
                decide_by_score(
                    &read_only(),
                    || &replicas,
                    |index| { rendezvous_score(database, index as u64) }
                ),
                RouteTarget::Replica(1)
            );
        }
        // Among equals, the score still decides.
        let replicas = [ranked(10, 1), ranked(10, 1)];
        let target = decide_by_score(&read_only(), || &replicas, |index| index as u64);
        assert_eq!(target, RouteTarget::Replica(1));
    }

    #[test]
    fn ranked_rotation_is_even_however_the_replicas_are_placed() {
        // Rank 1 at 0 and 2 either side of rank 0 at 1, and the spilled
        // reads (rank swapped) must alternate between 0 and 2.
        let spilled = [ranked(10, 0), ranked(10, 1), ranked(10, 0)];
        let mut counts = [0; 3];
        for turn in 0..100 {
            if let RouteTarget::Replica(index) = decide_ranked(&read_only(), turn, || &spilled) {
                counts[index] += 1;
            }
        }
        assert_eq!(counts, [50, 0, 50]);
    }

    #[test]
    fn ranked_rotation_keeps_the_rule() {
        let ctx = RouteCtx {
            watermark: Some(Lsn::new(50)),
            ..read_only()
        };
        let replicas = [ranked(10, 0), ranked(60, 1), ranked(70, 1)];
        assert_eq!(
            decide_ranked(&ctx, 0, || &replicas),
            RouteTarget::Replica(1)
        );
        assert_eq!(
            decide_ranked(&ctx, 1, || &replicas),
            RouteTarget::Replica(2)
        );
        let behind = [ranked(10, 0), ranked(10, 1)];
        assert_eq!(decide_ranked(&ctx, 0, || &behind), RouteTarget::Primary);
        let write = RouteCtx {
            class: StmtClass::Write,
            ..RouteCtx::default()
        };
        assert_eq!(decide_ranked(&write, 0, || &replicas), RouteTarget::Primary);
    }
}
