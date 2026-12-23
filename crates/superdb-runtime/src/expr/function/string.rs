//! String functions (Go's `runtime/expr/function` `string.go`, `bytes.go`,
//! `json.go` and `parse.go`).  The regular expression functions are in
//! [`regexp`](super::regexp) and grok in [`grok`](super::grok).

use std::sync::Arc;

use superdb::Type;
use superdb_regexp::unicode;
use superdb_vector::types::{TypeView, view};
use superdb_vector::{
    Any, Array, Bytes, Const, Dynamic, DynamicValueBuilder, Error as ErrorVec, Int, Kind,
    StringVec, bytes_value, combine, pick, string_value, to_value, under,
};

use super::{Function, Spec, under_all};
use crate::context::Context;
use crate::expr::{CATCH_ALL, CATCH_NULL, catch_first};

/// The function `name` if it's one of this module's (or of the
/// [`regexp`](super::regexp) and [`grok`](super::grok) modules).
pub(super) fn lookup(rctx: &Arc<Context>, name: &str) -> Option<Spec> {
    let rctx = rctx.clone();
    Some(match name {
        "base64" => Spec::unary(Base64 { rctx }),
        "concat" => Spec::new(Concat { rctx }, 1, -1),
        "hex" => Spec::unary(Hex { rctx }),
        "join" => Spec::new(Join { rctx }, 1, 2),
        "json_stringify" => Spec::unary(JsonStringify::new(rctx)),
        "levenshtein" => Spec::new(Levenshtein { rctx }, 2, 2),
        "lower" => Spec::unary(ToLower { rctx }),
        "parse_sup" => Spec::unary(ParseSup { rctx }),
        "parse_uri" => Spec::unary(ParseUri { rctx }),
        "position" => Spec::new(Position { rctx }, 2, 2),
        "replace" => Spec::new(Replace { rctx }, 3, 3),
        "split" => Spec::new(Split { rctx }, 2, 2),
        "trim" => Spec::unary(Trim { rctx }),
        "upper" => Spec::unary(ToUpper { rctx }),
        _ => {
            return super::regexp::lookup(&rctx, name).or_else(|| super::grok::lookup(&rctx, name));
        }
    })
}

/// Go's `vector.NewWrappedError`.
pub(super) fn wrapped_error(rctx: &Context, msg: &str, vec: &Any) -> Any {
    ErrorVec::new_wrapped(&rctx.sctx, msg, vec).into()
}

/// Go's `Concat`.
pub struct Concat {
    rctx: Arc<Context>,
}

impl Function for Concat {
    fn call(&mut self, args: &[Any]) -> Any {
        let n = args[0].len();
        let mut vecs = Vec::new();
        for vec in args {
            match vec.kind() {
                Kind::String => vecs.push(under(vec).clone()),
                Kind::Null => {}
                Kind::Error => return vec.clone(),
                _ => return wrapped_error(&self.rctx, "concat: string arg required", vec),
            }
        }
        if vecs.is_empty() {
            return Const::new_string("", n).into();
        }
        // The bytes of the values, as Go concatenates them (no UTF-8
        // decoding of each value).
        let mut out = StringVec::new_empty(n);
        let mut b: Vec<u8> = Vec::new();
        for i in 0..n {
            b.clear();
            for vec in &vecs {
                b.extend_from_slice(crate::expr::compare::bytes_of(vec, i));
            }
            out.append_bytes(&b);
        }
        out.into()
    }
}

/// Go's `ContainerOffset`, also for a dictionary of lists.
fn list_offset(vec: &Any, slot: u32) -> (u32, u32) {
    match vec {
        Any::Dict(d) => list_offset(&d.any, u32::from(d.index[slot as usize])),
        _ => superdb_vector::container_offset(vec, slot),
    }
}

/// Go's `Join`.
pub struct Join {
    rctx: Arc<Context>,
}

impl Function for Join {
    fn call(&mut self, args: &[Any]) -> Any {
        if let Some(vec) = catch_first(&self.rctx.sctx, CATCH_ALL, args, "join") {
            return vec;
        }
        let args = under_all(args);
        let splits = &args[0];
        let is_strings = splits.kind() == Kind::Array
            && matches!(view(&splits.typ()), TypeView::Array(t) if *t == Type::STRING);
        if !is_strings {
            return wrapped_error(&self.rctx, "join: array of string arg required", splits);
        }
        let sep_vec = args.get(1);
        if let Some(sep) = sep_vec
            && sep.typ() != Type::STRING
        {
            return wrapped_error(&self.rctx, "join: separator must be string", sep);
        }
        let mut out = StringVec::new_empty(0);
        let inner = superdb_vector::inner(splits);
        let mut b: Vec<u8> = Vec::new();
        for i in 0..splits.len() {
            let separator = sep_vec.map(|v| crate::expr::compare::bytes_of(v, i));
            let (start, end) = list_offset(splits, i);
            b.clear();
            for off in start..end {
                if off > start {
                    b.extend_from_slice(separator.unwrap_or(b""));
                }
                b.extend_from_slice(crate::expr::compare::bytes_of(inner, off));
            }
            out.append_bytes(&b);
        }
        out.into()
    }
}

/// Go's `Levenshtein`.
pub struct Levenshtein {
    rctx: Arc<Context>,
}

impl Function for Levenshtein {
    fn call(&mut self, args: &[Any]) -> Any {
        if let Some(vec) = catch_first(&self.rctx.sctx, CATCH_ALL, args, "levenshtein") {
            return vec;
        }
        let args = under_all(args);
        for a in &args {
            if a.typ() != Type::STRING {
                return wrapped_error(&self.rctx, "levenshtein: string args required", a);
            }
        }
        let (a, b) = (&args[0], &args[1]);
        let mut out = Int::new_empty(Type::INT64, a.len());
        for i in 0..a.len() {
            out.append(levenshtein(&string_value(a, i), &string_value(b, i)) as i64);
        }
        out.into()
    }
}

/// The Levenshtein distance between `a` and `b` in characters (Go's
/// `github.com/agnivade/levenshtein.ComputeDistance`).
fn levenshtein(a: &str, b: &str) -> usize {
    if a == b {
        return 0;
    }
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut prev = i;
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = if ca == cb {
                prev
            } else {
                1 + prev.min(row[j]).min(row[j + 1])
            };
            prev = row[j + 1];
            row[j + 1] = cur;
        }
    }
    row[b.len()]
}

/// Go's `Position`.
pub struct Position {
    rctx: Arc<Context>,
}

impl Function for Position {
    fn call(&mut self, args: &[Any]) -> Any {
        if let Some(vec) = catch_first(&self.rctx.sctx, CATCH_ALL, args, "position") {
            return vec;
        }
        let args = under_all(args);
        for a in &args {
            if a.typ() != Type::STRING {
                return wrapped_error(&self.rctx, "position: string arguments required", a);
            }
        }
        let (vec, sub_vec) = (&args[0], &args[1]);
        let vals = (0..vec.len())
            .map(|i| {
                let s = string_value(vec, i);
                let sub = string_value(sub_vec, i);
                s.find(&*sub)
                    .map_or(0, |k| s[..k].chars().count() as i64 + 1)
            })
            .collect();
        Int::new(Type::INT64, vals).into()
    }
}

/// Go's `Replace`.
pub struct Replace {
    rctx: Arc<Context>,
}

impl Function for Replace {
    fn call(&mut self, args: &[Any]) -> Any {
        if let Some(vec) = catch_first(&self.rctx.sctx, CATCH_ALL, args, "replace") {
            return vec;
        }
        let args = under_all(args);
        for a in &args {
            if a.typ() != Type::STRING {
                return wrapped_error(&self.rctx, "replace: string arg required", a);
            }
        }
        let s_vec = &args[0];
        let mut out = StringVec::new_empty(0);
        for i in 0..s_vec.len() {
            let s = string_value(s_vec, i);
            let old = string_value(&args[1], i);
            let new = string_value(&args[2], i);
            // Go's strings.ReplaceAll, which for an empty old string
            // inserts new before each character and at the end, as Rust's
            // replace does.
            out.append(&s.replace(&*old, &new));
        }
        out.into()
    }
}

/// Go's `Split`.
pub struct Split {
    rctx: Arc<Context>,
}

impl Function for Split {
    fn call(&mut self, args: &[Any]) -> Any {
        if let Some(vec) = catch_first(&self.rctx.sctx, CATCH_ALL, args, "split") {
            return vec;
        }
        let args = under_all(args);
        for a in &args {
            if a.typ() != Type::STRING {
                return wrapped_error(&self.rctx, "split: string arg required", a);
            }
        }
        let (s_vec, sep_vec) = (&args[0], &args[1]);
        let mut offsets = Vec::with_capacity(s_vec.len() as usize + 1);
        let mut values = StringVec::new_empty(0);
        let mut off = 0u32;
        for i in 0..s_vec.len() {
            let s = string_value(s_vec, i);
            let sep = string_value(sep_vec, i);
            offsets.push(off);
            for sub in go_split(&s, &sep) {
                values.append(sub);
                off += 1;
            }
        }
        offsets.push(off);
        let typ = self.rctx.sctx.lookup_type_array(&Type::STRING);
        Array::new(typ, offsets, values.into()).into()
    }
}

/// Go's `strings.Split`: an empty separator splits after each character
/// (and an empty string into no strings).
fn go_split<'a>(s: &'a str, sep: &str) -> Vec<&'a str> {
    if sep.is_empty() {
        return s
            .char_indices()
            .map(|(i, c)| &s[i..i + c.len_utf8()])
            .collect();
    }
    s.split(sep).collect()
}

/// Go's `ToLower` (`strings.ToLower`, which maps each character with
/// `unicode.ToLower`).
pub struct ToLower {
    rctx: Arc<Context>,
}

impl Function for ToLower {
    fn call(&mut self, args: &[Any]) -> Any {
        case_map(&self.rctx, args, "lower", unicode::to_lower)
    }
}

/// Go's `ToUpper` (`strings.ToUpper`, which maps each character with
/// `unicode.ToUpper`).
pub struct ToUpper {
    rctx: Arc<Context>,
}

impl Function for ToUpper {
    fn call(&mut self, args: &[Any]) -> Any {
        case_map(&self.rctx, args, "upper", unicode::to_upper)
    }
}

fn case_map(rctx: &Context, args: &[Any], name: &str, f: fn(char) -> char) -> Any {
    if let Some(vec) = catch_first(&rctx.sctx, CATCH_ALL, args, name) {
        return vec;
    }
    let v = under(&args[0]);
    if v.typ() != Type::STRING {
        return wrapped_error(rctx, &format!("{name}: string arg required"), v);
    }
    let mut out = StringVec::new_empty(v.len());
    let mut b = String::new();
    for i in 0..v.len() {
        b.clear();
        b.extend(string_value(v, i).chars().map(f));
        out.append(&b);
    }
    out.into()
}

/// Go's `Trim`.
pub struct Trim {
    rctx: Arc<Context>,
}

impl Function for Trim {
    fn call(&mut self, args: &[Any]) -> Any {
        if let Some(vec) = catch_first(&self.rctx.sctx, CATCH_ALL, args, "trim") {
            return vec;
        }
        let v = under(&args[0]);
        if v.typ() != Type::STRING {
            return wrapped_error(&self.rctx, "trim: string arg required", v);
        }
        let mut out = StringVec::new_empty(v.len());
        for i in 0..v.len() {
            // Go's strings.TrimSpace trims Unicode white space, as Rust's
            // trim does.
            out.append(string_value(v, i).trim());
        }
        out.into()
    }
}

/// Go's `Base64`.
pub struct Base64 {
    rctx: Arc<Context>,
}

impl Function for Base64 {
    fn call(&mut self, args: &[Any]) -> Any {
        decode_or_encode(
            &self.rctx,
            args,
            "base64",
            base64_encode,
            base64_decode,
            "string argument is not base64",
        )
    }
}

/// Go's `Hex`.
pub struct Hex {
    rctx: Arc<Context>,
}

impl Function for Hex {
    fn call(&mut self, args: &[Any]) -> Any {
        decode_or_encode(
            &self.rctx,
            args,
            "hex",
            hex_encode,
            hex_decode,
            "string argument is not hexadecimal",
        )
    }
}

/// The body of Go's `Base64.Call` and `Hex.Call`: bytes are encoded as a
/// string and strings decoded into bytes.
fn decode_or_encode(
    rctx: &Context,
    args: &[Any],
    name: &str,
    encode: fn(&[u8]) -> String,
    decode: fn(&str) -> Option<Vec<u8>>,
    decode_err: &str,
) -> Any {
    if let Some(vec) = catch_first(&rctx.sctx, CATCH_ALL, args, name) {
        return vec;
    }
    let val = under(&args[0]);
    let typ = val.typ();
    if typ == Type::BYTES {
        let mut out = StringVec::new_empty(val.len());
        for i in 0..val.len() {
            out.append(&encode(bytes_value(val, i)));
        }
        return out.into();
    }
    if typ == Type::STRING {
        let mut errvals = StringVec::new_empty(0);
        let mut tags = vec![0u32; val.len() as usize];
        let mut out = Bytes::new_empty(0);
        for i in 0..val.len() {
            let s = string_value(val, i);
            match decode(&s) {
                Some(b) => out.append(&b),
                None => {
                    errvals.append(&s);
                    tags[i as usize] = 1;
                }
            }
        }
        let err = ErrorVec::new_wrapped(
            &rctx.sctx,
            &format!("{name}: {decode_err}"),
            &errvals.into(),
        );
        return Dynamic::new(tags, vec![out.into(), err.into()]).into();
    }
    wrapped_error(
        rctx,
        &format!("{name}: argument must be a bytes or string type"),
        val,
    )
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Go's `base64.StdEncoding.EncodeToString`.
fn base64_encode(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for chunk in b.chunks(3) {
        let v = chunk
            .iter()
            .enumerate()
            .fold(0u32, |v, (i, &c)| v | u32::from(c) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(BASE64[(v >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Go's `base64.StdEncoding.DecodeString`: padding is required, newlines
/// and carriage returns are ignored, and unused bits needn't be zero.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let chars: Vec<u8> = s.bytes().filter(|&c| c != b'\r' && c != b'\n').collect();
    if !chars.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(chars.len() / 4 * 3);
    let nquanta = chars.len() / 4;
    for (q, quantum) in chars.chunks(4).enumerate() {
        let mut v = 0u32;
        let mut n = 4;
        for (i, &c) in quantum.iter().enumerate() {
            if c == b'=' {
                // Padding is allowed only at the end, as "x==" or "xx=".
                let ok = q == nquanta - 1 && i >= 2 && quantum[i..].iter().all(|&c| c == b'=');
                if !ok {
                    return None;
                }
                n = i;
                break;
            }
            let d = BASE64.iter().position(|&b| b == c)? as u32;
            v |= d << (18 - 6 * i);
        }
        out.extend_from_slice(&[(v >> 16) as u8, (v >> 8) as u8, v as u8][..n - 1]);
    }
    Some(out)
}

/// Go's `hex.EncodeToString`.
fn hex_encode(b: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(b.len() * 2);
    for &c in b {
        out.push(HEX[usize::from(c >> 4)] as char);
        out.push(HEX[usize::from(c & 15)] as char);
    }
    out
}

/// Go's `hex.DecodeString`.
fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    b.chunks(2)
        .map(|p| {
            let hi = (p[0] as char).to_digit(16)?;
            let lo = (p[1] as char).to_digit(16)?;
            Some((hi << 4 | lo) as u8)
        })
        .collect()
}

/// Go's `JSONStringify`: formats each value as JSON text like the JSON
/// output format.
pub struct JsonStringify {
    rctx: Arc<Context>,
    writer: superdb_sio::jsonio::Writer<Vec<u8>>,
}

impl JsonStringify {
    fn new(rctx: Arc<Context>) -> JsonStringify {
        let opts = superdb_sio::jsonio::WriterOpts {
            no_color: true,
            ..Default::default()
        };
        JsonStringify {
            rctx,
            writer: superdb_sio::jsonio::Writer::new(Vec::new(), opts),
        }
    }
}

impl Function for JsonStringify {
    fn call(&mut self, args: &[Any]) -> Any {
        // A null is formatted as JSON null so it isn't caught.
        if let Some(vec) = catch_first(
            &self.rctx.sctx,
            CATCH_ALL & !CATCH_NULL,
            args,
            "json_stringify",
        ) {
            return vec;
        }
        let vec = &args[0];
        let mut out = StringVec::new_empty(vec.len());
        for i in 0..vec.len() {
            self.writer.get_mut().clear();
            let res = to_value(vec, i)
                .map_err(|err| err.to_string())
                .and_then(|val| self.writer.write(&val).map_err(|err| err.to_string()));
            if let Err(err) = res {
                return wrapped_error(&self.rctx, &format!("json_stringify: {err}"), vec);
            }
            let buf = self.writer.get_mut();
            let text = buf.strip_suffix(b"\n").unwrap_or(buf);
            out.append(&String::from_utf8_lossy(text));
        }
        out.into()
    }
}

/// Go's `ParseSUP`.
///
/// Go reads each string with one SUP reader that it resets to the
/// string, but the reader keeps text it buffered from the previous
/// string, so a string after one with more than one value parses wrongly
/// (e.g., "3" after "1 2" is an unexpected EOF).  Here each string is read
/// by a reader of its own.
pub struct ParseSup {
    rctx: Arc<Context>,
}

impl Function for ParseSup {
    fn call(&mut self, args: &[Any]) -> Any {
        if let Some(vec) = catch_first(&self.rctx.sctx, CATCH_ALL, args, "parse_sup") {
            return vec;
        }
        let vec = under(&args[0]);
        if vec.typ() != Type::STRING {
            return wrapped_error(&self.rctx, "parse_sup: string arg required", &args[0]);
        }
        let sctx = &self.rctx.sctx;
        let mut errs = Vec::new();
        let mut err_msgs = StringVec::new_empty(0);
        let mut builder = DynamicValueBuilder::new();
        for i in 0..vec.len() {
            let s = string_value(vec, i);
            let res = superdb_vector::stack::grow(|| {
                superdb::sup::Reader::new(sctx, s.as_bytes()).read()
            });
            match res {
                Ok(Some(val)) => builder.write_value(sctx, &val),
                Ok(None) => builder.write_value(sctx, &superdb::Value::Null),
                Err(err) => {
                    errs.push(i);
                    err_msgs.append(&format!("parse_sup: {err}"));
                }
            }
        }
        let out = builder.build(sctx);
        if errs.is_empty() {
            return out;
        }
        let err = ErrorVec::new_vec_wrapped(sctx, err_msgs.into(), pick(&args[0], &errs));
        combine(&out, &errs, err.into())
    }
}

/// Go's `ParseURI`: the parts of a URI, parsed by Go's `net/url.Parse`
/// (ported in [`superdb_sio::uri::Url`]), as a record whose optional
/// fields are none when a part is absent or empty.
///
/// Decoded parts can hold bytes that aren't UTF-8 (e.g., `%ff`), which
/// Go keeps in its strings; here each such byte is U+FFFD, as Go's SUP
/// formatter prints it (port/DIVERGENCES.md).
pub struct ParseUri {
    rctx: Arc<Context>,
}

impl Function for ParseUri {
    fn call(&mut self, args: &[Any]) -> Any {
        if let Some(vec) = catch_first(&self.rctx.sctx, CATCH_ALL, args, "parse_uri") {
            return vec;
        }
        let vec = under(&args[0]);
        if vec.typ() != Type::STRING {
            return wrapped_error(&self.rctx, "parse_uri: string arg required", &args[0]);
        }
        let sctx = &self.rctx.sctx;
        let query_type = sctx.lookup_type_array(&Type::STRING);
        let map_type = sctx.lookup_type_map(&Type::STRING, &query_type);
        let mut errs = Vec::new();
        let mut err_msgs = StringVec::new_empty(0);
        let mut builder = DynamicValueBuilder::new();
        for i in 0..vec.len() {
            match parse_uri(&string_value(vec, i), &query_type, &map_type) {
                Ok(val) => builder.write_value(sctx, &val),
                Err(err) => {
                    errs.push(i);
                    err_msgs.append(&format!("parse_uri: {err}"));
                }
            }
        }
        let out = builder.build(sctx);
        if errs.is_empty() {
            return out;
        }
        let err = ErrorVec::new_vec_wrapped(sctx, err_msgs.into(), pick(vec, &errs));
        combine(&out, &errs, err.into())
    }
}

/// The record Go's `ParseURI` makes of `s`.  `query_type` is `[string]`
/// and `map_type` is `map{string:[string]}`.
fn parse_uri(s: &str, query_type: &Type, map_type: &Type) -> Result<superdb::Value, String> {
    use superdb::Value;
    let u = superdb_sio::uri::Url::parse(s)?;
    let port = u.port();
    let port = if port.is_empty() {
        None
    } else {
        // Go's strconv.ParseUint(port, 10, 16); the port is digits.
        let digits = std::str::from_utf8(port).unwrap_or_default();
        let n = digits
            .parse::<u16>()
            .map_err(|_| format!("invalid port \"{digits}\""))?;
        Some(Box::new(Value::Uint16(n)))
    };
    let opt_string = |b: &[u8]| {
        let v = (!b.is_empty()).then(|| Box::new(Value::String(go_lossy(b))));
        Value::Option(Type::STRING, v)
    };
    let query = superdb_sio::uri::parse_query(u.raw_query());
    let query = (!query.is_empty()).then(|| {
        let entries = query
            .into_iter()
            .map(|(k, vals)| {
                let vals = vals.iter().map(|v| Value::String(go_lossy(v))).collect();
                (
                    Value::String(go_lossy(&k)),
                    Value::Array(Type::STRING, vals),
                )
            })
            .collect();
        Box::new(Value::Map(Type::STRING, query_type.clone(), entries))
    });
    Ok(Value::Record(vec![
        ("scheme".into(), Value::String(u.scheme().to_string())),
        ("opaque".into(), opt_string(u.opaque().as_bytes())),
        ("user".into(), opt_string(u.username())),
        ("password".into(), opt_string(u.password())),
        ("host".into(), opt_string(u.hostname())),
        ("port".into(), Value::Option(Type::UINT16, port)),
        ("path".into(), Value::String(go_lossy(u.path()))),
        ("query".into(), Value::Option(map_type.clone(), query)),
        ("fragment".into(), opt_string(u.fragment())),
    ]))
}

/// `b` as a string with each byte that isn't part of valid UTF-8 replaced
/// by U+FFFD, as Go's range over a string decodes it (one replacement
/// per byte, where `String::from_utf8_lossy` gives one per invalid
/// sequence).
fn go_lossy(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    for chunk in b.utf8_chunks() {
        out.push_str(chunk.valid());
        for _ in chunk.invalid() {
            out.push('\u{FFFD}');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use superdb_vector::{Dict, Null, View, format_values};

    fn strings(vals: &[&str]) -> Any {
        let mut v = StringVec::new_empty(0);
        for s in vals {
            v.append(s);
        }
        v.into()
    }

    /// Calls the function `name` on `args` and formats the result.
    fn call(name: &str, args: &[Any]) -> String {
        let rctx = Context::new(superdb::Context::new());
        let mut f = super::super::new(&rctx, name, args.len()).expect("function");
        format_values(&f.call(args))
    }

    #[test]
    fn const_dict_view_inputs() {
        let c: Any = Const::new_string("aB", 3).into();
        let d: Any = Dict::new(strings(&["x", "Y"]), vec![1, 0, 1], vec![1, 2]).into();
        let v: Any = View::new(strings(&["p", "q", "r"]), vec![2, 2, 0]).into();
        assert_eq!(
            call("upper", std::slice::from_ref(&c)),
            call("upper", &[strings(&["aB"; 3])])
        );
        assert_eq!(
            call("lower", std::slice::from_ref(&d)),
            call("lower", &[strings(&["Y", "x", "Y"])])
        );
        assert_eq!(
            call("concat", &[c.clone(), d.clone(), v.clone()]),
            call("concat", &[strings(&["aBYr", "aBxr", "aBYp"])])
        );
        assert_eq!(
            call("split", &[d.clone(), Const::new_string("", 3).into()]),
            call(
                "split",
                &[strings(&["Y", "x", "Y"]), strings(&["", "", ""])]
            )
        );
        assert_eq!(
            call("position", &[c.clone(), Const::new_string("B", 3).into()]),
            call("position", &[strings(&["aB"; 3]), strings(&["B"; 3])])
        );
        assert_eq!(
            call("regexp", &[Const::new_string("(.)", 3).into(), v.clone()]),
            call("regexp", &[strings(&["(.)"; 3]), strings(&["r", "r", "p"])])
        );
        assert_eq!(
            call("grep", &[Const::new_string("Y", 3).into(), d.clone()]),
            call("grep", &[strings(&["Y"; 3]), strings(&["Y", "x", "Y"])])
        );
    }

    #[test]
    fn empty_and_null_inputs() {
        assert_eq!(
            call("upper", &[strings(&[])]),
            call("lower", &[strings(&[])])
        );
        let null: Any = Null::new(2).into();
        assert_eq!(
            call("upper", std::slice::from_ref(&null)),
            format_values(&null)
        );
        assert_eq!(
            call("concat", std::slice::from_ref(&null)),
            call("concat", &[strings(&["", ""])])
        );
        assert_eq!(
            call("json_stringify", &[null]),
            call("concat", &[strings(&["null", "null"])])
        );
        assert_eq!(call("grep", &[strings(&[]), strings(&[])]), "");
    }

    #[test]
    fn base64_round_trip() {
        for s in ["", "f", "fo", "foo", "foob", "fooba", "foobar"] {
            let enc = base64_encode(s.as_bytes());
            assert_eq!(base64_decode(&enc).as_deref(), Some(s.as_bytes()), "{enc}");
        }
        assert_eq!(base64_encode(b"hello world"), "aGVsbG8gd29ybGQ=");
        assert_eq!(base64_decode("aGVs\r\nbG8="), Some(b"hello".to_vec()));
        // Unused bits needn't be zero (Go's StdEncoding isn't Strict).
        assert_eq!(base64_decode("aGVsbG9="), Some(b"hello".to_vec()));
        for bad in ["foo", "a===", "====", "aGVsbG8", "aG=s", "aG==aGVs", "aGV$"] {
            assert_eq!(base64_decode(bad), None, "{bad}");
        }
    }

    #[test]
    fn hex() {
        assert_eq!(hex_encode(b"\x00\xffA"), "00ff41");
        assert_eq!(hex_decode("00fF41"), Some(b"\x00\xffA".to_vec()));
        assert_eq!(hex_decode("0"), None);
        assert_eq!(hex_decode("zz"), None);
        assert_eq!(hex_decode(""), Some(vec![]));
    }

    #[test]
    fn levenshtein_distance() {
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("kitten", ""), 6);
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("é", "e"), 1);
        assert_eq!(levenshtein("same", "same"), 0);
    }

    #[test]
    fn split() {
        assert_eq!(go_split("a,b,c", ","), ["a", "b", "c"]);
        assert_eq!(go_split("abé", ""), ["a", "b", "é"]);
        assert_eq!(go_split("", ""), Vec::<&str>::new());
        assert_eq!(go_split("", ","), [""]);
    }

    #[test]
    fn case() {
        let up = |s: &str| call("upper", &[strings(&[s])]);
        let low = |s: &str| call("lower", &[strings(&[s])]);
        assert_eq!(up("straße ŉ ᾀ ﬁ"), r#""STRAßE ŉ ᾈ ﬁ""#);
        assert_eq!(low("İSTANBUL ΣΑΣ"), r#""istanbul σασ""#);
        // Go's tables (Unicode 17), not Rust's standard library's.
        assert_eq!(
            up("ɷɼꭋꭌ\u{1DF41}\u{1DF7F}ɤ"),
            "\"ɷɼꭋꭌ\u{1DF41}\u{1DF7F}\u{A7CB}\""
        );
        assert_eq!(low("\u{A7DD}\u{A7CB}\u{A7CE}"), "\"\u{A7DD}ɤ\u{A7CF}\"");
    }

    /// Go's `ParseURI` (crates/superdb-runtime/tests/parse_uri.rs checks
    /// many more URIs against Go).
    #[test]
    fn parse_uri() {
        assert_eq!(
            call(
                "parse_uri",
                &[strings(&["HTTP://u:p@[::1]:0080/a%2Fb?x=1+2&x=%zz&y#f"])]
            ),
            "{scheme:\"http\",opaque?:none::string,user?:\"u\",password?:\"p\",\
             host?:\"::1\",port?:80::uint16,path:\"/a/b\",\
             query?:map{\"x\":[\"1 2\"],\"y\":[\"\"]},fragment?:\"f\"}"
        );
        assert_eq!(
            call(
                "parse_uri",
                &[strings(&["a:b", "/p?;", ":x", "h://h:70000"])]
            ),
            "{scheme:\"a\",opaque?:\"b\",user?:none::string,password?:none::string,\
             host?:none::string,port?:none::uint16,path:\"\",\
             query?:none::map{string:[string]},fragment?:none::string}, \
             {scheme:\"\",opaque?:none::string,user?:none::string,password?:none::string,\
             host?:none::string,port?:none::uint16,path:\"/p\",\
             query?:none::map{string:[string]},fragment?:none::string}, \
             error({message:\"parse_uri: parse \\\":x\\\": missing protocol scheme\",on:\":x\"}), \
             error({message:\"parse_uri: invalid port \\\"70000\\\"\",on:\"h://h:70000\"})"
        );
        assert_eq!(
            call("parse_uri", &[Int::new(Type::INT64, vec![1]).into()]),
            r#"error({message:"parse_uri: string arg required",on:1})"#
        );
        // One U+FFFD per byte that isn't UTF-8, as Go decodes them.
        assert_eq!(
            go_lossy(b"a\xe2\x82b\xed\xa0\x80\xc3\xa9"),
            "a\u{FFFD}\u{FFFD}b\u{FFFD}\u{FFFD}\u{FFFD}é"
        );
    }

    /// Each string is parsed by a reader of its own (Go's reader keeps
    /// text buffered from the previous string, so Go gives 1, an error,
    /// and 23 here).
    #[test]
    fn parse_sup() {
        assert_eq!(
            call("parse_sup", &[strings(&["1 2", "3", ""])]),
            "1, 3, null"
        );
        assert_eq!(
            call("parse_sup", &[strings(&["[1,", "4"])]),
            r#"error({message:"parse_sup: EOF",on:"[1,"}), 4"#
        );
    }
}
