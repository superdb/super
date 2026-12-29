//! CSV and TSV (Go's `sio/csvio`).
//!
//! | Rust module  | Go source |
//! |--------------|-----------|
//! | `preprocess` | `sio/csvio/preprocess.go` |
//! | this module  | `sio/csvio/{reader,writer}.go` |

mod preprocess;

use std::io::{BufRead, Write};

use superdb::{Context, Value};

use crate::Error;
use crate::flatten::flatten;
use crate::util::{is_space, strconv};
use preprocess::Preprocess;

#[derive(Clone, Copy, Debug)]
pub struct ReaderOpts {
    /// The field delimiter (`-csv.delim`).
    pub delim: char,
}

impl Default for ReaderOpts {
    fn default() -> ReaderOpts {
        ReaderOpts { delim: ',' }
    }
}

/// Reads CSV (or, with a tab delimiter, TSV) whose first record is a
/// header naming the fields (Go's `csvio.Reader`).  Each later record is
/// a record value whose fields are float64 if Go's `strconv.ParseFloat`
/// accepts them, else bool if `strconv.ParseBool` does, else strings,
/// with empty fields null.  Leading spaces before a field are dropped
/// unless the delimiter is a space.
pub struct Reader<R: BufRead> {
    reader: csv::Reader<Preprocess<R>>,
    rec: csv::ByteRecord,
    /// Whether the delimiter is one the CSV reader supports.
    valid_delim: bool,
    sctx: Context,
    hdr: Option<Vec<String>>,
    /// Set once a record has been read.
    valid: bool,
}

impl<R: BufRead> Reader<R> {
    pub fn new(sctx: &Context, r: R, opts: ReaderOpts) -> Reader<R> {
        let delim = if opts.delim == '\0' { ',' } else { opts.delim };
        let valid_delim = delim.is_ascii() && !matches!(delim, '"' | '\r' | '\n');
        let delim = if valid_delim { delim as u8 } else { b',' };
        Reader {
            reader: csv::ReaderBuilder::new()
                .delimiter(delim)
                .has_headers(false)
                // By default a "\r" alone ends a record too.
                .terminator(csv::Terminator::Any(b'\n'))
                .from_reader(Preprocess::new(r, delim)),
            rec: csv::ByteRecord::new(),
            valid_delim,
            sctx: sctx.clone(),
            hdr: None,
            valid: false,
        }
    }
}

impl<R: BufRead> crate::Reader for Reader<R> {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        if !self.valid_delim {
            return Err(Error::new("csv: invalid field or comment delimiter"));
        }
        loop {
            if !self
                .reader
                .read_byte_record(&mut self.rec)
                .map_err(read_error)?
            {
                if !self.valid {
                    return Err(Error::new("empty csv file"));
                }
                return Ok(None);
            }
            let rec = &self.rec;
            let Some(hdr) = &self.hdr else {
                // Go keeps the header's bytes; a field name must be UTF-8
                // here.
                self.hdr = Some(
                    rec.iter()
                        .map(|f| String::from_utf8_lossy(f).into_owned())
                        .collect(),
                );
                continue;
            };
            let mut fields = Vec::with_capacity(rec.len());
            for f in rec {
                let Ok(s) = std::str::from_utf8(f) else {
                    return Err(Error::new("input is not UTF-8 input"));
                };
                fields.push(s);
            }
            let val = Value::Record(
                hdr.iter()
                    .zip(fields)
                    .map(|(name, s)| (name.clone(), convert_string(s)))
                    .collect(),
            );
            // Check the record's type (e.g., for duplicate fields) as Go's
            // marshaler does.
            val.try_typ(&self.sctx)?;
            self.valid = true;
            return Ok(Some(val));
        }
    }
}

fn read_error(err: csv::Error) -> Error {
    match err.kind() {
        // The crate's message has a byte offset, which would be one in the
        // preprocessor's output.
        csv::ErrorKind::UnequalLengths { pos: Some(pos), .. } => Error::new(format!(
            "record on line {}: wrong number of fields",
            pos.line()
        )),
        _ => Error::new(err.to_string()),
    }
}

/// Go's `convertString`.
fn convert_string(s: &str) -> Value {
    if s.is_empty() {
        return Value::Null;
    }
    if let Some(v) = strconv::float64_value(s.as_bytes()) {
        return Value::Float64(v);
    }
    if let Some(v) = strconv::bool_value(s.as_bytes()) {
        return Value::Bool(v);
    }
    Value::String(s.to_string())
}

#[derive(Clone, Copy, Debug)]
pub struct WriterOpts {
    /// The field delimiter.
    pub delim: char,
    /// Omits the header (`-noheader`).
    pub no_header: bool,
}

impl Default for WriterOpts {
    fn default() -> WriterOpts {
        WriterOpts {
            delim: ',',
            no_header: false,
        }
    }
}

/// Writes records as CSV (or, with a tab delimiter, TSV), flattening
/// nested records into fields with dotted names (Go's `csvio.Writer`).
/// The first record's field names are the header, and every record must
/// have the same field names.  Strings are written as is, null and
/// missing as empty fields, other primitive values as SUP without type
/// decorators (and floats without a trailing "."), and other values as
/// SUP.
///
/// Like Go's writer, it expects defused values (Go's `anyio` puts a
/// defuser in front of it).
pub struct Writer<W: Write> {
    w: W,
    delim: char,
    header: bool,
    first: Option<Vec<String>>,
    /// The line and the field being written, kept for their buffers.
    line: String,
    field: String,
}

impl<W: Write> Writer<W> {
    pub fn new(w: W, opts: WriterOpts) -> Writer<W> {
        let delim = if opts.delim == '\0' { ',' } else { opts.delim };
        Writer {
            w,
            delim,
            header: !opts.no_header,
            first: None,
            line: String::new(),
            field: String::new(),
        }
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.w
    }
}

/// Go's `ErrNotDataFrame`.
const ERR_NOT_DATA_FRAME: &str =
    "CSV output requires uniform records but multiple types encountered (consider 'fuse')";

impl<W: Write> crate::Writer for Writer<W> {
    fn write(&mut self, rec: &Value) -> Result<(), Error> {
        let rec = go_under(rec);
        let Value::Record(fields) = crate::flatten::under_named(rec) else {
            return Err(Error::new(format!(
                "CSV output encountered non-record value: {}",
                superdb::sup::format_value(rec)
            )));
        };
        match &self.first {
            None => {
                let fields = flatten(rec).expect("a record");
                crate::flatten::check_unique(&fields)?;
                let names: Vec<String> = fields.into_iter().map(|(n, _)| n).collect();
                if self.header {
                    self.line.clear();
                    for (n, name) in names.iter().enumerate() {
                        push_field(&mut self.line, self.delim, n, name);
                    }
                    self.line.push('\n');
                    self.w.write_all(self.line.as_bytes())?;
                }
                self.first = Some(names);
            }
            // A record with the first's names has no duplicates, so only
            // the others need checking (as Go's flattener does first).
            Some(first) if !same_names(first, fields) => {
                crate::flatten::check_unique(&flatten(rec).expect("a record"))?;
                return Err(Error::new(ERR_NOT_DATA_FRAME));
            }
            Some(_) => {}
        }
        self.line.clear();
        let mut n = 0;
        for_each_leaf(fields, &mut |v| {
            self.field.clear();
            format_field(&mut self.field, v);
            push_field(&mut self.line, self.delim, n, &self.field);
            n += 1;
        });
        self.line.push('\n');
        self.w.write_all(self.line.as_bytes())?;
        Ok(())
    }

    fn close(&mut self) -> Result<(), Error> {
        self.w.flush()?;
        Ok(())
    }
}

/// Appends field `n` of a record to `line`, quoted if it needs to be.
///
/// This isn't the `csv` crate's writer because that doesn't quote a field
/// for its leading space, which [`Reader`] would then drop, and has no way
/// to choose the fields to quote.
fn push_field(line: &mut String, delim: char, n: usize, field: &str) {
    if n > 0 {
        line.push(delim);
    }
    let quote =
        field == "\\." || field.contains([delim, '"', '\r', '\n']) || field.starts_with(is_space);
    if !quote {
        line.push_str(field);
        return;
    }
    line.push('"');
    for c in field.chars() {
        if c == '"' {
            line.push('"');
        }
        line.push(c);
    }
    line.push('"');
}

/// Appends the CSV text of a field's value `v` to `s`: strings as is,
/// null and missing as nothing, other primitive values as SUP without
/// type decorators (and floats without a trailing "."), and other values
/// as SUP.
fn format_field(s: &mut String, v: &Value) {
    let v = go_under(v);
    match v {
        Value::Bytes(b) if b.is_empty() => {}
        Value::String(x) => s.push_str(x),
        Value::Null | Value::Missing => {}
        // Integers and bools, whose SUP is their digits or name, possibly
        // followed by a decorator.
        Value::Uint8(_)
        | Value::Uint16(_)
        | Value::Uint32(_)
        | Value::Uint64(_)
        | Value::Int8(_)
        | Value::Int16(_)
        | Value::Int32(_)
        | Value::Int64(_)
        | Value::Bool(_) => crate::jsonio::writer::push_int_or_bool(s, v),
        Value::Float16(_) | Value::Float32(_) | Value::Float64(_) => {
            let f = crate::jsonio::writer::format_primitive(v);
            s.push_str(f.strip_suffix('.').unwrap_or(&f));
        }
        v if is_primitive(v) => s.push_str(&crate::jsonio::writer::format_primitive(v)),
        v => s.push_str(&superdb::sup::format_value(v)),
    }
}

/// Calls `f` with each value of the flattened fields of a record (see
/// [`flatten`]), in order.
fn for_each_leaf<'a>(fields: &'a [(String, Value)], f: &mut impl FnMut(&'a Value)) {
    stacker::maybe_grow(64 * 1024, 2 << 20, || {
        for (_, v) in fields {
            match crate::flatten::under_named(v) {
                Value::Record(inner) => for_each_leaf(inner, f),
                _ => f(v),
            }
        }
    })
}

/// True if the flattened fields of a record have the names `names`.
fn same_names(names: &[String], fields: &[(String, Value)]) -> bool {
    fn walk<'n>(
        names: &mut std::slice::Iter<'n, String>,
        prefix: &mut String,
        fields: &[(String, Value)],
    ) -> bool {
        stacker::maybe_grow(64 * 1024, 2 << 20, || {
            for (name, v) in fields {
                let len = prefix.len();
                prefix.push_str(name);
                let ok = match crate::flatten::under_named(v) {
                    Value::Record(inner) => {
                        prefix.push('.');
                        walk(names, prefix, inner)
                    }
                    _ => names.next().is_some_and(|n| *n == *prefix),
                };
                prefix.truncate(len);
                if !ok {
                    return false;
                }
            }
            true
        })
    }
    let mut it = names.iter();
    walk(&mut it, &mut String::new(), fields) && it.next().is_none()
}

/// Go's `Value.Under`: the value inside union, named, ref and super
/// values (but not, unlike `Value::under`, option values).
fn go_under(v: &Value) -> &Value {
    let mut v = v;
    while let Value::Union(_, x) | Value::Named(_, x) | Value::Ref(_, x) | Value::Super(_, x, _) = v
    {
        v = x;
    }
    v
}

/// Whether `v` is of a primitive type (Go's `id < IDTypeComplex`).
fn is_primitive(v: &Value) -> bool {
    match v {
        Value::Reserved(t, _) => t.primitive().is_some(),
        Value::Record(_)
        | Value::Array(..)
        | Value::Set(..)
        | Value::Map(..)
        | Value::Union(..)
        | Value::Enum(..)
        | Value::Error(_)
        | Value::Named(..)
        | Value::Ref(..)
        | Value::Option(..)
        | Value::Super(..) => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use superdb::Context;

    use super::*;
    use crate::{Reader as _, Writer as _};

    fn read_all(input: &str, delim: char) -> Result<Vec<String>, String> {
        let sctx = Context::new();
        let mut r = Reader::new(&sctx, input.as_bytes(), ReaderOpts { delim });
        let mut out = Vec::new();
        while let Some(v) = r.read().map_err(|e| e.to_string())? {
            out.push(superdb::sup::format_value(&v));
        }
        Ok(out)
    }

    #[test]
    fn reader() {
        let ok = |input, want: &[&str]| assert_eq!(read_all(input, ',').unwrap(), want);
        ok("a,b\r\n\n x, y", &[r#"{a:"x",b:"y"}"#]);
        ok("a,b\n\"x\"\"y\",\n", &[r#"{a:"x\"y",b:null}"#]);
        // A "\r" is data except at the end of a line or the input.
        ok("a\nx\ry\r\n\r", &[r#"{a:"x\ry"}"#]);
        ok("a\n\"x\r\ny\"\r\n", &[r#"{a:"x\ny"}"#]);
        // A line of spaces is a record, but an empty one isn't.
        ok("a\n\n  \nx\n", &["{a:null}", r#"{a:"x"}"#]);
        // An unterminated quote ends at the end of the input.
        ok("a,b\n1,\"x\ny", &[r#"{a:1.,b:"x\ny"}"#]);
    }

    #[test]
    fn reader_errors() {
        assert_eq!(
            read_all("a,b\n1,\"x\ny\"\n1\n", ',').unwrap_err(),
            "record on line 4: wrong number of fields"
        );
        assert_eq!(read_all("a,b\n", ',').unwrap_err(), "empty csv file");
        for delim in ['"', '\r', '\n', 'é'] {
            assert_eq!(
                read_all("a\n1\n", delim).unwrap_err(),
                "csv: invalid field or comment delimiter"
            );
        }
    }

    /// Fields with leading space are quoted, so they read back the same.
    #[test]
    fn writer_quotes() {
        let sctx = Context::new();
        let sup = r#"{a:"x",b:"y,z",c:" d",d:"e\"f",e:null,f:"g\nh"}"#;
        let v = superdb::sup::parse_value(&sctx, sup).unwrap();
        let mut w = Writer::new(Vec::new(), WriterOpts::default());
        w.write(&v).unwrap();
        let out = String::from_utf8(w.into_inner()).unwrap();
        assert_eq!(out, "a,b,c,d,e,f\nx,\"y,z\",\" d\",\"e\"\"f\",,\"g\nh\"\n");
        assert_eq!(read_all(&out, ',').unwrap(), [sup]);
    }

    /// Flattening that gives two columns the same name is an error, as
    /// it is for zeek output.  (Go panics.)
    #[test]
    fn duplicate_flattened_column() {
        let sctx = Context::new();
        let v = superdb::sup::parse_value(&sctx, r#"{"a.b":1,a:{b:2}}"#).unwrap();
        for delim in [',', '\t'] {
            let opts = WriterOpts {
                delim,
                ..WriterOpts::default()
            };
            let mut w = Writer::new(Vec::new(), opts);
            let err = w.write(&v).unwrap_err();
            assert_eq!(err.to_string(), r#"duplicate field: "a.b""#);
            assert!(w.into_inner().is_empty());
            // After a record with other names.
            let mut w = Writer::new(Vec::new(), opts);
            w.write(&superdb::sup::parse_value(&sctx, "{x:1}").unwrap())
                .unwrap();
            let err = w.write(&v).unwrap_err();
            assert_eq!(err.to_string(), r#"duplicate field: "a.b""#);
        }
    }
}
