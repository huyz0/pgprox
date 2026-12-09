//! Splitting SQL text into the parts that are SQL and the parts that are not.
//!
//! # Why this is here rather than in the crates that use it
//!
//! `pgprox-route` decides whether a statement may reach a replica, and
//! `pgprox-pool` decides whether a session may be moved between connections.
//! Both answer their question by looking for keywords, and both are wrong in a
//! way that matters if they disagree about where a string literal ends.
//!
//! They did disagree. Each grew its own scanner, and `pgprox-pool`'s did not
//! honour backslash escapes inside `E'...'`, so `SELECT E'\'' ; LISTEN c` ended
//! the string early, read the rest as data, and left the session unpinned. A
//! missed pin hands one client another client's state.
//!
//! Deciding which text is SQL is one rule, so it has one implementation. Same
//! argument as [`crate::route::decide`], and the same reason: two
//! implementations of a rule are two chances to get it wrong, and the second
//! one is always the one nobody remembers to fix.
//!
//! # Both directions are dangerous
//!
//! Ending a quoted region early exposes its contents as SQL, so a row
//! containing the word `insert` looks like a write. Running past the end
//! swallows the statement after it, so a real `DELETE` disappears. The first
//! costs throughput, the second costs correctness, and the tests here name
//! which direction each case guards.
//!
//! # Not a parser
//!
//! No tree, no names, no types. It knows where comments and quoted text begin
//! and end, and nothing else about SQL.

/// One lexical unit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Token<'a> {
    /// A bare word, which may be a keyword or an identifier.
    Word(&'a str),
    /// A quoted string or identifier. Never a keyword.
    ///
    /// The contents are deliberately not exposed. Every caller so far wants to
    /// know only that something was quoted, and handing out the text invites a
    /// caller to search it, which is how a tenant's own data starts changing
    /// how their queries are treated.
    Quoted,
    /// A statement separator.
    Semicolon,
    /// Anything else: operators, parentheses, commas.
    Punct(char),
}

/// Splits SQL into tokens, skipping comments and the insides of quoted text.
#[derive(Clone, Debug)]
pub struct Lexer<'a> {
    rest: &'a str,
}

impl<'a> Lexer<'a> {
    /// A lexer over `sql`.
    #[must_use]
    pub const fn new(sql: &'a str) -> Self {
        Self { rest: sql }
    }

    /// Whether any input remains.
    #[must_use]
    pub const fn has_more(&self) -> bool {
        !self.rest.is_empty()
    }

    /// The unconsumed input, for a caller that needs the raw text.
    #[must_use]
    pub const fn rest(&self) -> &'a str {
        self.rest
    }

    /// Skips whitespace and both comment forms.
    ///
    /// Public because a caller reading a leading hint comment needs to walk
    /// them one at a time rather than have them silently dropped.
    #[inline]
    pub fn skip_trivia(&mut self) {
        // Nothing to skip, which is every call between two adjacent tokens
        // and most calls after a space has already gone. Checked before the
        // loop so that case costs one compare.
        if self
            .rest
            .as_bytes()
            .first()
            .is_none_or(|&byte| byte.is_ascii() && !TRIVIA_LEADS[usize::from(byte)])
        {
            return;
        }
        // Byte-wise rather than through `trim_leading_space` and two
        // `starts_with` per pass. `M104.1`: this ran before every token, and
        // the round trip through a trimmed `&str`, its char-boundary check and
        // a second pass to find nothing left to trim cost 86 instructions to
        // step over one space. The rules are the same ones: ASCII whitespace,
        // then Unicode whitespace only where a non-ASCII byte starts, then a
        // line or a block comment, in any order and any amount.
        loop {
            let bytes = self.rest.as_bytes();
            let mut at = 0;
            while at < bytes.len() && bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            if bytes.get(at).is_some_and(|byte| !byte.is_ascii()) {
                // `at` is on a boundary: everything before it is ASCII.
                let rest = self.rest.get(at..).unwrap_or("");
                at += rest.len() - rest.trim_start().len();
            }
            self.advance(at);

            match self.rest.as_bytes() {
                [b'-', b'-', ..] => {
                    let before = self.rest.len();
                    let end = find_byte(self.rest.as_bytes(), 2, b'\n')
                        .map_or(self.rest.len(), |i| i + 1);
                    self.advance(end);
                    debug_assert!(
                        self.rest.len() < before,
                        "skip_trivia made no progress in a line comment"
                    );
                }
                [b'/', b'*', ..] => {
                    let before = self.rest.len();
                    let end = block_comment_end(self.rest);
                    self.advance(end);
                    debug_assert!(
                        self.rest.len() < before,
                        "skip_trivia made no progress in a block comment"
                    );
                }
                _ => return,
            }
        }
    }

    fn advance(&mut self, bytes: usize) {
        self.rest = &self.rest[bytes.min(self.rest.len())..];
    }

    /// A bare word at the front of `rest`, or the string it introduces.
    ///
    /// `E'...'`, `B'...'`, `X'...'` and `U&'...'` start with what looks like a
    /// one-letter word, so a word of length one is checked for being one of
    /// those before it is reported. Longer words never are.
    fn word(&mut self) -> Token<'a> {
        let end = word_end(self.rest);
        debug_assert!(
            end > 0,
            "the lexer accepted a word word_end will not consume"
        );
        let word = &self.rest[..end];
        self.advance(end);

        if end == 1 && is_string_introducer(word) {
            let ampersand = word.eq_ignore_ascii_case("u") && self.rest.starts_with("&'");
            if ampersand {
                self.advance(1);
            }
            if self.rest.starts_with('\'') {
                let backslashes = word.eq_ignore_ascii_case("e");
                self.advance(single_quoted_end(self.rest, backslashes));
                return Token::Quoted;
            }
        }
        Token::Word(word)
    }
}

/// Whether an ASCII byte belongs in a bare word: a letter, a digit or `_`.
const fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

impl<'a> Iterator for Lexer<'a> {
    type Item = Token<'a>;

    // Always, measured: in the release binary, fat LTO kept this a call from
    // the classifier's loop, ten calls a `pgbench` transaction, though the
    // bench binary inlined it. `M106.2`.
    #[allow(clippy::inline_always)]
    #[inline(always)]
    fn next(&mut self) -> Option<Token<'a>> {
        // `M106`. Nearly every token is a word, a punctuation mark, a quoted
        // identifier, a plain string or a placeholder, after no space or one,
        // and those are read here. Everything else, and anything this is not
        // sure of, goes to `next_token`, which reads every case. It used to
        // be the only path, and paid for skipping trivia, with its own
        // checks, before every token whether there was any trivia or not.
        //
        // Kept apart, rather than as arms of one match, so this part stays
        // small enough to inline into the classifier's loop, where the call
        // and the `Option<Token>` returned through memory were a third of
        // what each token cost.
        let bytes = self.rest.as_bytes();
        let at = usize::from(bytes.first() == Some(&b' '));
        if let Some(&lead) = bytes.get(at) {
            match FAST_LEADS[usize::from(lead)] {
                FastLead::Word => {
                    let end = at + 1 + word_end(&self.rest[at + 1..]);
                    if end - at > 1 || !is_string_introducer(&self.rest[at..end]) {
                        let word = &self.rest[at..end];
                        self.rest = &self.rest[end..];
                        return Some(Token::Word(word));
                    }
                }
                FastLead::Punct => {
                    self.rest = &self.rest[at + 1..];
                    return Some(Token::Punct(char::from(lead)));
                }
                FastLead::Semicolon => {
                    self.rest = &self.rest[at + 1..];
                    return Some(Token::Semicolon);
                }
                FastLead::String => {
                    let end = at + single_quoted_end(&self.rest[at..], false);
                    self.rest = &self.rest[end..];
                    return Some(Token::Quoted);
                }
                FastLead::Identifier => {
                    let end = at + double_quoted_end(&self.rest[at..]);
                    self.rest = &self.rest[end..];
                    return Some(Token::Quoted);
                }
                // A placeholder: a digit cannot start a dollar tag, so this is
                // what `dollar_quoted_end` answers without looking further.
                FastLead::Dollar if bytes.get(at + 1).is_some_and(u8::is_ascii_digit) => {
                    self.rest = &self.rest[at + 1..];
                    return Some(Token::Punct('$'));
                }
                FastLead::Dollar | FastLead::Other => {}
            }
        }
        self.next_token()
    }
}

impl<'a> Lexer<'a> {
    /// The next token, from any input.
    #[inline(never)]
    fn next_token(&mut self) -> Option<Token<'a>> {
        self.skip_trivia();
        let before = self.rest.len();
        let &lead = self.rest.as_bytes().first()?;

        // `M104.1`: the ASCII byte decides, rather than a decoded `char`. Every
        // byte that can open a quote, a separator or a word is ASCII, so the
        // only text that needs decoding is a non-ASCII lead, which is a word
        // character by `is_word_char` and goes to the same word path.
        let token = match lead {
            b';' => {
                self.advance(1);
                Token::Semicolon
            }
            b'\'' => {
                self.advance(single_quoted_end(self.rest, false));
                Token::Quoted
            }
            b'"' => {
                self.advance(double_quoted_end(self.rest));
                Token::Quoted
            }
            b'$' => {
                if let Some(end) = dollar_quoted_end(self.rest) {
                    self.advance(end);
                    Token::Quoted
                } else {
                    self.advance(1);
                    Token::Punct('$')
                }
            }
            _ if WORD_BYTES[usize::from(lead)] => self.word(),
            other => {
                self.advance(1);
                Token::Punct(char::from(other))
            }
        };

        debug_assert!(
            self.rest.len() < before,
            "Lexer::next returned a token without consuming any of `rest`"
        );
        Some(token)
    }
}

/// Each statement in `sql`, as the text between the separators.
///
/// [`statement_words`] is the shape a caller matching keywords wants, and it
/// drops quoted text on purpose. A caller that needs the statement's own text,
/// values and all, wants this instead: the split is the part that has to be
/// right about lexical structure, and the part nobody should write twice.
///
/// The separators are not included, and a run of them contributes nothing, so
/// a trailing `;` does not produce an empty statement.
///
/// ```
/// use pgprox_core::sql::statements;
///
/// assert_eq!(statements("SET a = 1; SET b = 2"), ["SET a = 1", " SET b = 2"]);
///
/// // A semicolon inside a string is data, not a separator.
/// assert_eq!(statements("SET a = 'x; y'"), ["SET a = 'x; y'"]);
/// ```
#[must_use]
pub fn statements(sql: &str) -> Vec<&str> {
    let mut found = Vec::new();

    // No separator byte anywhere means one statement, whatever is quoted or
    // commented: the lexer below can only ever split on a `;` it reads. That
    // is nearly every statement a driver sends, and this is called several
    // times per statement on the relay's path (`M104.2` counted four), so the
    // full lex is kept for the text that can need it. `contains` on bytes is
    // a vectorised `memchr`.
    if !sql.as_bytes().contains(&b';') {
        push_statement(&mut found, sql);
        return found;
    }

    let mut lexer = Lexer::new(sql);
    let mut start = 0;

    loop {
        // Taken before the token is consumed, so a separator's own offset is
        // knowable: the lexer only ever moves forward through this one string,
        // so what is left says where it is.
        let remaining = lexer.rest().len();
        match lexer.next() {
            Some(Token::Semicolon) => {
                push_statement(&mut found, &sql[start..sql.len() - remaining]);
                start = sql.len() - lexer.rest().len();
            }
            Some(_) => {}
            None => break,
        }
    }

    push_statement(&mut found, &sql[start..]);
    found
}

/// Adds a statement unless it holds nothing a parser could read.
///
/// Trivia only, which is what a trailing semicolon and the gap between two of
/// them leave behind. Checked with the lexer rather than by trimming, so a
/// statement that is nothing but a comment is dropped for the same reason.
fn push_statement<'a>(found: &mut Vec<&'a str>, text: &'a str) {
    let mut lexer = Lexer::new(text);
    lexer.skip_trivia();
    if lexer.has_more() {
        found.push(text);
    }
}

/// The words of each statement, lowercased, with quoted text left out.
///
/// The shape most callers want: keyword matching that a string literal cannot
/// influence, split on the statement separators the simple query protocol
/// allows.
///
/// `keep_dots` decides whether `pg_catalog.nextval` is one word or two. A
/// caller comparing against qualified parameter names wants one; a caller
/// matching bare keywords wants two, so that a column named `t.insert` does not
/// read as the keyword.
///
/// ```
/// use pgprox_core::sql::statement_words;
///
/// let statements = statement_words("SELECT 1; LISTEN c", false);
/// assert_eq!(statements.len(), 2);
/// assert_eq!(statements[1], vec!["listen", "c"]);
///
/// // A semicolon inside a string does not split anything.
/// assert_eq!(statement_words("SELECT 'a; b'", false).len(), 1);
/// ```
#[must_use]
pub fn statement_words(sql: &str, keep_dots: bool) -> Vec<Vec<String>> {
    let mut statements = Vec::new();
    let mut words: Vec<String> = Vec::new();

    // Set by a `.` when joining is on, so the next word attaches to the
    // previous one rather than standing alone.
    let mut joining = false;

    for token in Lexer::new(sql) {
        match token {
            Token::Semicolon => {
                joining = false;
                if !words.is_empty() {
                    statements.push(std::mem::take(&mut words));
                }
            }
            Token::Word(word) => {
                let word = word.to_ascii_lowercase();
                match words.last_mut() {
                    Some(last) if joining => last.push_str(&word),
                    _ => words.push(word),
                }
                joining = false;
            }
            Token::Punct('.') if keep_dots => {
                if let Some(last) = words.last_mut() {
                    last.push('.');
                    joining = true;
                }
            }
            Token::Quoted | Token::Punct(_) => joining = false,
        }
    }

    if !words.is_empty() {
        statements.push(words);
    }
    statements
}

/// What one lexical pass over a string can say about it, so that the readers
/// who would each lex it again can tell they have nothing to look for.
///
/// # Why
///
/// Five readers look at every statement a client sends: the classifier, the
/// pin scanner, the session's parameter memory, the connection's, and the
/// statement splitter under the last three. Each lexed the text from the
/// start, and `M104.3` counted about 12,000 instructions per `pgbench`
/// transaction between them. The pin scanner and the two memories react
/// only to statements that start with one of a
/// handful of words, or that mention a temporary or `pg_` name, and nearly no
/// statement does. So the classifier's own pass records that here, through
/// [`Scanner`], and the others skip when it says there is nothing for them.
/// `M102.0`.
///
/// # Only ever a superset
///
/// A flag that is set when the reader would have found nothing costs that
/// reader one ordinary pass, which is what every statement cost before. A
/// flag that is clear when the reader would have found something is a missed
/// pin or a parameter not replayed, which hands a client another client's
/// state. So every flag errs toward set, and each says which reader's rule it
/// covers and how. The readers' own property tests (`pgprox-pool`'s
/// `pin.rs` and `params.rs`, `pgprox-session`'s `resume.rs`) check the
/// direction that matters: whenever a flag is clear, the reader finds
/// nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    bits: u8,
}

/// Some statement leads with `SET`, `RESET`, `DISCARD` or `DEALLOCATE`.
const LEADS_SESSION_WORD: u8 = 1;
/// Some statement leads with `LISTEN`, `UNLISTEN`, `PREPARE`, `DECLARE` or
/// `SET`.
const LEADS_PIN_WORD: u8 = 2;
/// Some word is `temp`, `temporary`, or starts with `pg_`.
const MENTIONS_PIN_WORD: u8 = 4;

impl Facts {
    /// Facts that skip nothing: every reader runs.
    ///
    /// For a caller with no pass to take facts from.
    pub const ANYTHING: Self = Self {
        bits: LEADS_SESSION_WORD | LEADS_PIN_WORD | MENTIONS_PIN_WORD,
    };

    /// Whether any statement may change what the session or its connection
    /// carries: a parameter set or reset, or prepared statements dropped.
    ///
    /// Clear only if no statement's first bare word is `set`, `reset`,
    /// `discard` or `deallocate`. The readers it gates
    /// (`SessionParams::observe_statement` and `observe_on_connection`), and
    /// `deallocates_everything` which it could, all require a statement's
    /// first *token* to be one of those words, and the first token being a
    /// word makes it the first bare word too, so the flag is set whenever any
    /// of them could act.
    #[must_use]
    pub const fn may_touch_session(self) -> bool {
        self.bits & LEADS_SESSION_WORD != 0
    }

    /// Whether any statement may pin the session.
    ///
    /// Clear only if no statement's first bare word is `listen`, `unlisten`,
    /// `prepare`, `declare` or `set`, and no bare word anywhere is `temp`,
    /// `temporary` or starts with `pg_`. `pgprox-pool`'s pin rule reads the
    /// same tokens with dots joined, so its first word starts with this first
    /// word, and every word it pins on anywhere (`temp`, `temporary`,
    /// `pg_temp`, `pg_temp.*`, an advisory lock function under any schema)
    /// contains a token that is one of these or starts with `pg_`.
    #[must_use]
    pub const fn may_pin(self) -> bool {
        self.bits & (LEADS_PIN_WORD | MENTIONS_PIN_WORD) != 0
    }

    fn note_lead(&mut self, word: &str) {
        let is = |keyword: &str| word.eq_ignore_ascii_case(keyword);
        // Length first: nearly every lead is `select`, `insert`, `update`,
        // `with`, `begin` or `commit`, and only `select` and `insert` share a
        // length with anything below.
        match word.len() {
            3 if is("set") => self.bits |= LEADS_SESSION_WORD | LEADS_PIN_WORD,
            5 if is("reset") => self.bits |= LEADS_SESSION_WORD,
            6 if is("listen") => self.bits |= LEADS_PIN_WORD,
            7 if is("discard") => self.bits |= LEADS_SESSION_WORD,
            7 if is("prepare") || is("declare") => self.bits |= LEADS_PIN_WORD,
            8 if is("unlisten") => self.bits |= LEADS_PIN_WORD,
            10 if is("deallocate") => self.bits |= LEADS_SESSION_WORD,
            _ => {}
        }
    }

    fn note_word(&mut self, word: &str) {
        // The first byte decides for nearly every word, so it is tested
        // alone before anything else: only `p` and `t` can begin a word this
        // flags, in either case. `M106`: three `eq_ignore_ascii_case` calls a
        // word, each folding every byte it compared, were most of what the
        // facts cost.
        let bytes = word.as_bytes();
        let hit = match bytes.first().map(|byte| byte | 0x20) {
            Some(b'p') => bytes.len() >= 3 && bytes[1] | 0x20 == b'g' && bytes[2] == b'_',
            Some(b't') => {
                (bytes.len() == 4 || bytes.len() == 9)
                    && (word.eq_ignore_ascii_case("temp") || word.eq_ignore_ascii_case("temporary"))
            }
            _ => false,
        };
        if hit {
            self.bits |= MENTIONS_PIN_WORD;
        }
    }
}

/// A [`Lexer`] that records [`Facts`] about what it hands out.
///
/// The classifier reads every token of every statement, so wrapping its lexer
/// in this gets the facts for the cost of a few compares per word.
#[derive(Clone, Debug)]
pub struct Scanner<'a> {
    lexer: Lexer<'a>,
    facts: Facts,
    at_lead: bool,
}

impl<'a> Scanner<'a> {
    /// A scanner over `sql`.
    #[must_use]
    pub const fn new(sql: &'a str) -> Self {
        Self {
            lexer: Lexer::new(sql),
            facts: Facts { bits: 0 },
            at_lead: true,
        }
    }

    /// Whether any input remains, as [`Lexer::has_more`].
    #[must_use]
    pub const fn has_more(&self) -> bool {
        self.lexer.has_more()
    }

    /// What the tokens handed out so far showed.
    ///
    /// Only complete once the scanner is exhausted.
    #[must_use]
    pub const fn facts(&self) -> Facts {
        self.facts
    }
}

impl<'a> Iterator for Scanner<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        let token = self.lexer.next()?;
        match token {
            Token::Semicolon => self.at_lead = true,
            Token::Word(word) => {
                // The first bare word, skipping quoted text and punctuation
                // the way `statement_words` does, so a lead the pin rule sees
                // is a lead this sees.
                if self.at_lead {
                    self.at_lead = false;
                    self.facts.note_lead(word);
                }
                self.facts.note_word(word);
            }
            Token::Quoted | Token::Punct(_) => {}
        }
        Some(token)
    }
}

/// The [`Facts`] of `sql`, from a pass of its own.
///
/// For a caller that is not classifying anyway. The relay takes them from the
/// classifier's pass instead: `pgprox_route::classify::scan`.
#[must_use]
pub fn facts(sql: &str) -> Facts {
    let mut scanner = Scanner::new(sql);
    scanner.by_ref().for_each(drop);
    scanner.facts()
}

/// Whether a character can appear in a bare word.
///
/// Non-ASCII is included because Postgres identifiers may be, and treating a
/// multi-byte character as punctuation would split one word into two, which
/// could turn a harmless identifier into a keyword match.
/// ASCII is tested first and answered without touching Unicode's
/// general-category tables. The rule is unchanged: for an ASCII character
/// `is_alphanumeric` and `is_ascii_alphanumeric` agree, and a non-ASCII one is
/// a word character whatever its category. It is written this way because this
/// is the innermost loop of the route decision, which runs on every statement:
/// the semantic coverage report counted 3.6 million calls in a twenty-five
/// second replay.
#[must_use]
pub fn is_word_char(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_alphanumeric() || c == '_'
    } else {
        true
    }
}

/// Whether a word introduces a string literal rather than being one.
///
/// Every introducer is one character, so the length answers most words before
/// any comparison happens. This runs once per word of every statement.
///
/// `M106`: one byte folded with `| 0x20` rather than four
/// `eq_ignore_ascii_case` calls, since a one-letter table alias such as the
/// `o` in `o.id` asks this on every use. The only bytes `| 0x20` maps onto
/// these four letters are the four in upper case.
fn is_string_introducer(word: &str) -> bool {
    match word.as_bytes() {
        &[byte] => matches!(byte | 0x20, b'e' | b'b' | b'x' | b'u'),
        _ => false,
    }
}

/// How far the word at the start of `input` runs.
///
/// A byte loop while the input is ASCII, handing over to the character scan at
/// the first non-ASCII byte. `str::find` with a character predicate decodes
/// UTF-8 for every character, and SQL is overwhelmingly ASCII. The answer is
/// the same either way: every non-ASCII character is a word character, so the
/// scan only has to be exact about where ASCII punctuation appears.
fn word_end(input: &str) -> usize {
    // One table load per byte. `M104.1`: three range checks per byte made this
    // the single most expensive line in the route decision, 13 instructions a
    // byte under callgrind.
    //
    // Bytes, not chars, and it is still exact for non-ASCII text: every
    // non-ASCII character is a word character by `is_word_char`, and every
    // byte of one is at or above 0x80, which the table marks as a word byte.
    // So the first byte the table rejects is ASCII, which is always a char
    // boundary, and the word ends there exactly as the char-wise scan ended it.
    //
    // Four bytes a step while four remain, so the loop's own bounds check and
    // branch are paid once per four table loads. `M106`.
    let bytes = input.as_bytes();
    let mut at = 0;
    while let Some(&[a, b, c, d]) = bytes.get(at..).and_then(<[u8]>::first_chunk::<4>) {
        if !WORD_BYTES[usize::from(a)] {
            return at;
        }
        if !WORD_BYTES[usize::from(b)] {
            return at + 1;
        }
        if !WORD_BYTES[usize::from(c)] {
            return at + 2;
        }
        if !WORD_BYTES[usize::from(d)] {
            return at + 3;
        }
        at += 4;
    }
    while at < bytes.len() && WORD_BYTES[usize::from(bytes[at])] {
        at += 1;
    }
    at
}

/// What a byte after at most one space says about the token it starts, for
/// [`Lexer::next`]'s short way.
#[derive(Clone, Copy)]
enum FastLead {
    /// An ASCII letter, digit or `_`: a word, unless it is a lone string
    /// introducer.
    Word,
    /// ASCII that is none of a word, whitespace, or a byte that can open a
    /// quote, a comment or a separator: a token of its own.
    Punct,
    /// `;`.
    Semicolon,
    /// `'`, a string with no backslash escapes.
    String,
    /// `"`, a quoted identifier.
    Identifier,
    /// `$`, which is a placeholder if a digit follows.
    Dollar,
    /// Anything else, which the long way reads.
    Other,
}

static FAST_LEADS: [FastLead; 256] = {
    let mut table = [FastLead::Other; 256];
    let mut byte = 0;
    while byte < 128 {
        // Truncation is the point: `byte` is under 128.
        #[allow(clippy::cast_possible_truncation)]
        let b = byte as u8;
        table[byte] = if is_word_byte(b) {
            FastLead::Word
        } else if b == b';' {
            FastLead::Semicolon
        } else if b == b'\'' {
            FastLead::String
        } else if b == b'"' {
            FastLead::Identifier
        } else if b == b'$' {
            FastLead::Dollar
        } else if b.is_ascii_whitespace() || b == b'-' || b == b'/' {
            FastLead::Other
        } else {
            FastLead::Punct
        };
        byte += 1;
    }
    table
};

/// Which ASCII bytes can start trivia: whitespace, `-` and `/`.
static TRIVIA_LEADS: [bool; 128] = {
    let mut table = [false; 128];
    let mut byte = 0;
    while byte < 128 {
        #[allow(clippy::cast_possible_truncation)]
        let b = byte as u8;
        table[byte] = b.is_ascii_whitespace() || b == b'-' || b == b'/';
        byte += 1;
    }
    table
};

/// Which bytes continue a bare word: ASCII letters, digits, `_`, and every
/// byte of a non-ASCII character.
static WORD_BYTES: [bool; 256] = {
    let mut table = [false; 256];
    let mut byte = 0;
    while byte < 256 {
        // Truncation is the point: `byte` is under 256.
        #[allow(clippy::cast_possible_truncation)]
        let b = byte as u8;
        table[byte] = !b.is_ascii() || is_word_byte(b);
        byte += 1;
    }
    table
};

/// Where a block comment ends, counting from its `/*`.
///
/// Postgres nests them, unlike C. An unterminated comment consumes the rest,
/// which is what the server does with it too.
fn block_comment_end(input: &str) -> usize {
    // Jumps from one `/` or `*` to the next. A byte that is neither cannot
    // open or close anything, and the byte-at-a-time walk this replaced only
    // ever stepped over it. `M106`.
    let bytes = input.as_bytes();
    let mut depth = 0_u32;
    let mut i = 0;
    while let Some(at) = find_either(bytes, i, b'/', b'*') {
        if bytes[at..].starts_with(b"/*") {
            depth += 1;
            i = at + 2;
        } else if bytes[at..].starts_with(b"*/") {
            depth -= 1;
            i = at + 2;
            if depth == 0 {
                return i;
            }
        } else {
            i = at + 1;
        }
    }
    bytes.len()
}

/// Where a single-quoted string ends, counting from its opening quote.
///
/// `''` is always an escaped quote. A backslash escapes the next character only
/// in an `E'...'` string, which is why the caller says which it is: treating
/// `'\''` as terminated in a plain string, or as continuing in an E-string,
/// both misplace the end.
#[inline(never)]
fn single_quoted_end(input: &str, backslash_escapes: bool) -> usize {
    let bytes = input.as_bytes();
    let mut i = 1;
    loop {
        let found = if backslash_escapes {
            find_either(bytes, i, b'\'', b'\\')
        } else {
            find_byte(bytes, i, b'\'')
        };
        match found {
            None => return bytes.len(),
            Some(at) if bytes[at] == b'\\' => i = at + 2,
            Some(at) if bytes.get(at + 1) == Some(&b'\'') => i = at + 2,
            Some(at) => return at + 1,
        }
    }
}

/// Where a quoted identifier ends, in which `""` is an escaped quote.
#[inline(never)]
fn double_quoted_end(input: &str) -> usize {
    let bytes = input.as_bytes();
    let mut i = 1;
    loop {
        match find_byte(bytes, i, b'"') {
            None => return bytes.len(),
            Some(at) if bytes.get(at + 1) == Some(&b'"') => i = at + 2,
            Some(at) => return at + 1,
        }
    }
}

// Eight bytes at a time, in a `u64`. `M106`.
//
// Portable and safe rather than `std::arch`: `pgprox-core` forbids `unsafe`,
// which an unaligned vector load needs, and what this searches is short
// enough that sixteen bytes a step instead of eight buys little.

/// `0x01` in every byte.
const ONES: u64 = u64::from_le_bytes([1; 8]);
/// `0x7F` in every byte.
const LOWS: u64 = ONES * 0x7F;
/// `0x80` in every byte.
const HIGHS: u64 = ONES * 0x80;

/// `0x80` in each byte of `word` equal to `needle`, and zero elsewhere.
///
/// The zero-byte test on `word ^ needle` in its exact form: the low seven bits
/// are added to `0x7F`, so no carry can leave a byte, and a byte whose top bit
/// was already set is caught by the `|`. No byte is marked that should not be,
/// which is what lets a caller take the lowest mark as the answer.
const fn equal_bytes(word: u64, needle: u8) -> u64 {
    let diff = word ^ (ONES * needle as u64);
    !(((diff & LOWS) + LOWS) | diff) & HIGHS
}

/// The index in `input` of the lowest marked byte of the eight read at `at`.
///
/// Lowest because they were read little-endian, so the first byte of the
/// text is the low byte of the `u64`.
const fn first_marked(at: usize, marks: u64) -> usize {
    at + (marks.trailing_zeros() / 8) as usize
}

/// The first `needle` in `input` at or after `from`.
#[inline]
fn find_byte(input: &[u8], from: usize, needle: u8) -> Option<usize> {
    let mut at = from;
    while let Some(chunk) = input.get(at..).and_then(<[u8]>::first_chunk::<8>) {
        let hits = equal_bytes(u64::from_le_bytes(*chunk), needle);
        if hits != 0 {
            return Some(first_marked(at, hits));
        }
        at += 8;
    }
    let tail = input.get(at..)?;
    tail.iter().position(|&byte| byte == needle).map(|i| at + i)
}

/// The first `a` or `b` in `input` at or after `from`.
#[inline]
fn find_either(input: &[u8], from: usize, a: u8, b: u8) -> Option<usize> {
    let mut at = from;
    while let Some(chunk) = input.get(at..).and_then(<[u8]>::first_chunk::<8>) {
        let word = u64::from_le_bytes(*chunk);
        let hits = equal_bytes(word, a) | equal_bytes(word, b);
        if hits != 0 {
            return Some(first_marked(at, hits));
        }
        at += 8;
    }
    let tail = input.get(at..)?;
    tail.iter()
        .position(|&byte| byte == a || byte == b)
        .map(|i| at + i)
}

/// Where a dollar-quoted string ends, or [`None`] if this is not one.
///
/// The tag matters twice. It decides where the string ends, since `$$` inside
/// `$body$ ... $body$` is data rather than a delimiter. And it decides whether
/// this is dollar quoting at all: a tag follows the rules for an unquoted
/// identifier, so `$1` is a parameter placeholder and `$1 INSERT $` is not a
/// tag. Accepting that one swallowed the rest of the statement and classified
/// `SELECT $1 INSERT $$` as a replica-eligible read.
fn dollar_quoted_end(input: &str) -> Option<usize> {
    let after = &input[1..];
    // A digit cannot start a tag, so `$1` is a placeholder without looking
    // further. `M104.1`: the search below otherwise runs to the next `$` in the
    // statement, which for a placeholder is the next placeholder, and a bulk
    // `INSERT` with n of them was n scans of the rest of its text.
    if after.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let offset = after.find('$')?;
    if !is_dollar_tag(&after[..offset]) {
        return None;
    }

    let tag = &input[..offset + 2];
    let body_at = tag.len();
    Some(
        input[body_at..]
            .find(tag)
            .map_or(input.len(), |i| body_at + i + tag.len()),
    )
}

/// Whether the text between two dollar signs is a valid tag.
///
/// Postgres: a tag follows the rules for an unquoted identifier, except that it
/// cannot contain a dollar sign. Empty is valid, which is `$$`.
fn is_dollar_tag(inner: &str) -> bool {
    let mut chars = inner.chars();
    let Some(first) = chars.next() else {
        return true;
    };
    // A leading digit is what makes `$1` a placeholder rather than a tag.
    (first.is_alphabetic() || first == '_' || !first.is_ascii())
        && chars.all(|c| c.is_alphanumeric() || c == '_' || !c.is_ascii())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The lexer as it was before `M104.1`, char by char, kept to check the
    /// byte-wise one against.
    ///
    /// `M104.1` rewrote the two hottest functions here for speed. The rules did
    /// not change, so the old code is the specification of the new, and the
    /// test below runs both over text built to hit every boundary they care
    /// about: quotes, dollar tags, comments, separators, ASCII and Unicode
    /// whitespace, and multibyte words.
    mod reference {
        use super::super::{Token, dollar_quoted_end, is_word_char};

        // The scans as they were before `M106` searched eight bytes at a time
        // and read the introducer as one byte: the specification of the new
        // ones, as this lexer is of the new lexer.

        pub(in super::super) fn is_string_introducer(word: &str) -> bool {
            word.len() == 1
                && ["e", "b", "x", "u"]
                    .iter()
                    .any(|introducer| word.eq_ignore_ascii_case(introducer))
        }

        pub(in super::super) fn block_comment_end(input: &str) -> usize {
            let bytes = input.as_bytes();
            let mut depth = 0_u32;
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        return i;
                    }
                } else {
                    i += 1;
                }
            }
            bytes.len()
        }

        pub(in super::super) fn single_quoted_end(input: &str, backslash_escapes: bool) -> usize {
            let bytes = input.as_bytes();
            let mut i = 1;
            while i < bytes.len() {
                match bytes[i] {
                    b'\\' if backslash_escapes => i += 2,
                    b'\'' if bytes.get(i + 1) == Some(&b'\'') => i += 2,
                    b'\'' => return i + 1,
                    _ => i += 1,
                }
            }
            bytes.len()
        }

        pub(in super::super) fn double_quoted_end(input: &str) -> usize {
            let bytes = input.as_bytes();
            let mut i = 1;
            while i < bytes.len() {
                match bytes[i] {
                    b'"' if bytes.get(i + 1) == Some(&b'"') => i += 2,
                    b'"' => return i + 1,
                    _ => i += 1,
                }
            }
            bytes.len()
        }

        fn trim_leading_space(input: &str) -> &str {
            let bytes = input.as_bytes();
            let mut at = 0;
            while at < bytes.len() && bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            let rest = input.get(at..).unwrap_or("");
            match rest.as_bytes().first() {
                Some(byte) if byte.is_ascii() => rest,
                _ => rest.trim_start(),
            }
        }

        fn word_end(input: &str) -> usize {
            input
                .find(|c: char| !is_word_char(c))
                .unwrap_or(input.len())
        }

        fn skip_trivia(rest: &mut &str) {
            loop {
                let trimmed = trim_leading_space(rest);
                if trimmed.len() != rest.len() {
                    *rest = trimmed;
                    continue;
                }
                if rest.starts_with("--") {
                    let end = rest.find('\n').map_or(rest.len(), |i| i + 1);
                    *rest = &rest[end..];
                    continue;
                }
                if rest.starts_with("/*") {
                    let end = block_comment_end(rest);
                    *rest = &rest[end.min(rest.len())..];
                    continue;
                }
                return;
            }
        }

        pub(super) fn tokens(sql: &str) -> Vec<Token<'_>> {
            let mut rest = sql;
            let mut out = Vec::new();
            loop {
                skip_trivia(&mut rest);
                let Some(first) = rest.chars().next() else {
                    return out;
                };
                let advance = |rest: &mut &str, n: usize| *rest = &rest[n.min(rest.len())..];
                let token = match first {
                    ';' => {
                        advance(&mut rest, 1);
                        Token::Semicolon
                    }
                    '\'' => {
                        let n = single_quoted_end(rest, false);
                        advance(&mut rest, n);
                        Token::Quoted
                    }
                    '"' => {
                        let n = double_quoted_end(rest);
                        advance(&mut rest, n);
                        Token::Quoted
                    }
                    '$' => {
                        if let Some(end) = dollar_quoted_end(rest) {
                            advance(&mut rest, end);
                            Token::Quoted
                        } else {
                            advance(&mut rest, 1);
                            Token::Punct('$')
                        }
                    }
                    c if is_word_char(c) => {
                        let end = word_end(rest);
                        let word = &rest[..end];
                        advance(&mut rest, end);
                        if is_string_introducer(word) {
                            if word.eq_ignore_ascii_case("u") && rest.starts_with("&'") {
                                advance(&mut rest, 1);
                            }
                            if rest.starts_with('\'') {
                                let backslashes = word.eq_ignore_ascii_case("e");
                                let n = single_quoted_end(rest, backslashes);
                                advance(&mut rest, n);
                                Token::Quoted
                            } else {
                                Token::Word(word)
                            }
                        } else {
                            Token::Word(word)
                        }
                    }
                    other => {
                        advance(&mut rest, other.len_utf8());
                        Token::Punct(other)
                    }
                };
                out.push(token);
            }
        }
    }

    #[test]
    fn the_byte_wise_lexer_agrees_with_the_char_wise_one() {
        // Pieces chosen so that random concatenations land on every edge:
        // a quote opened and not closed, a tag that is and is not one, a
        // comment inside a word boundary, Unicode whitespace (NBSP, the
        // ideographic space) beside ASCII, and words in three scripts.
        const PIECES: &[&str] = &[
            "select", "SELECT", "x", "e", "E", "u", "U", "b", "&", "'", "''", "\\", "\"", "$",
            "$$", "$1", "$tag$", "$a", "1", "_", "-", "--", "/", "*", "/*", "*/", ";", " ", "\t",
            "\n", "\r", "\u{a0}", "\u{3000}", "é", "中文", "ß", ".", "(", ")", ",", "=", "temp",
            "listen",
        ];
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let len = next() % 24;
            let mut sql = String::new();
            for _ in 0..len {
                let pick = usize::try_from(next() % PIECES.len() as u64).unwrap();
                sql.push_str(PIECES[pick]);
            }
            let ours: Vec<Token<'_>> = Lexer::new(&sql).collect();
            assert_eq!(
                ours,
                reference::tokens(&sql),
                "the lexers disagree on {sql:?}"
            );
        }
    }

    /// Text built from pieces long enough to cross the eight-byte steps
    /// `M106` searches in, as well as the short ones above, so a scan that
    /// is wrong only at a step's edge, or only in the tail after the last
    /// whole step, disagrees with the reference somewhere.
    fn long_run_sql(next: &mut impl FnMut() -> u64) -> String {
        const PIECES: &[&str] = &[
            "pgbench_accounts",
            "abalance",
            "SELECT",
            "x",
            "o",
            "e",
            "E",
            "u",
            "U",
            "&",
            "'",
            "''",
            "\\",
            "\"",
            "\"\"",
            "$",
            "$$",
            "$1",
            "$tag$",
            "1",
            "_",
            "-",
            "--",
            "/",
            "*",
            "/*",
            "*/",
            ";",
            " ",
            "        ",
            "\n",
            "\t",
            "\u{a0}",
            "\u{3000}",
            "é",
            "中文",
            ".",
            "(",
            ",",
            "=",
            "\"created_at\"",
            "'shipped'",
            "'it''s a long one'",
            "E'\\'still\\' going'",
            "/* app=web,controller=orders */",
            "-- trailing note\n",
            "abcdefghijklmnopqrstuvwxyz0123456789",
            "temp",
            "pg_temp",
            "PG_X",
        ];
        let len = next() % 40;
        let mut sql = String::new();
        for _ in 0..len {
            let pick = usize::try_from(next() % PIECES.len() as u64).unwrap();
            sql.push_str(PIECES[pick]);
        }
        sql
    }

    fn lexers_agree_on_long_runs(cases: u64, seed: u64) {
        let mut state = seed;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..cases {
            let sql = long_run_sql(&mut next);
            let ours: Vec<Token<'_>> = Lexer::new(&sql).collect();
            assert_eq!(
                ours,
                reference::tokens(&sql),
                "the lexers disagree on {sql:?}"
            );
            // And every suffix, so each construct is also met at every
            // alignment against the end of the text.
            for (at, _) in sql.char_indices().step_by(3) {
                let tail = &sql[at..];
                let ours: Vec<Token<'_>> = Lexer::new(tail).collect();
                assert_eq!(
                    ours,
                    reference::tokens(tail),
                    "the lexers disagree on {tail:?}"
                );
            }
        }
    }

    #[test]
    fn the_lexer_agrees_with_the_reference_across_eight_byte_steps() {
        lexers_agree_on_long_runs(20_000, 0xD1B5_4A32_D192_ED03);
    }

    /// The same, three million times, for a change to the scans themselves:
    /// `cargo test -p pgprox-core --lib -- --ignored eight_byte_steps`.
    #[test]
    #[ignore = "three million cases, run by hand after changing a scan"]
    fn the_lexer_agrees_with_the_reference_across_eight_byte_steps_at_length() {
        lexers_agree_on_long_runs(3_000_000, 0x9E37_79B9_7F4A_7C15);
    }

    #[test]
    fn each_scan_agrees_with_its_reference_on_any_bytes() {
        // `M106`. The three scans and the introducer test against the
        // byte-at-a-time versions they replaced, on text that is mostly the
        // bytes they look for, at every length either side of a step.
        let alphabet = b"'\"\\/*-\nab_ \x80";
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        for _ in 0..200_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let mut pick = state;
            let len = usize::try_from(pick % 24).unwrap();
            let mut bytes = Vec::with_capacity(len + 2);
            for _ in 0..len {
                pick = pick.rotate_left(5) ^ (pick >> 3);
                bytes.push(alphabet[usize::try_from(pick % alphabet.len() as u64).unwrap()]);
            }
            // Lossy, so a lone 0x80 becomes a replacement character and the
            // text stays text: the scans take `&str`.
            let tail = String::from_utf8_lossy(&bytes).into_owned();
            for open in ["'", "\"", "/*"] {
                let input = format!("{open}{tail}");
                match open {
                    "'" => {
                        for backslashes in [false, true] {
                            assert_eq!(
                                single_quoted_end(&input, backslashes),
                                reference::single_quoted_end(&input, backslashes),
                                "{input:?}, backslashes {backslashes}"
                            );
                        }
                    }
                    "\"" => assert_eq!(
                        double_quoted_end(&input),
                        reference::double_quoted_end(&input),
                        "{input:?}"
                    ),
                    _ => assert_eq!(
                        block_comment_end(&input),
                        reference::block_comment_end(&input),
                        "{input:?}"
                    ),
                }
            }
            assert_eq!(
                word_end(&tail),
                tail.find(|c: char| !is_word_char(c)).unwrap_or(tail.len()),
                "{tail:?}"
            );
        }
        for word in [
            "", "e", "E", "b", "x", "U", "a", "1", "_", "é", "ee", "ex", "select",
        ] {
            assert_eq!(
                is_string_introducer(word),
                reference::is_string_introducer(word),
                "{word:?}"
            );
        }
    }

    #[test]
    fn the_scanner_hands_out_exactly_the_lexers_tokens() {
        // `M102.0`. The classifier runs over a `Scanner` on the relay's path
        // and over a `Lexer` everywhere else, and the two must be the same
        // stream or the class depends on which caller asked.
        for sql in [
            "SELECT 1; SET x = 1",
            "  /* c */ LISTEN 'a'; -- t\n",
            "E'\\''; DISCARD ALL",
            "",
        ] {
            let lexed: Vec<Token<'_>> = Lexer::new(sql).collect();
            let mut scanner = Scanner::new(sql);
            assert_eq!(scanner.has_more(), !sql.is_empty(), "{sql:?}");
            let from_scanner: Vec<Token<'_>> = scanner.by_ref().collect();
            assert_eq!(from_scanner, lexed, "{sql:?}");
            assert!(!scanner.has_more(), "{sql:?}");
        }
    }

    #[test]
    fn facts_name_each_lead_that_a_reader_acts_on() {
        for (sql, session, pin) in [
            (
                "SELECT abalance FROM pgbench_accounts WHERE aid = $1;",
                false,
                false,
            ),
            ("UPDATE t SET a = 1", false, false),
            ("BEGIN", false, false),
            ("set search_path = x", true, true),
            ("SELECT 1; RESET ALL", true, false),
            ("discard all", true, false),
            ("DEALLOCATE ALL", true, false),
            ("listen c", false, true),
            ("SELECT 1;UNLISTEN *", false, true),
            ("PREPARE p AS SELECT 1", false, true),
            ("DECLARE c CURSOR WITH HOLD FOR SELECT 1", false, true),
            // Quoted text and punctuation before the first word are skipped,
            // as the pin rule's own word list skips them.
            ("'x' (SET a = 1", true, true),
            ("CREATE TEMP TABLE t (a int)", false, true),
            ("create temporary table t (a int)", false, true),
            ("SELECT * FROM pg_temp.t", false, true),
            ("SELECT PG_ADVISORY_LOCK(1)", false, true),
            ("SELECT pg_catalog.pg_advisory_lock(1)", false, true),
            // Inside quotes or comments, nothing counts.
            ("SELECT 'SET x = 1; LISTEN c; temp'", false, false),
            ("/* SET */ SELECT 1 -- temp", false, false),
            // A word that only resembles one.
            ("SELECT settings, temps, pgx_y FROM resets", false, false),
            // Leads the same length as a keyword, which `note_lead` matches
            // on before it compares (`M102.8`: each guard has to be the one
            // that decides, not the length).
            ("END", false, false),
            ("EXPLAIN SELECT 1", false, false),
            ("TRUNCATE t", false, false),
            ("CHECKPOINT", false, false),
        ] {
            let facts = facts(sql);
            assert_eq!(facts.may_touch_session(), session, "session: {sql:?}");
            assert_eq!(facts.may_pin(), pin, "pin: {sql:?}");
        }
        assert!(Facts::ANYTHING.may_pin());
        assert!(Facts::ANYTHING.may_touch_session());
        assert_eq!(Facts::default(), facts(""));
    }

    #[test]
    fn a_statement_with_no_separator_splits_as_the_lexer_would_split_it() {
        // `M104.2`. `statements` skips the lex when there is no `;` byte at
        // all. The lexer is the specification, so the shortcut is checked
        // against it on the same generated text as the lexer test above, with
        // the separators left out so every case takes the shortcut.
        fn by_lexing(sql: &str) -> Vec<&str> {
            let mut found = Vec::new();
            let mut lexer = Lexer::new(sql);
            let mut start = 0;
            loop {
                let remaining = lexer.rest().len();
                match lexer.next() {
                    Some(Token::Semicolon) => {
                        push_statement(&mut found, &sql[start..sql.len() - remaining]);
                        start = sql.len() - lexer.rest().len();
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            push_statement(&mut found, &sql[start..]);
            found
        }

        const PIECES: &[&str] = &[
            "select", "x", "e", "'", "''", "\"", "$$", "$1", "$t$", "--", "/*", "*/", " ", "\n",
            "\u{a0}", "中", "temp", ".",
        ];
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        for _ in 0..20_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let mut pick = state;
            let mut sql = String::new();
            for _ in 0..(pick % 12) {
                pick /= 7;
                sql.push_str(PIECES[usize::try_from(pick % PIECES.len() as u64).unwrap()]);
            }
            assert_eq!(
                statements(&sql),
                by_lexing(&sql),
                "split differently: {sql:?}"
            );
        }
    }

    #[test]
    fn a_placeholder_is_not_searched_past() {
        // `M104.1`. `$1` cannot open a tag, and finding that out used to
        // search the rest of the statement for the next `$`. Ten thousand
        // placeholders made that a hundred million byte reads; the answer is
        // the same either way, which this pins, and the cost is now one byte.
        let mut sql = String::new();
        for n in 1..=10_000 {
            std::fmt::Write::write_fmt(&mut sql, format_args!("${n},")).unwrap();
        }
        let tokens: Vec<Token<'_>> = Lexer::new(&sql).collect();
        assert_eq!(
            tokens.iter().filter(|t| **t == Token::Punct('$')).count(),
            10_000
        );
        assert!(!tokens.contains(&Token::Quoted));
    }
    /// `M14.31`. Eighteen mutants survived in this file, the largest group in
    /// `M14`, and it is the crate's most load-bearing pure function: the
    /// statement classifier and the pin detector are both lexical scans over
    /// it. A quote boundary in the wrong place is a write classified as a read,
    /// or a `LISTEN` inside a string literal pinning a session that never asked
    /// for one.
    #[test]
    fn a_statement_is_split_on_a_separator_and_not_on_data() {
        // The split `statement_words` already does internally, exposed for a
        // caller that needs the text rather than the keywords. `M24.1`: the
        // caller that needed it wrote its own and read only the first
        // statement.
        assert_eq!(statements("SET a = 1"), ["SET a = 1"]);
        assert_eq!(
            statements("SET a = 1; SET b = 2"),
            ["SET a = 1", " SET b = 2"]
        );

        // The whole reason this belongs here. A semicolon inside quoted text of
        // any form is data, and a scanner that split on the byte would cut a
        // statement in half.
        assert_eq!(statements("SET a = 'x; y'"), ["SET a = 'x; y'"]);
        assert_eq!(statements(r"SET a = E'x\'; y'"), [r"SET a = E'x\'; y'"]);
        assert_eq!(statements("SET \"a;b\" = 1"), ["SET \"a;b\" = 1"]);
        assert_eq!(
            statements("SELECT $tag$a; b$tag$"),
            ["SELECT $tag$a; b$tag$"]
        );
        assert_eq!(
            statements("SET a = 1 -- ; not a statement"),
            ["SET a = 1 -- ; not a statement"]
        );
    }

    #[test]
    fn a_separator_with_nothing_behind_it_is_not_a_statement() {
        // A trailing semicolon is what every client sends, and an empty
        // statement between two of them would reach a parser as a statement
        // that says nothing.
        assert_eq!(statements("SET a = 1;"), ["SET a = 1"]);
        assert_eq!(statements("SET a = 1;;"), ["SET a = 1"]);
        assert_eq!(
            statements("SET a = 1; ; SET b = 2"),
            ["SET a = 1", " SET b = 2"]
        );
        assert_eq!(statements(";"), Vec::<&str>::new());
        assert_eq!(statements(""), Vec::<&str>::new());
        assert_eq!(statements("   \n\t "), Vec::<&str>::new());

        // Trivia only, decided by the lexer rather than by trimming, so a
        // statement that is nothing but a comment goes the same way.
        assert_eq!(statements("/* nothing */"), Vec::<&str>::new());
        assert_eq!(statements("SET a = 1; -- done"), ["SET a = 1"]);
    }

    #[test]
    fn splitting_never_loses_or_invents_text() {
        // The property that makes the offsets trustworthy: every statement is a
        // slice of the input, in order, and the only bytes dropped are
        // separators and trivia between them.
        for sql in [
            "SET a = 1; SET b = 2; RESET c",
            "SELECT 'a; b'; LISTEN x;",
            "  ;; SET a = 1 ;; ",
        ] {
            let parts = statements(sql);
            let mut at = 0;
            for part in &parts {
                let found = sql[at..].find(part);
                assert!(
                    found.is_some(),
                    "{part:?} is not a slice of {sql:?} at or after {at}"
                );
                at += found.unwrap_or(0) + part.len();
            }
        }
    }

    #[test]
    fn a_word_ends_where_punctuation_starts_and_not_before() {
        // `word_end` has a `!byte.is_ascii()` whose `!` could be deleted, which
        // inverts which half of the input goes down the byte path.
        assert_eq!(word_end("select"), 6);
        assert_eq!(word_end("select 1"), 6);
        assert_eq!(word_end("a_b9,c"), 4);
        assert_eq!(word_end("(x)"), 0, "punctuation is not a word");

        // Non-ASCII is a word character, so an accented identifier is one word
        // and a multi-byte character is not punctuation.
        assert_eq!(word_end("naïve"), "naïve".len());
        assert_eq!(word_end("naïve+1"), "naïve".len());
        assert_eq!(word_end("日本語 x"), "日本語".len());
    }

    #[test]
    fn leading_space_is_trimmed_whether_it_is_ascii_or_not() {
        // `trim_leading_space` matched on `byte.is_ascii()` and both `true` and
        // `false` survived as guards, because no test used a non-ASCII space.
        // `M104.1` folded it into `skip_trivia`, which keeps the same two arms,
        // so the same cases now go through the lexer.
        fn trim_leading_space(input: &str) -> &str {
            let mut lexer = Lexer::new(input);
            lexer.skip_trivia();
            lexer.rest()
        }
        assert_eq!(trim_leading_space("   select"), "select");
        assert_eq!(trim_leading_space("\t\n select"), "select");
        assert_eq!(trim_leading_space("select"), "select");
        assert_eq!(trim_leading_space(""), "");

        // A non-breaking space is whitespace to Unicode and not to `is_ascii`,
        // so this is the case that separates the two arms.
        assert_eq!(trim_leading_space("\u{a0}select"), "select");
        assert_eq!(trim_leading_space("\u{3000}select"), "select");

        // A non-ASCII character that is *not* whitespace must survive.
        assert_eq!(trim_leading_space(" naïve"), "naïve");
    }

    #[test]
    fn only_the_four_single_letter_introducers_introduce_a_string() {
        // `is_string_introducer` could return `true` for everything, and its
        // `&&` could become `||`, which would make every one-character word a
        // string introducer or every `e`-like word one regardless of length.
        for yes in ["e", "E", "b", "B", "x", "X", "u", "U"] {
            assert!(is_string_introducer(yes), "{yes} should introduce a string");
        }
        for no in ["", "a", "z", "1", "ee", "ex", "select", "exists", "union"] {
            assert!(
                !is_string_introducer(no),
                "{no} should not introduce a string"
            );
        }
    }

    #[test]
    fn a_block_comment_nests_and_ends_where_it_closes() {
        // Postgres nests these, unlike C. `<` becoming `<=` runs the scan one
        // byte past the end.
        assert_eq!(block_comment_end("/* x */rest"), 7);
        assert_eq!(block_comment_end("/* /* x */ y */rest"), 15, "nesting");
        assert_eq!(
            block_comment_end("/* unterminated"),
            15,
            "an unterminated comment consumes the rest, as the server does"
        );
        assert_eq!(block_comment_end("/**/"), 4);
    }

    #[test]
    fn a_single_quoted_string_ends_at_its_closing_quote() {
        // Three mutants here: the doubled-quote guard forced to `false`, and
        // the two `+=` steps. Getting this wrong exposes the rest of the
        // statement as SQL, which is the whole reason the lexer consumes
        // strings rather than skipping to the next quote.
        assert_eq!(single_quoted_end("'abc'rest", false), 5);
        assert_eq!(single_quoted_end("''rest", false), 2, "the empty string");

        // A doubled quote is an escaped quote, not a terminator.
        assert_eq!(single_quoted_end("'a''b'rest", false), 6);

        // With backslash escapes on, a backslash-quote is not a terminator.
        assert_eq!(single_quoted_end(r"'a\'b'rest", true), 6);
        // And with them off, it is.
        assert_eq!(single_quoted_end(r"'a\'b'rest", false), 4);

        assert_eq!(
            single_quoted_end("'unterminated", false),
            13,
            "an unterminated string consumes the rest"
        );
    }

    #[test]
    fn a_quoted_identifier_ends_at_its_closing_quote() {
        // The same three shapes as the single-quoted case, plus a `+` that
        // could become `-` in the doubled-quote lookahead.
        assert_eq!(double_quoted_end(r#""abc"rest"#), 5);
        assert_eq!(double_quoted_end(r#"""rest"#), 2);
        assert_eq!(
            double_quoted_end(r#""a""b"rest"#),
            6,
            "a doubled quote escapes"
        );
        assert_eq!(double_quoted_end(r#""unterminated"#), 13);
    }

    #[test]
    fn a_dollar_tag_follows_the_identifier_rules_and_a_placeholder_does_not() {
        // Four mutants sat here, on the two `!` and the `&&`/`||` between the
        // first-character rule and the rest-of-the-tag rule. `$1` being read as
        // a tag rather than a placeholder would swallow the rest of a statement
        // as a string.
        assert!(is_dollar_tag(""), "$$ is a valid empty tag");
        assert!(is_dollar_tag("tag"));
        assert!(is_dollar_tag("_tag"));
        assert!(is_dollar_tag("t4g"));
        assert!(is_dollar_tag("naïve"), "non-ASCII is allowed in a tag");
        assert!(is_dollar_tag("_"));

        // A leading digit is a placeholder, which is the case the `!` protects.
        assert!(!is_dollar_tag("1"), "$1 is a placeholder");
        assert!(!is_dollar_tag("12"));
        assert!(!is_dollar_tag("1tag"));

        // Punctuation anywhere disqualifies it.
        assert!(!is_dollar_tag("a-b"));
        assert!(!is_dollar_tag("a b"));
        assert!(!is_dollar_tag("a.b"));
    }

    #[test]
    fn a_doubled_quote_advances_by_two_from_wherever_it_is() {
        // `i += 2` could become `i *= 2`, which agrees with addition only when
        // `i` happens to be 2. The first version of these tests put the doubled
        // quote at exactly that offset, so both survived. The escape has to sit
        // somewhere else for the two to differ.
        assert_eq!(single_quoted_end("'ab''c'rest", false), 7);
        assert_eq!(single_quoted_end("'abcd''e'rest", false), 9);
        assert_eq!(double_quoted_end(r#""ab""c"rest"#), 7);
        assert_eq!(double_quoted_end(r#""abcd""e"rest"#), 9);
    }

    #[test]
    fn an_underscore_is_allowed_after_the_first_character_of_a_tag() {
        // `is_dollar_tag`'s trailing rule is
        //   c.is_alphanumeric() || c == '_' || !c.is_ascii()
        // and the second `||` becoming `&&` makes the underscore clause
        // unsatisfiable, since no character is both `_` and non-ASCII. The
        // earlier test only ever put an underscore first, where a different
        // clause handles it.
        assert!(is_dollar_tag("a_b"));
        assert!(is_dollar_tag("tag_1"));
        assert!(is_dollar_tag("a__b"));
    }

    #[test]
    fn a_u_introducer_needs_its_ampersand_and_a_string_without_one_still_closes() {
        // `word.eq_ignore_ascii_case("u") && self.rest.starts_with("&'")`
        // becoming `||` makes any `u` word skip a byte, so `u'abc'` loses its
        // opening quote and the string is never consumed: the rest of the
        // statement is then read as SQL, which is exactly what consuming
        // strings in the lexer exists to prevent.
        let quoted: Vec<Token<'_>> = Lexer::new("u'abc' , 1").collect();
        assert_eq!(quoted.first(), Some(&Token::Quoted));

        // The real `U&'...'` form still works.
        let escaped: Vec<Token<'_>> = Lexer::new("u&'abc' , 1").collect();
        assert_eq!(escaped.first(), Some(&Token::Quoted));

        // And a word that is not `u` followed by `&'` is not an introducer.
        let other: Vec<Token<'_>> = Lexer::new("e&'abc'").collect();
        assert_eq!(other.first(), Some(&Token::Word("e")));
    }

    #[test]
    fn trivia_is_skipped_in_any_order_and_any_amount() {
        // `skip_trivia`'s `+` could become `*` in the line-comment end, and the
        // lexer's own `&&` could become `||`. Both need trivia that repeats and
        // mixes kinds to tell apart.
        let mut lexer = Lexer::new("  -- one\n /* two */ \n--three\n  select 1");
        assert_eq!(lexer.next(), Some(Token::Word("select")));

        // A line comment with no trailing newline ends the input.
        let mut only_comment = Lexer::new("-- nothing after this");
        assert_eq!(only_comment.next(), None);

        // A block comment at the very end, likewise.
        let mut trailing = Lexer::new("select /* end");
        assert_eq!(trailing.next(), Some(Token::Word("select")));
        assert_eq!(trailing.next(), None);
    }

    fn words(sql: &str) -> Vec<String> {
        Lexer::new(sql)
            .filter_map(|token| match token {
                Token::Word(word) => Some(word.to_ascii_lowercase()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn bare_words_come_out_as_words() {
        assert_eq!(words("SELECT a FROM t"), ["select", "a", "from", "t"]);
        assert_eq!(words("  \n select\t1 "), ["select", "1"]);
    }

    #[test]
    fn quoted_text_is_never_a_word() {
        // Otherwise a tenant's own data changes how their queries are treated.
        assert_eq!(words("SELECT 'insert'"), ["select"]);
        assert_eq!(words(r#"SELECT "insert""#), ["select"]);
        assert_eq!(words("SELECT $$ insert $$"), ["select"]);
    }

    #[test]
    fn comments_are_skipped_and_block_comments_nest() {
        assert_eq!(words("-- insert\nSELECT 1"), ["select", "1"]);
        assert_eq!(words("/* insert */ SELECT 1"), ["select", "1"]);
        assert_eq!(
            words("/* outer /* inner */ insert */ SELECT 1"),
            ["select", "1"],
            "a nested comment ended early and exposed its contents"
        );
        assert_eq!(words("SELECT 1 -- insert"), ["select", "1"]);
    }

    #[test]
    fn a_doubled_quote_does_not_end_a_string() {
        assert_eq!(words("SELECT 'it''s' , x"), ["select", "x"]);
        assert_eq!(words(r#"SELECT "a""b" , x"#), ["select", "x"]);
    }

    #[test]
    fn a_backslash_escape_is_honoured_only_in_an_e_string() {
        // The divergence this module exists to end. pgprox-pool's own scanner
        // ended `E'\''` at the escaped quote, read the rest as data, and left a
        // LISTEN unseen. A missed pin hands one client another client's state.
        assert_eq!(
            words(r"SELECT E'\'' ; LISTEN c"),
            ["select", "listen", "c"],
            "the statement after an E-string was lost"
        );
        assert_eq!(
            words(r"SELECT E'\' ; LISTEN c'"),
            ["select"],
            "an E-string's contents were read as SQL"
        );
        // Without the E, a backslash is an ordinary character.
        assert_eq!(words(r"SELECT '\' , x"), ["select", "x"]);
    }

    #[test]
    fn the_other_string_introducers_are_recognised() {
        for sql in ["SELECT B'101'", "SELECT X'1f'", "SELECT U&'a'"] {
            assert_eq!(words(sql), ["select"], "{sql}");
        }
    }

    #[test]
    fn an_invalid_dollar_tag_is_not_dollar_quoting() {
        // Accepting `$1 insert $` as a tag swallowed the rest of the statement
        // and classified SELECT $1 INSERT $$ as a replica-eligible read.
        assert!(words("SELECT $1 INSERT $$").contains(&"insert".to_owned()));
        assert_eq!(words("SELECT $1"), ["select", "1"]);
    }

    #[test]
    fn a_valid_dollar_tag_is_dollar_quoting() {
        for sql in [
            "SELECT $$ insert $$",
            "SELECT $body$ insert $body$",
            "SELECT $_x9$ insert $_x9$",
        ] {
            assert_eq!(words(sql), ["select"], "{sql}");
        }
    }

    #[test]
    fn a_tagged_string_is_not_ended_by_a_different_tag() {
        assert_eq!(
            words("SELECT $body$ a $$ insert $body$ , x"),
            ["select", "x"]
        );
    }

    #[test]
    fn statements_split_on_semicolons_outside_strings() {
        assert_eq!(
            statement_words("SELECT 1; LISTEN c", false),
            vec![vec!["select", "1"], vec!["listen", "c"]]
        );
        assert_eq!(
            statement_words("SELECT 'a; b'", false),
            vec![vec!["select"]],
            "a semicolon inside a string split a statement"
        );
        assert_eq!(
            statement_words("SELECT 'a; b'; LISTEN c", false).len(),
            2,
            "a real second statement was swallowed by a string"
        );
    }

    #[test]
    fn empty_statements_are_dropped_rather_than_reported() {
        assert_eq!(statement_words("SELECT 1;", false).len(), 1);
        assert_eq!(statement_words(";;;", false).len(), 0);
        assert_eq!(statement_words("", false).len(), 0);
        assert_eq!(statement_words("   ", false).len(), 0);
    }

    #[test]
    fn qualified_names_join_only_when_asked() {
        // A caller comparing against `pgprox.route` wants one word. A caller
        // matching bare keywords wants two, so a column named `t.insert` does
        // not read as the keyword.
        assert_eq!(
            statement_words("SET pgprox.route = x", true),
            vec![vec!["set", "pgprox.route", "x"]]
        );
        assert_eq!(
            statement_words("SET pgprox.route = x", false),
            vec![vec!["set", "pgprox", "route", "x"]]
        );
    }

    #[test]
    fn a_leading_dot_does_not_panic() {
        // There is no word to attach it to.
        assert_eq!(statement_words(".a", true), vec![vec!["a"]]);
    }

    #[test]
    fn an_unterminated_construct_terminates() {
        // These arrive from the internet. The server rejects them; the lexer
        // must reach the end rather than looping.
        for sql in [
            "SELECT 'unterminated",
            "SELECT \"unterminated",
            "SELECT $$unterminated",
            "SELECT $tag$unterminated",
            "/* unterminated",
            "SELECT E'\\",
            "$",
            "$$",
            "';',",
            "--",
        ] {
            let count = Lexer::new(sql).count();
            assert!(count < 100, "{sql:?} produced {count} tokens");
        }
    }

    #[test]
    fn punctuation_is_reported_rather_than_dropped() {
        // `(` matters to a caller looking for a function call, and `.` to one
        // rejoining a qualified name.
        let tokens: Vec<Token<'_>> = Lexer::new("f(a)").collect();
        assert_eq!(
            tokens,
            vec![
                Token::Word("f"),
                Token::Punct('('),
                Token::Word("a"),
                Token::Punct(')'),
            ]
        );
    }

    #[test]
    fn a_placeholder_is_punctuation_rather_than_a_quote() {
        let tokens: Vec<Token<'_>> = Lexer::new("$1").collect();
        assert_eq!(tokens, vec![Token::Punct('$'), Token::Word("1")]);
    }

    #[test]
    fn trivia_can_be_walked_one_comment_at_a_time() {
        // What a caller reading a leading hint comment needs: the comments in
        // order, rather than silently dropped.
        let mut lexer = Lexer::new("  /* first */ /* second */ SELECT 1");
        lexer.skip_trivia();
        assert!(lexer.rest().starts_with("SELECT"));
        assert!(lexer.has_more());

        let mut empty = Lexer::new("   ");
        empty.skip_trivia();
        assert!(!empty.has_more());
    }

    #[test]
    fn non_ascii_identifiers_stay_whole() {
        // Splitting one at a multi-byte character could turn a harmless
        // identifier into a keyword match.
        assert_eq!(words("SELECT café FROM t"), ["select", "café", "from", "t"]);
        assert!(is_word_char('é'));
        assert!(!is_word_char('('));
    }
}
