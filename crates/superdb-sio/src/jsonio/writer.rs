//! Writing super-structured values as JSON (Go's `sio/jsonio/writer.go`).

use std::io::Write;

use superdb::Value;

use super::Error;

const BOOL_COLOR: &[u8] = b"\x1b[1m";
const FIELD_COLOR: &[u8] = b"\x1b[34;1m";
const NULL_COLOR: &[u8] = b"\x1b[2m";
const NUMBER_COLOR: &[u8] = b"\x1b[36m";
const PUNC_COLOR: &[u8] = b"";
const STRING_COLOR: &[u8] = b"\x1b[32m";
/// Go's `color.Reset.String()` when colors are enabled.
const RESET_COLOR: &[u8] = b"\x1b[0m";

#[derive(Clone, Debug, Default)]
pub struct WriterOpts {
    /// The indentation of pretty-printed output, or 0 for one value per
    /// line.
    pub pretty: usize,
    /// Disables terminal colors even if they're enabled.
    pub no_color: bool,
    /// Enables terminal colors.  Go's writer reads this from the global
    /// `color.Enabled`, which the CLI sets when output goes to a terminal.
    pub color: bool,
}

/// Writes values as JSON, one per line or pretty-printed.
///
/// Like Go's writer, it expects defused values (Go's `anyio` puts a
/// defuser in front of it).  A value of a super type is written as its
/// value of the fused type.
pub struct Writer<W: Write> {
    writer: W,
    buf: Vec<u8>,
    tab: usize,
    color: bool,
}

impl<W: Write> Writer<W> {
    pub fn new(writer: W, opts: WriterOpts) -> Writer<W> {
        Writer {
            writer,
            buf: Vec::new(),
            tab: opts.pretty,
            color: opts.color && !opts.no_color,
        }
    }

    /// Writes `val` followed by a newline, unless it's an option's none,
    /// which is skipped.
    pub fn write(&mut self, val: &Value) -> Result<(), Error> {
        if is_none(val) {
            return Ok(());
        }
        self.buf.clear();
        self.write_any(0, val)?;
        self.buf.push(b'\n');
        self.writer.write_all(&self.buf)?;
        self.writer.flush()?;
        Ok(())
    }

    /// Returns a mutable reference to the underlying writer.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.writer
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.writer
    }

    fn write_any(&mut self, tab: usize, val: &Value) -> Result<(), Error> {
        match under(val) {
            Value::Null => {
                self.write_color(b"null", NULL_COLOR);
                Ok(())
            }
            Value::Record(fields) => self.write_record(tab, fields),
            Value::Array(_, vals) | Value::Set(_, vals) => self.write_array(tab, vals),
            Value::Map(_, _, entries) => self.write_map(tab, entries),
            e @ Value::Enum(..) => {
                let s = convert_enum(e);
                self.write_color(marshal_string(s).as_bytes(), STRING_COLOR);
                Ok(())
            }
            Value::Error(inner) => self.write_error(tab, inner),
            Value::Option(_, v) => match v {
                Some(v) => self.write_any(tab, v),
                None => self.write_any(tab, &Value::Null),
            },
            v => self.write_primitive(v),
        }
    }

    fn write_record(&mut self, tab: usize, fields: &[(String, Value)]) -> Result<(), Error> {
        let tab = tab + self.tab;
        self.punc(b'{');
        if fields.is_empty() {
            self.punc(b'}');
            return Ok(());
        }
        let mut sep = false;
        for (name, val) in fields {
            if is_none(val) {
                continue;
            }
            if sep {
                self.punc(b',');
            }
            self.write_entry(tab, name, val)?;
            sep = true;
        }
        self.newline();
        self.indent(tab - self.tab);
        self.punc(b'}');
        Ok(())
    }

    fn write_array(&mut self, tab: usize, vals: &[Value]) -> Result<(), Error> {
        let tab = tab + self.tab;
        self.punc(b'[');
        if vals.is_empty() {
            self.punc(b']');
            return Ok(());
        }
        for (i, val) in vals.iter().enumerate() {
            if i != 0 {
                self.punc(b',');
            }
            self.newline();
            self.indent(tab);
            self.write_any(tab, val)?;
        }
        self.newline();
        self.indent(tab - self.tab);
        self.punc(b']');
        Ok(())
    }

    fn write_map(&mut self, tab: usize, entries: &[(Value, Value)]) -> Result<(), Error> {
        let tab = tab + self.tab;
        self.punc(b'{');
        if entries.is_empty() {
            self.punc(b'}');
            return Ok(());
        }
        for (i, (key, val)) in entries.iter().enumerate() {
            if i != 0 {
                self.punc(b',');
            }
            let key = map_key(key);
            self.write_entry(tab, &key, val)?;
        }
        self.newline();
        self.indent(tab - self.tab);
        self.punc(b'}');
        Ok(())
    }

    fn write_error(&mut self, tab: usize, inner: &Value) -> Result<(), Error> {
        let tab = tab + self.tab;
        self.punc(b'{');
        self.write_entry(tab, "error", inner)?;
        self.newline();
        self.indent(tab - self.tab);
        self.punc(b'}');
        Ok(())
    }

    fn write_entry(&mut self, tab: usize, name: &str, val: &Value) -> Result<(), Error> {
        self.newline();
        self.indent(tab);
        self.write_color(marshal_string(name).as_bytes(), FIELD_COLOR);
        self.punc(b':');
        if self.tab != 0 {
            self.buf.push(b' ');
        }
        self.write_any(tab, val)
    }

    fn write_primitive(&mut self, val: &Value) -> Result<(), Error> {
        let (text, color) = match val {
            Value::Duration(d) => (marshal_string(&format_duration(*d)), STRING_COLOR),
            Value::Timestamp(ts) => (marshal_string(&format_timestamp(*ts)), STRING_COLOR),
            Value::Int8(v) => (v.to_string(), NUMBER_COLOR),
            Value::Int16(v) => (v.to_string(), NUMBER_COLOR),
            Value::Int32(v) => (v.to_string(), NUMBER_COLOR),
            Value::Int64(v) => (v.to_string(), NUMBER_COLOR),
            Value::Uint8(v) => (v.to_string(), NUMBER_COLOR),
            Value::Uint16(v) => (v.to_string(), NUMBER_COLOR),
            Value::Uint32(v) => (v.to_string(), NUMBER_COLOR),
            Value::Uint64(v) => (v.to_string(), NUMBER_COLOR),
            Value::Float16(v) | Value::Float32(v) => marshal_float(f64::from(*v)),
            Value::Float64(v) => marshal_float(*v),
            Value::Bool(v) => (v.to_string(), BOOL_COLOR),
            Value::Bytes(b) => {
                let mut s = String::from("0x");
                for byte in b {
                    s.push_str(&format!("{byte:02x}"));
                }
                (marshal_string(&s), STRING_COLOR)
            }
            Value::String(s) => (marshal_string(s), STRING_COLOR),
            Value::Ip(_) | Value::Net(..) | Value::Uuid(_) | Value::Type(_) => {
                // Go formats these with netip and uuid, whose text is SUP's.
                (
                    marshal_string(&superdb::sup::format_value(val)),
                    STRING_COLOR,
                )
            }
            Value::Missing | Value::None => ("null".to_string(), STRING_COLOR),
            Value::Reserved(t, _) => {
                return Err(Error::new(format!("unsupported type: {t}")));
            }
            v => unreachable!("not a primitive value: {v:?}"),
        };
        self.write_color(text.as_bytes(), color);
        Ok(())
    }

    fn punc(&mut self, b: u8) {
        self.write_color(&[b], PUNC_COLOR);
    }

    fn write_color(&mut self, b: &[u8], code: &[u8]) {
        if self.color {
            self.buf.extend_from_slice(code);
        }
        self.buf.extend_from_slice(b);
        if self.color {
            self.buf.extend_from_slice(RESET_COLOR);
        }
    }

    fn newline(&mut self) {
        if self.tab > 0 {
            self.buf.push(b'\n');
        }
    }

    fn indent(&mut self, tab: usize) {
        self.buf.extend(std::iter::repeat_n(b' ', tab));
    }
}

/// Go's `Value.Under`: the value inside union and named values, and for a
/// super value, the value as a value of the fused type (its subtype is
/// ignored: Go's writers see defused values).
fn under(val: &Value) -> &Value {
    match val {
        Value::Union(_, v) | Value::Named(_, v) | Value::Super(_, v, _) => under(v),
        v => v,
    }
}

/// Go's `super.IsNone`: whether `val` is an option's none.
fn is_none(val: &Value) -> bool {
    match val {
        Value::Named(_, v) => is_none(v),
        Value::Option(_, None) => true,
        _ => false,
    }
}

/// The symbol of enum value `v`.
fn convert_enum(v: &Value) -> &str {
    v.enum_symbol().unwrap_or("<bad enum>")
}

/// Go's `mapKey`: the text of a map key, which is the string itself for a
/// string and otherwise its SUP (undecorated for a primitive).
fn map_key(key: &Value) -> String {
    match key {
        Value::String(s) => s.clone(),
        // Go switches on the kind, which looks through names, so a named
        // string is unquoted (TypeNamed.ID is its underlying type's ID).
        // For other named primitives, unions and enums Go panics (in
        // sup.FormatPrimitive or a type assertion); this formats the
        // underlying value.
        Value::Named(_, v) if !is_complex_kind(v) => map_key(v),
        Value::Union(_, v) => superdb::sup::format_value(v),
        Value::Enum(..) => convert_enum(key).to_string(),
        Value::Named(..)
        | Value::Record(_)
        | Value::Array(..)
        | Value::Set(..)
        | Value::Map(..)
        | Value::Error(_)
        | Value::Option(..)
        | Value::Super(..) => superdb::sup::format_value(key),
        v => format_primitive(v),
    }
}

/// Whether v's kind (under any names) is one mapKey formats as SUP: not
/// primitive, union or enum.
fn is_complex_kind(v: &Value) -> bool {
    match v {
        Value::Named(_, v) => is_complex_kind(v),
        Value::Record(_)
        | Value::Array(..)
        | Value::Set(..)
        | Value::Map(..)
        | Value::Error(_)
        | Value::Option(..)
        | Value::Super(..) => true,
        _ => false,
    }
}

/// Go's `sup.FormatPrimitive`: the SUP of a primitive value without a type
/// decorator.
fn format_primitive(v: &Value) -> String {
    // Go's SUP formats these as its JSON writer does; superdb's SUP writes
    // durations as Go's time.Duration does ("5m0s" for 5m).
    match v {
        Value::Duration(d) => return format_duration(*d),
        Value::Timestamp(ts) => return format_timestamp(*ts),
        _ => {}
    }
    let s = superdb::sup::format_value(v);
    let name = match v {
        Value::Reserved(t, _) => t.to_string(),
        v => match primitive_type_name(v) {
            Some(name) => name.to_string(),
            None => return s,
        },
    };
    match s.strip_suffix(&format!("::{name}")) {
        Some(s) => s.to_string(),
        None => s,
    }
}

/// The name of primitive value `v`'s type, which needs no `Context`.
fn primitive_type_name(v: &Value) -> Option<&'static str> {
    Some(match v {
        Value::Uint8(_) => "uint8",
        Value::Uint16(_) => "uint16",
        Value::Uint32(_) => "uint32",
        Value::Uint64(_) => "uint64",
        Value::Int8(_) => "int8",
        Value::Int16(_) => "int16",
        Value::Int32(_) => "int32",
        Value::Int64(_) => "int64",
        Value::Duration(_) => "duration",
        Value::Timestamp(_) => "time",
        Value::Float16(_) => "float16",
        Value::Float32(_) => "float32",
        Value::Float64(_) => "float64",
        Value::Bool(_) => "bool",
        Value::Bytes(_) => "bytes",
        Value::String(_) => "string",
        Value::Ip(_) => "ip",
        Value::Net(..) => "net",
        Value::Uuid(_) => "uuid",
        Value::Type(_) => "type",
        Value::Null => "null",
        _ => return None,
    })
}

/// Go's `encoding/json` encoding of a string with HTML escaping off.
fn marshal_string(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str("\\u00");
                out.push(HEX[(c as usize) >> 4] as char);
                out.push(HEX[(c as usize) & 0xf] as char);
            }
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Go's encoding of a float64 value: a JSON number, or for an infinity or
/// NaN, a string ("+Inf", "-Inf", "NaN").
fn marshal_float(f: f64) -> (String, &'static [u8]) {
    if f.is_nan() {
        return (marshal_string("NaN"), STRING_COLOR);
    }
    if f.is_infinite() {
        let s = if f > 0.0 { "+Inf" } else { "-Inf" };
        return (marshal_string(s), STRING_COLOR);
    }
    (format_json_float(f), NUMBER_COLOR)
}

/// Go's `encoding/json` `floatEncoder` for 64-bit floats: the shortest
/// decimal that round-trips, in fixed notation unless the magnitude is
/// below 1e-6 or at least 1e21, where it's in exponent notation with at
/// least one exponent digit.
pub(crate) fn format_json_float(f: f64) -> String {
    let abs = f.abs();
    let exp_form = abs != 0.0 && !(1e-6..1e21).contains(&abs);
    let (digits, exp) = shortest_digits(abs);
    let mut out = String::new();
    if f.is_sign_negative() {
        out.push('-');
    }
    if exp_form {
        // strconv.FormatFloat(f, 'e', -1, 64), with e-07 shortened to e-7.
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exp < 0 { '-' } else { '+' });
        let x = exp.unsigned_abs();
        if x < 10 && exp >= 0 {
            out.push('0');
        }
        out.push_str(&x.to_string());
    } else if exp < 0 {
        out.push_str("0.");
        for _ in 0..(-exp - 1) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let point = exp as usize + 1;
        if digits.len() <= point {
            out.push_str(&digits);
            for _ in digits.len()..point {
                out.push('0');
            }
        } else {
            out.push_str(&digits[..point]);
            out.push('.');
            out.push_str(&digits[point..]);
        }
    }
    out
}

/// The shortest decimal digits that round-trip to f (which is finite and
/// not negative) and the decimal exponent of the first digit.  When two
/// such digit strings are equally close to f, Go's strconv picks the even
/// one while Rust's `{:e}` rounds up (float32 9.959 is 9.958999633789062 in
/// Go), so this takes the length from `{:e}` and the digits from exact,
/// half-even rounding to that length.
fn shortest_digits(f: f64) -> (String, i32) {
    let split = |e: &str| {
        let (mantissa, exp) = e.split_once('e').unwrap();
        let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
        (digits, exp.parse::<i32>().unwrap())
    };
    let shortest = split(&format!("{f:e}"));
    let n = shortest.0.len();
    if n > 1 {
        let e = format!("{f:.*e}", n - 1);
        if e.parse::<f64>() == Ok(f) {
            return split(&e);
        }
    }
    shortest
}

/// Go's `nano.Duration.String`: years (of 365 days), days, hours and
/// minutes, then seconds (or a smaller unit) with a fraction.
pub(crate) fn format_duration(d: i64) -> String {
    if d == i64::MIN {
        return "-292y171d23h47m16.854775808s".to_string();
    }
    if d == 0 {
        return "0s".to_string();
    }
    const SECOND: i64 = 1_000_000_000;
    const MINUTE: i64 = 60 * SECOND;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    const YEAR: i64 = 365 * DAY;
    let mut b = String::new();
    let mut ns = d;
    if ns < 0 {
        ns = -ns;
        b.push('-');
    }
    for (name, size) in [("y", YEAR), ("d", DAY), ("h", HOUR), ("m", MINUTE)] {
        if ns >= size {
            let nunit = ns / size;
            ns -= nunit * size;
            if nunit > 0 {
                b.push_str(&nunit.to_string());
                b.push_str(name);
            }
            if ns == 0 {
                return b;
            }
        }
    }
    if ns % 1_000_000_000 == 0 {
        b.push_str(&(ns / 1_000_000_000).to_string());
        b.push('s');
    } else if ns > 1_000_000_000 {
        write_fixed_point(&mut b, ns, 1_000_000_000);
        b.push('s');
    } else if ns % 1_000_000 == 0 {
        b.push_str(&(ns / 1_000_000).to_string());
        b.push_str("ms");
    } else if ns > 1_000_000 {
        write_fixed_point(&mut b, ns, 1_000_000);
        b.push_str("ms");
    } else if ns % 1_000 == 0 {
        b.push_str(&(ns / 1_000).to_string());
        b.push_str("us");
    } else if ns > 1_000 {
        write_fixed_point(&mut b, ns, 1_000);
        b.push_str("us");
    } else {
        b.push_str(&ns.to_string());
        b.push_str("ns");
    }
    b
}

fn write_fixed_point(b: &mut String, mut ns: i64, mut scale: i64) {
    let v = ns / scale;
    ns -= v * scale;
    b.push_str(&v.to_string());
    b.push('.');
    scale /= 10;
    while ns > 0 {
        let digit = ns / scale;
        b.push((b'0' + digit as u8) as char);
        ns -= digit * scale;
        scale /= 10;
    }
}

/// A timestamp in nanoseconds as Go's `time.Time.Format(time.RFC3339Nano)`
/// in UTC.
pub(crate) fn format_timestamp(ts: i64) -> String {
    let secs = ts.div_euclid(1_000_000_000);
    let nanos = ts.rem_euclid(1_000_000_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let mut s = String::new();
    if y < 0 {
        s.push_str(&format!("-{:04}", -y));
    } else {
        s.push_str(&format!("{y:04}"));
    }
    s.push_str(&format!(
        "-{m:02}-{d:02}T{:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    ));
    if nanos != 0 {
        let f = format!("{nanos:09}");
        s.push('.');
        s.push_str(f.trim_end_matches('0'));
    }
    s.push('Z');
    s
}

/// The civil date of days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats() {
        for (f, s) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (1.0, "1"),
            (1.5, "1.5"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (1.25e-10, "1.25e-10"),
            (5e-324, "5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (123456.789, "123456.789"),
            (f64::from(0.1f32), "0.10000000149011612"),
            // Two 16-digit candidates are equally close; Go picks the even.
            (f64::from(9.959f32), "9.958999633789062"),
        ] {
            assert_eq!(format_json_float(f), s, "{f:e}");
        }
    }

    #[test]
    fn durations() {
        for (d, s) in [
            (0, "0s"),
            (1, "1ns"),
            (-1, "-1ns"),
            (1_500, "1.5us"),
            (60_000_000_000, "1m"),
            (90_500_000_000, "1m30.5s"),
            (86_400_000_000_000 * 367 + 1, "1y2d1ns"),
            (i64::MIN, "-292y171d23h47m16.854775808s"),
        ] {
            assert_eq!(format_duration(d), s, "{d}");
        }
    }

    #[test]
    fn strings() {
        assert_eq!(
            marshal_string("a\"\\\x08\x0c\n\r\t\x01\x7f<>&\u{2028}\u{2029}é"),
            "\"a\\\"\\\\\\b\\f\\n\\r\\t\\u0001\x7f<>&\\u2028\\u2029é\""
        );
    }

    // Go's mapKey formats a key of a primitive type without its decoration,
    // reserved types (int128, decimal) included.
    #[test]
    fn map_keys() {
        let int128 = Value::Reserved(
            superdb::Type::Primitive(superdb::Primitive::Int128),
            vec![1],
        );
        assert_eq!(map_key(&int128), "0x01");
        assert_eq!(map_key(&Value::Uint8(8)), "8");
        assert_eq!(map_key(&Value::Duration(300_000_000_000)), "5m");
        assert_eq!(map_key(&Value::String("s".into())), "s");
    }
}
