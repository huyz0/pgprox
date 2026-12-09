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
    /// What a `RESET` returns to, for a session whose client connected with
    /// settings. Boxed and absent until there is one: every session and every
    /// pooled connection holds one of these inline, and a session future's
    /// size is what a hundred thousand clients cost. `M97.1`.
    resets: Option<Box<Resets>>,
}

/// The values a session's client connected with, and which of them the
/// statement being observed is resetting to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Resets {
    /// What the client connected with, which is what a `RESET` returns to.
    defaults: BTreeMap<String, String>,
    /// Names the statement being observed reset to a client default. The
    /// server will report its own default for them, which is the pooled
    /// connection's and not this session's, so those reports are ignored.
    resetting: std::collections::BTreeSet<String>,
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

    /// Records a value the client connected with, from its startup packet.
    ///
    /// Recorded as the current value too, and kept apart as the value a
    /// `RESET` returns to. `M97.1`, from the `guc` regression test: a client
    /// that connected with `PGDATESTYLE=Postgres, MDY` and ran
    /// `RESET datestyle` got the pooled connection's default, `ISO, MDY`,
    /// because the server resets to what the *connection* opened with.
    pub fn record_default(&mut self, name: &str, value: &str) {
        self.resets
            .get_or_insert_with(Box::default)
            .defaults
            .insert(normalise(name), value.to_owned());
        self.record(name, value);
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
        // What is being reset is not cleared here. A pipeline sends the next
        // statement before the reset's answer arrives, and the reset is still
        // owed its restore: [`Self::restore_statements`] takes the set, and a
        // later `SET` of the same name removes it. `M97.1`, found in review.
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
                match self.resets.as_mut() {
                    Some(resets) => {
                        self.values.clone_from(&resets.defaults);
                        resets.resetting = resets.defaults.keys().cloned().collect();
                    }
                    None => self.values.clear(),
                }
                Some(ParamChange::ClearedAll)
            }
            ParsedSet::Reset(name) => {
                let name = normalise(&name);
                if !allowed(&name, allowlist) {
                    return None;
                }
                let default = self.resets.as_mut().and_then(|resets| {
                    let default = resets.defaults.get(&name).cloned()?;
                    resets.resetting.insert(name.clone());
                    Some(default)
                });
                match default {
                    Some(default) => {
                        self.values.insert(name.clone(), default);
                    }
                    None => self.clear(&name),
                }
                Some(ParamChange::Cleared { name })
            }
            ParsedSet::Set(name, value) => {
                let name = normalise(&name);
                if !allowed(&name, allowlist) {
                    return None;
                }
                if let Some(resets) = self.resets.as_mut() {
                    resets.resetting.remove(&name);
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
                statements.push(format!("SET {name} = {}", replay_value(name, value)));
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

    /// Records the value the server reported for a parameter, in a
    /// `ParameterStatus` sent while one of this session's statements ran.
    ///
    /// The server's word is better than this module's reading of the `SET`,
    /// for the parameters it reports. `M97.1`: `DateStyle` is an output style
    /// and a field order in one value, `SET datestyle TO ymd` changes only the
    /// second, and the last `SET` alone replayed `ymd` onto a connection
    /// whose output style was something else. `SET TIME ZONE` and a rollback
    /// that undoes a `SET` are the same story: the server says what the value
    /// became, and nothing that reads SQL can.
    ///
    /// Only names on `allowlist`. The server reports `server_version`,
    /// `is_superuser` and others that are its own and must never be replayed.
    pub fn observe_reported(&mut self, name: &str, value: &str, allowlist: Replayable) {
        let name = normalise(name);
        let resetting = self
            .resets
            .as_ref()
            .is_some_and(|resets| resets.resetting.contains(&name));
        if allowed(&name, allowlist) && !resetting {
            self.values.insert(name, value.to_owned());
        }
    }

    /// The statements that put back what the last statement reset to a value
    /// the client connected with.
    ///
    /// `M97.1`, from the `guc` regression test. A session pinned to one
    /// connection never has its settings replayed, so `RESET datestyle` on
    /// a client that connected with `PGDATESTYLE` left the connection at its
    /// own default for good. A session that is not pinned would get the value
    /// back at its next checkout, but not for the rest of the transaction it
    /// is in. So the caller runs these right after the statement's answer,
    /// on the same connection. Handed out once.
    pub fn restore_statements(&mut self) -> Vec<String> {
        let Some(resets) = self.resets.as_mut() else {
            return Vec::new();
        };
        let names = std::mem::take(&mut resets.resetting);
        names
            .into_iter()
            .filter_map(|name| {
                let value = self.values.get(&name)?;
                Some(format!("SET {name} = {}", replay_value(&name, value)))
            })
            .collect()
    }

    /// The names this connection's memory cannot vouch for: the ones a client
    /// statement touched since the last replay. See
    /// [`Self::observe_on_connection`].
    #[must_use]
    pub fn unknown_names(&self) -> Vec<String> {
        self.values
            .iter()
            .filter(|(_, value)| value.as_str() == UNKNOWN)
            .map(|(name, _)| name.clone())
            .collect()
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

/// Parameters whose value is a list of names, which Postgres quotes one
/// element at a time (`GUC_LIST_QUOTE` in its own source). Of the replayable
/// ones, only `search_path`.
const LISTS_OF_NAMES: &[&str] = &["search_path"];

/// The `SET` right-hand side that gives a parameter this recorded value.
///
/// Values are recorded in the form the server itself shows them, the text of
/// `SHOW` and of a `ParameterStatus`, so this turns that back into SQL.
///
/// # Always a literal
///
/// `M97.1`. A value used to go back bare whenever its characters allowed it,
/// and a bare word is an identifier, which the server folds to lower case:
/// `SET application_name = 'MyApp'` came back as `myapp`. A string literal is
/// accepted for every parameter type, numbers and booleans included, and
/// means exactly its contents. This text is built from client input, so every
/// embedded quote is doubled: an unescaped one would be the proxy issuing SQL
/// a client composed.
///
/// # A list of names is a list of literals
///
/// `SET search_path = 'public, s1'` is one schema named `public, s1`. The
/// server takes each element of a list-of-names parameter as a separate
/// name, so each goes back as its own literal, which the server reads as
/// exactly that name with no folding.
fn replay_value(name: &str, value: &str) -> String {
    if !LISTS_OF_NAMES.contains(&name) {
        return literal(value);
    }
    let names = setting_names(value);
    if names.is_empty() {
        return literal("");
    }
    names
        .iter()
        .map(|name| literal(name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A single-quoted SQL string literal, embedded quotes doubled.
fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The names in a list-of-names setting, read the way the server reads one:
/// comma separated, a double-quoted element kept exactly (`""` for a quote),
/// and an unquoted one trimmed and folded to lower case.
fn setting_names(setting: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut chars = setting.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&first) = chars.peek() else {
            break;
        };
        let mut name = String::new();
        if first == '"' {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        name.push('"');
                    } else {
                        break;
                    }
                } else {
                    name.push(c);
                }
            }
            while chars.peek().is_some_and(|c| *c != ',') {
                chars.next();
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == ',' {
                    break;
                }
                name.push(c);
                chars.next();
            }
            name = name.trim().to_lowercase();
        }
        names.push(name);
        if chars.next().is_none() {
            break;
        }
    }
    names
}

/// One name as it appears in a list-of-names setting: bare when the server
/// would print it bare, double-quoted otherwise.
fn setting_name(name: &str) -> String {
    let bare = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$');
    if bare {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// A list-of-names value as SQL wrote it, turned into the setting text the
/// server would show for it.
///
/// Each element is a string literal (exactly its contents), a quoted
/// identifier (exactly its contents) or a bare word (folded), separated by
/// commas outside any quotes.
fn sql_names_to_setting(raw: &str) -> String {
    let mut names = Vec::new();
    let mut chars = raw.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&first) = chars.peek() else {
            break;
        };
        let mut name = String::new();
        if first == '\'' || first == '"' {
            chars.next();
            while let Some(c) = chars.next() {
                if c == first {
                    if chars.peek() == Some(&first) {
                        chars.next();
                        name.push(first);
                    } else {
                        break;
                    }
                } else {
                    name.push(c);
                }
            }
            while chars.peek().is_some_and(|c| *c != ',') {
                chars.next();
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == ',' {
                    break;
                }
                name.push(c);
                chars.next();
            }
            name = name.trim().to_lowercase();
        }
        names.push(setting_name(&name));
        if chars.next().is_none() {
            break;
        }
    }
    names.join(", ")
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
            // `RESET TIME ZONE`, the standard's spelling. `M97.1`.
            if name.eq_ignore_ascii_case("time")
                && matches!(lexer.next(), Some(Token::Word(zone)) if zone.eq_ignore_ascii_case("zone"))
            {
                return Some(Self::Reset("timezone".to_owned()));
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
        // `SET TIME ZONE x`, the standard's spelling of `SET timezone = x`, has
        // no `=` or `TO`. `M97.1`: read as a parameter named `time`, it pinned.
        if name.eq_ignore_ascii_case("time") {
            let mut probe = lexer.clone();
            if matches!(probe.next(), Some(Token::Word(zone)) if zone.eq_ignore_ascii_case("zone"))
            {
                probe.skip_trivia();
                return Self::time_zone(probe.rest().trim());
            }
        }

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
        // `SET x TO DEFAULT` is `RESET x`, and recording the word would replay
        // it as a value. `M97.1`.
        if value.eq_ignore_ascii_case("default") {
            return Some(Self::Reset(name.to_owned()));
        }
        let value = if LISTS_OF_NAMES.contains(&normalise(name).as_str()) {
            sql_names_to_setting(value)
        } else {
            unquote(value)
        };
        Some(Self::Set(name.to_owned(), value))
    }
}

impl ParsedSet {
    /// What `SET TIME ZONE <value>` does.
    ///
    /// `LOCAL` and `DEFAULT` reset it. A bare number or an `INTERVAL` is an
    /// offset in hours, which the server reads with the opposite sign to the
    /// same text given as a zone name, so it is not recorded here at all and
    /// [`crate::pin::pin_reason`] pins it instead.
    fn time_zone(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("local") || value.eq_ignore_ascii_case("default") {
            return Some(Self::Reset("timezone".to_owned()));
        }
        let offset = value
            .get(..8)
            .is_some_and(|word| word.eq_ignore_ascii_case("interval"))
            || value.parse::<f64>().is_ok();
        if offset {
            return None;
        }
        Some(Self::Set("timezone".to_owned(), unquote(value)))
    }
}

/// Strips one layer of quotes from a value, undoing the doubling of the quote
/// inside it: `'it''s'` is the value `it's`.
fn unquote(value: &str) -> String {
    for quote in ['\'', '"'] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            let doubled = format!("{quote}{quote}");
            return value[1..value.len() - 1].replace(&doubled, &quote.to_string());
        }
    }
    value.to_owned()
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

    /// `M14.21` found three mutants surviving in the two functions that
    /// decide how a value is written back out, and pinned down when a value
    /// was left bare. `M97.1` removed the bare case: a bare word is folded to
    /// lower case by the server, so nothing goes back bare any more, and what
    /// is left to pin down is the quoting itself.
    #[test]
    fn every_value_is_written_back_as_a_literal_with_its_quotes_doubled() {
        for (value, written) in [
            ("utf8", "'utf8'"),
            ("ISO", "'ISO'"),
            ("9", "'9'"),
            ("UTC.0-1_x9", "'UTC.0-1_x9'"),
            ("", "''"),
            ("has space", "'has space'"),
            ("it's", "'it''s'"),
            ("semi;colon", "'semi;colon'"),
            ("'; DROP TABLE t; --", "'''; DROP TABLE t; --'"),
        ] {
            assert_eq!(literal(value), written, "{value}");
        }
    }

    #[test]
    fn a_name_is_printed_bare_only_where_the_server_would_print_it_bare() {
        for bare in ["public", "_x", "tenant_1", "a$b"] {
            assert_eq!(setting_name(bare), bare);
        }
        assert_eq!(setting_name("$user"), r#""$user""#);
        assert_eq!(setting_name("Mixed"), r#""Mixed""#);
        assert_eq!(setting_name("1st"), r#""1st""#);
        assert_eq!(setting_name("has space"), r#""has space""#);
        assert_eq!(setting_name(r#"q"uote"#), r#""q""uote""#);
        assert_eq!(setting_name(""), r#""""#);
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
        observe(&mut params, "SET search_path = 'acme'");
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
        observe(&mut params, "SET search_path = 'acme'");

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
        assert_eq!(session.replay_onto(&partial), vec!["SET timezone = 'UTC'"]);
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
                "SET application_name = 'app'",
                "SET search_path = 'acme'",
                "SET timezone = 'UTC'",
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
    fn every_replayed_value_is_quoted_whatever_its_characters() {
        // This test said a value that needs no quotes does not get them.
        // `M97.1` reverses it: a bare value is an identifier to the server,
        // folded to lower case, so every value is a literal now.
        let mut session = SessionParams::new();
        session.record("search_path", "public");
        session.record("statement_timeout", "5000");
        session.record("timezone", "Europe/London");

        let statements = session.replay_onto(&SessionParams::new());
        assert!(
            statements.contains(&"SET search_path = 'public'".to_owned()),
            "{statements:?}"
        );
        assert!(statements.contains(&"SET statement_timeout = '5000'".to_owned()));
        assert!(
            statements.contains(&"SET timezone = 'Europe/London'".to_owned()),
            "{statements:?}"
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
            vec!["SET search_path = 'acme'"]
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
        connection.observe_on_connection("SET search_path = 'a'", Replayable::DEFAULT);

        let mut session = SessionParams::new();
        session.record("search_path", "a");
        session.record("statement_timeout", "7000");
        assert_eq!(
            session.replay_onto(&connection),
            vec!["SET search_path = 'a'"]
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
            vec!["SET search_path = 'a'"]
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
                vec!["SET statement_timeout = '7000'", "RESET search_path"],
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
    /// What one session's `SET` replays as, through a fresh connection.
    fn replayed(sql: &str) -> Vec<String> {
        let mut session = SessionParams::new();
        session.observe_statement(sql, Replayable::DEFAULT);
        session.replay_onto(&SessionParams::new())
    }

    #[test]
    fn a_search_path_list_is_replayed_as_a_list_not_as_one_name() {
        // `M97.1`, found by running Postgres's own regression suite through
        // the proxy. `SET search_path TO public, s1` was replayed as
        // `SET search_path = 'public, s1'`, which is one schema whose name
        // contains a comma: `SHOW search_path` answered `"public, s1"` and
        // every unqualified name stopped resolving after a checkout.
        assert_eq!(
            replayed("SET search_path TO public, s1"),
            vec!["SET search_path = 'public', 's1'"]
        );
        // Each element's own quoting is kept: a quoted name keeps its case, a
        // bare one is folded, and a string literal names exactly what it says.
        assert_eq!(
            replayed(r#"SET search_path = "$user", "My Schema", Other, 'Lit'"#),
            vec![r"SET search_path = '$user', 'My Schema', 'other', 'Lit'"]
        );
        assert_eq!(
            replayed("SET search_path = 'it''s', public"),
            vec!["SET search_path = 'it''s', 'public'"]
        );
    }

    #[test]
    fn a_search_path_is_recorded_the_way_the_server_shows_it() {
        // The same text `SHOW search_path` and a `ParameterStatus` give, so a
        // value learned either way compares equal to one read from SQL.
        let mut session = SessionParams::new();
        session.observe_statement(
            r#"SET search_path TO "$user", public, "My Schema""#,
            Replayable::DEFAULT,
        );
        assert_eq!(
            session.get("search_path"),
            Some(r#""$user", public, "My Schema""#)
        );
    }

    #[test]
    fn a_search_path_from_a_startup_option_is_split_the_way_the_server_splits_it() {
        // A startup `-c search_path=a,B` reaches the server as a setting
        // string, which folds unquoted names and keeps quoted ones.
        let mut session = SessionParams::new();
        session.record("search_path", r#"tenant_a, Shared,"Mixed ""Case""""#);
        assert_eq!(
            session.replay_onto(&SessionParams::new()),
            vec![r#"SET search_path = 'tenant_a', 'shared', 'Mixed "Case"'"#]
        );

        let mut empty = SessionParams::new();
        empty.record("search_path", "");
        assert_eq!(
            empty.replay_onto(&SessionParams::new()),
            vec!["SET search_path = ''"]
        );
    }

    #[test]
    fn a_value_keeps_its_case_when_it_is_replayed() {
        // `M97.1`. A value was written back bare whenever its characters
        // allowed it, and a bare word is an identifier, which the server folds:
        // `SET application_name = 'MyApp'` came back as `myapp`.
        assert_eq!(
            replayed("SET application_name = 'MyApp'"),
            vec!["SET application_name = 'MyApp'"]
        );
        assert_eq!(
            replayed("SET timezone TO '-08'"),
            vec!["SET timezone = '-08'"]
        );
        // An embedded quote survives the round trip rather than being doubled
        // twice.
        assert_eq!(
            replayed("SET application_name = 'it''s'"),
            vec!["SET application_name = 'it''s'"]
        );
    }

    #[test]
    fn set_to_default_is_a_reset() {
        let mut session = SessionParams::new();
        session.record("search_path", "a");
        assert_eq!(
            session.observe_statement("SET search_path TO DEFAULT", Replayable::DEFAULT),
            Some(ParamChange::Cleared {
                name: "search_path".to_owned()
            })
        );
        assert!(session.get("search_path").is_none());
    }

    #[test]
    fn what_the_server_reports_is_what_is_replayed() {
        // `M97.1`. `DateStyle` is two settings in one: `SET datestyle TO iso`
        // changes the output and `SET datestyle TO ymd` the field order, and
        // the server's value after both is `ISO, YMD`. Recording the last
        // `SET` alone replayed `ymd` onto a connection whose output style was
        // something else. The server says what the value became, in a
        // `ParameterStatus`, for exactly the parameters this matters most for.
        let mut session = SessionParams::new();
        session.observe_statement("SET datestyle TO ymd", Replayable::DEFAULT);
        session.observe_reported("DateStyle", "ISO, YMD", Replayable::DEFAULT);
        assert_eq!(session.get("datestyle"), Some("ISO, YMD"));
        assert_eq!(
            session.replay_onto(&SessionParams::new()),
            vec!["SET datestyle = 'ISO, YMD'"]
        );

        // Only what the list replays: the rest pins, or is the server's own.
        session.observe_reported("server_version", "17.2", Replayable::DEFAULT);
        session.observe_reported("is_superuser", "on", Replayable::DEFAULT);
        assert_eq!(session.len(), 1);
    }
    #[test]
    fn a_reset_goes_back_to_what_the_client_connected_with() {
        // `M97.1`, from the `guc` regression test. A client that connected
        // with `PGDATESTYLE=Postgres, MDY` and later ran `RESET datestyle`
        // expects `Postgres, MDY` back, because a reset returns to the
        // session's own default and the startup packet set it. On a pooled
        // connection the server's default is whatever that connection opened
        // with, so the session's memory has to hold the client's.
        let mut session = SessionParams::new();
        session.record_default("DateStyle", "Postgres, MDY");
        session.observe_statement("SET datestyle TO iso", Replayable::DEFAULT);
        session.observe_reported("DateStyle", "ISO, MDY", Replayable::DEFAULT);
        assert_eq!(session.get("datestyle"), Some("ISO, MDY"));

        session.observe_statement("RESET datestyle", Replayable::DEFAULT);
        // The server answers the reset with the connection's own default,
        // which is not this session's and must not be taken for it.
        session.observe_reported("DateStyle", "ISO, MDY", Replayable::DEFAULT);
        assert_eq!(session.get("datestyle"), Some("Postgres, MDY"));

        // A later statement's report is believed again.
        session.observe_statement("SET datestyle TO ymd", Replayable::DEFAULT);
        session.observe_reported("DateStyle", "Postgres, YMD", Replayable::DEFAULT);
        assert_eq!(session.get("datestyle"), Some("Postgres, YMD"));
    }

    #[test]
    fn reset_all_goes_back_to_every_startup_value_and_forgets_the_rest() {
        let mut session = SessionParams::new();
        session.record_default("TimeZone", "America/Los_Angeles");
        session.observe_statement("SET timezone TO 'UTC'", Replayable::DEFAULT);
        session.observe_statement("SET search_path TO a", Replayable::DEFAULT);
        session.observe_statement("RESET ALL", Replayable::DEFAULT);
        assert_eq!(session.get("timezone"), Some("America/Los_Angeles"));
        assert!(session.get("search_path").is_none());

        // And a name with no startup value is cleared as before.
        session.observe_statement("SET application_name = x", Replayable::DEFAULT);
        session.observe_statement("RESET application_name", Replayable::DEFAULT);
        assert!(session.get("application_name").is_none());
    }

    #[test]
    fn the_names_a_connection_cannot_vouch_for_are_the_ones_a_client_touched() {
        let mut connection = warm();
        assert!(connection.unknown_names().is_empty());
        connection.observe_on_connection(
            "SET search_path = b; SET application_name = x",
            Replayable::DEFAULT,
        );
        assert_eq!(
            connection.unknown_names(),
            vec!["application_name".to_owned(), "search_path".to_owned()]
        );
    }
    #[test]
    fn a_quoted_list_element_ends_at_the_next_comma_not_at_its_quote() {
        // `M97.1`, found by mutation testing: text between a closing quote and
        // the comma was never exercised, so a reader that stopped at the quote
        // and took the leftover space and comma as an empty name survived.
        assert_eq!(setting_names(r#""Foo" , bar"#), vec!["Foo", "bar"]);
        assert_eq!(sql_names_to_setting("'Foo' , bar"), r#""Foo", bar"#);
        assert_eq!(sql_names_to_setting(r#""s1" ,s2"#), "s1, s2");
    }

    #[test]
    fn reset_time_without_zone_is_not_the_timezone_parameter() {
        // `M97.1`, found by mutation testing. Only `RESET TIME ZONE` is
        // `RESET timezone`; `RESET time` names some other parameter.
        let mut session = SessionParams::new();
        session.observe_statement("SET TIME ZONE 'UTC'", Replayable::DEFAULT);
        session.observe_statement("RESET time", Replayable::DEFAULT);
        assert_eq!(session.get("timezone"), Some("UTC"));
    }

    #[test]
    fn set_time_zone_is_the_timezone_parameter() {
        // `M97.1`. `SET TIME ZONE 'x'` is the SQL-standard spelling of
        // `SET timezone = 'x'`, and was read as a parameter named `time`:
        // not on the list, so it pinned, and `RESET TIME ZONE` was neither
        // recorded nor pinned.
        let mut session = SessionParams::new();
        session.observe_statement("SET TIME ZONE 'America/New_York'", Replayable::DEFAULT);
        assert_eq!(session.get("timezone"), Some("America/New_York"));
        session.observe_statement("SET TIME ZONE LOCAL", Replayable::DEFAULT);
        assert!(session.get("timezone").is_none());
        session.observe_statement("SET TIME ZONE 'UTC'", Replayable::DEFAULT);
        session.observe_statement("RESET TIME ZONE", Replayable::DEFAULT);
        assert!(session.get("timezone").is_none());
        session.observe_statement("set time zone default", Replayable::DEFAULT);
        assert!(session.get("timezone").is_none());

        // A number or an interval is an offset in hours, which means the
        // opposite sign to the same text as a time zone name. Not recorded:
        // the pin scanner pins it instead, so it is never neither.
        session.observe_statement("SET TIME ZONE -8", Replayable::DEFAULT);
        session.observe_statement(
            "SET TIME ZONE INTERVAL '-08:00' HOUR TO MINUTE",
            Replayable::DEFAULT,
        );
        assert!(session.get("timezone").is_none());
    }

    #[test]
    fn a_reset_is_still_offered_after_later_statements_in_the_same_pipeline() {
        // `M97.1`, found in review. A pipeline reads `Parse(RESET datestyle)`
        // and then `Parse(SELECT 1)` before any answer comes back, and the
        // restore runs after the answer. Clearing what was being reset on
        // every statement lost it, and the server's report of the pooled
        // connection's default was then taken as the session's value.
        let mut session = SessionParams::new();
        session.record_default("DateStyle", "Postgres, MDY");
        session.observe_statement("RESET datestyle", Replayable::DEFAULT);
        session.observe_statement("SELECT 1", Replayable::DEFAULT);
        session.observe_reported("DateStyle", "ISO, MDY", Replayable::DEFAULT);
        assert_eq!(session.get("datestyle"), Some("Postgres, MDY"));
        assert_eq!(
            session.restore_statements(),
            vec!["SET datestyle = 'Postgres, MDY'"]
        );
    }

    #[test]
    fn a_reset_to_a_startup_value_is_offered_for_restoring_at_once() {
        // `M97.1`. A session pinned to one connection never has its settings
        // replayed, so a `RESET` of a value the client connected with left
        // that connection at its own default. The statements that put the
        // client's value back are handed out once, right after the reset.
        let mut session = SessionParams::new();
        session.record_default("DateStyle", "Postgres, MDY");
        assert!(session.restore_statements().is_empty());
        session.observe_statement("RESET datestyle", Replayable::DEFAULT);
        assert_eq!(
            session.restore_statements(),
            vec!["SET datestyle = 'Postgres, MDY'"]
        );
        assert!(session.restore_statements().is_empty());

        session.observe_statement("RESET application_name", Replayable::DEFAULT);
        assert!(session.restore_statements().is_empty());
    }
}
