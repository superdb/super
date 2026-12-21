//! JSON as Go's `encoding/json` reads and writes it for the MCP server.
//!
//! The MCP server's messages, its error messages included, are whatever
//! Go's `encoding/json` makes of them, and Go 1.27 implements that
//! package's v1 API on json/v2 (`DefaultOptionsV1`).  A Rust JSON crate
//! would change the bytes: its error messages, how it echoes a request's
//! ID, how it escapes strings, how it matches object keys to fields.  So
//! this module reads and writes JSON as Go does:
//!
//! * [`parse`] checks the syntax of a whole value first, as Go's
//!   `Unmarshal` does under `ReportErrorsWithLegacySemantics`, with
//!   json/v2's error messages as Go's `transformSyntacticError` rewrites
//!   them (e.g., "invalid character 'o' in literal null (expecting
//!   'u')", "unexpected end of JSON input").  It keeps each value's raw
//!   bytes, for Go's `json.RawMessage` fields.
//! * [`Decoder`] decodes an object into a Go struct's fields: a key
//!   matches a field exactly or, failing that, ignoring case (Go's
//!   `MatchCaseInsensitiveNames` with `MatchCaseSensitiveDelimiter`),
//!   duplicate keys are allowed and the last one wins, unknown keys are
//!   ignored, and `null` leaves a field alone.  A value of the wrong kind
//!   is Go's `UnmarshalTypeError`, and the first one is reported.
//! * [`unquote`] decodes a string as Go's `jsonwire.AppendUnquote`: each
//!   byte of invalid UTF-8, and each unpaired surrogate escape, becomes
//!   U+FFFD.
//! * [`J`] is a value to encode as Go's `json.Encoder` does with
//!   `SetEscapeHTML(false)`: struct fields in order, map keys sorted,
//!   U+2028 and U+2029 escaped, `<`, `>` and `&` not.  A raw value (a
//!   `json.RawMessage`) is copied without its whitespace, its strings as
//!   they are but for U+2028 and U+2029 (Go's `PreserveRawStrings`).
//!   [`J::encode_indent`] is `SetIndent("", "  ")`.

use superdb_regexp::unicode::{is_print, is_space};

/// A byte range of the parsed input.
pub type Span = (usize, usize);

/// A parsed JSON value and its bytes in the input.
#[derive(Clone, Debug)]
pub enum Node {
    Null(Span),
    Bool(bool, Span),
    Number(Span),
    /// A string with its quotes.
    String(Span),
    Array(Vec<Node>, Span),
    /// An object's members: each name with its quotes, and its value.
    Object(Vec<(Span, Node)>, Span),
}

impl Node {
    pub fn span(&self) -> Span {
        match self {
            Node::Null(s)
            | Node::Bool(_, s)
            | Node::Number(s)
            | Node::String(s)
            | Node::Array(_, s)
            | Node::Object(_, s) => *s,
        }
    }

    /// The kind of value as Go's `UnmarshalTypeError` names it.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Node::Null(_) => "null",
            Node::Bool(..) => "bool",
            Node::Number(_) => "number",
            Node::String(_) => "string",
            Node::Array(..) => "array",
            Node::Object(..) => "object",
        }
    }
}

/// Go's json/v2 `maxNestingDepth`.
const MAX_DEPTH: usize = 10000;

/// Go's "unexpected end of JSON input".
pub const UNEXPECTED_END: &str = "unexpected end of JSON input";

/// A syntax error: Go's `jsonwire.InvalidTextError` or another of
/// json/v2's errors, as `transformSyntacticError` reports it.
enum SynErr {
    /// The input ended early (`io.ErrUnexpectedEOF`).
    Eof,
    /// An invalid character at the position, and where it was found.
    Char(usize, &'static str),
    /// An invalid escape sequence: its bytes.
    Escape(Span),
    MaxDepth,
}

/// Parses `src`, one JSON value with optional whitespace around it, or
/// returns Go's error message.
pub fn parse(src: &[u8]) -> Result<Node, String> {
    let mut p = Parser { src, pos: 0 };
    p.top().map_err(|e| p.message(e))
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn message(&self, e: SynErr) -> String {
        match e {
            SynErr::Eof => UNEXPECTED_END.into(),
            SynErr::MaxDepth => "exceeded max depth".into(),
            SynErr::Char(pos, where_) => {
                let (_, n) = decode_rune(&self.src[pos..]);
                invalid_text("character", &self.src[pos..pos + n], where_)
            }
            SynErr::Escape((a, b)) => invalid_text("escape sequence", &self.src[a..b], "in string"),
        }
    }

    fn ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\r' | b'\n') = self.src.get(self.pos) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn top(&mut self) -> Result<Node, SynErr> {
        self.ws();
        let Some(c) = self.peek() else {
            return Err(SynErr::Eof);
        };
        // A leading delimiter is an error at the delimiter itself (Go's
        // PeekKind and checkDelim).
        if c == b',' || c == b':' {
            return Err(SynErr::Char(self.pos, "looking for beginning of value"));
        }
        let v = self.value(1)?;
        self.ws();
        if self.pos < self.src.len() {
            return Err(SynErr::Char(self.pos, "after top-level value"));
        }
        Ok(v)
    }

    fn value(&mut self, depth: usize) -> Result<Node, SynErr> {
        let start = self.pos;
        let Some(c) = self.peek() else {
            return Err(SynErr::Eof);
        };
        match c {
            b'n' => {
                self.literal("null")?;
                Ok(Node::Null((start, self.pos)))
            }
            b'f' => {
                self.literal("false")?;
                Ok(Node::Bool(false, (start, self.pos)))
            }
            b't' => {
                self.literal("true")?;
                Ok(Node::Bool(true, (start, self.pos)))
            }
            b'"' => {
                self.string()?;
                Ok(Node::String((start, self.pos)))
            }
            b'-' | b'0'..=b'9' => {
                self.number()?;
                Ok(Node::Number((start, self.pos)))
            }
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            _ => Err(SynErr::Char(start, "looking for beginning of value")),
        }
    }

    /// Go's `jsonwire.ConsumeLiteral`.
    fn literal(&mut self, lit: &'static str) -> Result<(), SynErr> {
        let b = &self.src[self.pos..];
        for (i, &l) in lit.as_bytes().iter().enumerate() {
            match b.get(i) {
                None => return Err(SynErr::Eof),
                Some(&c) if c != l => {
                    return Err(SynErr::Char(self.pos + i, literal_where(lit, i)));
                }
                _ => {}
            }
        }
        self.pos += lit.len();
        Ok(())
    }

    /// Go's `jsonwire.ConsumeStringResumable` without UTF-8 validation
    /// (Go's `AllowInvalidUTF8`).
    fn string(&mut self) -> Result<(), SynErr> {
        let b = self.src;
        let mut n = self.pos + 1;
        loop {
            let Some(&c) = b.get(n) else {
                return Err(SynErr::Eof);
            };
            match c {
                b'"' => {
                    self.pos = n + 1;
                    return Ok(());
                }
                b'\\' => {
                    let Some(&e) = b.get(n + 1) else {
                        return Err(SynErr::Eof);
                    };
                    match e {
                        b'/' | b'"' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't' => n += 2,
                        b'u' => {
                            if b.len() < n + 6 {
                                if has_escaped_utf16_prefix(&b[n..]) {
                                    return Err(SynErr::Eof);
                                }
                                return Err(SynErr::Escape((n, b.len())));
                            }
                            if parse_hex4(&b[n + 2..n + 6]).is_none() {
                                return Err(SynErr::Escape((n, n + 6)));
                            }
                            n += 6;
                        }
                        _ => return Err(SynErr::Escape((n, n + 2))),
                    }
                }
                c if c < 0x20 => return Err(SynErr::Char(n, "in string")),
                c if c < 0x80 => n += 1,
                _ => {
                    let (r, rn) = decode_rune(&b[n..]);
                    if r.is_none() && !full_rune(&b[n..]) {
                        return Err(SynErr::Eof);
                    }
                    n += rn;
                }
            }
        }
    }

    /// Go's `jsonwire.ConsumeNumber`.
    fn number(&mut self) -> Result<(), SynErr> {
        let b = self.src;
        let mut n = self.pos;
        let digit = |n: usize| matches!(b.get(n), Some(b'0'..=b'9'));
        if b.get(n) == Some(&b'-') {
            n += 1;
        }
        match b.get(n) {
            None => return Err(SynErr::Eof),
            Some(b'0') => n += 1,
            Some(b'1'..=b'9') => {
                while digit(n) {
                    n += 1;
                }
            }
            Some(_) => return Err(SynErr::Char(n, "in numeric literal")),
        }
        if b.get(n) == Some(&b'.') {
            n += 1;
            match b.get(n) {
                None => return Err(SynErr::Eof),
                Some(b'0'..=b'9') => {}
                Some(_) => return Err(SynErr::Char(n, "in numeric literal")),
            }
            while digit(n) {
                n += 1;
            }
        }
        if let Some(b'e' | b'E') = b.get(n) {
            n += 1;
            if let Some(b'-' | b'+') = b.get(n) {
                n += 1;
            }
            match b.get(n) {
                None => return Err(SynErr::Eof),
                Some(b'0'..=b'9') => {}
                Some(_) => return Err(SynErr::Char(n, "in numeric literal")),
            }
            while digit(n) {
                n += 1;
            }
        }
        self.pos = n;
        Ok(())
    }

    fn object(&mut self, depth: usize) -> Result<Node, SynErr> {
        let start = self.pos;
        if depth == MAX_DEPTH + 1 {
            return Err(SynErr::MaxDepth);
        }
        self.pos += 1;
        self.ws();
        let mut members = Vec::new();
        match self.peek() {
            None => return Err(SynErr::Eof),
            Some(b'}') => {
                self.pos += 1;
                return Ok(Node::Object(members, (start, self.pos)));
            }
            _ => {}
        }
        loop {
            self.ws();
            let name_start = self.pos;
            match self.peek() {
                None => return Err(SynErr::Eof),
                Some(b'"') => self.string()?,
                Some(_) => {
                    return Err(SynErr::Char(
                        self.pos,
                        "looking for beginning of object key string",
                    ));
                }
            }
            let name = (name_start, self.pos);
            self.ws();
            match self.peek() {
                None => return Err(SynErr::Eof),
                Some(b':') => self.pos += 1,
                Some(_) => return Err(SynErr::Char(self.pos, "after object key")),
            }
            self.ws();
            let v = self.value(depth + 1)?;
            members.push((name, v));
            self.ws();
            match self.peek() {
                None => return Err(SynErr::Eof),
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Node::Object(members, (start, self.pos)));
                }
                Some(_) => return Err(SynErr::Char(self.pos, "after object key:value pair")),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Node, SynErr> {
        let start = self.pos;
        if depth == MAX_DEPTH + 1 {
            return Err(SynErr::MaxDepth);
        }
        self.pos += 1;
        self.ws();
        let mut elems = Vec::new();
        match self.peek() {
            None => return Err(SynErr::Eof),
            Some(b']') => {
                self.pos += 1;
                return Ok(Node::Array(elems, (start, self.pos)));
            }
            _ => {}
        }
        loop {
            self.ws();
            elems.push(self.value(depth + 1)?);
            self.ws();
            match self.peek() {
                None => return Err(SynErr::Eof),
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Node::Array(elems, (start, self.pos)));
                }
                Some(_) => return Err(SynErr::Char(self.pos, "after array element")),
            }
        }
    }
}

/// Where a literal's mismatch is, as Go's `ConsumeLiteral` says it.
fn literal_where(lit: &str, i: usize) -> &'static str {
    match (lit, i) {
        ("null", 1) => "in literal null (expecting 'u')",
        ("null", _) => "in literal null (expecting 'l')",
        ("false", 1) => "in literal false (expecting 'a')",
        ("false", 2) => "in literal false (expecting 'l')",
        ("false", 3) => "in literal false (expecting 's')",
        ("false", _) => "in literal false (expecting 'e')",
        ("true", 1) => "in literal true (expecting 'r')",
        ("true", 2) => "in literal true (expecting 'u')",
        _ => "in literal true (expecting 'e')",
    }
}

/// Go's `jsonwire.InvalidTextError.Error`.
fn invalid_text(label: &str, what: &[u8], where_: &str) -> String {
    let count = rune_count(what);
    let needs_escape = {
        let mut rest = what;
        let mut found = false;
        while !rest.is_empty() {
            let (r, n) = decode_rune(rest);
            match r {
                None | Some('\u{fffd}') | Some('`') => found = true,
                Some(c) if is_space(c) || !is_print(c) => found = true,
                _ => {}
            }
            rest = &rest[n..];
        }
        found
    };
    let what = if count == 1 {
        quote_rune_bytes(what)
    } else if needs_escape {
        superdb_sio::go_quote(what)
    } else {
        format!("`{}`", String::from_utf8_lossy(what))
    };
    let s = format!("invalid {label} {what} {where_}");
    s.trim_end_matches(' ').to_string()
}

/// Go's `jsonwire.QuoteRune`: the first rune of `b` quoted, or `'\xNN'`
/// for an invalid byte.
fn quote_rune_bytes(b: &[u8]) -> String {
    match decode_rune(b) {
        (None, _) => format!("'\\x{:x}'", b[0]),
        (Some(c), _) => quote_rune(c),
    }
}

/// Go's `strconv.QuoteRune`.
pub fn quote_rune(c: char) -> String {
    let body = match c {
        '\'' => "\\'".to_string(),
        '\\' => "\\\\".to_string(),
        c if is_print(c) => c.to_string(),
        '\x07' => "\\a".into(),
        '\x08' => "\\b".into(),
        '\x0c' => "\\f".into(),
        '\n' => "\\n".into(),
        '\r' => "\\r".into(),
        '\t' => "\\t".into(),
        '\x0b' => "\\v".into(),
        c if (c as u32) < 0x20 || c == '\x7f' => format!("\\x{:02x}", c as u32),
        c if (c as u32) < 0x10000 => format!("\\u{:04x}", c as u32),
        c => format!("\\U{:08x}", c as u32),
    };
    format!("'{body}'")
}

/// Go's `hasEscapedUTF16Prefix` (for a first half): whether `b` may be
/// a `\uXXXX` escape cut short by the end of the input.
fn has_escaped_utf16_prefix(b: &[u8]) -> bool {
    b.iter().enumerate().all(|(i, &c)| match i {
        0 => c == b'\\',
        1 => c == b'u',
        2..=5 => c.is_ascii_hexdigit(),
        _ => true,
    })
}

fn parse_hex4(b: &[u8]) -> Option<u16> {
    if b.len() != 4 {
        return None;
    }
    let s = std::str::from_utf8(b).ok()?;
    if !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(s, 16).ok()
}

/// Go's `utf8.DecodeRune`: the first rune of `b` and its length, or
/// `None` and 1 for an invalid byte (or an empty `b`, with length 0).
pub fn decode_rune(b: &[u8]) -> (Option<char>, usize) {
    if b.is_empty() {
        return (None, 0);
    }
    let n = match b[0] {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return (None, 1),
    };
    if b.len() >= n
        && let Ok(s) = std::str::from_utf8(&b[..n])
    {
        return (s.chars().next(), n);
    }
    (None, 1)
}

/// Go's `utf8.FullRune`: whether `b` begins with a full rune or an
/// invalid sequence, rather than the start of a rune cut short.
fn full_rune(b: &[u8]) -> bool {
    let n = match b.first() {
        None => return false,
        Some(0x00..=0x7f) => return true,
        Some(0xc2..=0xdf) => 2,
        Some(0xe0..=0xef) => 3,
        Some(0xf0..=0xf4) => 4,
        Some(_) => return true,
    };
    if b.len() >= n {
        return true;
    }
    // A short sequence is a prefix if each byte so far may continue it.
    for (i, &c) in b.iter().enumerate().skip(1) {
        let (lo, hi) = match (b[0], i) {
            (0xe0, 1) => (0xa0, 0xbf),
            (0xed, 1) => (0x80, 0x9f),
            (0xf0, 1) => (0x90, 0xbf),
            (0xf4, 1) => (0x80, 0x8f),
            _ => (0x80, 0xbf),
        };
        if c < lo || c > hi {
            return true;
        }
    }
    false
}

fn rune_count(b: &[u8]) -> usize {
    let mut rest = b;
    let mut n = 0;
    while !rest.is_empty() {
        rest = &rest[decode_rune(rest).1..];
        n += 1;
    }
    n
}

/// Decodes the JSON string `raw` (with its quotes) as Go's
/// `jsonwire.AppendUnquote`.  `raw` must have parsed.
pub fn unquote(raw: &[u8]) -> String {
    let b = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(b.len());
    let mut n = 0;
    while n < b.len() {
        let c = b[n];
        if c == b'\\' {
            let e = b[n + 1];
            n += 2;
            match e {
                b'b' => out.push('\x08'),
                b'f' => out.push('\x0c'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let v1 = parse_hex4(&b[n..n + 4]).unwrap_or(0) as u32;
                    n += 4;
                    if (0xd800..0xe000).contains(&v1) {
                        // A surrogate half: a valid pair is one rune, else
                        // U+FFFD, and what follows is read anew.
                        let mut r = '\u{fffd}';
                        if v1 < 0xdc00
                            && b.len() >= n + 6
                            && b[n] == b'\\'
                            && b[n + 1] == b'u'
                            && let Some(v2) = parse_hex4(&b[n + 2..n + 6])
                            && (0xdc00..0xe000).contains(&(v2 as u32))
                        {
                            let cp = 0x10000 + ((v1 - 0xd800) << 10) + (v2 as u32 - 0xdc00);
                            r = char::from_u32(cp).unwrap_or('\u{fffd}');
                            n += 6;
                        }
                        out.push(r);
                    } else {
                        out.push(char::from_u32(v1).unwrap_or('\u{fffd}'));
                    }
                }
                e => out.push(e as char),
            }
            continue;
        }
        let (r, rn) = decode_rune(&b[n..]);
        out.push(r.unwrap_or('\u{fffd}'));
        n += rn;
    }
    out
}

/// Go's object key matching under `MatchCaseInsensitiveNames` with
/// `MatchCaseSensitiveDelimiter`: equal after folding case (Go's
/// `foldName`, which maps each rune to the upper case of its lower case).
pub fn fold_equal(a: &str, b: &str) -> bool {
    let fold = |s: &str| -> String {
        s.chars()
            .flat_map(|c| c.to_lowercase())
            .flat_map(|c| c.to_uppercase())
            .collect()
    };
    fold(a) == fold(b)
}

/// The type of a Go struct field, for [`Decoder`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FieldType {
    String,
    Bool,
    /// Go's `int` (or `*int`).
    Int,
    /// `json.RawMessage`: any value.
    Raw,
    /// A field with its own `UnmarshalJSON` (the query tool's `include`),
    /// which gets the value, even `null`.
    Custom,
}

impl FieldType {
    fn go_name(self) -> &'static str {
        match self {
            FieldType::String => "string",
            FieldType::Bool => "bool",
            FieldType::Int => "int",
            FieldType::Raw | FieldType::Custom => "jsontext.Value",
        }
    }
}

/// Decodes a [`FieldType::Custom`] field's raw value (its name and
/// value), failing with its `UnmarshalJSON` error.
pub type CustomDecoder<'d, 'a> = &'d dyn Fn(&str, &'a [u8]) -> Result<(), String>;

/// A decoded field value.
#[derive(Clone, Debug)]
pub enum FieldValue<'a> {
    String(String),
    Bool(bool),
    Int(i64),
    /// The raw bytes of the value (for [`FieldType::Raw`] and
    /// [`FieldType::Custom`]).
    Raw(&'a [u8]),
}

/// An error decoding a value into a Go struct.
#[derive(Clone, Debug)]
pub enum DecodeError {
    /// A syntax error (Go's `SyntaxError`), with its message.
    Syntax(String),
    /// Go's `UnmarshalTypeError`: the JSON value's description (e.g.,
    /// "number" or "number 1.5"), the field's path (empty for the whole
    /// value), and the Go type's name.
    Type {
        value: String,
        field: String,
        go_type: &'static str,
    },
    /// An error from a custom field's `UnmarshalJSON`.
    Custom(String),
}

/// Decodes JSON objects into Go structs, as Go's `json.Unmarshal` does
/// (see the module documentation).
pub struct Decoder<'f> {
    /// The struct's name (Go's `UnmarshalTypeError.Struct`, the root
    /// type's name, empty for an anonymous struct).
    pub struct_name: &'static str,
    /// The struct type's name in `UnmarshalTypeError` messages for a
    /// value that isn't an object.
    pub go_type: &'static str,
    pub fields: &'f [(&'static str, FieldType)],
}

/// The fields a [`Decoder`] set, by index into its field list.
pub struct Decoded<'a> {
    pub values: Vec<Option<FieldValue<'a>>>,
}

impl<'a> Decoded<'a> {
    pub fn string(&self, i: usize) -> String {
        match &self.values[i] {
            Some(FieldValue::String(s)) => s.clone(),
            _ => String::new(),
        }
    }
    pub fn bool(&self, i: usize) -> bool {
        matches!(self.values[i], Some(FieldValue::Bool(true)))
    }
    pub fn int(&self, i: usize) -> Option<i64> {
        match self.values[i] {
            Some(FieldValue::Int(n)) => Some(n),
            _ => None,
        }
    }
    pub fn raw(&self, i: usize) -> Option<&'a [u8]> {
        match self.values[i] {
            Some(FieldValue::Raw(b)) => Some(b),
            _ => None,
        }
    }
}

impl Decoder<'_> {
    /// Go's `json.Unmarshal(src, &v)`.  `custom` decodes a
    /// [`FieldType::Custom`] field's raw value, failing with its
    /// `UnmarshalJSON` error.
    pub fn decode<'a>(
        &self,
        src: &'a [u8],
        custom: CustomDecoder<'_, 'a>,
    ) -> Result<Decoded<'a>, DecodeError> {
        let node = parse(src).map_err(DecodeError::Syntax)?;
        let mut values: Vec<Option<FieldValue<'a>>> = vec![None; self.fields.len()];
        let members = match &node {
            Node::Null(_) => return Ok(Decoded { values }),
            Node::Object(m, _) => m,
            other => {
                return Err(DecodeError::Type {
                    value: other.kind_name().into(),
                    field: String::new(),
                    go_type: self.go_type,
                });
            }
        };
        let mut first_err = None;
        for (name_span, v) in members {
            let name = unquote(&src[name_span.0..name_span.1]);
            let Some(i) = self
                .fields
                .iter()
                .position(|(f, _)| *f == name)
                .or_else(|| self.fields.iter().position(|(f, _)| fold_equal(f, &name)))
            else {
                continue;
            };
            let (fname, ftype) = self.fields[i];
            let raw = &src[v.span().0..v.span().1];
            let res = match (ftype, v) {
                (FieldType::Raw, _) => Ok(Some(FieldValue::Raw(raw))),
                (FieldType::Custom, _) => custom(fname, raw)
                    .map(|_| Some(FieldValue::Raw(raw)))
                    .map_err(DecodeError::Custom),
                (_, Node::Null(_)) => Ok(None),
                (FieldType::String, Node::String(_)) => Ok(Some(FieldValue::String(unquote(raw)))),
                (FieldType::Bool, Node::Bool(b, _)) => Ok(Some(FieldValue::Bool(*b))),
                (FieldType::Int, Node::Number(_)) => match parse_go_int(raw) {
                    Some(n) => Ok(Some(FieldValue::Int(n))),
                    None => Err(DecodeError::Type {
                        value: format!("number {}", String::from_utf8_lossy(raw)),
                        field: pointer_field(&name),
                        go_type: ftype.go_name(),
                    }),
                },
                (_, v) => Err(DecodeError::Type {
                    value: v.kind_name().into(),
                    field: pointer_field(&name),
                    go_type: ftype.go_name(),
                }),
            };
            match res {
                Ok(Some(fv)) => values[i] = Some(fv),
                // null leaves a value alone, except a raw one, which is
                // the bytes "null" (handled above).
                Ok(None) => {}
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(Decoded { values }),
        }
    }

    /// Go's message for a [`DecodeError`] (the error's `Error()`).
    pub fn message(&self, e: &DecodeError) -> String {
        match e {
            DecodeError::Syntax(s) | DecodeError::Custom(s) => s.clone(),
            DecodeError::Type {
                value,
                field,
                go_type,
            } => {
                if field.is_empty() {
                    format!(
                        "json: cannot unmarshal {value} into Go value of type {}",
                        self.go_type
                    )
                } else {
                    format!(
                        "json: cannot unmarshal {value} into Go struct field {}.{field} of type {go_type}",
                        self.struct_name
                    )
                }
            }
        }
    }
}

/// A top-level key as Go's `UnmarshalTypeError.Field` gives it: its JSON
/// pointer token, with `~` and `/` escaped as `~0` and `~1`.
fn pointer_field(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

/// A JSON number as a Go `int`, if it is an integer that fits.
fn parse_go_int(raw: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(raw).ok()?;
    if s.contains(['.', 'e', 'E']) {
        return None;
    }
    s.parse().ok()
}

/// A value to encode as Go's `json.Encoder` does (see the module
/// documentation).
#[derive(Clone, Debug)]
pub enum J {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    /// A raw value (a `json.RawMessage`), which must be valid JSON.
    Raw(Vec<u8>),
    Arr(Vec<J>),
    /// An object with its members in order (a Go struct's fields).
    Obj(Vec<(String, J)>),
}

impl J {
    pub fn str(s: impl Into<String>) -> J {
        J::Str(s.into())
    }

    /// A Go struct: members in the given order.
    pub fn obj<const N: usize>(members: [(&str, J); N]) -> J {
        J::Obj(
            members
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
    }

    /// A Go map: members sorted by key.
    pub fn map<const N: usize>(members: [(&str, J); N]) -> J {
        let mut m: Vec<(String, J)> = members
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        m.sort_by(|a, b| a.0.cmp(&b.0));
        J::Obj(m)
    }

    /// Sorts an object's members by key, as a Go map's.
    pub fn sorted(self) -> J {
        match self {
            J::Obj(mut m) => {
                m.sort_by(|a, b| a.0.cmp(&b.0));
                J::Obj(m)
            }
            j => j,
        }
    }

    pub fn strs<S: AsRef<str>>(list: &[S]) -> J {
        J::Arr(list.iter().map(|s| J::str(s.as_ref())).collect())
    }

    /// The compact encoding (without Go's trailing newline).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write(&mut out, None, 0);
        out
    }

    /// The encoding with `SetIndent("", "  ")` (without the trailing
    /// newline).
    pub fn encode_indent(&self) -> String {
        let mut out = Vec::new();
        self.write(&mut out, Some("  "), 0);
        String::from_utf8(out).expect("JSON is UTF-8")
    }

    fn write(&self, out: &mut Vec<u8>, indent: Option<&str>, depth: usize) {
        let newline = |out: &mut Vec<u8>, depth: usize| {
            if let Some(ind) = indent {
                out.push(b'\n');
                for _ in 0..depth {
                    out.extend_from_slice(ind.as_bytes());
                }
            }
        };
        match self {
            J::Null => out.extend_from_slice(b"null"),
            J::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
            J::Int(n) => out.extend_from_slice(n.to_string().as_bytes()),
            J::Str(s) => quote_into(out, s),
            J::Raw(b) => reformat_raw(out, b),
            J::Arr(a) if a.is_empty() => out.extend_from_slice(b"[]"),
            J::Arr(a) => {
                out.push(b'[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    newline(out, depth + 1);
                    v.write(out, indent, depth + 1);
                }
                newline(out, depth);
                out.push(b']');
            }
            J::Obj(m) if m.is_empty() => out.extend_from_slice(b"{}"),
            J::Obj(m) => {
                out.push(b'{');
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    newline(out, depth + 1);
                    quote_into(out, k);
                    out.push(b':');
                    if indent.is_some() {
                        out.push(b' ');
                    }
                    v.write(out, indent, depth + 1);
                }
                newline(out, depth);
                out.push(b'}');
            }
        }
    }
}

/// Go's `jsonwire.AppendQuote` with `EscapeForJS` and without
/// `EscapeForHTML`.
pub fn quote_into(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    for c in s.chars() {
        match c {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\x08' => out.extend_from_slice(b"\\b"),
            '\x0c' => out.extend_from_slice(b"\\f"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            c if (c as u32) < 0x20 => {
                out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes())
            }
            '\u{2028}' => out.extend_from_slice(b"\\u2028"),
            '\u{2029}' => out.extend_from_slice(b"\\u2029"),
            c => {
                let mut buf = [0; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    out.push(b'"');
}

/// Copies the raw JSON `src` as Go's encoder writes a `json.RawMessage`
/// (`Encoder.WriteValue` with `PreserveRawStrings`): without whitespace
/// between tokens, its strings and numbers as they are but for U+2028 and
/// U+2029, which are escaped.  `src` must be valid JSON.
pub fn reformat_raw(out: &mut Vec<u8>, src: &[u8]) {
    let mut i = 0;
    while i < src.len() {
        let c = src[i];
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'"' => {
                let mut j = i + 1;
                loop {
                    match src[j] {
                        b'"' => break,
                        b'\\' => j += 2,
                        _ => j += 1,
                    }
                }
                let s = &src[i..=j];
                let mut k = 0;
                while k < s.len() {
                    if s[k..].starts_with("\u{2028}".as_bytes()) {
                        out.extend_from_slice(b"\\u2028");
                        k += 3;
                    } else if s[k..].starts_with("\u{2029}".as_bytes()) {
                        out.extend_from_slice(b"\\u2029");
                        k += 3;
                    } else {
                        out.push(s[k]);
                        k += 1;
                    }
                }
                i = j + 1;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
}

/// Go's `bytes.TrimSpace`: `b` without leading and trailing white space
/// (Go's `unicode.IsSpace`, of runes decoded as UTF-8).
pub fn trim_space(b: &[u8]) -> &[u8] {
    let mut start = 0;
    while start < b.len() {
        match decode_rune(&b[start..]) {
            (Some(c), n) if is_space(c) => start += n,
            _ => break,
        }
    }
    let mut end = b.len();
    while end > start {
        // The last rune: back up over continuation bytes.
        let mut s = end - 1;
        while s > start && end - s < 4 && (b[s] & 0xc0) == 0x80 {
            s -= 1;
        }
        match decode_rune(&b[s..end]) {
            (Some(c), n) if n == end - s && is_space(c) => end = s,
            _ => break,
        }
    }
    &b[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(s: &str) -> String {
        parse(s.as_bytes()).unwrap_err()
    }

    /// Go 1.27's messages (checked against Go's `super db mcp`).
    #[test]
    fn syntax_errors() {
        assert_eq!(
            err("not json"),
            "invalid character 'o' in literal null (expecting 'u')"
        );
        assert_eq!(err(r#"{"a":"#), UNEXPECTED_END);
        assert_eq!(err(""), UNEXPECTED_END);
        assert_eq!(err(r#"{"a" 1}"#), "invalid character '1' after object key");
        assert_eq!(
            err(r#"{"a":1,}"#),
            "invalid character '}' looking for beginning of object key string"
        );
        assert_eq!(err("[1 2]"), "invalid character '2' after array element");
        assert_eq!(
            err(r#"{"a":"\x"}"#),
            "invalid escape sequence `\\x` in string"
        );
        assert_eq!(
            err(r#"{"a":"\u12g4"}"#),
            "invalid escape sequence `\\u12g4` in string"
        );
        assert_eq!(
            err(r#"{"a":tru}"#),
            "invalid character '}' in literal true (expecting 'e')"
        );
        assert_eq!(
            err(r#"{"a":-x}"#),
            "invalid character 'x' in numeric literal"
        );
        assert_eq!(
            err(r#"{"a":1.x}"#),
            "invalid character 'x' in numeric literal"
        );
        assert_eq!(
            err(r#"{"a":1ex}"#),
            "invalid character 'x' in numeric literal"
        );
        assert_eq!(err("{\"a\":\"\t\"}"), "invalid character '\\t' in string");
        assert_eq!(
            err(r#"{"a":1} x"#),
            "invalid character 'x' after top-level value"
        );
        assert_eq!(
            parse(b"\xff").unwrap_err(),
            "invalid character '\\xff' looking for beginning of value"
        );
    }

    #[test]
    fn unquoting() {
        assert_eq!(unquote(br#""a\u0041\ud83d\ude00""#), "aA\u{1f600}");
        assert_eq!(unquote(br#""\ud800A""#), "\u{fffd}A");
        assert_eq!(unquote(b"\"x\xffy\""), "x\u{fffd}y");
        assert_eq!(unquote(b"\"\xe2\x82x\""), "\u{fffd}\u{fffd}x");
    }

    #[test]
    fn raw_values() {
        let mut out = Vec::new();
        reformat_raw(&mut out, "[ 1 , {\"b\" :\"\\u0041 \u{2028}\"} ]".as_bytes());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "[1,{\"b\":\"\\u0041 \\u2028\"}]"
        );
    }

    #[test]
    fn trimming() {
        assert_eq!(trim_space(" \t{}\u{a0}\n".as_bytes()), b"{}");
        assert_eq!(trim_space(b"\xff "), b"\xff");
    }

    #[test]
    fn indent() {
        let j = J::Arr(vec![J::obj([("name", J::str("a")), ("x", J::Arr(vec![]))])]);
        assert_eq!(
            j.encode_indent(),
            "[\n  {\n    \"name\": \"a\",\n    \"x\": []\n  }\n]"
        );
        assert_eq!(J::Arr(vec![]).encode_indent(), "[]");
    }
}
