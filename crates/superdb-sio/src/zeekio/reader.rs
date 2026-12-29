//! Reading Zeek TSV logs (Go's `sio/zeekio/{reader,parser,builder}.go`).

use std::io::{BufRead, Read};
use std::net::IpAddr;

use ipnet::IpNet;
use superdb::{Context, Field, Type, Value};

use super::escape::{escape_zeek_hex, unescape_zeek_string};
use super::time::parse_time;
use crate::Error;
use crate::util::{go_quote, normalize_set, strconv};

/// Go's `MaxLineSize`: the size of its scanner buffer, which must hold a
/// line and its "\n", so the longest line accepted is one byte shorter.
pub const MAX_LINE_SIZE: usize = 50 * 1024 * 1024;

/// Reads a Zeek TSV log as records whose fields are nullable (a union of
/// the field's type and null), as Go's reader does.  The `#fields` and
/// `#types` directives define the record type; a dotted field name
/// (`id.orig_h`) becomes a field of a nested record; and a `#path`
/// directive adds a `_path` field.  Zeek's `enum` and `port` types become
/// the named types `zenum` (a string) and `port` (a uint16).
pub struct Reader<R> {
    reader: R,
    parser: Parser,
    /// The number of the line read last.
    lines: usize,
    line: Vec<u8>,
}

impl<R: BufRead> Reader<R> {
    /// Returns a reader whose types are created in `sctx`.
    pub fn new(sctx: &Context, reader: R) -> Reader<R> {
        Reader {
            reader,
            parser: Parser::new(sctx),
            lines: 0,
            line: Vec::new(),
        }
    }

    /// Reads the next line, without its line ending (Go's `bufio.Scanner`
    /// with `ScanLines`: "\n", and a "\r" before it, end a line).
    /// Returns false at the end of the input.
    fn next_line(&mut self) -> Result<bool, Error> {
        self.line.clear();
        let n = Read::by_ref(&mut self.reader)
            .take(MAX_LINE_SIZE as u64)
            .read_until(b'\n', &mut self.line)?;
        if n == 0 {
            return Ok(false);
        }
        if self.line.last() == Some(&b'\n') {
            self.line.pop();
        } else if self.line.len() == MAX_LINE_SIZE {
            // Go's bufio.Scanner holds a line and its "\n" in a buffer of
            // at most MAX_LINE_SIZE bytes, so a line that fills the buffer
            // is too long even at the end of the input.
            return Err(Error::new("line too long"));
        }
        if self.line.last() == Some(&b'\r') {
            self.line.pop();
        }
        Ok(true)
    }
}

impl<R: BufRead> crate::Reader for Reader<R> {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        loop {
            self.lines += 1;
            let lines = self.lines;
            let e = |err: Error| err.prefixed(&format!("line {lines}"));
            if !self.next_line().map_err(e)? {
                return Ok(None);
            }
            if self.line.is_empty() {
                continue;
            }
            if self.line[0] == b'#' {
                let line = std::mem::take(&mut self.line);
                let res = self.parser.parse_directive(&line);
                self.line = line;
                res.map_err(e)?;
                continue;
            }
            return self.parser.parse_value(&self.line).map(Some).map_err(e);
        }
    }
}

/// A field of the header: a name and a type, which is `None` for an
/// empty column that `zeek-cut` leaves for a missing field (and for a
/// field whose type hasn't been given yet).
#[derive(Clone, Default)]
struct HeaderField {
    name: String,
    typ: Option<Type>,
}

/// Go's `Parser`: the state of the header directives and the record type
/// they define.
struct Parser {
    sctx: Context,
    separator: String,
    path: String,
    fields: Vec<HeaderField>,
    needfields: bool,
    needtypes: bool,
    /// The record type of the values, once the header defines it (Go's
    /// `descriptor`).
    descriptor: Option<Descriptor>,
}

/// The record type of the values and how to build them.
struct Descriptor {
    /// The record type's fields.
    fields: Vec<Field>,
    /// Whether a `_path` field was added as the first field.
    addpath: bool,
    /// For each typed column in the order the record type has them, the
    /// index of its column in the line.
    source_fields: Vec<usize>,
}

/// Go's `ErrBadRecordDef`.
fn bad_record_def() -> Error {
    Error::new("bad types/fields definition in zeek header")
}

fn bad_field(field: &str) -> Error {
    Error::new(format!(
        "encountered bad header field {field} parsing zeek log"
    ))
}

impl Parser {
    fn new(sctx: &Context) -> Parser {
        Parser {
            sctx: sctx.clone(),
            separator: " ".into(),
            path: String::new(),
            fields: Vec::new(),
            needfields: false,
            needtypes: false,
            descriptor: None,
        }
    }

    /// Go's `ParseDirective`.  The directive's words are split at the
    /// separator, which is a space until a `#separator` directive sets
    /// it.
    fn parse_directive(&mut self, line: &[u8]) -> Result<(), Error> {
        let line = line.strip_prefix(b"#").unwrap_or(line);
        // Go converts the line to a string, so a word's invalid UTF-8
        // survives; a lossy conversion is fine here since only names and
        // types are kept, and neither can usefully hold invalid UTF-8.
        let line = String::from_utf8_lossy(line);
        let tokens: Vec<&str> = split(&line, &self.separator);
        let two = |name: &str| -> Result<&str, Error> {
            if tokens.len() != 2 {
                return Err(bad_field(name));
            }
            Ok(tokens[1])
        };
        match tokens[0] {
            "separator" => {
                let sep = two("separator")?;
                self.separator =
                    String::from_utf8_lossy(&unescape_zeek_string(sep.as_bytes())).into_owned();
            }
            "set_separator" => {
                two("set_separator")?;
            }
            "empty_field" => {
                let v = two("empty_field")?;
                if v != "(empty)" {
                    return Err(bad_field(&format!(
                        "#empty_field (non-standard value '{v}')"
                    )));
                }
            }
            "unset_field" => {
                let v = two("unset_field")?;
                if v != "-" {
                    return Err(bad_field(&format!(
                        "#unset_field (non-standard value '{v}')"
                    )));
                }
            }
            "path" => {
                let v = two("path")?;
                self.path = if v == "-" { String::new() } else { v.into() };
            }
            "open" => {
                two("open")?;
            }
            "close" => {
                if tokens.len() > 2 {
                    return Err(bad_field("close"));
                }
            }
            "fields" => {
                if tokens.len() < 2 {
                    return Err(bad_field("fields"));
                }
                self.parse_fields(&tokens[1..]);
            }
            "types" => {
                if tokens.len() < 2 {
                    return Err(bad_field("types"));
                }
                self.parse_types(&tokens[1..])?;
            }
            // Go counts unknown directives and otherwise ignores them.
            _ => {}
        }
        Ok(())
    }

    fn parse_fields(&mut self, names: &[&str]) {
        if self.fields.len() != names.len() {
            self.fields = vec![HeaderField::default(); names.len()];
            self.needtypes = true;
        }
        for (f, name) in self.fields.iter_mut().zip(names) {
            f.name = name.to_string();
        }
        self.needfields = false;
        self.descriptor = None;
    }

    fn parse_types(&mut self, types: &[&str]) -> Result<(), Error> {
        if self.fields.len() != types.len() {
            self.fields = vec![HeaderField::default(); types.len()];
            self.needfields = true;
        }
        for (k, name) in types.iter().enumerate() {
            if name.is_empty() && self.fields[k].name.is_empty() {
                // zeek-cut leaves empty columns for missing fields.
                self.fields[k].typ = None;
                continue;
            }
            self.fields[k].typ = Some(self.parse_type(name)?);
        }
        self.needtypes = false;
        self.descriptor = None;
        Ok(())
    }

    /// Go's `parseType`: a primitive type, `set[primitive]`, or
    /// `vector[primitive]`, each nullable.
    fn parse_type(&self, input: &str) -> Result<Type, Error> {
        let input = trim_space(input);
        if let Some((word, rest)) = input.split_once('[')
            && let Some(inner) = rest.strip_suffix(']')
            && let Ok(typ) = self.parse_primitive_type(inner)
        {
            if word == "set" {
                return Ok(self.sctx.nullable(&self.sctx.lookup_type_set(&typ)));
            }
            if word == "vector" {
                return Ok(self.sctx.nullable(&self.sctx.lookup_type_array(&typ)));
            }
        }
        self.parse_primitive_type(input)
    }

    fn parse_primitive_type(&self, input: &str) -> Result<Type, Error> {
        let input = trim_space(input);
        let typ = match input {
            "addr" => Type::IP,
            "bool" => Type::BOOL,
            "count" => Type::UINT64,
            "double" => Type::FLOAT64,
            "enum" => self.sctx.lookup_type_named("zenum", &Type::STRING)?,
            "int" => Type::INT64,
            "interval" => Type::DURATION,
            "port" => self.sctx.lookup_type_named("port", &Type::UINT16)?,
            "string" => Type::STRING,
            "subnet" => Type::NET,
            "time" => Type::TIMESTAMP,
            _ => return Err(Error::new(format!("unknown type: {input}"))),
        };
        Ok(self.sctx.nullable(&typ))
    }

    /// Go's `setDescriptor`.
    fn set_descriptor(&mut self) -> Result<(), Error> {
        if self.fields.is_empty() || self.needfields || self.needtypes {
            return Err(bad_record_def());
        }
        if self
            .fields
            .iter()
            .any(|f| f.typ.is_none() && !f.name.is_empty())
        {
            return Err(bad_record_def());
        }
        let (fields, source_fields) = coalesce_record_fields(&self.fields);
        let (fields, addpath) = unflatten(&self.sctx, fields, !self.path.is_empty())?;
        // Check the record type (e.g., for duplicate fields) as Go's
        // LookupTypeRecord does.
        self.sctx.lookup_type_record(fields.clone())?;
        self.descriptor = Some(Descriptor {
            fields,
            addpath,
            source_fields,
        });
        Ok(())
    }

    /// Go's `ParseValue`: builds a record from a line of values separated
    /// by tabs.
    fn parse_value(&mut self, line: &[u8]) -> Result<Value, Error> {
        if self.descriptor.is_none() {
            self.set_descriptor()?;
        }
        let d = self.descriptor.as_ref().unwrap();
        let mut fields = d.fields.as_slice();
        let mut out = Vec::with_capacity(fields.len());
        if !self.path.is_empty() && d.addpath {
            if fields[0].name != "_path" {
                return Err(Error::new("no _path in field 0"));
            }
            out.push(("_path".to_string(), Value::String(self.path.clone())));
            fields = &fields[1..];
        }
        let columns: Vec<&[u8]> = line.split(|&c| c == b'\t').collect();
        let num_columns = self.fields.len();
        if columns.len() > num_columns {
            return Err(Error::new("too many values"));
        } else if columns.len() < num_columns {
            return Err(Error::new("too few values"));
        }
        let reordered: Vec<&[u8]> = d.source_fields.iter().map(|&s| columns[s]).collect();
        let mut values = reordered.as_slice();
        append_fields(&mut out, fields, &mut values)?;
        if !values.is_empty() {
            return Err(Error::new("too many values"));
        }
        Ok(Value::Record(out))
    }
}

/// Go's `strings.Split(s, sep)`.  An empty separator splits after each
/// UTF-8 sequence.
fn split<'a>(s: &'a str, sep: &str) -> Vec<&'a str> {
    if sep.is_empty() {
        return s
            .char_indices()
            .map(|(i, c)| &s[i..i + c.len_utf8()])
            .collect();
    }
    s.split(sep).collect()
}

/// Go's `strings.TrimSpace`.
fn trim_space(s: &str) -> &str {
    s.trim_matches(crate::util::is_space)
}

/// Go's `appendFields`: builds the values of `fields` from the columns in
/// `values`, taking one column for each field that isn't a record.
fn append_fields(
    out: &mut Vec<(String, Value)>,
    fields: &[Field],
    values: &mut &[&[u8]],
) -> Result<(), Error> {
    const EMPTY_CONTAINER: &[u8] = b"(empty)";
    for f in fields {
        if values.is_empty() {
            return Err(Error::new("too few values"));
        }
        if let Type::Record(rec) = &f.ty {
            let mut inner = Vec::with_capacity(rec.len());
            append_fields(&mut inner, rec, values)?;
            out.push((f.name.clone(), Value::Record(inner)));
            continue;
        }
        let val = values[0];
        *values = &values[1..];
        let inner = nonnull_type(&f.ty);
        let v = match inner.under() {
            Type::Array(elem) | Type::Set(elem) => {
                if val == b"-" {
                    Value::Union(f.ty.clone(), Box::new(Value::Null))
                } else {
                    let mut elems = Vec::new();
                    if val != EMPTY_CONTAINER {
                        for e in val.split(|&c| c == b',') {
                            elems.push(build_primitive(elem, e)?);
                        }
                    }
                    let c = if matches!(inner, Type::Set(_)) {
                        Value::Set((**elem).clone(), normalize_set(elems)?)
                    } else {
                        Value::Array((**elem).clone(), elems)
                    };
                    Value::Union(f.ty.clone(), Box::new(c))
                }
            }
            _ => build_primitive(&f.ty, val)?,
        };
        out.push((f.name.clone(), v));
    }
    Ok(())
}

/// The member of a nullable union type (as from `Context::nullable`)
/// that isn't null (Go's `NullableUnionTagsAndType`).
fn nonnull_type(t: &Type) -> &Type {
    match t {
        Type::Union(members) if members.len() == 2 => {
            if members[0] == Type::NULL {
                &members[1]
            } else {
                &members[0]
            }
        }
        _ => panic!("zeekio: not a nullable union: {t:?}"),
    }
}

/// Go's `appendPrimitive`: a value of nullable type `typ` from its text,
/// where "-" is null.
fn build_primitive(typ: &Type, val: &[u8]) -> Result<Value, Error> {
    if val == b"-" {
        return Ok(Value::Union(typ.clone(), Box::new(Value::Null)));
    }
    let inner = nonnull_type(typ);
    let s = || String::from_utf8_lossy(val);
    use superdb::Primitive as P;
    let v = match inner.under().primitive() {
        Some(P::Int64) => Value::Int64(strconv::parse_int(val, 64)?),
        Some(P::Uint16) => Value::Uint16(strconv::parse_uint(val, 16)? as u16),
        Some(P::Uint64) => Value::Uint64(strconv::parse_uint(val, 64)?),
        Some(P::Duration) => Value::Duration(parse_time(val)?),
        Some(P::Timestamp) => Value::Timestamp(parse_time(val)?),
        Some(P::Float64) => Value::Float64(strconv::parse_float64(val)?),
        Some(P::Bool) => Value::Bool(strconv::parse_bool(val)?),
        Some(P::String) => {
            let mut b = unescape_zeek_string(val);
            if std::str::from_utf8(&b).is_err() {
                // Zeek escapes invalid UTF-8 this way in its JSON output
                // (see Go's builder.go).
                b = escape_zeek_hex(&b);
            }
            let s = String::from_utf8(b).expect("escaped to valid UTF-8");
            Value::String(superdb::nfc(&s).into_owned())
        }
        Some(P::Ip) => {
            let ip = s()
                .parse::<IpAddr>()
                .map_err(|_| Error::new(format!("invalid IP address {}", go_quote(val))))?;
            Value::Ip(ip)
        }
        Some(P::Net) => {
            let net = s()
                .parse::<IpNet>()
                .map_err(|_| Error::new(format!("invalid network {}", go_quote(val))))?;
            Value::Net(net.network(), net.prefix_len())
        }
        _ => panic!("zeekio: unexpected type {inner:?}"),
    };
    let v = match inner {
        Type::Named(n) => Value::Named(n.clone(), Box::new(v)),
        _ => v,
    };
    Ok(Value::Union(typ.clone(), Box::new(v)))
}

/// Go's `coalesceRecordFields`: the typed fields, permuted so the fields
/// of each nested record are adjacent, and the index of each one's
/// column.
fn coalesce_record_fields(fields: &[HeaderField]) -> (Vec<Field>, Vec<usize>) {
    let mut prefixes: std::collections::HashSet<String> = [String::new()].into();
    let mut out: Vec<Field> = Vec::new();
    let mut source: Vec<usize> = Vec::new();
    for (i, f) in fields.iter().enumerate() {
        let Some(typ) = &f.typ else { continue };
        out.push(Field::new(f.name.clone(), typ.clone()));
        source.push(i);
        let mut prefix = get_prefix(&f.name).to_string();
        while !prefixes.contains(&prefix) {
            prefixes.insert(prefix.clone());
            prefix = get_prefix(&prefix).to_string();
        }
        if !prefix.is_empty() {
            for j in (1..out.len()).rev() {
                if out[j - 1].name.starts_with(&prefix) {
                    // Move the field just added to j.
                    let f = out.pop().unwrap();
                    out.insert(j, f);
                    let s = source.pop().unwrap();
                    source.insert(j, s);
                    break;
                }
            }
        }
    }
    (out, source)
}

/// Go's `getPrefix`: `name` (without trailing periods) up to and
/// including its last period, or "" if it has none.
fn get_prefix(name: &str) -> &str {
    let name = name.trim_end_matches('.');
    match name.rfind('.') {
        Some(i) => &name[..=i],
        None => "",
    }
}

/// Go's `Unflatten`: makes the fields with dotted names fields of nested
/// records and, if `add_path` and there's no `_path` field, adds a
/// `_path` string field first.  Returns the fields and whether `_path`
/// was added.
pub(crate) fn unflatten(
    sctx: &Context,
    fields: Vec<Field>,
    add_path: bool,
) -> Result<(Vec<Field>, bool), Error> {
    let has_path = fields.iter().any(|f| f.name == "_path");
    let mut out = unflatten_record(sctx, &fields)?;
    if add_path && !has_path {
        out.insert(0, Field::new("_path", Type::STRING));
        return Ok((out, true));
    }
    Ok((out, false))
}

fn unflatten_record(sctx: &Context, fields: &[Field]) -> Result<Vec<Field>, Error> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < fields.len() {
        let f = &fields[i];
        let Some(dot) = f.name.find('.') else {
            out.push(f.clone());
            i += 1;
            continue;
        };
        // The leading fields that belong to the same record, with the
        // prefix removed from their names.
        let prefix = &f.name[..dot];
        let dotted = format!("{prefix}.");
        let nested: Vec<Field> = fields[i..]
            .iter()
            .take_while(|f| f.name.starts_with(&dotted))
            .map(|f| Field::new(&f.name[dotted.len()..], f.ty.clone()))
            .collect();
        let rec = unflatten_record(sctx, &nested)?;
        let typ = sctx.lookup_type_record(rec)?;
        out.push(Field::new(prefix, typ));
        i += nested.len();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Reader as _;

    /// As Go, a line of MAX_LINE_SIZE bytes is too long (the scanner's
    /// buffer must also hold its "\n"), and one byte less isn't.
    #[test]
    fn longest_line() {
        let sctx = Context::new();
        let header = b"#separator \\x09\n#fields\ta\n#types\tstring\n";
        let read = |len: usize| {
            let mut input = header.to_vec();
            input.extend(std::iter::repeat_n(b'x', len));
            input.push(b'\n');
            Reader::new(&sctx, &input[..]).read().map(|v| v.is_some())
        };
        assert!(read(MAX_LINE_SIZE - 1).unwrap());
        assert_eq!(
            read(MAX_LINE_SIZE).unwrap_err().to_string(),
            "line 4: line too long"
        );
    }
}
