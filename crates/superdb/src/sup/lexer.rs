//! The SUP lexer.
//!
//! Go source: `sup/lexer.go` and `sup/name.go`.  The lexer reads its input
//! incrementally into a buffer, as Go's does, so a stream of SUP values
//! can be parsed as it arrives.

use std::fmt;
use std::io::{self, Read};

use super::unicode_tables::{DIGIT, LETTER, SPACE};

/// The size of the lexer's first buffer and of each read.
pub(crate) const READ_SIZE: usize = 64 * 1024;
/// The largest token (or lookahead) the lexer buffers.
pub(crate) const MAX_SIZE: usize = 50 * 1024 * 1024;

/// An error of the lexer or the parser.  `Eof` is Go's `io.EOF`, which the
/// parser treats as "no match" in places (Go's `noEOF`).
#[derive(Debug)]
pub(crate) enum LexError {
    Eof,
    UnexpectedEof,
    Overflow,
    Io(io::Error),
    Msg(String),
}

impl fmt::Display for LexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LexError::Eof => f.write_str("EOF"),
            LexError::UnexpectedEof => f.write_str("unexpected EOF"),
            LexError::Overflow => f.write_str("SUP scanner buffer size exceeded"),
            LexError::Io(err) => write!(f, "{err}"),
            LexError::Msg(msg) => f.write_str(msg),
        }
    }
}

pub(crate) type LexResult<T> = std::result::Result<T, LexError>;

/// Go's `noEOF`: maps `Eof` to success with the default value.
pub(crate) fn no_eof<T: Default>(r: LexResult<T>) -> LexResult<T> {
    match r {
        Err(LexError::Eof) => Ok(T::default()),
        r => r,
    }
}

pub(crate) fn msg<T>(s: impl Into<String>) -> LexResult<T> {
    Err(LexError::Msg(s.into()))
}

fn in_table(table: &[(u32, u32)], c: char) -> bool {
    let c = c as u32;
    table
        .binary_search_by(|&(lo, hi)| {
            if hi < c {
                std::cmp::Ordering::Less
            } else if lo > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Go's `unicode.IsLetter`.
pub(crate) fn is_letter(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphabetic();
    }
    in_table(LETTER, c)
}

/// Go's `unicode.IsDigit`.
pub(crate) fn is_digit(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_digit();
    }
    in_table(DIGIT, c)
}

/// Go's `unicode.IsSpace`.
pub(crate) fn is_space(c: char) -> bool {
    in_table(SPACE, c)
}

/// Go's `IsIdentifier`: a name that SUP writes without quotes as a field
/// name or enum symbol.
pub fn is_identifier(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut first = true;
    for c in s.chars() {
        if !id_char(c) && (first || !is_digit(c)) {
            return false;
        }
        first = false;
    }
    true
}

pub(crate) fn id_char(c: char) -> bool {
    is_letter(c) || c == '_' || c == '$'
}

/// Go's `IsTypeName`: a name that SUP writes without quotes as a type
/// name.  (The empty string is one, as in Go.)
pub fn is_type_name(s: &str) -> bool {
    for (k, c) in s.chars().enumerate() {
        if !type_char(c) {
            return false;
        }
        if k == 0 && is_digit(c) {
            return false;
        }
    }
    true
}

pub(crate) fn type_char(c: char) -> bool {
    id_char(c) || is_digit(c) || c == '.'
}

fn is_newline(c: char) -> bool {
    matches!(
        c,
        '\u{a}' | '\u{b}' | '\u{c}' | '\u{d}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Go's `utf8.FullRune`.
fn full_rune(p: &[u8]) -> bool {
    let Some(&b0) = p.first() else {
        return false;
    };
    let (n, lo, hi) = match b0 {
        0x00..=0x7f => return true,
        0xc2..=0xdf => (2, 0x80, 0xbf),
        0xe0 => (3, 0xa0, 0xbf),
        0xe1..=0xec | 0xee..=0xef => (3, 0x80, 0xbf),
        0xed => (3, 0x80, 0x9f),
        0xf0 => (4, 0x90, 0xbf),
        0xf1..=0xf3 => (4, 0x80, 0xbf),
        0xf4 => (4, 0x80, 0x8f),
        // Invalid: decodes as one byte.
        _ => return true,
    };
    if p.len() >= n {
        return true;
    }
    if p.len() > 1 && !(lo..=hi).contains(&p[1]) {
        return true;
    }
    if p.len() > 2 && !(0x80..=0xbf).contains(&p[2]) {
        return true;
    }
    false
}

/// Go's `utf8.DecodeRune`: the first rune of `p` and its width, or
/// U+FFFD and 1 for an invalid encoding.
pub(crate) fn decode_rune(p: &[u8]) -> (char, usize) {
    let n = match p.first() {
        None => return (char::REPLACEMENT_CHARACTER, 0),
        Some(0x00..=0x7f) => return (p[0] as char, 1),
        Some(0xc2..=0xdf) => 2,
        Some(0xe0..=0xef) => 3,
        Some(0xf0..=0xf4) => 4,
        _ => return (char::REPLACEMENT_CHARACTER, 1),
    };
    match p.get(..n).map(std::str::from_utf8) {
        Some(Ok(s)) => (s.chars().next().unwrap(), n),
        _ => (char::REPLACEMENT_CHARACTER, 1),
    }
}

/// Go's `Unhex`.
pub(crate) fn unhex(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 255,
    }
}

pub(crate) struct Lexer<'r> {
    reader: Box<dyn Read + Send + 'r>,
    buf: Vec<u8>,
    /// The cursor is `buf[pos..end]`.
    pos: usize,
    end: usize,
    pub(crate) line: usize,
}

impl<'r> Lexer<'r> {
    pub(crate) fn new(reader: impl Read + Send + 'r) -> Lexer<'r> {
        Lexer {
            reader: Box::new(reader),
            buf: vec![0; READ_SIZE],
            pos: 0,
            end: 0,
            line: 1,
        }
    }

    pub(crate) fn cursor(&self) -> &[u8] {
        &self.buf[self.pos..self.end]
    }

    /// Reads input until the cursor holds `n` bytes or the input ends.  It
    /// returns `Eof` if it read nothing.  (Go's `fill` reads `n` bytes
    /// beyond the cursor into a buffer that may be too small for them,
    /// which fails with "short buffer" on a token longer than 64 KiB; see
    /// port/DIVERGENCES.md.)
    fn fill(&mut self, n: usize) -> LexResult<()> {
        if n > MAX_SIZE {
            return Err(LexError::Overflow);
        }
        let remaining = self.end - self.pos;
        if n > self.buf.len() {
            let mut size = READ_SIZE;
            while size < n {
                size *= 2;
            }
            let mut buf = vec![0; size];
            buf[..remaining].copy_from_slice(&self.buf[self.pos..self.end]);
            self.buf = buf;
        } else if self.pos > 0 {
            self.buf.copy_within(self.pos..self.end, 0);
        }
        self.pos = 0;
        self.end = remaining;
        let mut got = 0;
        while self.end < n {
            match self.reader.read(&mut self.buf[self.end..]) {
                Ok(0) => break,
                Ok(k) => {
                    got += k;
                    self.end += k;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(LexError::Io(err)),
            }
        }
        if got == 0 {
            return Err(LexError::Eof);
        }
        Ok(())
    }

    pub(crate) fn check(&mut self, n: usize) -> LexResult<()> {
        if self.end - self.pos < n {
            self.fill(n)?;
            if self.end - self.pos < n {
                return Err(LexError::UnexpectedEof);
            }
        }
        Ok(())
    }

    pub(crate) fn skip(&mut self, n: usize) -> LexResult<()> {
        self.check(n)?;
        self.line += self.cursor()[..n].iter().filter(|&&b| b == b'\n').count();
        self.pos += n;
        Ok(())
    }

    pub(crate) fn peek_byte(&mut self) -> LexResult<u8> {
        self.check(1)?;
        Ok(self.cursor()[0])
    }

    /// Go's `peek`: the next `n` bytes, or nothing if fewer are left.
    /// Go returns nothing only if the input ended before the read that
    /// came up short, so its result depends on how the input arrives
    /// (port/DIVERGENCES.md); here fewer than `n` bytes is nothing,
    /// however they were read.
    pub(crate) fn peek(&mut self, n: usize) -> LexResult<Vec<u8>> {
        match self.check(n) {
            Ok(()) => Ok(self.cursor()[..n].to_vec()),
            Err(LexError::Eof | LexError::UnexpectedEof) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Go's `match`: skips white space and matches `b`.
    pub(crate) fn match_byte(&mut self, b: u8) -> LexResult<bool> {
        self.skip_space()?;
        self.match_tight(b)
    }

    pub(crate) fn match_tight(&mut self, b: u8) -> LexResult<bool> {
        self.check(1)?;
        if self.cursor()[0] == b {
            self.skip(1)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn match_bytes_tight(&mut self, b: &[u8]) -> LexResult<bool> {
        self.check(b.len())?;
        let ok = &self.cursor()[..b.len()] == b;
        if ok {
            self.skip(b.len())?;
        }
        Ok(ok)
    }

    fn read_byte(&mut self) -> LexResult<u8> {
        self.check(1)?;
        let b = self.cursor()[0];
        self.pos += 1;
        if b == b'\n' {
            self.line += 1;
        }
        Ok(b)
    }

    pub(crate) fn peek_rune(&mut self) -> LexResult<(char, usize)> {
        if !full_rune(self.cursor()) {
            let err = self.fill(self.end - self.pos + 4);
            if self.end == self.pos {
                return Err(err.err().unwrap_or(LexError::Eof));
            }
        }
        Ok(decode_rune(self.cursor()))
    }

    pub(crate) fn skip_space(&mut self) -> LexResult<()> {
        loop {
            let (r, n) = self.peek_rune()?;
            if is_space(r) {
                self.skip(n)?;
                continue;
            }
            if r == '/' {
                if self.match_bytes_tight(b"//")? {
                    self.skip_line()?;
                    continue;
                }
                if self.match_bytes_tight(b"/*")? {
                    self.skip_multi_line()?;
                    continue;
                }
            }
            return Ok(());
        }
    }

    fn skip_line(&mut self) -> LexResult<()> {
        loop {
            let (r, n) = self.peek_rune()?;
            self.skip(n)?;
            if is_newline(r) {
                return Ok(());
            }
        }
    }

    fn skip_multi_line(&mut self) -> LexResult<()> {
        loop {
            let mut b = self.read_byte()?;
            while b == b'*' {
                b = self.read_byte()?;
                if b == b'/' {
                    return Ok(());
                }
            }
        }
    }

    /// Go's `scanString`: scans a quoted string after its opening quote,
    /// up to but not including its closing quote.
    pub(crate) fn scan_string(&mut self) -> LexResult<String> {
        let mut s = Vec::new();
        loop {
            let c = self.peek_byte()?;
            if c == b'"' {
                // Only ASCII was written.
                return Ok(String::from_utf8(s).unwrap());
            }
            if c >= 0x80 {
                let bytes = self.scan_to_close_quote(Vec::new())?;
                return parse_string_bytes(s, &bytes);
            }
            self.skip(1)?;
            if c == b'\n' {
                return msg("unescaped line break");
            }
            let mut c = c;
            if c == b'\\' {
                c = match self.read_byte() {
                    Ok(c) => c,
                    Err(LexError::Eof) => return msg("no end quote"),
                    Err(err) => return Err(err),
                };
                c = match c {
                    b'u' => {
                        let bytes = self.scan_to_close_quote(b"\\u".to_vec())?;
                        return parse_string_bytes(s, &bytes);
                    }
                    b'"' | b'\\' | b'/' => c,
                    b'b' => 8,
                    b'f' => 12,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    _ => return msg(format!("illegal escape (\\{})", c as char)),
                };
            }
            s.push(c);
        }
    }

    /// Go's `scanToCloseQuote`.
    fn scan_to_close_quote(&mut self, mut b: Vec<u8>) -> LexResult<Vec<u8>> {
        loop {
            let mut c = self.peek_byte()?;
            if c == b'"' {
                return Ok(b);
            }
            self.skip(1)?;
            if c == b'\\' {
                b.push(b'\\');
                c = self.read_byte()?;
            }
            b.push(c);
        }
    }

    /// Go's `scanTypeName`.
    pub(crate) fn scan_type_name(&mut self) -> LexResult<String> {
        if no_eof(self.match_byte(b'"'))? {
            return match self.scan_string() {
                Ok(s) => {
                    self.skip(1)?;
                    Ok(s)
                }
                Err(LexError::Eof) => Ok(String::new()),
                Err(err) => Err(err),
            };
        }
        let mut s = String::new();
        loop {
            let (r, n) = match self.peek_rune() {
                Ok(rn) => rn,
                Err(LexError::Eof) => return Ok(s),
                Err(err) => return Err(err),
            };
            if !type_char(r) {
                return Ok(s);
            }
            s.push(r);
            self.skip(n)?;
        }
    }

    pub(crate) fn scan_identifier(&mut self) -> LexResult<String> {
        let s = self.scan_type_name()?;
        if !is_identifier(&s) {
            return msg("malformed identifier");
        }
        Ok(s)
    }

    /// Go's `peekPrimitive`: the longest primitive literal at the cursor,
    /// which the cursor isn't advanced past.  It may be empty.
    ///
    /// Like Go, it first buffers the input up to the next space or comma,
    /// but it also stops at a bracket, brace, parenthesis, quote, `|`, `<`,
    /// or `>`, none of which is in a primitive literal.  (Go doesn't, so it
    /// takes time quadratic in the nesting of, e.g., `error(error(...))`.)
    pub(crate) fn peek_primitive(&mut self) -> LexResult<String> {
        let mut off = 0;
        let mut err = None;
        loop {
            if let Err(e) = self.check(off + 4) {
                err = Some(e);
                break;
            }
            let (r, n) = decode_rune(&self.cursor()[off..]);
            if is_space(r)
                || matches!(
                    r,
                    ',' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '`' | '|' | '<' | '>'
                )
            {
                break;
            }
            off += n;
        }
        match err {
            None | Some(LexError::Eof) | Some(LexError::UnexpectedEof) => {}
            Some(err) => return Err(err),
        }
        if self.cursor().is_empty() {
            return Err(LexError::Eof);
        }
        let cursor = self.cursor();
        let m = match_primitive(cursor);
        let m = ip6_trim(m, cursor);
        // The match is ASCII.
        Ok(String::from_utf8(cursor[..m].to_vec()).unwrap())
    }
}

/// Go's `parseStringBytes`: decodes the escapes in `bytes`, appending to
/// `s`.
///
/// Go mishandles UTF-16 surrogates here (port/DIVERGENCES.md): it panics
/// on a high surrogate at the end of a string, drops a lone high surrogate
/// and the six bytes after it, and fails on any surrogate in a string that
/// doesn't start with an escape.  This decodes a surrogate pair as one
/// rune and a lone surrogate as U+FFFD, as Go's encoding/json does.
fn parse_string_bytes(s: Vec<u8>, bytes: &[u8]) -> LexResult<String> {
    // s is ASCII.
    let mut b = String::from_utf8(s).unwrap();
    let mut k = 0;
    while k < bytes.len() {
        let c = bytes[k];
        if c == b'\\' {
            k += 1;
            // The string scanner reads the byte after a backslash.
            let c = bytes[k];
            match c {
                b'"' | b'\\' | b'/' | b'\'' => {
                    b.push(c as char);
                    k += 1;
                }
                b'b' => {
                    b.push('\u{8}');
                    k += 1;
                }
                b'f' => {
                    b.push('\u{c}');
                    k += 1;
                }
                b'n' => {
                    b.push('\n');
                    k += 1;
                }
                b'r' => {
                    b.push('\r');
                    k += 1;
                }
                b't' => {
                    b.push('\t');
                    k += 1;
                }
                b'u' => {
                    k += 1;
                    let r = unhex_rune(&bytes[k..])?;
                    k += 4;
                    if (0xd800..0xe000).contains(&r) {
                        // A high surrogate followed by an escaped low
                        // surrogate is a pair.
                        if (0xd800..0xdc00).contains(&r)
                            && bytes.len() >= k + 6
                            && bytes[k] == b'\\'
                            && bytes[k + 1] == b'u'
                        {
                            let r2 = unhex_rune(&bytes[k + 2..])?;
                            if (0xdc00..0xe000).contains(&r2) {
                                let r = 0x10000 + ((r - 0xd800) << 10) + (r2 - 0xdc00);
                                b.push(char::from_u32(r).unwrap());
                                k += 6;
                                continue;
                            }
                        }
                        b.push(char::REPLACEMENT_CHARACTER);
                    } else {
                        b.push(char::from_u32(r).unwrap());
                    }
                }
                _ => return msg(format!("illegal escape (\\{}) in string", c as char)),
            }
        } else if c == b'"' {
            unreachable!("unescaped quote in string");
        } else if c < b' ' {
            return msg("illegal control code");
        } else if c < 0x80 {
            b.push(c as char);
            k += 1;
        } else {
            let (r, n) = decode_rune(&bytes[k..]);
            b.push(r);
            k += n;
        }
    }
    Ok(b)
}

fn unhex_rune(b: &[u8]) -> LexResult<u32> {
    if b.len() < 4 {
        return msg("short \\u escape");
    }
    let r: Vec<u32> = b[..4].iter().map(|&c| u32::from(unhex(c))).collect();
    if r.iter().any(|&d| d > 0xf) {
        return msg("invalid hex digits in \\u escape");
    }
    Ok(r[0] << 12 | r[1] << 8 | r[2] << 4 | r[3])
}

fn is_xdigit(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn run(p: &[u8], f: impl Fn(u8) -> bool) -> usize {
    p.iter().take_while(|&&b| f(b)).count()
}

/// The length of the longest match of Go's `primitiveRE` (with
/// `Longest()`) at the start of `p`, or 0:
///
/// ```text
/// ^(true|false|null|missing|none|NaN|nan|
///   [[:xdigit:]]{8}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{12}|
///   [-+][Ii]nf|[-+0-9Ee./]+|0x[[:xdigit:]]*|
///   ([[:xdigit:]]{0,4}(:[[:xdigit:]]{0,4}){2,}(/[0-9]+)?)|
///   ([-.0-9]+(ns|us|ms|s|m|h|d|w|y))+|
///   ([-.:T\d]+(Z|[-+]\d\d:\d\d)))
/// ```
///
/// Each alternative is anchored, so the longest match is the longest of
/// each alternative's longest match.
pub(crate) fn match_primitive(p: &[u8]) -> usize {
    let mut best = 0;
    for w in [
        &b"true"[..],
        b"false",
        b"null",
        b"missing",
        b"none",
        b"NaN",
        b"nan",
    ] {
        if p.starts_with(w) {
            best = best.max(w.len());
        }
    }
    best = best.max(match_uuid(p));
    if p.len() >= 4
        && matches!(p[0], b'-' | b'+')
        && matches!(p[1], b'I' | b'i')
        && &p[2..4] == b"nf"
    {
        best = best.max(4);
    }
    best = best.max(run(p, |b| {
        matches!(b, b'-' | b'+' | b'0'..=b'9' | b'E' | b'e' | b'.' | b'/')
    }));
    if p.starts_with(b"0x") {
        best = best.max(2 + run(&p[2..], is_xdigit));
    }
    best = best.max(match_ip6(p));
    best = best.max(match_duration(p));
    best = best.max(match_time(p));
    best
}

fn match_uuid(p: &[u8]) -> usize {
    let mut k = 0;
    for (i, n) in [8, 4, 4, 4, 12].into_iter().enumerate() {
        if i > 0 {
            if p.get(k) != Some(&b'-') {
                return 0;
            }
            k += 1;
        }
        if p.len() < k + n || !p[k..k + n].iter().all(|&b| is_xdigit(b)) {
            return 0;
        }
        k += n;
    }
    k
}

/// `[[:xdigit:]]{0,4}(:[[:xdigit:]]{0,4}){2,}(/[0-9]+)?`
fn match_ip6(p: &[u8]) -> usize {
    let first = run(p, is_xdigit);
    if first > 4 {
        return 0;
    }
    let mut k = first;
    let mut groups = 0;
    // Whether the last group ended at the end of its run of hex digits,
    // so the match may continue.
    let mut open = true;
    while open && p.get(k) == Some(&b':') {
        let n = run(&p[k + 1..], is_xdigit);
        if n > 4 {
            open = false;
        }
        k += 1 + n.min(4);
        groups += 1;
    }
    if groups < 2 {
        return 0;
    }
    if open && p.get(k) == Some(&b'/') {
        let n = run(&p[k + 1..], |b| b.is_ascii_digit());
        if n > 0 {
            k += 1 + n;
        }
    }
    k
}

/// `([-.0-9]+(ns|us|ms|s|m|h|d|w|y))+`
fn match_duration(p: &[u8]) -> usize {
    // The ends of the matches found so far; each may continue.
    let mut best = 0;
    let mut frontier = vec![0];
    let mut seen = std::collections::HashSet::new();
    while let Some(start) = frontier.pop() {
        let n = run(&p[start..], |b| matches!(b, b'-' | b'.' | b'0'..=b'9'));
        if n == 0 {
            continue;
        }
        let at = start + n;
        let rest = &p[at..];
        for unit in [&b"ns"[..], b"us", b"ms", b"s", b"m", b"h", b"d", b"w", b"y"] {
            if rest.starts_with(unit) {
                let end = at + unit.len();
                best = best.max(end);
                if seen.insert(end) {
                    frontier.push(end);
                }
            }
        }
    }
    best
}

/// `[-.:T\d]+(Z|[-+]\d\d:\d\d)`
fn match_time(p: &[u8]) -> usize {
    let n = run(p, |b| matches!(b, b'-' | b'.' | b':' | b'T' | b'0'..=b'9'));
    let mut best = 0;
    for k in 1..=n {
        let rest = &p[k..];
        if rest.first() == Some(&b'Z') {
            best = best.max(k + 1);
        }
        if rest.len() >= 6
            && matches!(rest[0], b'-' | b'+')
            && rest[1].is_ascii_digit()
            && rest[2].is_ascii_digit()
            && rest[3] == b':'
            && rest[4].is_ascii_digit()
            && rest[5].is_ascii_digit()
        {
            best = best.max(k + 6);
        }
    }
    best
}

/// Go's `ip6trim`: an IPv6 address can match into a decorator's colons
/// and type name (e.g., `::1::ip`), so a match with a `::` that isn't
/// followed by white space, a colon, a brace, or a bracket is cut at its
/// last `::`.
fn ip6_trim(m: usize, cursor: &[u8]) -> usize {
    if m == 0 {
        return 0;
    }
    let matched = &cursor[..m];
    let Some(colons_at) = matched.windows(2).rposition(|w| w == b"::") else {
        return m;
    };
    if matched.contains(&b'/') {
        return m;
    }
    let follows = &cursor[m..];
    let follow_ok = matches!(
        follows.first(),
        Some(b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r' | b',' | b':' | b'}' | b']')
    );
    if follows.is_empty() || cursor.len() <= colons_at + 2 || follow_ok {
        return m;
    }
    colons_at
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primitive_matches() {
        let cases: &[(&str, &str)] = &[
            ("123 ", "123"),
            ("-1.5e+10,", "-1.5e+10"),
            ("true}", "true"),
            ("1h2m3s]", "1h2m3s"),
            ("1ms", "1ms"),
            ("2020-01-01T00:00:00Z ", "2020-01-01T00:00:00Z"),
            ("2020-01-01T00:00:00-08:00x", "2020-01-01T00:00:00-08:00"),
            ("10.0.0.1/8", "10.0.0.1/8"),
            ("::1", "::1"),
            ("::1::ip", "::1"),
            ("fe80::1:2", "fe80::1:2"),
            ("1::int8", "1"),
            ("0xdeadbeef", "0xdeadbeef"),
            ("+Inf", "+Inf"),
            (
                "123e4567-e89b-12d3-a456-426614174000",
                "123e4567-e89b-12d3-a456-426614174000",
            ),
            ("abc", ""),
        ];
        for (input, want) in cases {
            let m = ip6_trim(match_primitive(input.as_bytes()), input.as_bytes());
            assert_eq!(&input[..m], *want, "{input}");
        }
    }

    #[test]
    fn unicode_classes() {
        assert!(is_letter('é'));
        // U+093E (DEVANAGARI VOWEL SIGN AA) is alphabetic but not a letter.
        assert!('\u{93e}'.is_alphabetic() && !is_letter('\u{93e}'));
        assert!(is_digit('\u{660}'));
        assert!(!is_digit('\u{b2}'));
        assert!(is_space('\u{a0}') && is_space('\u{3000}') && !is_space('x'));
        assert!(is_identifier("a1$_") && !is_identifier("1a") && !is_identifier(""));
        assert!(is_type_name("a.b1") && is_type_name("") && !is_type_name("1a"));
    }
}
