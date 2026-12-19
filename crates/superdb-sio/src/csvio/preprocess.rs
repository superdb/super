//! Go's `sio/csvio/preprocess.go`: a reader in front of the CSV parser
//! that accepts fields only partly covered by quotes.  It removes the
//! quotes inside such a field and quotes the whole field instead, so
//! `field1,"field2" extra` reads as `field1,"field2 extra"`.

use std::io::{self, BufRead, Read};

use crate::util::{decode_rune, is_space};

/// The longest line the preprocessor reads: a line of this many bytes or
/// more, newline not counted, fails with "line N: line too long".  It's
/// the most a string vector's 32-bit offsets hold, so any line Go can
/// read reads here too.
pub const MAX_LINE_SIZE: usize = u32::MAX as usize;

/// The longest line of only NUL bytes the preprocessor reads: one of this
/// many bytes or more fails with "line N: line of NUL bytes too long".
/// Go has no limit, so an endless input without a newline, such as
/// /dev/zero, is read forever (port/DIVERGENCES.md); here it fails as
/// soon as it has filled this, without reading GiBs to the line limit.
pub const MAX_NUL_LINE_SIZE: usize = 16 * 1024 * 1024;

pub struct Preprocess<R> {
    delimiter: u8,
    scanner: R,
    /// The last field, of which `leftover[pos..]` is still to be read.
    leftover: Vec<u8>,
    pos: usize,
    /// Set at the end of the input.
    eof: bool,
    /// The bytes read since the last newline, whether they're all NUL,
    /// and the newlines read.
    line_len: usize,
    all_nul: bool,
    lines: usize,
    /// [`MAX_LINE_SIZE`] and [`MAX_NUL_LINE_SIZE`], which tests lower.
    max_line: usize,
    max_nul_line: usize,
}

impl<R: BufRead> Preprocess<R> {
    /// `delimiter` is the field delimiter.  Go compares it with each byte,
    /// so only a delimiter of one byte (an ASCII character) is found.
    pub fn new(scanner: R, delimiter: char) -> Preprocess<R> {
        Preprocess {
            // A delimiter that isn't ASCII never matches a byte, as in Go.
            delimiter: if delimiter.is_ascii() {
                delimiter as u8
            } else {
                0x80
            },
            scanner,
            leftover: Vec::new(),
            pos: 0,
            eof: false,
            line_len: 0,
            all_nul: true,
            lines: 0,
            max_line: MAX_LINE_SIZE,
            max_nul_line: MAX_NUL_LINE_SIZE,
        }
    }

    fn read_byte(&mut self) -> io::Result<Option<u8>> {
        let buf = self.scanner.fill_buf()?;
        let Some(&c) = buf.first() else {
            return Ok(None);
        };
        self.scanner.consume(1);
        if c == b'\n' {
            self.line_len = 0;
            self.all_nul = true;
            self.lines += 1;
        } else {
            self.line_len += 1;
            self.all_nul &= c == 0;
            if self.all_nul && self.line_len >= self.max_nul_line {
                return Err(self.line_error("line of NUL bytes too long"));
            }
            if self.line_len >= self.max_line {
                return Err(self.line_error("line too long"));
            }
        }
        Ok(Some(c))
    }

    fn line_error(&self, msg: &str) -> io::Error {
        io::Error::other(format!("line {}: {msg}", self.lines + 1))
    }

    fn peek_byte(&mut self) -> io::Result<Option<u8>> {
        Ok(self.scanner.fill_buf()?.first().copied())
    }

    /// Go's `parseField`: the next field with the delimiter or newline that
    /// ends it, and whether the input ended.
    fn parse_field(&mut self) -> io::Result<(Vec<u8>, bool)> {
        let mut hasstr = false;
        let mut scratch = Vec::new();
        loop {
            let Some(c) = self.read_byte()? else {
                // Go returns the field as it is at the end of the input,
                // without quoting it, even if it had quotes, so that a
                // delimiter inside them splits the field
                // (port/DIVERGENCES.md).  Quote it as below, leaving a
                // final "\r" outside the quotes, where the CSV reader
                // drops it at the end of the input, as it does Go's.
                if hasstr {
                    let cr = scratch.last() == Some(&b'\r');
                    if cr {
                        scratch.pop();
                    }
                    scratch.insert(0, b'"');
                    scratch.push(b'"');
                    if cr {
                        scratch.push(b'\r');
                    }
                }
                return Ok((scratch, true));
            };
            let mut eof = false;
            if c == b'"' {
                if !hasstr {
                    // Space before the opening quote isn't part of the
                    // field.
                    let i = first_non_space(&scratch);
                    scratch.drain(..i);
                }
                hasstr = true;
                let s;
                (s, eof) = self.parse_string()?;
                scratch.extend_from_slice(&s);
                if !eof {
                    continue;
                }
            }
            if c == self.delimiter || c == b'\n' || eof {
                let mut ending: Vec<u8> = if eof { Vec::new() } else { vec![c] };
                if hasstr {
                    // Go moves a "\r" at the end of the field after it, as
                    // part of the line ending, even before a delimiter,
                    // which turns the delimiter into "\r\n" and so ends
                    // the record (port/DIVERGENCES.md).  Do it only at the
                    // end of a line.
                    if (c == b'\n' || eof) && scratch.last() == Some(&b'\r') {
                        ending = b"\r\n".to_vec();
                        scratch.pop();
                    }
                    scratch.insert(0, b'"');
                    scratch.push(b'"');
                }
                scratch.extend_from_slice(&ending);
                return Ok((scratch, eof));
            }
            scratch.push(c);
        }
    }

    /// Go's `parseString`: the text of a quoted string after its opening
    /// quote, keeping doubled quotes, and whether the input ended.
    fn parse_string(&mut self) -> io::Result<(Vec<u8>, bool)> {
        let mut s = Vec::new();
        loop {
            let Some(c) = self.read_byte()? else {
                return Ok((s, true));
            };
            if c == b'"' {
                match self.peek_byte()? {
                    None => {
                        return Ok((s, true));
                    }
                    Some(b'"') => {
                        self.read_byte()?;
                        s.extend_from_slice(b"\"\"");
                        continue;
                    }
                    Some(_) => return Ok((s, false)),
                }
            }
            s.push(c);
        }
    }
}

/// The index of the first rune of `b` that isn't a space (Go's
/// `bytes.TrimLeftFunc(b, unicode.IsSpace)`).
fn first_non_space(b: &[u8]) -> usize {
    let mut i = 0;
    while i < b.len() {
        let (r, n) = decode_rune(&b[i..]);
        if !is_space(r.unwrap_or(char::REPLACEMENT_CHARACTER)) {
            break;
        }
        i += n;
    }
    i
}

impl<R: BufRead> Read for Preprocess<R> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.leftover.len() && !self.eof {
            let (field, eof) = self.parse_field()?;
            self.leftover = field;
            self.pos = 0;
            self.eof = eof;
        }
        let rest = &self.leftover[self.pos..];
        let n = rest.len().min(b.len());
        b[..n].copy_from_slice(&rest[..n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads all of `input` through a preprocessor whose line limits
    /// are `max_line` and `max_nul_line`, returning the bytes it gives or
    /// its error.
    fn read_limited(
        input: impl Read,
        max_line: usize,
        max_nul_line: usize,
    ) -> Result<usize, String> {
        let mut p = Preprocess::new(io::BufReader::new(input), ',');
        p.max_line = max_line;
        p.max_nul_line = max_nul_line;
        let mut out = Vec::new();
        p.read_to_end(&mut out)
            .map(|_| out.len())
            .map_err(|e| e.to_string())
    }

    /// A line of `max_line` bytes fails; one a byte shorter reads.  A line
    /// of only NULs fails at `max_nul_line` bytes, but one with any other
    /// byte reads to `max_line`.  The line number counts the lines
    /// before, including those inside a quoted field.  The inputs are
    /// bounded, so without the limits these fail rather than hang.
    #[test]
    fn line_limits() {
        let read = |input: Vec<u8>| read_limited(io::Cursor::new(input), 100, 10);
        let line = |b: u8, n: usize| {
            let mut v = vec![b; n];
            v.push(b'\n');
            v
        };
        assert_eq!(read(line(b'x', 99)), Ok(100));
        assert_eq!(read(line(b'x', 100)), Err("line 1: line too long".into()));
        assert_eq!(read(line(0, 9)), Ok(10));
        assert_eq!(
            read(line(0, 10)),
            Err("line 1: line of NUL bytes too long".into())
        );
        let mut mixed = vec![0u8; 50];
        mixed[0] = b'x';
        mixed.push(b'\n');
        assert_eq!(read(mixed), Ok(51));
        // A line fails once its first bytes fill the NUL limit, even if
        // other bytes follow (port/DIVERGENCES.md).
        let mut nul_first = vec![0u8; 10];
        nul_first.extend_from_slice(b"x,b\n1,2\n");
        assert_eq!(
            read(nul_first),
            Err("line 1: line of NUL bytes too long".into())
        );
        let mut after = b"a\nb\n\"".to_vec();
        after.extend(line(b'y', 100));
        assert_eq!(read(after), Err("line 3: line too long".into()));
        // The NUL count starts again on each line.
        let mut lines = line(0, 9);
        lines.extend(line(0, 9));
        assert_eq!(read(lines), Ok(20));
    }

    /// With the real limits, /dev/zero's endless line of NULs fails once
    /// it fills MAX_NUL_LINE_SIZE, and a 60 MiB line, which Go reads,
    /// reads.  (The bounded input comes first: it fails rather than
    /// hangs without the limit.)
    #[test]
    fn endless_nul_line_fails() {
        let bounded = io::repeat(0).take(MAX_NUL_LINE_SIZE as u64 + 1);
        let want = Err("line 1: line of NUL bytes too long".to_string());
        assert_eq!(
            read_limited(bounded, MAX_LINE_SIZE, MAX_NUL_LINE_SIZE),
            want
        );
        assert_eq!(
            read_limited(io::repeat(0), MAX_LINE_SIZE, MAX_NUL_LINE_SIZE),
            want
        );
        let long = io::repeat(b'x').take(60 << 20).chain(&b"\n"[..]);
        assert_eq!(
            read_limited(long, MAX_LINE_SIZE, MAX_NUL_LINE_SIZE),
            Ok((60 << 20) + 1)
        );
    }

    fn preprocess(input: &str) -> String {
        let mut out = String::new();
        Preprocess::new(input.as_bytes(), ',')
            .read_to_string(&mut out)
            .unwrap();
        out
    }

    #[test]
    fn quotes_partly_quoted_fields() {
        assert_eq!(preprocess("a,\"b\" c\n"), "a,\"b c\"\n");
        assert_eq!(preprocess("a,\"b\"\r\n"), "a,\"b\"\r\n");
        // At the end of the input (port/DIVERGENCES.md).
        assert_eq!(preprocess("1,\"x,y\" z"), "1,\"x,y z\"");
        // A final "\r" stays outside the quotes.
        assert_eq!(preprocess("l\n\"x\"y\r"), "l\n\"xy\"\r");
        assert_eq!(preprocess("l\n\"\"\r"), "l\n\"\"\r");
    }
}
