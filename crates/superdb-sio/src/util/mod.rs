//! Helpers shared by the formats: ports of the parts of Go's standard
//! library they use, with Go's error messages, and set normalization.

pub mod netip;
pub mod strconv;

use superdb::Value;

pub use superdb_regexp::unicode::{is_print, is_space};

/// Go's `utf8.DecodeRune`: the first rune of `b` and its length, or
/// `None` with length 1 for an invalid encoding (Go's `RuneError`).  An
/// empty `b` is `(None, 0)`.
pub fn decode_rune(b: &[u8]) -> (Option<char>, usize) {
    if b.is_empty() {
        return (None, 0);
    }
    for k in 1..=b.len().min(4) {
        if let Ok(s) = std::str::from_utf8(&b[..k]) {
            return (s.chars().next(), k);
        }
    }
    (None, 1)
}

/// Go's `strconv.Quote`.
pub fn go_quote(b: &[u8]) -> String {
    let mut out = String::from("\"");
    let mut rest = b;
    while !rest.is_empty() {
        let (c, n) = decode_rune(rest);
        match c {
            None => out.push_str(&format!("\\x{:02x}", rest[0])),
            Some('"') => out.push_str("\\\""),
            Some('\\') => out.push_str("\\\\"),
            Some(c) if is_print(c) => out.push(c),
            Some('\x07') => out.push_str("\\a"),
            Some('\x08') => out.push_str("\\b"),
            Some('\x0c') => out.push_str("\\f"),
            Some('\n') => out.push_str("\\n"),
            Some('\r') => out.push_str("\\r"),
            Some('\t') => out.push_str("\\t"),
            Some('\x0b') => out.push_str("\\v"),
            Some(c) if (c as u32) < 0x20 || c == '\x7f' => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            Some(c) if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            Some(c) => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
        rest = &rest[n..];
    }
    out.push('"');
    out
}

/// Go's `sup.QuotedString` of bytes that may not be UTF-8: each byte of
/// an invalid sequence is written as the escape `\ufffd`, unlike a valid
/// U+FFFD, which is written as is.
pub fn sup_quote_bytes(b: &[u8]) -> String {
    let mut out = String::from("\"");
    for chunk in b.utf8_chunks() {
        let q = superdb::sup::quoted_string(chunk.valid());
        out.push_str(&q[1..q.len() - 1]);
        for _ in chunk.invalid() {
            out.push_str("\\ufffd");
        }
    }
    out.push('"');
    out
}

/// Whether `v` has a value of a super type in it (and so needs
/// defusing).
pub fn contains_super(v: &Value) -> bool {
    // Most values are records of primitive values, which are answered
    // without checking the stack.
    let leaf = |v: &Value| {
        !matches!(
            v,
            Value::Super(..)
                | Value::Record(_)
                | Value::Array(..)
                | Value::Set(..)
                | Value::Map(..)
                | Value::Union(..)
                | Value::Option(..)
                | Value::Error(_)
                | Value::Named(..)
                | Value::Ref(..)
        )
    };
    match v {
        v if leaf(v) => return false,
        Value::Record(fields) if fields.iter().all(|(_, v)| leaf(v)) => return false,
        _ => {}
    }
    stacker::maybe_grow(64 * 1024, 2 << 20, || match v {
        Value::Super(..) => true,
        Value::Record(fields) => fields.iter().any(|(_, v)| contains_super(v)),
        Value::Array(t, vals) | Value::Set(t, vals) => {
            has_super_type(t) || vals.iter().any(contains_super)
        }
        Value::Map(k, v, entries) => {
            has_super_type(k)
                || has_super_type(v)
                || entries
                    .iter()
                    .any(|(k, v)| contains_super(k) || contains_super(v))
        }
        Value::Union(t, v) => has_super_type(t) || contains_super(v),
        Value::Option(t, v) => has_super_type(t) || v.as_deref().is_some_and(contains_super),
        Value::Error(v) | Value::Named(_, v) | Value::Ref(_, v) => contains_super(v),
        _ => false,
    })
}

/// Whether type `t` has a super type in it (not looking into named
/// types, which are barriers to defusing).
fn has_super_type(t: &superdb::Type) -> bool {
    use superdb::Type;
    stacker::maybe_grow(64 * 1024, 2 << 20, || match t {
        Type::Super(_) => true,
        Type::Record(fields) => fields.iter().any(|f| has_super_type(&f.ty)),
        Type::Array(t) | Type::Set(t) | Type::Error(t) | Type::Option(t) => has_super_type(t),
        Type::Map(kv) => has_super_type(&kv.0) || has_super_type(&kv.1),
        Type::Union(ts) => ts.iter().any(has_super_type),
        _ => false,
    })
}

/// Sorts the elements of a set and removes duplicates as Go's
/// `super.NormalizeSet` does: by their tagged BSUP encodings (a length
/// tag, then the body).
pub fn normalize_set(vals: Vec<Value>) -> Result<Vec<Value>, crate::Error> {
    if vals.len() < 2 {
        return Ok(vals);
    }
    let mut keyed = Vec::with_capacity(vals.len());
    for v in vals {
        keyed.push((tagged_body(&v)?, v));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    keyed.dedup_by(|a, b| a.0 == b.0);
    Ok(keyed.into_iter().map(|(_, v)| v).collect())
}

/// The tagged scode encoding of `v`: a uvarint of the body's length plus
/// one (zero for null), then the body.
fn tagged_body(v: &Value) -> Result<Vec<u8>, crate::Error> {
    let mut out = Vec::new();
    if matches!(v, Value::Null) {
        out.push(0);
        return Ok(out);
    }
    let mut body = Vec::new();
    v.encode_body(&mut body)?;
    let mut n = body.len() as u64 + 1;
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
    out.extend_from_slice(&body);
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn sup_quote_bytes() {
        // Go's output for these bytes.
        assert_eq!(super::sup_quote_bytes(b"\xff{\r\n"), r#""\ufffd{\r\n""#);
        assert_eq!(
            super::sup_quote_bytes(b"\xe2\x80{\r"),
            r#""\ufffd\ufffd{\r""#
        );
        assert_eq!(
            super::sup_quote_bytes("\u{fffd}a".as_bytes()),
            "\"\u{fffd}a\""
        );
    }

    use super::go_quote;

    #[test]
    fn quote() {
        assert_eq!(go_quote(b"a"), r#""a""#);
        assert_eq!(go_quote(b"a\"b\\\n\x01\x7f"), r#""a\"b\\\n\x01\x7f""#);
        assert_eq!(
            go_quote("é\u{a0}\u{200b}😀".as_bytes()),
            "\"é\\u00a0\\u200b😀\""
        );
        assert_eq!(go_quote(b"\xff"), r#""\xff""#);
    }
}
