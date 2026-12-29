//! Writing Zeek TSV logs (Go's `sio/zeekio/{writer,format,types}.go`).

use std::io::Write;

use superdb::{Context, Field, Type, Value};

use super::time::format_time;
use crate::Error;
use crate::flatten::{flatten, under_named};
use crate::util::{decode_rune, is_print};

/// Writes records as a Zeek TSV log.  Nested records are flattened into
/// fields with dotted names, a `_path` string field sets the `#path`
/// directive rather than being written, and a header (`#fields` and
/// `#types`) precedes the first record and each record whose type
/// differs from the one before it.  A record with a field whose type Zeek
/// can't represent (see [`zeek_type`]) is an error, as is a value that
/// isn't a record.
///
/// Like Go's writer, it expects defused values (Go's `anyio` puts a
/// defuser in front of it).
pub struct Writer<W: Write> {
    writer: W,
    /// Where the record types of the flattened records are created.
    sctx: Context,
    /// Whether the directives before the first `#path` or `#fields` have
    /// been written.
    started: bool,
    /// The path of the last header.
    path: String,
    /// The flattened record type of the last header.
    typ: Option<Type>,
}

impl<W: Write> Writer<W> {
    pub fn new(writer: W) -> Writer<W> {
        Writer {
            writer,
            sctx: Context::new(),
            started: false,
            path: String::new(),
            typ: None,
        }
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.writer
    }

    fn write_header(
        &mut self,
        fields: &[(String, Value)],
        typ: &Type,
        path: &str,
    ) -> Result<(), Error> {
        let mut b = String::new();
        if !self.started {
            b.push_str(
                "#separator \\x09\n#set_separator\t,\n#empty_field\t(empty)\n#unset_field\t-\n",
            );
        }
        // Go updates its header state as it goes, so the directives above
        // aren't repeated after an error below; it doesn't matter, since
        // an error ends the output.
        self.started = true;
        if path != self.path {
            self.path = path.to_string();
            b.push_str(&format!(
                "#path\t{}\n",
                if path.is_empty() { "-" } else { path }
            ));
        }
        if self.typ.as_ref() != Some(typ) {
            let tf = typ.fields().expect("a record type");
            b.push_str("#fields");
            for (name, _) in fields.iter().filter(|(n, _)| n != "_path") {
                b.push('\t');
                b.push_str(name);
            }
            b.push_str("\n#types");
            for f in tf.iter().filter(|f| f.name != "_path") {
                b.push('\t');
                b.push_str(&zeek_type(&f.ty)?);
            }
            b.push('\n');
        }
        self.writer.write_all(b.as_bytes())?;
        Ok(())
    }
}

impl<W: Write> crate::Writer for Writer<W> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        // Go's r.Under(): a record inside a union (or of a named, ref or
        // super type) is written like any other record.
        let mut val = val;
        while let Value::Union(_, x)
        | Value::Named(_, x)
        | Value::Ref(_, x)
        | Value::Super(_, x, _) = val
        {
            val = x;
        }
        let Some(fields) = flatten(val) else {
            return Err(Error::new(format!(
                "zeekio: not a record: {}",
                superdb::sup::format_value(val)
            )));
        };
        let mut tf = Vec::with_capacity(fields.len());
        for (name, v) in &fields {
            tf.push(Field::new(name.clone(), v.try_typ(&self.sctx)?));
        }
        let typ = self.sctx.lookup_type_record(tf)?;
        // Go's r.Deref("_path").AsString(): the field's value if it's a
        // string (or of a named string type), else "".
        let path = match fields.iter().find(|(n, _)| n == "_path") {
            Some((_, v)) => match under_named(v) {
                Value::String(s) => s.clone(),
                _ => String::new(),
            },
            None => String::new(),
        };
        if self.typ.as_ref() != Some(&typ) || path != self.path {
            self.write_header(&fields, &typ, &path)?;
            self.typ = Some(typ);
        }
        let mut line = String::new();
        let mut need_sep = false;
        for (name, v) in &fields {
            if name == "_path" {
                continue;
            }
            if need_sep {
                line.push('\t');
            }
            need_sep = true;
            format_any(&mut line, v, false);
        }
        line.push('\n');
        self.writer.write_all(line.as_bytes())?;
        Ok(())
    }

    fn close(&mut self) -> Result<(), Error> {
        self.writer.flush()?;
        Ok(())
    }
}

/// Go's `superTypeToZeek`: the Zeek name of a type, which must be a
/// primitive type Zeek has, an array (`vector`) or set of one, or a union
/// of one and null.  Zeek's `enum` and `port` are the named types `zenum`
/// and `port`.
pub fn zeek_type(typ: &Type) -> Result<String, Error> {
    use superdb::Primitive as P;
    let s = match typ {
        Type::Array(inner) => format!("vector[{}]", zeek_type(inner)?),
        Type::Set(inner) => format!("set[{}]", zeek_type(inner)?),
        Type::Primitive(p) => match p {
            P::Uint8 | P::Int8 | P::Int16 | P::Int32 | P::Int64 | P::Uint16 | P::Uint32 => {
                "int".into()
            }
            P::Uint64 => "count".into(),
            P::Float16 | P::Float32 | P::Float64 => "double".into(),
            P::Ip => "addr".into(),
            P::Net => "subnet".into(),
            P::Duration => "interval".into(),
            P::Bool => "bool".into(),
            P::String => "string".into(),
            P::Timestamp => "time".into(),
            _ => return Err(incompatible(typ)),
        },
        Type::Union(members) if members.len() == 2 && members[0] == Type::NULL => {
            zeek_type(&members[1])?
        }
        Type::Union(members) if members.len() == 2 && members[1] == Type::NULL => {
            zeek_type(&members[0])?
        }
        Type::Ref(r) => zeek_type(&r.1)?,
        Type::Named(n) if n.scope().is_empty() && n.name() == "zenum" => "enum".into(),
        Type::Named(n) if n.scope().is_empty() && n.name() == "port" => "port".into(),
        Type::Named(n) => zeek_type(n.inner())?,
        _ => return Err(incompatible(typ)),
    };
    Ok(s)
}

/// Go's `ErrIncompatibleZeekType` for `typ`.  Go formats the type with
/// %s, which prints its Go struct rather than its name
/// (port/DIVERGENCES.md).
fn incompatible(typ: &Type) -> Error {
    Error::new(format!(
        "type {}: type cannot be represented in zeek format",
        superdb::sup::format_type(typ)
    ))
}

/// Go's `formatAny`: appends the Zeek text of `val` to `out`.  Elements of
/// containers (`in_container`) escape commas too.
fn format_any(out: &mut String, val: &Value, in_container: bool) {
    match val.under() {
        Value::Array(_, elems) | Value::Set(_, elems) => {
            if elems.is_empty() {
                out.push_str("(empty)");
                return;
            }
            for (i, e) in elems.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                format_any(out, e, true);
            }
        }
        Value::Bool(b) => out.push(if *b { 'T' } else { 'F' }),
        Value::Duration(t) | Value::Timestamp(t) => out.push_str(&format_time(*t)),
        Value::Float16(f) | Value::Float32(f) => out.push_str(&format_float_f(f64::from(*f), true)),
        Value::Float64(f) => out.push_str(&format_float_f(*f, false)),
        Value::Int8(v) => out.push_str(&v.to_string()),
        Value::Int16(v) => out.push_str(&v.to_string()),
        Value::Int32(v) => out.push_str(&v.to_string()),
        Value::Int64(v) => out.push_str(&v.to_string()),
        Value::Uint8(v) => out.push_str(&v.to_string()),
        Value::Uint16(v) => out.push_str(&v.to_string()),
        Value::Uint32(v) => out.push_str(&v.to_string()),
        Value::Uint64(v) => out.push_str(&v.to_string()),
        Value::Ip(ip) => out.push_str(&ip.to_string()),
        Value::Net(ip, bits) => out.push_str(&format!("{ip}/{bits}")),
        Value::Null => out.push('-'),
        Value::String(s) => format_string(out, s, in_container),
        // zeek_type accepts no other type, so the writer never gets here.
        v => out.push_str(&superdb::sup::format_value(v)),
    }
}

/// Go's `strconv.FormatFloat(f, 'f', -1, bits)`: the shortest decimal
/// that reads back as `f`, without an exponent.
fn format_float_f(f: f64, single: bool) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "+Inf" } else { "-Inf" }.into();
    }
    if single {
        format!("{}", f as f32)
    } else {
        format!("{f}")
    }
}

/// Go's `formatString`: escapes a backslash as `\\`, and a tab, a comma in
/// a container, or a character that isn't printable as `\x` escapes of
/// its UTF-8 bytes.  The strings "-" and "(empty)", which would read back
/// as null or an empty container, are escaped too.
fn format_string(out: &mut String, s: &str, in_container: bool) {
    if s == "-" {
        out.push_str("\\x2d");
        return;
    }
    if s == "(empty)" {
        out.push_str("\\x28empty)");
        return;
    }
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let (r, n) = decode_rune(&b[i..]);
        let c = r.expect("a valid UTF-8 string");
        if c == '\\' {
            out.push_str("\\\\");
        } else if !is_print(c) || c == '\t' || (c == ',' && in_container) {
            // Go writes the hex digits of the code point here, which read
            // back as different bytes for code points from U+0080 on
            // (port/DIVERGENCES.md).
            for byte in &b[i..i + n] {
                out.push_str(&format!("\\x{byte:02x}"));
            }
        } else {
            out.push(c);
        }
        i += n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings() {
        let f = |s: &str, c: bool| {
            let mut out = String::new();
            format_string(&mut out, s, c);
            out
        };
        assert_eq!(f("-", false), "\\x2d");
        assert_eq!(f("(empty)", false), "\\x28empty)");
        assert_eq!(f("a\tb\\c", false), "a\\x09b\\\\c");
        assert_eq!(f("a,b", false), "a,b");
        assert_eq!(f("a,b", true), "a\\x2cb");
        assert_eq!(f("😁", false), "😁");
        assert_eq!(f("\u{200b}", false), "\\xe2\\x80\\x8b");
    }

    #[test]
    fn floats() {
        assert_eq!(format_float_f(1.5, false), "1.5");
        assert_eq!(format_float_f(0.0, false), "0");
        assert_eq!(format_float_f(1e21, false), "1000000000000000000000");
        assert_eq!(format_float_f(f64::from(0.1f32), true), "0.1");
        assert_eq!(format_float_f(f64::NEG_INFINITY, false), "-Inf");
    }
}
