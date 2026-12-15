//! The parts of Go's `strconv` (and `pkg/byteconv`) that the readers use,
//! with Go's error messages.
//!
//! The float parsing is a copy of the runtime's port
//! (`superdb-runtime/src/expr/cast/strconv.rs`), which this crate can't
//! use since the runtime depends on it.

use super::go_quote;
use crate::Error;

fn syntax_error(func: &str, s: &[u8]) -> Error {
    Error::new(format!(
        "strconv.{func}: parsing {}: invalid syntax",
        go_quote(s)
    ))
}

fn range_error(func: &str, s: &[u8]) -> Error {
    Error::new(format!(
        "strconv.{func}: parsing {}: value out of range",
        go_quote(s)
    ))
}

/// Go's `strconv.ParseBool`.
pub fn parse_bool(b: &[u8]) -> Result<bool, Error> {
    bool_value(b).ok_or_else(|| syntax_error("ParseBool", b))
}

/// Go's `strconv.ParseBool` without its error, which quotes the whole
/// input and so is costly for a long one.
pub fn bool_value(b: &[u8]) -> Option<bool> {
    match b {
        b"1" | b"t" | b"T" | b"TRUE" | b"true" | b"True" => Some(true),
        b"0" | b"f" | b"F" | b"FALSE" | b"false" | b"False" => Some(false),
        _ => None,
    }
}

/// Why Go's ParseUint failed.
enum UintError {
    Syntax,
    Range,
}

/// Go's `strconv.ParseUint(s, 10, bits)` without its error message.  Go
/// scans left to right and fails with a range error as soon as the value
/// exceeds `bits` bits, before it looks at the characters after that
/// (so "70000x" as 16 bits is out of range, not a syntax error).
fn parse_uint_raw(s: &[u8], bits: u32) -> Result<u64, UintError> {
    if s.is_empty() {
        return Err(UintError::Syntax);
    }
    let max: u64 = if bits >= 64 {
        u64::MAX
    } else {
        (1 << bits) - 1
    };
    let mut v: u64 = 0;
    for &c in s {
        if !c.is_ascii_digit() {
            return Err(UintError::Syntax);
        }
        v = v
            .checked_mul(10)
            .and_then(|v| v.checked_add(u64::from(c - b'0')))
            .filter(|&v| v <= max)
            .ok_or(UintError::Range)?;
    }
    Ok(v)
}

/// Go's `strconv.ParseUint(s, 10, bits)`.
pub fn parse_uint(s: &[u8], bits: u32) -> Result<u64, Error> {
    parse_uint_raw(s, bits).map_err(|e| match e {
        UintError::Syntax => syntax_error("ParseUint", s),
        UintError::Range => range_error("ParseUint", s),
    })
}

/// Go's `strconv.ParseInt(s, 10, bits)`, which parses the digits after
/// the sign with ParseUint at the same bit size.
pub fn parse_int(s: &[u8], bits: u32) -> Result<i64, Error> {
    const FUNC: &str = "ParseInt";
    if s.is_empty() {
        return Err(syntax_error(FUNC, s));
    }
    let (neg, digits) = match s[0] {
        b'+' => (false, &s[1..]),
        b'-' => (true, &s[1..]),
        _ => (false, s),
    };
    let un = match parse_uint_raw(digits, bits) {
        Ok(un) => un,
        Err(UintError::Range) => return Err(range_error(FUNC, s)),
        Err(UintError::Syntax) => return Err(syntax_error(FUNC, s)),
    };
    let cutoff = 1u64 << (bits - 1);
    if !neg && un >= cutoff || neg && un > cutoff {
        return Err(range_error(FUNC, s));
    }
    Ok(if neg {
        (un as i64).wrapping_neg()
    } else {
        un as i64
    })
}

/// Go's `strconv.ParseFloat(s, 64)`.
pub fn parse_float64(b: &[u8]) -> Result<f64, Error> {
    match parse_float(b) {
        Some(v) if v.is_infinite() && special(std::str::from_utf8(b).unwrap_or("")).is_none() => {
            Err(range_error("ParseFloat", b))
        }
        Some(v) => Ok(v),
        None => Err(syntax_error("ParseFloat", b)),
    }
}

/// Go's `strconv.ParseFloat(s, 64)` without its error, which quotes the
/// whole input and so is costly for a long one: `None` where Go fails.
pub fn float64_value(b: &[u8]) -> Option<f64> {
    match parse_float(b) {
        Some(v) if v.is_infinite() && special(std::str::from_utf8(b).unwrap_or("")).is_none() => {
            None
        }
        v => v,
    }
}

/// Go's `strconv.ParseFloat(s, 64)`: the value, or `None` for a syntax
/// error.  A value out of the range of a float64 is an infinity.
fn parse_float(b: &[u8]) -> Option<f64> {
    let s = std::str::from_utf8(b).ok()?;
    if let Some(v) = special(s) {
        return Some(v);
    }
    let (neg, body) = match s.as_bytes().first() {
        Some(b'+') => (false, &s[1..]),
        Some(b'-') => (true, &s[1..]),
        _ => (false, s),
    };
    let hex =
        body.len() > 2 && body.as_bytes()[0] == b'0' && matches!(body.as_bytes()[1], b'x' | b'X');
    if !float_syntax(body.as_bytes(), hex) {
        return None;
    }
    if s.contains('_') && !underscore_ok(s.as_bytes()) {
        return None;
    }
    let body: String = body.chars().filter(|&c| c != '_').collect();
    let v = if hex {
        parse_hex_float(&body.as_bytes()[2..])?
    } else {
        body.parse::<f64>().ok()?
    };
    Some(if neg { -v } else { v })
}

/// Go's `special`: infinity and NaN, which only infinity may have a sign
/// before.
fn special(s: &str) -> Option<f64> {
    let (sign, body) = match s.as_bytes().first() {
        Some(b'+') => (1.0, &s[1..]),
        Some(b'-') => (-1.0, &s[1..]),
        _ => {
            if s.eq_ignore_ascii_case("nan") {
                // Go's math.NaN().
                return Some(f64::from_bits(0x7ff8_0000_0000_0001));
            }
            (1.0, s)
        }
    };
    if body.eq_ignore_ascii_case("inf") || body.eq_ignore_ascii_case("infinity") {
        return Some(sign * f64::INFINITY);
    }
    None
}

/// Go's `readFloat` syntax for the unsigned mantissa and exponent of a
/// decimal or (if `hex`, after its `0x`) hexadecimal float, which must
/// take all of `b`.  Underscores are checked separately (see
/// [`underscore_ok`]).
fn float_syntax(b: &[u8], hex: bool) -> bool {
    let mut i = if hex { 2 } else { 0 };
    let mut sawdot = false;
    let mut sawdigits = false;
    while i < b.len() {
        let c = b[i];
        if c == b'_' {
        } else if c == b'.' {
            if sawdot {
                break;
            }
            sawdot = true;
        } else if c.is_ascii_digit() || hex && c.is_ascii_hexdigit() {
            sawdigits = true;
        } else {
            break;
        }
        i += 1;
    }
    if !sawdigits {
        return false;
    }
    let exp_char = if hex { b'p' } else { b'e' };
    if i < b.len() && b[i].to_ascii_lowercase() == exp_char {
        i += 1;
        if i < b.len() && matches!(b[i], b'+' | b'-') {
            i += 1;
        }
        if i >= b.len() || !b[i].is_ascii_digit() {
            return false;
        }
        while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
            i += 1;
        }
    } else if hex {
        // A hexadecimal mantissa must have an exponent.
        return false;
    }
    i == b.len()
}

/// Go's `underscoreOK`: underscores must appear only between digits or
/// between a base prefix and a digit.
fn underscore_ok(mut s: &[u8]) -> bool {
    let mut saw = b'^';
    let mut i = 0;
    if let Some(b'+' | b'-') = s.first() {
        s = &s[1..];
    }
    let mut hex = false;
    if s.len() >= 2 && s[0] == b'0' && matches!(s[1].to_ascii_lowercase(), b'b' | b'o' | b'x') {
        i = 2;
        saw = b'0';
        hex = s[1].eq_ignore_ascii_case(&b'x');
    }
    while i < s.len() {
        let c = s[i];
        i += 1;
        if c.is_ascii_digit() || hex && c.is_ascii_hexdigit() {
            saw = b'0';
            continue;
        }
        if c == b'_' {
            if saw != b'0' {
                return false;
            }
            saw = b'_';
            continue;
        }
        if saw == b'_' {
            return false;
        }
        saw = b'!';
    }
    saw != b'_'
}

/// Parses the mantissa (hexadecimal digits with an optional point) and
/// `p` exponent of a hexadecimal float whose syntax has been checked,
/// rounding to nearest even.  Returns infinity if it's out of range.
fn parse_hex_float(b: &[u8]) -> Option<f64> {
    let p = b.iter().position(|&c| c == b'p' || c == b'P')?;
    let (mant, exp) = (&b[..p], &b[p + 1..]);
    let mut m: u64 = 0;
    let mut e: i64 = 0;
    let mut sticky = false;
    let mut after_dot = false;
    for &c in mant {
        if c == b'.' {
            after_dot = true;
            continue;
        }
        let d = (c as char).to_digit(16)? as u64;
        if m >> 60 == 0 {
            m = m << 4 | d;
            if after_dot {
                e -= 4;
            }
        } else {
            sticky |= d != 0;
            if !after_dot {
                e += 4;
            }
        }
    }
    let (eneg, edigits) = match exp.first() {
        Some(b'+') => (false, &exp[1..]),
        Some(b'-') => (true, &exp[1..]),
        _ => (false, exp),
    };
    let mut x: i64 = 0;
    for &c in edigits {
        if x < 100_000 {
            x = x * 10 + i64::from(c - b'0');
        }
    }
    e += if eneg { -x } else { x };
    if m == 0 {
        return Some(0.0);
    }
    // The value is m * 2^e.  The exponent of its leading bit is top, and
    // the exponent of the least significant bit kept is lsb.
    let nbits = 64 - i64::from(m.leading_zeros());
    let top = e + nbits - 1;
    let lsb = (top - 52).max(-1074);
    let drop = lsb - e;
    let mut v: u128 = u128::from(m);
    let mut lsb = lsb;
    if drop > 0 {
        let drop = drop.min(100) as u32;
        let wide = u128::from(m) << 1 | u128::from(sticky);
        // Shift by drop with the bits shifted out (and the sticky bit)
        // deciding the rounding.
        let (kept, rem, half) = if drop >= 66 {
            (0u128, wide, 1u128 << 127)
        } else {
            let shift = drop + 1;
            (wide >> shift, wide & ((1u128 << shift) - 1), 1u128 << drop)
        };
        v = kept;
        if rem > half || rem == half && v & 1 == 1 {
            v += 1;
        }
    } else {
        if sticky {
            // Can't happen: sticky bits are dropped only for a mantissa
            // of 61 or more bits, which drop is positive for.
            return None;
        }
        v <<= -drop;
    }
    if v == 1 << 53 {
        v >>= 1;
        lsb += 1;
    }
    let bits = if v >= 1 << 52 {
        let exp = lsb + 52;
        if exp > 1023 {
            return Some(f64::INFINITY);
        }
        ((exp + 1023) as u64) << 52 | (v as u64 & ((1 << 52) - 1))
    } else {
        v as u64
    };
    Some(f64::from_bits(bits))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uint(s: &str, bits: u32) -> String {
        match parse_uint(s.as_bytes(), bits) {
            Ok(v) => v.to_string(),
            Err(e) => e.to_string(),
        }
    }

    fn int(s: &str, bits: u32) -> String {
        match parse_int(s.as_bytes(), bits) {
            Ok(v) => v.to_string(),
            Err(e) => e.to_string(),
        }
    }

    // The messages are Go's (Go 1.25, strconv).
    #[test]
    fn overflow_before_bad_syntax() {
        let range = |f: &str, s: &str| format!("strconv.{f}: parsing {s:?}: value out of range");
        let syntax = |f: &str, s: &str| format!("strconv.{f}: parsing {s:?}: invalid syntax");
        assert_eq!(uint("70000x", 16), range("ParseUint", "70000x"));
        let big = "1844674407370955161510x";
        assert_eq!(uint(big, 64), range("ParseUint", big));
        assert_eq!(
            uint("18446744073709551616", 64),
            range("ParseUint", "18446744073709551616")
        );
        assert_eq!(uint("12x", 16), syntax("ParseUint", "12x"));
        assert_eq!(uint("65535", 16), "65535");
        assert_eq!(uint("65536", 16), range("ParseUint", "65536"));
        assert_eq!(uint("", 8), syntax("ParseUint", ""));
        assert_eq!(int("-70000x", 16), range("ParseInt", "-70000x"));
        assert_eq!(int("40000", 16), range("ParseInt", "40000"));
        assert_eq!(int("-32768", 16), "-32768");
        assert_eq!(int("-32769", 16), range("ParseInt", "-32769"));
        let big = "99999999999999999999x";
        assert_eq!(int(big, 64), range("ParseInt", big));
        assert_eq!(int("+x", 8), syntax("ParseInt", "+x"));
    }
}
