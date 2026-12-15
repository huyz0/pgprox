//! One frame in, one decision out.
//!
//! This is the join the rest of the project was built for. Four machines meet
//! here and none of them knew about the others:
//!
//! - `pgprox_proto::SessionState` says whether *this moment* is safe to
//!   release at: transaction status, extended-query sequence, COPY.
//! - `pgprox_pool::PinState` says whether *any* moment is, which is a
//!   different question and never resolves itself.
//! - `pgprox_route::SessionRouter` says where a statement goes.
//! - The connection this session is holding, if it is holding one.
//!
//! # The release rule
//!
//! Release only at `ReadyForQuery('I')`, with no extended-query sequence
//! outstanding, with no COPY in flight, and only when the session is not
//! pinned. Never from the SQL text. `COMMIT` is not the signal; the status
//! byte the server sent back is, because a `COMMIT` inside a failed
//! transaction does not commit and a text scan cannot tell.
//!
//! # What this module does not do
//!
//! It does not acquire, release, read, or write. It says which of those the
//! shell should do. The shell reports back what happened, through
//! [`Relay::acquired`] and [`Relay::released`], because an acquire can fail
//! and a machine that assumed otherwise would believe it holds a connection it
//! does not.

use std::time::Instant;

use pgprox_core::route::RouteTarget;
use pgprox_pool::pin::{PinReason, PinState, Replayable};
use pgprox_proto::backend::{BackendMessage, TxStatus};
use pgprox_proto::frontend::FrontendMessage;
use pgprox_proto::session::SessionState;
use pgprox_route::Scanned;
use pgprox_route::replica::Replicas;
use pgprox_route::router::{Routed, SessionRouter};

/// The one scan of a frame's SQL, for a `Query` or a `Parse`.
///
/// Every reader of a statement's text on the relay's path takes its answer
/// from this rather than lexing again. `M102.0`.
#[must_use]
pub fn scan_of(message: &FrontendMessage<'_>) -> Option<Scanned> {
    match message {
        FrontendMessage::Query { sql } | FrontendMessage::Parse { sql, .. } => {
            Some(pgprox_route::scan(sql))
        }
        _ => None,
    }
}

/// What the shell should do with a client frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientAction {
    /// Send it upstream, acquiring a connection to `target` first if `acquire`.
    Send {
        /// Where it goes.
        target: RouteTarget,
        /// Whether a connection has to be acquired before it can.
        acquire: bool,
    },
    /// Answer the client here. The server never sees this statement.
    ///
    /// A `SET pgprox.route` is about the session rather than about the
    /// database, and forwarding it would make Postgres reject it.
    Answer(Routed),
    /// The client asked to end the session.
    Close,
}

/// The result of one client frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientOutcome {
    /// What to do.
    pub action: ClientAction,
    /// Set when this frame is the one that pinned the session, so
    /// `pgprox_pin_total{reason}` is incremented exactly once per session.
    pub pinned: Option<PinReason>,
}

/// The result of one server frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerOutcome {
    /// Whether the upstream connection may now go back to the pool.
    pub release: bool,
    /// Set when this frame pinned the session, which a `NotificationResponse`
    /// can do without the client ever issuing `LISTEN`.
    pub pinned: Option<PinReason>,
}

/// The per-session relay decision machine.
#[derive(Debug, Default)]
pub struct Relay {
    session: SessionState,
    pin: PinState,
    router: SessionRouter,
    /// What the held connection is *for*, so the next statement can tell
    /// whether it still belongs there — not just whether something is held.
    ///
    /// Outside an explicit transaction the router decides fresh per
    /// statement (`pgprox-route`'s own rule: one decision per transaction,
    /// and an autocommit statement is its own). Extended-query pipelining
    /// can send a second statement before the first one's `Sync`, so the
    /// connection from the first statement is still held when the second is
    /// classified — and if that one pins, or otherwise routes somewhere
    /// else, a shell that only asked "is anything held" would send it to the
    /// wrong connection instead of acquiring the right one. `M90`, cycle 6.
    held: Option<RouteTarget>,
}

impl Relay {
    /// A relay for a session that has just authenticated.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A relay for a session on the database whose
    /// [`pgprox_core::route::stable_hash`] is `database`, for replicas spread
    /// by database. See [`SessionRouter::for_database`] and ADR 0042.
    #[must_use]
    pub fn for_database(database: u64) -> Self {
        Self {
            router: SessionRouter::for_database(database),
            ..Self::default()
        }
    }

    /// Whether the session holds an upstream connection.
    #[must_use]
    pub const fn is_holding(&self) -> bool {
        self.held.is_some()
    }

    /// Whether the session is pinned, and why.
    #[must_use]
    pub const fn pin_reason(&self) -> Option<PinReason> {
        self.pin.reason()
    }

    /// The protocol state, for anything that needs to ask why a connection is
    /// being held.
    #[must_use]
    pub const fn session(&self) -> &SessionState {
        &self.session
    }

    /// Whether a write has been routed whose position is not yet known.
    ///
    /// The shell asks the primary where it landed and feeds the answer back
    /// through [`Self::record_write`]. Until it does, the session's reads keep
    /// going to the primary, which is the safe direction.
    #[must_use]
    pub const fn wrote(&self) -> bool {
        self.router.wrote()
    }

    /// Records where the session's writes have reached.
    pub fn record_write(&mut self, lsn: pgprox_core::ids::Lsn) {
        self.router.record_write(lsn);
    }

    /// Settles the session's writes without a position, for a grant with no
    /// replicas: every read goes to the primary that took them. See
    /// [`pgprox_route::router::SessionRouter::settle_write_without_replicas`].
    pub const fn settle_write_without_replicas(&mut self) {
        self.router.settle_write_without_replicas();
    }

    /// Records that the shell acquired the connection it was told to, for
    /// `target`.
    pub const fn acquired(&mut self, target: RouteTarget) {
        self.held = Some(target);
    }

    /// Records that the shell returned the connection to the pool.
    pub const fn released(&mut self) {
        self.held = None;
    }

    /// Records that the held connection died and the session goes on without
    /// it, between transactions as far as any connection is concerned.
    ///
    /// `M111.5`, ADR 0034. The protocol state goes back to idle, since the
    /// exchange it tracked was with a server that is gone and the shell
    /// answers the client itself; the transaction's fixed route ends with it.
    /// The pin and the watermark stay: a pinned session ends rather than
    /// reaching here, and the watermark is still a valid lower bound across a
    /// promotion.
    pub fn lost_upstream(&mut self) {
        self.session = SessionState::new();
        self.router.end_transaction();
        self.held = None;
    }

    /// Records the runtime settings the client packed into `options`.
    ///
    /// libpq puts `-c name=value` there, and `search_path` is the one that
    /// matters: it decides which schema an unqualified table name resolves to,
    /// so a session running under the pooled connection's default instead of
    /// its own reads the wrong tables and says nothing.
    ///
    /// `M20.2`. These were parsed into `StartupInfo::options` and read by
    /// nothing but the test beside it, so a connection-string `search_path` was
    /// silently dropped.
    ///
    /// # Why this pins rather than refusing
    ///
    /// pgbouncer refuses the client outright for a startup setting it cannot
    /// track, and it is right to: it has no way to keep one. This proxy does.
    /// A setting outside the replayable allowlist arriving here is the same
    /// thing as the `SET` of one arriving later, and [`PinReason::
    /// UnreplayableSet`] already covers that: the session keeps one connection
    /// and gets its setting. Refusing would be giving up a capability the
    /// design has.
    ///
    /// Every setting is recorded, including the ones that pin. Recording is
    /// what makes them reach the connection at all, and pinning is what makes
    /// once be enough.
    pub fn on_startup_settings<'a>(
        &mut self,
        settings: impl IntoIterator<Item = (&'a str, &'a str)>,
        params: &mut pgprox_pool::params::SessionParams,
    ) -> Option<PinReason> {
        let mut pinned = None;
        for (name, value) in settings {
            params.record_default(name, value);
            if !Replayable::DEFAULT.contains(&name.trim().to_ascii_lowercase())
                && self.pin.pin(PinReason::UnreplayableSet)
            {
                pinned = Some(PinReason::UnreplayableSet);
            }
        }
        if pinned.is_some() {
            self.router.set_pinned(true);
        }
        pinned
    }

    /// Feeds in one client frame.
    pub fn on_client(
        &mut self,
        message: &FrontendMessage<'_>,
        replicas: &Replicas,
        now: Instant,
    ) -> ClientOutcome {
        let scanned = scan_of(message);
        self.on_client_scanned(message, scanned.as_ref(), replicas, || now)
    }

    /// Feeds in one client frame whose SQL, if it carries any, is already
    /// scanned.
    ///
    /// `scanned` must be [`scan_of`] for `message`. The proxy scans once per
    /// frame and hands the same answer to the parameter memories as well as
    /// here, which is the point of `M102.0`.
    ///
    /// `now` is asked only for a frame that is routed, which is one with SQL
    /// of its own. `M107.5`: the proxy read the clock for every frame, five an
    /// extended-protocol transaction, and four of them were thrown away by the
    /// frames that go wherever their statement went.
    pub fn on_client_scanned(
        &mut self,
        message: &FrontendMessage<'_>,
        scanned: Option<&Scanned>,
        replicas: &Replicas,
        now: impl FnOnce() -> Instant,
    ) -> ClientOutcome {
        debug_assert_eq!(
            scanned.copied(),
            scan_of(message),
            "a scan of another frame"
        );
        if matches!(message, FrontendMessage::Terminate) {
            return ClientOutcome {
                action: ClientAction::Close,
                pinned: None,
            };
        }

        self.session.on_frontend(message);

        let sql = match message {
            FrontendMessage::Query { sql } | FrontendMessage::Parse { sql, .. } => Some(*sql),
            _ => None,
        };

        let Some(sql) = sql else {
            // Bind, Execute, Describe, Close, Sync, Flush, CopyData and the
            // rest carry no SQL to classify. They belong to the statement that
            // came before them, so they go wherever it went.
            return self.forward_without_routing();
        };

        // A statement with no word the pin rule acts on cannot pin, so the
        // rule's own pass is skipped: see `Facts::may_pin`.
        let scanned = scanned.copied().unwrap_or_else(|| pgprox_route::scan(sql));
        let pinned = if scanned.facts.may_pin() {
            self.pin.observe_statement(sql, Replayable::DEFAULT)
        } else {
            None
        };
        if pinned.is_some() {
            // The router has to know: a pinned session is bound to one
            // connection, and that connection is on the primary.
            self.router.set_pinned(true);
        }

        let in_transaction = matches!(self.session.tx_status(), TxStatus::InTransaction);
        match self
            .router
            .route_classified(sql, scanned.class, in_transaction, replicas, now())
        {
            Routed::To(target) => ClientOutcome {
                action: ClientAction::Send {
                    target,
                    // Not just "is nothing held": a pipelined statement can
                    // route somewhere the *held* connection is not, before
                    // the first statement's `Sync` ever gives the shell a
                    // chance to release it. Comparing against what is
                    // actually held, rather than only whether anything is,
                    // is what makes the shell reacquire there instead of
                    // sending a pinned or rerouted statement to a connection
                    // for a different target.
                    acquire: self.held != Some(target),
                },
                pinned,
            },
            answered => ClientOutcome {
                action: ClientAction::Answer(answered),
                pinned,
            },
        }
    }

    /// Where a frame with no SQL of its own goes.
    fn forward_without_routing(&mut self) -> ClientOutcome {
        ClientOutcome {
            action: ClientAction::Send {
                // Wherever the statement before it went, which is what is
                // held. `M97.7`: this said the primary whatever was held, so
                // a `Describe` after a `Parse` that had gone to a replica
                // took a primary connection, the `Parse`'s answer was left
                // unread on the replica's, and the statement was parsed
                // again on the primary to describe it. asyncpg, which
                // prepares with `Parse`, `Describe`, `Flush`, lost its
                // `ParseComplete` and then waited on the replica forever.
                //
                // The primary is the conservative answer for a session that
                // somehow has no connection and no statement to classify. A
                // frame arriving here with nothing held is a driver doing
                // something unusual rather than a case worth guessing at.
                target: self.held.unwrap_or(RouteTarget::Primary),
                acquire: self.held.is_none(),
            },
            pinned: None,
        }
    }

    /// Feeds in one server frame.
    pub fn on_server(&mut self, message: &BackendMessage<'_>) -> ServerOutcome {
        self.session.on_backend(message);

        let pinned = match message {
            // A session can receive notifications it never asked for, from a
            // trigger or another session's NOTIFY. It is still bound to the
            // backend that delivered them.
            BackendMessage::NotificationResponse { .. } => self.pin.observe_notification(),
            _ => None,
        };
        if pinned.is_some() {
            self.router.set_pinned(true);
        }

        if let BackendMessage::ReadyForQuery(status) = message
            && matches!(status, TxStatus::Idle)
        {
            self.router.end_transaction();
        }

        ServerOutcome {
            // is_releasable answers the "is this moment safe" half. The pin
            // answers the "is any moment safe" half. Both, or the connection
            // stays where it is.
            release: self.held.is_some() && self.session.is_releasable() && !self.pin.is_pinned(),
            pinned,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use pgprox_proto::backend::TxStatus;
    use pgprox_route::replica::ReplicaConfig;

    fn replicas() -> Replicas {
        // No replicas: this module's subject is the release rule, and every
        // route resolves to the primary so the assertions are about holding
        // rather than about routing, which pgprox-route already tests.
        Replicas::new(0, ReplicaConfig::default())
    }

    fn query(sql: &str) -> FrontendMessage<'_> {
        FrontendMessage::Query { sql }
    }

    fn ready(status: TxStatus) -> BackendMessage<'static> {
        BackendMessage::ReadyForQuery(status)
    }

    /// A frame that carries no SQL, so it routes by what came before it.
    fn sync() -> FrontendMessage<'static> {
        FrontendMessage::Sync
    }

    /// Runs a statement to its `ReadyForQuery`, returning whether it released.
    fn round_trip(relay: &mut Relay, sql: &str, ends_at: TxStatus) -> bool {
        let outcome = relay.on_client(&query(sql), &replicas(), Instant::now());
        if let ClientAction::Send {
            acquire: true,
            target,
        } = outcome.action
        {
            relay.acquired(target);
        }
        let released = relay.on_server(&ready(ends_at)).release;
        if released {
            relay.released();
        }
        released
    }

    #[test]
    fn a_frame_carrying_sql_is_scanned_once_and_one_without_is_not() {
        // `M102.8`. The shell takes every reading of a statement from this
        // scan, so it has to be `scan`'s answer for both frames that carry
        // SQL, and nothing for a frame that carries none.
        for sql in ["SET search_path = a", "SELECT 1"] {
            let parse = FrontendMessage::Parse {
                statement: "",
                sql,
                param_types: &[],
            };
            for message in [query(sql), parse] {
                let scanned = scan_of(&message).expect("a frame with SQL was not scanned");
                let expected = pgprox_route::scan(sql);
                assert_eq!(scanned.class, expected.class, "{sql:?}");
                assert_eq!(scanned.facts, expected.facts, "{sql:?}");
            }
        }
        assert!(scan_of(&sync()).is_none());
    }

    #[test]
    fn a_first_statement_acquires_and_an_idle_ready_releases() {
        let mut relay = Relay::new();
        let outcome = relay.on_client(&query("SELECT 1"), &replicas(), Instant::now());

        assert_eq!(
            outcome.action,
            ClientAction::Send {
                target: RouteTarget::Primary,
                acquire: true,
            }
        );
        relay.acquired(RouteTarget::Primary);
        assert!(relay.on_server(&ready(TxStatus::Idle)).release);
    }

    #[test]
    fn a_write_stays_outstanding_until_its_position_comes_back() {
        // What `wrote` is for. The shell reads it to decide whether to ask the
        // primary where the write landed, and until the answer arrives the
        // session's reads stay on the primary. Nothing asserted either end of
        // it here, so a `wrote` stuck at true would have pinned every session
        // to the primary for good and one stuck at false would have sent the
        // next read to a replica that has not caught up.
        let mut relay = Relay::new();
        assert!(!relay.wrote());

        round_trip(&mut relay, "SELECT 1", TxStatus::Idle);
        assert!(!relay.wrote(), "a read is not a write");

        round_trip(&mut relay, "UPDATE t SET a = 1", TxStatus::Idle);
        assert!(relay.wrote());

        relay.record_write("16/B374D848".parse().unwrap());
        assert!(!relay.wrote());
    }

    #[test]
    fn a_released_connection_is_acquired_again_for_the_next_statement() {
        // `released` is half of a pair and only `acquired` was ever checked.
        // A release the relay does not record leaves it believing it still
        // holds a connection, so the next statement is sent with no acquire
        // and lands on nothing.
        let mut relay = Relay::new();
        assert!(round_trip(&mut relay, "SELECT 1", TxStatus::Idle));
        assert!(!relay.is_holding());

        let outcome = relay.on_client(&query("SELECT 2"), &replicas(), Instant::now());
        assert_eq!(
            outcome.action,
            ClientAction::Send {
                target: RouteTarget::Primary,
                acquire: true,
            }
        );
    }

    #[test]
    fn a_frame_with_no_sql_acquires_only_when_nothing_is_held() {
        // Bind, Execute, Sync and the rest carry nothing to classify, so they
        // follow the statement before them. That still leaves the acquire
        // decision, and it is the opposite of what is held: a session with no
        // connection needs one, and one that has a connection must not take a
        // second.
        let mut relay = Relay::new();
        let outcome = relay.on_client(&sync(), &replicas(), Instant::now());
        assert_eq!(
            outcome.action,
            ClientAction::Send {
                target: RouteTarget::Primary,
                acquire: true,
            }
        );

        relay.acquired(RouteTarget::Primary);
        let outcome = relay.on_client(&sync(), &replicas(), Instant::now());
        assert_eq!(
            outcome.action,
            ClientAction::Send {
                target: RouteTarget::Primary,
                acquire: false,
            }
        );
    }

    #[test]
    fn a_frame_with_no_sql_follows_a_statement_to_the_replica_it_went_to() {
        // `M97.7`, from asyncpg in the driver matrix. `Parse` routed to a
        // replica, and the `Describe` after it, which carries no SQL, was sent
        // to the primary: a second connection mid-sequence, with the first
        // one's answer never read.
        let mut relay = Relay::new();
        let replicas = replicas_with_one_healthy();

        let parse = relay.on_client(&query("SELECT 1"), &replicas, Instant::now());
        assert_eq!(
            parse.action,
            ClientAction::Send {
                target: RouteTarget::Replica(0),
                acquire: true,
            }
        );
        relay.acquired(RouteTarget::Replica(0));

        let describe = relay.on_client(&sync(), &replicas, Instant::now());
        assert_eq!(
            describe.action,
            ClientAction::Send {
                target: RouteTarget::Replica(0),
                acquire: false,
            },
            "a frame with no SQL left the connection its statement went to"
        );
    }

    #[test]
    fn a_connection_is_never_released_mid_transaction() {
        // The rule the whole design rests on. Released here and the next
        // client gets a connection with an open transaction on it.
        let mut relay = Relay::new();
        assert!(!round_trip(&mut relay, "BEGIN", TxStatus::InTransaction));
        assert!(relay.is_holding());
        assert!(!round_trip(
            &mut relay,
            "UPDATE t SET a = 1",
            TxStatus::InTransaction
        ));
        assert!(relay.is_holding());
        assert!(round_trip(&mut relay, "COMMIT", TxStatus::Idle));
    }

    #[test]
    fn a_failed_transaction_holds_until_it_is_rolled_back() {
        // 'E' is not 'I'. A connection released here carries an aborted
        // transaction into somebody else's session.
        let mut relay = Relay::new();
        round_trip(&mut relay, "BEGIN", TxStatus::InTransaction);
        assert!(!round_trip(&mut relay, "SELECT nope", TxStatus::Failed));
        assert!(relay.is_holding());
        assert!(round_trip(&mut relay, "ROLLBACK", TxStatus::Idle));
    }

    #[test]
    fn a_commit_that_did_not_commit_does_not_release() {
        // The reason the status byte is authoritative and the SQL text is not:
        // COMMIT inside a failed transaction rolls back, and the text says
        // nothing about that.
        let mut relay = Relay::new();
        round_trip(&mut relay, "BEGIN", TxStatus::InTransaction);
        round_trip(&mut relay, "SELECT nope", TxStatus::Failed);
        assert!(
            !round_trip(&mut relay, "COMMIT", TxStatus::Failed),
            "released on the word COMMIT rather than on the status byte"
        );
    }

    #[test]
    fn an_extended_sequence_holds_until_sync_comes_back() {
        let mut relay = Relay::new();
        let outcome = relay.on_client(
            &FrontendMessage::Parse {
                statement: "s1",
                sql: "SELECT 1",
                param_types: &[],
            },
            &replicas(),
            Instant::now(),
        );
        assert!(matches!(
            outcome.action,
            ClientAction::Send { acquire: true, .. }
        ));
        relay.acquired(RouteTarget::Primary);

        for message in [
            FrontendMessage::Bind {
                portal: "",
                statement: "s1",
            },
            FrontendMessage::Execute {
                portal: "",
                max_rows: 0,
            },
        ] {
            relay.on_client(&message, &replicas(), Instant::now());
        }

        // A Flush is not the end of a sequence, and the server's answer to it
        // is not a ReadyForQuery. Nothing may be released here.
        relay.on_client(&FrontendMessage::Flush, &replicas(), Instant::now());
        assert!(!relay.on_server(&BackendMessage::EmptyQueryResponse).release);

        relay.on_client(&FrontendMessage::Sync, &replicas(), Instant::now());
        assert!(relay.on_server(&ready(TxStatus::Idle)).release);
    }

    #[test]
    fn a_pinned_session_never_releases_however_idle_it_looks() {
        let mut relay = Relay::new();
        let outcome = relay.on_client(&query("LISTEN channel"), &replicas(), Instant::now());

        assert_eq!(outcome.pinned, Some(PinReason::Listen));
        relay.acquired(RouteTarget::Primary);
        assert!(!relay.on_server(&ready(TxStatus::Idle)).release);
        assert!(!round_trip(&mut relay, "SELECT 1", TxStatus::Idle));
        assert!(relay.is_holding());
    }

    #[test]
    fn a_notification_pins_a_session_that_never_asked_for_one() {
        // A trigger, or another session's NOTIFY. The session is bound to the
        // backend that delivered it whether or not it issued LISTEN.
        let mut relay = Relay::new();
        relay.on_client(&query("SELECT 1"), &replicas(), Instant::now());
        relay.acquired(RouteTarget::Primary);

        let outcome = relay.on_server(&BackendMessage::NotificationResponse {
            process_id: 42,
            channel: "c",
            payload: "",
        });
        assert_eq!(outcome.pinned, Some(PinReason::Listen));
        assert!(!relay.on_server(&ready(TxStatus::Idle)).release);
    }

    #[test]
    fn a_session_is_reported_as_pinned_exactly_once() {
        // The value is a metric increment. Reporting it per statement would
        // make pgprox_pin_total count statements rather than sessions.
        let mut relay = Relay::new();
        let first = relay.on_client(&query("LISTEN c"), &replicas(), Instant::now());
        let second = relay.on_client(&query("LISTEN d"), &replicas(), Instant::now());

        assert_eq!(first.pinned, Some(PinReason::Listen));
        assert_eq!(second.pinned, None);
        assert_eq!(relay.pin_reason(), Some(PinReason::Listen));
    }

    #[test]
    fn a_copy_holds_the_connection_and_gives_it_back_at_the_end() {
        // The distinction M6.5 removed from the pool: a COPY holds while it
        // runs and releases when it ends. A pin would keep the connection for
        // the session's life.
        let mut relay = Relay::new();
        relay.on_client(&query("COPY t FROM STDIN"), &replicas(), Instant::now());
        relay.acquired(RouteTarget::Primary);

        assert!(!relay.on_server(&BackendMessage::CopyInResponse).release);
        assert_eq!(relay.pin_reason(), None, "a COPY pinned the session");

        relay.on_client(&FrontendMessage::CopyDone, &replicas(), Instant::now());
        assert!(relay.on_server(&ready(TxStatus::Idle)).release);
    }

    #[test]
    fn a_route_hint_is_answered_here_rather_than_forwarded() {
        // Postgres would reject SET pgprox.route as an unknown parameter, so
        // forwarding it would turn a supported feature into an error.
        let mut relay = Relay::new();
        let outcome = relay.on_client(
            &query("SET pgprox.route = 'replica'"),
            &replicas(),
            Instant::now(),
        );

        assert_eq!(outcome.action, ClientAction::Answer(Routed::HintAccepted));
        assert!(
            !relay.is_holding(),
            "a statement the server never sees acquired a connection"
        );
    }

    #[test]
    fn a_typo_in_a_route_hint_is_reported_rather_than_ignored() {
        let mut relay = Relay::new();
        let outcome = relay.on_client(
            &query("SET pgprox.route = 'replicas'"),
            &replicas(),
            Instant::now(),
        );
        assert_eq!(outcome.action, ClientAction::Answer(Routed::HintRejected));
    }

    #[test]
    fn a_second_statement_on_a_held_connection_does_not_acquire_again() {
        let mut relay = Relay::new();
        round_trip(&mut relay, "BEGIN", TxStatus::InTransaction);

        let outcome = relay.on_client(&query("SELECT 1"), &replicas(), Instant::now());
        assert_eq!(
            outcome.action,
            ClientAction::Send {
                target: RouteTarget::Primary,
                acquire: false,
            }
        );
    }

    /// A replica, healthy and caught up, so a plain read outside a
    /// transaction actually has somewhere else to go.
    fn replicas_with_one_healthy() -> Replicas {
        let mut replicas = Replicas::new(1, ReplicaConfig::default());
        replicas.observe(0, pgprox_core::ids::Lsn::new(100), true, Instant::now());
        replicas
    }

    #[test]
    fn a_pipelined_statement_that_pins_reacquires_off_the_held_replica() {
        // `M90`, cycle 6. Extended-query pipelining sends a second statement
        // before the first one's `Sync`, so the connection the first
        // statement acquired is still held when the second is classified.
        // Outside an explicit transaction the router decides fresh per
        // statement, so the second one can legitimately route somewhere the
        // held connection is not — here, `LISTEN` pins to the primary while
        // a replica is still held from the read before it. Only comparing
        // "is anything held" said no acquire was needed and sent `LISTEN` to
        // the replica it happened to be holding, silently defeating the pin
        // this session's own router had just decided on.
        let mut relay = Relay::new();
        let replicas = replicas_with_one_healthy();

        let first = relay.on_client(&query("SELECT 1"), &replicas, Instant::now());
        assert_eq!(
            first.action,
            ClientAction::Send {
                target: RouteTarget::Replica(0),
                acquire: true,
            },
            "a plain read outside a transaction should have reached the replica"
        );
        // The shell takes the replica connection but never releases it: no
        // `Sync` arrives before the next statement, which is exactly what
        // pipelining means.
        relay.acquired(RouteTarget::Replica(0));

        let second = relay.on_client(&query("LISTEN channel"), &replicas, Instant::now());
        assert_eq!(second.pinned, Some(PinReason::Listen));
        assert_eq!(
            second.action,
            ClientAction::Send {
                target: RouteTarget::Primary,
                acquire: true,
            },
            "a pinned statement was sent to the replica already held rather than reacquiring the primary"
        );
    }

    #[test]
    fn terminate_ends_the_session_without_touching_the_upstream() {
        let mut relay = Relay::new();
        round_trip(&mut relay, "SELECT 1", TxStatus::Idle);
        let outcome = relay.on_client(&FrontendMessage::Terminate, &replicas(), Instant::now());
        assert_eq!(outcome.action, ClientAction::Close);
    }

    #[test]
    fn a_ready_for_query_on_a_session_holding_nothing_releases_nothing() {
        // Reachable from a shell that lost track of its own state. Releasing
        // here would return a connection twice, which is worse than the bug
        // that got here.
        let mut relay = Relay::new();
        assert!(!relay.on_server(&ready(TxStatus::Idle)).release);
    }

    #[test]
    fn a_search_path_from_the_connection_string_is_replayed_rather_than_dropped() {
        // `M20.2`. libpq packs `-c search_path=...` into `options`, and until
        // this existed the proxy parsed it, stored it, and read it nowhere: the
        // session ran under whatever the pooled connection happened to carry.
        let mut relay = Relay::new();
        let mut params = pgprox_pool::params::SessionParams::new();

        assert_eq!(
            relay.on_startup_settings([("search_path", "tenant_acme")], &mut params),
            None,
            "a replayable setting should not pin"
        );
        assert_eq!(params.get("search_path"), Some("tenant_acme"));
        assert!(relay.pin_reason().is_none());

        // And it reaches a connection that does not have it, which is the only
        // thing recording it was for.
        assert_eq!(
            params.replay_onto(&pgprox_pool::params::SessionParams::new()),
            vec!["SET search_path = 'tenant_acme'".to_owned()]
        );
    }

    #[test]
    fn a_startup_setting_outside_the_allowlist_pins_rather_than_being_lost() {
        // The case pgbouncer refuses the client for. It has no way to keep a
        // setting it cannot track; this proxy does, and a setting that arrives
        // at connect is the same thing as the `SET` of one arriving later.
        let mut relay = Relay::new();
        let mut params = pgprox_pool::params::SessionParams::new();

        assert_eq!(
            relay.on_startup_settings([("work_mem", "64MB")], &mut params),
            Some(PinReason::UnreplayableSet)
        );
        assert_eq!(relay.pin_reason(), Some(PinReason::UnreplayableSet));

        // Recorded as well as pinned. Pinning alone would keep the session on
        // one connection and never put the setting on it.
        assert_eq!(params.get("work_mem"), Some("64MB"));

        // And the connection stays where it is, however idle the session looks.
        relay.acquired(RouteTarget::Primary);
        assert!(!relay.on_server(&ready(TxStatus::Idle)).release);
    }

    #[test]
    fn one_pin_is_reported_once_however_many_settings_caused_it() {
        // `pgprox_pin_total{reason}` is incremented from this return value, so
        // a second unreplayable setting reporting again would count one session
        // twice.
        let mut relay = Relay::new();
        let mut params = pgprox_pool::params::SessionParams::new();

        assert_eq!(
            relay.on_startup_settings([("work_mem", "64MB"), ("temp_buffers", "8MB")], &mut params),
            Some(PinReason::UnreplayableSet)
        );
        assert_eq!(params.get("temp_buffers"), Some("8MB"));

        // A second call on the same session pins nothing new.
        assert_eq!(
            relay.on_startup_settings([("seq_page_cost", "1.0")], &mut params),
            None,
            "an already pinned session reported a new pin"
        );
    }

    #[test]
    fn a_startup_setting_name_is_matched_however_it_was_cased() {
        // Postgres parameter names are case-insensitive, and `options` carries
        // whatever the client typed. `SearchPath` is not a parameter, but
        // `Search_Path` is the same one as `search_path` and must not pin.
        let mut relay = Relay::new();
        let mut params = pgprox_pool::params::SessionParams::new();

        assert_eq!(
            relay.on_startup_settings([("Search_Path", "tenant_acme")], &mut params),
            None,
            "a replayable setting pinned because of its case"
        );
        assert_eq!(params.get("search_path"), Some("tenant_acme"));
    }

    #[test]
    fn a_client_that_sent_no_options_is_unchanged() {
        let mut relay = Relay::new();
        let mut params = pgprox_pool::params::SessionParams::new();

        assert_eq!(relay.on_startup_settings([], &mut params), None);
        assert!(params.is_empty());
        assert_eq!(relay.pin_reason(), None);
    }

    #[test]
    fn a_lost_upstream_leaves_the_session_idle_and_holding_nothing() {
        let mut relay = Relay::new();
        round_trip(&mut relay, "BEGIN", TxStatus::InTransaction);
        relay.acquired(RouteTarget::Primary);
        assert!(relay.is_holding());

        relay.lost_upstream();

        assert!(!relay.is_holding());
        assert!(matches!(relay.session().tx_status(), TxStatus::Idle));
    }

    #[test]
    fn a_relay_for_a_database_sends_its_reads_to_that_database_s_replica() {
        use pgprox_core::route::{ReadSpread, stable_hash};
        let now = Instant::now();
        let config = ReplicaConfig {
            spread: ReadSpread::ByDatabase,
            ..ReplicaConfig::default()
        };
        let mut replicas = Replicas::with_seeds(vec![1, 2, 3, 4], config);
        for index in 0..4 {
            replicas.observe(index, pgprox_core::ids::Lsn::new(100), true, now);
        }
        let target =
            |relay: &mut Relay| match relay.on_client(&query("SELECT 1"), &replicas, now).action {
                ClientAction::Send { target, .. } => target,
                other => panic!("not sent: {other:?}"),
            };
        let database = stable_hash(b"tenant_42");
        let mut relay = Relay::for_database(database);
        let first = target(&mut relay);
        assert!(matches!(first, RouteTarget::Replica(_)), "{first:?}");
        for _ in 0..4 {
            assert_eq!(target(&mut Relay::for_database(database)), first);
        }
    }
}
