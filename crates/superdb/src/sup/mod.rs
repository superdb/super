//! SUP, the text format of SuperDB: a parser of SUP values and types and
//! a formatter of values.
//!
//! The parser (Go source: `sup/{lexer,parser*,analyzer,builder}.go`) reads
//! a stream of SUP values, with their type decorators and declarations,
//! into [`Value`]s whose types it creates in a [`Context`].  Its error
//! messages are Go's.
//!
//! The output follows the conventions of `super -s` (e.g., values of
//! super types are shown as values of their subtypes).

use std::cell::RefCell;
use std::io::Read;

use crate::context::Context;
use crate::error::{Error, Result};
use crate::types::Type;
use crate::value::Value;

mod analyzer;
mod ast;
mod decls;
mod formatter;
mod lexer;
mod literal;
mod parser;
#[cfg(test)]
mod scoped_tests;
mod text;
mod unicode_tables;

pub use formatter::{push_int, push_uint, quoted_name};
pub use lexer::{is_identifier, is_type_name};

impl From<lexer::LexError> for Error {
    fn from(err: lexer::LexError) -> Error {
        match err {
            lexer::LexError::Io(err) => Error::Io(err),
            err => Error::Message(err.to_string()),
        }
    }
}

/// A reader of a stream of SUP values (Go's `supio.Reader`).
pub struct Reader<'r> {
    parser: parser::Parser<'r>,
    sctx: Context,
    text: RefCell<text::Text>,
}

impl<'r> Reader<'r> {
    /// Returns a reader of the SUP values in `r`, whose types are created
    /// in `sctx`.
    pub fn new(sctx: &Context, r: impl Read + Send + 'r) -> Reader<'r> {
        Reader {
            parser: parser::Parser::new(r),
            sctx: sctx.clone(),
            text: Default::default(),
        }
    }

    /// Returns the next value, or `None` at the end of the input.
    pub fn read(&mut self) -> Result<Option<Value>> {
        let ast = match self.parser.parse_value() {
            Ok(Some(ast)) => ast,
            Ok(None) => return Ok(None),
            // The input ends inside a value (Go's io.EOF as an error).
            Err(err) => return Err(err.into()),
        };
        analyzer::Analyzer::new(&self.sctx, &self.text)
            .convert_and_build(&ast)
            .map(Some)
    }

    /// Returns the context of the values.
    pub fn context(&self) -> &Context {
        &self.sctx
    }
}

impl Iterator for Reader<'_> {
    type Item = Result<Value>;

    fn next(&mut self) -> Option<Result<Value>> {
        self.read().transpose()
    }
}

/// Parses the first SUP value in `text` (Go's `sup.ParseValue`), creating
/// its types in `sctx`.  Text after the value is ignored.
pub fn parse_value(sctx: &Context, text: &str) -> Result<Value> {
    let mut p = parser::Parser::new(text.as_bytes());
    let ast = match p.parse_value() {
        Ok(Some(ast)) => ast,
        Ok(None) | Err(lexer::LexError::Eof) => {
            return Err(Error::Message(format!(
                "invalid value: {}",
                literal::go_quote(text)
            )))
        }
        Err(err) => return Err(err.into()),
    };
    analyzer::Analyzer::new(sctx, &Default::default()).convert_and_build(&ast)
}

/// Parses the SUP type in `text` (Go's `sup.ParseType`), creating it in
/// `sctx`.
pub fn parse_type(sctx: &Context, text: &str) -> Result<Type> {
    let mut p = parser::Parser::new(text.as_bytes());
    let ast = p.parse_type()?;
    analyzer::Analyzer::new(sctx, &Default::default()).convert_type(&ast)
}

/// Go's `sup.ParsePrimitive`: the value of the literal `val_text` of the
/// primitive type named `type_text`.
pub fn parse_primitive(type_text: &str, val_text: &str) -> Result<Value> {
    let Some(p) = crate::types::Primitive::from_name(type_text) else {
        return Err(Error::Message(format!("no such type: {type_text}")));
    };
    analyzer::build_primitive(&Type::Primitive(p), val_text)
}

/// Go's `sup.QuotedString`: `s` as a SUP string literal.
pub fn quoted_string(s: &str) -> String {
    formatter::quoted_string(s)
}

/// Go's `sup.FormatType`: the SUP text of a type, with named types as
/// their names.
pub fn format_type(t: &Type) -> String {
    let mut f = formatter::Fmt::new(0);
    f.ty(0, formatter::Ty::of_type(t), false);
    f.out
}

/// Returns the declarations of the named types in `t` and of their scopes,
/// each on a line, in an order in which each type follows those it refers
/// to unless they're recursive.
pub(crate) fn declarations(t: &Type) -> Vec<String> {
    let mut f = formatter::Fmt::new(0);
    let d = f.decls.insert(Box::default());
    d.start();
    d.types(formatter::Ty::of_type(t));
    decls::write_decls(&mut f);
    f.out.lines().map(str::to_string).collect()
}

/// Formats values as a stream of SUP text as Go's `super -s` does: a
/// value of a super type is shown as a value of its subtype (as
/// [`Value::defuse`] makes it, but without a context), and a type
/// declaration (`type name=type`) precedes the first value that refers to
/// each named type.
pub struct Formatter {
    pretty: usize,
    superfused: bool,
    color: bool,
    /// Kept between values for its buffers and what it has declared.
    fmt: Option<formatter::Fmt>,
}

impl Default for Formatter {
    fn default() -> Formatter {
        Formatter::new()
    }
}

impl Formatter {
    /// Returns a new formatter.
    pub fn new() -> Formatter {
        Formatter::with_pretty(0)
    }

    /// Returns a new formatter that indents nested values by `pretty`
    /// spaces, one per line, as Go's `-pretty` (`super -S` is
    /// `-pretty 4`).  Zero formats each value on one line.
    pub fn with_pretty(pretty: usize) -> Formatter {
        Formatter {
            pretty,
            superfused: false,
            color: false,
            fmt: None,
        }
    }

    /// Returns the formatter showing values of super types as such
    /// (`super(value,<type>)`) rather than as values of their subtypes,
    /// as Go's `super -superfused` does.
    pub fn superfused(mut self) -> Formatter {
        self.superfused = true;
        self
    }

    /// Returns the formatter coloring its output with terminal escapes
    /// if `enabled`, as Go's does when output goes to a terminal.
    pub fn color(mut self, enabled: bool) -> Formatter {
        self.color = enabled;
        self
    }

    /// Returns the SUP text of `v`, preceded by declarations of the named
    /// types it refers to that weren't declared by earlier calls, each on a
    /// line of its own.
    pub fn format(&mut self, v: &Value) -> String {
        let mut out = String::new();
        self.format_to(v, &mut out);
        out
    }

    /// Appends what [`Formatter::format`] returns to `out`.
    pub fn format_to(&mut self, v: &Value, out: &mut String) {
        let defused;
        let v = if !self.superfused && v.contains_super() {
            defused = v.defuse_for_display();
            &defused
        } else {
            v
        };
        let mut f = self.fmt.take().unwrap_or_else(|| {
            let mut f = formatter::Fmt::new(self.pretty);
            f.colors = crate::color::Stack::new(self.color);
            f.decls = Some(Box::default());
            f
        });
        f.reset();
        f.defused = !self.superfused;
        if let Some(d) = f.decls.as_mut() {
            d.start();
            if formatter::value_type_decls(d, f.defused, v) {
                formatter::type_value_decls(d, v);
            }
        }
        decls::write_decls(&mut f);
        f.value_and_decorate(v);
        out.push_str(&f.out);
        self.fmt = Some(f);
    }
}

/// Returns the SUP text of `v` without type declarations, as Go's
/// `sup.FormatValue` but with a value of a super type shown as a value of
/// its subtype, as by [`Formatter`].
pub fn format_value(v: &Value) -> String {
    let defused;
    let v = if v.contains_super() {
        defused = v.defuse_for_display();
        &defused
    } else {
        v
    };
    let mut f = formatter::Fmt::new(0);
    f.value_and_decorate(v);
    f.out
}

/// Returns the SUP text of `v` without type declarations, as Go's
/// `sup.FormatValue`: a value of a super type keeps it (`{a:1}::any`).
pub fn format_value_fused(v: &Value) -> String {
    let mut f = formatter::Fmt::new(0);
    f.defused = false;
    f.value_and_decorate(v);
    f.out
}

/// 2^63, the least float above the range of int64.
const TWO_63: f64 = 9_223_372_036_854_775_808.0;

/// Formats a float as SUP does: an integral value as an integer followed by
/// a period and otherwise as Go's `strconv.FormatFloat(f, 'g', -1, bits)`.
pub(crate) fn format_float(v: f64, single: bool) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v.is_infinite() {
        return if v > 0.0 {
            "+Inf".into()
        } else {
            "-Inf".into()
        };
    }
    // Go formats -0 as `0.`, losing its sign (port/DIVERGENCES.md).
    if v == 0.0 && v.is_sign_negative() {
        return "-0.".into();
    }
    // An integral value in the range of int64 formats as an integer.
    // Go's f == float64(int64(f)) depends on how the platform converts
    // an out-of-range float (port/DIVERGENCES.md).
    let f = if single { v as f32 as f64 } else { v };
    if (-TWO_63..TWO_63).contains(&f) && f.trunc() == f {
        return format!("{}.", f as i64);
    }
    format_float_g(v, single)
}

/// Go's `strconv.FormatFloat(v, 'g', -1, bits)` where `bits` is 32 if
/// `single` (and `v` is then rounded to an `f32`) and 64 otherwise.
pub fn format_float_g(v: f64, single: bool) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v.is_infinite() {
        return if v > 0.0 {
            "+Inf".into()
        } else {
            "-Inf".into()
        };
    }
    // The shortest digits that round-trip and the decimal exponent.
    let e = if single {
        format!("{:e}", v as f32)
    } else {
        format!("{v:e}")
    };
    let (mantissa, exp) = e.split_once('e').unwrap();
    let mut exp: i32 = exp.parse().unwrap();
    let neg = mantissa.starts_with('-');
    let mut digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    if let Some((d, e)) = shortest_tie(v, single, digits.len()) {
        digits = d;
        exp = e;
    }
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if !(-4..6).contains(&exp) {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exp < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", exp.abs()));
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

pub(crate) use literal::format_duration;

/// Whether `v` can be a tie for [`shortest_tie`], cheaply: a tie at n
/// digits is an exact value of n + 1 <= 18 significant digits.  With `v` =
/// m x 2^-k, m odd, the exact value has the digits of m x 5^k, at least
/// those of 5^k, which has 19 digits for k = 26.  So a float with more than
/// 25 fractional bits (most of them) has no tie, and the exact formatting
/// of `shortest_tie` (n + 40 digits, the cost of every float to string
/// conversion) is needed only for the others.
fn may_tie(v: f64) -> bool {
    let bits = v.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32;
    let mut mant = bits & ((1 << 52) - 1);
    if exp != 0 {
        mant |= 1 << 52;
    }
    if mant == 0 {
        return true;
    }
    // v = mant x 2^e2, with mant odd
    let e2 = exp.max(1) - 1075 + mant.trailing_zeros() as i32;
    e2 >= -25
}

/// Go's shortest formatting rounds the exact value to the shortest digits
/// that read back as the value, half to even when both neighbors do,
/// where Rust's rounds half up.  Returns Go's digits and exponent of `v`
/// with `n` significant digits if they differ from Rust's.
fn shortest_tie(v: f64, single: bool, n: usize) -> Option<(String, i32)> {
    if !may_tie(v) {
        return None;
    }
    // The exact value to well past any tie: a tie at n digits is an exact
    // value of n + 1 digits ending in 5.
    let exact = format!("{:.*e}", n + 40, v.abs());
    let (mant, exp) = exact.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let digits: Vec<u8> = mant.bytes().filter(u8::is_ascii_digit).collect();
    if digits[n] != b'5' || digits[n + 1..].iter().any(|&d| d != b'0') {
        return None;
    }
    let down: String = digits[..n].iter().map(|&d| d as char).collect();
    // Round up with carry.
    let mut up = digits[..n].to_vec();
    let mut k = n;
    let mut up_exp = exp;
    loop {
        if k == 0 {
            up.insert(0, b'1');
            up.pop();
            up_exp += 1;
            break;
        }
        k -= 1;
        if up[k] == b'9' {
            up[k] = b'0';
        } else {
            up[k] += 1;
            break;
        }
    }
    let up: String = up.iter().map(|&d| d as char).collect();
    let reads_back = |d: &str, e: i32| {
        let s = format!("{}.{}e{e}", &d[..1], &d[1..]);
        if single {
            s.parse::<f32>().ok() == Some(v.abs() as f32)
        } else {
            s.parse::<f64>().ok() == Some(v.abs())
        }
    };
    let (ok_down, ok_up) = (reads_back(&down, exp), reads_back(&up, up_exp));
    if ok_down && ok_up {
        let even = (down.as_bytes()[n - 1] - b'0') % 2 == 0;
        return Some(if even { (down, exp) } else { (up, up_exp) });
    }
    None
}

/// Formats a timestamp in nanoseconds since the Unix epoch in RFC 3339 with
/// nanoseconds, as Go's `time.RFC3339Nano` in UTC.
pub(crate) fn format_timestamp(ts: i64) -> String {
    let secs = ts.div_euclid(1_000_000_000);
    let nanos = ts.rem_euclid(1_000_000_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let mut s = format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    );
    if nanos != 0 {
        let f = format!("{nanos:09}");
        s.push('.');
        s.push_str(f.trim_end_matches('0'));
    }
    s.push('Z');
    s
}

/// Returns the civil date of days since 1970-01-01 (from Howard Hinnant's
/// date algorithms).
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
    use crate::context::Context;
    use crate::types::Field;

    /// Colored output is Go's, byte for byte (from Go's `super -s` on a
    /// terminal), including the empty color pair Go writes when a
    /// decorator turns out to be unneeded.
    #[test]
    fn colors_match_go() {
        let c = Context::new();
        let v = parse_value(
            &c,
            r#"{s:"hi",n:1::uint8,e:error("x"),t:<int64>,u:[1,"a"],"q f":{}}"#,
        )
        .unwrap();
        let want = concat!(
            "{\x1b[38;5;4ms\x1b[0m:\x1b[38;5;2m\"hi\"\x1b[0m,",
            "\x1b[38;5;4mn\x1b[0m:\x1b[0m1\x1b[0m\x1b[38;5;249m::uint8\x1b[0m,",
            "\x1b[38;5;4me\x1b[0m:\x1b[38;5;1merror\x1b[0m(\x1b[38;5;2m\"x\"\x1b[0m),",
            "\x1b[38;5;4mt\x1b[0m:\x1b[38;5;249m\x1b[38;5;246m<int64>\x1b[38;5;249m\x1b[0m,",
            "\x1b[38;5;4mu\x1b[0m:[\x1b[0m1\x1b[0m,\x1b[38;5;2m\"a\"\x1b[0m]\x1b[38;5;249m\x1b[0m,",
            "\x1b[38;5;4m\"q f\"\x1b[0m:{}}\x1b[38;5;249m\x1b[0m",
        );
        let mut f = Formatter::new().color(true);
        assert_eq!(f.format(&v), want);
        // Twice, as the formatter keeps its state between values.
        assert_eq!(f.format(&v), want);
        assert!(!Formatter::new().format(&v).contains('\x1b'));
    }

    /// String values are put in stream-safe NFC, as Go's reader does with
    /// golang.org/x/text: a CGJ follows each 30 non-starters.
    #[test]
    fn strings_stream_safe_nfc() {
        let c = Context::new();
        let text = format!("\"a{}\"", "\u{301}".repeat(31));
        let want = format!("\u{e1}{}\u{34f}\u{301}", "\u{301}".repeat(29));
        assert_eq!(parse_value(&c, &text).unwrap(), Value::String(want));
    }

    /// A record that's a union member in a container of a named type
    /// keeps its none optional fields, so the record's type, which picks
    /// the member, reads back.  Go writes `[{a:1},1]::y`, which neither
    /// reader takes ("{a:int64}" is not in union type ...): see "SUP:
    /// union elements in a container of a known type" in
    /// port/DIVERGENCES.md.
    #[test]
    fn union_member_records_keep_none_optional_fields() {
        let c = Context::new();
        for (name, typ) in [
            ("y", "[int64|{a:int64,b?:string}]"),
            ("z", "{x:[int64|{a:int64,b?:string}]}"),
            ("s", "set[int64|{a:int64,b?:string}]"),
            ("v", "{x:{a:int64,b?:string}}"),
        ] {
            c.lookup_type_named(name, &parse_type(&c, typ).unwrap())
                .unwrap();
        }
        for (text, want) in [
            (
                "[{a:1,b?:none::string},1]::y",
                "[{a:1,b?:none::string},1]::y",
            ),
            (
                "{x:[{a:1,b?:none::string},1]}::z",
                "{x:[{a:1,b?:none::string},1]}::z",
            ),
            (
                "set[1,{a:1,b?:none::string}]::s",
                "set[1,{a:1,b?:none::string}]::s",
            ),
            // Not a union member: the named type implies the record's type,
            // so the none field is left out, as Go does.
            ("{x:{a:1,b?:none::string}}::v", "{x:{a:1}}::v"),
        ] {
            let v = parse_value(&c, text).unwrap();
            let got = format_value(&v);
            assert_eq!(got, want, "{text}");
            assert_eq!(parse_value(&c, &got).unwrap(), v, "{got} reads back");
        }
    }

    #[test]
    fn container_decorations_match_go() {
        // Expected output from `super -s` at e57d93de1.
        let c = Context::new();
        let int_str = c.must_lookup_type_union(&[Type::INT64, Type::STRING]);
        let three = c.must_lookup_type_union(&[Type::INT64, Type::STRING, Type::BOOL]);
        let u = |t: &Type, v: Value| Value::Union(t.clone(), Box::new(v));
        let s = |x: &str| Value::String(x.into());
        let cases = [
            (
                Value::Array(
                    int_str.clone(),
                    vec![u(&int_str, Value::Int64(1)), u(&int_str, s("a"))],
                ),
                r#"[1,"a"]"#,
            ),
            (
                Value::Array(int_str.clone(), vec![u(&int_str, Value::Int64(1))]),
                "[1]::[int64|string]",
            ),
            (
                Value::Array(
                    three.clone(),
                    vec![u(&three, Value::Int64(1)), u(&three, s("a"))],
                ),
                r#"[1,"a"]::[int64|bool|string]"#,
            ),
            (
                Value::Set(
                    int_str.clone(),
                    vec![u(&int_str, Value::Int64(1)), u(&int_str, s("a"))],
                ),
                r#"set[1,"a"]"#,
            ),
            (
                Value::Map(
                    Type::INT64,
                    int_str.clone(),
                    vec![(Value::Int64(1), u(&int_str, s("a")))],
                ),
                r#"map{1:"a"}::map{int64:int64|string}"#,
            ),
            (
                Value::Map(
                    Type::INT64,
                    int_str.clone(),
                    vec![
                        (Value::Int64(1), u(&int_str, s("a"))),
                        (Value::Int64(2), u(&int_str, Value::Int64(3))),
                    ],
                ),
                r#"map{1:"a",2:3}"#,
            ),
            (Value::Array(Type::INT64, vec![Value::Int64(1)]), "[1]"),
            (Value::Array(Type::NONE, vec![]), "[]"),
        ];
        for (v, want) in cases {
            assert_eq!(format_value(&v), want);
        }
        // Go makes a union of one type its member type, so it never
        // formats one; as its formatter would, the elements of a union
        // that are each seen aren't decorated.
        let one = c.must_lookup_type_union(&[Type::INT64]);
        let v = Value::Array(one.clone(), vec![u(&one, Value::Int64(1))]);
        assert_eq!(format_value(&v), "[1]");
    }

    #[test]
    fn formatting_creates_no_context() {
        // A context of a recursive named type is never freed, so formatting
        // mustn't create one per call.
        let c = Context::new();
        let (list, patch) = c.declare_type_named("list").unwrap();
        let next = c.nullable(&Type::Named(list.clone()));
        let rec = c.must_lookup_type_record(vec![Field::new("next", next)]);
        c.bind_type_named(patch.unwrap(), &rec).unwrap();
        let v = Value::Named(list, Box::new(Value::record([("next", Value::Null)])));
        let arr = Value::Array(
            Type::Named(match &c.lookup_by_name("list").unwrap() {
                Type::Named(n) => n.clone(),
                _ => unreachable!(),
            }),
            vec![v],
        );
        let before = crate::context::contexts_created();
        assert_eq!(format_value(&arr), "[{next:null}::list]");
        assert_eq!(arr.to_string(), "[{next:null}::list]");
        assert_eq!(crate::context::contexts_created(), before);
    }

    /// Returns the type list={next:list|null} in `c` and the value
    /// {next:null}::list.
    fn list(c: &Context) -> (Type, Value) {
        let (list, patch) = c.declare_type_named("list").unwrap();
        let next = c.nullable(&Type::Named(list.clone()));
        let rec = c.must_lookup_type_record(vec![Field::new("next", next)]);
        c.bind_type_named(patch.unwrap(), &rec).unwrap();
        let v = Value::Named(
            list.clone(),
            Box::new(Value::record([("next", Value::Null)])),
        );
        (Type::Named(list), v)
    }

    /// Returns super(all) value v of subtype `sub` in an array of super(all)
    /// that's itself in a super(all) value, so defusing it computes the
    /// array's element type from v's.
    fn super_in_super(c: &Context, v: Value, sub: Type) -> Value {
        let all = c.super_all();
        let inner = Value::Super(Type::ALL, Box::new(v), sub);
        let arr = Value::Array(all.clone(), vec![inner]);
        Value::Super(Type::ALL, Box::new(arr), c.lookup_type_array(&all))
    }

    #[test]
    fn formatting_super_values_creates_no_context() {
        let c = Context::new();
        let (list, v) = list(&c);
        let top = super_in_super(&c, v, list);
        let before = crate::context::contexts_created();
        assert_eq!(top.to_string(), "[{next:null}::list]");
        let mut f = Formatter::new();
        assert_eq!(
            f.format(&top),
            "type list={next:list|null}\n[{next:null}::list]"
        );
        assert_eq!(crate::context::contexts_created(), before);
    }

    #[test]
    fn super_values_defuse_for_display_as_in_a_context() {
        // Display defusing gives the SUP text that defusing in a context
        // does.
        let c = Context::new();
        let all = c.super_all();
        let int_str = c.must_lookup_type_union(&[Type::INT64, Type::STRING]);
        let sup = |v: Value, t: &Type| Value::Super(Type::ALL, Box::new(v), t.clone());
        let mixed = Value::Array(
            all.clone(),
            vec![
                sup(Value::Int64(1), &Type::INT64),
                sup(Value::String("a".into()), &Type::STRING),
            ],
        );
        let empty = Value::Array(all.clone(), vec![]);
        let one = Value::Array(all.clone(), vec![sup(Value::Int64(1), &Type::INT64)]);
        let opt = c.lookup_type_option(&all);
        let some = Value::Option(
            opt.clone(),
            Some(Box::new(sup(Value::Int64(2), &Type::INT64))),
        );
        let cases = [
            sup(mixed, &c.lookup_type_array(&all)),
            sup(empty, &c.lookup_type_array(&all)),
            sup(one.clone(), &c.lookup_type_array(&all)),
            sup(
                Value::record([("a", one), ("b", some)]),
                &c.must_lookup_type_record(vec![
                    Field::new("a", c.lookup_type_array(&all)),
                    Field::new("b", opt),
                ]),
            ),
            sup(
                Value::Union(int_str.clone(), Box::new(Value::Int64(3))),
                &int_str,
            ),
        ];
        for v in cases {
            assert_eq!(
                v.to_string(),
                format_value(&v.defuse(&Context::new()).unwrap()),
                "{v:?}"
            );
        }
    }

    /// Checks that `super -i sup -s` (with `$SUPER` set) reads each of
    /// `texts`, so that it's SUP Go accepts.
    fn go_reads(texts: &[String]) {
        let Ok(bin) = std::env::var("SUPER") else {
            return;
        };
        for text in texts {
            let out = std::process::Command::new(&bin)
                .args(["-i", "sup", "-s", "-"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write;
                    child.stdin.take().unwrap().write_all(text.as_bytes())?;
                    child.wait_with_output()
                })
                .unwrap();
            assert!(
                out.status.success(),
                "{text}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn unions_of_super_typed_members_defuse_for_display_as_in_a_context() {
        // A union with a member of a super type (e.g., string|[super(all)])
        // holding a container of super values: defused in a context, the
        // container gets its values' types, so it's a member only if the
        // union has that type too.
        let c = Context::new();
        let all = c.super_all();
        let sup = |v: Value, t: &Type| Value::Super(Type::ALL, Box::new(v), t.clone());
        let one = || sup(Value::Int64(1), &Type::INT64);
        let a = || sup(Value::String("a".into()), &Type::STRING);
        let int_str = c.must_lookup_type_union(&[Type::INT64, Type::STRING]);
        let rec_of = |t: &Type| c.must_lookup_type_record(vec![Field::new("a", t.clone())]);
        // Each kind: its type with element type t, and a value with
        // elements `vals` (of type super(all)).
        type Make<'a> = Box<dyn Fn(&Type) -> Type + 'a>;
        type Build<'a> = Box<dyn Fn(Vec<Value>) -> Value + 'a>;
        let kinds: Vec<(Make, Build)> = vec![
            (
                Box::new(|t| c.lookup_type_array(t)),
                Box::new(|vals| Value::Array(c.super_all(), vals)),
            ),
            (
                Box::new(|t| c.lookup_type_set(t)),
                Box::new(|vals| Value::Set(c.super_all(), vals)),
            ),
            (
                Box::new(|t| c.lookup_type_map(&Type::STRING, t)),
                Box::new(|vals| {
                    let entries = vals
                        .into_iter()
                        .enumerate()
                        .map(|(k, v)| (Value::String(format!("k{k}")), v))
                        .collect();
                    Value::Map(Type::STRING, c.super_all(), entries)
                }),
            ),
            (
                Box::new(|t| rec_of(t)),
                Box::new(|mut vals| Value::record([("a", vals.remove(0))])),
            ),
        ];
        let mut texts = Vec::new();
        for (make, build) in &kinds {
            let fused = make(&all);
            let members = [
                vec![fused.clone(), Type::STRING],
                vec![fused.clone(), make(&Type::INT64)],
                vec![fused.clone(), make(&Type::INT64), Type::STRING],
                vec![fused.clone(), make(&int_str)],
            ];
            for members in members {
                let u = c.must_lookup_type_union(&members);
                for vals in [vec![one()], vec![one(), a()], vec![]] {
                    if vals.is_empty() && !matches!(fused, Type::Array(_) | Type::Set(_)) {
                        continue;
                    }
                    let inner = Value::Union(u.clone(), Box::new(build(vals)));
                    let v = sup(Value::record([("a", inner)]), &rec_of(&u));
                    let want = format_value(&v.defuse(&Context::new()).unwrap());
                    assert_eq!(v.to_string(), want, "{v:?}");
                    texts.push(want);
                }
            }
        }
        go_reads(&texts);
    }

    #[test]
    fn mixed_bindings_in_super_values_dont_panic() {
        let (c1, c2) = (Context::new(), Context::new());
        let Type::Named(f1) = c1.lookup_type_named("foo", &Type::INT64).unwrap() else {
            unreachable!()
        };
        let Type::Named(f2) = c2.lookup_type_named("foo", &Type::STRING).unwrap() else {
            unreachable!()
        };
        let rec = Value::record([
            ("a", Value::Named(f1, Box::new(Value::Int64(1)))),
            ("b", Value::Named(f2, Box::new(Value::String("x".into())))),
        ]);
        let top = super_in_super(&c1, rec, Type::NULL);
        assert_eq!(top.to_string(), r#"[{a:1::foo,b:"x"::foo}]"#);
        let mut f = Formatter::new();
        assert_eq!(f.format(&top), "type foo=int64\n[{a:1::foo,b:\"x\"::foo}]");
    }

    #[test]
    fn mixed_bindings_dont_panic() {
        // A value can mix two contexts' bindings of a name, which has no
        // type; formatting it shows each binding's value.
        let (c1, c2) = (Context::new(), Context::new());
        let Type::Named(f1) = c1.lookup_type_named("foo", &Type::INT64).unwrap() else {
            unreachable!()
        };
        let Type::Named(f2) = c2.lookup_type_named("foo", &Type::STRING).unwrap() else {
            unreachable!()
        };
        let a = Value::Named(f1, Box::new(Value::Int64(1)));
        let b = Value::Named(f2, Box::new(Value::String("x".into())));
        let rec = Value::record([("a", a), ("b", b)]);
        assert_eq!(rec.to_string(), r#"{a:1::foo,b:"x"::foo}"#);
        // An array whose values aren't of its element type is formatted by
        // its values.
        let arr = Value::Array(Type::NULL, vec![rec.clone()]);
        assert_eq!(arr.to_string(), r#"[{a:1::foo,b:"x"::foo}]"#);
        let mut f = Formatter::new();
        assert_eq!(f.format(&rec), "type foo=int64\n{a:1::foo,b:\"x\"::foo}");
    }

    /// Reads `text` with a [`Reader`] and formats its values with a
    /// [`Formatter`], one per line, or returns the error.
    fn reformat(text: &str) -> std::result::Result<String, String> {
        let sctx = Context::new();
        let mut f = Formatter::new();
        let mut out = Vec::new();
        for v in Reader::new(&sctx, text.as_bytes()) {
            out.push(f.format(&v.map_err(|e| e.to_string())?));
        }
        Ok(out.join("\n"))
    }

    #[test]
    fn reads_and_formats_as_go() {
        // Go's output (`super -i sup -s`, less its "stdio:stdin: "
        // prefix on errors) at e57d93de1, except for the Go bug in
        // port/DIVERGENCES.md where Rust keeps the type of an empty
        // container at the top level.
        let ok = [
            ("1", "1"),
            ("1::uint8", "1::uint8"),
            ("-1::int8", "-1::int8"),
            ("1.5::float32", "1.5::float32"),
            ("1.::float16", "1.::float16"),
            (r#""a\tb""#, r#""a\tb""#),
            (r#""é""#, r#""é""#),
            ("0x0102", "0x0102"),
            ("10.1.2.3/8", "10.0.0.0/8"),
            ("fe80::1", "fe80::1"),
            (
                "123e4567-e89b-12d3-a456-426614174000",
                "123e4567-e89b-12d3-a456-426614174000",
            ),
            ("2024-03-01T12:34:56+01:00", "2024-03-01T11:34:56Z"),
            (
                r#"{a:1,b:"x",c:[1,2],"d e":set[3,1,2,1]}"#,
                r#"{a:1,b:"x",c:[1,2],"d e":set[1,2,3]}"#,
            ),
            ("{a?:1}", "{a?:1}"),
            // Ref types (sup/ztests/ref.yaml).
            (
                r#"{a:1::int32,b:"x"}::ref(01a2655e-0000-7000-8000-000000000000,{a:int32,b:string})"#,
                r#"{a:1,b:"x"}::ref(01a2655e-0000-7000-8000-000000000000,{a:int32,b:string})"#,
            ),
            (
                r#""s"::(int64|string)::ref(01a2655e-0000-7000-8000-000000000000,int64|string)"#,
                r#""s"::ref(01a2655e-0000-7000-8000-000000000000,int64|string)"#,
            ),
            (
                r#"[1::ref(01a2655e-0000-7000-8000-000000000000,int64|string),"s"::ref(01a2655e-0000-7000-8000-000000000000,int64|string)]"#,
                r#"[1,"s"]::[ref(01a2655e-0000-7000-8000-000000000000,int64|string)]"#,
            ),
            (
                r#"map{"k":"s"::ref(01a2655e-0000-7000-8000-000000000000,int64|string)}"#,
                r#"map{"k":"s"}::map{string:ref(01a2655e-0000-7000-8000-000000000000,int64|string)}"#,
            ),
            (
                r#"some(1::ref(01a2655e-0000-7000-8000-000000000000,int64))"#,
                r#"some(1::ref(01a2655e-0000-7000-8000-000000000000,int64))"#,
            ),
            (
                r#"error(1::ref(01a2655e-0000-7000-8000-000000000000,int64))"#,
                r#"error(1::ref(01a2655e-0000-7000-8000-000000000000,int64))"#,
            ),
            (
                r#"1::ref(01a2655e-0000-7000-8000-000000000000,int64|string)::(ref(01a2655e-0000-7000-8000-000000000000,int64|string)|bool)"#,
                r#"1::ref(01a2655e-0000-7000-8000-000000000000,int64|string)::(ref(01a2655e-0000-7000-8000-000000000000,int64|string)|bool)"#,
            ),
            (r#"[1,"a"]"#, r#"[1,"a"]"#),
            ("[1::(int64|string)]", "[1]::[int64|string]"),
            ("[]", "[]"),
            ("[]::[int8]", "[]::[int8]"),
            (
                "map{}::map{(int64|string):(int64|string)}",
                "map{}::map{int64|string:int64|string}",
            ),
            (r#"map{2:"b",1:"a"}"#, r#"map{1:"a",2:"b"}"#),
            ("1::(int64|string)", "1::(int64|string)"),
            (r#""b"::enum(a,b)"#, r#""b"::enum(a,b)"#),
            (r#"error("x")"#, r#"error("x")"#),
            ("some(1)", "some(1)"),
            ("none::int64", "none::int64"),
            ("1::option(int64)", "some(1)"),
            ("<{a:int64,b:[string]}>", "<{a:int64,b:[string]}>"),
            ("<int64|string>", "<int64|string>"),
            (
                "type foo=int64 [1::foo,2::foo]",
                "type foo=int64\n[1::foo,2::foo]",
            ),
            (r#"set[1,"a"]"#, r#"set[1,"a"]"#),
        ];
        for (text, want) in ok {
            assert_eq!(reformat(text).as_deref(), Ok(want), "{text}");
        }
        let errs = [
            ("null::string", r#"illegal null value decorator: "string""#),
            ("{a?:_}", r#"line 1: syntax error at "_""#),
            (
                "<foo=int64>",
                "line 1: parse error: mismatched parentheses while parsing type value",
            ),
            ("1::(int64|string)::u", r#"no such type name: "u""#),
            (
                "{x:1::super(int64)}",
                r#"type mismatch: "int64" cannot be used as "super(int64)""#,
            ),
            ("{a:", "EOF"),
        ];
        for (text, want) in errs {
            assert_eq!(reformat(text), Err(want.to_string()), "{text}");
        }
    }

    #[test]
    fn defuse_as_go() {
        // Go's superdefuse (runtime/ztests/expr/function/superdefuse.yaml
        // at e57d93de1): fields that defuse to missing are dropped, and a
        // value of a union type defuses to its member's value.
        let cases = [
            (
                "[{a:super(missing::(int64|missing),<missing>)},{a:super(missing::(string|missing),<missing>)}]",
                "[{},{}]",
                "<[{}]>",
            ),
            ("[super(1::(int64|null),<int64>),2]", "[1,2]", "<[int64]>"),
            (
                r#"[super(1::(int64|null),<int64>),2,"foo"]"#,
                r#"[1,2,"foo"]"#,
                "<[int64|string]>",
            ),
            (
                r#"set[super(1::(int64|null),<int64>),2,"foo"]"#,
                r#"set[1,2,"foo"]"#,
                "<set[int64|string]>",
            ),
            (
                "{x?:none::option(super(int64|string))}",
                "{x?:none::option(int64|string)}",
                "<{x?:int64|string}>",
            ),
            (
                "{x?:super(1::(int64|string),<int64>)}",
                "{x?:1}",
                "<{x?:int64}>",
            ),
        ];
        for (text, want, want_type) in cases {
            let sctx = Context::new();
            let v = parse_value(&sctx, text).unwrap();
            let d = v.defuse(&sctx).unwrap();
            assert_eq!(format_value(&d), want, "{text}");
            assert_eq!(format_value(&v), want, "{text} for display");
            assert_eq!(format!("<{}>", d.typ(&sctx)), want_type, "{text}");
        }
    }

    #[test]
    fn floats() {
        assert_eq!(format_float(1.0, false), "1.");
        // Go's formats -0 as `0.` (port/DIVERGENCES.md).
        assert_eq!(format_float(-0.0, false), "-0.");
        assert_eq!(format_float(-0.0, true), "-0.");
        assert_eq!(format_float(0.0, false), "0.");
        let v = parse_value(&Context::new(), "-0.").unwrap();
        assert!(matches!(v, Value::Float64(x) if x == 0.0 && x.is_sign_negative()));
        assert_eq!(format_float(3.5, false), "3.5");
        assert_eq!(format_float(1234567.5, false), "1.2345675e+06");
        assert_eq!(format_float(123456.5, false), "123456.5");
        assert_eq!(format_float(0.0001, false), "0.0001");
        assert_eq!(format_float(0.00001, false), "1e-05");
        assert_eq!(format_float(1e100, false), "1e+100");
        assert_eq!(format_float(f64::from(0.1f32), true), "0.1");
    }

    #[test]
    fn floats_at_the_int64_limits() {
        // 2^63 is out of the range of int64, so it isn't an integer
        // (port/DIVERGENCES.md); -2^63 is in it.
        let two63 = 9_223_372_036_854_775_808.0;
        assert_eq!(format_float(two63, false), "9.223372036854776e+18");
        assert_eq!(format_float(two63, true), "9.223372e+18");
        assert_eq!(format_float(-two63, false), "-9223372036854775808.");
        assert_eq!(format_float(-two63, true), "-9223372036854775808.");
        assert_eq!(format_float(1e19, false), "1e+19");
        assert_eq!(format_float(9007199254740993.0, false), "9007199254740992.");
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(1), "1ns");
        assert_eq!(format_duration(1_500), "1.5us");
        assert_eq!(format_duration(3_723_000_000_000), "1h2m3s");
        assert_eq!(format_duration(90_500_000_000), "1m30.5s");
        assert_eq!(format_duration(-2_000_000), "-2ms");
        // Go's nano.Duration.String: units up to years, without zero
        // units.
        assert_eq!(format_duration(3_600_000_000_000), "1h");
        assert_eq!(format_duration(300_000_000_000), "5m");
        assert_eq!(format_duration(86_400_000_000_000), "1d");
        assert_eq!(format_duration(31_536_000_000_000_000), "1y");
        assert_eq!(format_duration(31_626_000_000_000_000), "1y1d1h");
    }

    #[test]
    fn timestamps() {
        assert_eq!(format_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_timestamp(1_709_296_496_789_000_000),
            "2024-03-01T12:34:56.789Z"
        );
        assert_eq!(format_timestamp(-1), "1969-12-31T23:59:59.999999999Z");
    }

    /// Each value parses and formats as itself, and each error reads
    /// with an error containing its message.
    fn check_literals(ok: &[&str], bad: &[(&str, &str)]) {
        let c = Context::new();
        for text in ok {
            let v = parse_value(&c, text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(format_value(&v), *text);
        }
        for (text, want) in bad {
            match parse_value(&c, text) {
                Ok(v) => panic!("{text}: read as {}", format_value(&v)),
                Err(e) => assert!(e.to_string().contains(want), "{text}: {e}"),
            }
        }
    }

    // Go keeps an integer out of the range of its type and writes it, so
    // that its BSUP doesn't decode (port/DIVERGENCES.md).
    #[test]
    fn integers_out_of_range_are_errors() {
        check_literals(
            &[
                "127::int8",
                "-128::int8",
                "32767::int16",
                "-32768::int16",
                "2147483647::int32",
                "-2147483648::int32",
                "9223372036854775807",
                "-9223372036854775808",
                "255::uint8",
                "65535::uint16",
                "4294967295::uint32",
                "18446744073709551615::uint64",
                "0::uint8",
            ],
            &[
                ("128::int8", "value out of range for int8: 128"),
                ("-129::int8", "value out of range for int8: -129"),
                ("32768::int16", "out of range"),
                ("-32769::int16", "out of range"),
                ("2147483648::int32", "out of range"),
                ("-2147483649::int32", "out of range"),
                ("9223372036854775808::int64", "invalid integer"),
                // Read as a float64 literal, which isn't an int64.
                ("-9223372036854775809::int64", "cannot be used as \"int64\""),
                ("256::uint8", "value out of range for uint8: 256"),
                ("-1::uint8", "invalid unsigned integer"),
                ("65536::uint16", "out of range"),
                ("4294967296::uint32", "out of range"),
                (
                    "18446744073709551616::uint64",
                    "cannot be used as \"uint64\"",
                ),
                ("-1::uint64", "invalid unsigned integer"),
            ],
        );
    }

    // Go's arithmetic wraps on overflow (port/DIVERGENCES.md).
    #[test]
    fn durations_and_times_out_of_range_are_errors() {
        check_literals(
            &[
                "292y171d23h47m16.854775807s",
                "-292y171d23h47m16.854775808s",
                "2262-04-11T23:47:16.854775807Z",
                "1677-09-21T00:12:43.145224192Z",
            ],
            &[
                ("2562048h", "duration overflow: 2562048h"),
                ("-2562048h", "duration overflow"),
                ("292y171d23h47m16.854775808s", "duration overflow"),
                ("-292y171d23h47m16.854775809s", "duration overflow"),
                ("2562048h::duration", "duration overflow"),
                (
                    "1600-01-01T00:00:00Z",
                    "time overflow: 1600-01-01T00:00:00Z",
                ),
                ("2262-04-11T23:47:16.854775808Z", "time overflow"),
                ("1677-09-21T00:12:43.145224191Z", "time overflow"),
                ("9999-01-01T00:00:00Z", "time overflow"),
            ],
        );
    }

    /// A duration whose parts sum past the range of an i128 is out of
    /// range, not a panic (in a debug build) or a wrapped sum.
    #[test]
    fn long_durations_out_of_range_are_errors() {
        let max = "9223372036854775807y";
        // 2^128 + 5 nanoseconds.
        let wrap = max.repeat(1169) + "8161159722781270587y16687431768211461ns";
        let long = max.repeat(1200);
        let neg = format!("-{long}");
        check_literals(
            &[],
            &[
                (&wrap, "duration overflow"),
                (&long, "duration overflow"),
                (&neg, "duration overflow"),
            ],
        );
    }

    // Go drops these decorators or panics (port/DIVERGENCES.md).
    #[test]
    fn decorators_without_types_are_errors() {
        let eof = "incomplete type decorator at EOF";
        let mut bad: Vec<(&str, &str)> = [
            "[1]::[int64",
            "1::option(int64",
            "{a:1}::{a:int64",
            "\"a\"::enum(a,b",
            "1::[",
            "1::{",
            "1::enum(a",
            "1::(int64|string",
            "1::(int64",
            "1::set[int64",
            "1::map{int64:string",
            "1::error(int64",
            "1::super(int64",
            "{a:1}::{a",
            "{a:1}::{a:",
        ]
        .into_iter()
        .map(|t| (t, eof))
        .collect();
        bad.extend([
            ("{a:\"x\"::}", "line 1: syntax error"),
            ("[\"x\"::,1]", "line 1: syntax error"),
        ]);
        check_literals(&["[1::int8]", "1::(int64|string)", "{a:1::int8}"], &bad);
    }

    // Go reads these and defuses them to errors or drops fields
    // (port/DIVERGENCES.md).
    #[test]
    fn super_values_must_fit_their_subtypes() {
        let c = Context::new();
        for (text, want) in [
            ("super(1::(int64|string),<int64>)", "1"),
            ("super({a:1,b:missing::(int64|missing)},<{a:int64}>)", "{a:1}"),
            ("super({a:1,b:none::int64},<{a:int64}>)", "{a:1}"),
            (
                "super([1::(int64|string),\"x\"::(int64|string)],<[int64|string]>)",
                "[1,\"x\"]",
            ),
            ("super(super(1,<int64>),<int64>)", "1"),
            (
                "super([super({a:1},<{a:int64}>),super({b:2},<{b:int64}>)],<[{a:int64}|{b:int64}]>)",
                "[{a:1},{b:2}]",
            ),
        ] {
            let v = parse_value(&c, text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(format_value(&v), want, "{text}");
        }
        check_literals(
            &[],
            &[
                (
                    "super(1::(int64|string),<string>)",
                    "value 1::(int64|string) of a super type can't be a value of its subtype \"string\"",
                ),
                ("super(\"a\"::(int64|string),<int64>)", "subtype \"int64\""),
                ("super({a:1,b:2},<{a:int64}>)", "subtype \"{a:int64}\""),
                ("super({a:1},<{a:int64,b:int64}>)", "subtype"),
                ("super(super(1,<int64>),<string>)", "subtype \"string\""),
                ("[super(1::(int64|string),<string>)]", "subtype \"string\""),
            ],
        );
    }

    // A some defused to a union with no option member is its value in the
    // union, as in Go, not the option.
    #[test]
    fn some_defused_to_union_without_option() {
        let c = Context::new();
        for (text, want) in [
            (
                "super(some(0)::(int64|string|option(int64)),<int64|string>)",
                "0::(int64|string)",
            ),
            (
                "super(some({a:1})::({a:int64}|string|option({a:int64})),<{a:int64}|string>)",
                "{a:1}::(string|{a:int64})",
            ),
            (
                "super([some(1)]::[int64|option(int64)],<[int64|string]>)",
                "[1]::[int64|string]",
            ),
            (
                "super(error(some(1))::error(int64|option(int64)),<error(int64|string)>)",
                "error(1::(int64|string))",
            ),
            (
                "super(some(some(1)::(int64|option(int64)))::option(int64|option(int64)),<int64|string>)",
                "1::(int64|string)",
            ),
        ] {
            let v = parse_value(&c, text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(format_value(&v), want, "{text}");
        }
    }

    // A set or map defused to a subtype with a union is sorted again by
    // its elements' or keys' encodings as values of the union, as in Go.
    #[test]
    fn set_and_map_sorted_after_defuse() {
        let c = Context::new();
        for (text, want) in [
            (
                "super(set[super(0::uint8::({x:int64}|uint8|duration),<uint8>),super(1s::({x:int64}|uint8|duration),<duration>),super({x:2}::({x:int64}|uint8|duration),<{x:int64}>)],<set[{x:int64}|uint8|duration]>)",
                "set[0::uint8,{x:2},1s]",
            ),
            (
                "super(map{super(0::uint8::({x:int64}|uint8|duration),<uint8>):1,super(1s::({x:int64}|uint8|duration),<duration>):2,super({x:2}::({x:int64}|uint8|duration),<{x:int64}>):3},<map{{x:int64}|uint8|duration:int64}>)",
                "map{0::uint8:1,{x:2}:3,1s:2}",
            ),
        ] {
            let v = parse_value(&c, text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(format_value(&v), want, "{text}");
            assert_eq!(format_value(&v.defuse(&c).unwrap()), want, "{text}");
        }
    }

    // Go's isShortType takes any type that isn't a record, array, set,
    // map, or union (an enum, error, option, super, or decimal type) for
    // short, and a map type's key and value types for primitive if they
    // aren't one of those.
    #[test]
    fn pretty_prints_as_go() {
        // Expected output from `super -f sup -pretty 4` at e57d93de1.
        let input = r#"type n=int64
<enum(a,b)>
[<enum(x,y)>]
<map{int64:option(string)}>
<map{n:n}>
<map{error(string):decimal(10,2)}>
<[super(int64|string)]>
{a:<error({x:int64})>}
"#;
        let want = r#"<enum(a,b)>
[
    <enum(x,y)>
]
<map{int64:option(string)}>
type n = int64
<map{n:n}>
<map{error(string):decimal(10,2)}>
<[super(int64|string)]>
{
    a: <error({
        x: int64
    })>
}
"#;
        let c = Context::new();
        let mut r = Reader::new(&c, input.as_bytes());
        let mut f = Formatter::with_pretty(4);
        let mut got = String::new();
        while let Some(v) = r.read().unwrap() {
            got.push_str(&f.format(&v));
            got.push('\n');
        }
        assert_eq!(got, want);
    }
}
