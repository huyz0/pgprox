use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Instant;

use pgprox_core::route::StmtClass;
use pgprox_core::shadow::Writes;
use pgprox_proto::backend::{self, BackendMessage};
use pgprox_proto::frame::{Frame, Tag};
use serde::{Deserialize, Serialize};

/// Redacted reply metadata. Body bytes are deliberately absent.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Outcome {
    pub(super) error: Option<String>,
    pub(super) commands: Vec<String>,
    pub(super) rows: u64,
    pub(super) affected: u64,
    #[serde(default)]
    last_was_commit: bool,
}

impl Outcome {
    pub(super) fn observe(&mut self, tag: u8, body: &[u8]) {
        match tag {
            b'D' => self.rows = self.rows.saturating_add(1),
            b'C' => {
                if let Ok(BackendMessage::CommandComplete { tag }) =
                    backend::decode(&Frame::new(Tag::COMMAND_COMPLETE, body))
                {
                    let mut fields = tag.split_ascii_whitespace();
                    if let Some(command) = fields.next().filter(|word| {
                        word.len() <= 16 && word.bytes().all(|byte| byte.is_ascii_uppercase())
                    }) {
                        self.last_was_commit = command == "COMMIT";
                        if matches!(
                            command,
                            "COPY" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "MOVE" | "FETCH"
                        ) {
                            let affected = fields
                                .last()
                                .and_then(|count| count.parse().ok())
                                .unwrap_or(0);
                            self.affected = self.affected.saturating_add(affected);
                        }
                        if self.commands.len() < 64 {
                            self.commands.push(command.into());
                        }
                    }
                }
            }
            b'E' => {
                if let Ok(BackendMessage::ErrorResponse(error)) =
                    backend::decode(&Frame::new(Tag::ERROR_RESPONSE, body))
                    && error.code.len() == 5
                    && error.code.bytes().all(|b| b.is_ascii_alphanumeric())
                {
                    self.error = Some(error.code.into());
                }
            }
            _ => {}
        }
    }

    pub(super) fn extend(&mut self, next: Self) {
        self.rows = self.rows.saturating_add(next.rows);
        self.affected = self.affected.saturating_add(next.affected);
        self.error = self.error.take().or(next.error);
        if !next.commands.is_empty() {
            self.last_was_commit = next.last_was_commit;
        }
        self.commands
            .extend(next.commands.into_iter().take(64 - self.commands.len()));
    }
}

// Let the spool formatter encode a frame in blocks. The default JSON
// formatter emits the same integer array as Vec<u8>.
fn serialize_frames<S: serde::Serializer>(
    frames: &[Vec<u8>],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    struct FrameBytes<'a>(&'a [u8]);
    impl Serialize for FrameBytes<'_> {
        fn serialize<T: serde::Serializer>(&self, serializer: T) -> Result<T::Ok, T::Error> {
            serializer.serialize_bytes(self.0)
        }
    }
    serializer.collect_seq(frames.iter().map(|frame| FrameBytes(frame)))
}

#[derive(Deserialize, Serialize)]
pub(super) struct Unit {
    #[serde(serialize_with = "serialize_frames")]
    pub(super) frames: Vec<Vec<u8>>,
    #[serde(serialize_with = "serialize_frames")]
    pub(super) restore: Vec<Vec<u8>>,
    pub(super) live: Outcome,
    pub(super) live_micros: u64,
    pub(super) explicit_tx: bool,
    pub(super) commits: bool,
    pub(super) requires_connection: bool,
    #[serde(serialize_with = "serialize_frames")]
    pub(super) projection: Vec<Vec<u8>>,
}

impl Unit {
    pub(super) fn valid(&self) -> bool {
        !self.frames.is_empty()
            && [&self.frames, &self.restore, &self.projection]
                .into_iter()
                .flatten()
                .all(|frame| {
                    frame
                        .get(1..5)
                        .and_then(|length| <[u8; 4]>::try_from(length).ok())
                        .is_some_and(|length| {
                            u32::from_be_bytes(length) as usize + 1 == frame.len()
                        })
                })
    }
}

/// Incremental tagged frame parser. Only captures bodies the caller uses.
#[derive(Default)]
pub(super) struct Frames {
    header: [u8; 5],
    used: usize,
    left: usize,
    keep: bool,
    body: Vec<u8>,
}

impl Frames {
    pub(super) fn push(
        &mut self,
        mut input: &[u8],
        limit: usize,
        front: bool,
        mut frame: impl FnMut(u8, &[u8]) -> bool,
    ) -> bool {
        while !input.is_empty() {
            if self.used < 5 {
                let count = (5 - self.used).min(input.len());
                self.header[self.used..self.used + count].copy_from_slice(&input[..count]);
                self.used += count;
                input = &input[count..];
                if self.used < 5 {
                    break;
                }
                let declared = u32::from_be_bytes([
                    self.header[1],
                    self.header[2],
                    self.header[3],
                    self.header[4],
                ]);
                if declared < 4 {
                    return false;
                }
                self.left = declared as usize - 4;
                self.keep = front || matches!(self.header[0], b'C' | b'E' | b'Z');
                if self.keep && self.left > limit {
                    return false;
                }
            }
            let count = self.left.min(input.len());
            if self.keep {
                self.body.extend_from_slice(&input[..count]);
            }
            self.left -= count;
            input = &input[count..];
            if self.left == 0 {
                let ok = frame(self.header[0], &self.body);
                self.used = 0;
                self.body.clear();
                if !ok {
                    return false;
                }
            }
        }
        true
    }
}

pub(super) fn packet(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(5 + body.len());
    result.push(tag);
    let length = u32::try_from(body.len() + 4).unwrap_or(u32::MAX);
    result.extend_from_slice(&length.to_be_bytes());
    result.extend_from_slice(body);
    result
}

fn cstring(bytes: &[u8]) -> Option<(&str, &[u8])> {
    let length = bytes.iter().position(|byte| *byte == 0)?;
    let value = std::str::from_utf8(&bytes[..length]).ok()?;
    Some((value, &bytes[length + 1..]))
}

/// A frontend frame that replaces or clears the unnamed statement.
pub(super) enum UnnamedChange<'a> {
    Replace(&'a [u8]),
    Clear,
}

pub(super) fn unnamed_change(frame: &[u8]) -> Option<UnnamedChange<'_>> {
    match (frame.first()?, frame.get(5..)) {
        (b'P', Some([0, ..])) => Some(UnnamedChange::Replace(frame)),
        (b'Q', _) | (b'C', Some([b'S', 0, ..])) => Some(UnnamedChange::Clear),
        _ => None,
    }
}

pub(super) fn statement_name(frame: &[u8]) -> Option<&str> {
    let ((b'P', name) | (b'C', [b'S', name @ ..])) = (frame.first()?, frame.get(5..)?) else {
        return None;
    };
    cstring(name).map(|(name, _)| name)
}

pub(super) fn needs_unnamed(frames: &[Vec<u8>]) -> bool {
    for frame in frames {
        if unnamed_change(frame).is_some() {
            return false;
        }
        if referenced_statement(frame) == Some("") {
            return true;
        }
    }
    false
}

fn referenced_statement(frame: &[u8]) -> Option<&str> {
    let body = frame.get(5..)?;
    let name = match (frame[0], body) {
        (b'B', body) => cstring(body)?.1,
        (b'D', [b'S', name @ ..]) => name,
        _ => return None,
    };
    cstring(name).map(|(name, _)| name)
}

pub(super) fn sql(tag: u8, body: &[u8]) -> Option<&str> {
    let input = if tag == b'P' { cstring(body)?.1 } else { body };
    if matches!(tag, b'P' | b'Q') {
        cstring(input).map(|(sql, _)| sql)
    } else {
        None
    }
}

fn command(sql: &str) -> String {
    match pgprox_core::sql::Lexer::new(sql).next() {
        Some(pgprox_core::sql::Token::Word(word)) => word.to_ascii_uppercase(),
        _ => String::new(),
    }
}

fn has_word(sql: &str, word: &str) -> bool {
    pgprox_core::sql::Lexer::new(sql)
        .any(|token| matches!(token, pgprox_core::sql::Token::Word(value) if value.eq_ignore_ascii_case(word)))
}

fn two_phase(sql: &str) -> bool {
    use pgprox_core::sql::{Lexer, Token};

    pgprox_core::sql::statements(sql).into_iter().any(|statement| {
        let mut tokens = Lexer::new(statement);
        matches!((tokens.next(), tokens.next()), (Some(Token::Word(first)), Some(Token::Word(second)))
            if (first.eq_ignore_ascii_case("PREPARE") && second.eq_ignore_ascii_case("TRANSACTION"))
            || ((first.eq_ignore_ascii_case("COMMIT") || first.eq_ignore_ascii_case("ROLLBACK"))
                && second.eq_ignore_ascii_case("PREPARED")))
    })
}

fn read_only(sql: &str) -> bool {
    use pgprox_core::sql::{Lexer, Token};
    if pgprox_route::classify(sql) == StmtClass::ReadOnly {
        return true;
    }
    if pgprox_core::sql::statements(sql).len() != 1 {
        return false;
    }
    let mut tokens = Lexer::new(sql);
    match tokens.next() {
        Some(Token::Word(word)) if word.eq_ignore_ascii_case("COPY") => {
            let mut depth = 0_u32;
            while let Some(token) = tokens.next() {
                match token {
                    Token::Punct('(') => depth += 1,
                    Token::Punct(')') => depth = depth.saturating_sub(1),
                    Token::Word(word) if depth == 0 && word.eq_ignore_ascii_case("FROM") => {
                        return false;
                    }
                    Token::Word(word) if depth == 0 && word.eq_ignore_ascii_case("TO") => {
                        return matches!(tokens.next(), Some(Token::Word(value)) if value.eq_ignore_ascii_case("STDOUT"));
                    }
                    _ => {}
                }
            }
            false
        }
        Some(Token::Word(word))
            if word.eq_ignore_ascii_case("LISTEN") || word.eq_ignore_ascii_case("UNLISTEN") =>
        {
            true
        }
        _ => false,
    }
}

const READ_ONLY_SETTING: &str = "default_transaction_read_only";

fn restorable_setting(name: &str, writes: Writes) -> bool {
    pgprox_pool::pin::Replayable::DEFAULT.contains(name)
        && (writes != Writes::ReadOnly || name != READ_ONLY_SETTING)
}

pub(super) fn can_restore(sql: &str, writes: Writes) -> bool {
    use pgprox_core::sql::{Lexer, Token};
    if pgprox_core::sql::statements(sql).len() != 1 {
        return false;
    }
    let mut tokens = Lexer::new(sql);
    let Some(Token::Word(command)) = tokens.next() else {
        return false;
    };
    if command.eq_ignore_ascii_case("LISTEN") || command.eq_ignore_ascii_case("UNLISTEN") {
        return true;
    }
    if !command.eq_ignore_ascii_case("SET") && !command.eq_ignore_ascii_case("RESET") {
        return false;
    }
    matches!(tokens.next(), Some(Token::Word(name)) if restorable_setting(&name.to_ascii_lowercase(), writes))
}

fn transaction_control(sql: &str) -> bool {
    matches!(
        command(sql).as_str(),
        "BEGIN" | "START" | "COMMIT" | "END" | "ROLLBACK" | "ABORT" | "SAVEPOINT" | "RELEASE"
    )
}

pub(super) fn setting(sql: &str) -> bool {
    matches!(
        command(sql).as_str(),
        "SET" | "RESET" | "LISTEN" | "UNLISTEN"
    )
}

fn control(sql: &str) -> Option<bool> {
    if pgprox_core::sql::statements(sql).len() != 1 {
        return None;
    }
    let mut words = sql.trim().trim_end_matches(';').split_ascii_whitespace();
    let first = words.next()?;
    if first.eq_ignore_ascii_case("RESET") && words.next()?.eq_ignore_ascii_case("pgprox.shadow") {
        return Some(false);
    }
    if !first.eq_ignore_ascii_case("SET") {
        return None;
    }
    let (_, value) = sql.split_once('=')?;
    let key = sql[..sql.find('=')?].split_ascii_whitespace().nth(1)?;
    if key.eq_ignore_ascii_case("pgprox.shadow") {
        return Some(
            value
                .trim()
                .trim_matches([';', ' ', '\''])
                .eq_ignore_ascii_case("on"),
        );
    }
    None
}

#[derive(Default)]
struct Exchange {
    frames: Vec<Vec<u8>>,
    at: Option<Instant>,
}

#[derive(Default, PartialEq, Eq)]
enum Transaction {
    #[default]
    Implicit,
    Explicit,
}

pub(super) struct Capture {
    frontend: Frames,
    backend: Frames,
    pending: VecDeque<Exchange>,
    partial: Exchange,
    transaction: Vec<Vec<u8>>,
    start: Option<Instant>,
    restore: Vec<Vec<u8>>,
    preparations: BTreeMap<String, Vec<u8>>,
    settings_bytes: usize,
    prepared_bytes: usize,
    unsafe_prepared: BTreeMap<String, bool>,
    prior_outcome: Outcome,
    current: Outcome,
    copying: bool,
    client_on: bool,
    next_hint: Option<()>,
    boundary: Transaction,
    limit: usize,
    buffered: usize,
    requires_connection: bool,
}

impl Capture {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            frontend: Frames::default(),
            backend: Frames::default(),
            pending: VecDeque::new(),
            partial: Exchange::default(),
            transaction: Vec::new(),
            start: None,
            restore: Vec::new(),
            preparations: BTreeMap::new(),
            settings_bytes: 0,
            prepared_bytes: 0,
            unsafe_prepared: BTreeMap::new(),
            prior_outcome: Outcome::default(),
            current: Outcome::default(),
            copying: false,
            client_on: false,
            next_hint: None,
            boundary: Transaction::Implicit,
            limit,
            buffered: 0,
            requires_connection: false,
        }
    }

    pub(super) fn startup(&mut self, settings: &[(String, String)], writes: Writes) {
        for (name, value) in settings {
            let name = name.to_ascii_lowercase();
            if !restorable_setting(&name, writes) {
                continue;
            }
            let value = value.replace('\\', "\\\\").replace('\'', "''");
            let mut bytes = Vec::new();
            pgprox_proto::encode_frontend::query(&mut bytes, &format!("SET {name} = E'{value}'"));
            self.settings_bytes += bytes.len();
            self.restore.push(bytes);
        }
    }

    pub(super) fn input(&mut self, input: &[u8]) -> bool {
        let mut frames = std::mem::take(&mut self.frontend);
        let ok = frames.push(input, self.limit, true, |tag, body| {
            if tag == b'X' {
                return true;
            }
            self.buffered = self.buffered.saturating_add(body.len() + 5);
            if self.buffered > self.limit {
                return false;
            }
            let exchange = if matches!(tag, b'd' | b'c' | b'f') && self.copying {
                self.pending.front_mut().unwrap_or(&mut self.partial)
            } else {
                &mut self.partial
            };
            exchange.at.get_or_insert_with(Instant::now);
            exchange.frames.push(packet(tag, body));
            if matches!(tag, b'Q' | b'S') {
                self.pending.push_back(std::mem::take(&mut self.partial));
            }
            true
        });
        self.frontend = frames;
        ok
    }

    #[cfg(test)]
    pub(super) fn output(
        &mut self,
        output: &[u8],
        writes: Writes,
        require_hint: bool,
        completed: impl FnMut(Unit),
    ) -> bool {
        self.output_sampled(output, writes, require_hint, || true, completed)
    }

    pub(super) fn output_sampled(
        &mut self,
        output: &[u8],
        writes: Writes,
        require_hint: bool,
        mut sample: impl FnMut() -> bool,
        mut completed: impl FnMut(Unit),
    ) -> bool {
        let mut frames = std::mem::take(&mut self.backend);
        let ok = frames.push(output, 64 * 1024, false, |tag, body| {
            if tag == b'G' {
                self.copying = true;
            }
            if tag != b'Z' {
                self.current.observe(tag, body);
                return true;
            }
            self.copying = false;
            let result = std::mem::take(&mut self.current);
            let Some(exchange) = self.pending.pop_front() else {
                return true;
            };
            self.start = self.start.or(exchange.at);
            self.transaction.extend(exchange.frames);
            self.prior_outcome.extend(result);
            if body == b"T" || body == b"E" {
                self.boundary = Transaction::Explicit;
            } else if body == b"I" {
                if let Some(unit) = self.finish(writes, require_hint, &mut sample) {
                    completed(unit);
                }
            } else {
                return false;
            }
            true
        });
        self.backend = frames;
        ok
    }

    fn finish(
        &mut self,
        writes: Writes,
        require_hint: bool,
        sample: impl FnOnce() -> bool,
    ) -> Option<Unit> {
        let mut frames = std::mem::take(&mut self.transaction);
        self.buffered = self
            .buffered
            .saturating_sub(frames.iter().map(Vec::len).sum::<usize>());
        let mut live = std::mem::take(&mut self.prior_outcome);
        let explicit_tx = std::mem::take(&mut self.boundary) == Transaction::Explicit;
        let live_micros = self.start.take().map_or(0, |at| {
            u64::try_from(at.elapsed().as_micros()).unwrap_or(u64::MAX)
        });
        if let Some(opt_in) = frames
            .first()
            .and_then(|frame| sql(frame[0], &frame[5..]))
            .and_then(control)
            && frames.len() == 1
        {
            if live.error.is_none() {
                self.client_on = opt_in;
            }
            return None;
        }
        let requires_connection = self.requires_connection;
        let commits = if explicit_tx {
            live.last_was_commit
        } else {
            live.error.is_none()
        };
        let protect = writes != Writes::Commit || !commits;
        let safe_portals = bound_queries_are_safe(&frames, &self.preparations);
        let (hinted, safe_unit, projection) = self.inspect(&frames, commits, writes);
        let rollback = writes == Writes::Rollback || !commits;
        let eligible = safe_portals
            && (!require_hint || hinted)
            && (writes != Writes::ReadOnly || safe_unit)
            && !frames
                .iter()
                .filter_map(|frame| sql(frame[0], &frame[5..]))
                .any(two_phase)
            && (!protect || protect_boundaries(&mut frames, explicit_tx, rollback));
        let restore = (eligible && sample()).then(|| self.restore_frames(&frames));
        if live.error.is_none() {
            self.remember(&frames, explicit_tx, &live, writes);
        } else if frames.iter().any(|frame| frame[0] == b'Q') {
            self.forget_preparation("");
        }
        let restore = restore?;
        // The shadow deliberately ends in ROLLBACK in this policy.
        if rollback && explicit_tx && live.last_was_commit {
            live.last_was_commit = false;
            if let Some(last) = live.commands.last_mut()
                && last == "COMMIT"
            {
                *last = "ROLLBACK".into();
            }
        }
        Some(Unit {
            frames,
            restore,
            live,
            live_micros,
            explicit_tx,
            commits,
            requires_connection,
            projection,
        })
    }

    fn inspect(
        &mut self,
        frames: &[Vec<u8>],
        commits: bool,
        writes: Writes,
    ) -> (bool, bool, Vec<Vec<u8>>) {
        let pending_hint = self.next_hint.take().is_some();
        let mut hinted = self.client_on || pending_hint;
        let mut first_statement = true;
        let mut safe_unit = true;
        let mut projection = Vec::new();
        for frame in frames {
            if let Some(text) = sql(frame[0], &frame[5..]) {
                let safe = read_only(text);
                let transaction = transaction_control(text);
                let opt_in = control(text);
                let restorable = can_restore(text, writes);
                if let Some(opt_in) = opt_in
                    && commits
                {
                    self.client_on = opt_in;
                }
                if !transaction && opt_in.is_none() {
                    if text.trim_start().starts_with("/* pgprox:shadow */") {
                        if first_statement {
                            hinted = true;
                        } else {
                            self.next_hint = Some(());
                        }
                    }
                    first_statement = false;
                }
                safe_unit &= safe
                    || (transaction && !has_word(text, "WRITE"))
                    || opt_in.is_some()
                    || restorable;
                if commits && frame[0] == b'Q' && restorable {
                    projection.push(frame.clone());
                }
                if commits
                    && (pgprox_pool::pin::pin_reason(text, pgprox_pool::pin::Replayable::DEFAULT)
                        .is_some()
                        || setting(text))
                    && !restorable
                    && opt_in.is_none()
                    && !(writes == Writes::ReadOnly && !safe && !transaction)
                {
                    self.requires_connection = true;
                }
                if frame[0] == b'P'
                    && let Some((name, _)) = cstring(&frame[5..])
                    && (self.unsafe_prepared.len() < self.limit / 64
                        || self.unsafe_prepared.contains_key(name))
                {
                    // Until the transaction has succeeded, a failed Parse must
                    // not make an older, differently prepared statement safe.
                    self.unsafe_prepared
                        .entry(name.to_owned())
                        .and_modify(|unsafe_| *unsafe_ |= !safe)
                        .or_insert(!safe);
                } else if frame[0] == b'Q' {
                    self.unsafe_prepared.remove("");
                }
            } else if frame[0] == b'B' {
                first_statement = false;
                safe_unit &= cstring(&frame[5..])
                    .and_then(|(_, next)| cstring(next))
                    .and_then(|(name, _)| self.unsafe_prepared.get(name))
                    .is_some_and(|unsafe_| !unsafe_);
            }
        }
        (hinted, safe_unit, projection)
    }

    fn restore_frames(&self, frames: &[Vec<u8>]) -> Vec<Vec<u8>> {
        let mut restore = self.restore.clone();
        let mut handled = BTreeSet::new();
        for frame in frames {
            let body = &frame[5..];
            match (frame[0], body) {
                (b'Q', _) => {
                    handled.insert("");
                }
                (b'P', _) | (b'C', [b'S', ..]) => {
                    if let Some(name) = statement_name(frame) {
                        handled.insert(name);
                    }
                }
                (b'B', _) | (b'D', [b'S', ..]) => {
                    if let Some(name) = referenced_statement(frame)
                        && handled.insert(name)
                        && let Some(prepared) = self.preparations.get(name)
                        && sql(b'P', &prepared[5..]).is_some_and(preparable_query)
                    {
                        restore.push(prepared.clone());
                        restore.push(packet(b'S', &[]));
                    }
                }
                _ => {}
            }
        }
        restore
    }

    fn forget_preparation(&mut self, name: &str) {
        if let Some(old) = self.preparations.remove(name) {
            self.prepared_bytes -= old.len();
        }
    }

    fn remember(&mut self, frames: &[Vec<u8>], explicit: bool, live: &Outcome, writes: Writes) {
        for frame in frames {
            match frame[0] {
                b'P' => {
                    if let Some((name, _)) = cstring(&frame[5..]) {
                        self.forget_preparation(name);
                        if self.prepared_bytes.saturating_add(frame.len()) <= self.limit {
                            self.prepared_bytes += frame.len();
                            self.preparations.insert(name.to_owned(), frame.clone());
                        }
                    }
                }
                b'C' if frame.get(5) == Some(&b'S') => {
                    if let Some((name, _)) = cstring(&frame[6..]) {
                        self.forget_preparation(name);
                        self.unsafe_prepared.remove(name);
                    }
                }
                b'Q' => {
                    self.forget_preparation("");
                    if (!explicit || live.last_was_commit)
                        && sql(b'Q', &frame[5..]).is_some_and(|text| can_restore(text, writes))
                        && self.settings_bytes.saturating_add(frame.len()) <= self.limit
                    {
                        self.settings_bytes += frame.len();
                        self.restore.push(frame.clone());
                    }
                }
                _ => {}
            }
        }
    }
}

fn bound_queries_are_safe(frames: &[Vec<u8>], recorded: &BTreeMap<String, Vec<u8>>) -> bool {
    let mut statements = BTreeMap::new();
    let mut portals = BTreeMap::new();
    for frame in frames {
        let body = &frame[5..];
        match frame[0] {
            b'P' => {
                let text = sql(b'P', body);
                if !text.is_some_and(preparable_query) {
                    return false;
                }
                if let Some((name, _)) = cstring(body) {
                    statements.insert(name, text);
                }
            }
            b'B' => {
                if let Some((portal, name)) = cstring(body)
                    && let Some((name, _)) = cstring(name)
                {
                    let text = *statements.entry(name).or_insert_with(|| {
                        recorded.get(name).and_then(|frame| sql(b'P', &frame[5..]))
                    });
                    portals.insert(portal, text);
                }
            }
            b'E' => {
                let text = cstring(body)
                    .and_then(|(portal, _)| portals.get(portal))
                    .copied()
                    .flatten();
                if !text.is_some_and(preparable_query) {
                    return false;
                }
            }
            b'Q' => {
                statements.insert("", None);
                portals.remove("");
            }
            b'C' => match (body.first(), body.get(1..).and_then(cstring)) {
                (Some(b'S'), Some((name, _))) => {
                    statements.insert(name, None);
                }
                (Some(b'P'), Some((name, _))) => {
                    portals.remove(name);
                }
                _ => {}
            },
            _ => {}
        }
    }
    true
}

fn preparable_query(text: &str) -> bool {
    // Even a successful live unit can leave a statement on a shared shadow
    // connection for a later unit whose effects must be rolled back.
    !two_phase(text) && !unsafe_inside_transaction(text) && !transaction_control(text)
}

fn unsafe_inside_transaction(text: &str) -> bool {
    pgprox_core::sql::statements(text).len() > 1
        || matches!(
            command(text).as_str(),
            "CALL" | "DO" | "PREPARE" | "EXECUTE"
        )
}

fn protect_boundaries(frames: &mut [Vec<u8>], explicit: bool, rollback: bool) -> bool {
    let last = frames.len().saturating_sub(1);
    for (index, frame) in frames.iter_mut().enumerate() {
        let Some(text) = sql(frame[0], &frame[5..]) else {
            continue;
        };
        // Conservative boundaries: control hidden inside a multi-statement
        // command could otherwise commit before the proxy issues ROLLBACK.
        if unsafe_inside_transaction(text) {
            return false;
        }
        if explicit
            && index == last
            && frame[0] == b'Q'
            && matches!(command(text).as_str(), "COMMIT" | "END")
        {
            if rollback {
                *frame = packet(b'Q', b"ROLLBACK\0");
            }
        } else if matches!(command(text).as_str(), "COMMIT" | "END")
            || (transaction_control(text) && (frame[0] != b'Q' || !explicit))
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(sql: &[u8], status: u8) -> Vec<u8> {
        [packet(b'C', sql), packet(b'Z', &[status])].concat()
    }

    #[test]
    fn two_pipelined_queries_have_distinct_outcomes() {
        let mut capture = Capture::new(1024);
        let front = [packet(b'Q', b"SELECT 1\0"), packet(b'Q', b"SELECT 2\0")].concat();
        for split in front.chunks(3) {
            assert!(capture.input(split));
        }
        let back = [
            packet(b'D', &[0; 80]),
            response(b"SELECT 1\0", b'I'),
            response(b"SELECT 0\0", b'I'),
        ]
        .concat();
        let mut units = Vec::new();
        for split in back.chunks(3) {
            assert!(capture.output(split, Writes::ReadOnly, false, |unit| units.push(unit)));
        }
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].live.rows, 1);
        assert_eq!(units[1].live.rows, 0);
        assert_eq!(units[1].frames, vec![packet(b'Q', b"SELECT 2\0")]);
    }

    #[test]
    fn explicit_rollback_policy_holds_a_whole_transaction_and_rewrites_its_commit() {
        let mut capture = Capture::new(1024);
        let mut units = Vec::new();
        for (input, tag, status) in [
            (&b"BEGIN\0"[..], &b"BEGIN\0"[..], b'T'),
            (
                &b"INSERT INTO t VALUES (2)\0"[..],
                &b"INSERT 0 1\0"[..],
                b'T',
            ),
            (&b"COMMIT\0"[..], &b"COMMIT\0"[..], b'I'),
        ] {
            assert!(capture.input(&packet(b'Q', input)));
            assert!(
                capture.output(&response(tag, status), Writes::Rollback, false, |unit| {
                    units.push(unit);
                })
            );
        }
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].live.affected, 1);
        assert_eq!(units[0].frames.last(), Some(&packet(b'Q', b"ROLLBACK\0")));
    }

    #[test]
    fn copy_data_belongs_to_the_open_exchange() {
        let mut capture = Capture::new(256);
        let mut units = Vec::new();
        assert!(capture.input(&packet(b'Q', b"COPY t FROM STDIN\0")));
        assert!(
            capture.output(&packet(b'G', &[]), Writes::Commit, false, |unit| units
                .push(unit))
        );
        assert!(capture.input(&[packet(b'd', b"test"), packet(b'c', &[])].concat()));
        assert!(capture.output(
            &response(b"COPY 1\0", b'I'),
            Writes::Commit,
            false,
            |unit| units.push(unit)
        ));
        assert_eq!(units[0].frames[1], packet(b'd', b"test"));
        assert_eq!(units[0].live.affected, 1);
    }

    #[test]
    fn large_frontend_frames_stop_capture_without_allocating_the_declared_body() {
        let mut capture = Capture::new(128);
        assert!(!capture.input(&[b'Q', 0x02, 0, 0, 0]));
        assert!(capture.frontend.body.is_empty());
    }

    #[test]
    fn read_only_copy_accepts_stdout_and_rejects_program_destinations() {
        assert!(read_only("COPY (SELECT 1) TO STDOUT WITH CSV"));
        assert!(!read_only("COPY t FROM STDIN"));
        assert!(!read_only("COPY t TO PROGRAM 'stdout'"));
    }

    #[test]
    fn a_late_hint_selects_the_next_transaction_and_opt_in_applies_until_reset() {
        let mut capture = Capture::new(8192);
        let mut units = Vec::new();
        for (query, tag, status) in [
            (&b"BEGIN\0"[..], &b"BEGIN\0"[..], b'T'),
            (&b"SELECT 1\0"[..], &b"SELECT 1\0"[..], b'T'),
            (
                &b"/* pgprox:shadow */ SELECT 2\0"[..],
                &b"SELECT 1\0"[..],
                b'T',
            ),
            (&b"COMMIT\0"[..], &b"COMMIT\0"[..], b'I'),
            (&b"SELECT 3\0"[..], &b"SELECT 1\0"[..], b'I'),
            (&b"SELECT 4\0"[..], &b"SELECT 1\0"[..], b'I'),
            (&b"SET pgprox.shadow = 'on'\0"[..], &b"SET\0"[..], b'I'),
            (&b"SELECT 5\0"[..], &b"SELECT 1\0"[..], b'I'),
            (&b"RESET pgprox.shadow\0"[..], &b"RESET\0"[..], b'I'),
            (&b"SELECT 6\0"[..], &b"SELECT 1\0"[..], b'I'),
        ] {
            assert!(capture.input(&packet(b'Q', query)));
            assert!(
                capture.output(&response(tag, status), Writes::Commit, true, |unit| {
                    units.push(unit);
                })
            );
        }
        let selected: Vec<_> = units
            .iter()
            .map(|unit| sql(b'Q', &unit.frames[0][5..]))
            .collect();
        assert_eq!(selected, [Some("SELECT 3"), Some("SELECT 5")]);
    }

    #[test]
    fn an_unsafe_transaction_boundary_does_not_reach_the_shadow() {
        let mut capture = Capture::new(4096);
        for (query, tag, writes) in [
            (
                &b"BEGIN; INSERT INTO t VALUES (1); COMMIT\0"[..],
                &b"COMMIT\0"[..],
                Writes::Rollback,
            ),
            (
                &b"COMMIT PREPARED 'old'\0"[..],
                &b"COMMIT PREPARED\0"[..],
                Writes::Commit,
            ),
            (
                &b"PREPARE TRANSACTION 'new'\0"[..],
                &b"PREPARE TRANSACTION\0"[..],
                Writes::Commit,
            ),
            (
                &b"ROLLBACK PREPARED 'old'\0"[..],
                &b"ROLLBACK PREPARED\0"[..],
                Writes::Commit,
            ),
            (
                &b"COPY t FROM STDIN\0"[..],
                &b"COPY 1\0"[..],
                Writes::ReadOnly,
            ),
        ] {
            assert!(capture.input(&packet(b'Q', query)));
            let mut selected = false;
            assert!(capture.output(&response(tag, b'I'), writes, false, |_| {
                selected = true;
            }));
            assert!(!selected);
        }
    }

    #[test]
    fn a_prepared_commit_from_an_earlier_exchange_cannot_escape_rollback() {
        use pgprox_proto::encode_frontend as encode;

        let mut capture = Capture::new(8192);
        let mut parse = Vec::new();
        encode::parse(&mut parse, "commit", "COMMIT");
        encode::sync(&mut parse);
        assert!(capture.input(&parse));
        let mut units = Vec::new();
        assert!(
            capture.output(&packet(b'Z', b"I"), Writes::Rollback, false, |unit| {
                units.push(unit);
            })
        );
        for (query, tag) in [
            (&b"BEGIN\0"[..], &b"BEGIN\0"[..]),
            (&b"INSERT INTO t VALUES (2)\0"[..], &b"INSERT 0 1\0"[..]),
        ] {
            assert!(capture.input(&packet(b'Q', query)));
            assert!(
                capture.output(&response(tag, b'T'), Writes::Rollback, false, |unit| {
                    units.push(unit);
                })
            );
        }
        let mut execute = Vec::new();
        encode::bind(&mut execute, "", "commit");
        encode::execute(&mut execute, "");
        encode::sync(&mut execute);
        assert!(capture.input(&execute));
        assert!(capture.output(
            &response(b"COMMIT\0", b'I'),
            Writes::Rollback,
            false,
            |unit| {
                units.push(unit);
            }
        ));
        assert!(units.is_empty());
    }

    #[test]
    fn read_only_ignores_client_changes_to_its_own_default() {
        let mut capture = Capture::new(8192);
        capture.startup(
            &[
                (READ_ONLY_SETTING.into(), "off".into()),
                ("search_path".into(), "public".into()),
            ],
            Writes::ReadOnly,
        );
        let mut units = Vec::new();
        for (query, tag) in [
            (
                &b"SET default_transaction_read_only = off\0"[..],
                &b"SET\0"[..],
            ),
            (&b"SELECT 1\0"[..], &b"SELECT 1\0"[..]),
        ] {
            assert!(capture.input(&packet(b'Q', query)));
            assert!(
                capture.output(&response(tag, b'I'), Writes::ReadOnly, false, |unit| {
                    units.push(unit);
                })
            );
        }
        assert_eq!(units.len(), 1);
        assert!(!units[0].requires_connection);
        assert_eq!(units[0].restore.len(), 1);
        assert_eq!(
            sql(b'Q', &units[0].restore[0][5..]),
            Some("SET search_path = E'public'")
        );
    }

    #[test]
    fn an_execute_cannot_borrow_a_closed_or_unknown_portal() {
        let recorded = BTreeMap::from([("read".into(), packet(b'P', b"read\0SELECT 1\0"))]);
        let bind = packet(b'B', b"portal\0read\0");
        let execute = packet(b'E', b"portal\0\0\0\0\0");
        assert!(bound_queries_are_safe(
            &[bind.clone(), execute.clone()],
            &recorded
        ));
        assert!(!bound_queries_are_safe(
            &[bind.clone(), packet(b'C', b"Pportal\0"), execute.clone()],
            &recorded,
        ));
        assert!(!bound_queries_are_safe(
            &[packet(b'C', b"Sread\0"), bind, execute],
            &recorded,
        ));
        assert!(!bound_queries_are_safe(
            &[packet(b'P', b"invalid")],
            &recorded
        ));
    }

    #[test]
    fn only_a_bind_or_description_before_replacement_needs_the_previous_unnamed_parse() {
        let bind = packet(b'B', b"portal\0\0");
        assert!(needs_unnamed(std::slice::from_ref(&bind)));
        assert!(needs_unnamed(&[packet(b'D', b"S\0")]));
        assert!(!needs_unnamed(&[packet(b'D', b"P\0")]));
        for replacement in [
            packet(b'P', b"\0SELECT 2\0"),
            packet(b'Q', b"SELECT 2\0"),
            packet(b'C', b"S\0"),
        ] {
            assert!(!needs_unnamed(&[replacement, bind.clone()]));
        }
        assert!(!needs_unnamed(&[packet(b'B', b"\0named\0")]));
        assert!(needs_unnamed(&[packet(b'P', b"named\0SELECT 2\0"), bind]));
    }

    #[test]
    fn shadow_capture_allocation_budget_excludes_unused_prepared_state() {
        use pgprox_proto::encode_frontend as encode;

        let mut capture = Capture::new(1024 * 1024);
        let text = format!("SELECT '{}'", "x".repeat(1000));
        for index in 0..512 {
            let mut frame = Vec::new();
            encode::parse(&mut frame, &format!("s{index}"), &text);
            capture.prepared_bytes += frame.len();
            capture.preparations.insert(format!("s{index}"), frame);
        }
        for (required, sampled, selected) in [
            (true, true, false),
            (false, false, false),
            (false, true, true),
        ] {
            assert!(capture.input(&packet(b'Q', b"SELECT 1\0")));
            let reply = response(b"SELECT 1\0", b'I');
            let mut units = Vec::new();
            let allocations = allocation_counter::measure(|| {
                assert!(capture.output_sampled(
                    &reply,
                    Writes::Commit,
                    required,
                    || sampled,
                    |unit| {
                        units.push(unit);
                    }
                ));
            });
            assert!(allocations.bytes_total < 8192, "{allocations:?}");
            assert_eq!(units.len(), usize::from(selected));
            assert!(units.iter().all(|unit| unit.restore.is_empty()));
        }

        let mut exchange = Vec::new();
        encode::bind(&mut exchange, "", "s511");
        encode::execute(&mut exchange, "");
        encode::sync(&mut exchange);
        assert!(capture.input(&exchange));
        let mut restore = None;
        assert!(capture.output(
            &response(b"SELECT 1\0", b'I'),
            Writes::Commit,
            false,
            |unit| {
                restore = Some(unit.restore);
            }
        ));
        assert_eq!(restore.as_ref().map(Vec::len), Some(2));
        assert!(restore.as_ref().is_some_and(
            |frames| frames[0].first() == Some(&b'P') && frames[0].get(5..9) == Some(b"s511")
        ));
    }
}
