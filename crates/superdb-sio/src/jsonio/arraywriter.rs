//! Writing values as one JSON array (Go's `sio/jsonio/arraywriter.go`).

use std::io::Write;

use superdb::Value;

use super::Error;
use super::writer::{Writer, WriterOpts};

/// Writes values as the elements of a single JSON array.
pub struct ArrayWriter<W: Write> {
    w: Writer<Vec<u8>>,
    wc: W,
    wrote: bool,
}

impl<W: Write> ArrayWriter<W> {
    pub fn new(wc: W) -> ArrayWriter<W> {
        ArrayWriter {
            w: Writer::new(Vec::new(), WriterOpts::default()),
            wc,
            wrote: false,
        }
    }

    /// Ends the array and returns the underlying writer.
    pub fn close(mut self) -> Result<W, Error> {
        let s: &[u8] = if self.wrote { b"]\n" } else { b"[]\n" };
        self.wc.write_all(s)?;
        self.wc.flush()?;
        Ok(self.wc)
    }

    /// Writes `val` as the next element.  As in Go, an option's none, which
    /// the JSON writer skips, still writes the separator.
    pub fn write(&mut self, val: &Value) -> Result<(), Error> {
        let out = self.w.get_mut();
        out.clear();
        if self.wrote {
            out.push(b',');
        } else {
            out.push(b'[');
            self.wrote = true;
        }
        self.w.write(val)?;
        let buf = self.w.get_mut();
        self.wc.write_all(buf.trim_ascii())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_all(vals: &[Value]) -> String {
        let mut a = ArrayWriter::new(Vec::new());
        for v in vals {
            a.write(v).unwrap();
        }
        String::from_utf8(a.close().unwrap()).unwrap()
    }

    #[test]
    fn empty() {
        assert_eq!(write_all(&[]), "[]\n");
    }

    #[test]
    fn values() {
        let vals = [
            Value::Int64(1),
            Value::String("a".into()),
            Value::Array(superdb::Type::INT64, vec![Value::Int64(2), Value::Int64(3)]),
        ];
        assert_eq!(write_all(&vals), "[1,\"a\",[2,3]]\n");
    }
}
