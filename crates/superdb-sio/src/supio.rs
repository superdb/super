//! SUP text (Go's `sio/supio`), on `superdb::sup`'s parser and
//! formatter.

use std::io::{Read, Write};

use superdb::{Context, Value};

use crate::Error;

/// Reads SUP values, with the named types they define bound in the
/// context given (Go's `supio.Reader`).
pub struct Reader<'r> {
    reader: superdb::sup::Reader<'r>,
}

impl<'r> Reader<'r> {
    pub fn new(sctx: &Context, r: impl Read + Send + 'r) -> Reader<'r> {
        Reader {
            reader: superdb::sup::Reader::new(sctx, r),
        }
    }
}

impl crate::Reader for Reader<'_> {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        Ok(self.reader.read()?)
    }
}

#[derive(Clone, Debug, Default)]
pub struct WriterOpts {
    /// The indentation of nested values, or 0 for one value per line
    /// (`-pretty`).
    pub pretty: usize,
    /// Shows values of super types as such rather than as values of their
    /// subtypes (`-superfused`).
    pub superfused: bool,
    /// Colors the output with terminal escapes.  Go's writer reads this
    /// from the global `color.Enabled`, which the CLI sets when output
    /// goes to a terminal.
    pub color: bool,
}

/// Writes values as SUP, each followed by a newline and preceded by the
/// declarations of the named types it refers to that haven't been
/// declared yet (Go's `supio.Writer`).
pub struct Writer<W: Write> {
    writer: W,
    formatter: superdb::sup::Formatter,
    /// The text of the value being written, kept for its buffer.
    buf: String,
}

impl<W: Write> Writer<W> {
    pub fn new(writer: W, opts: WriterOpts) -> Writer<W> {
        let mut formatter = superdb::sup::Formatter::with_pretty(opts.pretty).color(opts.color);
        if opts.superfused {
            formatter = formatter.superfused();
        }
        Writer {
            writer,
            formatter,
            buf: String::new(),
        }
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.writer
    }
}

impl<W: Write> crate::Writer for Writer<W> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        self.buf.clear();
        self.formatter.format_to(val, &mut self.buf);
        self.buf.push('\n');
        self.writer.write_all(self.buf.as_bytes())?;
        Ok(())
    }

    fn close(&mut self) -> Result<(), Error> {
        self.writer.flush()?;
        Ok(())
    }
}
