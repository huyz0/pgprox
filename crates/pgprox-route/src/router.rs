//! Where a statement goes, and the session state that decides it.
//!
//! # One decision per transaction
//!
//! The target is chosen at the transaction's first statement and holds until
//! the transaction ends. A transaction spanning two servers has no coherent
//! semantics: its statements would see different snapshots, its locks would be
//! taken in one place and released in another, and a rollback would undo half
//! of it.
//!
//! So [`SessionRouter`] is a state machine, not a function. The decision it
//! makes for the first statement is the one it repeats, and the classifier's
//! opinion of later statements is not consulted. A `SELECT` inside a write
//! transaction stays on the primary.
//!
//! # Where the rule lives
//!
//! Not here. [`pgprox_core::route::decide`] is the routing rule, shared by this
//! router and every fake, so there is exactly one implementation of a
//! consistency decision. This module supplies its inputs and remembers its
//! answer.
//!
//! # Spreading reads
//!
//! The rule says which replicas may serve a read; this module says which of
//! those does. Each session keeps a cursor and searches from it, then moves it
//! past the replica it was given, so a session's reads go round the replicas
//! that are caught up and skip the ones that are not. Cursors start one apart
//! for consecutive sessions, so a thousand short sessions spread as well as
//! one long one does. Nothing is shared between sessions on the decision
//! itself: a node-wide counter would be one cache line every core writes per
//! statement. ADR 0035.
//!
//! Unless the replicas are spread by database
//! ([`pgprox_core::route::ReadSpread::ByDatabase`]). Then the session's
//! cursor holds its database's [`pgprox_core::route::stable_hash`], set once by
//! [`SessionRouter::for_database`], and each read goes to the eligible replica
//! that ranks highest for that database, the same one on every node. The
//! field is reused rather than added because the session future pays for
//! every byte of this struct a hundred thousand times. ADR 0042.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use pgprox_core::ids::Lsn;
use pgprox_core::route::{
    ReadSpread, ReplicaState, RouteCtx, RouteHint, RouteTarget, StmtClass, decide, decide_by_score,
    decide_ranked, decide_with_replicas, rendezvous_score,
};

use crate::classify::{begins_read_only_transaction, classify};
use crate::hints::{RouteAssignment, parse_route_assignment, statement_hint};
use crate::replica::{Replicas, Watermark};

/// What happened to a statement offered to the router.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum Routed {
    /// Send it to this target.
    To(RouteTarget),
    /// It was a `SET pgprox.route`, consumed here rather than forwarded.
    ///
    /// The caller answers the client itself, since the server never sees it.
    HintAccepted,
    /// It was a `SET pgprox.route` with a value that meant nothing.
    ///
    /// The caller reports this to the client rather than ignoring it, so a
    /// typo does not leave them believing their reads are on replicas.
    HintRejected,
}

/// Routing state for one client session.
///
/// Holds the session-scoped hint, the read-your-writes floor, and the target
/// fixed by an open transaction.
#[derive(Clone, Debug)]
pub struct SessionRouter {
    hint: RouteHint,
    watermark: Watermark,
    /// The target this transaction was pinned to at its first statement.
    fixed: Option<RouteTarget>,
    /// Whether the open transaction promised the server it would not write.
    read_only_transaction: bool,
    pinned: bool,
    /// Whether a write has been routed since the watermark was last recorded.
    ///
    /// The classifier is the only thing that knows a statement was a write,
    /// and the caller is the only thing that can ask the primary where the
    /// write landed. This is how the first tells the second.
    wrote: bool,
    /// Where the next search for a replica starts.
    ///
    /// Thirty-two bits rather than a `usize` because it fits in the padding
    /// the flags above leave, so spreading reads costs the session future
    /// nothing. It is taken modulo the replica count, so wrapping is harmless.
    cursor: u32,
    /// Scratch for replica states, reused across statements.
    ///
    /// The route decision is a declared hot path, and for an autocommit
    /// workload it runs per statement rather than per transaction. One buffer
    /// per session costs one allocation for the session's whole life.
    states: Vec<ReplicaState>,
}

/// Where the next session's cursor starts.
///
/// Touched once per session, never per statement. Consecutive sessions start
/// one replica apart, which spreads first reads evenly where a random start
/// would only do so on average.
static NEXT_CURSOR: AtomicU32 = AtomicU32::new(0);

fn next_cursor() -> u32 {
    NEXT_CURSOR.fetch_add(1, Ordering::Relaxed)
}

impl Default for SessionRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionRouter {
    /// A fresh session: no hint, no writes yet, no transaction open.
    #[must_use]
    pub fn new() -> Self {
        Self::starting_at(next_cursor())
    }

    /// A fresh session whose first search for a replica starts at `cursor`.
    ///
    /// For a caller that needs to know which replica a read will reach, such as
    /// a test. [`Self::new`] is the one to use otherwise.
    #[must_use]
    pub const fn starting_at(cursor: u32) -> Self {
        Self::with_cursor(cursor)
    }

    /// A fresh session on `database`, for replicas spread by database.
    ///
    /// `database` is the database's [`pgprox_core::route::stable_hash`]. Only
    /// its low 32 bits are kept, which spread a fleet's databases as evenly as
    /// all 64 would and keep this struct the size it was. Under round robin
    /// it is only where the first search starts, so a caller need not know
    /// the spread to use it, though it would put every session on a database
    /// on the same first replica. ADR 0042.
    #[must_use]
    pub const fn for_database(database: u64) -> Self {
        #[allow(clippy::cast_possible_truncation)]
        Self::with_cursor(database as u32)
    }

    const fn with_cursor(cursor: u32) -> Self {
        Self {
            hint: RouteHint::Auto,
            watermark: Watermark::new(),
            fixed: None,
            read_only_transaction: false,
            pinned: false,
            wrote: false,
            cursor,
            states: Vec::new(),
        }
    }

    /// The session-scoped hint currently in force.
    #[must_use]
    pub const fn hint(&self) -> RouteHint {
        self.hint
    }

    /// The read-your-writes floor.
    #[must_use]
    pub const fn watermark(&self) -> Watermark {
        self.watermark
    }

    /// The target this transaction is fixed to, if one is open.
    #[must_use]
    pub const fn fixed_target(&self) -> Option<RouteTarget> {
        self.fixed
    }

    /// Whether the session is pinned to one upstream connection.
    #[must_use]
    pub const fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// Records that the session has been pinned, which forces the primary.
    ///
    /// Pinning is the pool's decision, not this module's. Once it happens the
    /// session is bound to one upstream connection, and that connection is on
    /// the primary.
    pub const fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
    }

    /// Whether a write has been routed that the watermark does not yet cover.
    ///
    /// True from the moment a write is classified until [`Self::record_write`]
    /// is told where it landed. A caller that ignores this reads its own
    /// writes only by luck.
    #[must_use]
    pub const fn wrote(&self) -> bool {
        self.wrote
    }

    /// Records where a write committed, so later reads see it.
    pub fn record_write(&mut self, lsn: Lsn) {
        self.watermark.advance(lsn);
        self.wrote = false;
    }

    /// Settles a write that no read of this session can miss, because every
    /// read it sends goes to the primary that took the write.
    ///
    /// For a grant with no replicas. The watermark exists to keep reads off a
    /// replica that has not replayed a write, and with no replica there is no
    /// such read: asking the primary where its WAL stands, a round trip after
    /// every write transaction, measured nothing anything would compare
    /// against. `wrote` is cleared as [`Self::record_write`] clears it, so
    /// everything else that reads it sees a settled write, and the watermark
    /// stays where it was. `M109.3`.
    pub const fn settle_write_without_replicas(&mut self) {
        self.wrote = false;
    }

    /// Ends the session's routing state, as a new client on a reused
    /// connection needs.
    ///
    /// Keeps the states buffer, since its capacity is the point of having it
    /// and its contents are overwritten before every read.
    ///
    /// Keeps the cursor too when it names the session's database rather than
    /// a place in a rotation: a reused connection is still on the same
    /// database, and a fresh rotation cursor would send its reads somewhere
    /// its database does not live. Which of the two it is, only the caller
    /// knows, so `by_database` says.
    pub fn reset(&mut self) {
        self.reset_keeping(false);
    }

    /// [`Self::reset`], keeping the cursor when `by_database` is set.
    pub fn reset_keeping(&mut self, by_database: bool) {
        let states = std::mem::take(&mut self.states);
        let cursor = if by_database {
            self.cursor
        } else {
            next_cursor()
        };
        *self = Self {
            states,
            ..Self::with_cursor(cursor)
        };
    }

    /// Records that a transaction has ended, freeing the fixed target.
    ///
    /// Called on `ReadyForQuery` with status `I`, the same signal that releases
    /// the upstream connection. The watermark deliberately survives: it belongs
    /// to the session, not to the transaction that set it.
    pub const fn end_transaction(&mut self) {
        self.fixed = None;
        self.read_only_transaction = false;
    }

    /// Routes a statement.
    ///
    /// `in_transaction` is the transaction status the protocol layer already
    /// tracks, passed in rather than inferred from SQL text: `BEGIN` is not the
    /// only way a transaction opens, and the status byte is authoritative where
    /// a text scan is a guess.
    pub fn route(
        &mut self,
        sql: &str,
        in_transaction: bool,
        replicas: &Replicas,
        now: Instant,
    ) -> Routed {
        self.route_classified(sql, classify(sql), in_transaction, replicas, now)
    }

    /// Routes a statement already classified.
    ///
    /// `class` must be [`classify`]'s answer for `sql`. The relay has it from
    /// [`crate::classify::scan`], whose pass also feeds the pin and parameter
    /// readers, so classifying again here would be the second lex `M102.0`
    /// removed.
    pub fn route_classified(
        &mut self,
        sql: &str,
        class: StmtClass,
        in_transaction: bool,
        replicas: &Replicas,
        now: Instant,
    ) -> Routed {
        debug_assert_eq!(class, classify(sql), "a class that is not this statement's");
        // One look at the first token decides whether the three readers below
        // that act on it can act at all. Each lexed it for itself, which was
        // three of the route decision's eleven tokens for a point select.
        // `M106`.
        let opener = Opener::of(sql);
        debug_assert!(
            opener.may_assign || parse_route_assignment(sql).is_none(),
            "a route assignment the opener ruled out"
        );
        debug_assert!(
            opener.may_open_read_only || !begins_read_only_transaction(sql),
            "a read-only transaction the opener ruled out"
        );
        debug_assert_eq!(opener.begins_transaction, begins_transaction(sql));

        // A session-scoped hint is a statement about the session, not one to be
        // routed. Handled first so it never reaches the server.
        if let Some(assignment) = opener
            .may_assign
            .then(|| parse_route_assignment(sql))
            .flatten()
        {
            return match assignment {
                RouteAssignment::Set(hint) => {
                    self.hint = hint;
                    Routed::HintAccepted
                }
                RouteAssignment::Reset => {
                    self.hint = RouteHint::Auto;
                    Routed::HintAccepted
                }
                RouteAssignment::Invalid => Routed::HintRejected,
            };
        }

        // An open transaction goes where its first statement went, whatever
        // this statement is.
        //
        // The target is fixed, but `wrote` is not: it is not fixed to the
        // first statement's answer, and it must not be. `wrote()`'s own doc
        // says it is true "from the moment a write is classified", not "from
        // the moment the transaction's first statement is classified", and
        // `BEGIN; UPDATE t SET ...; COMMIT` is the ordinary shape of a write
        // transaction — its write is the *second* statement, never the one
        // that fixed the target. Skipping classification here left `wrote`
        // false for exactly that pattern, so the caller never fetched the
        // commit LSN and a read right after commit could land on a replica
        // that had not replayed it yet. Skipped only for a transaction
        // already known read-only, where the server refuses a write outright
        // and classifying one is pointless.
        if let Some(target) = self.fixed {
            if !self.read_only_transaction {
                self.wrote |= class == StmtClass::Write;
            }
            return Routed::To(target);
        }

        if opener.may_open_read_only && begins_read_only_transaction(sql) {
            // The session has told the server to refuse writes for the whole
            // transaction, which is a stronger promise than the classifier can
            // make about any single statement.
            self.read_only_transaction = true;
        }

        let class = if self.read_only_transaction {
            StmtClass::ReadOnly
        } else {
            class
        };

        let ctx = RouteCtx {
            class,
            watermark: self.watermark.get(),
            // Deliberately false: this call *is* the first statement, so the
            // decision is being made now rather than inherited. The fixing
            // happens below.
            in_transaction: false,
            pinned: self.pinned,
            // The value from before this statement's own write (if any) is
            // classified below: a write still awaiting its LSN from an
            // earlier transaction must fix the primary here, at the moment
            // the new transaction's target is decided, or a failed post-commit
            // probe leaves the watermark exactly where a session that never
            // wrote anything would also leave it — indistinguishable, and
            // wrong in the same direction `wrote()`'s own doc warns about.
            wrote: self.wrote,
            // A per-statement comment outranks the session setting, since it is
            // the more specific of the two.
            hint: statement_hint(sql).unwrap_or(self.hint),
        };

        // Before the decision rather than after: a write is a write whether or
        // not it ends up on the primary, and the flag is what makes the caller
        // ask where it landed.
        self.wrote |= class == StmtClass::Write;

        let states = &mut self.states;
        let by_database = replicas.spread() == ReadSpread::ByDatabase;
        let zoned = replicas.prefers_zone();
        let target = if by_database {
            let database = u64::from(self.cursor);
            decide_by_score(
                &ctx,
                || {
                    // The database's own hash, so a database spills past the
                    // zone or stays in it as a whole. ADR 0043.
                    replicas.fill_states_for(states, now, self.cursor);
                    states
                },
                |index| rendezvous_score(database, replicas.seed(index)),
            )
        } else if zoned {
            // One key per read: it picks both whether this read spills and
            // which replica of its rank takes it, so the rotation is even
            // however the zones sit in the list. The cursor is left alone.
            // ADR 0043.
            let key = spill_key();
            decide_ranked(&ctx, key as usize, || {
                replicas.fill_states_for(states, now, key);
                states
            })
        } else {
            decide_with_replicas(&ctx, self.cursor as usize, || {
                replicas.fill_states(states, now);
                states
            })
        };
        if let (false, false, RouteTarget::Replica(index)) = (by_database, zoned, target) {
            // Past the replica just given, so the next read tries the one after
            // it. Truncating is fine: the cursor is only ever used modulo the
            // replica count, and a grant names a handful of replicas.
            #[allow(clippy::cast_possible_truncation)]
            {
                self.cursor = (index as u32).wrapping_add(1);
            }
        }

        // Fix the target if this statement opened a transaction, or if one was
        // already open by the time the status byte said so.
        if in_transaction || opener.begins_transaction {
            self.fixed = Some(target);
        }

        Routed::To(target)
    }
}

/// A key that differs from one read to the next on this thread, so a share
/// of round-robin reads spills past the zone evenly and each rank's replicas
/// take turns. Only read when a replica is in the node's zone.
fn spill_key() -> u32 {
    use std::cell::Cell;
    thread_local! {
        static NEXT: Cell<u32> = const { Cell::new(0) };
    }
    NEXT.with(|next| {
        let key = next.get();
        next.set(key.wrapping_add(1));
        key
    })
}

/// What a statement's first token says about the three readers in
/// [`SessionRouter::route_classified`] that act on it.
///
/// Each of those lexed the first token for itself, which was three of the
/// eleven tokens the route decision read for a point select. `M106`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Opener {
    /// Clear only where [`parse_route_assignment`] returns nothing: it acts
    /// only when the first token is the word `set` or `reset`.
    may_assign: bool,
    /// Clear only where [`begins_read_only_transaction`] returns `false`: it
    /// acts only when its first *word* is `set`, `begin` or `start`, and it
    /// skips punctuation to find that word, so leading punctuation sets this
    /// and leaves the answer to it.
    may_open_read_only: bool,
    /// [`begins_transaction`]'s answer itself, which is no more than whether
    /// the first token is the word `begin` or `start`.
    begins_transaction: bool,
}

impl Opener {
    fn of(sql: &str) -> Self {
        let word = match pgprox_core::sql::Lexer::new(sql).next() {
            Some(pgprox_core::sql::Token::Word(word)) => word,
            Some(pgprox_core::sql::Token::Punct(_)) => {
                return Self {
                    may_open_read_only: true,
                    ..Self::default()
                };
            }
            _ => return Self::default(),
        };
        let is = |keyword: &str| word.eq_ignore_ascii_case(keyword);
        // Length first: none of the four shares a length with `select`,
        // `insert`, `update` or `delete`.
        match word.len() {
            3 if is("set") => Self {
                may_assign: true,
                may_open_read_only: true,
                begins_transaction: false,
            },
            5 if is("reset") => Self {
                may_assign: true,
                ..Self::default()
            },
            5 if is("begin") || is("start") => Self {
                may_assign: false,
                may_open_read_only: true,
                begins_transaction: true,
            },
            _ => Self::default(),
        }
    }
}

/// Whether a statement opens a transaction.
///
/// Only the explicit forms. An implicit single-statement transaction ends at
/// the same `ReadyForQuery` that would release the connection, so there is
/// nothing to fix a target for.
fn begins_transaction(sql: &str) -> bool {
    // Compared in place rather than lowercased. Lowercasing built a `String`
    // per statement, which made the route decision the only declared hot path
    // that allocated; M7.10's budget test found it.
    //
    // The shared lexer rather than `split_whitespace`, which read a leading
    // comment as the first word and never got past it. This crate's own
    // `hints` module documents exactly that shape as a per-statement routing
    // hint — `/* pgprox:primary */ BEGIN` — so a client following it had its
    // `BEGIN` go unrecognised, the fixed target never set, and the two
    // statements of one explicit transaction free to land on different
    // servers, which the module comment above says has no coherent
    // semantics. `Lexer::next` borrows rather than allocating, so this stays
    // inside the same zero-allocation budget.
    let Some(pgprox_core::sql::Token::Word(word)) = pgprox_core::sql::Lexer::new(sql).next() else {
        return false;
    };
    word.eq_ignore_ascii_case("begin") || word.eq_ignore_ascii_case("start")
}

/// A [`pgprox_core::route::Router`] over the shared rule, for callers that
/// route one statement at a time with no session state of their own.
///
/// Deliberately not configurable to return arbitrary answers, for the same
/// reason `FakeRouter` is not: a router that could be told to send a write to a
/// replica would let a caller's tests pass against behaviour the real one never
/// produces.
#[derive(Debug, Default, Clone, Copy)]
pub struct StatelessRouter;

impl pgprox_core::route::Router for StatelessRouter {
    fn route(&self, ctx: &RouteCtx, replicas: &[ReplicaState]) -> RouteTarget {
        decide(ctx, replicas)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::replica::ReplicaConfig;
    use std::time::Duration;

    /// One replica, caught up and healthy.
    fn replicas(replayed: u64) -> (Replicas, Instant) {
        let now = Instant::now();
        let mut replicas = Replicas::new(1, ReplicaConfig::default());
        replicas.observe(0, Lsn::new(replayed), true, now);
        (replicas, now)
    }

    #[test]
    fn the_opener_rules_out_only_what_its_readers_would_not_do() {
        // `M106.0`. The opener gates three readers on the first token, and a
        // gate closed on a statement its reader would act on loses a route
        // hint, a read-only transaction or a fixed target. Generated from
        // the words the readers look for, in any case, behind punctuation,
        // comments and quotes, so every gate is met open and closed.
        const PIECES: &[&str] = &[
            "SET",
            "set",
            "ReSeT",
            "BEGIN",
            "start",
            "SELECT",
            "transaction",
            "TRANSACTION",
            "READ",
            "ONLY",
            "pgprox.route",
            "=",
            "'replica'",
            "all",
            "(",
            ";",
            " ",
            "\n",
            "/* c */",
            "-- c\n",
            "\"x\"",
            "$1",
            "work_mem",
            "TO",
        ];
        let mut state: u64 = 0x5851_F42D_4C95_7F2D;
        for _ in 0..50_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let mut pick = state;
            let mut sql = String::new();
            for _ in 0..(pick % 7) {
                pick /= 11;
                sql.push_str(PIECES[usize::try_from(pick % PIECES.len() as u64).unwrap()]);
                sql.push(' ');
            }
            let opener = Opener::of(&sql);
            assert!(
                opener.may_assign || parse_route_assignment(&sql).is_none(),
                "{sql:?}"
            );
            assert!(
                opener.may_open_read_only || !begins_read_only_transaction(&sql),
                "{sql:?}"
            );
            assert_eq!(
                opener.begins_transaction,
                begins_transaction(&sql),
                "{sql:?}"
            );
        }
    }

    fn route(router: &mut SessionRouter, sql: &str, in_transaction: bool) -> Routed {
        let (replicas, now) = replicas(1_000);
        router.route(sql, in_transaction, &replicas, now)
    }

    /// `count` replicas, each at the replay position given, all healthy.
    fn replicas_at(replayed: &[u64]) -> (Replicas, Instant) {
        let now = Instant::now();
        let mut replicas = Replicas::new(replayed.len(), ReplicaConfig::default());
        for (index, lsn) in replayed.iter().enumerate() {
            replicas.observe(index, Lsn::new(*lsn), true, now);
        }
        (replicas, now)
    }

    fn read(router: &mut SessionRouter, replicas: &Replicas, now: Instant) -> Routed {
        router.route("SELECT 1", false, replicas, now)
    }

    /// Three caught-up replicas spread by database, with addresses for seeds.
    fn by_database(replayed: &[u64]) -> (Replicas, Instant) {
        let now = Instant::now();
        let config = ReplicaConfig {
            spread: ReadSpread::ByDatabase,
            ..ReplicaConfig::default()
        };
        let seeds = (0..replayed.len())
            .map(|i| pgprox_core::route::stable_hash(format!("replica-{i}:5432").as_bytes()))
            .collect();
        let mut replicas = Replicas::with_seeds(seeds, config);
        for (index, lsn) in replayed.iter().enumerate() {
            replicas.observe(index, Lsn::new(*lsn), true, now);
        }
        (replicas, now)
    }

    fn database(name: &str) -> u64 {
        pgprox_core::route::stable_hash(name.as_bytes())
    }

    /// Replicas 0 and 2 elsewhere, 1 in the node's zone; `spread` as given.
    fn zoned(spread: ReadSpread) -> (Replicas, Instant) {
        let now = Instant::now();
        let config = ReplicaConfig {
            spread,
            ..ReplicaConfig::default()
        };
        let seeds = (0..3)
            .map(|i| pgprox_core::route::stable_hash(format!("replica-{i}:5432").as_bytes()))
            .collect();
        let mut replicas = Replicas::with_seeds(seeds, config).with_near(vec![false, true, false]);
        for index in 0..3 {
            replicas.observe(index, Lsn::new(100), true, now);
        }
        (replicas, now)
    }

    /// Drives the zone's replica far slower than the others for `polls`.
    fn overload(replicas: &mut Replicas, polls: usize) {
        replicas.observe_rtt(0, Duration::from_millis(1));
        replicas.observe_rtt(2, Duration::from_millis(1));
        for _ in 0..polls {
            replicas.observe_rtt(1, Duration::from_millis(50));
        }
    }

    #[test]
    fn zoned_reads_stay_home_under_either_spread() {
        for spread in [ReadSpread::RoundRobin, ReadSpread::ByDatabase] {
            let (replicas, now) = zoned(spread);
            for n in 0..50 {
                let mut router = SessionRouter::for_database(database(&format!("tenant_{n}")));
                for _ in 0..3 {
                    assert_eq!(
                        read(&mut router, &replicas, now),
                        Routed::To(RouteTarget::Replica(1)),
                        "{spread:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn round_robin_spills_a_share_and_rotates_the_rest_elsewhere() {
        let (mut replicas, now) = zoned(ReadSpread::RoundRobin);
        overload(&mut replicas, 10);
        assert_eq!(replicas.spilling(), 50);
        let mut router = SessionRouter::new();
        let mut counts = [0_u32; 3];
        for _ in 0..4_000 {
            if let Routed::To(RouteTarget::Replica(index)) = read(&mut router, &replicas, now) {
                counts[index] += 1;
            }
        }
        // Half stays home, the other half rotates over both other replicas.
        assert!((1_800..=2_200).contains(&counts[1]), "{counts:?}");
        assert!(counts[0] > 800 && counts[2] > 800, "{counts:?}");
    }

    #[test]
    fn by_database_a_database_spills_whole() {
        let (mut replicas, now) = zoned(ReadSpread::ByDatabase);
        overload(&mut replicas, 6);
        assert_eq!(replicas.spilling(), 30);
        let mut spilled = 0;
        for n in 0..400 {
            let mut router = SessionRouter::for_database(database(&format!("tenant_{n}")));
            let first = read(&mut router, &replicas, now);
            for _ in 0..3 {
                assert_eq!(read(&mut router, &replicas, now), first, "a database split");
            }
            spilled += u32::from(first != Routed::To(RouteTarget::Replica(1)));
        }
        assert!(
            (80..=160).contains(&spilled),
            "{spilled} of 400 spilled at 30%"
        );
    }

    #[test]
    fn spread_by_database_every_read_of_a_database_goes_to_one_replica() {
        let (replicas, now) = by_database(&[100, 100, 100]);
        let mut first = SessionRouter::for_database(database("tenant_7"));
        let mut second = SessionRouter::for_database(database("tenant_7"));
        let home = read(&mut first, &replicas, now);
        assert!(matches!(home, Routed::To(RouteTarget::Replica(_))));
        for _ in 0..6 {
            assert_eq!(read(&mut first, &replicas, now), home, "the reads rotated");
            assert_eq!(
                read(&mut second, &replicas, now),
                home,
                "two sessions split"
            );
        }
        // And databases do not all share one replica.
        let homes: std::collections::BTreeSet<usize> = (0..64)
            .filter_map(|n| {
                let mut router = SessionRouter::for_database(database(&format!("tenant_{n}")));
                match read(&mut router, &replicas, now) {
                    Routed::To(RouteTarget::Replica(index)) => Some(index),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(homes.len(), 3, "databases did not spread: {homes:?}");
    }

    #[test]
    fn spread_by_database_a_replica_behind_the_write_hands_over_and_takes_back() {
        let (caught_up, now) = by_database(&[600, 600, 600]);
        let mut router = SessionRouter::for_database(database("tenant_7"));
        let first = read(&mut router, &caught_up, now);
        let Routed::To(RouteTarget::Replica(home)) = first else {
            unreachable!("three caught-up replicas and the read went to {first:?}")
        };
        // The database's own replica falls behind the session's write: the
        // read goes to another replica, never to the one behind.
        let mut behind = [600, 600, 600];
        behind[home] = 499;
        let (lagging, now) = by_database(&behind);
        router.record_write(Lsn::new(500));
        let elsewhere = read(&mut router, &lagging, now);
        assert!(matches!(elsewhere, Routed::To(RouteTarget::Replica(i)) if i != home));
        // Every such read goes to the same second choice, not round them.
        assert_eq!(read(&mut router, &lagging, now), elsewhere);
        // Caught up again, the database goes home.
        assert_eq!(
            read(&mut router, &caught_up, now),
            Routed::To(RouteTarget::Replica(home))
        );
        // Nobody caught up: the primary, as always.
        let (none, now) = by_database(&[1, 1, 1]);
        assert_eq!(
            read(&mut router, &none, now),
            Routed::To(RouteTarget::Primary)
        );
    }

    #[test]
    fn a_reset_keeps_the_database_only_when_asked() {
        let (replicas, now) = by_database(&[100, 100, 100]);
        let mut router = SessionRouter::for_database(database("tenant_7"));
        let home = read(&mut router, &replicas, now);
        router.reset_keeping(true);
        assert_eq!(
            router.cursor,
            SessionRouter::for_database(database("tenant_7")).cursor
        );
        assert_eq!(read(&mut router, &replicas, now), home);
        router.reset_keeping(false);
        assert_ne!(
            router.cursor,
            SessionRouter::for_database(database("tenant_7")).cursor
        );
    }

    #[test]
    fn the_router_is_no_bigger_for_knowing_its_database() {
        // Every session carries one, a hundred thousand to a node.
        assert_eq!(std::mem::size_of::<SessionRouter>(), 64);
    }

    #[test]
    fn reads_go_round_every_caught_up_replica_in_turn() {
        let (replicas, now) = replicas_at(&[100, 100, 100]);
        let mut router = SessionRouter::starting_at(0);
        let seen: Vec<Routed> = (0..6).map(|_| read(&mut router, &replicas, now)).collect();
        let to = |n| Routed::To(RouteTarget::Replica(n));
        assert_eq!(seen, [to(0), to(1), to(2), to(0), to(1), to(2)]);
    }

    #[test]
    fn the_rotation_skips_a_replica_behind_the_session_s_write() {
        // Spreading reads must never cost read-your-writes: the replica at
        // 499 is skipped every time, not merely most of the time.
        let (replicas, now) = replicas_at(&[600, 499, 700]);
        let mut router = SessionRouter::starting_at(0);
        router.record_write(Lsn::new(500));
        for _ in 0..6 {
            assert_ne!(
                read(&mut router, &replicas, now),
                Routed::To(RouteTarget::Replica(1)),
                "a read reached a replica behind the session's own write"
            );
        }
        let mut router = SessionRouter::starting_at(1);
        router.record_write(Lsn::new(500));
        assert_eq!(
            read(&mut router, &replicas, now),
            Routed::To(RouteTarget::Replica(2))
        );
        assert_eq!(
            read(&mut router, &replicas, now),
            Routed::To(RouteTarget::Replica(0))
        );
    }

    #[test]
    fn a_transaction_holds_one_replica_and_the_next_one_moves_on() {
        let (replicas, now) = replicas_at(&[100, 100]);
        let mut router = SessionRouter::starting_at(0);
        let first = router.route("BEGIN READ ONLY", false, &replicas, now);
        assert_eq!(first, Routed::To(RouteTarget::Replica(0)));
        for _ in 0..3 {
            assert_eq!(router.route("SELECT 1", true, &replicas, now), first);
        }
        router.end_transaction();
        assert_eq!(
            read(&mut router, &replicas, now),
            Routed::To(RouteTarget::Replica(1))
        );
    }

    #[test]
    fn every_session_draws_its_own_cursor() {
        // Short sessions that read once each would otherwise all land on
        // replica 0, which is exactly the skew this exists to remove. Other
        // tests make routers in parallel, so this checks that a draw happened
        // rather than which values were drawn.
        for make in [
            SessionRouter::new as fn() -> SessionRouter,
            SessionRouter::default,
            || {
                let mut reused = SessionRouter::starting_at(0);
                reused.reset();
                reused
            },
        ] {
            let before = NEXT_CURSOR.load(Ordering::Relaxed);
            let _router = make();
            assert_ne!(NEXT_CURSOR.load(Ordering::Relaxed), before);
        }
        // And two cursors one apart start two sessions on different replicas.
        let (replicas, now) = replicas_at(&[100, 100]);
        assert_ne!(
            read(&mut SessionRouter::starting_at(7), &replicas, now),
            read(&mut SessionRouter::starting_at(8), &replicas, now)
        );
    }

    #[test]
    fn a_read_on_the_primary_leaves_the_cursor_where_it_was() {
        let (replicas, now) = replicas_at(&[100, 100]);
        let mut router = SessionRouter::starting_at(1);
        assert_eq!(
            router.route("UPDATE t SET a = 1", false, &replicas, now),
            Routed::To(RouteTarget::Primary)
        );
        router.record_write(Lsn::new(50));
        assert_eq!(
            read(&mut router, &replicas, now),
            Routed::To(RouteTarget::Replica(1))
        );
    }

    #[test]
    fn a_read_goes_to_a_replica_and_a_write_to_the_primary() {
        let mut router = SessionRouter::new();
        assert_eq!(
            route(&mut router, "SELECT * FROM t", false),
            Routed::To(RouteTarget::Replica(0))
        );
        assert_eq!(
            route(&mut router, "DELETE FROM t", false),
            Routed::To(RouteTarget::Primary)
        );
    }

    #[test]
    fn a_transaction_keeps_the_target_its_first_statement_chose() {
        // A transaction spanning two servers would see different snapshots and
        // take locks in one place while releasing them in another.
        let mut router = SessionRouter::new();
        assert_eq!(
            route(&mut router, "BEGIN", false),
            Routed::To(RouteTarget::Primary),
            "BEGIN is not a read, so it opens on the primary"
        );
        assert_eq!(router.fixed_target(), Some(RouteTarget::Primary));

        // A plain SELECT inside it stays put, even though on its own it would
        // reach a replica.
        assert_eq!(
            route(&mut router, "SELECT * FROM t", true),
            Routed::To(RouteTarget::Primary),
            "a read inside a write transaction escaped to a replica"
        );

        router.end_transaction();
        assert_eq!(router.fixed_target(), None);
        assert_eq!(
            route(&mut router, "SELECT * FROM t", false),
            Routed::To(RouteTarget::Replica(0)),
            "the target stayed fixed after the transaction ended"
        );
    }

    #[test]
    fn a_read_only_transaction_reaches_a_replica_and_holds_there() {
        // The session has told the server to refuse writes for the whole
        // transaction, which is a stronger promise than the classifier can make
        // about any one statement.
        let mut router = SessionRouter::new();
        assert_eq!(
            route(&mut router, "BEGIN READ ONLY", false),
            Routed::To(RouteTarget::Replica(0))
        );
        assert_eq!(router.fixed_target(), Some(RouteTarget::Replica(0)));
        assert_eq!(
            route(&mut router, "SELECT * FROM t", true),
            Routed::To(RouteTarget::Replica(0))
        );
    }

    #[test]
    fn a_read_only_transaction_admits_a_statement_the_classifier_would_not() {
        // The promise is to the server, which will reject a write outright, so
        // it covers constructs the lexical scan cannot vouch for.
        let mut router = SessionRouter::new();
        route(&mut router, "START TRANSACTION READ ONLY", false);
        router.end_transaction();
        assert_eq!(router.fixed_target(), None);

        let mut router = SessionRouter::new();
        assert_eq!(
            route(&mut router, "BEGIN READ ONLY", false),
            Routed::To(RouteTarget::Replica(0))
        );
        assert_eq!(
            route(&mut router, "SELECT pg_catalog.nextval('s')", true),
            Routed::To(RouteTarget::Replica(0)),
            "the transaction-wide promise was not honoured"
        );
    }

    #[test]
    fn a_session_hint_is_consumed_rather_than_forwarded() {
        // The server never sees it. Forwarding it would store a value nothing
        // reads, in a second place that can disagree with this one.
        let mut router = SessionRouter::new();
        assert_eq!(
            route(&mut router, "SET pgprox.route = 'primary'", false),
            Routed::HintAccepted
        );
        assert_eq!(router.hint(), RouteHint::Primary);
        assert_eq!(
            route(&mut router, "SELECT * FROM t", false),
            Routed::To(RouteTarget::Primary),
            "the session hint was not applied"
        );

        assert_eq!(
            route(&mut router, "RESET pgprox.route", false),
            Routed::HintAccepted
        );
        assert_eq!(router.hint(), RouteHint::Auto);
        assert_eq!(
            route(&mut router, "SELECT * FROM t", false),
            Routed::To(RouteTarget::Replica(0))
        );
    }

    #[test]
    fn a_bad_hint_value_is_rejected_rather_than_swallowed() {
        let mut router = SessionRouter::new();
        assert_eq!(
            route(&mut router, "SET pgprox.route = 'relpica'", false),
            Routed::HintRejected
        );
        assert_eq!(
            router.hint(),
            RouteHint::Auto,
            "a rejected hint changed the session anyway"
        );
    }

    #[test]
    fn a_hint_followed_by_a_real_statement_forwards_both_rather_than_dropping_one() {
        // `M90.10`. The simple query protocol allows several `;`-separated
        // statements in one message. `parse_route_assignment` used to match
        // `RESET pgprox.route` (or a `SET` whose value happened to trail off
        // into more SQL) regardless of what followed it in the same message,
        // consumed the whole thing as the hint, and the statement after it
        // was never classified, routed, or sent anywhere — silently, with
        // the client told nothing beyond an ordinary `ReadyForQuery`.
        //
        // Once `parse_route_assignment` no longer matches, this reaches
        // ordinary classification, which already combines multiple
        // statements correctly (`classify`'s own doctest covers exactly this
        // shape) — a write anywhere in the message makes the whole thing a
        // write, so it reaches the primary and the server itself runs both
        // statements, rather than this proxy running neither.
        let mut router = SessionRouter::new();
        assert_eq!(
            route(&mut router, "RESET pgprox.route; DELETE FROM t", false),
            Routed::To(RouteTarget::Primary),
            "a statement after a RESET hint was swallowed rather than forwarded"
        );
        assert_eq!(
            route(
                &mut router,
                "SET pgprox.route = 'primary'; DELETE FROM t",
                false
            ),
            Routed::To(RouteTarget::Primary),
            "a statement after a SET hint was swallowed rather than forwarded"
        );
    }

    #[test]
    fn a_statement_comment_outranks_the_session_setting() {
        // The more specific of the two wins, which is what lets an ORM override
        // a connection-wide default for one query.
        let mut router = SessionRouter::new();
        route(&mut router, "SET pgprox.route = 'primary'", false);
        assert_eq!(
            route(&mut router, "/* pgprox:replica */ SELECT * FROM t", false),
            Routed::To(RouteTarget::Replica(0))
        );
        assert_eq!(
            router.hint(),
            RouteHint::Primary,
            "a per-statement comment changed the session"
        );
    }

    #[test]
    fn a_hint_still_cannot_send_a_write_to_a_replica() {
        let mut router = SessionRouter::new();
        route(&mut router, "SET pgprox.route = 'replica'", false);
        assert_eq!(
            route(&mut router, "DELETE FROM t", false),
            Routed::To(RouteTarget::Primary)
        );
        assert_eq!(
            route(
                &mut router,
                "/* pgprox:replica */ UPDATE t SET a = 1",
                false
            ),
            Routed::To(RouteTarget::Primary)
        );
    }

    #[test]
    fn a_write_keeps_later_reads_off_replicas_that_have_not_caught_up() {
        // Read-your-writes across statements, which is what the watermark is
        // for and why it outlives the transaction that set it.
        let now = Instant::now();
        let mut lagging = Replicas::new(1, ReplicaConfig::default());
        lagging.observe(0, Lsn::new(499), true, now);

        let mut router = SessionRouter::new();
        router.record_write(Lsn::new(500));
        assert_eq!(
            router.route("SELECT * FROM t", false, &lagging, now),
            Routed::To(RouteTarget::Primary),
            "a session read from a replica behind its own write"
        );

        lagging.observe(0, Lsn::new(500), true, now);
        assert_eq!(
            router.route("SELECT * FROM t", false, &lagging, now),
            Routed::To(RouteTarget::Replica(0))
        );
    }

    #[test]
    fn a_write_is_reported_until_its_position_is_known() {
        // The caller has to ask the primary where the write landed, and the
        // classifier is the only thing that knows there was one. A session
        // whose write went unreported reads its own writes only by luck.
        let mut router = SessionRouter::new();
        let replicas = Replicas::new(1, ReplicaConfig::default());
        let now = Instant::now();

        assert!(!router.wrote());
        router.route("SELECT 1", false, &replicas, now);
        assert!(!router.wrote(), "a read was reported as a write");

        router.route("INSERT INTO t VALUES (1)", false, &replicas, now);
        assert!(router.wrote());

        router.record_write(Lsn::new(500));
        assert!(
            !router.wrote(),
            "the write was still outstanding after it was recorded"
        );
    }

    #[test]
    fn a_write_after_begin_is_still_reported() {
        // The ordinary shape of a write transaction: `BEGIN` fixes the target
        // and is not itself a write, so the write is the *second* statement.
        // The short-circuit that keeps the target fixed must not also freeze
        // `wrote` at whatever the first statement was, or this, the most
        // common transaction pattern there is, never reports its write and
        // the caller never records where it landed.
        let mut router = SessionRouter::new();
        let replicas = Replicas::new(1, ReplicaConfig::default());
        let now = Instant::now();

        assert_eq!(
            router.route("BEGIN", false, &replicas, now),
            Routed::To(RouteTarget::Primary)
        );
        assert!(!router.wrote(), "BEGIN alone was reported as a write");

        assert_eq!(
            router.route("UPDATE t SET a = 1", true, &replicas, now),
            Routed::To(RouteTarget::Primary),
            "the target should stay fixed to what BEGIN chose"
        );
        assert!(
            router.wrote(),
            "a write as the transaction's second statement went unreported"
        );

        router.record_write(Lsn::new(500));
        assert!(!router.wrote());
    }

    #[test]
    fn a_write_whose_position_probe_failed_keeps_the_next_read_on_the_primary() {
        // The probe that turns `wrote` off runs on the same connection right
        // after commit, and it can fail there — a primary failover or a reset
        // landing in that exact window. When it does, `record_write` is never
        // called: `wrote` stays true and the watermark stays exactly where it
        // was, which for a session's first-ever write is `None`, the same
        // value a session that never wrote anything at all would show. Without
        // `wrote` in the decision, that makes the two indistinguishable and
        // this session reads its own uncommitted-as-far-as-anyone-knows write
        // off a replica that never got it, straight past the classifier
        // outright refusing to serve one that just wrote.
        let mut router = SessionRouter::new();

        route(&mut router, "BEGIN", false);
        route(&mut router, "UPDATE t SET a = 1", true);
        router.end_transaction();
        assert!(
            router.wrote(),
            "the write's position was never recorded, so it must still be pending"
        );
        assert_eq!(router.watermark().get(), None, "no probe ever succeeded");

        assert_eq!(
            route(&mut router, "SELECT * FROM t", false),
            Routed::To(RouteTarget::Primary),
            "an unconfirmed write let the next read reach a replica"
        );
    }

    #[test]
    fn a_write_settled_without_replicas_clears_wrote_and_leaves_the_watermark() {
        // `M109.3`. A grant with no replicas never asks the primary for its
        // WAL position, so nothing advances the watermark; the write still has
        // to stop reading as unsettled, or the query cache refuses this session
        // for the rest of its life.
        let mut router = SessionRouter::new();
        let replicas = Replicas::new(0, ReplicaConfig::default());
        let _ = router.route("UPDATE t SET a = 1", false, &replicas, Instant::now());
        assert!(router.wrote());

        router.settle_write_without_replicas();
        assert!(!router.wrote(), "the write still read as unsettled");
        assert_eq!(router.watermark().get(), None, "the watermark moved");
    }

    #[test]
    fn a_read_only_transaction_never_bothers_classifying_for_wrote() {
        // The server itself refuses a write here, so there is nothing to
        // classify and no reason to pay for it.
        let mut router = SessionRouter::new();
        let replicas = Replicas::new(1, ReplicaConfig::default());
        let now = Instant::now();

        router.route("BEGIN READ ONLY", false, &replicas, now);
        router.route("SELECT * FROM t", true, &replicas, now);
        assert!(
            !router.wrote(),
            "a read-only transaction's statement was reported as a write"
        );
    }

    #[test]
    fn the_watermark_survives_the_transaction_that_set_it() {
        let mut router = SessionRouter::new();
        router.record_write(Lsn::new(500));
        router.end_transaction();
        assert_eq!(
            router.watermark().get(),
            Some(Lsn::new(500)),
            "the floor was cleared with the transaction"
        );
    }

    #[test]
    fn a_pinned_session_stays_on_the_primary() {
        let mut router = SessionRouter::new();
        router.set_pinned(true);
        assert!(router.is_pinned());
        assert_eq!(
            route(&mut router, "SELECT * FROM t", false),
            Routed::To(RouteTarget::Primary)
        );

        // Even with a hint asking otherwise.
        route(&mut router, "SET pgprox.route = 'replica'", false);
        assert_eq!(
            route(&mut router, "SELECT * FROM t", false),
            Routed::To(RouteTarget::Primary)
        );
    }

    #[test]
    fn no_healthy_replica_means_the_primary() {
        let now = Instant::now();
        let empty = Replicas::new(0, ReplicaConfig::default());
        let mut router = SessionRouter::new();
        assert_eq!(
            router.route("SELECT * FROM t", false, &empty, now),
            Routed::To(RouteTarget::Primary)
        );
    }

    #[test]
    fn reset_returns_the_session_to_a_fresh_one() {
        // A pooled client connection handed to a new client must not inherit
        // the last one's watermark or hint.
        let mut router = SessionRouter::new();
        router.record_write(Lsn::new(500));
        route(&mut router, "SET pgprox.route = 'primary'", false);
        router.set_pinned(true);

        router.reset();
        assert_eq!(router.watermark().get(), None);
        assert_eq!(router.hint(), RouteHint::Auto);
        assert!(!router.is_pinned());
        assert_eq!(router.fixed_target(), None);
    }

    #[test]
    fn a_transaction_opened_without_begin_still_fixes_its_target() {
        // The status byte is authoritative. A transaction can open in ways a
        // text scan does not see, and the first statement routed under it is
        // still the one that decides.
        let mut router = SessionRouter::new();
        assert_eq!(
            route(&mut router, "SELECT * FROM t", true),
            Routed::To(RouteTarget::Replica(0))
        );
        assert_eq!(router.fixed_target(), Some(RouteTarget::Replica(0)));
        assert_eq!(
            route(&mut router, "SELECT * FROM other", true),
            Routed::To(RouteTarget::Replica(0))
        );
    }

    #[test]
    fn a_hint_comment_before_begin_does_not_hide_the_transaction() {
        // `begins_transaction` used to read `sql.split_whitespace().next()`,
        // which returns a leading comment's own `/*` or `--` rather than
        // skipping past it. This crate's `hints` module documents exactly
        // that shape as a per-statement routing hint, so a client following
        // its own documentation — `/* pgprox:primary */ BEGIN` — had its
        // `BEGIN` go unrecognised, the target never fixed, and the second
        // statement of the same explicit transaction free to land somewhere
        // else, which this module's own comment says has no coherent
        // semantics.
        for sql in [
            "/* pgprox:primary */ BEGIN",
            "-- pgprox:primary\nBEGIN",
            "/* pgprox:primary */ START TRANSACTION",
        ] {
            let mut router = SessionRouter::new();
            route(&mut router, sql, false);
            assert!(
                router.fixed_target().is_some(),
                "{sql:?} did not fix a target"
            );
        }
    }

    #[test]
    fn a_single_statement_outside_a_transaction_fixes_nothing() {
        // Its implicit transaction ends at the same ReadyForQuery that releases
        // the connection, so there is nothing to remember.
        let mut router = SessionRouter::new();
        route(&mut router, "SELECT * FROM t", false);
        assert_eq!(router.fixed_target(), None);
    }

    #[test]
    fn routing_reuses_its_states_buffer_across_statements() {
        // The route decision is a declared hot path, and for an autocommit
        // workload it runs per statement rather than per transaction. The
        // buffer's capacity surviving is what makes that allocation-free after
        // the first statement.
        let (replicas, now) = replicas(1_000);
        let mut router = SessionRouter::new();

        router.route("SELECT 1", false, &replicas, now);
        let capacity = router.states.capacity();
        assert!(capacity > 0, "nothing was buffered");

        for _ in 0..100 {
            router.route("SELECT 1", false, &replicas, now);
        }
        assert_eq!(
            router.states.capacity(),
            capacity,
            "the buffer was reallocated per statement"
        );
        assert_eq!(router.states.len(), 1, "stale entries survived a refill");
    }

    #[test]
    fn resetting_a_session_keeps_the_buffer_it_paid_for() {
        // A pooled client connection handed to a new client should not pay for
        // the allocation again; the contents are overwritten before any read.
        let (replicas, now) = replicas(1_000);
        let mut router = SessionRouter::new();
        router.route("SELECT 1", false, &replicas, now);
        let capacity = router.states.capacity();

        router.reset();
        assert_eq!(router.states.capacity(), capacity);
        assert_eq!(router.watermark().get(), None, "reset did not reset");
    }

    #[test]
    fn the_stateless_router_applies_the_shared_rule() {
        use pgprox_core::route::Router as _;

        let now = Instant::now();
        let (replicas, _) = replicas(1_000);
        let states = replicas.states(now);

        let router = StatelessRouter;
        let read = RouteCtx {
            class: StmtClass::ReadOnly,
            ..RouteCtx::default()
        };
        assert_eq!(router.route(&read, &states), RouteTarget::Replica(0));

        let write = RouteCtx {
            class: StmtClass::Write,
            ..RouteCtx::default()
        };
        assert_eq!(router.route(&write, &states), RouteTarget::Primary);
    }
}
