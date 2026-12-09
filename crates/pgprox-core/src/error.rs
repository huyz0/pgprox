//! Client-visible error taxonomy and its SQLSTATE mapping.
//!
//! Every error that can reach a client maps to a real SQLSTATE, never a generic
//! internal error. The mapping lives here, in one place, so it cannot drift per
//! crate.
//!
//! Two audiences, two renderings. [`ClientError::client_message`] is what goes
//! on the wire and says as little as possible, because the client is untrusted
//! and must not learn the upstream hostname or the internal topology.
//! `Display` is the operator-facing form and carries the detail worth logging.

use std::fmt;
use std::time::Duration;

use crate::ids::{ServerId, TenantId};

/// A five-character Postgres SQLSTATE code.
///
/// See the Postgres documentation, appendix A, for the full list.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct SqlState(&'static str);

impl SqlState {
    /// `57P01`, `admin_shutdown`.
    ///
    /// Load-bearing: every mainstream driver treats this as a clean
    /// server-initiated close and reconnects, which is what drain, rebalance
    /// shedding, and socket-pressure eviction all depend on.
    pub const ADMIN_SHUTDOWN: Self = Self("57P01");
    /// `53300`, `too_many_connections`.
    pub const TOO_MANY_CONNECTIONS: Self = Self("53300");
    /// `28000`, `invalid_authorization_specification`.
    pub const INVALID_AUTHORIZATION: Self = Self("28000");
    /// `08006`, `connection_failure`.
    pub const CONNECTION_FAILURE: Self = Self("08006");
    /// `57014`, `query_canceled`.
    pub const QUERY_CANCELED: Self = Self("57014");
    /// `08P01`, `protocol_violation`.
    pub const PROTOCOL_VIOLATION: Self = Self("08P01");
    /// `XX000`, `internal_error`.
    ///
    /// For the failures that are the proxy's own and that no client action can
    /// fix. Rare on purpose: a proxy that answered `XX000` to a condition with
    /// a real code would send every operator reading it to the wrong place.
    pub const INTERNAL_ERROR: Self = Self("XX000");
    /// `57P05`, `idle_session_timeout`.
    ///
    /// The code Postgres's own `idle_session_timeout` setting answers with, on
    /// the theory that a driver already handling that GUC should not need to
    /// learn a second code to handle the same closure coming from a proxy in
    /// front of it.
    pub const IDLE_SESSION_TIMEOUT: Self = Self("57P05");

    /// `feature_not_supported`. Something the client asked for that this proxy
    /// does not do, as opposed to something it got wrong.
    pub const FEATURE_NOT_SUPPORTED: Self = Self("0A000");
    /// `22023`, `invalid_parameter_value`. The code real Postgres answers with
    /// for a `SET` naming a value its target does not recognise.
    pub const INVALID_PARAMETER_VALUE: Self = Self("22023");
    /// `40001`, `serialization_failure`. Class 40 is transaction rollback, and
    /// this is the member every mainstream retry loop already catches and
    /// answers by running the whole transaction again, which is exactly what
    /// a transaction the proxy knows rolled back calls for. ADR 0034.
    pub const SERIALIZATION_FAILURE: Self = Self("40001");
    /// `08007`, `transaction_resolution_unknown`. The code Postgres reserves
    /// for a connection lost while a commit's outcome was being decided.
    pub const TRANSACTION_RESOLUTION_UNKNOWN: Self = Self("08007");
    /// `25P02`, `in_failed_sql_transaction`. What Postgres answers every
    /// statement but `ROLLBACK` with inside a transaction that failed.
    pub const IN_FAILED_SQL_TRANSACTION: Self = Self("25P02");

    /// The code as it appears in the `ErrorResponse` message.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for SqlState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// Why an authentication attempt was refused.
///
/// The distinction exists for logs and metrics. All of these render the same
/// way to the client, because telling an untrusted caller which part of their
/// credential was wrong is an oracle.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum AuthRejection {
    /// The sidecar rejected the token.
    TokenRejected,
    /// The token expired before it reached us.
    TokenExpired,
    /// The JWT header named an algorithm outside the allowlist.
    AlgorithmNotAllowed,
    /// The token was structurally malformed.
    Malformed,
    /// The tenant exists but is not permitted to reach this database.
    NotPermitted,
}

/// An error that can reach a client.
///
/// Variants carry the detail an operator needs. None of them can carry a
/// credential, which is a property of the type rather than of the code that
/// builds it.
// PartialEq and Eq because callers assert on the error a state machine chose,
// and matches! with a wildcard body would pass on the wrong variant's payload.
#[derive(Clone, PartialEq, Eq, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClientError {
    /// This node is draining and is no longer accepting work.
    #[error("node is draining")]
    Draining,

    /// The connection was closed to rebalance load across nodes.
    #[error("connection shed to rebalance tenant {tenant}")]
    Shed {
        /// The tenant whose connection was shed.
        tenant: TenantId,
    },

    /// The client authenticated and then sent nothing for longer than the
    /// configured idle timeout.
    ///
    /// Only between transactions: a session holding a connection is doing
    /// something, whatever the client itself is doing, and is never a
    /// candidate. See `docs/configuration.md#client_idle_timeout` and
    /// ADR 0030 for why this is a session-local timer rather than a scan.
    #[error("client idle for longer than the configured timeout")]
    IdleTimeout,

    /// The upstream server is at its configured connection cap.
    #[error("upstream {server} is at its connection cap of {cap}")]
    UpstreamAtCap {
        /// The upstream server that is full.
        server: ServerId,
        /// The configured cap.
        cap: u32,
    },

    /// The proxy could not open a connection to the upstream server.
    ///
    /// A refused socket, a name that does not resolve, a TLS handshake the
    /// server would not complete, a firewall. Distinct from
    /// [`ClientError::UpstreamAtCap`], which is a server that is reachable and
    /// full, and from [`ClientError::UpstreamClosed`], which is a connection
    /// that existed and went away.
    ///
    /// # Why the distinction is worth a variant
    ///
    /// A client does the same thing for all three: retry. An operator does not.
    /// "Full" sends them to capacity, "unreachable" sends them to the network,
    /// the certificate or the hostname, and until `M80.0` a dial that failed
    /// said the first: the SQLSTATE was `53300`, and `Display`, which is what a
    /// log line carries, read "is at its connection cap of 0" about a server
    /// nobody had counted.
    ///
    /// # No reason field
    ///
    /// `PoolError::ConnectFailed` carries one and this deliberately drops it.
    /// A `String` here is 24 bytes on every `ClientError`, and this type is live
    /// across an await in the session future, which
    /// `one_session_costs_less_than_the_slab_buffer_it_no_longer_holds` holds
    /// under 5 KiB with 8 bytes to spare. The reason is logged where the
    /// conversion happens instead, which is also where it belongs: it is an
    /// operator's detail and it was never going to reach the client.
    #[error("could not connect to upstream {server}")]
    UpstreamUnreachable {
        /// The upstream server that could not be reached.
        server: ServerId,
    },

    /// No upstream connection became available in time.
    #[error("timed out after {waited:?} waiting for a connection to {server}")]
    AcquireTimeout {
        /// The upstream server that was being waited on.
        server: ServerId,
        /// How long the client waited.
        waited: Duration,
    },

    /// Authentication was refused.
    #[error("authentication refused: {0:?}")]
    AuthRefused(AuthRejection),

    /// The client did not request TLS, and this listener requires it.
    #[error("TLS is required for token authentication but the client sent no SSLRequest")]
    TlsRequired,

    /// The credential sidecar could not be reached.
    #[error("credential sidecar unavailable")]
    SidecarUnavailable,

    /// The client sent something the protocol does not allow.
    #[error("protocol violation: {0}")]
    ProtocolViolation(&'static str),

    /// The upstream connection this session was using went away.
    ///
    /// A database restart, an administrator's `pg_terminate_backend`, or a
    /// network fault between this node and the server. The client is told,
    /// because the alternative is that the proxy closes its socket in silence
    /// and every driver reports a network fault against the proxy rather than
    /// the condition that actually occurred.
    #[error("the database connection closed while serving this session")]
    UpstreamClosed,

    /// The client asked for something this proxy does not implement.
    ///
    /// Distinct from a protocol violation, which is the client being wrong.
    /// This is the client being right and the proxy being unable, and a client
    /// told the difference knows whether to fix its request or its
    /// expectations.
    ///
    /// The detail is `&'static str` and reaches the client, unlike every other
    /// detail here. That is safe because it is this proxy's own statement about
    /// its own capabilities rather than anything derived from a credential, a
    /// tenant or an upstream: there is nothing in it a client could not have
    /// worked out by trying.
    #[error("unsupported: {0}")]
    Unsupported(&'static str),

    /// The proxy could not do its job, for a reason that is its own.
    ///
    /// The detail is for the operator and never reaches the client. The one
    /// condition that has needed this so far is the system entropy source
    /// failing, where the alternatives were a panic on a connection path or a
    /// guessable cancel key.
    #[error("internal error: {0}")]
    Internal(&'static str),

    /// A `SET pgprox.route` named a value the router does not recognise.
    ///
    /// `M90.4`. Session-local and never fatal: the client sent one bad
    /// statement, not a reason to close the connection, so this is reported
    /// through the same `ErrorResponse`-then-`ReadyForQuery` shape real
    /// Postgres uses for a bad `SET`, never through [`ClientError`]'s
    /// connection-closing path. Distinct from [`Self::ProtocolViolation`],
    /// which is malformed wire framing; this is a syntactically valid
    /// statement whose value is wrong, same distinction Postgres itself
    /// draws between `08P01` and `22023`.
    #[error("invalid value for pgprox.route")]
    InvalidRouteHint,

    /// The upstream died inside a transaction before any `COMMIT` was sent,
    /// so the transaction certainly rolled back. `M111.4`, ADR 0034.
    ///
    /// Session-local, like [`Self::InvalidRouteHint`]: the session survives
    /// and goes into an aborted transaction, answering
    /// [`Self::InFailedTransaction`] until the client ends it.
    #[error("the upstream connection was lost inside a transaction, which rolled back")]
    TransactionRolledBack,

    /// The upstream died while an autocommit statement or a `COMMIT` was in
    /// flight, so whether it committed is not known. Session-local; never
    /// replayed, since replaying could commit it twice. ADR 0034.
    #[error("the upstream connection was lost while a commit's outcome was undecided")]
    OutcomeUnknown,

    /// A statement sent inside a transaction this proxy already knows failed.
    /// Session-local: Postgres's own answer in the same state.
    #[error("statement refused inside a transaction that already failed")]
    InFailedTransaction,
}

impl ClientError {
    /// The SQLSTATE this error maps to.
    ///
    /// The table is in `docs/internal/standards/error-handling.md`, and the tests here assert
    /// this function matches it.
    #[must_use]
    pub const fn sqlstate(&self) -> SqlState {
        match self {
            Self::Draining | Self::Shed { .. } => SqlState::ADMIN_SHUTDOWN,
            Self::IdleTimeout => SqlState::IDLE_SESSION_TIMEOUT,
            Self::UpstreamAtCap { .. } => SqlState::TOO_MANY_CONNECTIONS,
            Self::AcquireTimeout { .. } => SqlState::QUERY_CANCELED,
            Self::AuthRefused(_) | Self::TlsRequired => SqlState::INVALID_AUTHORIZATION,
            Self::SidecarUnavailable | Self::UpstreamClosed | Self::UpstreamUnreachable { .. } => {
                SqlState::CONNECTION_FAILURE
            }
            Self::ProtocolViolation(_) => SqlState::PROTOCOL_VIOLATION,
            Self::Unsupported(_) => SqlState::FEATURE_NOT_SUPPORTED,
            Self::Internal(_) => SqlState::INTERNAL_ERROR,
            Self::InvalidRouteHint => SqlState::INVALID_PARAMETER_VALUE,
            Self::TransactionRolledBack => SqlState::SERIALIZATION_FAILURE,
            Self::OutcomeUnknown => SqlState::TRANSACTION_RESOLUTION_UNKNOWN,
            Self::InFailedTransaction => SqlState::IN_FAILED_SQL_TRANSACTION,
        }
    }

    /// What the client is told.
    ///
    /// Deliberately vague where `Display` is specific. The client is untrusted:
    /// it must not learn upstream hostnames, the connection cap, which tenants
    /// exist, or which part of a credential was wrong.
    #[must_use]
    pub const fn client_message(&self) -> &'static str {
        match self {
            Self::Draining | Self::Shed { .. } => {
                "terminating connection due to administrator command"
            }
            Self::IdleTimeout => "terminating connection due to idle-session timeout",
            Self::UpstreamAtCap { .. } => "too many connections, please retry",
            // Says the database rather than the proxy, and says nothing about
            // which of the several ways a dial can fail this was: the server's
            // name, its address and its certificate are all things a client
            // must not learn from an error.
            Self::UpstreamUnreachable { .. } => "could not connect to the database, please retry",
            Self::AcquireTimeout { .. } => "timed out acquiring a database connection",
            // One message for every rejection reason. Telling a caller which
            // part of their credential was wrong is an oracle.
            Self::AuthRefused(_) => "authentication failed",
            Self::TlsRequired => "SSL connection is required",
            Self::SidecarUnavailable => "authentication service unavailable",
            // Named as the database's connection rather than as an internal
            // failure: a client that reconnects gets a fresh one and carries
            // on, and that is what this message should make it do.
            Self::UpstreamClosed => "the database connection was closed, please retry",
            Self::ProtocolViolation(_) => "protocol violation",
            // The one detail that travels. See the variant's own note.
            Self::Unsupported(what) => what,
            // Vague on purpose, like the rest: which internal condition failed
            // is an operator's business and a prober's gift.
            Self::Internal(_) => "internal error",
            // Specific on purpose, unlike the rest: this is the client's own
            // statement echoed back, the same as Postgres's own message for a
            // bad `SET`, and there is nothing in it that was not already in
            // what the client sent.
            Self::InvalidRouteHint => "invalid value for parameter \"pgprox.route\"",
            // Says what happened and what to do, since a retry loop keyed on
            // `40001` will do it anyway and a person reading a log should not
            // go looking for a serialization conflict that never happened.
            Self::TransactionRolledBack => {
                "the database connection was lost and this transaction was rolled back; \
                 retry the transaction"
            }
            Self::OutcomeUnknown => {
                "the database connection was lost while this statement ran; \
                 whether it committed is unknown"
            }
            // Postgres's own words for the same state.
            Self::InFailedTransaction => {
                "current transaction is aborted, commands ignored until end of transaction block"
            }
        }
    }

    /// Whether a client should reconnect rather than treat this as fatal.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Draining
                | Self::Shed { .. }
                | Self::IdleTimeout
                | Self::UpstreamAtCap { .. }
                | Self::AcquireTimeout { .. }
                | Self::SidecarUnavailable
                // A fresh connection gets a fresh upstream, so retrying is
                // exactly right.
                | Self::UpstreamClosed
                // Transient at least as often as not: a database restarting, a
                // certificate mid-rotation, a route that came back.
                | Self::UpstreamUnreachable { .. }
                // Nothing of the transaction happened, so running it again is
                // the right answer. Not `OutcomeUnknown`: that one may have
                // committed, and a blind retry could commit it twice.
                | Self::TransactionRolledBack
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_client_message_is_the_one_this_module_chose() {
        // `client_message` could return a single literal for every variant.
        // The existing test checks that no message leaks internal detail, which
        // a constant satisfies perfectly: one harmless string leaks nothing.
        // What it does instead is tell every client the same thing, so a
        // connection refused for capacity and one refused for TLS are
        // indistinguishable to the driver that has to decide whether to retry.
        assert_eq!(
            ClientError::Draining.client_message(),
            "terminating connection due to administrator command"
        );
        assert_eq!(
            ClientError::TlsRequired.client_message(),
            "SSL connection is required"
        );
        assert_eq!(
            ClientError::SidecarUnavailable.client_message(),
            "authentication service unavailable"
        );
        assert_eq!(
            ClientError::AuthRefused(AuthRejection::TokenRejected).client_message(),
            "authentication failed"
        );

        // And the messages are distinct where the causes are, which is the
        // property a single literal destroys.
        let distinct = [
            ClientError::Draining.client_message(),
            ClientError::TlsRequired.client_message(),
            ClientError::SidecarUnavailable.client_message(),
        ];
        let unique: std::collections::HashSet<&str> = distinct.iter().copied().collect();
        assert_eq!(unique.len(), distinct.len(), "two causes share a message");
    }

    const HOSTNAME: &str = "db-secret-internal.prod.example";
    const TENANT: &str = "acme-corp";

    fn one_of_each() -> Vec<ClientError> {
        let server = ServerId::new(HOSTNAME, 5432);
        vec![
            ClientError::Draining,
            ClientError::UpstreamClosed,
            ClientError::IdleTimeout,
            ClientError::Shed {
                tenant: TenantId::new(TENANT),
            },
            ClientError::UpstreamAtCap {
                server: server.clone(),
                cap: 4096,
            },
            // Carries a `ServerId`, so it belongs in the list that proves a
            // hostname never reaches a client message. `M80.0`.
            ClientError::UpstreamUnreachable {
                server: server.clone(),
            },
            ClientError::AcquireTimeout {
                server,
                waited: Duration::from_secs(3),
            },
            ClientError::AuthRefused(AuthRejection::TokenExpired),
            ClientError::TlsRequired,
            ClientError::SidecarUnavailable,
            ClientError::ProtocolViolation("unexpected message after Sync"),
            ClientError::Unsupported("replication connections are not proxied"),
            ClientError::Internal("the system entropy source failed"),
            ClientError::InvalidRouteHint,
            ClientError::TransactionRolledBack,
            ClientError::OutcomeUnknown,
            ClientError::InFailedTransaction,
        ]
    }

    #[test]
    fn mapping_matches_the_documented_table() {
        // docs/internal/standards/error-handling.md is the source of truth. If this test and
        // that table disagree, one of them is a bug.
        let server = ServerId::new("db", 5432);
        let cases: &[(ClientError, &str)] = &[
            (ClientError::Draining, "57P01"),
            (ClientError::IdleTimeout, "57P05"),
            (
                ClientError::Shed {
                    tenant: TenantId::new("t"),
                },
                "57P01",
            ),
            (
                ClientError::UpstreamAtCap {
                    server: server.clone(),
                    cap: 1,
                },
                "53300",
            ),
            (
                ClientError::UpstreamUnreachable {
                    server: server.clone(),
                },
                "08006",
            ),
            (
                ClientError::AcquireTimeout {
                    server,
                    waited: Duration::ZERO,
                },
                "57014",
            ),
            (
                ClientError::AuthRefused(AuthRejection::TokenRejected),
                "28000",
            ),
            (ClientError::TlsRequired, "28000"),
            (ClientError::SidecarUnavailable, "08006"),
            (ClientError::ProtocolViolation("x"), "08P01"),
            (ClientError::Internal("x"), "XX000"),
            (ClientError::InvalidRouteHint, "22023"),
            (ClientError::TransactionRolledBack, "40001"),
            (ClientError::OutcomeUnknown, "08007"),
            (ClientError::InFailedTransaction, "25P02"),
        ];
        for (err, expected) in cases {
            assert_eq!(err.sqlstate().as_str(), *expected, "wrong code for {err}");
        }
    }

    #[test]
    fn client_messages_leak_no_internal_detail() {
        // The client is untrusted. This is the test that stops a helpful error
        // message from handing out the fleet's topology.
        for err in one_of_each() {
            let msg = err.client_message();
            assert!(!msg.contains(HOSTNAME), "hostname leaked in {msg:?}");
            assert!(!msg.contains(TENANT), "tenant leaked in {msg:?}");
            assert!(!msg.contains("4096"), "cap leaked in {msg:?}");
            assert!(!msg.is_empty(), "empty message for {err}");
        }
    }

    #[test]
    fn every_rejection_reason_gives_the_client_the_same_message() {
        // Distinguishing them would be an oracle: a caller could learn whether
        // a tenant exists, or whether a token was merely expired.
        let reasons = [
            AuthRejection::TokenRejected,
            AuthRejection::TokenExpired,
            AuthRejection::AlgorithmNotAllowed,
            AuthRejection::Malformed,
            AuthRejection::NotPermitted,
        ];
        let messages: Vec<_> = reasons
            .iter()
            .map(|r| ClientError::AuthRefused(*r).client_message())
            .collect();
        assert!(
            messages.windows(2).all(|w| w[0] == w[1]),
            "rejection reasons are distinguishable to the client: {messages:?}"
        );
    }

    #[test]
    fn operator_display_keeps_the_detail_the_client_does_not_get() {
        // The other half of the contract: detail is not discarded, only
        // withheld from the wire.
        let err = ClientError::UpstreamAtCap {
            server: ServerId::new(HOSTNAME, 5432),
            cap: 4096,
        };
        let rendered = err.to_string();
        assert!(rendered.contains(HOSTNAME), "operator lost the hostname");
        assert!(rendered.contains("4096"), "operator lost the cap");
    }

    #[test]
    fn shed_and_drain_use_the_code_drivers_reconnect_on() {
        // 57P01 is what makes rebalancing invisible to applications. A change
        // here silently turns shedding into client-visible errors.
        assert_eq!(ClientError::Draining.sqlstate(), SqlState::ADMIN_SHUTDOWN);
        assert_eq!(SqlState::ADMIN_SHUTDOWN.as_str(), "57P01");
        assert_eq!(SqlState::ADMIN_SHUTDOWN.to_string(), "57P01");
    }

    #[test]
    fn transient_conditions_are_retryable_and_permanent_ones_are_not() {
        assert!(ClientError::Draining.is_retryable());
        assert!(ClientError::TransactionRolledBack.is_retryable());
        assert!(!ClientError::OutcomeUnknown.is_retryable());
        assert!(!ClientError::InFailedTransaction.is_retryable());
        assert!(ClientError::SidecarUnavailable.is_retryable());
        assert!(
            ClientError::UpstreamAtCap {
                server: ServerId::new("db", 5432),
                cap: 1,
            }
            .is_retryable()
        );
        assert!(!ClientError::TlsRequired.is_retryable());
        assert!(!ClientError::AuthRefused(AuthRejection::Malformed).is_retryable());
        assert!(!ClientError::ProtocolViolation("x").is_retryable());
        // The proxy's own failures are not the client's to retry: reconnecting
        // into the same broken node just repeats it.
        assert!(!ClientError::Internal("x").is_retryable());
    }

    #[test]
    fn sqlstate_codes_are_five_characters() {
        for err in one_of_each() {
            assert_eq!(err.sqlstate().as_str().len(), 5, "bad code for {err}");
        }
    }
}
