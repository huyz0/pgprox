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

pub use pgprox_pool::statements::InFlight;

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
        self.note_class(sql.map_or(InFlight::Commit, classify_sql));
    }

    /// Note a Bind using the classification attached to the session's
    /// statement. Missing SQL still means the outcome could be a commit.
    pub fn note_bind(
        &mut self,
        statements: &mut pgprox_pool::statements::SessionStatements,
        name: &str,
    ) {
        self.note_class(
            statements
                .classify_for_bind(name, classify_sql)
                .unwrap_or(InFlight::Commit),
        );
    }

    fn note_class(&mut self, class: InFlight) {
        match class {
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

    /// Whether any extended-protocol frame was noted: the client then expects
    /// that protocol's completions, which a bare `ROLLBACK` tag is not.
    #[must_use]
    pub const fn is_extended(&self) -> bool {
        self.has(Self::PROTOCOL)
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

/// The words of `sql`, and each `;`, without allocating: slices of `sql`.
///
/// With `aware` it skips `--` and `/* */` comments and `'...'` strings. That
/// is deliberately crude, and it can be fooled into hiding words: a quote
/// inside a dollar-quoted body or a quoted identifier opens a string that
/// never closes. So nothing that has to be seen is read through it. Without
/// `aware` every word in the text is yielded, quoted or not, which can only
/// add words. Found in review: the first version read `COMMIT` through the
/// aware scan, and `$$it's$$; COMMIT` hid it.
struct Words<'a> {
    sql: &'a str,
    at: usize,
    aware: bool,
}

impl<'a> Words<'a> {
    const fn new(sql: &'a str, aware: bool) -> Self {
        Self { sql, at: 0, aware }
    }
}

impl<'a> Iterator for Words<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let bytes = self.sql.as_bytes();
        while let Some(&b) = bytes.get(self.at) {
            let next = bytes.get(self.at + 1).copied();
            if b.is_ascii_alphanumeric() || b == b'_' {
                let start = self.at;
                while bytes
                    .get(self.at)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                {
                    self.at += 1;
                }
                return self.sql.get(start..self.at);
            }
            self.at += 1;
            if b == b';' {
                return Some(";");
            }
            if !self.aware {
                continue;
            }
            if b == b'-' && next == Some(b'-') {
                while bytes.get(self.at).is_some_and(|c| *c != b'\n') {
                    self.at += 1;
                }
            } else if b == b'/' && next == Some(b'*') {
                self.at += 1;
                while self.at < bytes.len()
                    && !(bytes.get(self.at) == Some(&b'*') && bytes.get(self.at + 1) == Some(&b'/'))
                {
                    self.at += 1;
                }
                self.at += 2;
            } else if b == b'\'' {
                while bytes.get(self.at).is_some_and(|c| *c != b'\'') {
                    self.at += 1;
                }
                self.at += 1;
            }
        }
        None
    }
}

/// Whether `sql` holds any quoting the aware scan can misread: a dollar
/// quote, a quoted identifier, or a backslash escape.
fn tricky(sql: &str) -> bool {
    sql.bytes().any(|b| matches!(b, b'$' | b'"' | b'\\'))
}

/// What the aware scan found that matters to [`classify_sql`] and
/// [`ends_transaction`].
#[derive(Default)]
struct Shape<'a> {
    statements: usize,
    first: Option<&'a str>,
    first_has_to: bool,
    first_has_and_or_prepared: bool,
    /// `BEGIN`, `START` and `TRANSACTION` seen anywhere, one bit each.
    opens: u8,
}

impl Shape<'_> {
    /// Whether it may open a transaction: `BEGIN`, or `START TRANSACTION`.
    const fn begins(&self) -> bool {
        self.opens & 1 != 0 || self.opens & 6 == 6
    }
}

fn shape(sql: &str) -> Shape<'_> {
    let mut shape = Shape::default();
    let mut open = false;
    for word in Words::new(sql, true) {
        if word == ";" {
            open = false;
            continue;
        }
        if !open {
            open = true;
            shape.statements += 1;
            if shape.statements == 1 {
                shape.first = Some(word);
            }
        }
        if shape.statements == 1 {
            shape.first_has_to |= word.eq_ignore_ascii_case("TO");
            shape.first_has_and_or_prepared |=
                word.eq_ignore_ascii_case("AND") || word.eq_ignore_ascii_case("PREPARED");
        }
        for (bit, opener) in [(1, "BEGIN"), (2, "START"), (4, "TRANSACTION")] {
            if word.eq_ignore_ascii_case(opener) {
                shape.opens |= bit;
            }
        }
    }
    shape
}

fn is_any(word: Option<&str>, of: &[&str]) -> bool {
    word.is_some_and(|word| of.iter().any(|w| word.eq_ignore_ascii_case(w)))
}

/// What one piece of SQL does to a transaction, as [`Batch`] needs it.
///
/// - [`InFlight::Commit`] if any word anywhere in the text, quoted or not,
///   could end a transaction by committing it: `COMMIT`, `END`, `PREPARE` (as
///   in `PREPARE TRANSACTION`), or `PREPARED` (`COMMIT` or `ROLLBACK
///   PREPARED` acts on another transaction, which this proxy cannot see).
/// - [`InFlight::Rollback`] only for a lone `ROLLBACK` or `ABORT`, and not
///   `ROLLBACK TO`, which keeps the transaction open, nor anything with
///   quoting the scan could misread.
/// - [`InFlight::Begin`] for a `BEGIN` or `START TRANSACTION` anywhere.
/// - [`InFlight::Nothing`] for nothing but separators.
/// - [`InFlight::Statement`] otherwise.
///
/// Runs on each `Query` and the first `Bind` of each statement.
#[must_use]
pub fn classify_sql(sql: &str) -> InFlight {
    if Words::new(sql, false)
        .any(|word| is_any(Some(word), &["COMMIT", "END", "PREPARE", "PREPARED"]))
    {
        return InFlight::Commit;
    }
    let shape = shape(sql);
    if shape.statements == 0 {
        InFlight::Nothing
    } else if shape.statements == 1
        && is_any(shape.first, &["ROLLBACK", "ABORT"])
        && !shape.first_has_to
        && !tricky(sql)
    {
        InFlight::Rollback
    } else if shape.begins() {
        InFlight::Begin
    } else {
        InFlight::Statement
    }
}

/// Whether `sql` is one statement that ends a transaction, as an aborted
/// transaction answers it: `ROLLBACK` or `ABORT`, and `COMMIT` or `END`, which
/// Postgres answers in a failed transaction with the `ROLLBACK` tag. Not
/// `ROLLBACK TO`, nor anything `PREPARED` or `AND CHAIN`, nor anything with
/// quoting the scan could misread.
#[must_use]
pub fn ends_transaction(sql: &str) -> bool {
    let shape = shape(sql);
    shape.statements == 1
        && is_any(shape.first, &["ROLLBACK", "ABORT", "COMMIT", "END"])
        && !shape.first_has_to
        && !shape.first_has_and_or_prepared
        && !tricky(sql)
}

/// Statements Postgres refuses with `25006` before they do anything, when
/// sent alone on a server in recovery: the read-only check runs at executor
/// or utility start. `CALL` and `DO` are not here, because a procedure can
/// act outside the database (`dblink`, an untrusted language) before its
/// first write is refused, and replaying it would act twice. Found in review
/// of `M111.8`.
const REFUSED_BEFORE_RUNNING: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "WITH", "SELECT", "VALUES", "TABLE", "CREATE", "ALTER",
    "DROP", "TRUNCATE", "COMMENT", "GRANT", "REVOKE",
];

/// Whether `sql`, refused with `25006` as its first answer, provably ran
/// nowhere and may be sent once more to a new primary (`M111.8`, ADR 0034).
///
/// One plain statement, outside any transaction control, with no quoting the
/// scan could misread, of a kind refused before it runs.
#[must_use]
pub fn replay_safe(sql: &str) -> bool {
    if classify_sql(sql) != InFlight::Statement || tricky(sql) {
        return false;
    }
    let shape = shape(sql);
    shape.statements == 1 && is_any(shape.first, REFUSED_BEFORE_RUNNING)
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
    fn only_one_statement_refused_before_it_runs_is_replay_safe() {
        for safe in [
            "INSERT INTO t VALUES (1)",
            "update t set a = 1;",
            "  DELETE FROM t  ",
            "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
            "CREATE TABLE t (a int)",
            "INSERT INTO t VALUES ('it''s; fine')",
        ] {
            assert!(replay_safe(safe), "{safe}");
        }
        for unsafe_ in [
            "CALL p()",
            "DO $$BEGIN PERFORM 1; END$$",
            "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)",
            "BEGIN",
            "COMMIT",
            "ROLLBACK",
            "INSERT INTO t VALUES (1); COMMIT",
            "PREPARE p AS INSERT INTO t VALUES (1)",
            "SET x = 1",
            "INSERT INTO t VALUES ($$x$$)",
            "",
            "-- nothing",
        ] {
            assert!(!replay_safe(unsafe_), "{unsafe_}");
        }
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
        // A word that could commit counts wherever it is, quoted or not:
        // over-reporting costs precision, hiding one would cost the truth.
        assert_eq!(classify_sql("SELECT 'commit'"), InFlight::Commit);
        assert_eq!(classify_sql("/* COMMIT */ SELECT 1"), InFlight::Commit);
        // Found in review: quoting the aware scan misreads hid a COMMIT.
        for hidden in [
            "INSERT INTO t VALUES ($$it's$$); COMMIT",
            "SELECT 1 AS \"a--b\"; COMMIT",
            "SELECT E'a\\'b'; COMMIT",
        ] {
            assert_eq!(classify_sql(hidden), InFlight::Commit, "{hidden}");
        }
        // The rest of the scan does skip comments and quotes.
        assert_eq!(classify_sql("SELECT 'it''s'"), InFlight::Statement);
        assert_eq!(
            classify_sql("SELECT 'begin' -- begin\n"),
            InFlight::Statement
        );
        // And a lone ROLLBACK is lone only where nothing could fool the scan.
        assert_eq!(classify_sql("ROLLBACK; SELECT $$x$$"), InFlight::Statement);
    }

    #[test]
    fn cached_binds_preserve_the_full_batch_verdict_after_replacement_and_close() {
        let mut statements = pgprox_pool::statements::SessionStatements::new();
        for name in ["s", ""] {
            for sql in [
                "SELECT 1",
                "COMMIT",
                "BEGIN",
                "ROLLBACK",
                "/* END */ SELECT 1",
                " ; ",
            ] {
                statements.parse(name, sql, &[]);
                let mut expected = Batch::default();
                let mut actual = Batch::default();
                for _ in 0..2 {
                    expected.note(Some(sql));
                    actual.note_bind(&mut statements, name);
                    assert_eq!(actual, expected);
                }
            }
            statements.close(name);
            let mut unknown = Batch::default();
            unknown.note_bind(&mut statements, name);
            assert_eq!(unknown.in_flight(), InFlight::Commit);
        }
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

        assert!(!batch.is_extended());
        batch.note_protocol();
        assert!(batch.is_extended());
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
