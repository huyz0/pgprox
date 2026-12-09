//! What a client is told when its upstream dies, or a held request expires.
//!
//! `M111.4`, ADR 0034. The rule: a failure is hidden only where the proxy can
//! prove the server did nothing with the client's work, and everywhere else
//! the client is told what is known, which is one of two things: *certainly
//! rolled back*, or *outcome unknown*.
//!
//! # Where this comes from
//!
//! `formal/failover/Failover.tla` is a TLA+ model of one session, two
//! servers, crashes, promotion with asynchronous replication, holds, replay,
//! and a client that may ignore errors. TLC checks every reachable state
//! against four properties: a transaction reported rolled back left no write
//! anywhere; one reported committed was committed; no server commits part of
//! a transaction; nothing commits twice. The verdicts in that model are two
//! pure operators, `DeathVerdict` and `HoldVerdict`, printed line by line to
//! `formal/failover/death-table.txt` by `scripts/check-tla.sh`, which refuses
//! a table that no longer matches the model. The tests below read that file
//! and check these functions against every line of it. That is the chain from
//! the checked model to this code, and it is mechanical at both ends.
//!
//! # What the inputs mean
//!
//! Only what the proxy itself knows: the transaction status the client last
//! saw ([`Believed`]), whether the session is pinned, and what the client had
//! in flight ([`InFlight`]). Nothing about the server, which is gone.
//!
//! [`InFlight`] is a classification of everything sent since the last
//! `ReadyForQuery`, and it must err towards [`InFlight::Commit`]: a batch that
//! might end a transaction is treated as one that did, because "outcome
//! unknown" is true of a statement that did not commit and "rolled back" is
//! false of one that did.

/// The transaction status the client last saw, from the last
/// `ReadyForQuery`. A failed transaction counts as inside one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Believed {
    /// `ReadyForQuery('I')`.
    Idle,
    /// `ReadyForQuery('T')` or `('E')`.
    InTransaction,
}

/// What the client had in flight when the upstream died.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InFlight {
    /// Nothing: the session held a connection between statements.
    Nothing,
    /// A batch whose only transaction control is a `BEGIN` or
    /// `START TRANSACTION`, and nothing that could end one.
    Begin,
    /// A batch with no transaction control at all.
    Statement,
    /// A batch that holds, or might hold, a `COMMIT`, `END`, or
    /// `PREPARE TRANSACTION`, or anything not classified.
    Commit,
    /// A batch that is exactly a `ROLLBACK` or `ABORT`.
    Rollback,
}

/// What the client is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Told {
    /// Nothing: no one is waiting for an answer.
    Nothing,
    /// The transaction certainly rolled back: `40001`.
    RolledBack,
    /// Whether it committed is unknown: `08007`.
    OutcomeUnknown,
    /// The request never reached a server: the hold expired.
    NotRun,
    /// The `ROLLBACK` succeeded: the transaction is gone either way.
    RollbackDone,
    /// The session ends: `08006`, as ADR 0020 always did.
    Closed,
}

/// The session's state afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    /// Between transactions.
    Idle,
    /// Still inside a transaction, which the server still holds.
    InTransaction,
    /// Inside a transaction that failed: every statement but `ROLLBACK` is
    /// answered `25P02` here, and `COMMIT` with the `ROLLBACK` tag, until the
    /// client ends it. This is what stops a client that ignored the error from
    /// running the rest of its transaction as autocommit.
    Aborted,
    /// The session is over.
    Ended,
}

/// One verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// What the client hears.
    pub told: Told,
    /// What the session is afterwards.
    pub after: After,
}

/// The upstream connection died.
///
/// The model's `DeathVerdict`.
#[must_use]
pub const fn upstream_lost(believed: Believed, pinned: bool, in_flight: InFlight) -> Verdict {
    let inside = matches!(believed, Believed::InTransaction);
    match (pinned, in_flight) {
        // Pinned state lived on the connection and cannot move.
        (true, InFlight::Nothing) => Verdict {
            told: Told::Nothing,
            after: After::Ended,
        },
        (true, _) => Verdict {
            told: Told::Closed,
            after: After::Ended,
        },
        (false, InFlight::Nothing) => Verdict {
            told: Told::Nothing,
            after: if inside { After::Aborted } else { After::Idle },
        },
        (false, InFlight::Rollback) => Verdict {
            told: Told::RollbackDone,
            after: After::Idle,
        },
        // A `BEGIN` in flight counts as inside: the client believes it is.
        (false, InFlight::Begin) => Verdict {
            told: Told::RolledBack,
            after: After::Aborted,
        },
        (false, InFlight::Statement) if inside => Verdict {
            told: Told::RolledBack,
            after: After::Aborted,
        },
        (false, InFlight::Statement | InFlight::Commit) => Verdict {
            told: Told::OutcomeUnknown,
            after: After::Idle,
        },
    }
}

/// A request held for a primary reached the hold's deadline without being
/// sent. Only an idle session waits for a connection.
///
/// The model's `HoldVerdict`. A `BEGIN` that never ran still leaves the
/// session aborted: a client that ignores the error would otherwise run what
/// follows as autocommit, which under plain Postgres cannot happen because
/// the connection would be gone.
#[must_use]
pub const fn hold_expired(in_flight: InFlight) -> Verdict {
    Verdict {
        told: Told::NotRun,
        after: if matches!(in_flight, InFlight::Begin) {
            After::Aborted
        } else {
            After::Idle
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// The table TLC printed from the checked model. `scripts/check-tla.sh`
    /// refuses a copy that no longer matches the model.
    const TABLE: &str = include_str!("../../../formal/failover/death-table.txt");

    fn believed(word: &str) -> Believed {
        match word {
            "idle" => Believed::Idle,
            "intx" => Believed::InTransaction,
            other => panic!("the table names a status this code has no word for: {other}"),
        }
    }

    fn in_flight(word: &str) -> InFlight {
        match word {
            "-" => InFlight::Nothing,
            "begin" => InFlight::Begin,
            "write" => InFlight::Statement,
            "commit" => InFlight::Commit,
            "rollback" => InFlight::Rollback,
            other => panic!("the table names a request this code has no word for: {other}"),
        }
    }

    /// The model's reply, in this code's words. `err_rb` is the model's
    /// "definitely did not happen", which is a rollback when the upstream died
    /// and a request never sent when a hold expired.
    fn told(word: &str, kind: &str) -> Told {
        match (word, kind) {
            ("-", _) => Told::Nothing,
            ("err_rb", "death") => Told::RolledBack,
            ("err_rb", "hold") => Told::NotRun,
            ("err_unknown", _) => Told::OutcomeUnknown,
            ("ok", _) => Told::RollbackDone,
            ("closed", _) => Told::Closed,
            other => panic!("the table names a reply this code has no word for: {other:?}"),
        }
    }

    fn after(word: &str) -> After {
        match word {
            "idle" => After::Idle,
            "intx" => After::InTransaction,
            "aborted" => After::Aborted,
            "dead" => After::Ended,
            other => panic!("the table names a state this code has no word for: {other}"),
        }
    }

    #[test]
    fn every_verdict_matches_the_line_the_checked_model_printed() {
        let mut checked = 0;
        for line in TABLE.lines().filter(|line| !line.trim().is_empty()) {
            // `<kind> <status> <pinned|unpinned> <request> -> <reply> <after>`
            let words: Vec<&str> = line.split_whitespace().collect();
            let [kind, status, pin, request, "->", reply, state] = words.as_slice() else {
                panic!("a table line this test cannot read: {line:?}");
            };
            let want = Verdict {
                told: told(reply, kind),
                after: after(state),
            };
            let got = match *kind {
                "death" => upstream_lost(believed(status), *pin == "pinned", in_flight(request)),
                "hold" => {
                    assert_eq!(*status, "idle", "only an idle session is held: {line:?}");
                    hold_expired(in_flight(request))
                }
                other => panic!("a table line of a kind this test does not know: {other}"),
            };
            assert_eq!(got, want, "the Rust disagrees with the model on {line:?}");
            checked += 1;
        }
        // Every input the model enumerates: 2 statuses x 2 pin states x 5
        // requests for a death, and 4 requests for a hold.
        assert_eq!(checked, 24, "the table is not the one the model prints");
    }

    #[test]
    fn a_begin_held_past_its_deadline_leaves_the_session_aborted() {
        assert_eq!(hold_expired(InFlight::Begin).after, After::Aborted);
        assert_eq!(hold_expired(InFlight::Statement).after, After::Idle);
    }
}
