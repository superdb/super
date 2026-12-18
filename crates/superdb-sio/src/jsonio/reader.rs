//! Reading JSON as super-structured values (Go's `sio/jsonio/reader.go`).

use std::collections::VecDeque;
use std::io::Read;

use superdb::{Context, Value};

use super::Error;
use super::builder::Builder;
use super::mappaths::MapPaths;
use super::stream::{BytesTable, Stream};
use super::valreader::{count_newlines, first_non_whitespace_character};
use crate::sonic::visitor::preorder;

/// The default maximum number of values in a batch.
pub const DEFAULT_INPUT_CAP: usize = 10 * 1024;

/// Bounds the raw input bytes in a batch so that inputs with large values
/// don't produce huge batches.  Inputs with small values hit
/// `DEFAULT_INPUT_CAP` first.
pub const DEFAULT_BYTE_CAP: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct ReaderOpts {
    /// Limits the raw input bytes in a batch (`-json.inputcapbytes`).  Zero
    /// means `DEFAULT_BYTE_CAP`.
    pub input_cap_bytes: usize,
    /// Causes objects that look like maps (see [`MapPaths`]) to be read as
    /// maps with string keys rather than as records (`-json.maps`).  Once
    /// the objects at a path are maps, they're maps in later batches too.
    pub maps: bool,
}

/// Reads a stream of JSON values (see [`super::ValReader`]) as
/// super-structured values.
///
/// The reader works in batches, as Go's does, so map detection looks at a
/// whole batch.  The values before an error are returned before it, where
/// Go discards the values of the error's batch (see port/DIVERGENCES.md).
/// The runtime reads JSON into vectors instead, with the same types, on
/// several threads (see [`super::VectorBuilder`] and the runtime's
/// `jsonio`); this reader serves the library's value readers.  Go's reader
/// also takes a projection pushdown, which isn't ported.
pub struct Reader<R> {
    stream: Stream<R>,
    /// The paths whose objects are maps if `opts.maps` is set.
    maps: Option<MapPaths>,
    pending: VecDeque<Value>,
    /// The context the reader's types are created in (Go's reader owns a
    /// `super.Context` too).
    sctx: Context,
    /// An error to return after the values before it.
    err: Option<Error>,
    /// Set once there's an error: as in Go, the stream ends with it.
    done: bool,
}

impl<R: Read> Reader<R> {
    /// Returns a reader that parses input in batches of at most `input_cap`
    /// values or about `opts.input_cap_bytes` bytes, whichever is reached
    /// first.  Zero means the default for either limit.
    pub fn new(r: R, input_cap: usize, opts: ReaderOpts) -> Reader<R> {
        let input_cap = if input_cap == 0 {
            DEFAULT_INPUT_CAP
        } else {
            input_cap
        };
        let byte_cap = if opts.input_cap_bytes == 0 {
            DEFAULT_BYTE_CAP
        } else {
            opts.input_cap_bytes
        };
        Reader {
            stream: Stream::new(r, input_cap, byte_cap),
            maps: opts.maps.then(MapPaths::default),
            pending: VecDeque::new(),
            sctx: Context::new(),
            err: None,
            done: false,
        }
    }

    /// Returns the next batch of values, or `None` at the end of the input
    /// (Go's `Pull`).  A batch with an error returns the values before the
    /// error, then the error on the next call.  After an error, the input
    /// ends.
    pub fn pull(&mut self) -> Result<Option<Vec<Value>>, Error> {
        if !self.pending.is_empty() {
            return Ok(Some(self.pending.drain(..).collect()));
        }
        if let Some(err) = self.err.take() {
            return Err(err);
        }
        if self.done {
            return Ok(None);
        }
        let Some(batch) = self.stream.next() else {
            return Ok(None);
        };
        let (values, err) = self.build(&batch.table, batch.start);
        // A parse error comes before the error that ended the batch.
        self.err = err.or(batch.err.map(Error::from));
        self.done = self.err.is_some();
        if values.is_empty() {
            return match self.err.take() {
                Some(err) => Err(err),
                None => Ok(Some(values)),
            };
        }
        Ok(Some(values))
    }

    /// Returns the context of the types of the values read.
    pub fn context(&self) -> &Context {
        &self.sctx
    }

    /// Returns the next value, or `None` at the end of the input.
    pub fn read(&mut self) -> Result<Option<Value>, Error> {
        while self.pending.is_empty() {
            match self.pull()? {
                Some(batch) => self.pending.extend(batch),
                None => return Ok(None),
            }
        }
        Ok(self.pending.pop_front())
    }

    /// Builds the values of `table` and returns them and the error, if
    /// any, in the value after them.  The values before an error are built
    /// as a batch of their own (so map detection ignores the bad value).
    fn build(&mut self, table: &BytesTable, start: usize) -> (Vec<Value>, Option<Error>) {
        let mut n = table.len();
        let mut err = None;
        loop {
            let mut builder = Builder::new(&self.sctx, self.maps.as_ref());
            let failed = (0..n).find_map(|i| {
                preorder(table.get(i), &mut builder)
                    .err()
                    .map(|e| (i, preorder_err(i, start, table, e)))
            });
            if let Some((i, e)) = failed {
                err = Some(e);
                n = i;
                continue;
            }
            let Some(maps) = &self.maps else {
                return (builder.into_values(), err);
            };
            // If more objects look like maps, build the batch again with
            // them as maps.
            let mut maps = maps.clone();
            if !maps.detect(builder.stats().unwrap()) {
                return (builder.into_values(), err);
            }
            self.maps = Some(maps);
        }
    }
}

/// Returns `err`, an error in value `idx` of `table`, with the line number
/// of the value.  `start` is the line number of the start of `table`.  (Go's
/// `preorderErr` can count the newlines before the batch's first value
/// twice; see port/DIVERGENCES.md.)
pub(crate) fn preorder_err(idx: usize, start: usize, table: &BytesTable, err: Error) -> Error {
    let b = &table.bytes;
    let off = table.offsets[idx];
    let value = off + first_non_whitespace_character(&b[off..]).unwrap_or(0);
    let line_num = start + count_newlines(&b[..value]);
    Error::new(format!("line {line_num}: {err}"))
}

impl<R: Read> crate::Reader for Reader<R> {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        Reader::read(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The values and the error, if any, of reading `input` in batches of
    /// `input_cap` values.
    fn read_with_cap(input: &[u8], input_cap: usize) -> (Vec<Value>, Option<String>) {
        read_with_opts(input, input_cap, false)
    }

    fn read_with_opts(input: &[u8], input_cap: usize, maps: bool) -> (Vec<Value>, Option<String>) {
        let opts = ReaderOpts {
            maps,
            ..Default::default()
        };
        let mut r = Reader::new(input, input_cap, opts);
        let mut vals = Vec::new();
        loop {
            match r.read() {
                Ok(Some(v)) => vals.push(v),
                Ok(None) => return (vals, None),
                Err(e) => return (vals, Some(e.to_string())),
            }
        }
    }

    /// What `read` returns for `input`, reading on after an error, until it
    /// returns `None` twice (or 20 calls).
    fn read_on(input: &[u8], input_cap: usize) -> Vec<Result<Option<Value>, String>> {
        let mut r = Reader::new(input, input_cap, ReaderOpts::default());
        let mut out = Vec::new();
        for _ in 0..20 {
            let res = r.read().map_err(|e| e.to_string());
            let end = matches!(res, Ok(None));
            out.push(res);
            if end && out.iter().filter(|r| matches!(r, Ok(None))).count() == 2 {
                break;
            }
        }
        out
    }

    // As in Go, the stream ends after any error.
    #[test]
    fn errors_are_final() {
        let dup = Err("line 2: duplicate field \"a\"".to_string());
        for cap in [0, 1, 2, 3] {
            assert_eq!(
                read_on(b"1\n{\"a\":1,\"a\":2}\n3\n4\n5\n", cap),
                vec![Ok(Some(Value::Int64(1))), dup.clone(), Ok(None), Ok(None)],
                "input cap {cap}"
            );
        }
        for cap in [0, 1, 2] {
            assert_eq!(
                read_on(b"1\nx\n3\n", cap),
                vec![
                    Ok(Some(Value::Int64(1))),
                    Err("line 2: invalid JSON value".to_string()),
                    Ok(None),
                    Ok(None)
                ],
                "input cap {cap}"
            );
        }
    }

    // Go discards the values of the error's batch that precede the error;
    // see port/DIVERGENCES.md.
    #[test]
    fn values_before_error() {
        let dup = Some("line 3: duplicate field \"a\"".to_string());
        let ints = |n: i64| (1..=n).map(Value::Int64).collect::<Vec<_>>();
        assert_eq!(
            read_with_cap(b"1\n2\n{\"a\":1,\"a\":2}\n4\n", 0),
            (ints(2), dup.clone())
        );
        assert_eq!(
            read_with_cap(b"1\n2\n{\"a\":1,\"a\":2}\n4\n", 2),
            (ints(2), dup)
        );
        assert_eq!(
            read_with_cap(b"1\n2\n3\nx\n", 0),
            (ints(3), Some("line 4: invalid JSON value".to_string()))
        );
        assert_eq!(
            read_with_cap(b"1\n2\n3\nx\n", 2),
            (ints(3), Some("line 4: invalid JSON value".to_string()))
        );
        // With -json.maps, the values before the error are maps.
        let mut input = object("a", &[]);
        input.extend(object("b", &[]));
        input.extend_from_slice(b"{\"x\":1,\"x\":2}\n");
        for cap in [0, 1, 2, 3] {
            let (vals, err) = read_with_opts(&input, cap, true);
            assert_eq!(
                err.as_deref(),
                Some("line 3: duplicate field \"x\""),
                "input cap {cap}"
            );
            assert_eq!(vals.len(), 2, "input cap {cap}");
            if cap != 1 {
                // With one value a batch, no batch has enough objects to be maps.
                assert!(
                    vals.iter().all(|v| matches!(v, Value::Map(..))),
                    "input cap {cap}"
                );
            }
        }
    }

    // Go counts the newlines before a batch's first value twice; see
    // port/DIVERGENCES.md.
    #[test]
    fn error_line_numbers() {
        let input = b"\n\n1\n\n2\n\n{\"a\":1,\"a\":2}\n";
        let want = Some("line 7: duplicate field \"a\"".to_string());
        for cap in [0, 1, 2, 3] {
            assert_eq!(read_with_cap(input, cap).1, want, "input cap {cap}");
        }
        let input = b"1\n\n\n2\n\n[1,\n\"\\x\"]\n";
        // The line where the value starts, as in Go.
        let want = Some("line 6: json: error when parsing input: invalid escape char".to_string());
        for cap in [0, 1, 2] {
            assert_eq!(read_with_cap(input, cap).1, want, "input cap {cap}");
        }
    }

    fn read_all(input: &[u8], maps: bool) -> Result<Vec<Value>, String> {
        let opts = ReaderOpts {
            maps,
            ..Default::default()
        };
        let mut r = Reader::new(input, 0, opts);
        let mut vals = Vec::new();
        while let Some(v) = r.read().map_err(|e| e.to_string())? {
            vals.push(v);
        }
        Ok(vals)
    }

    /// An object with keys `prefix0` to `prefix63` and then `extra`.
    fn object(prefix: &str, extra: &[&[u8]]) -> Vec<u8> {
        let mut b = b"{".to_vec();
        for i in 0..64 {
            b.extend_from_slice(format!("\"{prefix}{i}\":{i},").as_bytes());
        }
        for k in extra {
            b.push(b'"');
            b.extend_from_slice(k);
            b.extend_from_slice(b"\":0,");
        }
        b.pop();
        b.extend_from_slice(b"}\n");
        b
    }

    // Keys that differ only in invalid UTF-8 are distinct in Go, but both
    // become U+FFFD here, so they're duplicates.
    #[test]
    fn invalid_utf8_keys_collide() {
        assert_eq!(
            read_all(b"{\"\xff\":1,\"\xfe\":2}", false),
            Err("line 1: duplicate field \"\\xfe\"".to_string())
        );
        assert_eq!(
            read_all(b"{\"a\xff\":1,\"a\xef\xbf\xbd\":2}", false),
            Err("line 1: duplicate field \"a\u{fffd}\"".to_string())
        );
        // A truncated sequence becomes a U+FFFD for each byte.
        assert_eq!(
            read_all(b"{\"\xf0\x9f\":1,\"\xff\xfe\":2}", false),
            Err("line 1: duplicate field \"\\xff\\xfe\"".to_string())
        );
        let mut input = object("a", &[]);
        input.extend(object("b", &[b"\xfe", b"\xfd"]));
        assert_eq!(
            read_all(&input, true),
            Err("line 2: duplicate field \"\\xfd\"".to_string())
        );
    }

    // Map entries are sorted by their keys as converted: U+FFFD (three
    // bytes) after the two-byte "ab", where the raw "\xff" (one byte) would
    // sort first.
    #[test]
    fn map_sorted_by_converted_keys() {
        let mut input = object("a", &[b"\xff", b"ab"]);
        input.extend(object("b", &[]));
        let vals = read_all(&input, true).unwrap();
        let Value::Map(_, _, entries) = &vals[0] else {
            panic!("not a map: {:?}", vals[0]);
        };
        let keys: Vec<&str> = entries
            .iter()
            .map(|(k, _)| match k {
                Value::String(s) => s.as_str(),
                k => panic!("key {k:?}"),
            })
            .collect();
        assert_eq!(keys.len(), 66);
        assert_eq!(&keys[..2], ["a0", "a1"]);
        assert_eq!(keys[10], "ab");
        assert_eq!(keys[65], "\u{fffd}");
    }

    // Go (sonic) misreads these top-level strings; see port/DIVERGENCES.md.
    #[test]
    fn strings_on_64_byte_boundaries() {
        // The second string's quote and 64 y's end the 512 KiB buffer.
        let first = "x".repeat(524_220);
        let second = "y".repeat(64) + "tail";
        let input = format!("\"{first}\"\n\"{second}\"\n1\n");
        assert_eq!(
            read_all(input.as_bytes(), false),
            Ok(vec![
                Value::String(first),
                Value::String(second),
                Value::Int64(1)
            ])
        );
        let input = format!("\"{}", "z".repeat(64));
        assert_eq!(
            read_all(input.as_bytes(), false),
            Err("line 1: invalid JSON value".to_string())
        );
    }

    // The reader creates its types in its own context, which interns them,
    // so a long stream of values of a few types doesn't grow it.
    #[test]
    fn context_stays_flat() {
        let shapes =
            "{\"a\":[1,\"x\",{\"b\":null}],\"c\":{\"d\":1.5}}\n[1,2,3]\n[[],[{\"e\":true},2]]\n";
        let input = shapes.repeat(10_000);
        let mut r = Reader::new(input.as_bytes(), 7, ReaderOpts::default());
        let mut n = 0;
        let mut after_first = 0;
        while let Some(v) = r.read().unwrap() {
            if let Value::Array(t, _) = &v {
                assert!(r.context().is_local(t), "array type of another context");
            }
            n += 1;
            if n == 3 {
                after_first = r.context().n_types();
            }
        }
        assert_eq!(n, 30_000);
        assert!(after_first > 0);
        assert_eq!(r.context().n_types(), after_first);
    }
}
