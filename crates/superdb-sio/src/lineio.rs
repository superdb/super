//! Lines of text (Go's `sio/lineio`).

use std::io::{BufRead, Read, Write};

use superdb::Value;

use crate::Error;

/// The size of Go's scanner buffer, which must hold a line and its
/// "\n", so the longest line the reader accepts is one byte shorter.
pub const MAX_LINE_SIZE: usize = 25 * 1024 * 1024;

/// Reads each line of its input as a string (Go's `lineio.Reader`).  A
/// line ends at "\n", and a "\r" before it is dropped.  Invalid UTF-8 is
/// replaced with U+FFFD, since a string value must be valid UTF-8 here
/// (Go keeps the bytes).
pub struct Reader<R> {
    reader: R,
    line: Vec<u8>,
}

impl<R: BufRead> Reader<R> {
    pub fn new(reader: R) -> Reader<R> {
        Reader {
            reader,
            line: Vec::new(),
        }
    }
}

impl<R: BufRead> crate::Reader for Reader<R> {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        self.line.clear();
        let n = Read::by_ref(&mut self.reader)
            .take(MAX_LINE_SIZE as u64)
            .read_until(b'\n', &mut self.line)?;
        if n == 0 {
            return Ok(None);
        }
        if self.line.last() == Some(&b'\n') {
            self.line.pop();
        } else if self.line.len() == MAX_LINE_SIZE {
            // Go's bufio.Scanner holds a line and its "\n" in a buffer of
            // at most MAX_LINE_SIZE bytes, so a line that fills the buffer
            // is too long even at the end of the input.
            return Err(Error::new("bufio.Scanner: token too long"));
        }
        if self.line.last() == Some(&b'\r') {
            self.line.pop();
        }
        Ok(Some(Value::String(
            String::from_utf8_lossy(&self.line).into_owned(),
        )))
    }
}

/// Writes each value on a line of its own: a string as its text and any
/// other value as SUP (Go's `lineio.Writer`).
pub struct Writer<W: Write> {
    writer: W,
}

impl<W: Write> Writer<W> {
    pub fn new(writer: W) -> Writer<W> {
        Writer { writer }
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.writer
    }
}

impl<W: Write> crate::Writer for Writer<W> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        // Go checks TypeUnder, which looks through named types only.
        match crate::flatten::under_named(val) {
            Value::String(s) => writeln!(self.writer, "{s}")?,
            _ => writeln!(self.writer, "{}", superdb::sup::format_value(val))?,
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), Error> {
        self.writer.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Reader as _;

    fn read_line(input: &[u8]) -> Result<Option<Value>, String> {
        Reader::new(input).read().map_err(|e| e.to_string())
    }

    /// Go's buffer holds a line and its "\n", so a line of
    /// MAX_LINE_SIZE bytes is too long, with or without the "\n".
    #[test]
    fn longest_line() {
        let mut line = vec![b'x'; MAX_LINE_SIZE - 1];
        assert!(read_line(&line).unwrap().is_some());
        line.push(b'\n');
        assert!(read_line(&line).unwrap().is_some());
        line.pop();
        line.push(b'x');
        let too_long = Err("bufio.Scanner: token too long".to_string());
        assert_eq!(read_line(&line), too_long);
        line.push(b'\n');
        assert_eq!(read_line(&line), too_long);
    }
}
