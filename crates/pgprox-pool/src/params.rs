//! Session parameters, recorded once and replayed onto whichever connection
//! the session lands on next.
//!
//! # Why this exists
//!
//! `SET search_path = tenant_acme` is one of the most common things an
//! application does on connect, and under transaction pooling the connection it
//! ran on is gone by the next statement. Without replay every such session
//! would have to pin, and pinning on `search_path` alone would cost most of the
//! multiplexing ratio.
//!
//! So a small set of parameters is recorded here and reissued on acquire.
//! Everything else pins, in [`crate::pin`].
//!
//! # Only what actually differs
//!
//! Replay compares against the target connection's current values and issues
//! only the parameters that differ. A warm connection that already has the
//! right `search_path` costs nothing, which matters because acquire is a
//! declared hot path and a session with eight recorded parameters would
//! otherwise pay eight round trips to reach its first query.
//!
//! # `SET LOCAL` is not recorded
//!
//! It is scoped to the transaction, so by the time the connection is released
//! it has already been undone. Recording it would replay a setting the client
//! deliberately made temporary onto a connection where its transaction no
//! longer exists.

use std::collections::BTreeMap;

use crate::pin::Replayable;

/// A session's recorded parameters.
///
/// Ordered, so replay is deterministic and two connections given the same
/// session receive the same statements in the same order. Debugging a
/// parameter-related bug across two nodes is hard enough without the ordering
/// varying between them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionParams {
    values: BTreeMap<String, String>,
}

/// What a statement did to the session's parameters.
#[derive(Clone, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum ParamChange {
    /// A parameter was recorded, and must be replayed from now on.
    Recorded {
        /// The normalised parameter name.
        name: String,
    },
    /// A parameter was cleared, so it returns to the server's default.
    Cleared {
        /// The normalised parameter name.
        name: String,
    },
    /// Every parameter was cleared, as `RESET ALL` and `DISCARD ALL` do.
    ClearedAll,
    /// The statement was transaction-scoped, so nothing was recorded.
    ///
    /// Distinguished from "not a `SET`" so a caller can tell that a `SET LOCAL`
    /// was understood and deliberately ignored rather than missed.
    TransactionScoped,
}

impl SessionParams {
    /// A session with no recorded parameters.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many parameters are recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether nothing is recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// The recorded value of a parameter.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(&normalise(name)).map(String::as_str)
    }

    /// The recorded value of a parameter already in normal form, as
    /// [`Self::iter`] hands names out.
    ///
    /// [`Self::get`] without the allocation `normalise` makes, for a caller on
    /// the acquire path comparing one memory against another. `M102.1`.
    #[must_use]
    pub fn get_normalised(&self, name: &str) -> Option<&str> {
        debug_assert_eq!(name, normalise(name), "a name not in normal form");
        self.values.get(name).map(String::as_str)
    }

    /// Records a parameter directly.
    ///
    /// Used for values learned from a `ParameterStatus` rather than from
    /// client SQL, which is how `client_encoding` and `DateStyle` arrive.
    pub fn record(&mut self, name: &str, value: &str) {
        self.values.insert(normalise(name), value.to_owned());
    }

    /// Clears one parameter.
    pub fn clear(&mut self, name: &str) {
        self.values.remove(&normalise(name));
    }

    /// Clears everything.
    pub fn clear_all(&mut self) {
        self.values.clear();
    }

    /// Records what a statement did, if it was a parameter change worth
    /// recording.
    ///
    /// Only parameters on `allowlist` are recorded. Anything else is left
    /// alone here and pins the session instead, so a parameter is never both
    /// replayed and pinned on, and never neither.
    ///
    /// # Every statement in the string
    ///
    /// The simple query protocol allows several, and
    /// [`crate::pin::pin_reason`] reads all of them. This read the first and
    /// stopped, so `SET statement_timeout='5s'; SET search_path=tenant1`
    /// recorded the timeout, dropped the search path, and pinned on neither
    /// because both names are replayable. The session was then moved onto a
    /// connection carrying whoever used it last, which is the failure the
    /// "never neither" sentence above exists to rule out. `M24.1`.
    ///
    /// The split comes from [`pgprox_core::sql`] rather than from a scan here,
    /// for the reason this crate's `AGENTS.md` gives: a second scanner
    /// disagrees with the first, and this is the second.
    ///
    /// Returns the last change the string made, which is what the session's
    /// state now reflects, or [`None`] if it made none.
    pub fn observe_statement(&mut self, sql: &str, allowlist: Replayable) -> Option<ParamChange> {
        let mut last = None;
        for statement in pgprox_core::sql::statements(sql) {
            if let Some(change) = self.observe_one(statement, allowlist) {
                last = Some(change);
            }
        }
        last
    }

    /// Records what one statement did.
    fn observe_one(&mut self, sql: &str, allowlist: Replayable) -> Option<ParamChange> {
        let statement = ParsedSet::parse(sql)?;
        match statement {
            ParsedSet::Local => Some(ParamChange::TransactionScoped),
            ParsedSet::ResetAll => {
                self.clear_all();
                Some(ParamChange::ClearedAll)
            }
            ParsedSet::Reset(name) => {
                let name = normalise(&name);
                if !allowed(&name, allowlist) {
                    return None;
                }
                self.clear(&name);
                Some(ParamChange::Cleared { name })
            }
            ParsedSet::Set(name, value) => {
                let name = normalise(&name);
                if !allowed(&name, allowlist) {
                    return None;
                }
                self.record(&name, &value);
                Some(ParamChange::Recorded { name })
            }
        }
    }

    /// The statements needed to make `current` match this session.
    ///
    /// Only the differences, so a warm connection that already matches costs
    /// nothing. A parameter this session recorded and the connection does not
    /// have is set; one the connection carries from a previous session and this
    /// one never mentioned is reset, because leaving it would leak the previous
    /// session's state into this one.
    #[must_use]
    pub fn replay_onto(&self, current: &Self) -> Vec<String> {
        let mut statements = Vec::new();

        for (name, value) in &self.values {
            if current.values.get(name) != Some(value) {
                statements.push(format!("SET {name} = {}", quote(value)));
            }
        }

        // The direction that is easy to forget. A connection carrying
        // `search_path` from whoever used it last would silently give this
        // session another tenant's schema.
        for name in current.values.keys() {
            if !self.values.contains_key(name) {
                statements.push(format!("RESET {name}"));
            }
        }

        statements
    }

    /// Records on a *connection's* memory what a client statement may have
    /// done to it.
    ///
    /// The session side is [`Self::observe_statement`], and it records the
    /// value the client asked for. The connection side cannot: the statement
    /// may be inside a transaction that rolls back, which undoes the `SET` on
    /// the server while the session's memory keeps it. So every name the
    /// statement touched becomes unknown rather than recorded, and the next
    /// borrower sets or resets it whatever it holds. A replay that was not
    /// needed costs one statement; a replay skipped because the memory was
    /// wrong is a session reading another tenant's `search_path`. `M94.1`.
    ///
    /// Only names on `allowlist`, for two reasons. Anything else pins the
    /// session, so it is not this memory's to track. And the next borrower
    /// would be sent a `RESET` for it, which the server refuses outright for
    /// a name it does not know, and a refused replay fails the borrow.
    ///
    /// `RESET ALL` and `DISCARD ALL` make every name the connection was known
    /// to carry unknown, the tenant's own `statement_timeout` among them:
    /// it is set by the proxy, not by the session, and the client has just
    /// reset it.
    pub fn observe_on_connection(&mut self, sql: &str, allowlist: Replayable) {
        for statement in pgprox_core::sql::statements(sql) {
            match ParsedSet::parse(statement) {
                None | Some(ParsedSet::Local) => {}
                Some(ParsedSet::ResetAll) => {
                    for value in self.values.values_mut() {
                        UNKNOWN.clone_into(value);
                    }
                }
                Some(ParsedSet::Reset(name) | ParsedSet::Set(name, _)) => {
                    let name = normalise(&name);
                    if allowed(&name, allowlist) {
                        self.values.insert(name, UNKNOWN.to_owned());
                    }
                }
            }
        }
    }

    /// The recorded parameters, in replay order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// The value a connection's memory holds for a parameter it cannot vouch for.
///
/// No session can hold it: Postgres refuses a NUL in any string it is sent, so
/// a value read from client SQL never contains one, and so it never equals what
/// a session asks for. [`SessionParams::replay_onto`] therefore sets the name
/// when the session has it and resets it when the session does not, which is
/// exactly what a name of unknown value needs. It is only ever compared, never
/// quoted or sent: `replay_onto` writes the session's values, not the
/// connection's.
const UNKNOWN: &str = "\0unknown";

/// Whether a parameter may be replayed rather than pinned on.
fn allowed(name: &str, allowlist: Replayable) -> bool {
    allowlist.contains(name)
}

/// Parameter names are case-insensitive in Postgres, so `TimeZone` and
/// `timezone` are one parameter and must not become two entries that replay
/// twice and disagree.
fn normalise(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

/// Quotes a value for reissuing.
///
/// Anything not a bare identifier or a plain number is single-quoted, with
/// embedded quotes doubled. A `search_path` of `"my schema"` has to survive the
/// round trip intact, and this text is built from client input, so an unescaped
/// quote here would be the proxy issuing SQL a client composed.
fn quote(value: &str) -> String {
    let bare = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-');
    if bare {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "''"))
}

/// A parsed parameter statement.
enum ParsedSet {
    /// `SET x = y`, or `SET x TO y`.
    Set(String, String),
    /// `RESET x`.
    Reset(String),
    /// `RESET ALL`, or `DISCARD ALL`.
    ResetAll,
    /// `SET LOCAL ...`, or another transaction-scoped form.
    Local,
}

impl ParsedSet {
    /// Reads a parameter statement, or [`None`] if it is not one.
    ///
    /// Through [`pgprox_core::sql::Lexer`] throughout, not only at the start.
    /// This used to skip leading trivia once and then read every word after
    /// with `split_whitespace`, which is comment-blind past that first skip:
    /// `SET /* c */ search_path = x` read `/*` as the parameter name rather
    /// than skipping the comment and finding `search_path`. A quoted name is
    /// still refused here rather than read: `Token::Word` does not match
    /// [`pgprox_core::sql::Token::Quoted`], so `SET "search_path" = x` still
    /// returns [`None`] and still falls through to pinning, which is `M24.2`'s
    /// answer and not this finding's to change.
    fn parse(sql: &str) -> Option<Self> {
        use pgprox_core::sql::{Lexer, Token};

        let mut lexer = Lexer::new(sql);
        let Some(Token::Word(verb)) = lexer.next() else {
            return None;
        };

        if verb.eq_ignore_ascii_case("discard") {
            // `DISCARD ALL` resets parameters among much else. The narrower
            // forms leave them alone.
            let Some(Token::Word(what)) = lexer.next() else {
                return None;
            };
            return what.eq_ignore_ascii_case("all").then_some(Self::ResetAll);
        }

        if verb.eq_ignore_ascii_case("reset") {
            let Some(Token::Word(name)) = lexer.next() else {
                return None;
            };
            if name.eq_ignore_ascii_case("all") {
                return Some(Self::ResetAll);
            }
            return Some(Self::Reset(name.to_owned()));
        }

        if !verb.eq_ignore_ascii_case("set") {
            return None;
        }

        // `SET LOCAL ...` is transaction-scoped and never recorded. `SET
        // SESSION ...` is the ordinary form spelled out, and consumed so the
        // real parameter name is read next. Any other word here is not a
        // scope word at all, it is the parameter name, so the lexer is left
        // where it was rather than advanced past it.
        let mut probe = lexer.clone();
        if let Some(Token::Word(scope)) = probe.next() {
            if scope.eq_ignore_ascii_case("local") {
                return Some(Self::Local);
            }
            if scope.eq_ignore_ascii_case("session") {
                lexer = probe;
            }
        }

        let Some(Token::Word(name)) = lexer.next() else {
            return None;
        };
        // `SET TRANSACTION ...` and `SET CONSTRAINTS ...` are not parameters.
        if name.eq_ignore_ascii_case("transaction") || name.eq_ignore_ascii_case("constraints") {
            return Some(Self::Local);
        }

        let mut probe = lexer.clone();
        let matched_operator = match probe.next() {
            Some(Token::Punct('=')) => true,
            Some(Token::Word(w)) => w.eq_ignore_ascii_case("to"),
            _ => false,
        };
        if !matched_operator {
            return None;
        }
        lexer = probe;
        lexer.skip_trivia();

        // The value's own quoting and case must reach `unquote` unchanged,
        // which is why this reads the lexer's remaining raw text rather than
        // tokenizing further.
        let value = lexer.rest().trim();
        Some(Self::Set(name.to_owned(), unquote(value).to_owned()))
    }
}

/// Strips one layer of quotes from a value.
fn unquote(value: &str) -> &str {
    for quote in ['\'', '"'] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            return &value[1..value.len() - 1];
        }
    }
    value
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_normalised_name_reads_what_get_reads() {
        // `M102.8`. `resume::carries` compares memories through this, and a
        // wrong answer is a replay skipped that should have run.
        let mut params = SessionParams::new();
        params.record("Search_Path", "a, b");
        assert_eq!(params.get_normalised("search_path"), Some("a, b"));
        assert_eq!(
            params.get_normalised("search_path"),
            params.get("SEARCH_PATH")
        );
        assert_eq!(params.get_normalised("timezone"), None);
    }

    /// `M14.21`. Three mutants survived in this file, all in the two functions
    /// that decide how a value is written back out. That matters more than a
    /// parser usually would: these run when a session's `SET` state is replayed
    /// onto a fresh upstream connection, which is what makes transaction
    /// pooling transparent. Quoting a value wrongly is not a crash. It is a
    /// session that comes back with a different setting than it asked for.
    #[test]
    fn a_value_is_left_bare_only_when_every_character_allows_it() {
        // `quote`'s guard is a chain of alternatives:
        //   is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-'
        // Turning any `||` into `&&` makes the test unsatisfiable, because no
        // character is alphanumeric *and* an underscore, so every value gets
        // quoted. Nothing noticed, because no test asked for a bare value
        // containing a dot or a dash.
        for bare in [
            "utf8",
            "read_committed",
            "on",
            "ISO",
            "9",
            "a_b",
            "1.5",        // the `.` alternative
            "read-only",  // the `-` alternative
            "UTC.0-1_x9", // all four at once
        ] {
            assert_eq!(quote(bare), bare, "{bare} should need no quoting");
        }

        // And anything else is quoted, with embedded quotes doubled.
        assert_eq!(quote(""), "''");
        assert_eq!(quote("has space"), "'has space'");
        assert_eq!(quote("it's"), "'it''s'");
        assert_eq!(quote("semi;colon"), "'semi;colon'");
    }

    #[test]
    fn only_a_properly_paired_quote_is_stripped() {
        // `unquote` requires length, a leading quote and a matching trailing
        // one, all three. Any `&&` becoming `||` accepts a value that is not
        // actually quoted and then slices a character off each end regardless.
        assert_eq!(unquote("'utf8'"), "utf8");
        assert_eq!(unquote("\"utf8\""), "utf8");

        // Unpaired: nothing is stripped. This is the case the mutants pass.
        assert_eq!(unquote("'utf8"), "'utf8");
        assert_eq!(unquote("utf8'"), "utf8'");
        assert_eq!(unquote("\"utf8"), "\"utf8");

        // Mismatched kinds are not a pair either.
        assert_eq!(unquote("'utf8\""), "'utf8\"");

        // Too short to be a pair. A single quote character is its own start
        // and end, and stripping it would slice past the string.
        assert_eq!(unquote("'"), "'");
        assert_eq!(unquote("\""), "\"");
        assert_eq!(unquote(""), "");

        // The empty quoted string is a pair, and unwraps to nothing.
        assert_eq!(unquote("''"), "");
    }

    fn observe(params: &mut SessionParams, sql: &str) -> Option<ParamChange> {
        params.observe_statement(sql, Replayable::DEFAULT)
    }

    #[test]
    fn a_set_of_an_allowed_parameter_is_recorded() {
        let mut params = SessionParams::new();
        assert_eq!(
            observe(&mut params, "SET search_path = tenant_acme"),
            Some(ParamChange::Recorded {
                name: "search_path".to_owned()
            })
        );
        assert_eq!(params.get("search_path"), Some("tenant_acme"));
        assert_eq!(params.len(), 1);
        assert!(!params.is_empty());
    }

    #[test]
    fn the_spellings_a_client_actually_uses_all_parse() {
        for sql in [
            "SET search_path = tenant_acme",
            "SET search_path='tenant_acme'",
            "SET search_path TO tenant_acme",
            "set SEARCH_PATH to 'tenant_acme'",
            "SET SESSION search_path = tenant_acme",
            "  SET   search_path   =   tenant_acme  ;",
            "/* orm comment */ SET search_path = tenant_acme",
        ] {
            let mut params = SessionParams::new();
            observe(&mut params, sql);
            assert_eq!(params.get("search_path"), Some("tenant_acme"), "{sql:?}");
        }
    }

    #[test]
    fn a_comment_between_set_and_the_value_does_not_hide_the_parameter() {
        // The previous scanner stripped leading trivia once and then read
        // every later word with `split_whitespace`, which is comment-blind
        // past that first skip. `SET /* c */ search_path = x` read `/*` as
        // the parameter name and never reached `search_path` at all.
        for sql in [
            "SET /* c */ search_path = tenant_acme",
            "SET search_path /* c */ = tenant_acme",
            "SET search_path = /* c */ tenant_acme",
            "SET SESSION /* c */ search_path = tenant_acme",
            "SET /* c1 */ search_path /* c2 */ = /* c3 */ tenant_acme",
        ] {
            let mut params = SessionParams::new();
            observe(&mut params, sql);
            assert_eq!(params.get("search_path"), Some("tenant_acme"), "{sql:?}");
        }
    }

    #[test]
    fn parameter_names_are_case_insensitive() {
        // Otherwise TimeZone and timezone become two entries that replay twice
        // and disagree about the answer.
        let mut params = SessionParams::new();
        observe(&mut params, "SET TimeZone = 'UTC'");
        observe(&mut params, "SET timezone = 'Europe/London'");
        assert_eq!(params.len(), 1, "one parameter became two entries");
        assert_eq!(params.get("TIMEZONE"), Some("Europe/London"));
    }

    #[test]
    fn a_parameter_outside_the_allowlist_is_not_recorded() {
        // It pins instead. A parameter must never be both replayed and pinned
        // on, and never neither.
        let mut params = SessionParams::new();
        assert_eq!(observe(&mut params, "SET work_mem = '256MB'"), None);
        assert!(params.is_empty());

        assert_eq!(
            crate::pin::pin_reason("SET work_mem = '256MB'", Replayable::DEFAULT),
            Some(crate::pin::PinReason::UnreplayableSet),
            "a parameter was neither replayed nor pinned on"
        );
    }

    #[test]
    fn every_replayable_parameter_is_recorded_rather_than_pinning() {
        // The other direction of the same invariant, across the whole list.
        for name in Replayable::DEFAULT.names() {
            let sql = format!("SET {name} = 'x'");
            let mut params = SessionParams::new();
            assert!(
                observe(&mut params, &sql).is_some(),
                "{name} is on the allowlist but was not recorded"
            );
            assert_eq!(
                crate::pin::pin_reason(&sql, Replayable::DEFAULT),
                None,
                "{name} was recorded and also pinned"
            );
        }
    }

    #[test]
    fn set_local_is_understood_and_deliberately_not_recorded() {
        // It is undone by the time the connection is released, so replaying it
        // would reissue a setting the client made temporary onto a connection
        // where its transaction no longer exists.
        let mut params = SessionParams::new();
        assert_eq!(
            observe(&mut params, "SET LOCAL search_path = other"),
            Some(ParamChange::TransactionScoped)
        );
        assert!(params.is_empty());
    }

    #[test]
    fn transaction_scoped_forms_are_not_parameters() {
        let mut params = SessionParams::new();
        assert_eq!(
            observe(&mut params, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
            Some(ParamChange::TransactionScoped)
        );
        assert_eq!(
            observe(&mut params, "SET CONSTRAINTS ALL DEFERRED"),
            Some(ParamChange::TransactionScoped)
        );
        assert!(params.is_empty());
    }

    #[test]
    fn reset_clears_one_and_reset_all_clears_everything() {
        let mut params = SessionParams::new();
        observe(&mut params, "SET search_path = acme");
        observe(&mut params, "SET TimeZone = 'UTC'");
        assert_eq!(params.len(), 2);

        assert_eq!(
            observe(&mut params, "RESET search_path"),
            Some(ParamChange::Cleared {
                name: "search_path".to_owned()
            })
        );
        assert_eq!(params.len(), 1);

        assert_eq!(
            observe(&mut params, "RESET ALL"),
            Some(ParamChange::ClearedAll)
        );
        assert!(params.is_empty());
    }

    #[test]
    fn discard_all_clears_parameters_and_narrower_discards_do_not() {
        let mut params = SessionParams::new();
        observe(&mut params, "SET search_path = acme");

        assert_eq!(observe(&mut params, "DISCARD PLANS"), None);
        assert_eq!(params.len(), 1, "DISCARD PLANS cleared parameters");

        assert_eq!(
            observe(&mut params, "DISCARD ALL"),
            Some(ParamChange::ClearedAll)
        );
        assert!(params.is_empty());
    }

    #[test]
    fn an_ordinary_statement_changes_nothing() {
        let mut params = SessionParams::new();
        for sql in ["SELECT 1", "BEGIN", "", "SET", "RESET", "DISCARD"] {
            assert_eq!(observe(&mut params, sql), None, "{sql:?}");
        }
        assert!(params.is_empty());
    }

    #[test]
    fn replay_issues_only_what_differs() {
        // Acquire is a hot path. A session with eight parameters would
        // otherwise pay eight round trips before its first query.
        let mut session = SessionParams::new();
        session.record("search_path", "acme");
        session.record("timezone", "UTC");

        let mut warm = SessionParams::new();
        warm.record("search_path", "acme");
        warm.record("timezone", "UTC");
        assert!(
            session.replay_onto(&warm).is_empty(),
            "a connection that already matched was reconfigured anyway"
        );

        let mut partial = SessionParams::new();
        partial.record("search_path", "acme");
        assert_eq!(session.replay_onto(&partial), vec!["SET timezone = UTC"]);
    }

    #[test]
    fn replay_resets_what_the_previous_session_left_behind() {
        // The direction that is easy to forget. A connection still carrying
        // search_path from whoever used it last would silently hand this
        // session another tenant's schema.
        let session = SessionParams::new();
        let mut used = SessionParams::new();
        used.record("search_path", "someone_else");

        assert_eq!(
            session.replay_onto(&used),
            vec!["RESET search_path"],
            "another tenant's search_path survived into this session"
        );
    }

    #[test]
    fn replay_is_deterministic() {
        // Two nodes given the same session must issue the same statements in
        // the same order, or a parameter bug reproduces on one and not the
        // other.
        let mut session = SessionParams::new();
        session.record("timezone", "UTC");
        session.record("search_path", "acme");
        session.record("application_name", "app");

        let empty = SessionParams::new();
        let first = session.replay_onto(&empty);
        assert_eq!(first, session.replay_onto(&empty));
        assert_eq!(
            first,
            vec![
                "SET application_name = app",
                "SET search_path = acme",
                "SET timezone = UTC",
            ]
        );
    }

    #[test]
    fn a_value_needing_quotes_gets_them_and_keeps_its_content() {
        // This text becomes SQL the proxy issues, built from client input. An
        // unescaped quote here would be the proxy running SQL a client wrote.
        let mut session = SessionParams::new();
        session.record("search_path", "my schema");
        session.record("application_name", "it's mine");

        let statements = session.replay_onto(&SessionParams::new());
        assert_eq!(
            statements,
            vec![
                "SET application_name = 'it''s mine'",
                "SET search_path = 'my schema'",
            ]
        );
    }

    #[test]
    fn a_value_that_needs_no_quotes_does_not_get_them() {
        let mut session = SessionParams::new();
        session.record("search_path", "public");
        session.record("statement_timeout", "5000");
        session.record("timezone", "Europe/London");

        let statements = session.replay_onto(&SessionParams::new());
        assert!(
            statements.contains(&"SET search_path = public".to_owned()),
            "{statements:?}"
        );
        assert!(statements.contains(&"SET statement_timeout = 5000".to_owned()));
        assert!(
            statements.contains(&"SET timezone = 'Europe/London'".to_owned()),
            "a slash is not bare, so the value must be quoted: {statements:?}"
        );
    }

    #[test]
    fn an_empty_value_is_quoted_rather_than_emitted_bare() {
        // `SET search_path = ` is a syntax error; `SET search_path = ''` is a
        // real and different thing a client can ask for.
        let mut session = SessionParams::new();
        session.record("search_path", "");
        assert_eq!(
            session.replay_onto(&SessionParams::new()),
            vec!["SET search_path = ''"]
        );
    }

    #[test]
    fn a_quoted_value_is_stored_unquoted() {
        // Storing the quotes would double them on replay.
        let mut params = SessionParams::new();
        observe(&mut params, "SET search_path = 'acme'");
        assert_eq!(params.get("search_path"), Some("acme"));
        assert_eq!(
            params.replay_onto(&SessionParams::new()),
            vec!["SET search_path = acme"]
        );
    }

    #[test]
    fn recorded_parameters_can_be_read_back_in_order() {
        let mut params = SessionParams::new();
        params.record("timezone", "UTC");
        params.record("search_path", "acme");

        let pairs: Vec<(&str, &str)> = params.iter().collect();
        assert_eq!(pairs, vec![("search_path", "acme"), ("timezone", "UTC")]);
    }

    #[test]
    fn a_set_after_a_semicolon_is_recorded_too() {
        // `M24.1`. This read the first statement of the string and stopped,
        // while `pin.rs` read every one. Both names below are replayable, so
        // neither pins, and the search path was simply lost: the session was
        // recorded as movable and came back on a connection carrying whatever
        // the last session left there.
        let mut params = SessionParams::new();
        params.observe_statement(
            "SET statement_timeout = '5s'; SET search_path = tenant1",
            Replayable::DEFAULT,
        );

        assert_eq!(params.get("statement_timeout"), Some("5s"));
        assert_eq!(
            params.get("search_path"),
            Some("tenant1"),
            "a SET after a semicolon was neither recorded here nor pinned on"
        );
    }

    #[test]
    fn every_replayable_set_in_a_string_is_recorded_wherever_it_sits() {
        // The promise `observe_statement`'s own documentation makes: a
        // parameter is never both replayed and pinned on, and never neither.
        // The dangerous half is "never neither", which only bites when nothing
        // in the string pins, so every statement here is on the allowlist.
        for sql in [
            "SET search_path = tenant1; SET timezone = 'UTC'",
            "SELECT 1; SET search_path = tenant1",
            "BEGIN; SET search_path = tenant1; COMMIT",
            "SET timezone = 'UTC'; SET search_path = tenant1;",
        ] {
            let mut params = SessionParams::new();
            params.observe_statement(sql, Replayable::DEFAULT);

            assert!(
                crate::pin::pin_reason(sql, Replayable::DEFAULT).is_none(),
                "{sql}: nothing here should pin, or the test proves nothing"
            );
            assert_eq!(
                params.get("search_path"),
                Some("tenant1"),
                "{sql}: the session was left movable with its search_path lost"
            );
        }
    }

    #[test]
    fn a_quoted_parameter_name_pins_instead_of_being_recorded() {
        // `M24.2`, the other half. This side does not record it, because the
        // quotes survive `normalise` and the name misses the allowlist, and
        // that is the right answer as long as the pin side pins. It did not.
        //
        // Asserted together, in one test, because the failure was that the two
        // halves each did the safe thing on their own and the pair left the
        // setting nowhere.
        let sql = r#"SET "search_path" = 'tenant1'"#;

        let mut params = SessionParams::new();
        assert_eq!(params.observe_statement(sql, Replayable::DEFAULT), None);
        assert_eq!(params.get("search_path"), None);
        assert_eq!(params.get(r#""search_path""#), None);

        assert_eq!(
            crate::pin::pin_reason(sql, Replayable::DEFAULT),
            Some(crate::pin::PinReason::UnreplayableSet),
            "not recorded here and not pinned there is the one outcome ruled out"
        );
    }

    #[test]
    fn a_reset_after_a_semicolon_is_heard_too() {
        // The other direction, and the one that leaks rather than loses: a
        // session that reset a parameter and was recorded as still holding it
        // has the old value replayed onto its next connection.
        let mut params = SessionParams::new();
        params.record("search_path", "tenant1");
        params.observe_statement("SELECT 1; RESET search_path", Replayable::DEFAULT);
        assert_eq!(params.get("search_path"), None, "the reset was not heard");

        let mut all = SessionParams::new();
        all.record("search_path", "tenant1");
        all.observe_statement("SELECT 1; DISCARD ALL", Replayable::DEFAULT);
        assert!(all.is_empty(), "the DISCARD ALL was not heard");
    }

    #[test]
    fn the_change_reported_is_the_last_one_the_string_made() {
        // A string can make several. The session's state is what the last one
        // left, so that is what is reported.
        let mut params = SessionParams::new();
        assert_eq!(
            params.observe_statement(
                "SET timezone = 'UTC'; SET search_path = tenant1",
                Replayable::DEFAULT
            ),
            Some(ParamChange::Recorded {
                name: "search_path".to_owned()
            })
        );

        // And a string that changed nothing still reports nothing, so a caller
        // can tell "not a parameter statement" from "one I ignored".
        assert_eq!(
            params.observe_statement("SELECT 1; SELECT 2", Replayable::DEFAULT),
            None
        );
    }

    #[test]
    fn clearing_by_hand_matches_clearing_by_statement() {
        let mut a = SessionParams::new();
        a.record("search_path", "acme");
        a.clear("SEARCH_PATH");
        assert!(a.is_empty(), "clear did not normalise the name");

        let mut b = SessionParams::new();
        b.record("search_path", "acme");
        b.clear_all();
        assert_eq!(a, b);
    }
    /// A connection known to carry `search_path = a` and `statement_timeout`.
    fn warm() -> SessionParams {
        let mut connection = SessionParams::new();
        connection.record("search_path", "a");
        connection.record("statement_timeout", "7000");
        connection
    }

    #[test]
    fn a_name_the_client_set_on_a_connection_is_set_again_even_to_the_same_value() {
        // `M94.1`. The `SET` may sit in a transaction that rolls back, so the
        // session's memory says `a` and the server says something else. The
        // next session that wants `a` has to be sent it.
        let mut connection = warm();
        connection.observe_on_connection("SET search_path = a", Replayable::DEFAULT);

        let mut session = SessionParams::new();
        session.record("search_path", "a");
        session.record("statement_timeout", "7000");
        assert_eq!(
            session.replay_onto(&connection),
            vec!["SET search_path = a"]
        );

        // And a session that never set it gets it reset, not inherited.
        let mut other = SessionParams::new();
        other.record("statement_timeout", "7000");
        assert_eq!(other.replay_onto(&connection), vec!["RESET search_path"]);
    }

    #[test]
    fn a_reset_by_the_client_leaves_the_name_to_be_settled_by_the_next_borrower() {
        let mut connection = warm();
        connection.observe_on_connection("RESET search_path", Replayable::DEFAULT);

        let mut session = SessionParams::new();
        session.record("search_path", "a");
        session.record("statement_timeout", "7000");
        assert_eq!(
            session.replay_onto(&connection),
            vec!["SET search_path = a"]
        );
    }

    #[test]
    fn reset_all_makes_every_name_unknown_including_the_proxy_s_own() {
        // The tenant's `statement_timeout` is set by the proxy and never
        // appears in the session's memory, and `RESET ALL` clears it on the
        // server all the same. Left recorded, the next borrow would skip it
        // and the tenant's cap on runaway queries would be gone.
        for sql in ["RESET ALL", "DISCARD ALL", "SELECT 1; RESET ALL"] {
            let mut connection = warm();
            connection.observe_on_connection(sql, Replayable::DEFAULT);

            let mut session = SessionParams::new();
            session.record("statement_timeout", "7000");
            assert_eq!(
                session.replay_onto(&connection),
                vec!["SET statement_timeout = 7000", "RESET search_path"],
                "after {sql}"
            );
        }
    }

    #[test]
    fn what_cannot_have_changed_a_connection_leaves_its_memory_alone() {
        for sql in [
            "SELECT 1",
            "SET LOCAL search_path = b",
            "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            // Not on the list: it pins the session instead, and a `RESET` of a
            // name the server does not know would fail the next borrow.
            "SET myapp.tenant = 'x'",
            "RESET myapp.tenant",
        ] {
            let mut connection = warm();
            connection.observe_on_connection(sql, Replayable::DEFAULT);
            assert_eq!(connection, warm(), "after {sql}");
        }
    }

    #[test]
    fn every_statement_in_a_simple_query_marks_what_it_touched() {
        let mut connection = SessionParams::new();
        connection.observe_on_connection(
            "SET application_name = x; SET TimeZone = 'UTC'",
            Replayable::DEFAULT,
        );
        assert!(connection.get("application_name").is_some());
        assert!(connection.get("timezone").is_some());
        assert_ne!(connection.get("timezone"), Some("UTC"));
    }
}
