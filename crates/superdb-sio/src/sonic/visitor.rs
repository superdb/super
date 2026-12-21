//! sonic's `ast.Preorder` (ast/visitor.go) and the native `value` function
//! it parses with (native/value.c, `vnumber_1`, `vstring_1`).

use super::{
    ERR_EOF, ERR_FLOAT_INF, ERR_INVAL, ParsingError, advance_dword, advance_ns, advance_string,
    is_space, unquote::unquote,
};

/// The callbacks of [`preorder`] (sonic's `ast.Visitor`).  An error from a
/// callback stops the traversal and is returned by `preorder`.
pub trait Visitor {
    type Error: From<ParsingError>;

    fn on_null(&mut self) -> Result<(), Self::Error>;
    fn on_bool(&mut self, v: bool) -> Result<(), Self::Error>;
    /// A string, which may hold invalid UTF-8.
    fn on_string(&mut self, v: &[u8]) -> Result<(), Self::Error>;
    fn on_int64(&mut self, v: i64) -> Result<(), Self::Error>;
    fn on_float64(&mut self, v: f64) -> Result<(), Self::Error>;
    fn on_object_begin(&mut self) -> Result<(), Self::Error>;
    /// An object key, which may hold invalid UTF-8.
    fn on_object_key(&mut self, key: &[u8]) -> Result<(), Self::Error>;
    fn on_object_end(&mut self) -> Result<(), Self::Error>;
    fn on_array_begin(&mut self) -> Result<(), Self::Error>;
    fn on_array_end(&mut self) -> Result<(), Self::Error>;

    /// Whether to skip the object or array just begun (sonic's
    /// `VisitOPSkip` from `OnObjectBegin` or `OnArrayBegin`): its contents
    /// are skipped without callbacks, then its end callback is called.
    fn skip(&self) -> bool {
        false
    }

    /// Called before [`on_object_begin`](Self::on_object_begin) or
    /// [`on_array_begin`](Self::on_array_begin) with the input from the
    /// object's `{` or the array's `[` on, so that a visitor can look
    /// ahead at the container (e.g., parse it with a visitor of its own)
    /// before it's traversed.
    #[inline]
    fn on_container(&mut self, _src: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Traverses the first JSON value in `s` in preorder, calling `visitor`.
/// Anything after the value is ignored.
pub fn preorder<V: Visitor>(s: &[u8], visitor: &mut V) -> Result<(), V::Error> {
    let mut tv = Traverser { s, p: 0, visitor };
    tv.decode_value()
}

/// The native value types (native/types.h's V_*).
enum Json {
    Eof,
    Null,
    Bool(bool),
    Array,
    Object,
    /// A string: the index of its contents and of its first backslash, if
    /// any.
    String(usize, Option<usize>),
    Integer(i64),
    Double(f64),
    Error(i64),
}

struct Traverser<'a, V> {
    s: &'a [u8],
    p: usize,
    visitor: &'a mut V,
}

impl<V: Visitor> Traverser<'_, V> {
    fn decode_value(&mut self) -> Result<(), V::Error> {
        match self.value() {
            Json::Eof => Err(ParsingError::from_code(-ERR_EOF).into()),
            Json::Null => self.visitor.on_null(),
            Json::Bool(v) => self.visitor.on_bool(v),
            Json::String(iv, ep) => self.decode_string(iv, ep),
            Json::Double(v) => self.visitor.on_float64(v),
            Json::Integer(v) => self.visitor.on_int64(v),
            // Arrays and objects nest up to MAX_RECURSE deep, more than a
            // thread's stack may hold.
            Json::Array => {
                self.visitor.on_container(&self.s[self.p - 1..])?;
                stacker::maybe_grow(128 * 1024, 2 << 20, || self.decode_array())
            }
            Json::Object => {
                self.visitor.on_container(&self.s[self.p - 1..])?;
                stacker::maybe_grow(128 * 1024, 2 << 20, || self.decode_object())
            }
            Json::Error(code) => Err(ParsingError::from_code(code).into()),
        }
    }

    fn decode_array(&mut self) -> Result<(), V::Error> {
        self.visitor.on_array_begin()?;
        if self.visitor.skip() {
            skip_container_fast(self.s, &mut self.p, b'[', b']')?;
            return self.visitor.on_array_end();
        }
        self.p = self.lspace(self.p);
        if self.p >= self.s.len() {
            return Err(ParsingError::Eof.into());
        }
        if self.s[self.p] == b']' {
            self.p += 1;
            return self.visitor.on_array_end();
        }
        loop {
            self.decode_value()?;
            self.p = self.lspace(self.p);
            if self.p >= self.s.len() {
                return Err(ParsingError::Eof.into());
            }
            match self.s[self.p] {
                b',' => self.p += 1,
                b']' => {
                    self.p += 1;
                    return self.visitor.on_array_end();
                }
                _ => return Err(ParsingError::InvalidChar.into()),
            }
        }
    }

    fn decode_object(&mut self) -> Result<(), V::Error> {
        self.visitor.on_object_begin()?;
        if self.visitor.skip() {
            skip_container_fast(self.s, &mut self.p, b'{', b'}')?;
            return self.visitor.on_object_end();
        }
        self.p = self.lspace(self.p);
        if self.p >= self.s.len() {
            return Err(ParsingError::Eof.into());
        }
        if self.s[self.p] == b'}' {
            self.p += 1;
            return self.visitor.on_object_end();
        }
        loop {
            let Json::String(iv, ep) = self.value() else {
                return Err(ParsingError::InvalidChar.into());
            };
            let key = &self.s[iv..self.p - 1];
            match ep {
                None => self.visitor.on_object_key(key)?,
                Some(_) => self.visitor.on_object_key(&unquote(key)?)?,
            }
            // Expect a ':' delimiter (Parser.delim).
            let p = self.lspace(self.p);
            if p >= self.s.len() {
                return Err(ParsingError::Eof.into());
            }
            if self.s[p] != b':' {
                return Err(ParsingError::InvalidChar.into());
            }
            self.p = p + 1;
            self.decode_value()?;
            self.p = self.lspace(self.p);
            if self.p >= self.s.len() {
                return Err(ParsingError::Eof.into());
            }
            match self.s[self.p] {
                b',' => self.p += 1,
                b'}' => {
                    self.p += 1;
                    return self.visitor.on_object_end();
                }
                _ => return Err(ParsingError::InvalidChar.into()),
            }
        }
    }

    fn decode_string(&mut self, iv: usize, ep: Option<usize>) -> Result<(), V::Error> {
        let s = &self.s[iv..self.p - 1];
        match ep {
            None => self.visitor.on_string(s),
            Some(_) => self.visitor.on_string(&unquote(s)?),
        }
    }

    fn lspace(&self, mut sp: usize) -> usize {
        while sp < self.s.len() && is_space(self.s[sp]) {
            sp += 1;
        }
        sp
    }

    /// The native `value` with flags 0, which parses the next simple value
    /// or the start of a container at `self.p`.
    fn value(&mut self) -> Json {
        let src = self.s;
        let mut q = self.p;
        let ret = match advance_ns(src, &mut q) {
            b'-' | b'0'..=b'9' => {
                q -= 1;
                vnumber(src, &mut q)
            }
            b'"' => {
                let i = q;
                let mut v = -1;
                let e = advance_string(src, i, &mut v);
                if e < 0 {
                    q = src.len();
                    Json::Error(e)
                } else {
                    q = e as usize;
                    Json::String(i, (v >= 0 && v < e).then_some(v as usize))
                }
            }
            b'n' => match advance_dword(src, &mut q, 1, 0, b"null") {
                0 => Json::Null,
                e => Json::Error(e),
            },
            b't' => match advance_dword(src, &mut q, 1, 0, b"true") {
                0 => Json::Bool(true),
                e => Json::Error(e),
            },
            b'f' => match advance_dword(src, &mut q, 0, 0, b"alse") {
                0 => Json::Bool(false),
                e => Json::Error(e),
            },
            b'[' => Json::Array,
            b'{' => Json::Object,
            0 => Json::Eof,
            _ => {
                q -= 1;
                Json::Error(-ERR_INVAL)
            }
        };
        self.p = q;
        ret
    }
}

/// The native `skip_container_fast` (as `skip_one_fast` calls it for a
/// container whose opening `lc` is just before `*p`): finds the `rc` that
/// closes it by counting `lc` and `rc` outside strings, without checking
/// anything else, and leaves `*p` just past it.
fn skip_container_fast(s: &[u8], p: &mut usize, lc: u8, rc: u8) -> Result<(), ParsingError> {
    let mut depth = 1usize;
    let mut i = *p;
    let mut in_string = false;
    while i < s.len() {
        let c = s[i];
        if in_string {
            match c {
                b'\\' => i += 1,
                b'"' => in_string = false,
                _ => {}
            }
        } else if c == b'"' {
            in_string = true;
        } else if c == lc {
            depth += 1;
        } else if c == rc {
            depth -= 1;
            if depth == 0 {
                *p = i + 1;
                return Ok(());
            }
        }
        i += 1;
    }
    *p = s.len();
    Err(ParsingError::Eof)
}

/// The native `vnumber_1`: parses the number at `*p`.  A number without a
/// fraction or exponent is an integer if it fits in an int64 and otherwise
/// a float64.
fn vnumber(s: &[u8], p: &mut usize) -> Json {
    let start = *p;
    let n = s.len();
    let mut i = *p;
    let mut neg = false;
    if i >= n {
        *p = n;
        return Json::Error(-ERR_EOF);
    }
    if s[i] == b'-' {
        neg = true;
        i += 1;
        if i >= n {
            *p = n;
            return Json::Error(-ERR_EOF);
        }
    }
    if !s[i].is_ascii_digit() {
        *p = i;
        return Json::Error(-ERR_INVAL);
    }
    // A leading zero not followed by a fraction or exponent is zero.
    if s[i] == b'0' && (i + 1 >= n || !matches!(s[i + 1], b'.' | b'e' | b'E')) {
        *p = i + 1;
        return Json::Integer(0);
    }
    let mut is_float = false;
    // The integer digits.
    let mut man: u64 = 0;
    let mut man_nd = 0;
    let mut overflow = false;
    while i < n && s[i].is_ascii_digit() {
        if man_nd < 19 {
            man = man * 10 + (s[i] - b'0') as u64;
            man_nd += 1;
        } else {
            overflow = true;
        }
        i += 1;
    }
    if i < n && s[i] == b'.' {
        i += 1;
        is_float = true;
        if i >= n {
            *p = n;
            return Json::Error(-ERR_EOF);
        }
        if !s[i].is_ascii_digit() {
            *p = i;
            return Json::Error(-ERR_INVAL);
        }
        while i < n && s[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < n && (s[i] == b'e' || s[i] == b'E') {
        i += 1;
        is_float = true;
        if i >= n {
            *p = n;
            return Json::Error(-ERR_EOF);
        }
        if s[i] == b'+' || s[i] == b'-' {
            i += 1;
            if i >= n {
                *p = n;
                return Json::Error(-ERR_EOF);
            }
        }
        if !s[i].is_ascii_digit() {
            *p = i;
            return Json::Error(-ERR_INVAL);
        }
        while i < n && s[i].is_ascii_digit() {
            i += 1;
        }
    }
    *p = i;
    if !is_float {
        // is_overflow: more than 19 digits or out of int64 range (but
        // -2^63 fits).
        let fits = !overflow && (man >> 63 == 0 || (neg && man == 1 << 63));
        if fits {
            let v = if neg {
                (man as i64).wrapping_neg()
            } else {
                man as i64
            };
            return Json::Integer(v);
        }
    }
    // sonic's atof (exact, Eisel-Lemire, or its decimal fallback) rounds
    // correctly, as Rust's parse does.
    let text = std::str::from_utf8(&s[start..i]).unwrap();
    let v: f64 = text.parse().unwrap();
    if v.is_infinite() {
        return Json::Error(-ERR_FLOAT_INF);
    }
    Json::Double(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Events(Vec<String>);

    impl Visitor for Events {
        type Error = ParsingError;
        fn on_null(&mut self) -> Result<(), ParsingError> {
            self.0.push("null".into());
            Ok(())
        }
        fn on_bool(&mut self, v: bool) -> Result<(), ParsingError> {
            self.0.push(format!("{v}"));
            Ok(())
        }
        fn on_string(&mut self, v: &[u8]) -> Result<(), ParsingError> {
            self.0.push(format!("s:{}", String::from_utf8_lossy(v)));
            Ok(())
        }
        fn on_int64(&mut self, v: i64) -> Result<(), ParsingError> {
            self.0.push(format!("i:{v}"));
            Ok(())
        }
        fn on_float64(&mut self, v: f64) -> Result<(), ParsingError> {
            self.0.push(format!("f:{v:?}"));
            Ok(())
        }
        fn on_object_begin(&mut self) -> Result<(), ParsingError> {
            self.0.push("{".into());
            Ok(())
        }
        fn on_object_key(&mut self, key: &[u8]) -> Result<(), ParsingError> {
            self.0.push(format!("k:{}", String::from_utf8_lossy(key)));
            Ok(())
        }
        fn on_object_end(&mut self) -> Result<(), ParsingError> {
            self.0.push("}".into());
            Ok(())
        }
        fn on_array_begin(&mut self) -> Result<(), ParsingError> {
            self.0.push("[".into());
            Ok(())
        }
        fn on_array_end(&mut self) -> Result<(), ParsingError> {
            self.0.push("]".into());
            Ok(())
        }
    }

    fn events(s: &str) -> Result<String, ParsingError> {
        let mut v = Events::default();
        preorder(s.as_bytes(), &mut v)?;
        Ok(v.0.join(" "))
    }

    #[test]
    fn traversal() {
        assert_eq!(
            events(r#" {"a\u0041" : [1, -2.5, "x\ty", null, true, false, {}], "b":[]}"#).unwrap(),
            "{ k:aA [ i:1 f:-2.5 s:x\ty null true false { } ] k:b [ ] }"
        );
    }

    #[test]
    fn numbers() {
        assert_eq!(events("-0").unwrap(), "i:0");
        assert_eq!(events("-0.0").unwrap(), "f:-0.0");
        assert_eq!(
            events("9223372036854775807").unwrap(),
            "i:9223372036854775807"
        );
        assert_eq!(
            events("-9223372036854775808").unwrap(),
            "i:-9223372036854775808"
        );
        assert_eq!(
            events("9223372036854775808").unwrap(),
            "f:9.223372036854776e18"
        );
        assert_eq!(
            events("12345678901234567890123").unwrap(),
            "f:1.2345678901234568e22"
        );
        assert_eq!(events("1e3").unwrap(), "f:1000.0");
        assert_eq!(events("1e-400").unwrap(), "f:0.0");
        assert_eq!(events("1e400"), Err(ParsingError::FloatInfinity));
        assert_eq!(events("[-1e400]"), Err(ParsingError::FloatInfinity));
    }

    /// Skips the containers in an object's values.
    struct Skipper(Events, usize);

    impl Visitor for Skipper {
        type Error = ParsingError;
        fn on_null(&mut self) -> Result<(), ParsingError> {
            self.0.on_null()
        }
        fn on_bool(&mut self, v: bool) -> Result<(), ParsingError> {
            self.0.on_bool(v)
        }
        fn on_string(&mut self, v: &[u8]) -> Result<(), ParsingError> {
            self.0.on_string(v)
        }
        fn on_int64(&mut self, v: i64) -> Result<(), ParsingError> {
            self.0.on_int64(v)
        }
        fn on_float64(&mut self, v: f64) -> Result<(), ParsingError> {
            self.0.on_float64(v)
        }
        fn on_object_begin(&mut self) -> Result<(), ParsingError> {
            self.1 += 1;
            self.0.on_object_begin()
        }
        fn on_object_key(&mut self, key: &[u8]) -> Result<(), ParsingError> {
            self.0.on_object_key(key)
        }
        fn on_object_end(&mut self) -> Result<(), ParsingError> {
            self.1 -= 1;
            self.0.on_object_end()
        }
        fn on_array_begin(&mut self) -> Result<(), ParsingError> {
            self.1 += 1;
            self.0.on_array_begin()
        }
        fn on_array_end(&mut self) -> Result<(), ParsingError> {
            self.1 -= 1;
            self.0.on_array_end()
        }
        fn skip(&self) -> bool {
            self.1 > 1
        }
    }

    #[test]
    fn skips() {
        let mut v = Skipper(Events::default(), 0);
        let s = r#"{"a":{"x":"}\"]","y":[{}]}, "b":[1,"[\\",[2]], "c":"\x", "d":{"\x":}}"#;
        assert_eq!(
            preorder(s.as_bytes(), &mut v),
            Err(ParsingError::InvalidEscape)
        );
        assert_eq!(v.0.0.join(" "), "{ k:a { } k:b [ ] k:c");
        let mut v = Skipper(Events::default(), 0);
        assert_eq!(preorder(br#"{"a":[1,"]"#, &mut v), Err(ParsingError::Eof));
    }

    #[test]
    fn errors() {
        assert_eq!(events(""), Err(ParsingError::Eof));
        assert_eq!(events("[1"), Err(ParsingError::Eof));
        assert_eq!(events("[1 2]"), Err(ParsingError::InvalidChar));
        assert_eq!(events("]"), Err(ParsingError::InvalidChar));
        assert_eq!(events(r#"{"a":"\x"}"#), Err(ParsingError::InvalidEscape));
        assert_eq!(events(r#"{"\x":1}"#), Err(ParsingError::InvalidEscape));
    }
}
