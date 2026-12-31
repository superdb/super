//! CSV and TSV (Go's `sio/csvio`).
//!
//! | Rust module  | Go source |
//! |--------------|-----------|
//! | `csv`        | Go's `encoding/csv` |
//! | `preprocess` | `sio/csvio/preprocess.go` |
//! | this module  | `sio/csvio/{reader,writer}.go` |

mod csv;
mod preprocess;

use std::io::{BufRead, BufReader, Write};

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
    reader: csv::Reader<BufReader<Preprocess<R>>>,
    sctx: Context,
    hdr: Option<Vec<String>>,
    /// Set once a record has been read.
    valid: bool,
}

impl<R: BufRead> Reader<R> {
    pub fn new(sctx: &Context, r: R, opts: ReaderOpts) -> Reader<R> {
        let delim = if opts.delim == '\0' { ',' } else { opts.delim };
        Reader {
            reader: csv::Reader::new(
                BufReader::new(Preprocess::new(r, delim)),
                delim,
                // Go's TrimLeadingSpace trims spaces after a field too, if
                // the delimiter is one, so it's set only if it isn't.
                !is_space(delim),
            ),
            sctx: sctx.clone(),
            hdr: None,
            valid: false,
        }
    }
}

impl<R: BufRead> crate::Reader for Reader<R> {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        self.read_header()?;
        let Some(rec) = self.reader.read()? else {
            if !self.valid {
                return Err(Error::new(EMPTY));
            }
            return Ok(None);
        };
        let hdr = self.hdr.as_ref().expect("a header");
        let mut fields = Vec::with_capacity(rec.len());
        for f in &rec {
            let Ok(s) = std::str::from_utf8(f) else {
                return Err(Error::new("input is not UTF-8 input"));
            };
            fields.push(s);
        }
        if fields.len() != hdr.len() {
            return Err(Error::new("length of record doesn't match heading"));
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
        Ok(Some(val))
    }

    fn header(&mut self) -> Result<Option<Vec<String>>, Error> {
        self.read_header()?;
        Ok(self.hdr.clone())
    }
}

/// Go's error for an input without records.
const EMPTY: &str = "empty csv file";

impl<R: BufRead> Reader<R> {
    /// Reads the header if it hasn't been read.
    fn read_header(&mut self) -> Result<(), Error> {
        if !csv::valid_delim(self.reader_delim()) {
            return Err(Error::new("csv: invalid field or comment delimiter"));
        }
        if self.hdr.is_none() {
            let Some(rec) = self.reader.read()? else {
                return Err(Error::new(EMPTY));
            };
            // Go keeps the header's bytes; a field name must be UTF-8
            // here.
            self.hdr = Some(
                rec.iter()
                    .map(|f| String::from_utf8_lossy(f).into_owned())
                    .collect(),
            );
        }
        Ok(())
    }
}

impl<R: BufRead> Reader<R> {
    fn reader_delim(&self) -> char {
        self.reader.comma()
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
    encoder: csv::Writer<W>,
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
            encoder: csv::Writer::new(w, delim),
            header: !opts.no_header,
            first: None,
            line: String::new(),
            field: String::new(),
        }
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.encoder.into_inner()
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
                    self.encoder.write(&names)?;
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
            self.encoder.push_field(&mut self.line, n, &self.field);
            n += 1;
        });
        self.encoder.write_line(&mut self.line)
    }

    fn close(&mut self) -> Result<(), Error> {
        self.encoder.get_mut().flush()?;
        Ok(())
    }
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
    use crate::Writer as _;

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
