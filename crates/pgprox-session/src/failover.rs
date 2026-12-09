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

/// What everything sent since the last `ReadyForQuery` amounts to.
///
/// `M111.5`. Fed each frame that carries SQL as it goes upstream, and
/// cleared when the answer that ends the exchange arrives. Errs towards
/// [`InFlight::Commit`] wherever it cannot be sure, which is what keeps every
/// verdict true: see the module's note.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Batch {
    /// Which of the kinds below have been noted, one bit each: two bytes for
    /// the batch, since it lives in every session.
    seen: u8,
    /// How many lone `ROLLBACK`s, since two are not one.
    rollback: u8,
}

impl Batch {
    const BEGIN: u8 = 1;
    const STATEMENT: u8 = 1 << 1;
    const COMMIT: u8 = 1 << 2;
    /// A frame that runs no SQL went: a `Parse`, a `Describe`, a `Sync`.
    /// Counted as a statement only when nothing else was, so the client is
    /// still owed an error for it, and a lone `ROLLBACK` stays lone.
    const PROTOCOL: u8 = 1 << 3;

    const fn has(self, kind: u8) -> bool {
        self.seen & kind != 0
    }

    /// Notes one piece of SQL sent upstream. `None` is SQL this session
    /// cannot see, such as an `Execute` of a portal bound in an earlier
    /// exchange, and is treated as possibly committing.
    pub fn note(&mut self, sql: Option<&str>) {
        match sql.map_or(InFlight::Commit, classify_sql) {
            InFlight::Nothing => {}
            InFlight::Begin => self.seen |= Self::BEGIN,
            InFlight::Statement => self.seen |= Self::STATEMENT,
            InFlight::Commit => self.seen |= Self::COMMIT,
            InFlight::Rollback => self.rollback = self.rollback.saturating_add(1),
        }
    }

    /// Notes a frame that runs no SQL of its own but is owed an answer.
    pub const fn note_protocol(&mut self) {
        self.seen |= Self::PROTOCOL;
    }

    /// Whether any SQL has been noted since the last [`Batch::clear`]. A
    /// frame noted by [`Batch::note_protocol`] is not SQL.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.seen & !Self::PROTOCOL == 0 && self.rollback == 0
    }

    /// The batch, as [`upstream_lost`] reads it.
    #[must_use]
    pub const fn in_flight(&self) -> InFlight {
        if self.has(Self::COMMIT) {
            InFlight::Commit
        } else if self.rollback == 1 && !self.has(Self::BEGIN | Self::STATEMENT) {
            InFlight::Rollback
        } else if self.has(Self::BEGIN) {
            InFlight::Begin
        } else if self.has(Self::STATEMENT | Self::PROTOCOL) || self.rollback > 0 {
            // A `ROLLBACK` beside other work is not a lone `ROLLBACK`: the
            // client is owed an answer for each, and treating it as ordinary
            // work leaves the session aborted until it says `ROLLBACK` again,
            // which is true whatever the server got to.
            InFlight::Statement
        } else {
            InFlight::Nothing
        }
    }

    /// Forgets the batch, once its exchange is answered.
    pub const fn clear(&mut self) {
        self.seen = 0;
        self.rollback = 0;
    }
}

/// The words of `sql` outside comments and quoted text, upper-cased.
///
/// Deliberately crude. A dollar-quoted body or a quoted identifier that
/// fools it can only add words, never hide them, and every word that matters
/// here pushes the answer towards [`InFlight::Commit`], so being fooled costs
/// precision and never truth.
fn words(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut word = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes.get(i).copied().unwrap_or(b' ');
        let next = bytes.get(i + 1).copied().unwrap_or(b' ');
        if b == b'-' && next == b'-' {
            while i < bytes.len() && bytes.get(i).copied() != Some(b'\n') {
                i += 1;
            }
        } else if b == b'/' && next == b'*' {
            i += 2;
            while i < bytes.len()
                && !(bytes.get(i).copied() == Some(b'*') && bytes.get(i + 1).copied() == Some(b'/'))
            {
                i += 1;
            }
            i += 1;
        } else if b == b'\'' {
            i += 1;
            while i < bytes.len() && bytes.get(i).copied() != Some(b'\'') {
                i += 1;
            }
        } else if b.is_ascii_alphanumeric() || b == b'_' {
            word.push(char::from(b.to_ascii_uppercase()));
        } else {
            if !word.is_empty() {
                out.push(std::mem::take(&mut word));
            }
            if b == b';' {
                out.push(";".to_owned());
            }
        }
        i += 1;
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

/// What one piece of SQL does to a transaction, as [`Batch`] needs it.
///
/// - [`InFlight::Commit`] if any word could end a transaction by committing
///   it: `COMMIT`, `END`, `PREPARE` (as in `PREPARE TRANSACTION`), or
///   `PREPARED` (`COMMIT` or `ROLLBACK PREPARED` acts on another
///   transaction, which this proxy cannot see).
/// - [`InFlight::Rollback`] only for a lone `ROLLBACK` or `ABORT`, and not
///   `ROLLBACK TO`, which keeps the transaction open.
/// - [`InFlight::Begin`] for a `BEGIN` or `START TRANSACTION` anywhere.
/// - [`InFlight::Nothing`] for nothing but separators.
/// - [`InFlight::Statement`] otherwise.
#[must_use]
pub fn classify_sql(sql: &str) -> InFlight {
    let words = words(sql);
    let has = |w: &str| words.iter().any(|word| word == w);
    if has("COMMIT") || has("END") || has("PREPARE") || has("PREPARED") {
        return InFlight::Commit;
    }
    let statements: Vec<&[String]> = words
        .split(|word| word == ";")
        .filter(|statement| !statement.is_empty())
        .collect();
    match statements.as_slice() {
        [] => InFlight::Nothing,
        [only]
            if matches!(only.first().map(String::as_str), Some("ROLLBACK" | "ABORT"))
                && !only.iter().any(|word| word == "TO") =>
        {
            InFlight::Rollback
        }
        _ if has("BEGIN") || (has("START") && has("TRANSACTION")) => InFlight::Begin,
        _ => InFlight::Statement,
    }
}

/// Whether `sql` is one statement that ends a transaction, as an aborted
/// transaction answers it: `ROLLBACK` or `ABORT`, and `COMMIT` or `END`, which
/// Postgres answers in a failed transaction with the `ROLLBACK` tag. Not
/// `ROLLBACK TO`, nor anything `PREPARED`.
#[must_use]
pub fn ends_transaction(sql: &str) -> bool {
    let words = words(sql);
    let statements: Vec<&[String]> = words
        .split(|word| word == ";")
        .filter(|statement| !statement.is_empty())
        .collect();
    let [only] = statements.as_slice() else {
        return false;
    };
    matches!(
        only.first().map(String::as_str),
        Some("ROLLBACK" | "ABORT" | "COMMIT" | "END")
    ) && !only
        .iter()
        .any(|word| matches!(word.as_str(), "TO" | "PREPARED" | "AND"))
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

    #[test]
    fn sql_is_classified_towards_commit_wherever_it_is_unsure() {
        assert_eq!(
            classify_sql("INSERT INTO t VALUES (1)"),
            InFlight::Statement
        );
        assert_eq!(classify_sql("select 1"), InFlight::Statement);
        assert_eq!(classify_sql("BEGIN"), InFlight::Begin);
        assert_eq!(
            classify_sql("start transaction isolation level serializable"),
            InFlight::Begin
        );
        assert_eq!(
            classify_sql("BEGIN; INSERT INTO t VALUES (1)"),
            InFlight::Begin
        );
        assert_eq!(classify_sql("COMMIT"), InFlight::Commit);
        assert_eq!(classify_sql("end"), InFlight::Commit);
        assert_eq!(
            classify_sql("INSERT INTO t VALUES (1); COMMIT"),
            InFlight::Commit
        );
        assert_eq!(classify_sql("PREPARE TRANSACTION 'x'"), InFlight::Commit);
        assert_eq!(classify_sql("ROLLBACK PREPARED 'x'"), InFlight::Commit);
        // A function body with BEGIN and END is unsure, so it is a commit.
        assert_eq!(
            classify_sql("DO $$ BEGIN PERFORM 1; END $$"),
            InFlight::Commit
        );
        assert_eq!(classify_sql("ROLLBACK"), InFlight::Rollback);
        assert_eq!(classify_sql("abort;"), InFlight::Rollback);
        assert_eq!(classify_sql("ROLLBACK TO SAVEPOINT s"), InFlight::Statement);
        assert_eq!(
            classify_sql("INSERT INTO t VALUES (1); ROLLBACK"),
            InFlight::Statement
        );
        assert_eq!(classify_sql(" ; ;"), InFlight::Nothing);
        // Words inside comments and quotes do not count.
        assert_eq!(
            classify_sql("SELECT 'commit' -- end\n"),
            InFlight::Statement
        );
        assert_eq!(classify_sql("/* COMMIT */ SELECT 1"), InFlight::Statement);
        assert_eq!(classify_sql("SELECT 'it''s'"), InFlight::Statement);
    }

    #[test]
    fn a_batch_is_what_its_pieces_amount_to() {
        let mut batch = Batch::default();
        assert!(batch.is_empty());
        assert_eq!(batch.in_flight(), InFlight::Nothing);

        batch.note(Some("BEGIN"));
        batch.note(Some("INSERT INTO t VALUES (1)"));
        assert_eq!(batch.in_flight(), InFlight::Begin);
        batch.note(Some("COMMIT"));
        assert_eq!(batch.in_flight(), InFlight::Commit);

        batch.clear();
        assert!(batch.is_empty());
        batch.note(Some("ROLLBACK"));
        assert_eq!(batch.in_flight(), InFlight::Rollback);
        batch.note(Some("ROLLBACK"));
        assert_eq!(
            batch.in_flight(),
            InFlight::Statement,
            "two rollbacks are owed two answers"
        );

        batch.clear();
        batch.note(Some("UPDATE t SET a = 1"));
        assert_eq!(batch.in_flight(), InFlight::Statement);
        batch.note(None);
        assert_eq!(
            batch.in_flight(),
            InFlight::Commit,
            "SQL it cannot see might commit"
        );

        batch.clear();
        batch.note(Some(";"));
        assert!(batch.is_empty());

        batch.note_protocol();
        assert!(batch.is_empty(), "a Parse alone is not SQL that ran");
        assert_eq!(
            batch.in_flight(),
            InFlight::Statement,
            "but the client is still owed an answer for it"
        );
        batch.note(Some("ROLLBACK"));
        assert_eq!(
            batch.in_flight(),
            InFlight::Rollback,
            "the frames around a lone ROLLBACK leave it lone"
        );
    }

    #[test]
    fn only_a_lone_end_of_transaction_ends_an_aborted_one() {
        for sql in [
            "ROLLBACK",
            "abort",
            "COMMIT;",
            "END WORK",
            "rollback transaction",
        ] {
            assert!(ends_transaction(sql), "{sql}");
        }
        for sql in [
            "ROLLBACK TO SAVEPOINT s",
            "COMMIT PREPARED 'x'",
            "COMMIT AND CHAIN",
            "SELECT 1",
            "ROLLBACK; SELECT 1",
            "",
        ] {
            assert!(!ends_transaction(sql), "{sql}");
        }
    }
}
