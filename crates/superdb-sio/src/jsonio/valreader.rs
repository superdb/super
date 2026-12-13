//! Splitting a JSON stream into values (Go's `sio/jsonio/valreader.go`).

use std::io::{self, Read};

use crate::sonic::skip::skip;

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
        let mut has_filled = false;
        loop {
            if self.eof && self.cursor().is_empty() {
                return Ok(None);
            }
            let (start, end) = skip(self.cursor());
            // A number ending at the end of the buffer may continue in input
            // not yet read, so read more first.
            let cut_number = start >= 0
                && end == self.cursor().len()
                && !self.eof
                && is_number_start(self.cursor()[start as usize]);
            if start < 0 || cut_number {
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
                            self.buf.resize(MAX_SIZE, 0);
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
    // Ported from Go's valreader_test.go.

    use super::*;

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
