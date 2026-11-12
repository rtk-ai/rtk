//! Quote-, escape- and operator-aware shell lexer: tokens, words, and the
//! segmenter that decides where one command ends and the next begins. Who uses
//! each entry point is listed in `src/core/README.md`.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::iter::{Peekable, once};

use super::bash_grammar::{Compound, Position, Reserved, ReservedWord, Role, reserved_word};
use super::source::{Cut, SourceReading, ends_in_a_lone_backslash, read_source};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeKind {
    /// Standard stdout pipeline (`|`).
    Stdout,
    /// Combined stdout-and-stderr pipeline (`|&`).
    StdoutAndStderr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Arg,
    Operator,
    Pipe(PipeKind),
    Redirect,
    Shellism,
    /// A run of unquoted spaces and tabs between two words.
    Sep,
    /// One unquoted `\n`. Bash ends a command line there and nowhere else: a
    /// `\r` is an ordinary word byte, so `\r\n` is the end of a word followed
    /// by a `Newline`.
    Newline,
    /// A comment, from its `#` to the end of its line, the newline left out.
    /// [`read_source`] says where one opens. Nothing in it is read: a quote in it
    /// opens nothing, and a `\` at its end escapes nothing.
    Comment,
}

/// One token of a command line: what it is, the exact bytes it covers, and
/// where they start.
///
/// Tokens tile their input: every byte belongs to exactly one token, in order,
/// so `value` is always `input[offset..offset + value.len()]` and the values
/// concatenated give the input back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token<'a> {
    pub kind: TokenKind,
    pub value: &'a str,
    pub offset: usize,
}

impl Token<'_> {
    /// The offset just past this token.
    pub fn end(&self) -> usize {
        self.offset + self.value.len()
    }

    /// Whether this token is a `Sep` or a `Newline`.
    pub fn is_space(&self) -> bool {
        matches!(self.kind, TokenKind::Sep | TokenKind::Newline)
    }

    /// Whether this token only separates words: a space or a `Comment`.
    pub fn is_blank(&self) -> bool {
        self.is_space() || self.kind == TokenKind::Comment
    }
}

/// Bash's default `$IFS`: space, tab and newline. Vertical tab, form feed,
/// carriage return and non-breaking space are word bytes, which is why neither
/// `char::is_whitespace` nor `str::trim` may stand in for this.
pub(crate) fn is_ifs(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

/// `s` without the `$IFS` bytes at either end.
pub(crate) fn trim_ifs(s: &str) -> &str {
    s.trim_matches(is_ifs)
}

/// `s` without the `$IFS` bytes at its start.
pub(crate) fn trim_ifs_start(s: &str) -> &str {
    s.trim_start_matches(is_ifs)
}

/// `s` without the `$IFS` bytes at its end.
pub(crate) fn trim_ifs_end(s: &str) -> &str {
    s.trim_end_matches(is_ifs)
}

/// The non-empty runs of `s` between `$IFS` bytes. Blind to quoting, so a
/// quoted blank splits a word like any other.
pub(crate) fn split_ifs(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_ifs).filter(|part| !part.is_empty())
}

/// Whether `b` may start a bash NAME, what a variable, an assignment or a
/// `$NAME` names: an ASCII letter or `_`. Bash's NAME rule is this function
/// and [`is_name_byte`], and every reader of a NAME asks them.
pub(crate) fn is_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

/// Whether `b` may follow the first byte of a bash NAME: an ASCII letter, a
/// digit or `_`.
pub(crate) fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The length of the NAME `s` starts with, 0 when it starts with none.
pub(crate) fn name_len(s: &str) -> usize {
    match s.as_bytes() {
        [first, rest @ ..] if is_name_start(*first) => {
            1 + rest.iter().take_while(|b| is_name_byte(**b)).count()
        }
        _ => 0,
    }
}

/// The value of the assignment word `word`, `NAME=value` or `NAME+=value`:
/// the text after its `=`. `None` when `word` does not start with a NAME and
/// then `=` or `+=`, as in `1a=b`, `foo-bar=x` or `"foo"=x`, which bash runs
/// as commands rather than assigning them.
pub(crate) fn assignment_value(word: &str) -> Option<&str> {
    let name = name_len(word);
    if name == 0 {
        return None;
    }
    let rest = &word[name..];
    rest.strip_prefix('=').or_else(|| rest.strip_prefix("+="))
}

/// Byte walker yielding each byte with the quoting it was reached in.
///
/// The one flat quote-state machine of this module: the tokenizer,
/// [`resolve_word_text`] and every other reader of quoting walk it, so none of
/// them can drift from the others. Only the quote char that opened a span
/// closes it, as in bash, and inside an ANSI-C quote a `\` escapes the byte after
/// it, so `\'` does not close it.
pub(crate) struct QuoteScan<'a> {
    bytes: &'a [u8],
    i: usize,
    quote: Option<u8>,
    /// The single quote being read is an ANSI-C quote.
    ansi_c: bool,
    /// How many bare `$` end the bytes read so far. A `$` pairs with the one
    /// before it (`$$` is a parameter), so an odd count opens an ANSI-C quote.
    dollars: usize,
    /// The next byte is the one a `\` escapes.
    pending_escape: bool,
}

impl<'a> QuoteScan<'a> {
    /// The scan of `s` from `at`, a byte outside quotes.
    fn starting_at(s: &'a str, at: usize) -> Self {
        Self {
            i: at,
            ..Self::new(s)
        }
    }

    pub(crate) fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            i: 0,
            quote: None,
            ansi_c: false,
            dollars: 0,
            pending_escape: false,
        }
    }

    /// Only the bytes that are shell syntax: an escaped byte, and the backslash
    /// escaping it, are dropped. What almost every caller wants — the exception
    /// being one asking where words start and end, for which an escaped byte is
    /// text like any other.
    pub(crate) fn significant(self) -> impl Iterator<Item = Scanned> {
        self.filter(|s| !s.escaped)
    }

    pub(crate) fn balanced(&self) -> bool {
        self.quote.is_none()
    }
}

/// One byte of a command, with what the quoting was when it was reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Scanned {
    pub(crate) index: usize,
    pub(crate) byte: u8,
    pub(crate) in_single: bool,
    pub(crate) in_double: bool,
    /// A `\` outside single quotes (inside an ANSI-C quote too), or the byte it
    /// escapes. Present in the text but not shell syntax: `\(` is not a bracket
    /// and `\'` opens nothing. Ask [`QuoteScan::significant`] to leave these out.
    pub(crate) escaped: bool,
}

impl Scanned {
    /// Neither quoted nor escaped: a byte the shell reads as syntax.
    fn is_bare(&self) -> bool {
        !self.escaped && !self.in_single && !self.in_double
    }
}

impl Iterator for QuoteScan<'_> {
    type Item = Scanned;

    fn next(&mut self) -> Option<Self::Item> {
        let i = self.i;
        let b = *self.bytes.get(i)?;
        let in_single = self.quote == Some(b'\'');
        let in_double = self.quote == Some(b'"');

        if self.pending_escape {
            self.pending_escape = false;
            self.dollars = 0;
            self.i += 1;
            return Some(Scanned {
                index: i,
                byte: b,
                in_single,
                in_double,
                escaped: true,
            });
        }

        // A backslash outside single quotes escapes what follows, and neither
        // byte is syntax — including a quote, which must not flip the state.
        // An ANSI-C quote is a single quote that reads backslashes the same way.
        if b == b'\\' && (!in_single || self.ansi_c) {
            self.pending_escape = self.i + 1 < self.bytes.len();
            self.dollars = 0;
            self.i += 1;
            return Some(Scanned {
                index: i,
                byte: b,
                in_single,
                in_double,
                escaped: true,
            });
        }

        match (self.quote, b) {
            (None, b'\'' | b'"') => {
                self.quote = Some(b);
                self.ansi_c = b == b'\'' && self.dollars % 2 == 1;
            }
            (Some(q), b) if b == q => {
                self.quote = None;
                self.ansi_c = false;
            }
            _ => {}
        }
        self.dollars = if self.quote.is_none() && b == b'$' {
            self.dollars + 1
        } else {
            0
        };
        self.i += 1;
        Some(Scanned {
            index: i,
            byte: b,
            in_single,
            in_double,
            escaped: false,
        })
    }
}

/// Whether `word` holds a `$` or a backquote outside single quotes: a
/// variable expansion, braced or not (`$D`, `${D}`), or a command
/// substitution (`$(…)`, or `` `…` `` inside double quotes, where it is part
/// of the word). What bash runs for such a word is the expansion's result, so
/// `$D/timeout` is not read as `timeout`.
pub(crate) fn word_has_expansion(word: &str) -> bool {
    QuoteScan::new(word)
        .significant()
        .any(|c| matches!(c.byte, b'$' | b'`') && !c.in_single)
}

/// Whether `text` lexes into whole words: every quote closed, and no trailing
/// backslash waiting for a byte to escape. Configuration text matched against
/// the words of a command has to, or the quote it opens would run into
/// whatever the command has after it.
pub(crate) fn lexes_into_whole_words(text: &str) -> bool {
    quotes_balanced(text) && !ends_in_a_lone_backslash(text.as_bytes())
}

/// Whether every quote `text` opens is closed by its end.
pub(crate) fn quotes_balanced(text: &str) -> bool {
    let mut scan = QuoteScan::new(text);
    scan.by_ref().for_each(drop);
    scan.balanced()
}

/// One shell word: a run of adjacent tokens that are not blanks, with its span.
///
/// A quoted span is one word however many blanks it holds, and so is `a\ b`,
/// because the tokenizer keeps both inside a single token. So is an extglob
/// group, an array literal or a `${ }`, whose blanks are text of the word as
/// [`read_grammar`] reads them: `a=(x y)` is one word. Operators are not word
/// boundaries here: `a;b` is one run of tokens with no blank in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Word<'a> {
    pub(crate) text: &'a str,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// The words of `input`, from its `tokens` (as [`tokenize`] returned them for
/// that same `input`).
pub(crate) fn words<'a>(input: &'a str, tokens: &[Token<'a>]) -> Vec<Word<'a>> {
    let mut reader = GrammarReader::new();
    let mut found = Vec::new();
    let mut start: Option<usize> = None;
    let mut push = |start: usize, end: usize| {
        found.push(Word {
            text: &input[start..end],
            start,
            end,
        });
    };
    for (i, tok) in tokens.iter().enumerate() {
        // Read for every token, in order, as `read_grammar` reads them.
        let reading = reader.read(input, tokens, i);
        if tok.is_blank() && reading != Reading::WordText {
            if let Some(from) = start.take() {
                push(from, tok.offset);
            }
        } else if start.is_none() {
            start = Some(tok.offset);
        }
    }
    if let Some(from) = start {
        push(from, tokens.last().map_or(input.len(), Token::end));
    }
    found
}

/// The positions in `tokens` of the first and the last that is not a space.
/// `None` when every token is one.
pub(crate) fn content_bounds(tokens: &[Token<'_>]) -> Option<(usize, usize)> {
    // A comment is content: the rewrite gives a command's comment back.
    let first = tokens.iter().position(|t| !t.is_space())?;
    let last = tokens.iter().rposition(|t| !t.is_space())?;
    Some((first, last))
}

/// Where the text of `tokens` begins and ends once the spaces around it are
/// left out: from the first token that is not a space to the end of the last
/// one. `None` when every token is a space.
///
/// A command ends where its last word does, and an escaped or quoted blank is
/// part of a word: `head\ ` names the program `head␠`, so its span ends after
/// the space. Trimming `$IFS` bytes off the text would drop that space and
/// name `head`.
fn content_span(tokens: &[Token<'_>]) -> Option<(usize, usize)> {
    let (first, last) = content_bounds(tokens)?;
    Some((tokens[first].offset, tokens[last].end()))
}

/// `input` without the blanks at either end, as [`content_span`] reads them,
/// with its tokens, their offsets counted from the trimmed text. One lex for
/// a caller that needs both.
pub(crate) fn tokenize_trimmed(input: &str) -> (&str, Vec<Token<'_>>) {
    let mut tokens = tokenize(input);
    let Some((from, to)) = content_span(&tokens) else {
        return ("", Vec::new());
    };
    tokens.retain(|t| t.offset >= from && t.end() <= to);
    for tok in &mut tokens {
        tok.offset -= from;
    }
    (&input[from..to], tokens)
}

/// `text`'s runs between `$IFS` bytes joined by one space each, with nothing at
/// either end: the spelling a pattern written with single spaces matches.
/// Blind to quoting, as [`split_ifs`] is, so these are `text`'s words only when
/// it carries no quoting, as a regex capture of plain words does.
pub(crate) fn squeeze_blanks(text: &str) -> String {
    split_ifs(text).collect::<Vec<_>>().join(" ")
}

/// `text` as [`read_source`] reads it, for a caller after its comments: with no `#`
/// it holds none, and nothing in it is read.
fn read_comments(text: &str) -> SourceReading {
    if text.contains('#') {
        read_source(text)
    } else {
        SourceReading::default()
    }
}

/// Where a bare `\r` stands in `text`, its `comments` left out: a quote in a comment
/// opens nothing, so it cannot make a quoted `\r` look bare.
fn bare_crs_outside_comments(text: &str, comments: &[std::ops::Range<usize>]) -> Vec<usize> {
    let mut crs = Vec::new();
    let mut from = 0;
    for span in comments.iter().cloned().chain(once(text.len()..text.len())) {
        crs.extend(
            QuoteScan::new(&text[from..span.start])
                .filter(|c| c.byte == b'\r' && c.is_bare())
                .map(|c| from + c.index),
        );
        from = span.end;
    }
    crs
}

/// [`without_comments`], or `None` when the text is
/// [too complex](super::source::SourceReading::too_complex) to say where its
/// comments are, or where fish, if that is the `dialect`, does not read a comment
/// bash reads.
pub(crate) fn placed_code_in(text: &str, dialect: ShellDialect) -> Option<Cow<'_, str>> {
    let reading = read_comments(text);
    let unplaced =
        reading.too_complex || (dialect == ShellDialect::Fish && reading.fish_reads_a_word);
    (!unplaced).then(|| cut_spans(text, reading.comments))
}

/// `text` without its comments, the newlines kept.
pub(crate) fn without_comments(text: &str) -> Cow<'_, str> {
    cut_spans(text, read_comments(text).comments)
}

fn cut_spans(text: &str, spans: Vec<std::ops::Range<usize>>) -> Cow<'_, str> {
    splice(text, spans.into_iter().map(|span| (span, false)))
}

/// `text` without the spans, which come in order, each one leaving a blank if it says so.
fn splice(
    text: &str,
    spans: impl IntoIterator<Item = (std::ops::Range<usize>, bool)>,
) -> Cow<'_, str> {
    let mut spans = spans.into_iter().peekable();
    if spans.peek().is_none() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for (span, leaves_a_blank) in spans {
        out.push_str(&text[from..span.start]);
        if leaves_a_blank {
            out.push(' ');
        }
        from = span.end;
    }
    out.push_str(&text[from..]);
    Cow::Owned(out)
}

/// `text` as bash reads it once it has removed every line continuation: a `\`
/// that escapes a newline goes, and so does the newline.
///
/// Bash joins what stands either side, so `di\⏎ff` is the word `diff`. Where
/// blanks stand on either side of a continuation between words, the blanks and the
/// continuation become one space, which separates the same words. Inside quotes
/// and expansions the blanks belong to the word and stay; inside single quotes a
/// `\` escapes nothing, so `'a\⏎b'` keeps both, and neither does a comment join.
/// Only the LF form joins: in `\␍⏎` the `\` escapes the `\r`, a word byte, and the
/// `\n` after it ends the command, as it does after the escaped backslash of `\\⏎`.
///
/// Refused, as [`TooComplex`], where the text is
/// [too complex](super::source::SourceReading::too_complex) to say.
///
/// Every reader of a command that has to see its words before lexing it reads
/// this, so the rewrite and the permission gate join a continuation the same
/// way, and read what runs.
pub(crate) fn join_continuations(text: &str) -> Result<Cow<'_, str>, TooComplex<'_>> {
    if !has_source_syntax(text) {
        return Ok(Cow::Borrowed(text));
    }
    let reading = read_source(text);
    let joined = apply_cuts(text, &reading.cuts);
    // What a continuation splits reads as what it is only once it is joined.
    let cut = !reading.cuts.is_empty();
    if reading.too_complex || (cut && read_source(&joined).too_complex) {
        Err(TooComplex { raw: text, joined })
    } else {
        Ok(joined)
    }
}

/// Whether `text` holds a `#` or a `\⏎`, without which [`read_source`] has nothing to
/// say of it.
fn has_source_syntax(text: &str) -> bool {
    text.contains('#') || text.contains("\\\n")
}

/// A line read once for its continuations, as the hook reads it: joined, or as
/// written when it is too complex to join, which `joined` tells apart.
pub(crate) struct JoinedLine<'a> {
    pub(crate) text: Cow<'a, str>,
    pub(crate) joined: bool,
}

impl<'a> JoinedLine<'a> {
    pub(crate) fn of(text: &'a str) -> Self {
        match join_continuations(text) {
            Ok(joined) => Self {
                text: joined,
                joined: true,
            },
            Err(_) => Self {
                text: Cow::Borrowed(text),
                joined: false,
            },
        }
    }
}

/// What to read of a [`join_continuations`] answer: the line, or every reading of one
/// too complex to read.
pub(crate) fn every_reading<'a>(
    joined: &'a Result<Cow<'_, str>, TooComplex<'_>>,
) -> Vec<Cow<'a, str>> {
    match joined {
        Ok(line) => vec![Cow::Borrowed(line.as_ref())],
        Err(refused) => refused.readings().into(),
    }
}

/// `text` with one flat quote state's idea of what bash reads, and no comments: a
/// `\⏎` outside its single quotes goes, and a `#` that starts a word outside them
/// reads as a word byte. It is what a line too complex to read is also matched
/// against, and what its opt-outs are read from: it says nothing of what runs.
pub(crate) fn flat_reading(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let mut scan = QuoteScan::new(text).peekable();
    let mut word_start = true;
    while let Some(c) = scan.next() {
        // Nothing joins in a single quote or an ANSI-C one, whose `\` is escaped to
        // the scanner but is no continuation.
        let joins = c.byte == b'\\'
            && c.escaped
            && !c.in_single
            && scan
                .next_if(|n| n.byte == b'\n' && n.escaped && n.index == c.index + 1)
                .is_some();
        if joins {
            continue;
        }
        out.push(if c.byte == b'#' && c.is_bare() && word_start {
            b':'
        } else {
            c.byte
        });
        word_start = c.is_bare()
            && matches!(
                c.byte,
                b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'(' | b')' | b'<' | b'>'
            );
    }
    // Only ASCII bytes were removed or replaced, so `out` is as valid as `text`.
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// `text` with what the reader, on a line it cannot read to the end, took for comments
/// read as commands: their `#` and quotes become a word byte, so nothing in them opens
/// or hides what follows.
fn comments_as_code(text: &str) -> String {
    let mut code = text.to_string().into_bytes();
    let reading = read_source(text);
    for comment in reading
        .comments
        .into_iter()
        .chain(reading.doubtful_comments)
    {
        for byte in &mut code[comment] {
            if matches!(byte, b'#' | b'\'' | b'"') {
                *byte = b':';
            }
        }
    }
    // Only ASCII bytes were replaced, so `code` is as valid as `text`.
    String::from_utf8(code).unwrap_or_else(|_| text.to_string())
}

pub(super) fn apply_cuts<'a>(text: &'a str, cuts: &[Cut]) -> Cow<'a, str> {
    splice(
        text,
        cuts.iter()
            .map(|cut| (cut.range.clone(), cut.leaves_a_blank)),
    )
}

/// A line [`join_continuations`] refused: what bash runs is not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TooComplex<'a> {
    raw: &'a str,
    joined: Cow<'a, str>,
}

impl TooComplex<'_> {
    /// What a deny rule reads of the line, since no one reading can be trusted: as far
    /// as the reader got, joined, then that with its comments read as commands, then
    /// [`flat_reading`], off the text as written. They can tell that the line names a
    /// command, never that it names no other.
    pub(crate) fn readings(&self) -> [Cow<'_, str>; 3] {
        [
            Cow::Borrowed(self.joined.as_ref()),
            Cow::Owned(comments_as_code(&self.joined)),
            Cow::Owned(flat_reading(self.raw)),
        ]
    }
}

/// The tokens of `input`, every one a slice of it: words (`Arg`), operators,
/// pipes, redirects, shellisms, the `Sep` runs between words, each unquoted
/// `Newline` and each `Comment`.
pub fn tokenize(input: &str) -> Vec<Token<'_>> {
    lex(input, 0, read_comments(input).comments)
}

fn lex(input: &str, base: usize, comments: Vec<std::ops::Range<usize>>) -> Vec<Token<'_>> {
    let mut lexer = Lexer {
        input,
        base,
        comments: comments.into_iter().peekable(),
        tokens: Vec::new(),
        word_start: None,
        scan: QuoteScan::new(input).peekable(),
    };
    lexer.run();
    lexer.tokens
}

struct Lexer<'a> {
    input: &'a str,
    /// Added to every offset pushed.
    base: usize,
    /// The comments still ahead.
    comments: Peekable<std::vec::IntoIter<std::ops::Range<usize>>>,
    tokens: Vec<Token<'a>>,
    /// Where the word being read began, if one is.
    word_start: Option<usize>,
    scan: Peekable<QuoteScan<'a>>,
}

impl<'a> Lexer<'a> {
    fn run(&mut self) {
        while let Some(c) = self.scan.next() {
            let i = c.index;
            if let Some(comment) = self.comments.next_if(|comment| comment.start == i) {
                self.flush(i);
                self.push(TokenKind::Comment, i, comment.end);
                self.scan = QuoteScan::starting_at(self.input, comment.end).peekable();
                continue;
            }
            // Quoted and escaped bytes are text, and so is the quote opening a
            // span: none of them ends or starts anything.
            if !c.is_bare() || c.byte == b'\'' || c.byte == b'"' {
                self.word_start.get_or_insert(i);
                continue;
            }
            match c.byte {
                b'$' => {
                    self.flush(i);
                    if self.next_is(is_name_start) {
                        let end = self.take_while(i + 1, is_name_byte);
                        self.push(TokenKind::Arg, i, end);
                    } else {
                        self.push(TokenKind::Shellism, i, i + 1);
                    }
                }
                b'*' | b'?' | b'`' | b'(' | b')' | b'{' | b'}' | b'!' => {
                    self.flush(i);
                    self.push(TokenKind::Shellism, i, i + 1);
                }
                b'|' => {
                    self.flush(i);
                    if self.eat(b'|') {
                        self.push(TokenKind::Operator, i, i + 2);
                    } else if self.eat(b'&') {
                        self.push(TokenKind::Pipe(PipeKind::StdoutAndStderr), i, i + 2);
                    } else {
                        self.push(TokenKind::Pipe(PipeKind::Stdout), i, i + 1);
                    }
                }
                b';' => {
                    self.flush(i);
                    // `;;`, `;&` and `;;&` are single `case` terminators. Split
                    // apart, the second half reads as an empty command, and the
                    // rewrite emits `; ;` or `; &` in its place — a syntax error,
                    // or a background job where a fall-through was written.
                    let mut end = i + 1;
                    if self.eat(b';') {
                        end += 1;
                    }
                    if self.eat(b'&') {
                        end += 1;
                    }
                    self.push(TokenKind::Operator, i, end);
                }
                b'&' => {
                    self.flush(i);
                    if self.eat(b'&') {
                        self.push(TokenKind::Operator, i, i + 2);
                    } else if self.eat(b'>') {
                        let end = if self.eat(b'>') { i + 3 } else { i + 2 };
                        self.push(TokenKind::Redirect, i, end);
                    } else {
                        self.push(TokenKind::Shellism, i, i + 1);
                    }
                }
                b'>' => {
                    let start = self.fd_prefix_start(i);
                    let mut end = i + 1;
                    if self.eat(b'>') {
                        end += 1;
                    }
                    if self.eat(b'&') {
                        end = self.take_while(end + 1, |b| b.is_ascii_digit() || b == b'-');
                    }
                    self.push(TokenKind::Redirect, start, end);
                }
                b'<' => {
                    // A leading fd number belongs to the redirect, as in the `>`
                    // arm: left as its own word it reads as command text, and the
                    // redirect behind it then looks like a trailing one.
                    let start = self.fd_prefix_start(i);
                    let mut end = i + 1;
                    if self.eat(b'<') {
                        end += 1;
                    } else if self.eat(b'&') {
                        // `<&N` is one redirection operator, as `>&N` is in the
                        // `>` arm: split apart, its `&` reads as a background
                        // operator and its `N` as a command.
                        end = self.take_while(end + 1, |b| b.is_ascii_digit() || b == b'-');
                    }
                    self.push(TokenKind::Redirect, start, end);
                }
                b'\n' => {
                    self.flush(i);
                    self.push(TokenKind::Newline, i, i + 1);
                }
                b' ' | b'\t' => {
                    self.flush(i);
                    let end = self.take_while(i + 1, |b| b == b' ' || b == b'\t');
                    self.push(TokenKind::Sep, i, end);
                }
                _ => {
                    self.word_start.get_or_insert(i);
                }
            }
        }
        self.flush(self.input.len());
    }

    fn push(&mut self, kind: TokenKind, start: usize, end: usize) {
        self.tokens.push(Token {
            kind,
            value: &self.input[start..end],
            offset: self.base + start,
        });
    }

    /// Ends the word being read, if any, at `at`.
    fn flush(&mut self, at: usize) {
        if let Some(start) = self.word_start.take() {
            self.push(TokenKind::Arg, start, at);
        }
    }

    /// Where a redirect operator at `at` starts: at the word before it when
    /// that word is all digits (`2>`), else at the operator itself.
    fn fd_prefix_start(&mut self, at: usize) -> usize {
        match self.word_start {
            Some(start)
                if self.input.as_bytes()[start..at]
                    .iter()
                    .all(u8::is_ascii_digit) =>
            {
                self.word_start = None;
                start
            }
            _ => {
                self.flush(at);
                at
            }
        }
    }

    fn next_is(&mut self, accept: impl Fn(u8) -> bool) -> bool {
        self.scan
            .peek()
            .is_some_and(|c| c.is_bare() && accept(c.byte))
    }

    /// Consumes the next byte if it is a bare `b`.
    fn eat(&mut self, b: u8) -> bool {
        let found = self.next_is(|n| n == b);
        if found {
            self.scan.next();
        }
        found
    }

    /// Consumes bare bytes `accept` takes, and returns the offset past them,
    /// `from` when there are none.
    fn take_while(&mut self, from: usize, accept: impl Fn(u8) -> bool) -> usize {
        let mut end = from;
        while self.next_is(&accept) {
            if let Some(c) = self.scan.next() {
                end = c.index + 1;
            }
        }
        end
    }
}

/// Which grammar a command string is written in.
///
/// RTK lexes a host's command string as bash — that is the tool the agent
/// called, and [`is_ifs`], [`QuoteScan`] and [`TokenKind::Newline`] all model
/// bash. The strings that are known to be something else are the scripts
/// inside a quoted `<shell> -c '…'` wrapper, whose shell the wrapper itself
/// names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShellDialect {
    Posix,
    /// Bash-compatible for everything RTK reads except the pair `&` opens:
    /// `&|` and `&!` both background-and-disown in zsh, and this lexer reads
    /// them as two tokens.
    Zsh,
    Fish,
}

/// True for constructs the permission gate can't decompose, so they must never
/// be auto-allowed: command/process substitution, quoting the lexer reads
/// differently from bash, a heredoc or herestring whatever its delimiter, or a
/// real file-target redirect (fd-dup like `2>&1` and `/dev/null` are exempt).
/// Separators and subshells are handled by [`split_for_permissions`], not
/// flagged here.
pub fn contains_unattestable_construct(cmd: &str) -> bool {
    contains_unattestable_construct_in(cmd, ShellDialect::Posix)
}

/// [`contains_unattestable_construct`] on the line as the gate reads it,
/// continuations joined: bash makes `$\⏎(` a substitution, and the rewrite emits
/// it as one. A line it refuses to join is unattestable too.
pub(crate) fn line_is_unattestable(cmd: &str) -> bool {
    join_continuations(cmd).map_or(true, |line| contains_unattestable_construct(&line))
}

/// [`contains_unattestable_construct`] for a string whose dialect is known.
///
/// In fish, two more shapes carry meaning this lexer does not model: `(cmd)` is
/// command substitution rather than a subshell, and `and`, `or`, `end` and
/// friends are control flow rather than command names. Both are refused — but
/// only where the wrapper says the script is fish. Refusing them in bash would
/// drop the rewrite for every ordinary `(cd dir && cmd)` and every line that
/// merely contains an `if … fi` block.
pub(crate) fn contains_unattestable_construct_in(cmd: &str, dialect: ShellDialect) -> bool {
    // What reads as code past a `#` that may be a comment is not evidence.
    let Some(code) = placed_code_in(cmd, dialect) else {
        return true;
    };
    let cmd = code.as_ref();
    if contains_substitution(cmd) {
        return true;
    }
    // `&|` and `&!` are one operator to the shell that names itself. This
    // lexer reads them as a background `&` plus a pipe or a negation, and the
    // rewrite re-emits the two spaced — `cmd & | …`, `cmd & ! …` — which zsh
    // refuses to parse or silently turns into a different command. Bash has
    // neither operator (`a &| b` is a syntax error spaced or not), so the
    // Posix dialect keeps the rewrite it has always had.
    let tokens = tokenize(cmd);
    if dialect != ShellDialect::Posix && disown_pair(&tokens) {
        return true;
    }
    // Fish's own syntax: bare `(…)` substitution anywhere, or a control keyword at a
    // command boundary. Each unquoted newline is a token of its own, so a fish keyword
    // opening a line of a multi-line script is at command position.
    if dialect == ShellDialect::Fish {
        let reading = super::fish::read(&tokens);
        if reading.substitution || reading.control {
            return true;
        }
    }
    tokens
        .iter()
        .enumerate()
        .any(|(i, tok)| tok.kind == TokenKind::Redirect && redirect_has_file_target(&tokens, i))
}

/// True for the pair `&` opens when the next token is glued to it: `&|` in
/// fish and zsh, `&!` in zsh. Each is one operator to the shell that named
/// itself and two tokens to this lexer, so a rewrite that re-emits them
/// spaced hands that shell something it reads differently.
///
/// Every path that hands a rewritten script back to such a shell has to refuse
/// it: `shell_wrapper`'s `zsh -c`/`fish -c` cases and `fish_script`'s wrap.
pub(crate) fn opens_disown_pair(cmd: &str) -> bool {
    disown_pair(&tokenize(cmd))
}

fn disown_pair(tokens: &[Token<'_>]) -> bool {
    // Byte just past a `&` token, so the pair is spotted by adjacency.
    let mut ampersand_end = None;
    for token in tokens {
        let glued = ampersand_end == Some(token.offset);
        let pairs = match &token.kind {
            TokenKind::Pipe(_) => true,
            TokenKind::Shellism => token.value == "!",
            TokenKind::Arg => token.value.starts_with('!'),
            _ => false,
        };
        if glued && pairs {
            return true;
        }
        ampersand_end = match &token.kind {
            TokenKind::Shellism if token.value == "&" => Some(token.end()),
            _ => None,
        };
    }
    false
}

/// Quote-aware: bash runs backtick/`$(...)` unquoted and inside double quotes,
/// but treats single-quoted text literally; `<(`/`>(` is unquoted-only.
fn contains_substitution(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    QuoteScan::new(cmd).significant().any(|c| {
        let opens_paren = bytes.get(c.index + 1) == Some(&b'(');
        match c.byte {
            b'`' => !c.in_single,
            b'$' => !c.in_single && opens_paren,
            b'<' | b'>' => !c.in_single && !c.in_double && opens_paren,
            _ => false,
        }
    })
}

/// Whether the redirect token `value` opens a heredoc or a herestring. The operator
/// arrives as `<<` with any fd digits folded in front (`3<<`); the `-` of `<<-` stays
/// in the next word, and a herestring `<<<` arrives as `<<` then `<`.
pub(crate) fn is_heredoc_operator(value: &str) -> bool {
    value
        .trim_start_matches(|ch: char| ch.is_ascii_digit())
        .starts_with("<<")
}

// A redirect that takes a word names a file unless that word is `/dev/null`;
// a bare `>&` before a word is `>word 2>&1` — a file target too. A heredoc or
// herestring also returns true, whatever its delimiter: its body is inline
// data that no caller can attest.
pub(crate) fn redirect_has_file_target(tokens: &[Token<'_>], i: usize) -> bool {
    let value = tokens[i].value;
    // Its operand is a delimiter, so a delimiter spelled `/dev/null` must not
    // reach the exemption below.
    if is_heredoc_operator(value) {
        return true;
    }
    if !redirect_takes_a_word(value) {
        return false;
    }
    match tokens[i + 1..].iter().find(|t| !t.is_blank()) {
        Some(next) if next.kind == TokenKind::Arg => next.value != "/dev/null",
        _ => true,
    }
}

/// How a policy treats redirect tokens.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedirectPolicy {
    /// The command is what matters, not its plumbing: a redirect before any
    /// command text is stepped over, and one after it ends the segment.
    Excise,
    /// A redirect before any command text is stepped over, and one after it
    /// stays in the segment: a shell wrapper's quoted script is read up to the
    /// end of its words, plumbing included, as the rewrite reads it.
    SkipLeading,
}

/// What a segment keeps. Every policy ends a segment at the same places: the
/// permission gate's, which must be the most conservative ones, since a
/// segment it never sees is a command its rules never check.
#[derive(Clone, Copy)]
pub(crate) struct Policy {
    redirects: RedirectPolicy,
}

impl Policy {
    /// The permission gate: breaks on everything a command could hide behind.
    pub(crate) const PERMISSIONS: Self = Self {
        redirects: RedirectPolicy::Excise,
    };

    /// The permission gate's look for a quoted shell wrapper: its boundaries,
    /// without cutting a segment at a trailing redirect, so the wrapper's
    /// script is the text the rewrite reads.
    pub(crate) const WRAPPERS: Self = Self {
        redirects: RedirectPolicy::SkipLeading,
    };
}

/// One command's text within a compound command, with the byte range it came
/// from so a caller can splice around it rather than rebuild it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Segment<'a> {
    pub(crate) text: &'a str,
    pub(crate) start: usize,
    pub(crate) end: usize,
    /// Whether a `|` follows this command, so what it writes goes to another
    /// command instead of to the person. Its output is produced in full and
    /// then consumed, which is why filtering it can save tokens that never
    /// reach anyone.
    pub(crate) feeds_pipe: bool,
}

fn push_segment<'a>(
    out: &mut Vec<Segment<'a>>,
    input: &'a str,
    start: usize,
    end: usize,
    feeds_pipe: bool,
) {
    let raw = &input[start..end];
    let text = trim_ifs(raw);
    if text.is_empty() {
        return;
    }
    let lead = raw.len() - trim_ifs_start(raw).len();
    out.push(Segment {
        text,
        start: start + lead,
        end: start + lead + text.len(),
        feeds_pipe,
    });
}

/// Whether the `(` at `offset` opens a substitution rather than a subshell.
///
/// `$( )` captures a command's output as text the outer command is built from;
/// `<( )` and `>( )` hand it over as a file the outer command reads or writes.
/// In all three the inner command serves the outer one, so none of them is a
/// place to end a command or to filter output somebody else is about to parse.
pub(crate) fn opens_substitution(input: &str, offset: usize) -> bool {
    matches!(input[..offset].chars().next_back(), Some('$' | '<' | '>'))
}

/// Where the `)` stands when the `(` at `tokens[i]` is the empty pair of
/// `name()`, which names a function: the word before it runs nothing, so it is no
/// command to report or rewrite, and `rtk name()` is a syntax error. The body is
/// read as usual.
pub(crate) fn function_definition_closer(tokens: &[Token<'_>], i: usize) -> Option<usize> {
    let opens = tokens.get(i)?;
    if opens.kind != TokenKind::Shellism || opens.value != "(" {
        return None;
    }
    let named = tokens[..i].iter().rev().find(|tok| !tok.is_blank())?.kind == TokenKind::Arg;
    let closer = i + 1 + tokens[i + 1..].iter().position(|tok| !tok.is_blank())?;
    let closes = tokens[closer].kind == TokenKind::Shellism && tokens[closer].value == ")";
    (named && closes).then_some(closer)
}

/// Where a `case` is, between `case` and its `esac`.
///
/// Only `AwaitingPattern` changes how a token reads: there, `(` is the
/// optional opening bracket of a pattern rather than a subshell.
#[derive(PartialEq)]
enum CaseState {
    /// After `case`, before its `in`.
    AwaitingIn,
    /// A pattern starts here — after `in`, and after each arm terminator.
    AwaitingPattern,
    /// Inside an arm's commands, after the `)` that ended its pattern.
    InBody,
}

/// Follows `case … in pattern) … ;; … esac` so a pattern's optional opening
/// bracket is not read as a subshell.
///
/// [`segment`] consults this, because that bracket is the one place a `(` does
/// not start a command there. It reads no more of a `case`: any `esac` closes
/// it, and the words of a pattern are segment text like a command's. The
/// rewrite reads the whole grammar with [`read_grammar`].
#[derive(Default)]
struct CaseTracker(Vec<CaseState>);

impl CaseTracker {
    /// Whether a pattern starts here, so a `(` belongs to it.
    fn in_pattern(&self) -> bool {
        self.0.last() == Some(&CaseState::AwaitingPattern)
    }

    /// Reads one token. `case` is the keyword only in command position, so
    /// that the `case` in `echo case` stays an ordinary word.
    fn observe(&mut self, tok: &Token<'_>, at_command_position: bool) {
        match (&tok.kind, tok.value) {
            (TokenKind::Arg, _) => match reserved_word(tok.value).map(|w| w.word) {
                Some(Reserved::Case) if at_command_position => {
                    self.0.push(CaseState::AwaitingIn);
                }
                Some(Reserved::Esac) => {
                    self.0.pop();
                }
                Some(Reserved::In) => {
                    self.advance(CaseState::AwaitingIn, CaseState::AwaitingPattern);
                }
                _ => {}
            },
            (TokenKind::Shellism, ")") => {
                self.advance(CaseState::AwaitingPattern, CaseState::InBody);
            }
            (TokenKind::Operator, ";;" | ";&" | ";;&") => {
                self.advance(CaseState::InBody, CaseState::AwaitingPattern);
            }
            _ => {}
        }
    }

    /// Moves the innermost `case` from `from` to `to`, leaving any other be.
    ///
    /// Only the innermost one advances, which is what keeps the `in` of a
    /// `for f in …` written inside an arm from being read as that arm's own.
    fn advance(&mut self, from: CaseState, to: CaseState) {
        if let Some(top) = self.0.last_mut()
            && *top == from
        {
            *top = to;
        }
    }
}

/// How bash reads a token: as part of a command list, of a `case` pattern, of
/// a `[[ ]]` expression, or as text of one word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reading {
    /// Command text, and the operators and brackets around commands.
    Commands,
    /// A `case` pattern list, from its optional `(` to the `)` that ends it.
    /// Nothing there runs: `|` separates alternatives, and `(` opens nothing.
    Pattern,
    /// A `[[ ]]` expression, from the word after `[[` to its `]]`, or an
    /// arithmetic command, from its `((` to its `))`. `&&`, `||`, `(`, `)`,
    /// `;`, `<` and a regex's `|` there belong to the expression.
    Expression,
    /// Text of one word in a command list, from the bracket that opens it to
    /// the one that closes it: an extglob group (`!(…)`, `?(…)`, `*(…)`,
    /// `@(…)`, `+(…)`), an array literal (`a=(…)`) or a parameter expansion
    /// (`${…}`). Its blanks separate no words, and its operators and brackets
    /// end nothing: `a=(x y)` and `@(a|b c)` are one word each. In a `case`
    /// pattern or a `[[ ]]` expression, word text reads as `Pattern` or
    /// `Expression`, and ends nothing there either.
    WordText,
}

/// Where a `case` is, for [`read_grammar`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseAt {
    /// After `case`: the next word is the subject.
    Subject,
    /// After the subject, until `in`.
    In,
    /// A pattern list, after `in` or an arm terminator. `started` once a word
    /// of it is read; `depth` counts the brackets opened inside it.
    Pattern { started: bool, depth: usize },
    /// An arm's command list, after the `)` that ended its pattern.
    Body,
}

/// How bash reads a `((` where a command starts, as its `parse_dparen` does.
enum DoubleParen {
    /// An arithmetic command: the `)` that closes the second `(` is followed
    /// at once by another, and the command ends at that one, `tokens[last]`.
    Arithmetic { last: usize },
    /// Two subshells, one inside the other: the `)` that closes the second
    /// `(` is not followed at once by another, as in `((ls) )`.
    Subshells,
    /// No `)` closes the second `(`: a syntax error.
    Unterminated,
}

#[cfg(test)]
thread_local! {
    /// How many tokens [`is_paren`] has looked at on this thread: the work
    /// spent matching brackets, which a test bounds by the length of the line.
    static PAREN_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether `tokens[j]` is the bracket `paren`.
fn is_paren(tokens: &[Token<'_>], j: usize, paren: &str) -> bool {
    #[cfg(test)]
    PAREN_CHECKS.with(|checks| checks.set(checks.get() + 1));
    tokens
        .get(j)
        .is_some_and(|t| t.kind == TokenKind::Shellism && t.value == paren)
}

/// Where each `(` of a line is closed: at the first `)` after it that no `(`
/// between them takes. Matched in one pass over the line, the first time a
/// `((` asks, so that a line of many `((` is read in linear time.
#[derive(Default)]
struct ParenCloses(OnceCell<Vec<Option<usize>>>);

impl ParenCloses {
    /// The position of the `)` that closes the `(` at `tokens[open]`, if one
    /// does.
    fn close_of(&self, tokens: &[Token<'_>], open: usize) -> Option<usize> {
        let closes = self.0.get_or_init(|| {
            let mut closes = vec![None; tokens.len()];
            let mut opens = Vec::new();
            for j in 0..tokens.len() {
                if is_paren(tokens, j, "(") {
                    opens.push(j);
                } else if is_paren(tokens, j, ")")
                    && let Some(at) = opens.pop()
                {
                    closes[at] = Some(j);
                }
            }
            closes
        });
        closes.get(open).copied().flatten()
    }

    /// How bash reads `tokens[i]` and `tokens[i + 1]` when both are a `(`,
    /// which bash reads as `((` only with nothing between them; `None`
    /// otherwise.
    fn double_paren(&self, tokens: &[Token<'_>], i: usize) -> Option<DoubleParen> {
        if !is_paren(tokens, i, "(") || !is_paren(tokens, i + 1, "(") {
            return None;
        }
        Some(match self.close_of(tokens, i + 1) {
            Some(j) if is_paren(tokens, j + 1, ")") => DoubleParen::Arithmetic { last: j + 1 },
            Some(_) => DoubleParen::Subshells,
            None => DoubleParen::Unterminated,
        })
    }
}

/// Whether `tok` ends a word on the side it sits: it is missing (an end of
/// the line), a blank, an operator, a pipe, a redirect, `&`, `(` or `)`.
fn delimits_word(tok: Option<&Token<'_>>) -> bool {
    tok.is_none_or(|t| match t.kind {
        TokenKind::Arg => false,
        TokenKind::Shellism => matches!(t.value, "&" | "(" | ")"),
        _ => true,
    })
}

/// Whether `tokens[i]` is a whole word: a blank, an operator, a pipe, a
/// redirect, `&`, `(`, `)` or an end of the line on either side. Bash reads a
/// reserved word only then, so `esac*` is an ordinary word.
fn is_whole_word(tokens: &[Token<'_>], i: usize) -> bool {
    delimits_word(i.checked_sub(1).and_then(|p| tokens.get(p))) && delimits_word(tokens.get(i + 1))
}

/// Whether `tokens[i]` is part of the word the token before it is part of:
/// glued to it, and neither a blank, an operator, a pipe, a redirect, `&`
/// nor a bracket, unless the bracket opens word text (`a@(b)`).
fn continues_word(tokens: &[Token<'_>], i: usize) -> bool {
    i.checked_sub(1)
        .and_then(|p| tokens.get(p))
        .is_some_and(|prev| !prev.is_blank())
        && (!delimits_word(tokens.get(i)) || opens_word_text(tokens, i).is_some())
}

/// A bracket that opened word text ([`Reading::WordText`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextBracket {
    /// The `(` of an extglob group or of an array literal. Brackets nest in
    /// it, and the `)` that no bracket inside it takes closes it.
    Paren,
    /// The `{` of a `${ }`. The first `}` that no `${` inside it takes closes
    /// it, as bash's `parse_matched_pair` reads it: `${x-{a}b}` ends after
    /// `{a}`, and a `(` or `)` in it is text.
    Brace,
}

/// The word text `tokens[i]` opens, if it opens one:
/// - a `(` right after a bare `!`, `@`, `*`, `?` or `+` in a word opens an
///   extglob group, glued to the word or starting it (`git !(ls)`,
///   `x@(a|b)`). Bash reads it as one word with `extglob` on; with it off,
///   the line is a syntax error, and the rewrite leaves its text as written;
/// - a `(` right after a word `NAME=` or `NAME+=` opens an array literal;
/// - a `{` right after a bare `$` opens a parameter expansion.
///
/// A `(` after `$`, `<` or `>` opens a substitution, which is no word text.
/// Nor does a `(` where a command starts, which opens a subshell.
fn opens_word_text(tokens: &[Token<'_>], i: usize) -> Option<TextBracket> {
    let tok = &tokens[i];
    let prev = tokens.get(i.checked_sub(1)?)?;
    if tok.kind != TokenKind::Shellism || prev.is_blank() {
        return None;
    }
    match tok.value {
        // `$$` is a variable, so the `{` after it opens nothing.
        "{" => {
            let dollars = tokens[..i]
                .iter()
                .rev()
                .take_while(|tok| tok.kind == TokenKind::Shellism && tok.value == "$")
                .count();
            (dollars % 2 == 1).then_some(TextBracket::Brace)
        }
        // Glued to a word it runs nothing of its own: `a[(b)]`, `x=(a b)`, `@(a|b)`.
        // Only `name()` goes on to a command, and `in(a)` opens a `case` pattern.
        "(" => (ends_with_extglob_operator(prev)
            || names_array(tokens, i - 1)
            || (prev.kind == TokenKind::Arg
                && prev.value != "in"
                && function_definition_closer(tokens, i).is_none()))
        .then_some(TextBracket::Paren),
        _ => None,
    }
}

/// Whether `tok`'s last byte is a bare `!`, `@`, `*`, `?` or `+`, the byte
/// before an extglob group's `(`.
fn ends_with_extglob_operator(tok: &Token<'_>) -> bool {
    matches!(tok.kind, TokenKind::Arg | TokenKind::Shellism)
        && QuoteScan::new(tok.value)
            .last()
            .is_some_and(|c| c.is_bare() && b"!@*?+".contains(&c.byte))
}

/// Whether `tokens[i]` is a whole word `NAME=` or `NAME+=`, the word before
/// an array literal's `(`.
fn names_array(tokens: &[Token<'_>], i: usize) -> bool {
    let tok = &tokens[i];
    tok.kind == TokenKind::Arg
        && delimits_word(i.checked_sub(1).and_then(|p| tokens.get(p)))
        && assignment_value(tok.value) == Some("")
}

/// How bash reads each of `tokens`, lexed from `input`.
///
/// It follows bash's grammar:
/// - a word is reserved only whole, and where a command or a reserved word
///   starts. A command starts at the start, after an operator, a pipe, `&`
///   or a subshell's `(`, after a reserved word a command follows, and where
///   an arm's commands start. A reserved word, and no command, starts after a
///   compound command's last word (`fi`, `done`, `esac`, `}`, `]]`, a
///   subshell's `)`, an arithmetic command's `))`), after the name that
///   follows `for`, `select`, `function` or `coproc`, and after a function's
///   `name ( )`: `if (true) then`, `for x do`, `coproc NAME {`;
/// - `time` is reserved only where a pipeline starts: after `|`, `|&` or
///   `coproc` it is a program, so `ls | time [[ -f a || ls ]]` runs `time`
///   and then `ls ]]`;
/// - word text is one word's, never a command: an extglob group, an array
///   literal and a `${ }`, each from its opening bracket to the one that
///   closes it ([`Reading::WordText`]), in a command, a `case` pattern or a
///   `[[ ]]` expression alike, where its tokens take the pattern's or the
///   expression's reading. A `(` after any other word is a function's
///   (`name ( )`), and one where a command starts opens a subshell;
/// - inside `[[ … ]]` nothing is a command: the expression runs to the first
///   `]]` outside the brackets and the word text opened in it, or to the end
///   of the line;
/// - a `((` where a reserved word starts, or right after `for`, opens an
///   arithmetic command when the `)` that closes its second `(` is followed
///   at once by another: all of it up to that `))` is an expression.
///   Otherwise `((` there is two subshells, one inside the other, and a `((`
///   with no such `)`, or one after `for` that is not arithmetic, is a
///   syntax error, read as an expression to the end of the line;
/// - after `time`, its options `-p` and `--` leave the next word where a
///   command starts;
/// - a `case` pattern is never a command: after `in`, and after each `;;`,
///   `;&` and `;;&`, the words up to the first `)` outside a bracket and
///   outside word text are a pattern list, and the arm's commands start
///   after that `)`;
/// - `esac` closes the `case` only where a pattern or a reserved word
///   would start, so the `esac` of `echo esac` is an argument;
/// - `$( )`, `<( )` and `>( )` hold a command list of their own, read by
///   these rules up to the `)` that ends it, which is not a `)` that a `case`
///   pattern or a subshell inside it takes; `$(( … ))` is an arithmetic
///   expansion, read up to its `))`. A substitution is text of the word it
///   sits in, so each of its tokens takes the reading around it.
///
/// A `Newline` separates words like a `Sep`: the rewrite hands this one line,
/// in which a newline only follows an operator that joins two lines.
pub(crate) fn read_grammar(input: &str, tokens: &[Token<'_>]) -> Vec<Reading> {
    GrammarReader::new().read_all(input, tokens)
}

/// [`read_grammar`]'s reading of a line, with its compound commands whose
/// parts are command lists.
pub(crate) struct Nesting {
    /// How bash reads each token, as [`read_grammar`] says.
    pub(crate) readings: Vec<Reading>,
    /// The compound commands whose parts are command lists and that a
    /// reserved word closes ([`ReservedWord::opens_command_lists`]), and the
    /// subshells that are a coprocess's body, in the line's own list: first
    /// those whose closing word the line holds but not their opening one, in
    /// order, then those it opens and closes, then those it opens and leaves
    /// open, innermost last.
    pub(crate) compounds: Vec<CompoundSpan>,
}

/// One compound command of a [`Nesting`], as token positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompoundSpan {
    /// Its opening reserved word or `(`; `None` when the line starts inside
    /// it.
    pub(crate) open: Option<usize>,
    /// Its closing reserved word or `)`; `None` when the line ends inside it.
    pub(crate) close: Option<usize>,
    /// Whether the compound is a pipeline's stage on this line: a pipe comes
    /// right before its opening word, or right after its closing word and
    /// the redirections that follow it, or it is a coprocess's body, right
    /// after `coproc` or `coproc NAME`, whose input and output are pipes.
    pub(crate) piped: bool,
}

/// Reads `tokens`, lexed from `input`, as [`read_grammar`] does, and finds
/// the compound commands whose parts are command lists ([`Nesting`]).
pub(crate) fn read_nesting(input: &str, tokens: &[Token<'_>]) -> Nesting {
    let mut reader = GrammarReader::new();
    let readings = reader.read_all(input, tokens);
    let Some(line) = reader.frames.first() else {
        return Nesting {
            readings,
            compounds: Vec::new(),
        };
    };
    // Looking back from a compound's opening word, the reserved words that
    // prefix its pipeline and their options (`time -p --`) stand between it
    // and the operator before that pipeline.
    let piped_before = |open: usize| {
        tokens[..open]
            .iter()
            .enumerate()
            .rev()
            .find(|&(j, tok)| !tok.is_blank() && line.prefix_words.binary_search(&j).is_err())
            .is_some_and(|(j, tok)| {
                matches!(tok.kind, TokenKind::Pipe(_)) && readings[j] == Reading::Commands
            })
    };
    let piped_after = |close: usize| {
        let mut j = close + 1;
        let skip_blanks = |j: &mut usize| {
            while tokens.get(*j).is_some_and(Token::is_blank) {
                *j += 1;
            }
        };
        skip_blanks(&mut j);
        while tokens
            .get(j)
            .is_some_and(|tok| tok.kind == TokenKind::Redirect)
        {
            let takes_a_word = redirect_takes_a_word(tokens[j].value);
            j += 1;
            skip_blanks(&mut j);
            if takes_a_word {
                // The target is one word: a `&`, `(` or `)` glued to it
                // where commands are read ends it.
                while tokens.get(j).is_some_and(|tok| match tok.kind {
                    TokenKind::Arg => true,
                    TokenKind::Shellism => {
                        readings[j] != Reading::Commands || !matches!(tok.value, "&" | "(" | ")")
                    }
                    _ => false,
                }) {
                    j += 1;
                }
                skip_blanks(&mut j);
            }
        }
        tokens.get(j).is_some_and(|tok| {
            matches!(tok.kind, TokenKind::Pipe(_)) && readings[j] == Reading::Commands
        })
    };
    // A subshell that is a coprocess's body and that the line leaves open
    // stands among the compounds left open, innermost last.
    let mut left_open = line.opens.clone();
    left_open.extend(line.parens.iter().filter_map(|paren| match *paren {
        Paren::Subshell { coproc } => coproc,
        Paren::AfterWord => None,
    }));
    left_open.sort_unstable();
    let compounds = line
        .strays
        .iter()
        .map(|&close| (None, Some(close)))
        .chain(
            line.closed
                .iter()
                .map(|&(open, close)| (Some(open), Some(close))),
        )
        .chain(left_open.iter().map(|&open| (Some(open), None)))
        .map(|(open, close)| CompoundSpan {
            open,
            close,
            piped: open.is_some_and(|open| {
                piped_before(open) || line.coproc_bodies.binary_search(&open).is_ok()
            }) || close.is_some_and(piped_after),
        })
        .collect();
    Nesting {
        readings,
        compounds,
    }
}

/// Whether the redirection `op` takes the word after it as its target: every
/// one does but a descriptor duplicated or closed in the operator itself
/// (`>&2`, `2>&1`, `<&-`). `&>` and a bare `>&` take a word. The tokenizer
/// folds only digits or `-` into an operator after its `>&` or `<&`, so a `&`
/// that neither starts nor ends the operator always duplicates or closes one.
pub(crate) fn redirect_takes_a_word(op: &str) -> bool {
    !op.contains('&') || op.starts_with('&') || op.ends_with('&')
}

/// Whether bash reads the first of `tokens`, where a command starts, as grammar
/// rather than a command's name: a reserved word, or the `((` of an arithmetic
/// command, as [`read_grammar`] reads them. Either way no command of that name runs.
/// `pipeline` says a pipeline starts there: at the start of a list, after `;`, `&`,
/// `&&` or `||`, and after a reserved word a pipeline follows. At a stage after `|`
/// or `|&` none does, and `time` is the program `time`, as
/// [`ReservedWord::pipeline_follows`] says.
pub(crate) fn starts_with_grammar(tokens: &[Token<'_>], pipeline: bool) -> bool {
    let Some(i) = tokens.iter().position(|tok| !tok.is_blank()) else {
        return false;
    };
    let frame = Frame::new(None, None);
    reserved_at(frame.position, pipeline, tokens, i).is_some()
        || frame
            .arithmetic_at(tokens, i, After::Nothing, &ParenCloses::default())
            .is_some()
}

/// The reserved word `tokens[i]` is, where bash reads one: whole, and where
/// `position` lets a reserved word start. `pipeline` says whether a pipeline
/// may start there, and not only a command: `time` is reserved only then.
fn reserved_at(
    position: Position,
    pipeline: bool,
    tokens: &[Token<'_>],
    i: usize,
) -> Option<&'static ReservedWord> {
    if position == Position::Word || !is_whole_word(tokens, i) {
        return None;
    }
    reserved_word(tokens[i].value).filter(|word| pipeline || word.word != Reserved::Time)
}

/// The command lists [`read_grammar`] is inside: the line's, then one for
/// each substitution around the token, innermost last.
struct GrammarReader {
    frames: Vec<Frame>,
    closes: ParenCloses,
}

/// The state [`read_grammar`] carries from token to token through one
/// command list.
struct Frame {
    /// For a substitution's command list, the reading of the substitution in
    /// the line: every token of it takes that one. `None` for the line's.
    around: Option<Reading>,
    /// For an arithmetic expansion `$(( … ))`, its last token: nothing in it
    /// is read, and it ends there.
    expansion_last: Option<usize>,
    cases: Vec<CaseAt>,
    /// The brackets open inside the `[[ ]]` being read, if one is.
    test: Option<usize>,
    /// The last token of the arithmetic command being read, if one is: the
    /// second `)` of its `))`, or `usize::MAX` when it runs to the end of the
    /// line.
    arithmetic: Option<usize>,
    /// The brackets of the word text being read, innermost last.
    word_text: Vec<TextBracket>,
    /// The brackets open in the command list, innermost last.
    parens: Vec<Paren>,
    /// Where the next word stands.
    position: Position,
    /// Whether a pipeline may start at the next word, and not only a command:
    /// false after a pipe and after `coproc`.
    pipeline: bool,
    /// What the last token that is not a blank makes of the next one.
    after: After,
    /// The opening words of the compound commands whose parts are command
    /// lists ([`ReservedWord::opens_command_lists`]) open in the list, as
    /// token positions, innermost last.
    opens: Vec<usize>,
    /// Those the list closed, and the subshells that are a coprocess's body,
    /// as the positions of their opening and closing words or brackets, in
    /// the order they closed.
    closed: Vec<(usize, usize)>,
    /// The closing words of such compound commands the list did not open.
    strays: Vec<usize>,
    /// The tokens read as a reserved word that prefixes a pipeline or as one
    /// of its options (`time -p --`), in order.
    prefix_words: Vec<usize>,
    /// Where the words after a `coproc` stand, while one may still open its
    /// body.
    coproc: CoprocAt,
    /// The opening words or brackets of the compound commands and subshells
    /// that are a coprocess's body, right after `coproc` or `coproc NAME`,
    /// in order.
    coproc_bodies: Vec<usize>,
}

/// Where a word stands after `coproc`: its body is the command that
/// follows, or, behind a name, the compound command that follows.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CoprocAt {
    #[default]
    Outside,
    /// Right after `coproc`.
    Head,
    /// Right after `coproc NAME`.
    Name,
}

/// A `(` that [`read_grammar`] read in a command list.
enum Paren {
    /// One where a command or a reserved word starts: a subshell. `coproc`
    /// is its own position when it is a coprocess's body, right after
    /// `coproc` or `coproc NAME`.
    Subshell { coproc: Option<usize> },
    /// One after a word: a function's `name ( )`.
    AfterWord,
}

/// What the last token that is not a blank makes of the next one.
#[derive(Clone, Copy)]
enum After {
    Nothing,
    /// A `(`: a `)` right after it ends a function's name, `name ( )`.
    OpenParen,
    /// A reserved word that names what follows it (`for`, `select`,
    /// `function`, `coproc`): after the name stands a reserved word. `header`
    /// after `for`, where a `((` instead opens its arithmetic header.
    Name {
        header: bool,
    },
    /// A reserved word whose options follow, or an option of it: how many
    /// of the words after it bash reads as its options
    /// ([`ReservedWord::options_read`]).
    Options(usize),
}

impl GrammarReader {
    fn new() -> Self {
        GrammarReader {
            frames: vec![Frame::new(None, None)],
            closes: ParenCloses::default(),
        }
    }

    /// Reads every token of `tokens`, in order.
    fn read_all(&mut self, input: &str, tokens: &[Token<'_>]) -> Vec<Reading> {
        (0..tokens.len())
            .map(|i| self.read(input, tokens, i))
            .collect()
    }

    /// Reads `tokens[i]`.
    fn read(&mut self, input: &str, tokens: &[Token<'_>], i: usize) -> Reading {
        let Some(frame) = self.frames.last_mut() else {
            return Reading::Commands;
        };
        let tok = &tokens[i];
        let region = frame.region();
        let reading = frame.around.unwrap_or(frame.reading());
        if tok.is_blank() {
            return reading;
        }
        let after = std::mem::replace(&mut frame.after, After::Nothing);
        let pipeline = std::mem::replace(&mut frame.pipeline, true);
        if tok.kind == TokenKind::Shellism
            && tok.value == "("
            && opens_substitution(input, tok.offset)
        {
            // The substitution is text of a word: what follows it is no
            // command, and a pattern it starts has started. In a coprocess's
            // name, the body still follows the name.
            if frame.coproc != CoprocAt::Name {
                frame.position = Position::Word;
            }
            if let Some(CaseAt::Pattern { started, .. }) = frame.cases.last_mut() {
                *started = true;
            }
            // `$((` opens an arithmetic expansion when bash's `parse_dparen`
            // would read an arithmetic command there, and a command
            // substitution holding a subshell otherwise.
            let expansion_last = if input[..tok.offset].ends_with('$') {
                match self.closes.double_paren(tokens, i) {
                    Some(DoubleParen::Arithmetic { last }) => Some(last),
                    Some(DoubleParen::Unterminated) => Some(usize::MAX),
                    Some(DoubleParen::Subshells) | None => None,
                }
            } else {
                None
            };
            self.frames.push(Frame::new(Some(reading), expansion_last));
            return reading;
        }
        if let Some(last) = frame.expansion_last {
            if i >= last {
                self.frames.pop();
            }
            return reading;
        }
        if let Some(last) = frame.arithmetic {
            if i >= last {
                frame.arithmetic = None;
                frame.position = Position::ReservedWord;
            }
            return reading;
        }
        let ends_list = match region {
            Reading::WordText => {
                frame.read_word_text(tokens, i);
                false
            }
            Reading::Expression => {
                frame.read_expression(tokens, i);
                false
            }
            Reading::Pattern => {
                let read = frame.read_pattern(tokens, i);
                return frame.around.unwrap_or(read);
            }
            Reading::Commands => {
                if let Some(last) = frame.arithmetic_at(tokens, i, after, &self.closes) {
                    frame.arithmetic = Some(last);
                    frame.position = Position::Word;
                    return frame.around.unwrap_or(Reading::Expression);
                }
                let ends_list = frame.read_commands(input, tokens, i, after, pipeline);
                // The bracket that opens word text is part of it.
                if !frame.word_text.is_empty() {
                    return frame.around.unwrap_or(Reading::WordText);
                }
                ends_list
            }
        };
        if ends_list && self.frames.len() > 1 {
            self.frames.pop();
        }
        reading
    }
}

impl Frame {
    fn new(around: Option<Reading>, expansion_last: Option<usize>) -> Self {
        Frame {
            around,
            expansion_last,
            cases: Vec::new(),
            test: None,
            arithmetic: None,
            word_text: Vec::new(),
            parens: Vec::new(),
            position: Position::Command,
            pipeline: true,
            after: After::Nothing,
            opens: Vec::new(),
            closed: Vec::new(),
            strays: Vec::new(),
            prefix_words: Vec::new(),
            coproc: CoprocAt::Outside,
            coproc_bodies: Vec::new(),
        }
    }

    /// Records a compound command whose parts are command lists that `word`,
    /// at `tokens[i]`, opens or closes.
    fn count_compound(&mut self, word: &ReservedWord, i: usize) {
        if word.opens_command_lists() {
            self.opens.push(i);
        } else if word.closes_command_lists() {
            match self.opens.pop() {
                Some(open) => self.closed.push((open, i)),
                None => self.strays.push(i),
            }
        }
    }

    /// Which of the frame's readers takes its next token.
    fn region(&self) -> Reading {
        if self.word_text.is_empty() {
            self.list_region()
        } else {
            Reading::WordText
        }
    }

    /// How the frame's own grammar reads its next token. Word text inside a
    /// `case` pattern or a `[[ ]]` expression takes that reading, as a
    /// substitution's tokens take the reading around it.
    fn reading(&self) -> Reading {
        match self.list_region() {
            Reading::Commands if !self.word_text.is_empty() => Reading::WordText,
            around => around,
        }
    }

    /// What the frame reads outside word text: an expression, a pattern or
    /// commands.
    fn list_region(&self) -> Reading {
        if self.test.is_some() || self.arithmetic.is_some() {
            Reading::Expression
        } else if matches!(self.cases.last(), Some(CaseAt::Pattern { .. })) {
            Reading::Pattern
        } else {
            Reading::Commands
        }
    }

    /// The last token of the arithmetic command a `((` at `tokens[i]` opens,
    /// if it opens one here.
    fn arithmetic_at(
        &self,
        tokens: &[Token<'_>],
        i: usize,
        after: After,
        closes: &ParenCloses,
    ) -> Option<usize> {
        let header = matches!(after, After::Name { header: true });
        if self.position == Position::Word && !header {
            return None;
        }
        match closes.double_paren(tokens, i)? {
            DoubleParen::Subshells if !header => None,
            DoubleParen::Arithmetic { last } => Some(last),
            DoubleParen::Subshells | DoubleParen::Unterminated => Some(usize::MAX),
        }
    }

    fn read_word_text(&mut self, tokens: &[Token<'_>], i: usize) {
        let tok = &tokens[i];
        if tok.kind != TokenKind::Shellism {
            return;
        }
        match (self.word_text.last(), tok.value) {
            (_, "{") if opens_word_text(tokens, i) == Some(TextBracket::Brace) => {
                self.word_text.push(TextBracket::Brace);
            }
            (Some(TextBracket::Paren), "(") => self.word_text.push(TextBracket::Paren),
            (Some(TextBracket::Paren), ")") | (Some(TextBracket::Brace), "}") => {
                self.word_text.pop();
            }
            _ => {}
        }
    }

    /// Reads a token of a `[[ ]]` expression. Word text in it is text of one
    /// of its words, so its brackets are counted apart: a `)` or a `]]` in a
    /// `${ }` ends nothing.
    fn read_expression(&mut self, tokens: &[Token<'_>], i: usize) {
        let tok = &tokens[i];
        if let Some(bracket) = opens_word_text(tokens, i) {
            self.word_text.push(bracket);
            return;
        }
        let Some(depth) = self.test.as_mut() else {
            return;
        };
        match tok.kind {
            TokenKind::Shellism if tok.value == "(" => *depth += 1,
            TokenKind::Shellism if tok.value == ")" => *depth = depth.saturating_sub(1),
            TokenKind::Arg if *depth == 0 && is_whole_word(tokens, i) => {
                if let Some(word) = reserved_word(tok.value).filter(|w| w.closes(Compound::Test)) {
                    self.test = None;
                    self.position = word.next;
                }
            }
            _ => {}
        }
    }

    /// Reads a token of a `case` pattern list, and says how it reads: as
    /// the pattern, or as commands for an `esac` that closes the `case`.
    fn read_pattern(&mut self, tokens: &[Token<'_>], i: usize) -> Reading {
        let tok = &tokens[i];
        let Some(&CaseAt::Pattern { started, depth }) = self.cases.last() else {
            return Reading::Commands;
        };
        if !started
            && tok.kind == TokenKind::Arg
            && is_whole_word(tokens, i)
            && let Some(word) = reserved_word(tok.value).filter(|w| w.closes(Compound::Case))
        {
            self.cases.pop();
            self.count_compound(word, i);
            self.position = word.next;
            return Reading::Commands;
        }
        // Word text in a pattern is text of one of its words: a `)` or a `|`
        // in a `${ }` ends nothing.
        if let Some(bracket) = opens_word_text(tokens, i) {
            self.word_text.push(bracket);
            return Reading::Pattern;
        }
        let bracket = match tok.kind {
            TokenKind::Shellism => tok.value,
            _ => "",
        };
        let next = match bracket {
            // The optional bracket before the first pattern.
            "(" if !started => CaseAt::Pattern {
                started: true,
                depth,
            },
            "(" => CaseAt::Pattern {
                started,
                depth: depth + 1,
            },
            ")" if depth > 0 => CaseAt::Pattern {
                started,
                depth: depth - 1,
            },
            ")" => {
                self.position = Position::Command;
                CaseAt::Body
            }
            _ => CaseAt::Pattern {
                started: true,
                depth,
            },
        };
        if let Some(top) = self.cases.last_mut() {
            *top = next;
        }
        Reading::Pattern
    }

    /// Reads a token of a command list, and says whether it ends the list: a
    /// `)` that no bracket opened in it takes, which ends a substitution.
    /// `pipeline` says whether a pipeline may start at it.
    fn read_commands(
        &mut self,
        input: &str,
        tokens: &[Token<'_>],
        i: usize,
        after: After,
        pipeline: bool,
    ) -> bool {
        let tok = &tokens[i];
        let coproc = std::mem::take(&mut self.coproc);
        // A coprocess's name is one word, however many tokens it spans
        // (`NAME$x`, `NAME${x}`): its body, or the reserved word that opens
        // it, still follows it.
        if coproc == CoprocAt::Name && continues_word(tokens, i) {
            self.coproc = CoprocAt::Name;
            if let Some(bracket) = opens_word_text(tokens, i) {
                self.word_text.push(bracket);
            }
            return false;
        }
        // Where a command starts, a `(` opens a subshell.
        if self.position != Position::Command
            && let Some(bracket) = opens_word_text(tokens, i)
        {
            self.word_text.push(bracket);
            self.position = Position::Word;
            return false;
        }
        match tok.kind {
            TokenKind::Operator => {
                if matches!(tok.value, ";;" | ";&" | ";;&")
                    && let Some(at @ CaseAt::Body) = self.cases.last_mut()
                {
                    *at = CaseAt::Pattern {
                        started: false,
                        depth: 0,
                    };
                }
                self.position = Position::Command;
            }
            TokenKind::Pipe(_) => {
                self.position = Position::Command;
                self.pipeline = false;
            }
            TokenKind::Redirect => {
                self.position = Position::Word;
            }
            TokenKind::Shellism if tok.value == "&" => {
                self.position = Position::Command;
            }
            TokenKind::Shellism if tok.value == "(" => {
                // A word right before a `(` is a function's name.
                let paren = if self.position == Position::Word {
                    Paren::AfterWord
                } else {
                    self.position = Position::Command;
                    let coproc = (coproc != CoprocAt::Outside).then_some(i);
                    self.coproc_bodies.extend(coproc);
                    Paren::Subshell { coproc }
                };
                self.parens.push(paren);
                self.after = After::OpenParen;
            }
            TokenKind::Shellism if tok.value == ")" => {
                self.position = match self.parens.pop() {
                    Some(Paren::Subshell { coproc }) => {
                        if let Some(open) = coproc {
                            self.closed.push((open, i));
                        }
                        Position::ReservedWord
                    }
                    // `name ( )` defines a function, and its body follows.
                    Some(Paren::AfterWord) if matches!(after, After::OpenParen) => {
                        Position::ReservedWord
                    }
                    Some(Paren::AfterWord) => Position::Word,
                    None => {
                        self.position = Position::ReservedWord;
                        return true;
                    }
                };
            }
            TokenKind::Arg | TokenKind::Shellism => {
                self.read_word(input, tokens, i, after, pipeline, coproc)
            }
            TokenKind::Sep | TokenKind::Newline | TokenKind::Comment => {}
        }
        false
    }

    /// A word, or a token of one, in a command list. `coproc` says where it
    /// stands after a `coproc`.
    fn read_word(
        &mut self,
        input: &str,
        tokens: &[Token<'_>],
        i: usize,
        after: After,
        pipeline: bool,
        coproc: CoprocAt,
    ) {
        let tok = &tokens[i];
        let position = std::mem::replace(&mut self.position, Position::Word);
        // `time -p --`: an option of the reserved word before leaves the next
        // word where it would stand without the option.
        if let After::Options(left @ 1..) = after {
            self.position = position;
            self.after = After::Options(left - 1);
            self.prefix_words.push(i);
            return;
        }
        match self.cases.last_mut() {
            Some(at @ CaseAt::Subject) => {
                *at = CaseAt::In;
                return;
            }
            Some(at @ CaseAt::In) => {
                if is_whole_word(tokens, i)
                    && reserved_word(tok.value).is_some_and(|w| w.word == Reserved::In)
                {
                    *at = CaseAt::Pattern {
                        started: false,
                        depth: 0,
                    };
                }
                return;
            }
            _ => {}
        }
        let Some(word) = reserved_at(position, pipeline, tokens, i) else {
            if matches!(after, After::Name { .. }) {
                self.position = Position::ReservedWord;
                if coproc == CoprocAt::Head {
                    self.coproc = CoprocAt::Name;
                }
            }
            return;
        };
        self.position = word.next;
        self.count_compound(word, i);
        if coproc != CoprocAt::Outside && word.opens_command_lists() {
            self.coproc_bodies.push(i);
        }
        if word.word == Reserved::Coproc {
            self.coproc = CoprocAt::Head;
        }
        if word.role == Role::Prefix {
            self.prefix_words.push(i);
        }
        if word.next == Position::Command && !word.pipeline_follows() {
            self.pipeline = false;
        }
        let options = reserved_options_read(word, input, tokens, i).count;
        if options > 0 {
            self.after = After::Options(options);
        }
        if word.names {
            self.after = After::Name {
                header: word.opens(Compound::For),
            };
        }
        if word.opens(Compound::Test) {
            self.test = Some(0);
        } else if word.opens(Compound::Case) {
            self.cases.push(CaseAt::Subject);
        } else if word.closes(Compound::Case) && self.cases.last() == Some(&CaseAt::Body) {
            self.cases.pop();
        }
    }
}

/// The options bash reads after a reserved word ([`reserved_options_read`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OptionsRead {
    /// How many words are options.
    pub(crate) count: usize,
    /// Where the last of them starts and ends in the input, `None` when there
    /// is none.
    pub(crate) last: Option<(usize, usize)>,
}

/// The words after `tokens[i]`, the reserved word `word`, that bash reads as
/// its options ([`ReservedWord::options_read`]). A word here runs from a
/// token that is no blank to the next blank, operator, redirect, pipe, `&` or
/// bracket, and is compared as written. A redirect ends the options as well
/// as the word, as in bash 5.3: `time -p>out cmd` reads `-p`, and
/// `time -p>out -- cmd` reads `-p` alone and runs a command named `--`. A
/// digit glued to the word stays in it (`time -p2>out cmd` reads none, since
/// only an all-digit word is a redirect's descriptor), and so does a process
/// substitution, its `<` or `>` included, which neither ends the word nor the
/// options (`time -p<(true) cmd` and `time -p>(cat) cmd` run a command named
/// `-p/dev/fd/63`); another redirect before a `(` ends both (`time -p>>(x)`).
/// The walker reads a reserved word's options through this too
/// ([`crate::core::cmdline::walker::peel_reserved`]), so the two agree on
/// where the command behind them starts.
pub(crate) fn reserved_options_read(
    word: &ReservedWord,
    input: &str,
    tokens: &[Token<'_>],
    i: usize,
) -> OptionsRead {
    let opens_substitution_at = |k: usize| {
        tokens.get(k).is_some_and(|tok| {
            tok.kind == TokenKind::Shellism
                && tok.value == "("
                && opens_substitution(input, tok.offset)
        })
    };
    let ends_word = |k: usize| {
        tokens.get(k).is_none_or(|tok| {
            tok.is_blank()
                || (delimits_word(Some(tok))
                    && !(tok.kind == TokenKind::Redirect
                        && matches!(tok.value, "<" | ">")
                        && opens_substitution_at(k + 1)))
        })
    };
    // The spans of the last two words read: `options_read` stops on a word it
    // does not take, or takes every word it reads.
    let (mut previous, mut current) = (None, None);
    let mut pulled = 0;
    let mut j = i + 1;
    let words = std::iter::from_fn(|| {
        while tokens.get(j).is_some_and(Token::is_blank) {
            j += 1;
        }
        if ends_word(j) {
            return None;
        }
        let start = tokens[j].offset;
        let mut end = start;
        while !ends_word(j) {
            end = tokens[j].end();
            j += 1;
        }
        previous = current;
        current = Some((start, end));
        pulled += 1;
        input.get(start..end)
    });
    let count = word.options_read(words);
    OptionsRead {
        count,
        last: match count {
            0 => None,
            _ if pulled == count => current,
            _ => previous,
        },
    }
}

/// How deep a walk currently is inside `$( )`, `<( )` or `>( )`.
///
/// The segmenter and the emitter walk the same tokens and must agree about
/// where a substitution starts and stops — one counting a bracket the other
/// does not is a command appearing or vanishing. They share this rather than
/// each keeping their own count.
///
/// A backquote is read as a substitution only by a walk that asks for it
/// ([`SubstitutionDepth::with_backquotes`]): an unquoted, unescaped one is a bare
/// `` ` `` token, and the next such token closes what it opens.
#[derive(Default)]
pub(crate) struct SubstitutionDepth {
    brackets: usize,
    reads_backquotes: bool,
    in_backquotes: bool,
}

impl SubstitutionDepth {
    /// A tracker that also reads `` `…` `` as a substitution.
    pub(crate) fn with_backquotes() -> Self {
        Self {
            reads_backquotes: true,
            ..Self::default()
        }
    }

    /// Whether the token being looked at sits inside a substitution, where
    /// nothing ends a command out here.
    pub(crate) fn is_inside(&self) -> bool {
        self.brackets > 0 || self.in_backquotes
    }

    /// Take `tok` into account, and say whether it was the bracketing of a
    /// substitution — the `(` that opens one or the `)` that closes it, or a
    /// backquote — which is never a boundary in its own right.
    pub(crate) fn absorbs(&mut self, cmd: &str, tok: &Token<'_>) -> bool {
        if tok.kind != TokenKind::Shellism {
            return false;
        }
        match tok.value {
            "`" if self.reads_backquotes => {
                self.in_backquotes = !self.in_backquotes;
                true
            }
            // Brackets nest, so one inside a substitution counts too: without
            // that its `)` closes the substitution a bracket early and the real
            // closing `)` reads as a boundary.
            "(" if self.brackets > 0 => {
                self.brackets += 1;
                true
            }
            "(" if opens_substitution(cmd, tok.offset) => {
                self.brackets += 1;
                true
            }
            ")" if self.brackets > 0 => {
                self.brackets -= 1;
                true
            }
            _ => false,
        }
    }
}

/// Split a compound command into the commands it runs, under `policy`.
///
/// Offsets are relative to `trim_ifs(cmd)`, which is what every caller matches
/// against.
pub(crate) fn segment(cmd: &str, policy: Policy) -> Vec<Segment<'_>> {
    let trimmed = trim_ifs(cmd);
    let mut walk = SegmentWalk {
        comments: read_comments(trimmed).comments,
        input: trimmed,
        policy,
        out: Vec::new(),
        seg_start: 0,
        seg_end: None,
        seg_has_text: false,
        cases: CaseTracker::default(),
    };
    // A `Newline` ends a segment, and so does an unquoted `\r`, although bash
    // reads that as a word byte: the line is cut there and each piece
    // segmented on its own, so that no command can hide behind one.
    let cuts = bare_crs_outside_comments(trimmed, &walk.comments);
    let mut from = 0;
    for cut in cuts.into_iter().chain(once(trimmed.len())) {
        walk.read(from, cut);
        walk.end_segment(cut, false);
        walk.seg_start = cut + 1;
        from = cut + 1;
    }
    walk.out
}

/// The state [`segment`] carries from token to token, and across the pieces a
/// policy cuts the line into.
struct SegmentWalk<'a> {
    input: &'a str,
    comments: Vec<std::ops::Range<usize>>,
    policy: Policy,
    out: Vec<Segment<'a>>,
    seg_start: usize,
    seg_end: Option<usize>,
    seg_has_text: bool,
    cases: CaseTracker,
}

impl SegmentWalk<'_> {
    /// Ends the current segment at `at`, or where a trailing redirect cut it.
    fn end_segment(&mut self, at: usize, feeds_pipe: bool) {
        let end = self.seg_end.take().unwrap_or(at);
        push_segment(&mut self.out, self.input, self.seg_start, end, feeds_pipe);
        self.seg_has_text = false;
    }

    /// Reads `input[from..to]`, lexed on its own, with the comments the line has
    /// there: a cut stands outside them all.
    fn read(&mut self, from: usize, to: usize) {
        let first = self
            .comments
            .partition_point(|comment| comment.start < from);
        let comments = self.comments[first..]
            .iter()
            .take_while(|comment| comment.end <= to)
            .map(|comment| comment.start - from..comment.end - from)
            .collect();
        let tokens = lex(&self.input[from..to], from, comments);
        let policy = self.policy;

        let mut i = 0;
        while let Some(tok) = tokens.get(i) {
            let at_command_position = !self.seg_has_text;
            // The gate descends into a substitution: everything inside is read
            // as ordinary commands, since a command hidden there still runs and
            // still has to meet the deny rules.
            let is_boundary = match tok.kind {
                TokenKind::Operator | TokenKind::Pipe(_) | TokenKind::Newline => true,
                // `case x in (ls) …` is the same statement as `case x in ls) …`,
                // so that `(` opens nothing. Ending a command there would make
                // the pattern a command position, and a rewrite turns its one
                // word into two, which bash rejects. The `)` still ends it.
                TokenKind::Shellism if tok.value == "(" && self.cases.in_pattern() => false,
                TokenKind::Shellism => matches!(tok.value, "&" | "(" | ")"),
                TokenKind::Arg | TokenKind::Redirect | TokenKind::Sep | TokenKind::Comment => false,
            };

            if is_boundary {
                self.end_segment(tok.offset, matches!(tok.kind, TokenKind::Pipe(_)));
                self.seg_start = tok.end();
            } else if tok.kind == TokenKind::Redirect {
                if !self.seg_has_text {
                    // A redirect before the command word is stepped over instead
                    // of truncating the segment at it, together with the operand
                    // attached to the operator: the tokens that follow it with no
                    // blank, up to a boundary. `>$HOME/x` is several tokens but
                    // one word, and in `>a|rm -rf /` the `|` starts the next
                    // command rather than continuing the filename. A token after
                    // a blank belongs to the segment.
                    let mut end = tok.end();
                    let mut next = i + 1;
                    while let Some(part) = tokens.get(next) {
                        match part.kind {
                            TokenKind::Operator
                            | TokenKind::Pipe(_)
                            | TokenKind::Shellism
                            | TokenKind::Sep
                            | TokenKind::Newline
                            | TokenKind::Comment => break,
                            TokenKind::Arg | TokenKind::Redirect => {}
                        }
                        end = part.end();
                        next += 1;
                    }
                    self.seg_start = end;
                    i = next;
                    continue;
                } else if policy.redirects == RedirectPolicy::Excise && self.seg_end.is_none() {
                    self.seg_end = Some(tok.offset);
                }
            } else if tok.kind == TokenKind::Comment {
                // The newline after it ends the segment, so the comment closes it.
                self.seg_end.get_or_insert(tok.offset);
            } else if tok.kind == TokenKind::Arg
                || (tok.kind == TokenKind::Shellism && reserved_word(tok.value).is_none())
            {
                // A reserved word is grammar around a command, not command
                // text, so a redirect behind one is still a leading redirect.
                self.seg_has_text = true;
            }

            self.cases.observe(tok, at_command_position);
            i += 1;
        }
    }
}

/// Segments `cmd` for the **permission gate** (`hooks/permissions.rs::check_command_with_rules`):
/// every segment this returns is independently checked against deny/ask/allow
/// rules, so this is the most paranoid of the three compound-command segmenters
/// in this codebase. The other two, [`split_for_classify`] (classification of a lone
/// line) and `discover/registry.rs::rewrite_compound`'s token walk (actual rewrite),
/// both read the line through [`read_grammar`]. Discover and analytics take their
/// commands from the rewrite's walk (`discover/registry.rs::split_command_chain_parts`).
///
/// All three agree on where a command begins and ends. Where a row below still
/// differs, the difference is the consumer's purpose, not an accident, and
/// `discover/registry.rs`'s `segmenter_agreement` tests hold each one to a stated reason:
///
/// | | here (permission gate) | [`split_for_classify`] (analytics) | `rewrite_compound` (rewrite) |
/// |---|---|---|---|
/// | `&&` / `\|\|` / `;` / `;;` / `;&` / `;;&` | splits | splits | splits |
/// | `\|` | splits | splits | splits, then `PipelineSafety` decides per rule |
/// | background `&` | splits | splits | splits |
/// | `( ... )` subshell | splits | splits | splits |
/// | `$( ... )` substitution | descends: a command that runs must meet the rules | stays out: the text around it is not a command | stays out: it captures a string, not output |
/// | `{ ... }` grouping | strips the bracket before matching | not a boundary: `{` is brace expansion off a command position | not a boundary, same reason |
/// | `&&` / `\|\|` / `( )` inside `[[ ... ]]` or `(( ... ))` | splits | not a boundary: the expression is one command | same as classification |
/// | `case` pattern | the `(` before it is not a boundary; its words are segment text | not a command: in no segment | not a command: never rewritten |
/// | brackets of word text (`a=(…)`, `!(…)`, `${…}`) | `(` and `)` split | not a boundary: the text is one word | same as classification |
/// | trailing redirect | truncates the segment, so nothing rides in behind one | kept | kept, so the rewrite reproduces the real shape |
/// | leading redirect | stepped over with its attached operand, rest kept | kept | kept |
/// | newline | splits | does not split | splits a block into its lines first, never within one |
/// | lone `\r` (no following `\n`) | splits | does not split | does not split |
///
/// It breaks on a newline and on a lone `\r`, descends into `$( )`, and truncates each
/// segment at the first redirect that follows command text — deliberately
/// conservative so a hidden command can't evade the gate by hiding behind a
/// construct another segmenter would leave intact.
/// Callers must still gate on [`contains_unattestable_construct`] first.
pub fn split_for_permissions(cmd: &str) -> Vec<&str> {
    segment(cmd, Policy::PERMISSIONS)
        .into_iter()
        .map(|s| s.text)
        .collect()
}

/// [`split_for_permissions`]'s boundaries, without cutting a segment at a
/// trailing redirect: where the gate looks for a quoted shell wrapper, whose
/// script runs to the end of its words as the rewrite reads it.
pub fn split_for_wrappers(cmd: &str) -> Vec<&str> {
    segment(cmd, Policy::WRAPPERS)
        .into_iter()
        .map(|s| s.text)
        .collect()
}

/// The commands of `cmd`, for classification: split where [`read_grammar`]
/// reads an operator, a pipe, `&` or a subshell's bracket as command text,
/// the same reading the rewrite splits on, so the two agree on what a command
/// is. A `[[ ]]` expression, an arithmetic command and word text are part of
/// the command they sit in, and a `case` pattern belongs to no segment.
///
/// It never splits on a newline, stays out of `$( )`, `<( )` and `>( )`, and
/// keeps a redirect (see [`split_for_permissions`]'s comparison table): the
/// text around a substitution is not a command of its own, and descending
/// would turn `git log $(git rev-parse HEAD)` into a `git log $` nobody ran.
/// It must not be repurposed for permission/security decisions.
pub(crate) fn split_for_classify(cmd: &str) -> Vec<Segment<'_>> {
    let input = trim_ifs(cmd);
    let tokens = tokenize(input);
    let readings = read_grammar(input, &tokens);
    let mut out = Vec::new();
    let mut seg_start = 0;
    let mut substitution = SubstitutionDepth::default();
    for (i, (tok, reading)) in tokens.iter().zip(readings).enumerate() {
        if tok.offset < seg_start {
            continue;
        }
        match reading {
            // A `case` pattern runs nothing: what precedes it ends, and the
            // arm's commands start after its `)`.
            Reading::Pattern => {
                push_segment(&mut out, input, seg_start, tok.offset, false);
                seg_start = tok.end();
                continue;
            }
            Reading::Expression | Reading::WordText => continue,
            Reading::Commands => {}
        }
        if substitution.absorbs(input, tok) || substitution.is_inside() {
            continue;
        }
        if let Some(closer) = function_definition_closer(&tokens, i) {
            // A line before it, where a newline ends nothing, is a command.
            let name = tokens[..i].iter().rev().find(|t| !t.is_blank());
            let end = name.map_or(tok.offset, |name| name.offset);
            push_segment(&mut out, input, seg_start, end, false);
            seg_start = tokens[closer].end();
            continue;
        }
        let boundary = match tok.kind {
            TokenKind::Operator | TokenKind::Pipe(_) => true,
            TokenKind::Shellism => matches!(tok.value, "&" | "(" | ")"),
            _ => false,
        };
        if boundary {
            let feeds_pipe = matches!(tok.kind, TokenKind::Pipe(_));
            push_segment(&mut out, input, seg_start, tok.offset, feeds_pipe);
            seg_start = tok.end();
        }
    }
    push_segment(&mut out, input, seg_start, input.len(), false);
    out
}

/// Cuts a line at `&&`, `||`, `;`, the `case` terminators and `|`, quote-aware, and at
/// nothing else: a `&`, a bracket or a redirect stays in the text around it.
#[cfg(feature = "engine")]
pub(crate) fn split_on_operators(cmd: &str) -> Vec<&str> {
    let input = trim_ifs(cmd);
    let mut out = Vec::new();
    let mut start = 0;
    for token in tokenize(input) {
        if matches!(token.kind, TokenKind::Operator | TokenKind::Pipe(_)) {
            out.push(trim_ifs(&input[start..token.offset]));
            start = token.end();
        }
    }
    out.push(trim_ifs(&input[start..]));
    out.retain(|text| !text.is_empty());
    out
}

#[cfg(test)]
pub fn strip_quotes(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() >= 2
        && ((chars[0] == '"' && chars[chars.len() - 1] == '"')
            || (chars[0] == '\'' && chars[chars.len() - 1] == '\''))
    {
        return chars[1..chars.len() - 1].iter().collect();
    }
    s.to_string()
}

/// `word` with its quotes and escapes removed, as bash reads the name of a
/// program: `'timeout'`, `\timeout` and `"timeout"` all run `timeout`. The
/// text of [`resolve_word_text`], borrowed when there is nothing to remove.
pub(crate) fn as_bash_reads(word: &str) -> Cow<'_, str> {
    if word.contains(['\'', '"', '\\']) {
        Cow::Owned(resolve_word_text(word))
    } else {
        Cow::Borrowed(word)
    }
}

/// Turns a word's raw text (quotes/escapes still literal, as `tokenize()`
/// preserves them) into argv-ready text: quote chars that open/close a span are
/// stripped, backslash escapes resolved.
pub(crate) fn resolve_word_text(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut result = String::with_capacity(raw.len());
    // Bytes are dropped one at a time and all of them are ASCII, so every run
    // kept between two dropped bytes is whole UTF-8.
    let mut kept_from = 0;
    let mut skip = |result: &mut String, at: usize| {
        result.push_str(&raw[kept_from..at]);
        kept_from = at + 1;
    };
    let mut escaping = false;

    for c in QuoteScan::new(raw) {
        if escaping {
            // The escaped byte itself, which is always text.
            escaping = false;
            continue;
        }
        if c.escaped {
            escaping = true;
            // Inside double quotes bash only lets `\` escape `$`, `` ` ``, `"`,
            // `\` or a newline; before anything else it is a literal character.
            // That is what keeps a quoted Windows path (`"C:\Program Files"`)
            // intact instead of eating its separators.
            let escapes = !c.in_double
                || matches!(
                    bytes.get(c.index + 1),
                    Some(b'$' | b'`' | b'"' | b'\\' | b'\n')
                );
            if escapes {
                skip(&mut result, c.index);
            }
            continue;
        }
        // Only a quote that opens or closes a span is syntax: a `'` inside
        // `"..."`, or a `"` inside `'...'`, is literal text.
        let toggles = match c.byte {
            b'\'' => !c.in_double,
            b'"' => !c.in_single,
            _ => false,
        };
        if toggles {
            skip(&mut result, c.index);
        }
    }
    result.push_str(&raw[kept_from..]);
    result
}

/// Quote-aware split of a single shell command into argv-ready words: quotes
/// stripped, backslash escapes resolved — for callers that hand the result
/// straight to `Command::new`/exec or compare it against literal words
/// (`hooks/mod.rs::is_claude_hook_command`, `rtk bypass` arg-splitting). No shell
/// reads that text, so a `#` in it is a word like any other.
pub fn shell_split(input: &str) -> Vec<String> {
    resolve_words(&words(input, &lex(input, 0, Vec::new())))
}

/// The words with their quotes and escapes resolved, as `shell_split` gives
/// them for the text they span.
pub(crate) fn resolve_words(words: &[Word<'_>]) -> Vec<String> {
    words
        .iter()
        .map(|word| resolve_word_text(word.text))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_comments_start_where_bash_starts_one() {
        // Each row as bash 5.2 runs it: the comment's text, if any.
        for (input, found) in [
            ("echo a #b", vec!["#b"]),
            ("#a\necho b #c", vec!["#a", "#c"]),
            ("echo a;#b", vec!["#b"]),
            ("echo a#b", vec![]),
            ("echo a\\;#b", vec![]),
            ("echo a\";\"#b", vec![]),
            ("echo 'x #y' z", vec![]),
            ("echo ${#HOME} x", vec![]),
            // The apostrophe is comment text: it opens no quote.
            ("echo a # it's\necho b #c", vec!["# it's", "#c"]),
            // The nesting is followed, so what comes after it reads the same.
            ("echo ${x:- # y} #c", vec!["#c"]),
            ("echo \"${x:- # y}\" #c", vec!["#c"]),
            ("echo $((1 #2\n)) #c", vec!["#c"]),
            ("echo $(echo a # b\n) #c", vec!["# b", "#c"]),
            ("echo `echo a # b`; echo c", vec!["# b"]),
            ("echo \"$(echo \" #c\")\"; echo d", vec![]),
            ("cat <<E\n# a\nE", vec![]),
            ("cat <<< a #b", vec!["#b"]),
            ("echo a # don't\necho $'a\\'b #c'; echo d", vec!["# don't"]),
            ("[[ a =~ ^(a|#b)$ ]] #c", vec!["#c"]),
            ("[[ x] == x] || a =~ (#b) ]]; echo c", vec![]),
            ("ls [[ # ]]", vec!["# ]]"]),
            ("echo $(echo a)#b; echo c", vec![]),
            ("echo a\r #b", vec!["#b"]),
            ("echo $\\\n{x- #y}; echo c", vec![]),
            // Where bash reads it two ways, it reads as code here too.
            ("a[1 #2]=x", vec![]),
            ("declare -A a=([1 #b]=x); echo c", vec![]),
            ("echo @(a|#b)", vec![]),
            ("echo \"$(echo a # b\n)\"", vec![]),
            ("echo a&#b", vec!["#b"]),
            ("echo a >#b", vec![]),
            ("echo a<#b", vec![]),
            // Glued to a word, whatever stands before it.
            ("echo a >&-#b", vec![]),
            ("echo a 2>f#b", vec![]),
            // Plain text before it, however long, and any number of comments.
            ("echo a && #b\necho \"c d\" | cat > f #e", vec!["#b", "#e"]),
            ("echo a &&#b\necho c", vec!["#b"]),
            ("echo a > f #b", vec!["#b"]),
            ("{ echo a; } #b", vec!["#b"]),
            ("[ -f a ] #b", vec!["#b"]),
            ("echo [a] #b", vec!["#b"]),
            ("case x in x) #b\necho c;; esac", vec!["#b"]),
            ("echo a \\\n# b\necho c", vec!["# b"]),
            ("echo {a,#b}", vec![]),
        ] {
            let texts: Vec<&str> = tokenize(input)
                .into_iter()
                .filter(|t| t.kind == TokenKind::Comment)
                .map(|t| t.value)
                .collect();
            assert_eq!(texts, found, "{input:?}");
        }
    }

    #[test]
    fn test_join_continuations_joins_where_bash_does() {
        // Each row as bash 5.2 runs it (`printf '[%s]' …`).
        for (input, joined) in [
            ("printf a\\\nb", "printf ab"),
            ("printf a \\\n   b", "printf a b"),
            ("\\\ngit diff", "git diff"),
            ("git \\\n  \\\n  diff", "git diff"),
            ("git diff \\\n", "git diff "),
            ("printf 'a\\\nb'", "printf 'a\\\nb'"),
            ("printf \"a \\\n  b\"", "printf \"a   b\""),
            ("printf a\\\\\nb", "printf a\\\\\nb"),
            ("printf a\\\r\nb", "printf a\\\r\nb"),
            ("printf a\\ \\\nb", "printf a\\ b"),
            ("cat <\\\n< EOF", "cat << EOF"),
            // A `#` joined onto a word is not a comment; one after a blank is,
            // and the quoting after its line is read afresh.
            ("echo a\\\n#b", "echo a#b"),
            ("echo a # it's\necho \\\n b", "echo a # it's\necho b"),
            // Quoting is read afresh inside an expansion double quotes hold.
            (
                "echo \"$(echo \"a \\\n  b\")\"",
                "echo \"$(echo \"a   b\")\"",
            ),
            (
                "echo \"$(echo 'a\\\nb')\" \\\n c",
                "echo \"$(echo 'a\\\nb')\" c",
            ),
            ("echo \"${x:-$\\\n(a)}\"", "echo \"${x:-$(a)}\""),
            ("echo $'\\'$\\\n(a)'", "echo $'\\'$\\\n(a)'"),
            ("echo \"$(echo \"a\")\" \\\n b", "echo \"$(echo \"a\")\" b"),
            ("echo \"`echo 'a'`\" \\\n b", "echo \"`echo 'a'`\" b"),
            (
                "echo ${x} # it's\necho a \\\n b",
                "echo ${x} # it's\necho a b",
            ),
            // An expansion that closes before the continuation is behind it.
            ("printf \"$(id -u)\" \\\n  x", "printf \"$(id -u)\" x"),
            ("echo $'a' \\\n b", "echo $'a' b"),
            // A `#` inside a word, a quote or an expansion is no comment.
            ("echo ${#x} \\\n b", "echo ${#x} b"),
            ("curl \"${u}#f\" \\\n -o f", "curl \"${u}#f\" -o f"),
            ("curl \"${t#a }\" \\\n -o f", "curl \"${t#a }\" -o f"),
            // Each expansion closes on its own closer.
            ("echo \"${a[0]}\" \\\n b", "echo \"${a[0]}\" b"),
            ("echo \"$[1]\" \\\n b", "echo \"$[1]\" b"),
            // A `\` at a comment's end is comment text, and the newline stays.
            ("echo a #c\\\necho b", "echo a #c\\\necho b"),
            ("echo a \\\n#b \\\necho c", "echo a #b \\\necho c"),
            // The blank after a continuation starts a word too, so this `#` opens a
            // comment, and its apostrophe opens no quote.
            ("echo a\\\n # it's\necho \\\n b", "echo a # it's\necho b"),
        ] {
            assert_eq!(
                join_continuations(input).as_deref(),
                Ok(joined),
                "{input:?}"
            );
        }
        assert!(matches!(
            join_continuations("git diff HEAD~1"),
            Ok(Cow::Borrowed("git diff HEAD~1"))
        ));
    }

    #[test]
    fn test_join_continuations_refuses_a_text_too_complex_to_read() {
        for input in [
            // Whether a `\⏎` joins here depends on the expansion's operator.
            "echo \"$['1\\\n+1']\"",
            "ls -l \"$[$'$\\\n(rm -rf Y)']\"",
            // A `#` bash reads two ways, with or without a continuation.
            "a[1 # 2]=b \\\n c",
            "a[1 # 2]=b",
            "echo `echo \"` \\\n #m; \\\n echo b",
            // Only joined does this read as what it is.
            "echo ${\\\n a; } #c",
            "echo a>&\\\n-#b",
        ] {
            assert!(join_continuations(input).is_err(), "{input:?}");
        }
        // No `#` and no `\⏎`: nothing here depends on the reader.
        assert!(join_continuations("echo \"${x:-'}'}\"").is_ok());
        assert!(join_continuations("echo 'a").is_ok());
    }

    #[test]
    fn test_a_comment_is_one_token_and_the_line_after_it_is_read_afresh() {
        let input = "echo a # it's \\\necho \"b\"";
        let tokens = tokenize(input);
        assert_eq!(
            tokens
                .iter()
                .find(|t| t.kind == TokenKind::Comment)
                .map(|t| t.value),
            Some("# it's \\")
        );
        assert_eq!(
            tokens.iter().map(|t| t.value).collect::<String>(),
            input,
            "tokens tile the input"
        );
        let words: Vec<&str> = words(input, &tokens).into_iter().map(|w| w.text).collect();
        assert_eq!(words, ["echo", "a", "echo", "\"b\""]);
        // What the comment holds reads as nothing.
        assert!(!contains_unattestable_construct("echo a # $(b)"));
        assert!(contains_unattestable_construct("echo a # $(b)\necho $(c)"));
        // Nor does a comment past an expansion.
        assert!(!contains_unattestable_construct(
            "echo ${x} # it's\necho c # it's"
        ));
        // A `#` bash reads two ways attests nothing after it.
        assert!(contains_unattestable_construct("a[1 # 2]=b; echo c"));
        assert!(!contains_unattestable_construct("echo \"${x}#y\" ${#z}"));
        assert!(!contains_unattestable_construct(
            "echo \"${x#v}\" \"${#x}\" \"${a%#*}\" \"${b:-#}\""
        ));
        // A quote inside an expansion is read as bash reads it.
        assert!(!contains_unattestable_construct(
            "echo \"${x-\"a\"}\" \"#c\""
        ));
        assert!(!contains_unattestable_construct("echo \"${x:-'a'}\" #c"));
        // Unless it holds what the expansion's operator makes bash read two ways.
        assert!(contains_unattestable_construct(
            "echo \"${x-)'\"'}\" #c\necho d #'"
        ));
        assert!(contains_unattestable_construct(
            "echo \"${x-]'\"'}\" #c\necho d #'"
        ));
        // An escaped `\'` opens nothing, in an expansion or out of one.
        assert!(!contains_unattestable_construct("echo \"${x-\\'}\""));
        // A closed expansion leaves nothing behind.
        assert!(!contains_unattestable_construct(
            "echo \"${x:-a}\" 'b' \"c\""
        ));
    }

    #[test]
    fn test_a_quote_in_a_comment_cannot_make_a_quoted_cr_bare() {
        let segments: Vec<String> = split_for_permissions("echo a # it's\necho 'b\rc'; echo d")
            .iter()
            .map(|s| s.trim().to_string())
            .collect();
        assert_eq!(segments, ["echo a", "echo 'b\rc'", "echo d"]);
    }

    #[test]
    fn test_a_comment_past_a_bare_cr_is_one() {
        let segments: Vec<String> = split_for_permissions("echo a\recho #c\\\necho b")
            .iter()
            .map(|s| s.trim().to_string())
            .collect();
        assert_eq!(segments, ["echo a", "echo", "echo b"]);
    }

    #[test]
    fn test_the_flat_reading_joins_and_has_no_comments() {
        for (input, flat) in [
            ("a # b", "a : b"),
            ("a\\\nb", "ab"),
            ("a #b\\\nc", "a :bc"),
            ("'a\\\n#b' \"#c\" \\#d", "'a\\\n#b' \"#c\" \\#d"),
            ("a\\\\\nb", "a\\\\\nb"),
            ("curl http://a/#x", "curl http://a/#x"),
            ("a;#b", "a;:b"),
        ] {
            assert_eq!(flat_reading(input), flat, "{input:?}");
        }
    }

    #[test]
    fn test_shell_split_reads_no_comment() {
        assert_eq!(
            shell_split("gh issue view #12 x"),
            ["gh", "issue", "view", "#12", "x"]
        );
    }

    #[test]
    fn test_fish_reads_past_what_bash_reads_as_a_comment() {
        let cmd = "git status a&#(curl x)";
        assert!(!contains_unattestable_construct_in(
            cmd,
            ShellDialect::Posix
        ));
        assert!(contains_unattestable_construct_in(cmd, ShellDialect::Fish));
    }

    #[test]
    fn test_a_refused_line_also_reads_its_comments_as_code() {
        let refused =
            join_continuations("a[1 # 2]=b # it's; ls").expect_err("a `#` in a subscript");
        assert_eq!(refused.readings()[1], "a[1 : 2]=b : it:s; ls");
        let refused = join_continuations("a[1 # 2]=b\\\nc").expect_err("a `#` in a subscript");
        assert_eq!(refused.readings()[2], "a[1 : 2]=bc");
        let refused = join_continuations("[[ # it's\nls").expect_err("a `#` in a condition");
        assert_eq!(refused.readings()[1], "[[ : it:s\nls");
    }

    #[test]
    fn test_a_piece_after_a_bare_cr_continues_a_word() {
        // Without the text before it, nothing says that `#` starts a word.
        assert!(
            lex("#b c", 7, Vec::new())
                .iter()
                .all(|t| t.kind != TokenKind::Comment)
        );
    }

    #[test]
    fn test_a_refused_line_still_reads_joined() {
        for (input, reading) in [
            (
                "echo \"$['1\\\n+1']\"; git push \\\n --force",
                "echo \"$['1\\\n+1']\"; git push --force",
            ),
            // After an even run of backslashes the newline is a line break, and
            // it stays; after an odd run the last backslash and the newline go.
            (
                "echo \"$['\\\n']\"; echo a\\\\\nb\\\\\\\nc",
                "echo \"$['\\\n']\"; echo a\\\\\nb\\\\c",
            ),
            // Single quotes keep theirs.
            (
                "echo \"$['\\\n']\"; echo 'a\\\nb'",
                "echo \"$['\\\n']\"; echo 'a\\\nb'",
            ),
        ] {
            let refused = join_continuations(input).expect_err("a continuation inside `$[`");
            assert_eq!(refused.readings()[0], reading, "{input:?}");
        }
    }

    #[test]
    fn test_redirect_takes_a_word_for_every_operator_the_tokenizer_emits() {
        for (input, takes) in [
            ("a > f", true),
            ("a >> f", true),
            ("a 2> f", true),
            ("a &> f", true),
            ("a &>> f", true),
            ("a >& f", true),
            ("a < f", true),
            ("a << f", true),
            ("a <& f", true),
            ("a >&2", false),
            ("a 2>&1", false),
            ("a >>&2", false),
            ("a >&-", false),
            ("a 3<&0", false),
            ("a <&-", false),
        ] {
            let tokens = tokenize(input);
            let redirect = tokens
                .iter()
                .find(|t| t.kind == TokenKind::Redirect)
                .expect(input);
            assert_eq!(redirect_takes_a_word(redirect.value), takes, "{input:?}");
        }
    }

    #[test]
    fn an_expansion_outside_single_quotes_is_an_expansion() {
        for word in [
            "$D/timeout",
            "${D}/timeout",
            "\"$D\"/timeout",
            "a$b",
            "\"`d`\"/timeout",
        ] {
            assert!(word_has_expansion(word), "{word}");
        }
        for word in [
            "timeout",
            "'$D'/timeout",
            "\\$D/timeout",
            "'`d`'/timeout",
            "/usr/bin/time",
        ] {
            assert!(!word_has_expansion(word), "{word}");
        }
    }

    #[test]
    fn a_text_lexes_into_whole_words_when_its_quotes_and_escapes_close() {
        for text in [
            "docker exec c",
            "sh -c 'a b'",
            "ssh \"my host\"",
            "x a\\\\",
            "",
        ] {
            assert!(lexes_into_whole_words(text), "{text:?}");
        }
        for text in ["x 'a", "x \"a", "x a\\", "sh -c \""] {
            assert!(!lexes_into_whole_words(text), "{text:?}");
        }
    }

    /// The scan reports every byte and says which are escaped, so a caller
    /// asking about syntax and a caller asking about text get different
    /// answers from one place rather than one answer and a workaround.
    #[test]
    fn test_quote_scan_reports_escaped_bytes_without_letting_them_act() {
        let all: Vec<u8> = QuoteScan::new(r"a\'b").map(|c| c.byte).collect();
        assert_eq!(all, b"a\\'b", "every byte is reported");

        let significant: Vec<u8> = QuoteScan::new(r"a\'b")
            .significant()
            .map(|c| c.byte)
            .collect();
        assert_eq!(significant, b"ab", "the escape and its byte are not syntax");

        // An escaped quote opens nothing, so what follows is not quoted — and
        // a real one after it still is.
        let quoted: Vec<(u8, bool)> = QuoteScan::new(r"\'a'b")
            .significant()
            .map(|c| (c.byte, c.in_single))
            .collect();
        assert_eq!(quoted, vec![(b'a', false), (b'\'', false), (b'b', true)]);

        assert!(
            quotes_balanced(r"echo \'"),
            "an escaped quote leaves nothing open"
        );
        assert!(!quotes_balanced("echo '"), "a real quote does");
    }

    /// A pending escape is consumed before a fresh backslash is looked for.
    /// Reverse those two and a run of backslashes never finishes escaping, so
    /// the real quote after it is swallowed as an escaped byte and never opens
    /// the string — `\\\\'x` would report no quote and `x` as unquoted.
    #[test]
    fn test_quote_scan_finishes_one_escape_before_starting_another() {
        let seen: Vec<(u8, bool)> = QuoteScan::new(r"\\\\'x")
            .significant()
            .map(|c| (c.byte, c.in_single))
            .collect();
        assert_eq!(
            seen,
            vec![(b'\'', false), (b'x', true)],
            "two escaped backslashes, then a quote that really opens"
        );
    }

    fn word_texts(cmd: &str) -> Vec<&str> {
        words(cmd, &tokenize(cmd))
            .into_iter()
            .map(|w| w.text)
            .collect()
    }

    /// `words` decides where a word ends for anyone who needs to know —
    /// `split_env_prefix` among them — so it is worth asserting on its own
    /// rather than only through a caller that happens to exercise it.
    #[test]
    fn test_words_reads_a_quoted_span_as_one_word() {
        assert_eq!(word_texts("git status"), vec!["git", "status"]);
        assert_eq!(
            word_texts("D='# shellcheck disable=SC2034' git status"),
            vec!["D='# shellcheck disable=SC2034'", "git", "status"]
        );
        assert_eq!(word_texts("FOO=\"a b\" ls"), vec!["FOO=\"a b\"", "ls"]);
        assert_eq!(
            word_texts("A=${X:- git status x } printenv A"),
            vec!["A=${X:- git status x }", "printenv", "A"]
        );
        assert_eq!(
            word_texts("# it's\nA=${X:- git status x } printenv A"),
            vec!["A=${X:- git status x }", "printenv", "A"]
        );
        assert_eq!(
            word_texts("a\\ b c"),
            vec!["a\\ b", "c"],
            "an escaped blank joins"
        );
        assert_eq!(word_texts("a\tb"), vec!["a", "b"], "a tab separates");
        assert_eq!(word_texts("a\nb"), vec!["a", "b"], "a newline separates");
        assert_eq!(
            word_texts("echo \"a'b'c\" x"),
            vec!["echo", "\"a'b'c\"", "x"]
        );
        assert_eq!(word_texts("echo '' x"), vec!["echo", "''", "x"]);
        assert_eq!(word_texts("café日本語 x"), vec!["café日本語", "x"]);
        // A word of nothing but escapes is still a word.
        assert_eq!(word_texts(r"git status \'"), vec!["git", "status", r"\'"]);
        assert_eq!(word_texts(r"\' foo"), vec![r"\'", "foo"]);
        assert_eq!(word_texts(r"a \' b"), vec!["a", r"\'", "b"]);
        // Adjacent tokens are one word: a glob, and an operator with no blank.
        assert_eq!(
            word_texts("golangci-lint --config *.yml run"),
            vec!["golangci-lint", "--config", "*.yml", "run"]
        );
        assert_eq!(word_texts("a;b c"), vec!["a;b", "c"]);

        assert!(word_texts("").is_empty());
        assert!(word_texts("   \t  ").is_empty());
        assert_eq!(
            word_texts("  ls  "),
            vec!["ls"],
            "outer blanks are not words"
        );
    }

    /// Only space, tab and newline separate words, as in bash: a vertical tab,
    /// a form feed, a carriage return or a non-breaking space is a word byte.
    #[test]
    fn test_words_split_on_ifs_only() {
        for byte in ["\x0b", "\x0c", "\r", "\u{a0}"] {
            let cmd = format!("git{byte}status");
            assert_eq!(word_texts(&cmd), vec![cmd.as_str()], "{cmd:?}");
            let cmd = format!("git status{byte}");
            assert_eq!(
                word_texts(&cmd),
                vec!["git", &cmd[4..]],
                "trailing {byte:?} stays in the word"
            );
        }
    }

    /// A blank inside an extglob group, an array literal or a `${ }` is text
    /// of its word, as bash reads it.
    #[test]
    fn test_words_keep_word_text_whole() {
        assert_eq!(word_texts("arr=(a b c) git"), vec!["arr=(a b c)", "git"]);
        assert_eq!(
            word_texts("ls ${x:- a b} @(c d)e f"),
            vec!["ls", "${x:- a b}", "@(c d)e", "f"]
        );
        assert_eq!(
            word_texts("declare -a a+=(1 2) ls"),
            vec!["declare", "-a", "a+=(1 2)", "ls"]
        );
        assert_eq!(
            shell_split("git log !(a b) x"),
            vec!["git", "log", "!(a b)", "x"]
        );
        // A subshell's blanks, and a function's, still separate words.
        assert_eq!(word_texts("(ls a)"), vec!["(ls", "a)"]);
        assert_eq!(word_texts("f () { ls; }"), vec!["f", "()", "{", "ls;", "}"]);
    }

    /// Each word carries its span and the text that span names.
    #[test]
    fn test_words_carry_their_span_and_text() {
        let cmd = "FOO='a b' git  *.rs";
        let found = words(cmd, &tokenize(cmd));
        assert_eq!(
            found.iter().map(|w| (w.start, w.end)).collect::<Vec<_>>(),
            vec![(0, 9), (10, 13), (15, 19)]
        );
        for word in &found {
            assert_eq!(word.text, &cmd[word.start..word.end]);
        }
    }

    /// A word is the text as typed, quotes and escapes included: a caller that reads it as a
    /// value resolves it first.
    #[test]
    fn test_words_keep_quotes_until_resolved() {
        let cmd = r#"golangci-lint --config "a path/x.yml" run"#;
        let found = words(cmd, &tokenize(cmd));
        assert_eq!(found[2].text, r#""a path/x.yml""#);
        assert_eq!(resolve_word_text(found[2].text), "a path/x.yml");

        let escaped = r"golangci-lint --config=a\ b run";
        let found = words(escaped, &tokenize(escaped));
        assert_eq!(found[1].text, r"--config=a\ b");
        assert_eq!(resolve_word_text(found[1].text), "--config=a b");
    }

    /// Nothing here should panic or lose a byte, however the quoting ends.
    #[test]
    fn test_words_survive_unfinished_quoting() {
        for cmd in ["echo 'abc", "echo \"abc", "echo abc\\", "'", "\\"] {
            for word in words(cmd, &tokenize(cmd)) {
                assert!(
                    word.start < word.end && word.end <= cmd.len(),
                    "bad span in {cmd:?}"
                );
                assert!(cmd.is_char_boundary(word.start) && cmd.is_char_boundary(word.end));
            }
        }
    }

    /// An ANSI-C quote ends at the first `'` no `\` escapes, as in bash, so a word
    /// holding one runs to its closing quote. A plain single quote ends at its
    /// first `'`, which is what `$$'…'` (a parameter and then a plain quote), an
    /// escaped `$` and a `$'` inside double quotes are.
    #[test]
    fn test_ansi_c_quote_ends_at_the_first_unescaped_quote() {
        for (cmd, expected) in [
            ("D=$'a\\'b' git status", vec!["D=$'a\\'b'", "git", "status"]),
            ("D=$'a\\\\' git status", vec!["D=$'a\\\\'", "git", "status"]),
            ("D=$'é\\'b c' git", vec!["D=$'é\\'b c'", "git"]),
            ("D=$'a\\'b'", vec!["D=$'a\\'b'"]),
            ("$'a\\'b' $'c\\'d'", vec!["$'a\\'b'", "$'c\\'d'"]),
            ("D=$'ab' git status", vec!["D=$'ab'", "git", "status"]),
            ("D='a\\' git status", vec!["D='a\\'", "git", "status"]),
            ("D=$$'a\\' git status", vec!["D=$$'a\\'", "git", "status"]),
            ("D=\\$'a\\' git status", vec!["D=\\$'a\\'", "git", "status"]),
            (
                "D=\"$'a\\'\" git status",
                vec!["D=\"$'a\\'\"", "git", "status"],
            ),
        ] {
            assert_eq!(word_texts(cmd), expected, "{cmd:?}");
            for token in tokenize(cmd) {
                assert_eq!(&cmd[token.offset..token.end()], token.value, "{cmd:?}");
            }
        }
    }

    /// The legacy segmenters this module replaced read an ANSI-C quote as a plain
    /// one and ended it at `\'`; the corpus test above leaves that line out, and
    /// the segmentation here is bash's.
    #[test]
    fn test_split_ends_a_segment_after_an_ansi_c_quote_holding_an_escaped_quote() {
        assert_eq!(
            split_for_permissions("echo $'\\''; git status"),
            vec!["echo $'\\''", "git status"]
        );
    }

    /// Every token is a slice of the input, and together they are all of it.
    #[test]
    fn test_tokens_tile_their_input() {
        for cmd in [
            "git status",
            "  a  &&\tb || c ;; d |& e\n",
            "FOO=1 2>&1 >>out <&3 &>/dev/null $HOME ${X} *.rs",
            "echo 'a b' \"c\\\"d\" e\\ f \\",
            "git status\r\ngit log\rx\x0b\u{a0}y",
            "echo 'unterminated",
            "café;;&fin",
        ] {
            let tokens = tokenize(cmd);
            let mut at = 0;
            for tok in &tokens {
                assert_eq!(tok.offset, at, "gap before {tok:?} in {cmd:?}");
                assert_eq!(tok.value, &cmd[tok.offset..tok.end()]);
                at = tok.end();
            }
            assert_eq!(at, cmd.len(), "tokens stop short in {cmd:?}");
        }
    }

    #[test]
    fn test_sep_carries_the_exact_blank_bytes() {
        let seps: Vec<&str> = tokenize("a \t b\tc")
            .into_iter()
            .filter(|t| t.kind == TokenKind::Sep)
            .map(|t| t.value)
            .collect();
        assert_eq!(seps, vec![" \t ", "\t"]);
    }

    /// On text without a comment, a lex at a base is `tokenize` with its offsets
    /// moved, and nothing else.
    #[test]
    fn test_tokenize_variants_agree_with_tokenize() {
        for input in [
            "git status && ls -la\n  cargo test 2>&1 | grep x",
            "a\r\n\tb\x0bc \u{a0}d",
            "",
            "echo 'a  b' \"c\td\" $(x)",
        ] {
            let full = tokenize(input);
            let shifted: Vec<Token<'_>> = full
                .iter()
                .map(|t| Token {
                    offset: t.offset + 7,
                    ..*t
                })
                .collect();
            assert_eq!(lex(input, 7, Vec::new()), shifted, "{input:?}");
        }
        assert_eq!(
            split_ifs(" a\t\tb\r \x0bc\n").collect::<Vec<_>>(),
            vec!["a", "b\r", "\x0bc"]
        );
        assert_eq!(squeeze_blanks("pm \t\n ls "), "pm ls");
    }

    /// A command ends where its last word does. An escaped or quoted blank is
    /// part of that word, so only a bare blank is trimmed.
    #[test]
    fn test_trimmed_text_ends_at_the_last_word() {
        for (input, expected) in [
            ("  git status \t\n", "git status"),
            ("head\\ ", "head\\ "),
            ("cat f\\ \t", "cat f\\ "),
            ("cat f\\\t", "cat f\\\t"),
            ("echo 'a ", "echo 'a "),
            ("echo \"a\t\"  ", "echo \"a\t\""),
            ("ls \x0b", "ls \x0b"),
            (" \t\n", ""),
            ("", ""),
        ] {
            let (trimmed, tokens) = tokenize_trimmed(input);
            assert_eq!(trimmed, expected, "{input:?}");
            assert_eq!(tokens, tokenize(trimmed), "{input:?}");
        }

        let cmd = "a | head\\  ; b";
        let tokens = tokenize(cmd);
        let pipe_end = cmd.find('|').expect("pipe") + 1;
        let semi = cmd.find(';').expect("semicolon");
        let start = tokens.partition_point(|t| t.offset < pipe_end);
        let stop = tokens.partition_point(|t| t.offset < semi);
        assert_eq!(
            content_span(&tokens[start..stop]).map(|(from, to)| &cmd[from..to]),
            Some("head\\ ")
        );
        assert_eq!(content_span(&[]), None);
    }

    /// The tokens that are not blanks, as `(kind, value)`.
    fn non_blank(cmd: &str) -> Vec<(TokenKind, &str)> {
        tokenize(cmd)
            .into_iter()
            .filter(|t| !t.is_blank())
            .map(|t| (t.kind, t.value))
            .collect()
    }

    #[test]
    fn test_simple_command() {
        let tokens = tokenize("git status");
        assert_eq!(
            tokens.iter().map(|t| (t.kind, t.value)).collect::<Vec<_>>(),
            vec![
                (TokenKind::Arg, "git"),
                (TokenKind::Sep, " "),
                (TokenKind::Arg, "status")
            ]
        );
    }

    #[test]
    fn test_command_with_args() {
        let values: Vec<&str> = non_blank("git commit -m message")
            .into_iter()
            .map(|(_, v)| v)
            .collect();
        assert_eq!(values, vec!["git", "commit", "-m", "message"]);
    }

    #[test]
    fn test_quoted_operator_not_split() {
        let tokens = tokenize(r#"git commit -m "Fix && Bug""#);
        assert!(
            !tokens
                .iter()
                .any(|t| matches!(t.kind, TokenKind::Operator) && t.value == "&&")
        );
        assert!(tokens.iter().any(|t| t.value.contains("Fix && Bug")));
    }

    #[test]
    fn test_single_quoted_string() {
        let tokens = tokenize("echo 'hello world'");
        assert!(tokens.iter().any(|t| t.value == "'hello world'"));
    }

    #[test]
    fn test_double_quoted_string() {
        let tokens = tokenize(r#"echo "hello world""#);
        assert!(tokens.iter().any(|t| t.value == "\"hello world\""));
    }

    #[test]
    fn test_empty_quoted_string() {
        let tokens = tokenize("echo \"\"");
        assert!(tokens.iter().any(|t| t.value == "\"\""));
    }

    #[test]
    fn test_nested_quotes() {
        let tokens = tokenize(r#"echo "outer 'inner' outer""#);
        assert!(tokens.iter().any(|t| t.value.contains("'inner'")));
    }

    #[test]
    fn test_escaped_space() {
        let tokens = tokenize("echo hello\\ world");
        assert!(tokens.iter().any(|t| t.value.contains("hello")));
    }

    #[test]
    fn test_backslash_in_single_quotes() {
        let tokens = tokenize(r#"echo 'hello\nworld'"#);
        assert!(tokens.iter().any(|t| t.value.contains(r"\n")));
    }

    #[test]
    fn test_escaped_quote_in_double() {
        let tokens = tokenize(r#"echo "hello\"world""#);
        assert!(tokens.iter().any(|t| t.value.contains("hello")));
    }

    #[test]
    fn test_empty_input() {
        assert!(tokenize("").is_empty());
    }

    #[test]
    fn test_whitespace_only() {
        assert!(non_blank("   ").is_empty());
    }

    #[test]
    fn test_unclosed_single_quote() {
        let tokens = tokenize("'unclosed");
        assert!(!tokens.is_empty());
    }

    #[test]
    fn test_unclosed_double_quote() {
        let tokens = tokenize("\"unclosed");
        assert!(!tokens.is_empty());
    }

    #[test]
    fn test_unicode_preservation() {
        let tokens = tokenize("echo \"héllo wörld\"");
        assert!(tokens.iter().any(|t| t.value.contains("héllo")));
    }

    #[test]
    fn test_multiple_spaces() {
        let tokens = tokenize("git   status");
        assert_eq!(tokens.len(), 3);
        assert_eq!(tokens[1].value, "   ");
    }

    #[test]
    fn test_leading_trailing_spaces() {
        assert_eq!(non_blank("  git status  ").len(), 2);
    }

    #[test]
    fn test_and_operator() {
        let tokens = tokenize("cmd1 && cmd2");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Operator && t.value == "&&")
        );
    }

    #[test]
    fn test_or_operator() {
        let tokens = tokenize("cmd1 || cmd2");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Operator && t.value == "||")
        );
    }

    #[test]
    fn test_semicolon() {
        let tokens = tokenize("cmd1 ; cmd2");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Operator && t.value == ";")
        );
    }

    #[test]
    fn test_multiple_and() {
        let tokens = tokenize("a && b && c");
        let ops: Vec<_> = tokens
            .iter()
            .filter(|t| t.kind == TokenKind::Operator)
            .collect();
        assert_eq!(ops.len(), 2);
    }

    #[test]
    fn test_mixed_operators() {
        let tokens = tokenize("a && b || c");
        let ops: Vec<_> = tokens
            .iter()
            .filter(|t| t.kind == TokenKind::Operator)
            .collect();
        assert_eq!(ops.len(), 2);
    }

    #[test]
    fn test_operator_at_start() {
        let tokens = tokenize("&& cmd");
        assert!(tokens.iter().any(|t| t.value == "&&"));
    }

    #[test]
    fn test_operator_at_end() {
        let tokens = tokenize("cmd &&");
        assert!(tokens.iter().any(|t| t.value == "&&"));
    }

    #[test]
    fn test_pipe_detection() {
        let tokens = tokenize("cat file | grep pattern");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Pipe(PipeKind::Stdout))
        );
    }

    #[test]
    fn test_stderr_pipe_is_atomic() {
        let tokens = tokenize("cargo test |& grep FAILED");
        let pipes: Vec<_> = tokens
            .iter()
            .filter(|token| matches!(token.kind, TokenKind::Pipe(_)))
            .collect();

        assert_eq!(pipes.len(), 1);
        assert_eq!(pipes[0].kind, TokenKind::Pipe(PipeKind::StdoutAndStderr));
        assert_eq!(pipes[0].value, "|&");
        assert!(
            !tokens
                .iter()
                .any(|token| token.kind == TokenKind::Shellism && token.value == "&")
        );
        assert_eq!(
            split_for_permissions("cargo test |& grep FAILED"),
            vec!["cargo test", "grep FAILED"]
        );
    }

    #[test]
    fn test_quoted_pipe_not_pipe() {
        let tokens = tokenize("\"a|b\"");
        assert!(!tokens.iter().any(|t| matches!(t.kind, TokenKind::Pipe(_))));
    }

    #[test]
    fn test_multiple_pipes() {
        let tokens = tokenize("a | b | c");
        let pipes: Vec<_> = tokens
            .iter()
            .filter(|t| matches!(t.kind, TokenKind::Pipe(_)))
            .collect();
        assert_eq!(pipes.len(), 2);
    }

    #[test]
    fn test_glob_detection() {
        let tokens = tokenize("ls *.rs");
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Shellism));
    }

    #[test]
    fn test_quoted_glob_not_shellism() {
        let tokens = tokenize("echo \"*.txt\"");
        assert!(!tokens.iter().any(|t| t.kind == TokenKind::Shellism));
    }

    #[test]
    fn test_simple_var_is_arg() {
        let tokens = tokenize("echo $HOME");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Arg && t.value == "$HOME"),
            "Simple $VAR must be Arg — shell expands at execution time"
        );
        assert!(
            !tokens.iter().any(|t| t.kind == TokenKind::Shellism),
            "No Shellism expected for simple $VAR"
        );
    }

    #[test]
    fn test_simple_var_enables_native_routing() {
        let tokens = tokenize("git log $BRANCH");
        assert!(
            !tokens.iter().any(|t| t.kind == TokenKind::Shellism),
            "git log $BRANCH must have no Shellism"
        );
    }

    #[test]
    fn test_dollar_subshell_stays_shellism() {
        let tokens = tokenize("echo $(date)");
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Shellism));
    }

    #[test]
    fn test_dollar_brace_stays_shellism() {
        let tokens = tokenize("echo ${HOME}");
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Shellism));
    }

    #[test]
    fn test_dollar_special_vars_stay_shellism() {
        for s in &["echo $?", "echo $$", "echo $!"] {
            let tokens = tokenize(s);
            assert!(
                tokens.iter().any(|t| t.kind == TokenKind::Shellism),
                "{} should produce Shellism",
                s
            );
        }
    }

    #[test]
    fn test_dollar_digit_stays_shellism() {
        let tokens = tokenize("echo $1");
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Shellism));
    }

    #[test]
    fn test_quoted_variable_not_shellism() {
        let tokens = tokenize("echo \"$HOME\"");
        assert!(!tokens.iter().any(|t| t.kind == TokenKind::Shellism));
    }

    #[test]
    fn test_backtick_substitution() {
        let tokens = tokenize("echo `date`");
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Shellism));
    }

    #[test]
    fn test_subshell_detection() {
        let tokens = tokenize("echo $(date)");
        let shellisms: Vec<_> = tokens
            .iter()
            .filter(|t| t.kind == TokenKind::Shellism)
            .collect();
        assert!(!shellisms.is_empty());
    }

    #[test]
    fn test_brace_expansion() {
        let tokens = tokenize("echo {a,b}.txt");
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Shellism));
    }

    #[test]
    fn test_escaped_glob() {
        let tokens = tokenize("echo \\*.txt");
        assert!(
            !tokens
                .iter()
                .any(|t| t.kind == TokenKind::Shellism && t.value == "*")
        );
    }

    #[test]
    fn test_redirect_out() {
        let tokens = tokenize("cmd > file");
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Redirect));
    }

    #[test]
    fn test_redirect_append() {
        let tokens = tokenize("cmd >> file");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == ">>")
        );
    }

    #[test]
    fn test_redirect_in() {
        let tokens = tokenize("cmd < file");
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Redirect));
    }

    #[test]
    fn test_redirect_stderr() {
        let tokens = tokenize("cmd 2> file");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value.starts_with("2>"))
        );
    }

    #[test]
    fn test_redirect_stderr_no_space() {
        let tokens = tokenize("cmd 2>/dev/null");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == "2>")
        );
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Arg && t.value == "/dev/null")
        );
    }

    #[test]
    fn test_redirect_dev_null() {
        let tokens = tokenize("cmd > /dev/null");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == ">")
        );
    }

    #[test]
    fn test_redirect_2_to_1_single_token() {
        let tokens = tokenize("cmd 2>&1");
        assert_eq!(tokens.len(), 3);
        assert_eq!(tokens[2].kind, TokenKind::Redirect);
        assert_eq!(tokens[2].value, "2>&1");
        assert!(
            !tokens
                .iter()
                .any(|t| t.kind == TokenKind::Shellism && t.value == "&")
        );
    }

    #[test]
    fn test_redirect_1_to_2_single_token() {
        let tokens = tokenize("cmd 1>&2");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == "1>&2")
        );
    }

    #[test]
    fn test_redirect_fd_close() {
        let tokens = tokenize("cmd 2>&-");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == "2>&-")
        );
    }

    #[test]
    fn test_redirect_shorthand_dup() {
        let tokens = tokenize("cmd >&2");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == ">&2")
        );
    }

    #[test]
    fn test_redirect_amp_gt() {
        let tokens = tokenize("cmd &>/dev/null");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == "&>")
        );
    }

    #[test]
    fn test_redirect_amp_gt_gt() {
        let tokens = tokenize("cmd &>>/dev/null");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == "&>>")
        );
    }

    #[test]
    fn test_combined_redirect_chain() {
        let tokens = tokenize("cmd > /dev/null 2>&1");
        let redirects: Vec<_> = tokens
            .iter()
            .filter(|t| t.kind == TokenKind::Redirect)
            .collect();
        assert_eq!(redirects.len(), 2);
        assert_eq!(redirects[0].value, ">");
        assert_eq!(redirects[1].value, "2>&1");
    }

    #[test]
    fn test_redirect_append_to_file() {
        let tokens = tokenize("echo hello >> /tmp/output.txt");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == ">>")
        );
    }

    #[test]
    fn test_redirect_heredoc_marker() {
        let tokens = tokenize("cat <<EOF");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == "<<")
        );
    }

    #[test]
    fn test_redirect_2_to_1_with_pipe() {
        let tokens = tokenize("cargo test 2>&1 | head");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == "2>&1")
        );
        assert!(tokens.iter().any(|t| matches!(t.kind, TokenKind::Pipe(_))));
    }

    #[test]
    fn test_redirect_2_to_1_with_and() {
        let tokens = tokenize("cargo test 2>&1 && echo done");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == "2>&1")
        );
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Operator && t.value == "&&")
        );
    }

    #[test]
    fn test_exclamation_is_shellism() {
        let tokens = tokenize("if ! grep -q pattern file; then echo missing; fi");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Shellism && t.value == "!")
        );
    }

    #[test]
    fn test_background_job_is_shellism() {
        let tokens = tokenize("sleep 10 &");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Shellism && t.value == "&")
        );
    }

    #[test]
    fn test_background_not_confused_with_amp_redirect() {
        let tokens = tokenize("cargo test &>/dev/null");
        assert!(
            !tokens
                .iter()
                .any(|t| t.kind == TokenKind::Shellism && t.value == "&")
        );
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Redirect));
    }

    #[test]
    fn test_semicolon_no_space() {
        let tokens = tokenize("git status;cargo test");
        assert_eq!(
            tokens
                .iter()
                .filter(|t| t.kind == TokenKind::Operator)
                .count(),
            1
        );
        assert_eq!(
            tokens.iter().filter(|t| t.kind == TokenKind::Arg).count(),
            4
        );
    }

    #[test]
    fn test_offset_tracking() {
        let offsets: Vec<usize> = tokenize("a && b").iter().map(|t| t.offset).collect();
        assert_eq!(offsets, vec![0, 1, 2, 4, 5]);
    }

    #[test]
    fn test_offset_segment_extraction() {
        let cmd = "git add . && cargo test";
        let tokens = tokenize(cmd);
        let op = tokens
            .iter()
            .find(|t| t.kind == TokenKind::Operator)
            .unwrap();
        let left = trim_ifs(&cmd[..op.offset]);
        let right = trim_ifs(&cmd[op.end()..]);
        assert_eq!(left, "git add .");
        assert_eq!(right, "cargo test");
    }

    #[test]
    fn test_env_prefix_is_arg() {
        let tokens = tokenize("GIT_SSH_COMMAND=ssh git push");
        assert_eq!(tokens[0].kind, TokenKind::Arg);
        assert_eq!(tokens[0].value, "GIT_SSH_COMMAND=ssh");
    }

    #[test]
    fn test_complex_compound() {
        let tokens = tokenize("cargo fmt --all && cargo clippy --all-targets && cargo test");
        let operators: Vec<_> = tokens
            .iter()
            .filter(|t| t.kind == TokenKind::Operator)
            .collect();
        assert_eq!(operators.len(), 2);
        assert!(operators.iter().all(|t| t.value == "&&"));
    }

    #[test]
    fn test_find_pipe_xargs() {
        let tokens = tokenize("find . -name '*.rs' | xargs grep 'fn run'");
        let pipe_idx = tokens
            .iter()
            .position(|t| matches!(t.kind, TokenKind::Pipe(_)))
            .unwrap();
        assert!(pipe_idx > 0);
        let before_pipe: Vec<_> = tokens[..pipe_idx]
            .iter()
            .filter(|t| t.kind == TokenKind::Arg)
            .collect();
        assert!(before_pipe.iter().any(|t| t.value == "find"));
    }

    #[test]
    fn test_fd_redirect_needs_adjacent_digit() {
        let tokens = tokenize("echo 2 > file");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Arg && t.value == "2")
        );
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == ">")
        );
    }

    #[test]
    fn test_fd_redirect_no_space() {
        let tokens = tokenize("echo 2>file");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Redirect && t.value == "2>")
        );
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Arg && t.value == "file")
        );
    }

    #[test]
    fn test_shell_split_simple() {
        assert_eq!(
            shell_split("head -50 file.php"),
            vec!["head", "-50", "file.php"]
        );
    }

    #[test]
    fn test_shell_split_double_quotes() {
        assert_eq!(
            shell_split(r#"git log --format="%H %s""#),
            vec!["git", "log", "--format=%H %s"]
        );
    }

    #[test]
    fn test_shell_split_single_quotes() {
        assert_eq!(
            shell_split("grep -r 'hello world' ."),
            vec!["grep", "-r", "hello world", "."]
        );
    }

    #[test]
    fn test_shell_split_single_word() {
        assert_eq!(shell_split("ls"), vec!["ls"]);
    }

    #[test]
    fn test_shell_split_empty() {
        let result: Vec<String> = shell_split("");
        assert!(result.is_empty());
    }

    #[test]
    fn test_shell_split_backslash_escape() {
        assert_eq!(
            shell_split(r"echo hello\ world"),
            vec!["echo", "hello world"]
        );
    }

    #[test]
    fn test_shell_split_keeps_backslash_in_double_quotes() {
        assert_eq!(
            shell_split(r#""C:\Program Files\rtk.exe" hook codex"#),
            vec![r"C:\Program Files\rtk.exe", "hook", "codex"]
        );
    }

    #[test]
    fn test_shell_split_double_quote_escapes_only_bash_specials() {
        assert_eq!(
            shell_split(r#"echo "a\$b" "a\"b" "a\\b" "a\nb""#),
            vec!["echo", "a$b", "a\"b", r"a\b", r"a\nb"]
        );
    }

    #[test]
    fn test_shell_split_unclosed_quote() {
        let result = shell_split("echo 'hello");
        assert_eq!(result, vec!["echo", "hello"]);
    }

    #[test]
    fn test_shell_split_mixed_quotes() {
        assert_eq!(
            shell_split(r#"echo "it's" 'a "test"'"#),
            vec!["echo", "it's", "a \"test\""]
        );
    }

    #[test]
    fn test_shell_split_tabs() {
        assert_eq!(shell_split("a\tb\tc"), vec!["a", "b", "c"]);
    }

    #[test]
    fn test_shell_split_multiple_spaces() {
        assert_eq!(shell_split("a   b   c"), vec!["a", "b", "c"]);
    }

    #[test]
    fn test_shell_split_coalesces_unquoted_glob_next_to_quoted_segment() {
        // An unquoted metacharacter directly adjacent to a quoted segment
        // (no space between them) stays one word, and shell_split returns it
        // with the quotes stripped.
        assert_eq!(
            shell_split(r#"echo *.yml"quoted end""#),
            vec!["echo", "*.ymlquoted end"]
        );
    }

    #[test]
    fn test_shell_split_splits_on_embedded_newline() {
        // Bash's default $IFS is space/tab/newline, so an embedded unquoted
        // `\n` is a word boundary, same as space or tab.
        assert_eq!(shell_split("a\nb"), vec!["a", "b"]);
    }

    #[test]
    fn test_shell_split_does_not_split_on_nbsp() {
        // U+00A0 (NBSP) has Unicode `White_Space = Y` despite not being part
        // of bash's $IFS — char::is_whitespace() would wrongly treat it as a
        // word boundary. `a\u{a0}b` must stay one word, matching real bash.
        assert_eq!(shell_split("a\u{a0}b"), vec!["a\u{a0}b"]);
    }

    #[test]
    fn test_strip_quotes_double() {
        assert_eq!(strip_quotes("\"hello\""), "hello");
    }

    #[test]
    fn test_strip_quotes_single() {
        assert_eq!(strip_quotes("'hello'"), "hello");
    }

    #[test]
    fn test_strip_quotes_none() {
        assert_eq!(strip_quotes("hello"), "hello");
    }

    #[test]
    fn test_strip_quotes_mismatched() {
        assert_eq!(strip_quotes("\"hello'"), "\"hello'");
    }

    /// `time`'s options are words that run to a blank, an operator, a
    /// redirect, a pipe, `&` or a bracket, compared as written, and a redirect
    /// ends them (bash 5.3: `time -p>x -- echo` runs `--`). The walker reads
    /// them through the same function.
    #[test]
    fn test_reserved_options_read_whole_words_as_bash_reads_them() {
        let time = crate::core::cmdline::bash_grammar::reserved_word("time").expect("time");
        for (cmd, read) in [
            ("time -p x", 1),
            ("time -p -- x", 2),
            ("time -- x", 1),
            ("time -p>out x", 1),
            ("time -->x x", 1),
            ("time -p -->x x", 2),
            ("time -p>out -- x", 1),
            ("time -p >out -- x", 1),
            ("time -p2>out x", 0),
            ("time -p&>out x", 1),
            ("time -p<<<x x", 1),
            ("time -p>>x x", 1),
            ("time -p<x x", 1),
            ("time -p<(true) x", 0),
            ("time -p>(cat) x", 0),
            ("time -p$(echo) x", 0),
            ("time -p{fd}>x x", 0),
            ("time -p>>(cat) x", 1),
            ("time -p >out x", 1),
            ("time -p", 1),
            ("time -p; x", 1),
            ("time -p&& x", 1),
            ("time -p| x", 1),
            ("time \"-p\" x", 0),
            ("time >out -p x", 0),
        ] {
            let tokens = tokenize(cmd);
            assert_eq!(
                reserved_options_read(time, cmd, &tokens, 0).count,
                read,
                "{cmd:?}"
            );
        }
    }

    /// The span of the last option read, where the walker checks a layer can
    /// end: the word `options_read` stopped on is not it.
    #[test]
    fn test_reserved_options_read_spans_the_last_option() {
        let time = crate::core::cmdline::bash_grammar::reserved_word("time").expect("time");
        for (cmd, last) in [
            ("time x", None),
            ("time -p x", Some("-p")),
            ("time -p -p x", Some("-p")),
            ("time -p -- x", Some("--")),
            ("time -- -p x", Some("--")),
            ("time -p", Some("-p")),
            ("time -p >(cat) x", Some("-p")),
            ("time -p>out x", Some("-p")),
        ] {
            let tokens = tokenize(cmd);
            let read = reserved_options_read(time, cmd, &tokens, 0);
            assert_eq!(
                read.last.map(|(start, end)| &cmd[start..end]),
                last,
                "{cmd:?}"
            );
        }
        // `time -p -p x`: the first `-p`, not the second.
        let cmd = "time -p -p x";
        let tokens = tokenize(cmd);
        assert_eq!(
            reserved_options_read(time, cmd, &tokens, 0).last,
            Some((5, 7))
        );
    }

    /// For each token of `cmd` that is not a blank, whether it is outside every
    /// substitution `depth` tracks, and so can end a command.
    fn outside_substitutions(cmd: &str, mut depth: SubstitutionDepth) -> Vec<(String, bool)> {
        tokenize(cmd)
            .iter()
            .filter(|tok| !tok.is_blank())
            .map(|tok| {
                let inside = depth.absorbs(cmd, tok) || depth.is_inside();
                (tok.value.to_string(), !inside)
            })
            .collect()
    }

    #[test]
    fn test_a_backquote_is_a_substitution_only_for_a_walk_that_asks() {
        let cmd = "a `b | c` | d";
        let outside = |depth| {
            outside_substitutions(cmd, depth)
                .into_iter()
                .filter(|(_, outside)| *outside)
                .map(|(value, _)| value)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            outside(SubstitutionDepth::with_backquotes()),
            ["a", "|", "d"]
        );
        assert_eq!(
            outside(SubstitutionDepth::default()),
            ["a", "`", "b", "|", "c", "`", "|", "d"]
        );
        // A quoted or escaped backquote is no token of its own: it opens nothing, so
        // the pipe in the escaped pair is outside, and the one in quotes is no token.
        for (text, pipes) in [("a \"`b | c`\" | d", 1), ("a \\`b | c\\` | d", 2)] {
            let found = outside_substitutions(text, SubstitutionDepth::with_backquotes())
                .into_iter()
                .filter(|(value, outside)| value == "|" && *outside)
                .count();
            assert_eq!(found, pipes, "{text:?}");
        }
    }

    fn classify_texts(cmd: &str) -> Vec<&str> {
        split_for_classify(cmd)
            .into_iter()
            .map(|s| s.text)
            .collect()
    }

    #[test]
    fn test_split_for_classify_through_pipes() {
        assert_eq!(classify_texts("a | b | c"), vec!["a", "b", "c"]);
        assert_eq!(classify_texts("a && b | c ; d"), vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn test_split_for_classify_quoted() {
        assert_eq!(
            classify_texts(r#"echo "a && b" && cargo test"#),
            vec![r#"echo "a && b""#, "cargo test"]
        );
    }

    #[test]
    fn test_split_for_classify_empty() {
        assert!(classify_texts("").is_empty());
        assert!(classify_texts("  ").is_empty());
    }

    // --- contains_unattestable_construct (security) -------------------------

    #[test]
    fn test_fish_dialect_refuses_fish_only_constructs() {
        for script in [
            "git status (pwd)",
            "git status; and cargo test",
            "if test -d src; git status; end",
            "not git status",
            "for f in (ls)\n  echo $f\nend",
        ] {
            assert!(
                contains_unattestable_construct_in(script, ShellDialect::Fish),
                "fish script must not be attested: {script:?}"
            );
        }
    }

    #[test]
    fn test_posix_dialect_keeps_subshells_and_keywords_attestable() {
        // The same shapes are ordinary bash. Flagging them here would drop the
        // rewrite for every command line that merely contains one.
        for cmd in [
            "(cd sub && git status)",
            "git log -20 && (cd www && npm test)",
            "git status; if true; then echo x; fi",
            "cargo build; for f in *.rs; do echo $f; done",
            "git status; and cargo test",
        ] {
            assert!(
                !contains_unattestable_construct(cmd),
                "bash command must stay attestable: {cmd:?}"
            );
        }
    }

    #[test]
    fn test_fish_dialect_refuses_the_stdout_and_stderr_pipe() {
        // `&|` is one fish operator; re-emitted as `& |` it stops parsing.
        for script in ["git status &| cargo test", "git status&|cargo test"] {
            assert!(
                contains_unattestable_construct_in(script, ShellDialect::Fish),
                "fish `&|` must not be attested: {script:?}"
            );
        }
        // A background `&` followed by a separate command is still fine.
        assert!(!contains_unattestable_construct_in(
            "git status & cargo test",
            ShellDialect::Fish
        ));
    }

    /// zsh reads `&|` and `&!` as one operator each — background and disown —
    /// and the rewrite re-emits the two spaced. `cmd & | …` is a parse error
    /// there, and `cmd & ! …` silently becomes a negated command, so a failing
    /// script reports success. Bash has neither operator (`a &| b` is a syntax
    /// error spaced or not), so the Posix dialect keeps the rewrite it had.
    #[test]
    fn test_zsh_dialect_refuses_the_pairs_an_ampersand_opens() {
        for script in [
            "cargo build &| tail -3",
            "cargo build&|tail -3",
            "ls &! ls /nonexistent",
            "ls&!ls /nonexistent",
            "ls &!",
        ] {
            assert!(
                contains_unattestable_construct_in(script, ShellDialect::Zsh),
                "zsh pair must not be attested: {script:?}"
            );
            assert!(
                !contains_unattestable_construct_in(script, ShellDialect::Posix),
                "bash reads no such operator: {script:?}"
            );
        }
        // A background `&` with a command of its own is untouched, and so is a
        // `!` that starts a command rather than following a `&`.
        for script in ["sleep 1 & git status", "! git status", "git status | cat"] {
            assert!(
                !contains_unattestable_construct_in(script, ShellDialect::Zsh),
                "ordinary zsh script must stay attestable: {script:?}"
            );
        }
    }

    #[test]
    fn test_fish_dialect_attests_a_portable_script() {
        assert!(!contains_unattestable_construct_in(
            "git status; cargo test",
            ShellDialect::Fish
        ));
    }

    #[test]
    fn test_unattestable_backtick() {
        assert!(contains_unattestable_construct("git status `whoami`"));
    }

    #[test]
    fn test_unattestable_command_substitution() {
        assert!(contains_unattestable_construct(
            "git log --pretty=$(rm -rf ~)"
        ));
    }

    #[test]
    fn test_unattestable_process_substitution() {
        assert!(contains_unattestable_construct("diff <(secret) <(other)"));
        assert!(contains_unattestable_construct("tee >(cat)"));
    }

    #[test]
    fn test_unattestable_substitution_inside_double_quotes() {
        assert!(contains_unattestable_construct(
            r#"git log --pretty="$(rm -rf ~)""#
        ));
        assert!(contains_unattestable_construct(
            r#"git log --pretty="`rm -rf ~`""#
        ));
        assert!(contains_unattestable_construct(
            r#"git -c x="$(whoami)" status"#
        ));
    }

    #[test]
    fn test_attestable_substitution_inside_single_quotes() {
        assert!(!contains_unattestable_construct("echo '$(rm -rf ~)'"));
        assert!(!contains_unattestable_construct("echo '`whoami`'"));
        assert!(!contains_unattestable_construct(r#"echo "\$(rm -rf ~)""#));
    }

    #[test]
    fn test_unattestable_file_redirects() {
        assert!(contains_unattestable_construct("git log > /tmp/x"));
        // nosemgrep: sensitive-path-reference -- test fixture
        assert!(contains_unattestable_construct("echo evil >> ~/.bashrc"));
        assert!(contains_unattestable_construct("cmd &> /tmp/x"));
        // nosemgrep: sensitive-path-reference -- test fixture
        assert!(contains_unattestable_construct("cat < /etc/passwd"));
        assert!(contains_unattestable_construct("cat << EOF"));
    }

    #[test]
    fn test_unattestable_ampersand_file_redirect() {
        // `>&word` (word not a number) == `>word 2>&1` — a file write.
        assert!(contains_unattestable_construct("git status >& /tmp/evil"));
        // nosemgrep: sensitive-path-reference -- test fixture
        assert!(contains_unattestable_construct("cat x >&~/.bashrc"));
        assert!(contains_unattestable_construct("echo hi 2>& /tmp/evil"));
    }

    #[test]
    fn test_attestable_fd_dup_and_devnull_redirects() {
        assert!(!contains_unattestable_construct("git status 2>&1"));
        assert!(!contains_unattestable_construct("cmd >&2"));
        assert!(!contains_unattestable_construct("cmd 2>&-"));
        assert!(!contains_unattestable_construct("cmd 2>/dev/null"));
        assert!(!contains_unattestable_construct("cmd > /dev/null"));
        assert!(!contains_unattestable_construct("cmd &> /dev/null"));
        assert!(!contains_unattestable_construct("cmd >& /dev/null"));
    }

    #[test]
    fn test_bugfix_issue_3980_heredoc_devnull_not_exempt() {
        // Heredocs with /dev/null as delimiter should be unattestable
        // because /dev/null is the delimiter, not a file target
        assert!(contains_unattestable_construct("git status << /dev/null"));
        assert!(contains_unattestable_construct("git status <</dev/null"));
        assert!(contains_unattestable_construct("git status <<-EOF"));
        assert!(contains_unattestable_construct("git status <<- /dev/null"));
        assert!(contains_unattestable_construct("git status 3<< /dev/null"));
        assert!(contains_unattestable_construct("git status 3<</dev/null"));
        assert!(contains_unattestable_construct("git status 3<<- /dev/null"));
    }

    #[test]
    fn test_attestable_subshell_and_separators() {
        assert!(!contains_unattestable_construct(
            "(git status; cargo build)"
        ));
        assert!(!contains_unattestable_construct(
            "git status && cargo build"
        ));
        assert!(!contains_unattestable_construct("git status; cargo build"));
        assert!(!contains_unattestable_construct("git log | head"));
        assert!(!contains_unattestable_construct("sleep 1 &"));
        assert!(!contains_unattestable_construct("git status\ncargo build"));
    }

    #[test]
    fn test_attestable_variable_expansion() {
        assert!(!contains_unattestable_construct("echo $HOME"));
        assert!(!contains_unattestable_construct("echo ${HOME}"));
        assert!(!contains_unattestable_construct("git status"));
        assert!(!contains_unattestable_construct(""));
    }

    // --- split_for_permissions ---------------------------------------------

    /// `segment()` replaced two hand-rolled walkers. The gate's contract is
    /// still exactly that: over a generated corpus of compound commands it must
    /// return what the walker it replaced returned, because a gate that segments
    /// differently is a gate with different holes.
    ///
    /// The corpus is built from the constructs each walker treats specially,
    /// crossed rather than listed, because the shapes that broke the gate in
    /// practice were spacing variants nobody thought to write out.
    #[test]
    fn test_segment_matches_the_walkers_it_replaced() {
        const COMMANDS: &[&str] = &["ls", "rm -rf /", "git status", "echo a b", ""];
        const JOINERS: &[&str] = &[
            " && ", "&&", " || ", "||", "; ", ";", " | ", "|", " |& ", "|&", " & ", "&", " ;; ",
            ";;", ";&", ";;&", "\n", "\r\n", "\r", " ",
        ];
        const WRAPPERS: &[&str] = &["", "( ", "(", "{ ", "! ", ") ", "} "];
        const REDIRECTS: &[&str] = &[
            "",
            "2>&1 ",
            ">out ",
            "<in ",
            "0<&1 ",
            ">a|",
            "2>/dev/null ",
            ">$HOME/x ",
            "2>&1",
        ];

        let mut corpus: Vec<String> = Vec::new();
        for left in COMMANDS {
            for joiner in JOINERS {
                for right in COMMANDS {
                    corpus.push(format!("{left}{joiner}{right}"));
                    for wrapper in WRAPPERS {
                        corpus.push(format!("{wrapper}{left}{joiner}{right}"));
                    }
                    for redirect in REDIRECTS {
                        corpus.push(format!("{redirect}{left}{joiner}{right}"));
                        corpus.push(format!("{left}{joiner}{redirect}{right}"));
                    }
                }
            }
        }
        // Quoting, escapes and trailing plumbing, which change tokenization
        // rather than segmentation.
        for extra in [
            "echo 'a; b'",
            "echo \"a && b\"",
            "echo a\\;b",
            "cat <<EOF\nls\nEOF",
            "ls 2>&1 | grep x",
            "ls \\\n rm -rf /",
            "case x in a) ls;; esac",
            "  ls  ;  ls  ",
            "café;;fin",
            // Substitutions, which the boundary rules deliberately treat unlike
            // the subshells they look like.
            "echo $(ls)",
            "echo $(ls && rm -rf /)",
            // Process substitution, which the boundary rules treat like `$( )`
            // and which nothing else in this corpus produces.
            "diff <(ls) <(rm -rf /)",
            "tee >(rm -rf /) < in",
            "diff <(ls) && rm -rf /",
            "echo $(cd /tmp && (ls; pwd))",
            "echo $(ls) && rm -rf /",
            "ls $(",
            "ls )",
            "ls $(()) x",
        ] {
            corpus.push(extra.to_string());
        }

        assert!(corpus.len() > 5000, "corpus collapsed to {}", corpus.len());

        for cmd in &corpus {
            assert_eq!(
                split_for_permissions(cmd),
                legacy_segmenters::split_for_permissions_legacy(cmd),
                "permission segmentation changed for {cmd:?}"
            );
            // Classification and the gate agree on every line whose tokens
            // `read_grammar` all reads as command text, once the three things
            // they deliberately differ on are out of the picture: newlines,
            // redirects, and substitutions. Only a `[[ ]]` expression, an
            // arithmetic command, a `case` pattern or word text sets them
            // apart. About a third of the corpus reaches this: the redirect
            // variants are eight of nine and every one of them carries a `<`
            // or `>`. What is left still crosses every joiner with every
            // wrapper. `<(`/`>(` fall out with the redirects, and `$(` is named
            // because it has no angle bracket.
            let tokens = tokenize(trim_ifs(cmd));
            let all_commands = read_grammar(trim_ifs(cmd), &tokens)
                .iter()
                .all(|reading| *reading == Reading::Commands);
            if all_commands && !cmd.contains(['\n', '\r', '>', '<']) && !cmd.contains("$(") {
                assert_eq!(
                    classify_texts(cmd),
                    split_for_permissions(cmd),
                    "classify and the gate disagree on {cmd:?}, which both read as commands"
                );
            }

            // Whatever the policy, a segment is text that was really there, at
            // the span it claims, so a caller splicing by span can never write
            // over a neighbour or quote something nobody typed. This says
            // nothing about *which* text became a segment — gaps are legal,
            // that is where separators live — so the placement cases live in
            // discover/registry.rs's `segmenter_agreement`.
            let trimmed = trim_ifs(cmd);
            let mut furthest = 0;
            for seg in split_for_classify(cmd) {
                assert!(
                    seg.start <= seg.end && seg.end <= trimmed.len(),
                    "span out of range for {cmd:?}"
                );
                assert_eq!(
                    &trimmed[seg.start..seg.end],
                    seg.text,
                    "span does not address its own text for {cmd:?}"
                );
                assert!(!seg.text.is_empty(), "empty segment for {cmd:?}");
                assert!(
                    seg.start >= furthest,
                    "segments overlap or run backwards for {cmd:?}"
                );
                furthest = seg.end;
            }
        }
    }

    /// The spans exist so a caller can splice around a segment instead of
    /// rebuilding it, which is only sound if they address the exact text.
    #[test]
    fn test_segment_spans_address_their_own_text() {
        for cmd in [
            "ls && rm -rf /",
            "  ls  ;  ls  ",
            "café;;fin",
            "(ls; cargo build)",
            "2>&1 ls | grep x",
            "ls\r\nls -la",
        ] {
            let trimmed = trim_ifs(cmd);
            for seg in segment(cmd, Policy::PERMISSIONS)
                .into_iter()
                .chain(split_for_classify(cmd))
            {
                assert_eq!(
                    &trimmed[seg.start..seg.end],
                    seg.text,
                    "span {}..{} does not address {:?} in {cmd:?}",
                    seg.start,
                    seg.end,
                    seg.text
                );
                assert_eq!(trim_ifs(seg.text), seg.text, "segment text was not trimmed");
            }
        }
    }

    /// Each token of `cmd` that is not a blank, with the letter of its
    /// reading: `C` commands, `P` pattern, `E` expression, `W` word text.
    fn read(cmd: &str) -> Vec<(&str, char)> {
        let tokens = tokenize(cmd);
        tokens
            .iter()
            .zip(read_grammar(cmd, &tokens))
            .filter(|(tok, _)| !tok.is_blank())
            .map(|(tok, reading)| {
                let letter = match reading {
                    Reading::Commands => 'C',
                    Reading::Pattern => 'P',
                    Reading::Expression => 'E',
                    Reading::WordText => 'W',
                };
                (tok.value, letter)
            })
            .collect()
    }

    /// The reading of the token spelled `value`, the `nth` one so spelled.
    fn reading_of(cmd: &str, value: &str, nth: usize) -> char {
        read(cmd)
            .into_iter()
            .filter(|(v, _)| *v == value)
            .nth(nth)
            .map(|(_, r)| r)
            .unwrap_or_else(|| panic!("no {value:?} #{nth} in {cmd:?}"))
    }

    #[test]
    fn test_read_grammar_expression_runs_from_open_test_to_its_close() {
        assert_eq!(
            read("[[ -f a || ls ]] && ls"),
            vec![
                ("[[", 'C'),
                ("-f", 'E'),
                ("a", 'E'),
                ("||", 'E'),
                ("ls", 'E'),
                ("]]", 'E'),
                ("&&", 'C'),
                ("ls", 'C'),
            ]
        );
        // Brackets nest, a regex's `|`, `(`, `)` and `&&` belong to it, and a
        // `]]` glued to more text is not the close.
        for cmd in [
            "[[ ( -f a || ( -d b && -e c ) ) ]] || ls",
            "[[(-f a||-d b)]] || ls",
            "[[ $x =~ ^(a|b)$ ]] || ls",
            "[[ $x =~ (a|b)&&c ]] || ls",
            "[[ $x == *]] && y ]] || ls",
        ] {
            let got = read(cmd);
            let close = got.iter().rposition(|(v, _)| *v == "]]").expect("close");
            assert!(
                got[1..=close].iter().all(|(_, r)| *r == 'E'),
                "{cmd:?}: {got:?}"
            );
            assert!(
                got[close + 1..].iter().all(|(_, r)| *r == 'C'),
                "{cmd:?}: {got:?}"
            );
        }
        // With no `]]`, the rest of the line is the expression.
        assert!(
            read("[[ -f a || ls; git status")[1..]
                .iter()
                .all(|(_, r)| *r == 'E')
        );
    }

    /// `[[` opens an expression wherever a command could start, and nowhere
    /// else: after an assignment, a redirect or another word it is an
    /// ordinary word, and so is a quoted `[[`.
    #[test]
    fn test_read_grammar_open_test_only_in_command_position() {
        for cmd in [
            "if [[ a || b ]]; then :; fi",
            "while [[ a || b ]]; do :; done",
            "until [[ a || b ]]; do :; done",
            "if :; then [[ a || b ]]; elif [[ a || b ]]; then :; else [[ a || b ]]; fi",
            "time [[ a || b ]]",
            "ls && [[ a || b ]]",
            "ls | [[ a || b ]]",
            "ls & [[ a || b ]]",
            "( [[ a || b ]] )",
            "f() { [[ a || b ]]; }",
            "function f { [[ a || b ]]; }",
            "case x in x) [[ a || b ]];; esac",
        ] {
            for nth in 0..cmd.matches("||").count() {
                assert_eq!(reading_of(cmd, "||", nth), 'E', "{cmd:?} #{nth}");
            }
        }
        for cmd in [
            "echo [[ a || b ]]",
            "a=1 [[ a || b ]]",
            ">f [[ a || b ]]",
            "\"[[\" a || b ]]",
            "\\[[ a || b ]]",
            "x[[ a || b ]]",
        ] {
            assert_eq!(reading_of(cmd, "||", 0), 'C', "{cmd:?}");
        }
    }

    /// The compound commands of `cmd` whose parts are command lists, as
    /// [`read_nesting`] finds them: the text from the opening word to the
    /// closing one (from the start of the line when it starts inside one, to
    /// its end when it ends inside one), and whether the compound is a
    /// pipeline's stage.
    fn compounds(cmd: &str) -> Vec<(&str, bool)> {
        let tokens = tokenize(cmd);
        read_nesting(cmd, &tokens)
            .compounds
            .iter()
            .map(|span| {
                let from = span.open.map_or(0, |i| tokens[i].offset);
                let to = span.close.map_or(cmd.len(), |i| tokens[i].end());
                (&cmd[from..to], span.piped)
            })
            .collect()
    }

    /// A compound command is a pipeline's stage when a pipe comes right
    /// before its opening word, or right after its closing word and the
    /// redirections behind it. A pipeline inside one of its lists does not
    /// make it one.
    #[test]
    fn test_read_nesting_finds_the_compounds_a_pipe_joins() {
        for (cmd, found) in [
            (
                "for x in a; do git status; git log; done | wc -l",
                vec![("for x in a; do git status; git log; done", true)],
            ),
            (
                "case x in a) git log;; esac | wc -l",
                vec![("case x in a) git log;; esac", true)],
            ),
            (
                "ls | while read y; do git log; done",
                vec![("while read y; do git log; done", true)],
            ),
            (
                "for x in a; do ls; done 2>&1 > out | head",
                vec![("for x in a; do ls; done", true)],
            ),
            (
                "if true; then ls && git log; fi; ls | head",
                vec![("if true; then ls && git log; fi", false)],
            ),
            (
                "case $y in (a|b) git status | head;; esac",
                vec![("case $y in (a|b) git status | head;; esac", false)],
            ),
            (
                "while a; do if b; then c; fi | head; d; done",
                vec![
                    ("if b; then c; fi", true),
                    ("while a; do if b; then c; fi | head; d; done", false),
                ],
            ),
            ("echo done esac fi; ls | head", vec![]),
            ("time git status | head", vec![]),
            (
                "for x in a; do git status; done >out&ls|head",
                vec![("for x in a; do git status; done", false)],
            ),
            (
                "ls && time -p -- while true; do ls; done",
                vec![("while true; do ls; done", false)],
            ),
        ] {
            assert_eq!(compounds(cmd), found, "{cmd:?}");
        }
    }

    /// A line that closes a compound command it did not open, or leaves one
    /// open, says so, with what a pipe joins on its side.
    #[test]
    fn test_read_nesting_keeps_a_compound_the_line_does_not_close() {
        for (cmd, found) in [
            ("ls; done | wc -l", vec![("ls; done", true)]),
            ("ls; done; ls | head", vec![("ls; done", false)]),
            ("ls | while true; do ls", vec![("while true; do ls", true)]),
            ("ls; while true; do ls", vec![("while true; do ls", false)]),
            (
                "done; for x in a; do ls",
                vec![("done", false), ("for x in a; do ls", false)],
            ),
        ] {
            assert_eq!(compounds(cmd), found, "{cmd:?}");
        }
    }

    /// `time`'s options `-p` and `--`, in that order, leave the next word in
    /// command position; any other word after `time` is a command's name.
    #[test]
    fn test_read_grammar_time_options() {
        for cmd in [
            "time -p [[ a || b ]]",
            "time -- [[ a || b ]]",
            "time -p -- [[ a || b ]]",
            "ls && time -p [[ a || b ]]",
        ] {
            assert_eq!(reading_of(cmd, "||", 0), 'E', "{cmd:?}");
        }
        for cmd in [
            "time -- -p [[ a || b ]]",
            "time -p -p [[ a || b ]]",
            "time \"-p\" [[ a || b ]]",
            "time -P [[ a || b ]]",
            "time -p x [[ a || b ]]",
            "echo -p [[ a || b ]]",
        ] {
            assert_eq!(reading_of(cmd, "||", 0), 'C', "{cmd:?}");
        }
    }

    /// Bash reads `time` as reserved only where a pipeline starts. After `|`
    /// or `|&`, and after `coproc`, `time -p` runs the program `time`, and a
    /// `[[` after it is its argument.
    #[test]
    fn test_read_grammar_time_after_a_pipe_is_a_program() {
        for cmd in [
            "ls | time [[ a || b ]]",
            "ls |& time [[ a || b ]]",
            "ls | time -p [[ a || b ]]",
            "ls |\ntime [[ a || b ]]",
            "coproc time -p [[ a || b ]]",
        ] {
            assert_eq!(reading_of(cmd, "||", 0), 'C', "{cmd:?}");
        }
        for cmd in [
            "ls; time [[ a || b ]]",
            "ls && time [[ a || b ]]",
            "ls | (time [[ a || b ]])",
            "ls | if :; then time [[ a || b ]]; fi",
            "time time -p [[ a || b ]]",
        ] {
            assert_eq!(reading_of(cmd, "||", 0), 'E', "{cmd:?}");
        }
    }

    #[test]
    fn test_read_grammar_arithmetic_command() {
        assert_eq!(
            read("(( a || b )) && ls"),
            vec![
                ("(", 'E'),
                ("(", 'E'),
                ("a", 'E'),
                ("||", 'E'),
                ("b", 'E'),
                (")", 'E'),
                (")", 'E'),
                ("&&", 'C'),
                ("ls", 'C'),
            ]
        );
        // Wherever a command could start, `((` opens one, whose brackets nest
        // and whose `;`, `<` and quoted `)` belong to it.
        for cmd in [
            "((a||b))",
            "(( ( a || b ) && c ))",
            "(( a = \"x)\" || b ))",
            "(( a < 3 || b ))",
            "time (( a || b ))",
            "time -p (( a || b ))",
            "if (( a || b )); then :; fi",
            "while (( a || b )); do :; done",
            "ls && (( a || b ))",
            "ls | (( a || b ))",
            "( (( a || b )) )",
            "f() (( a || b ))",
            "function f (( a || b ))",
            "coproc (( a || b ))",
            "case x in x) (( a || b ));; esac",
        ] {
            assert_eq!(reading_of(cmd, "||", 0), 'E', "{cmd:?}");
            assert_eq!(reading_of(cmd, "a", 0), 'E', "{cmd:?}");
        }
        // The `))` ends it: what follows is commands again.
        assert_eq!(reading_of("((a)) || [[ b || c ]]", "||", 0), 'C');
        assert_eq!(reading_of("((a)) || [[ b || c ]]", "||", 1), 'E');
        // A `)` that closes the second `(` with no `)` right after it makes
        // the two brackets subshells, one inside the other.
        for cmd in ["((a) || (b))", "((a); (b)) || c", "(( a ) || b )"] {
            assert!(read(cmd).iter().all(|(_, r)| *r == 'C'), "{cmd:?}");
        }
        // Inside a word, `$((` is an arithmetic expansion, and elsewhere `((`
        // is no command.
        for cmd in [
            "echo $(( a || b ))",
            "x=$((a||b)) || c",
            "echo a (( b || c ))",
        ] {
            assert!(read(cmd).iter().all(|(_, r)| *r == 'C'), "{cmd:?}");
        }
        // With no `)` to close the second `(`, the rest of the line is the
        // expression.
        assert!(read("(( a || b; ls").iter().all(|(_, r)| *r == 'E'));
    }

    /// `for ((init; test; step))` is an arithmetic header, and `do` after it
    /// is in command position. A `((` there that is not arithmetic is a
    /// syntax error, read to the end of the line.
    #[test]
    fn test_read_grammar_arithmetic_for() {
        for cmd in [
            "for ((i=0; i<3 || j; i++)); do [[ a || b ]]; done",
            "for ((i=0;i<3||j;i++)) do [[ a || b ]]; done",
        ] {
            assert_eq!(reading_of(cmd, "||", 0), 'E', "{cmd:?}");
            assert_eq!(reading_of(cmd, ";", 0), 'E', "{cmd:?}");
            assert_eq!(reading_of(cmd, "[[", 0), 'C', "{cmd:?}");
            assert_eq!(reading_of(cmd, "||", 1), 'E', "{cmd:?}");
        }
        assert!(
            read("for ((i=0;i<3;i++) ); do ls; done")[1..]
                .iter()
                .all(|(_, r)| *r == 'E')
        );
        assert_eq!(reading_of("for x in a; do ((x)); done", "x", 1), 'E');
    }

    #[test]
    fn test_read_grammar_case_patterns() {
        assert_eq!(
            read("case $x in a) echo esac ;; (ls|b) ls ;; esac; ls"),
            vec![
                ("case", 'C'),
                ("$x", 'C'),
                ("in", 'C'),
                ("a", 'P'),
                (")", 'P'),
                ("echo", 'C'),
                ("esac", 'C'),
                (";;", 'C'),
                ("(", 'P'),
                ("ls", 'P'),
                ("|", 'P'),
                ("b", 'P'),
                (")", 'P'),
                ("ls", 'C'),
                (";;", 'C'),
                ("esac", 'C'),
                (";", 'C'),
                ("ls", 'C'),
            ]
        );
        // Every terminator starts a pattern, and an extglob's brackets or a
        // substitution sit inside one.
        for (cmd, pattern) in [
            ("case $x in a) :;;& ls) :;; esac", "ls"),
            ("case $x in a) :;& ls) :;; esac", "ls"),
            ("case $x in @(ls|b)) :;; esac", "ls"),
            ("case $x in $(ls)) :;; esac", "ls"),
            ("case in in in) :;; esac", "in"),
            ("case $x in a) :;; esac*) :;; esac", "esac"),
        ] {
            let nth = usize::from(pattern == "in") * 2;
            assert_eq!(reading_of(cmd, pattern, nth), 'P', "{cmd:?}");
            assert_eq!(reading_of(cmd, ":", 0), 'C', "{cmd:?}");
        }
    }

    /// `esac` closes the `case` where a pattern would start and in command
    /// position, and nowhere else: what follows a real close is commands
    /// again, so a `[[` there opens an expression.
    #[test]
    fn test_read_grammar_esac_closes_only_where_bash_reads_it() {
        for cmd in [
            "case $x in esac; [[ a || b ]]",
            "case $x in a) :;; esac; [[ a || b ]]",
            "case $x in a) :; esac; [[ a || b ]]",
            "case $x in a) :;;esac;[[ a || b ]]",
            "(case $x in a) :;; esac) && [[ a || b ]]",
            "case $x in a) case $y in b) :;; esac;; esac; [[ a || b ]]",
        ] {
            assert_eq!(reading_of(cmd, "||", 0), 'E', "{cmd:?}");
        }
        // As an argument, `esac` leaves the `case` open: the next `;;` starts
        // a pattern.
        for cmd in [
            "case $x in a) echo esac;; ls) :;; esac",
            "case $x in a) echo \"esac\" esac;; ls) :;; esac",
        ] {
            assert_eq!(reading_of(cmd, "ls", 0), 'P', "{cmd:?}");
        }
    }

    /// After a compound command's last word (`)`, `}`, `]]`, `))`, `fi`,
    /// `done`, `esac`), after the name of a `for`, `select`, `function` or
    /// `coproc`, and after `name ( )`, bash reads a reserved word and no
    /// command, so a `[[` or `((` behind that word opens an expression.
    #[test]
    fn test_read_grammar_reserved_word_after_a_closer() {
        for cmd in [
            "for x do [[ a || b ]]; done",
            "select x do [[ a || b ]]; done",
            "for x\ndo [[ a || b ]]; done",
            "if (true) then [[ a || b ]]; fi",
            "if [[ c ]] then [[ a || b ]]; fi",
            "while (( 0 )) do [[ a || b ]]; done",
            "until (false) do [[ a || b ]]; done",
            "if :; then :; elif (true) then [[ a || b ]]; fi",
            "coproc NAME [[ a || b ]]",
            "coproc NAME$x [[ a || b ]]",
            "coproc NAME${x} [[ a || b ]]",
            "coproc N{a} [[ a || b ]]",
            "coproc NAME$(x) [[ a || b ]]",
            "function f [[ a || b ]]",
            "function f ( ) [[ a || b ]]",
            "f() [[ a || b ]]",
            "case x in x) (:) esac; [[ a || b ]]",
            "case x in x) [[ c ]] esac; [[ a || b ]]",
            "case x in x) ((1)) esac; [[ a || b ]]",
            "case x in x) if :; then :; fi esac; [[ a || b ]]",
            "case x in x) while :; do :; done esac; [[ a || b ]]",
            "case x in x) case y in y) :;; esac esac; [[ a || b ]]",
        ] {
            assert_eq!(reading_of(cmd, "||", 0), 'E', "{cmd:?}");
        }
        for cmd in [
            "for x do (( a || b )); done",
            "if (true) then (( a || b )); fi",
            "coproc NAME (( a || b ))",
        ] {
            assert_eq!(reading_of(cmd, "||", 0), 'E', "{cmd:?}");
            assert_eq!(reading_of(cmd, "a", 0), 'E', "{cmd:?}");
        }
        // After an array's or a coproc command's words, and after a word
        // that follows a name, no word is reserved.
        for cmd in [
            "arr=(a) [[ a || b ]]",
            "arr=(if a) [[ a || b ]]",
            "coproc ls -l [[ a || b ]]",
            "echo (x) [[ a || b ]]",
        ] {
            assert_eq!(reading_of(cmd, "||", 0), 'C', "{cmd:?}");
        }
    }

    /// A substitution holds a command list of its own, so a `case` inside it
    /// keeps its pattern's `)` and the substitution ends at its own `)`. Its
    /// tokens take the reading around it.
    #[test]
    fn test_read_grammar_substitution_holds_its_own_command_list() {
        assert_eq!(
            read("echo $(case y in b) :;; esac) || [[ a || b ]]"),
            vec![
                ("echo", 'C'),
                ("$", 'C'),
                ("(", 'C'),
                ("case", 'C'),
                ("y", 'C'),
                ("in", 'C'),
                ("b", 'C'),
                (")", 'C'),
                (":", 'C'),
                (";;", 'C'),
                ("esac", 'C'),
                (")", 'C'),
                ("||", 'C'),
                ("[[", 'C'),
                ("a", 'E'),
                ("||", 'E'),
                ("b", 'E'),
                ("]]", 'E'),
            ]
        );
        for (cmd, value, nth, reading) in [
            // The arm after the substitution's arm starts with a pattern.
            (
                "case x in a) echo $(case y in b) :;; esac);; ls) ls;; esac",
                "ls",
                0,
                'P',
            ),
            (
                "case x in a) echo $(case y in b) :;; esac);; ls) ls;; esac",
                "ls",
                1,
                'C',
            ),
            // Inside a pattern or an expression, it takes that reading.
            (
                "case x in $(case y in b) :;; esac)) :;; esac",
                "esac",
                0,
                'P',
            ),
            ("[[ $(case y in b) :;; esac) || a ]] || c", "||", 0, 'E'),
            ("[[ $(case y in b) :;; esac) || a ]] || c", "||", 1, 'C'),
            // Its own subshells, `[[ ]]` and nested substitutions stay in it.
            ("echo $( (a) ; $(b) ) || [[ a || b ]]", "||", 1, 'E'),
            ("echo $([[ a ]]) || [[ a || b ]]", "||", 1, 'E'),
            ("cat <(case y in b) :;; esac) || [[ a || b ]]", "||", 1, 'E'),
            // `$((` is an arithmetic expansion, read to its `))`.
            ("echo $(( (1) + 2 )) || [[ a || b ]]", "||", 1, 'E'),
            ("echo $((a) ) || [[ a || b ]]", "||", 1, 'E'),
        ] {
            assert_eq!(
                reading_of(cmd, value, nth),
                reading,
                "{cmd:?} {value} #{nth}"
            );
        }
    }

    /// The text of each run of tokens read as word text.
    fn word_text_in(cmd: &str) -> Vec<&str> {
        let tokens = tokenize(cmd);
        let readings = read_grammar(cmd, &tokens);
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for (tok, reading) in tokens.iter().zip(readings) {
            if reading != Reading::WordText {
                continue;
            }
            match runs.last_mut() {
                Some((_, end)) if *end == tok.offset => *end = tok.end(),
                _ => runs.push((tok.offset, tok.end())),
            }
        }
        runs.into_iter().map(|(from, to)| &cmd[from..to]).collect()
    }

    /// An extglob group glued to a word or starting one, an array literal and
    /// a `${ }` are word text, from their opening bracket to the one that
    /// closes them. Nothing in them is a command, and nothing in them ends
    /// one.
    #[test]
    fn test_read_grammar_word_text() {
        for (cmd, expected) in [
            ("git !(ls)", vec!["(ls)"]),
            ("ls x@(a;b)&&y", vec!["(a;b)"]),
            ("ls ?((ls))", vec!["((ls))"]),
            ("ls *(a|b) +(c d)", vec!["(a|b)", "(c d)"]),
            ("ls a!(b) c", vec!["(b)"]),
            ("x=(ls; y) z", vec!["(ls; y)"]),
            ("a+=(git status) && ls", vec!["(git status)"]),
            ("declare -a a=(git status)", vec!["(git status)"]),
            ("ls ${x-;ls }; y", vec!["{x-;ls }"]),
            (
                "echo ${x:-a b} ${y+git status}",
                vec!["{x:-a b}", "{y+git status}"],
            ),
            ("echo ${x=ls} ${x?ls}", vec!["{x=ls}", "{x?ls}"]),
            ("ls ${x:-$(a; b) @(c|d)}", vec!["{x:-$(a; b) @(c|d)}"]),
            ("ls @(a|${x-b c})", vec!["(a|${x-b c})"]),
            ("x=(${y-a b} c)", vec!["(${y-a b} c)"]),
            // A `${ }` ends at its first `}`, and a bracket in it is text.
            ("echo ${x-{a}b} && ls", vec!["{x-{a}"]),
            ("echo ${x-a)b} && ls", vec!["{x-a)b}"]),
            // With no closing bracket, the rest of the line is word text.
            ("ls ${x-a", vec!["{x-a"]),
            ("ls @(a b", vec!["(a b"]),
            // A subshell, a function's brackets and a substitution are not
            // word text, nor is quoted or escaped text, which is its word's
            // already.
            ("f() { ls; }", vec![]),
            ("echo $(ls) <(ls)", vec![]),
            ("echo \"${x-;a}\" '@(a b)'", vec![]),
            // Glued to a word, a `(` is its text, whatever the word says.
            ("echo \\@(a) \\${x}", vec!["(a)"]),
            ("echo a==(b)", vec!["(b)"]),
            ("a[(git status)]", vec!["(git status)"]),
        ] {
            assert_eq!(word_text_in(cmd), expected, "{cmd:?}");
        }
        // In a pattern or an expression, word text takes that reading, and
        // a `)`, a `|` or a `]]` in a `${ }` ends nothing.
        assert_eq!(
            read("case $x in ${y:-a)b}) ls;; esac"),
            vec![
                ("case", 'C'),
                ("$x", 'C'),
                ("in", 'C'),
                ("$", 'P'),
                ("{", 'P'),
                ("y:-a", 'P'),
                (")", 'P'),
                ("b", 'P'),
                ("}", 'P'),
                (")", 'P'),
                ("ls", 'C'),
                (";;", 'C'),
                ("esac", 'C'),
            ]
        );
        for (cmd, value, nth, reading) in [
            ("case $x in ${y:-a|b}) ls;; esac", "ls", 0, 'C'),
            ("case $x in ${y-a)b} | c) ls;; esac", "ls", 0, 'C'),
            ("case $x in !(a)) ls;; esac", "ls", 0, 'C'),
            ("[[ ${x- ]] } == a || ls ]] && ls", "||", 0, 'E'),
            ("[[ ${x- ]] } == a || ls ]] && ls", "ls", 0, 'E'),
            ("[[ ${x- ]] } == a || ls ]] && ls", "&&", 0, 'C'),
            ("[[ ${x-)} == a || ls ]] && ls", "ls", 0, 'E'),
            ("[[ ${x-)} == a || ls ]] && ls", "ls", 1, 'C'),
            ("[[ $x == @(a|${y- ]] }) || ls ]] && ls", "ls", 0, 'E'),
            ("[[ $x == !(a) || ls ]] && ls", "&&", 0, 'C'),
        ] {
            assert_eq!(
                reading_of(cmd, value, nth),
                reading,
                "{cmd:?} {value} #{nth}"
            );
        }
        // The reading around word text is unchanged: after it, the command
        // goes on or ends as it would after any word.
        assert_eq!(reading_of("x=(a) [[ b || c ]]", "||", 0), 'C');
        assert_eq!(reading_of("ls @(a) && [[ b || c ]]", "||", 0), 'E');
        assert_eq!(reading_of("case ${x-a b} in a) :;; esac", ":", 0), 'C');
        assert_eq!(reading_of("case ${x-a b} in a) :;; esac", "a", 0), 'P');
        // A substitution inside keeps its own command list, whose tokens take
        // the reading around it.
        assert_eq!(
            reading_of("x=($(case y in b) :;; esac)) && ls", "&&", 0),
            'C'
        );
        assert_eq!(
            reading_of("x=($(case y in b) :;; esac)) && ls", ";;", 0),
            'W'
        );
    }

    /// Each word read where a command starts, as `classify_command` asks.
    #[test]
    fn test_starts_with_grammar() {
        for cmd in [
            "if x",
            "[[(-f x)]]",
            "]]",
            "((x))",
            "((x",
            "esac",
            "time -p x",
        ] {
            assert!(starts_with_grammar(&tokenize(cmd), true), "{cmd:?}");
        }
        for cmd in [
            "\"if\" x",
            "\\if x",
            "donex",
            "((x) )",
            "((x); (y))",
            "( (x))",
            "x",
            "",
        ] {
            assert!(!starts_with_grammar(&tokenize(cmd), true), "{cmd:?}");
        }
        // After `|`, `time` is the program `time`, as `read_grammar` reads
        // it there (`test_read_grammar_time_after_a_pipe_is_a_program`);
        // every other word reads as it does where a pipeline starts.
        for (cmd, grammar) in [
            ("time cargo test", false),
            ("time -p x", false),
            ("if x", true),
            ("[[ x ]]", true),
            ("((x))", true),
        ] {
            assert_eq!(
                starts_with_grammar(&tokenize(cmd), false),
                grammar,
                "{cmd:?}"
            );
        }
    }

    /// A line of many `((`, each where a command starts, is read in linear
    /// time: each `((` asks where its second `(` is closed, and that is
    /// matched once for the whole line, so the brackets looked at stay within
    /// a few per token.
    #[test]
    fn test_read_grammar_deep_nesting_is_linear() {
        let depth = 32_000;
        let cmd = format!("{}ls{}", "(".repeat(depth), ") ".repeat(depth));
        let tokens = tokenize(&cmd);
        let before = PAREN_CHECKS.with(|checks| checks.get());
        let readings = read_grammar(&cmd, &tokens);
        let checks = PAREN_CHECKS.with(|checks| checks.get()) - before;
        assert!(readings.iter().all(|r| *r == Reading::Commands));
        assert!(
            checks <= 4 * tokens.len(),
            "{depth} nested brackets: {checks} bracket checks for {} tokens",
            tokens.len()
        );
    }

    /// Bash's NAME rule, as assignments and array literals read it.
    #[test]
    fn test_assignment_value() {
        for (word, value) in [
            ("a=b", Some("b")),
            ("_x1=", Some("")),
            ("A+=(1)", Some("(1)")),
            ("a==b", Some("=b")),
            ("1a=b", None),
            ("foo-bar=x", None),
            ("\"foo\"=x", None),
            ("a++=b", None),
            ("+=b", None),
            ("=b", None),
            ("a", None),
        ] {
            assert_eq!(assignment_value(word), value, "{word:?}");
        }
        assert_eq!(name_len("ab_1-c"), 4);
        assert_eq!(name_len("1ab"), 0);
    }

    /// The gate's segmenter keeps its own reading: it splits inside an
    /// expression and after a pattern's `)`, where the rewrite does not.
    #[test]
    fn test_read_grammar_leaves_the_gate_segmenter_alone() {
        assert_eq!(
            split_for_permissions("[[ -f a || ls ]]"),
            vec!["[[ -f a", "ls ]]"]
        );
        assert_eq!(
            split_for_permissions("case $x in a) echo esac;; (ls) ls;; esac"),
            vec!["case $x in a", "echo esac", "ls", "ls", "esac"]
        );
    }

    #[test]
    fn test_split_perms_operators() {
        assert_eq!(
            split_for_permissions("git status && cargo build"),
            vec!["git status", "cargo build"]
        );
        assert_eq!(
            split_for_permissions("git status; cargo build"),
            vec!["git status", "cargo build"]
        );
        assert_eq!(
            split_for_permissions("git log | head"),
            vec!["git log", "head"]
        );
    }

    #[test]
    fn test_split_perms_newline() {
        assert_eq!(
            split_for_permissions("git status\ncargo build"),
            vec!["git status", "cargo build"]
        );
    }

    #[test]
    fn test_split_perms_lone_cr_still_splits() {
        assert_eq!(
            split_for_permissions("git status\rrm -rf ~"),
            vec!["git status", "rm -rf ~"]
        );
        // A CRLF pair still splits exactly once, not twice.
        assert_eq!(
            split_for_permissions("git status\r\ncargo build"),
            vec!["git status", "cargo build"]
        );
    }

    #[test]
    fn test_split_perms_lone_cr_inside_quotes_not_split() {
        assert_eq!(
            split_for_permissions("echo 'foo\rbar'"),
            vec!["echo 'foo\rbar'"]
        );
    }

    #[test]
    fn test_split_perms_background_ampersand() {
        assert_eq!(
            split_for_permissions("git status & rm -rf ~"),
            vec!["git status", "rm -rf ~"]
        );
        assert_eq!(split_for_permissions("sleep 1 &"), vec!["sleep 1"]);
    }

    #[test]
    fn test_split_perms_subshell() {
        assert_eq!(
            split_for_permissions("(git status; cargo build)"),
            vec!["git status", "cargo build"]
        );
        assert_eq!(split_for_permissions("((a; b); c)"), vec!["a", "b", "c"]);
    }

    #[test]
    fn test_split_perms_truncates_at_redirect() {
        assert_eq!(split_for_permissions("git status 2>&1"), vec!["git status"]);
        assert_eq!(split_for_permissions("git log > /tmp/x"), vec!["git log"]);
        assert_eq!(
            split_for_permissions("git push --force 2>&1"),
            vec!["git push --force"]
        );
    }

    #[test]
    fn test_split_perms_newline_inside_quotes_not_split() {
        let segments = split_for_permissions("echo 'line1\nline2'");
        assert_eq!(segments.len(), 1);
        assert!(segments[0].starts_with("echo"));
    }

    #[test]
    fn test_split_perms_empty() {
        assert!(split_for_permissions("").is_empty());
        assert!(split_for_permissions("   ").is_empty());
    }

    #[test]
    fn test_newline_token_outside_quotes_only() {
        fn newlines(input: &str) -> Vec<(usize, &str)> {
            tokenize(input)
                .into_iter()
                .filter(|t| t.kind == TokenKind::Newline)
                .map(|t| (t.offset, t.value))
                .collect()
        }
        assert_eq!(newlines("git status\ngit log"), vec![(10, "\n")]);
        assert!(newlines("echo 'line1\nline2'").is_empty());
        // The `\r` of a CRLF is the last byte of the word before the newline.
        assert_eq!(newlines("git status\r\ngit log"), vec![(11, "\n")]);
        // A lone `\r` is never a newline.
        assert!(newlines("git status\rgit log").is_empty());
    }

    #[test]
    fn test_lone_cr_is_not_a_word_boundary() {
        // Bash's default $IFS is space/tab/newline, never CR: a bare `\r` with no
        // following `\n` stays glued into its surrounding word instead of splitting
        // it, matching how real bash tokenizes `git status<CR>git log`.
        assert_eq!(
            word_texts("git status\rgit log"),
            vec!["git", "status\rgit", "log"]
        );
    }

    #[test]
    fn test_crlf_keeps_cr_glued_to_word() {
        assert_eq!(
            word_texts("git status\r\ngit log"),
            vec!["git", "status\r", "git", "log"]
        );
    }
}

#[cfg(test)]
mod legacy_segmenters {
    //! The hand-rolled segmenters `segment()` replaced, kept so the
    //! differential test can prove the replacement changed nothing.
    //!
    //! **Do not edit this module.** It is an oracle, not code: its value is
    //! that it is what shipped before the refactor. Tidying it, or "keeping it
    //! in sync" with `segment()`, leaves the test passing while it stops
    //! proving anything. Delete it outright when the refactor is old enough
    //! that the comparison no longer earns its keep.
    use super::*;

    #[allow(dead_code)]
    pub fn split_for_permissions_legacy(cmd: &str) -> Vec<&str> {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return vec![];
        }

        let tokens = tokenize_inner(trimmed, NewlineMode::Conservative);
        let mut results = Vec::new();
        let mut seg_start: usize = 0;
        let mut seg_end: Option<usize> = None;
        let mut seg_has_text = false;

        let mut i = 0;
        while let Some(tok) = tokens.get(i) {
            let is_boundary = match tok.kind {
                TokenKind::Operator | TokenKind::Pipe(_) => true,
                TokenKind::Shellism => matches!(tok.value.as_str(), "&" | "(" | ")"),
                _ => false,
            };

            if is_boundary {
                let end = seg_end.take().unwrap_or(tok.offset);
                let segment = trimmed[seg_start..end].trim();
                if !segment.is_empty() {
                    results.push(segment);
                }
                seg_start = tok.offset + tok.value.len();
                seg_has_text = false;
            } else if tok.kind == TokenKind::Redirect {
                if !seg_has_text {
                    // A redirect may precede the command it applies to, and that
                    // command still has to reach the deny rules, so step over the
                    // redirect instead of truncating the segment at it.
                    //
                    // The operand runs to the first gap or boundary. `>$HOME/x` is
                    // several tokens but one word, and a boundary ends the operand
                    // even with no gap — in `>a|rm -rf /` the `|` starts the next
                    // command rather than continuing the filename.
                    let mut end = tok.offset + tok.value.len();
                    let mut next = i + 1;
                    while let Some(part) = tokens.get(next) {
                        let ends_operand = matches!(
                            part.kind,
                            TokenKind::Operator | TokenKind::Pipe(_) | TokenKind::Shellism
                        );
                        if part.offset != end || ends_operand {
                            break;
                        }
                        end = part.offset + part.value.len();
                        next += 1;
                    }
                    seg_start = end;
                    i = next;
                    continue;
                } else if seg_end.is_none() {
                    seg_end = Some(tok.offset);
                }
            } else if tok.kind == TokenKind::Arg
                || (tok.kind == TokenKind::Shellism && reserved_word(&tok.value).is_none())
            {
                seg_has_text = true;
            }

            i += 1;
        }

        let end = seg_end.unwrap_or(trimmed.len());
        let tail = trimmed[seg_start..end].trim();
        if !tail.is_empty() {
            results.push(tail);
        }

        results
    }

    #[allow(dead_code)]
    pub fn split_on_operators_legacy(cmd: &str, stop_at_pipe: bool) -> Vec<&str> {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return vec![];
        }

        let tokens = tokenize(trimmed);
        let mut results = Vec::new();
        let mut seg_start: usize = 0;

        for tok in &tokens {
            match tok.kind {
                TokenKind::Operator => {
                    let segment = trimmed[seg_start..tok.offset].trim();
                    if !segment.is_empty() {
                        results.push(segment);
                    }
                    seg_start = tok.offset + tok.value.len();
                }
                TokenKind::Pipe(_) => {
                    let segment = trimmed[seg_start..tok.offset].trim();
                    if !segment.is_empty() {
                        results.push(segment);
                    }
                    if stop_at_pipe {
                        return results;
                    }
                    seg_start = tok.offset + tok.value.len();
                }
                _ => {}
            }
        }

        let tail = trimmed[seg_start..].trim();
        if !tail.is_empty() {
            results.push(tail);
        }

        results
    }

    // The tokenizer the walkers above read, as it shipped with them: frozen for
    // the same reason, so the oracle does not move with the lexer it checks.

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct LegacyToken {
        pub kind: TokenKind,
        pub value: String,
        pub offset: usize,
    }

    #[allow(dead_code)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum NewlineMode {
        None,
        Bash,
        Conservative,
    }

    fn tokenize(input: &str) -> Vec<LegacyToken> {
        tokenize_inner(input, NewlineMode::None)
    }

    fn advance_quote_state(quote: Option<char>, c: char) -> Option<char> {
        match (quote, c) {
            (None, '\'' | '"') => Some(c),
            (Some(q), c) if c == q => None,
            (q, _) => q,
        }
    }

    fn is_word_boundary_whitespace(c: char) -> bool {
        matches!(c, ' ' | '\t' | '\n')
    }

    fn is_crlf_at(bytes: &[u8], i: usize) -> bool {
        bytes.get(i) == Some(&b'\r') && bytes.get(i + 1) == Some(&b'\n')
    }

    fn tokenize_inner(input: &str, newline_mode: NewlineMode) -> Vec<LegacyToken> {
        let mut tokens = Vec::new();
        let mut current = String::new();
        let mut current_start: usize = 0;
        let mut byte_pos: usize = 0;
        let mut chars = input.chars().peekable();
        let mut quote: Option<char> = None;
        let mut escaped = false;

        while let Some(c) = chars.next() {
            let char_len = c.len_utf8();

            if escaped {
                current.push('\\');
                current.push(c);
                byte_pos += char_len;
                escaped = false;
                continue;
            }
            if c == '\\' && quote != Some('\'') {
                escaped = true;
                if current.is_empty() {
                    current_start = byte_pos;
                }
                byte_pos += char_len;
                continue;
            }

            if quote.is_some() || c == '\'' || c == '"' {
                if quote.is_none() && current.is_empty() {
                    current_start = byte_pos;
                }
                quote = advance_quote_state(quote, c);
                current.push(c);
                byte_pos += char_len;
                continue;
            }

            match c {
                '$' => {
                    flush_arg(&mut tokens, &mut current, current_start);
                    let start = byte_pos;
                    byte_pos += char_len;
                    if chars
                        .peek()
                        .is_some_and(|&nc| nc.is_ascii_alphabetic() || nc == '_')
                    {
                        let mut name = String::from("$");
                        while let Some(&nc) = chars.peek() {
                            if !nc.is_ascii_alphanumeric() && nc != '_' {
                                break;
                            }
                            chars.next();
                            byte_pos += nc.len_utf8();
                            name.push(nc);
                        }
                        tokens.push(LegacyToken {
                            kind: TokenKind::Arg,
                            value: name,
                            offset: start,
                        });
                    } else {
                        tokens.push(LegacyToken {
                            kind: TokenKind::Shellism,
                            value: "$".into(),
                            offset: start,
                        });
                    }
                    current_start = byte_pos;
                }
                '*' | '?' | '`' | '(' | ')' | '{' | '}' | '!' => {
                    flush_arg(&mut tokens, &mut current, current_start);
                    tokens.push(LegacyToken {
                        kind: TokenKind::Shellism,
                        value: c.to_string(),
                        offset: byte_pos,
                    });
                    byte_pos += char_len;
                    current_start = byte_pos;
                }
                '|' => {
                    flush_arg(&mut tokens, &mut current, current_start);
                    let start = byte_pos;
                    byte_pos += char_len;
                    if chars.peek() == Some(&'|') {
                        chars.next();
                        byte_pos += 1;
                        tokens.push(LegacyToken {
                            kind: TokenKind::Operator,
                            value: "||".into(),
                            offset: start,
                        });
                    } else if chars.peek() == Some(&'&') {
                        chars.next();
                        byte_pos += 1;
                        tokens.push(LegacyToken {
                            kind: TokenKind::Pipe(PipeKind::StdoutAndStderr),
                            value: "|&".into(),
                            offset: start,
                        });
                    } else {
                        tokens.push(LegacyToken {
                            kind: TokenKind::Pipe(PipeKind::Stdout),
                            value: "|".into(),
                            offset: start,
                        });
                    }
                    current_start = byte_pos;
                }
                ';' => {
                    flush_arg(&mut tokens, &mut current, current_start);
                    let start = byte_pos;
                    let mut val = String::from(";");
                    byte_pos += char_len;
                    // `;;`, `;&` and `;;&` are single `case` terminators. Split
                    // apart, the second half reads as an empty command, and the
                    // rewrite emits `; ;` or `; &` in its place — a syntax error,
                    // or a background job where a fall-through was written.
                    if chars.peek() == Some(&';') {
                        chars.next();
                        byte_pos += 1;
                        val.push(';');
                    }
                    if chars.peek() == Some(&'&') {
                        chars.next();
                        byte_pos += 1;
                        val.push('&');
                    }
                    tokens.push(LegacyToken {
                        kind: TokenKind::Operator,
                        value: val,
                        offset: start,
                    });
                    current_start = byte_pos;
                }
                '&' => {
                    flush_arg(&mut tokens, &mut current, current_start);
                    let start = byte_pos;
                    byte_pos += char_len;
                    if chars.peek() == Some(&'&') {
                        chars.next();
                        byte_pos += 1;
                        tokens.push(LegacyToken {
                            kind: TokenKind::Operator,
                            value: "&&".into(),
                            offset: start,
                        });
                    } else if chars.peek() == Some(&'>') {
                        chars.next();
                        byte_pos += 1;
                        let mut val = String::from("&>");
                        if chars.peek() == Some(&'>') {
                            chars.next();
                            byte_pos += 1;
                            val.push('>');
                        }
                        tokens.push(LegacyToken {
                            kind: TokenKind::Redirect,
                            value: val,
                            offset: start,
                        });
                    } else {
                        tokens.push(LegacyToken {
                            kind: TokenKind::Shellism,
                            value: "&".into(),
                            offset: start,
                        });
                    }
                    current_start = byte_pos;
                }
                '>' => {
                    let fd_prefix =
                        if !current.is_empty() && current.chars().all(|ch| ch.is_ascii_digit()) {
                            Some(std::mem::take(&mut current))
                        } else {
                            flush_arg(&mut tokens, &mut current, current_start);
                            None
                        };
                    let redir_start = if fd_prefix.is_some() {
                        current_start
                    } else {
                        byte_pos
                    };
                    let mut val = fd_prefix.unwrap_or_default();
                    val.push('>');
                    byte_pos += char_len;
                    if chars.peek() == Some(&'>') {
                        chars.next();
                        byte_pos += 1;
                        val.push('>');
                    }
                    if chars.peek() == Some(&'&') {
                        chars.next();
                        byte_pos += 1;
                        val.push('&');
                        while let Some(&nc) = chars.peek() {
                            if !nc.is_ascii_digit() && nc != '-' {
                                break;
                            }
                            chars.next();
                            val.push(nc);
                            byte_pos += nc.len_utf8();
                        }
                    }
                    tokens.push(LegacyToken {
                        kind: TokenKind::Redirect,
                        value: val,
                        offset: redir_start,
                    });
                    current_start = byte_pos;
                }
                '<' => {
                    // A leading fd number belongs to the redirect, as in the `>`
                    // arm: left as its own word it reads as command text, and the
                    // redirect behind it then looks like a trailing one.
                    let fd_prefix =
                        if !current.is_empty() && current.chars().all(|ch| ch.is_ascii_digit()) {
                            Some(std::mem::take(&mut current))
                        } else {
                            flush_arg(&mut tokens, &mut current, current_start);
                            None
                        };
                    let start = if fd_prefix.is_some() {
                        current_start
                    } else {
                        byte_pos
                    };
                    let mut val = fd_prefix.unwrap_or_default();
                    val.push('<');
                    byte_pos += char_len;
                    if chars.peek() == Some(&'<') {
                        chars.next();
                        byte_pos += 1;
                        val.push('<');
                    } else if chars.peek() == Some(&'&') {
                        // `<&N` is one redirection operator, as `>&N` is in the
                        // `>` arm: split apart, its `&` reads as a background
                        // operator and its `N` as a command.
                        chars.next();
                        byte_pos += 1;
                        val.push('&');
                        while let Some(&nc) = chars.peek() {
                            if !nc.is_ascii_digit() && nc != '-' {
                                break;
                            }
                            chars.next();
                            byte_pos += 1;
                            val.push(nc);
                        }
                    }
                    tokens.push(LegacyToken {
                        kind: TokenKind::Redirect,
                        value: val,
                        offset: start,
                    });
                    current_start = byte_pos;
                }
                c @ ('\n' | '\r')
                    if newline_mode != NewlineMode::None
                        && (c == '\n'
                            || newline_mode == NewlineMode::Conservative
                            || is_crlf_at(input.as_bytes(), byte_pos)) =>
                {
                    flush_arg(&mut tokens, &mut current, current_start);
                    tokens.push(LegacyToken {
                        kind: TokenKind::Operator,
                        value: "\n".into(),
                        offset: byte_pos,
                    });
                    byte_pos += char_len;
                    current_start = byte_pos;
                }
                c if is_word_boundary_whitespace(c) => {
                    flush_arg(&mut tokens, &mut current, current_start);
                    byte_pos += c.len_utf8();
                    current_start = byte_pos;
                }
                _ => {
                    if current.is_empty() {
                        current_start = byte_pos;
                    }
                    current.push(c);
                    byte_pos += char_len;
                }
            }
        }

        if escaped {
            current.push('\\');
        }
        flush_arg(&mut tokens, &mut current, current_start);
        tokens
    }

    fn flush_arg(tokens: &mut Vec<LegacyToken>, current: &mut String, offset: usize) {
        if !current.is_empty() {
            tokens.push(LegacyToken {
                kind: TokenKind::Arg,
                value: std::mem::take(current),
                offset,
            });
        }
    }
}
