//! Formatting of values in SUP, the text format of SuperDB.
//!
//! The output follows the conventions of `super -s` (e.g., values of
//! super types are shown as values of their subtypes) but isn't guaranteed
//! to match it character for character.

use std::collections::HashSet;

use crate::types::{format_field_name, format_type_name, Primitive, Type};
use crate::value::{quote_string, Value};

/// Formats values as a stream of SUP text, emitting a type declaration
/// (`type name=type`) before the first value that refers to each named
/// type.
#[derive(Default)]
pub struct Formatter {
    declared: HashSet<String>,
}

impl Formatter {
    /// Returns a new formatter.
    pub fn new() -> Formatter {
        Formatter::default()
    }

    /// Returns the SUP text of `v`, preceded by declarations of the named
    /// types it refers to that weren't declared by earlier calls, each on a
    /// line of its own.
    pub fn format(&mut self, v: &Value) -> String {
        let mut s = String::new();
        let mut decls = Vec::new();
        collect_decls(v, &mut self.declared, &mut decls);
        collect_type_value_decls(v, &mut self.declared, &mut decls);
        for d in decls {
            s.push_str(&d);
            s.push('\n');
        }
        fmt_value(false, &mut s, v, Deco::Yes);
        s
    }
}

/// Collects the declarations of the named types in the type of `v`.  This
/// walks the value rather than its type, since a value's type is created
/// in a context, and a value can mix bindings of a name from different
/// contexts.  (The first binding of a name is the one declared.)
fn collect_decls(v: &Value, seen: &mut HashSet<String>, out: &mut Vec<String>) {
    use crate::types::declare;
    match v {
        Value::Record(fields) => fields.iter().for_each(|(_, v)| collect_decls(v, seen, out)),
        Value::Array(t, vals) | Value::Set(t, vals) => {
            declare(t, seen, out);
            vals.iter().for_each(|v| collect_decls(v, seen, out));
        }
        Value::Map(k, v, entries) => {
            declare(k, seen, out);
            declare(v, seen, out);
            entries.iter().for_each(|(k, v)| {
                collect_decls(k, seen, out);
                collect_decls(v, seen, out)
            });
        }
        Value::Union(t, v) | Value::Option(t, Some(v)) => {
            declare(t, seen, out);
            collect_decls(v, seen, out);
        }
        Value::Option(t, None) | Value::Enum(t, _) | Value::Reserved(t, _) => declare(t, seen, out),
        Value::Error(v) => collect_decls(v, seen, out),
        Value::Named(n, _) => declare(&Type::Named(n.clone()), seen, out),
        Value::Super(t, v, sub) => {
            declare(t, seen, out);
            declare(sub, seen, out);
            collect_decls(v, seen, out);
        }
        _ => {}
    }
}

fn collect_type_value_decls(v: &Value, seen: &mut HashSet<String>, out: &mut Vec<String>) {
    match v {
        Value::Type(t) => crate::types::declare(t, seen, out),
        Value::Record(fields) => fields
            .iter()
            .for_each(|(_, v)| collect_type_value_decls(v, seen, out)),
        Value::Array(_, vals) | Value::Set(_, vals) => vals
            .iter()
            .for_each(|v| collect_type_value_decls(v, seen, out)),
        Value::Map(_, _, entries) => entries.iter().for_each(|(k, v)| {
            collect_type_value_decls(k, seen, out);
            collect_type_value_decls(v, seen, out)
        }),
        Value::Union(_, v)
        | Value::Error(v)
        | Value::Named(_, v)
        | Value::Option(_, Some(v))
        | Value::Super(_, v, _) => collect_type_value_decls(v, seen, out),
        _ => {}
    }
}

/// Returns the SUP text of `v` without type declarations.
pub fn format_value(v: &Value) -> String {
    let mut s = String::new();
    fmt_value(false, &mut s, v, Deco::Yes);
    s
}

#[derive(Clone, Copy, PartialEq)]
enum Deco {
    /// Decorate the value if its type isn't implied by its syntax.
    Yes,
    /// The type of the value and of the values in it (named types
    /// included) is implied by the named type it's in, except for the
    /// values of unions (as in Go).
    Implied,
}

/// Returns true if the syntax of a value of primitive type `p` implies its
/// type.
fn implied(p: Primitive) -> bool {
    use Primitive::*;
    matches!(
        p,
        Int64
            | Duration
            | Timestamp
            | Float64
            | Bool
            | Bytes
            | String
            | Ip
            | Net
            | Uuid
            | Type
            | Null
            | Missing
            | None
    )
}

/// Decorates a container value with its type, `open`, `elem`, and
/// `close` (e.g., `[`, `int64`, and `]`).
fn decorate_container(s: &mut String, open: &str, elems: &[&Type], close: &str) {
    s.push_str("::");
    s.push_str(open);
    for (i, t) in elems.iter().enumerate() {
        if i > 0 {
            s.push(':');
        }
        s.push_str(&t.to_string());
    }
    s.push_str(close);
}

fn decorate(s: &mut String, t: &Type) {
    s.push_str("::");
    if matches!(t, Type::Union(_)) {
        s.push('(');
        s.push_str(&t.to_string());
        s.push(')');
    } else {
        s.push_str(&t.to_string());
    }
}

/// Returns true if `t`, the element type of a container, is implied by the
/// container's values: the type of every value if they have the same type,
/// the union of their types if they don't, and `none` if there are none.
/// (Go's formatter compares the types; this checks the values against the
/// type so no types are created.)  In a `defused` value, an element type
/// with a super type in it stands for the union of the values' types (see
/// [`Value::defuse_for_display`]), so it's implied.
fn implied_elem_type(defused: bool, t: &Type, vals: &mut dyn Iterator<Item = &Value>) -> bool {
    let mut vals = vals
        .map(|v| match v {
            Value::Union(_, inner) => &**inner,
            v => v,
        })
        .peekable();
    if vals.peek().is_none() {
        return *t == Type::NONE;
    }
    if defused && crate::value::has_super(t) {
        return true;
    }
    match t {
        Type::Union(members) if members.len() > 1 => {
            let mut seen = vec![false; members.len()];
            for v in vals {
                match members.iter().position(|m| v.has_type(m)) {
                    Some(k) => seen[k] = true,
                    None => return false,
                }
            }
            seen.iter().all(|&b| b)
        }
        // A union of one type isn't implied: the values imply the type.
        Type::Union(_) => false,
        t => vals.all(|v| v.has_type(t)),
    }
}

/// Formats `v`.  A value of a super type is shown as a value of its
/// subtype (see [`Value::defuse_for_display`]), and `defused` is true for
/// the values in it, where an element type with a super type in it is
/// implied by the values.
fn fmt_value(defused: bool, s: &mut String, v: &Value, deco: Deco) {
    // The decoration of the values in this one.
    let inner = if deco == Deco::Implied {
        Deco::Implied
    } else {
        Deco::Yes
    };
    match v {
        Value::Uint8(x) => prim(s, &x.to_string(), Primitive::Uint8, deco),
        Value::Uint16(x) => prim(s, &x.to_string(), Primitive::Uint16, deco),
        Value::Uint32(x) => prim(s, &x.to_string(), Primitive::Uint32, deco),
        Value::Uint64(x) => prim(s, &x.to_string(), Primitive::Uint64, deco),
        Value::Int8(x) => prim(s, &x.to_string(), Primitive::Int8, deco),
        Value::Int16(x) => prim(s, &x.to_string(), Primitive::Int16, deco),
        Value::Int32(x) => prim(s, &x.to_string(), Primitive::Int32, deco),
        Value::Int64(x) => s.push_str(&x.to_string()),
        Value::Duration(x) => s.push_str(&format_duration(*x)),
        Value::Timestamp(x) => s.push_str(&format_timestamp(*x)),
        Value::Float16(x) => prim(
            s,
            &format_float(f64::from(*x), true),
            Primitive::Float16,
            deco,
        ),
        Value::Float32(x) => prim(
            s,
            &format_float(f64::from(*x), true),
            Primitive::Float32,
            deco,
        ),
        Value::Float64(x) => s.push_str(&format_float(*x, false)),
        Value::Bool(x) => s.push_str(if *x { "true" } else { "false" }),
        Value::Bytes(b) => {
            s.push_str("0x");
            for byte in b {
                s.push_str(&format!("{byte:02x}"));
            }
        }
        Value::String(x) => quote_string(s, x),
        Value::Ip(ip) => s.push_str(&ip.to_string()),
        Value::Net(ip, n) => s.push_str(&format!("{ip}/{n}")),
        Value::Uuid(u) => {
            for (i, b) in u.iter().enumerate() {
                if matches!(i, 4 | 6 | 8 | 10) {
                    s.push('-');
                }
                s.push_str(&format!("{b:02x}"));
            }
        }
        Value::Type(t) => {
            s.push('<');
            s.push_str(&t.to_string());
            s.push('>');
        }
        Value::Null => s.push_str("null"),
        Value::Missing => s.push_str("missing"),
        Value::None => s.push_str("none"),
        Value::Record(fields) => {
            s.push('{');
            let mut first = true;
            for (name, v) in fields {
                // Go leaves out an absent field whose type is implied.
                if deco == Deco::Implied && matches!(v, Value::Option(_, None)) {
                    continue;
                }
                if !first {
                    s.push(',');
                }
                first = false;
                format_field_name(s, name);
                match v {
                    Value::Option(t, opt) => {
                        s.push_str("?:");
                        match opt {
                            Some(v) => fmt_value(defused, s, v, inner),
                            None => {
                                s.push_str("none");
                                decorate(s, t);
                            }
                        }
                    }
                    v => {
                        s.push(':');
                        fmt_value(defused, s, v, inner);
                    }
                }
            }
            s.push('}');
        }
        Value::Array(elem, vals) => {
            container(defused, s, "[", "]", vals.iter(), inner);
            if deco == Deco::Yes && !implied_elem_type(defused, elem, &mut vals.iter()) {
                decorate_container(s, "[", &[elem], "]");
            }
        }
        Value::Set(elem, vals) => {
            container(defused, s, "set[", "]", vals.iter(), inner);
            if deco == Deco::Yes && !implied_elem_type(defused, elem, &mut vals.iter()) {
                decorate_container(s, "set[", &[elem], "]");
            }
        }
        Value::Map(k, val, entries) => {
            s.push_str("map{");
            for (i, (key, v)) in entries.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                elem(defused, s, key, inner);
                if matches!(key.under(), Value::Ip(std::net::IpAddr::V6(_))) {
                    s.push(' ');
                }
                s.push(':');
                elem(defused, s, v, inner);
            }
            s.push('}');
            if deco == Deco::Yes
                && !(implied_elem_type(defused, k, &mut entries.iter().map(|(k, _)| k))
                    && implied_elem_type(defused, val, &mut entries.iter().map(|(_, v)| v)))
            {
                decorate_container(s, "map{", &[k, val], "}");
            }
        }
        Value::Union(t, v) => {
            // A union's value is decorated even if the union is implied.
            fmt_value(defused, s, v, Deco::Yes);
            if deco == Deco::Yes {
                decorate(s, t);
            }
        }
        Value::Enum(t, _) => {
            quote_string(s, v.enum_symbol().unwrap_or(""));
            if deco == Deco::Yes {
                decorate(s, t);
            }
        }
        Value::Error(v) => {
            s.push_str("error(");
            fmt_value(defused, s, v, inner);
            s.push(')');
        }
        Value::Named(n, v) => {
            fmt_value(defused, s, v, Deco::Implied);
            if deco == Deco::Yes {
                s.push_str("::");
                format_type_name(s, n.name());
            }
        }
        Value::Option(t, v) => match v {
            Some(v) => {
                s.push_str("some(");
                fmt_value(defused, s, v, inner);
                s.push(')');
            }
            None => {
                s.push_str("none");
                if deco == Deco::Yes {
                    decorate(s, t);
                }
            }
        },
        Value::Super(..) => fmt_value(true, s, &v.defuse_for_display(), deco),
        Value::Reserved(t, b) => {
            s.push_str("0x");
            for byte in b {
                s.push_str(&format!("{byte:02x}"));
            }
            decorate(s, t);
        }
    }
}

fn container<'a>(
    defused: bool,
    s: &mut String,
    open: &str,
    close: &str,
    vals: impl Iterator<Item = &'a Value>,
    deco: Deco,
) {
    s.push_str(open);
    for (i, v) in vals.enumerate() {
        if i > 0 {
            s.push(',');
        }
        elem(defused, s, v, deco);
    }
    s.push_str(close);
}

/// Formats an element of a container.  The union type of a union element
/// is implied by the container's type.
fn elem(defused: bool, s: &mut String, v: &Value, deco: Deco) {
    match v {
        Value::Union(_, inner) => fmt_value(defused, s, inner, Deco::Yes),
        v => fmt_value(defused, s, v, deco),
    }
}

fn prim(s: &mut String, text: &str, p: Primitive, deco: Deco) {
    s.push_str(text);
    if deco == Deco::Yes && !implied(p) {
        s.push_str("::");
        s.push_str(p.name());
    }
}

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
    if v == v.trunc() && v.abs() < 9.2e18 {
        return format!("{}.", v as i64);
    }
    // The shortest digits that round-trip and the decimal exponent.
    let e = if single {
        format!("{:e}", v as f32)
    } else {
        format!("{v:e}")
    };
    let (mantissa, exp) = e.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let neg = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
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

/// Formats a duration in nanoseconds as Go's `time.Duration.String`.
pub(crate) fn format_duration(d: i64) -> String {
    let neg = d < 0;
    let mut u = d.unsigned_abs();
    let mut out = String::new();
    if u < 1_000_000_000 {
        let (unit, prec) = match u {
            0 => return "0s".into(),
            n if n < 1_000 => ("ns", 0),
            n if n < 1_000_000 => ("us", 3),
            _ => ("ms", 6),
        };
        out.push_str(&frac_int(u, prec));
        out.push_str(unit);
    } else {
        let secs = frac_int(u % 60_000_000_000, 9);
        u /= 60_000_000_000;
        let mut s = format!("{secs}s");
        if u > 0 {
            s = format!("{}m{s}", u % 60);
            u /= 60;
            if u > 0 {
                s = format!("{u}h{s}");
            }
        }
        out = s;
    }
    if neg {
        out.insert(0, '-');
    }
    out
}

/// Formats `v` with the last `prec` digits as a fraction without trailing
/// zeros.
fn frac_int(v: u64, prec: u32) -> String {
    let p = 10u64.pow(prec);
    let (int, frac) = (v / p, v % p);
    if frac == 0 {
        return int.to_string();
    }
    let f = format!("{:0width$}", frac, width = prec as usize);
    format!("{int}.{}", f.trim_end_matches('0'))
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
        // A union of one type isn't implied by its values.
        let one = c.must_lookup_type_union(&[Type::INT64]);
        let v = Value::Array(one.clone(), vec![u(&one, Value::Int64(1))]);
        assert_eq!(format_value(&v), "[1]::[int64]");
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
                format_value(&v.defuse(&Context::new())),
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
                    let want = format_value(&v.defuse(&Context::new()));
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
        let arr = Value::Array(Type::NULL, vec![rec.clone()]);
        assert_eq!(arr.to_string(), r#"[{a:1::foo,b:"x"::foo}]::[null]"#);
        let mut f = Formatter::new();
        assert_eq!(f.format(&rec), "type foo=int64\n{a:1::foo,b:\"x\"::foo}");
    }

    #[test]
    fn floats() {
        assert_eq!(format_float(1.0, false), "1.");
        assert_eq!(format_float(3.5, false), "3.5");
        assert_eq!(format_float(1234567.5, false), "1.2345675e+06");
        assert_eq!(format_float(123456.5, false), "123456.5");
        assert_eq!(format_float(0.0001, false), "0.0001");
        assert_eq!(format_float(0.00001, false), "1e-05");
        assert_eq!(format_float(1e100, false), "1e+100");
        assert_eq!(format_float(f64::from(0.1f32), true), "0.1");
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(1), "1ns");
        assert_eq!(format_duration(1_500), "1.5us");
        assert_eq!(format_duration(3_723_000_000_000), "1h2m3s");
        assert_eq!(format_duration(90_500_000_000), "1m30.5s");
        assert_eq!(format_duration(-2_000_000), "-2ms");
        assert_eq!(format_duration(3_600_000_000_000), "1h0m0s");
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
}
