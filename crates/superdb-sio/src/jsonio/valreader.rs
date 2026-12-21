//! Splitting a JSON stream into values (Go's `sio/jsonio/valreader.go`).

use std::io::{self, Read};

use crate::sonic::ERR_EOF;
use crate::sonic::skip::skip_with;

/// The largest value the reader takes, after which it grows no further.
pub(crate) const MAX_SIZE: usize = 512 * 1024 * 1024;

/// The initial size of the read buffer.
pub(crate) const BUF_SIZE: usize = 512 * 1024;

/// Reads a stream of JSON values: values one after another, separated by
/// optional whitespace (so newline-delimited JSON and concatenated JSON
/// both work).  A top-level array is one value.
pub struct ValReader<R> {
    r: R,
    pub(crate) buf: Vec<u8>,
    /// The unread input is `buf[cursor..cursor_end]`.
    cursor: usize,
    cursor_end: usize,
    eof: bool,
    line: usize,
    /// The stack of the skipping state machine.
    stack: Vec<u8>,
}

impl<R: Read> ValReader<R> {
    pub fn new(r: R) -> ValReader<R> {
        ValReader {
            r,
            buf: vec![0; BUF_SIZE],
            cursor: 0,
            cursor_end: 0,
            eof: false,
            line: 0,
            stack: Vec::new(),
        }
    }

    fn cursor(&self) -> &[u8] {
        &self.buf[self.cursor..self.cursor_end]
    }

    /// Returns the bytes of the next value, with the whitespace before it,
    /// or `None` at the end of the input.  (Not an Iterator: the value
    /// borrows the reader's buffer.)
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> io::Result<Option<&[u8]>> {
        self.next_value(true)
    }

    /// Like [`next`](Self::next), but returns `None` rather than read more
    /// input: the next value only if it's in the buffer already, so this
    /// never waits for the input.  `None` doesn't mean the input ended.
    pub fn next_buffered(&mut self) -> io::Result<Option<&[u8]>> {
        self.next_value(false)
    }

    /// True if the input has ended and only whitespace is left unread.
    pub fn at_end(&self) -> bool {
        self.eof && trim_space(self.cursor()).is_empty()
    }

    fn next_value(&mut self, may_fill: bool) -> io::Result<Option<&[u8]>> {
        let mut has_filled = false;
        loop {
            if self.eof && self.cursor().is_empty() {
                return Ok(None);
            }
            let (start, end) = skip_with(&self.buf[self.cursor..self.cursor_end], &mut self.stack);
            // A number ending at the end of the buffer may continue in input
            // not yet read, so read more first.
            let cut_number = start >= 0
                && end == self.cursor().len()
                && !self.eof
                && is_number_start(self.cursor()[start as usize]);
            if start < 0 && invalid_however_continued(self.cursor(), start, end) {
                // Go reads on, up to 512 MiB, before failing.
                return Err(self.parse_error());
            }
            if start < 0 || cut_number {
                if !may_fill && !self.eof {
                    return Ok(None);
                }
                if !has_filled && !self.eof {
                    self.fill()?;
                    has_filled = true;
                    continue;
                }
                if has_filled && !self.eof {
                    // Check whether the buffer is full, in which case the
                    // value may be too large for it.
                    if self.cursor().len() == self.buf.len() {
                        if self.buf.len() < MAX_SIZE {
                            // Go grows the buffer to its largest size at
                            // once; doubling it ends the same way.
                            let size = (self.buf.len() * 2).min(MAX_SIZE);
                            self.buf.resize(size, 0);
                            has_filled = false;
                            continue;
                        }
                        return Err(io::Error::other(format!(
                            "line {}: value exceeded max buffer size",
                            self.line_number()
                        )));
                    }
                }
                if self.eof && !self.cursor().is_empty() && trim_space(self.cursor()).is_empty() {
                    // Only whitespace is left at the end of the input.
                    return Ok(None);
                }
                return Err(self.parse_error());
            }
            let b = self.cursor;
            self.line += count_newlines(&self.buf[b..b + end]);
            self.cursor += end;
            return Ok(Some(&self.buf[b..b + end]));
        }
    }

    /// Moves the unread input to the start of the buffer and reads until
    /// the buffer is full or the input ends.
    fn fill(&mut self) -> io::Result<()> {
        self.buf.copy_within(self.cursor..self.cursor_end, 0);
        let cc = self.cursor_end - self.cursor;
        let mut n = 0;
        // io.ReadFull
        while cc + n < self.buf.len() {
            match self.r.read(&mut self.buf[cc + n..]) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        self.cursor = 0;
        self.cursor_end = cc + n;
        Ok(())
    }

    /// Returns the line number of the read position: of the start of the
    /// bytes the next call to `next` returns, whitespace included.
    pub fn position_line(&self) -> usize {
        self.line + 1
    }

    /// Returns the line number of the next value.
    pub fn line_number(&self) -> usize {
        // The first character of a new line is often a newline, which
        // throws off the line count, so count the newlines before the first
        // non-whitespace character.
        let mut line = self.line;
        if let Some(i) = first_non_whitespace_character(self.cursor()) {
            line += count_newlines(&self.cursor()[..i]);
        }
        line + 1
    }

    fn parse_error(&self) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("line {}: invalid JSON value", self.line_number()),
        )
    }
}

pub(crate) fn first_non_whitespace_character(b: &[u8]) -> Option<usize> {
    b.iter()
        .position(|c| !matches!(c, b' ' | b'\t' | b'\n' | b'\r'))
}

pub(crate) fn count_newlines(b: &[u8]) -> usize {
    b.iter().filter(|&&c| c == b'\n').count()
}

fn is_number_start(c: u8) -> bool {
    c == b'-' || c.is_ascii_digit()
}

/// Whether `skip`'s failure (`ret`, at `pos`) on `b` holds however the
/// input continues after `b`.  It doesn't if `skip` ran out of input, if
/// `b` is only spaces (which Go accepts at the end of the input),
/// perhaps followed by the start of a character that may be one, or if
/// the token it failed on is a number running to the end of `b` (which
/// `skip` reports as invalid, with `pos` just after the number's first
/// byte).
fn invalid_however_continued(b: &[u8], ret: i64, pos: usize) -> bool {
    if ret == -ERR_EOF {
        return false;
    }
    let rest = trim_space(b);
    if rest.is_empty() {
        return false;
    }
    if let Err(e) = std::str::from_utf8(rest)
        && e.valid_up_to() == 0
        && e.error_len().is_none()
    {
        // The start of a character cut off at the end of `b`, which may
        // be a space (e.g., the first byte of U+00A0).
        return false;
    }
    let Some(tok) = pos.checked_sub(1).and_then(|i| b.get(i..)) else {
        return false;
    };
    let number_to_end = tok.first().is_some_and(|&c| is_number_start(c))
        && tok
            .iter()
            .all(|&c| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E'));
    !number_to_end
}

/// Go's `bytes.TrimSpace`, which trims Unicode white space (by
/// `unicode.IsSpace`) from both ends of UTF-8 text.
fn trim_space(mut b: &[u8]) -> &[u8] {
    while let Some((c, n)) = first_rune(b) {
        if !is_unicode_space(c) {
            break;
        }
        b = &b[n..];
    }
    while let Some((c, n)) = last_rune(b) {
        if !is_unicode_space(c) {
            break;
        }
        b = &b[..b.len() - n];
    }
    b
}

/// Go's `unicode.IsSpace`.
fn is_unicode_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{85}' | '\u{a0}'
    ) || (c as u32 > 0xff && c.is_whitespace())
}

/// The first rune of `b` and its length, or `None` if `b` is empty or
/// starts with invalid UTF-8 (which isn't space).
fn first_rune(b: &[u8]) -> Option<(char, usize)> {
    let n = b.len().min(4);
    (1..=n).find_map(|k| {
        std::str::from_utf8(&b[..k])
            .ok()
            .map(|s| (s.chars().next().unwrap(), k))
    })
}

fn last_rune(b: &[u8]) -> Option<(char, usize)> {
    let n = b.len().min(4);
    (1..=n).find_map(|k| {
        std::str::from_utf8(&b[b.len() - k..])
            .ok()
            .map(|s| (s.chars().next().unwrap(), k))
    })
}

#[cfg(test)]
mod tests {
    use crate::sonic::skip::skip;
    // Ported from Go's valreader_test.go.

    use super::*;

    /// Reads `chunks` one per `read`, counting the reads.
    struct Chunks(Vec<&'static [u8]>, usize);

    impl Read for Chunks {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.1 += 1;
            if self.0.is_empty() {
                return Ok(0);
            }
            let c = self.0.remove(0);
            buf[..c.len()].copy_from_slice(c);
            Ok(c.len())
        }
    }

    // next_buffered returns only values whose bytes are read already, and
    // never reads.
    #[test]
    fn next_buffered_never_reads() {
        let mut r = ValReader::new(Chunks(vec![b"1 {\"a\":2} {\"b\"", b":3} 4"], 0));
        assert_eq!(r.next_buffered().unwrap(), None);
        assert_eq!(r.r.1, 0);
        // A fill reads until the buffer is full or the input ends.
        assert_eq!(r.next().unwrap(), Some(&b"1"[..]));
        let reads = r.r.1;
        assert_eq!(r.next_buffered().unwrap(), Some(&b" {\"a\":2}"[..]));
        assert_eq!(r.next_buffered().unwrap(), Some(&b" {\"b\":3}"[..]));
        assert_eq!(r.next_buffered().unwrap(), Some(&b" 4"[..]));
        assert_eq!(r.next_buffered().unwrap(), None);
        assert_eq!(r.r.1, reads);
        assert_eq!(r.next().unwrap(), None);
    }

    fn values(input: &str) -> Vec<String> {
        let mut r = ValReader::new(input.as_bytes());
        let mut vals = Vec::new();
        while let Some(b) = r.next().unwrap() {
            vals.push(String::from_utf8(b.to_vec()).unwrap().trim().to_string());
        }
        vals
    }

    /// A number that straddles or ends at the end of the read buffer is
    /// read whole, whether more input or EOF follows.
    #[test]
    fn number_at_buffer_end() {
        let size = ValReader::new(io::empty()).buf.len();
        for num in ["12345", "-42", "12.5", "1.5e10"] {
            for k in 1..=num.len() {
                // A string fills the buffer up to the number's first k
                // bytes.
                let pad = format!("\"{}\"\n", "x".repeat(size - k - 3));
                for rest in ["\n2\n", ""] {
                    let vals = values(&format!("{pad}{num}{rest}"));
                    let mut want = vec![num.to_string()];
                    if !rest.is_empty() {
                        want.push("2".into());
                    }
                    assert_eq!(vals[1..], want, "num {num} k {k} rest {rest:?}");
                }
            }
        }
    }

    /// A syntax error is reported without reading on, except where more
    /// input could make the value valid or the rest only spaces.
    #[test]
    fn invalid_without_reading_on() {
        for (b, definite) in [
            (&b"a,b,c\nxyz"[..], true),
            (b"[1,2,x]  ", true),
            (b"trux", true),
            (b"tru", false),
            (b"1.5e", false),
            (b"[1,2.", false),
            (b"\x0c", false),
            (b"\xc2\xa0", false),
            (b"  \xc2", false),
            (b"  \xe2\x80", false),
            (b"  \xc2x", true),
        ] {
            let (ret, pos) = skip(b);
            assert!(ret < 0, "{b:?}");
            assert_eq!(invalid_however_continued(b, ret, pos), definite, "{b:?}");
        }
        // A reader of a long non-JSON input stops after its first buffer.
        let input = "a,b,c\n".repeat(1 << 20);
        let mut r = ValReader::new(input.as_bytes());
        assert!(r.next().is_err());
        assert_eq!(r.buf.len(), BUF_SIZE);
    }

    /// A document cut at any position against the end of the read buffer
    /// reads as it does whole.
    #[test]
    fn cut_at_every_position() {
        let docs: &[&[u8]] = &[
            b"{}  \xc2\xa0",
            b"{\"a\":[1,2.5e3,-4]}\xe2\x80\xa8\n",
            b"[true,false,null] \x0c\x0b",
            b"\"x\" 12.5 \xe3\x80\x80",
            b"1 2 x",
            b"{\"a\":1} {\"b\":tru}",
        ];
        let read = |b: &[u8]| -> Result<Vec<Vec<u8>>, String> {
            let mut r = ValReader::new(b);
            let mut out = Vec::new();
            loop {
                match r.next() {
                    Ok(Some(v)) => out.push(v.to_vec()),
                    Ok(None) => return Ok(out),
                    Err(e) => return Err(e.to_string()),
                }
            }
        };
        for doc in docs {
            let want = read(doc);
            for cut in 0..=doc.len() {
                // Pad with spaces so the buffer ends `cut` bytes into doc.
                let mut b = vec![b' '; BUF_SIZE - cut];
                b.extend_from_slice(doc);
                let got = read(&b).map(|vals| {
                    vals.iter()
                        .map(|v| v.trim_ascii_start().to_vec())
                        .collect::<Vec<_>>()
                });
                let want = want.clone().map(|vals| {
                    vals.iter()
                        .map(|v| v.trim_ascii_start().to_vec())
                        .collect::<Vec<_>>()
                });
                let err_kind = |r: &Result<Vec<Vec<u8>>, String>| match r {
                    Ok(v) => Ok(v.clone()),
                    Err(e) => Err(e.contains("invalid JSON value")),
                };
                assert_eq!(err_kind(&got), err_kind(&want), "doc {doc:?} cut {cut}");
            }
        }
    }

    /// Only a number can be cut short at the end of the read buffer and
    /// still parse, so a string, record, or array that exactly fills the
    /// buffer is returned without growing the buffer.
    #[test]
    fn full_buffer_value() {
        let size = ValReader::new(io::empty()).buf.len();
        for (open, close) in [("\"", "\""), ("{\"a\":\"", "\"}"), ("[\"", "\"]")] {
            let val = format!(
                "{open}{}{close}",
                "x".repeat(size - open.len() - close.len())
            );
            let input = format!("{val}\n1\n");
            let mut r = ValReader::new(input.as_bytes());
            let b = r.next().unwrap().unwrap().to_vec();
            assert_eq!(String::from_utf8(b).unwrap(), val);
            assert_eq!(r.buf.len(), size);
            let b = r.next().unwrap().unwrap();
            assert_eq!(std::str::from_utf8(b).unwrap().trim(), "1");
        }
    }

    #[test]
    fn whitespace_and_errors() {
        assert_eq!(
            values("1 2\n[3]{\"a\":4}\"5\"  \n\t"),
            ["1", "2", "[3]", "{\"a\":4}", "\"5\""]
        );
        // Go's TrimSpace sees Unicode spaces at the end of the input.
        assert_eq!(values("1\u{a0}\u{0c}"), ["1"]);
        let mut r = ValReader::new("1\n\n  {\n".as_bytes());
        r.next().unwrap();
        assert_eq!(
            r.next().unwrap_err().to_string(),
            "line 3: invalid JSON value"
        );
    }
}
