//! The parts of Go's `strconv`, `pkg/byteconv`, `net/netip` and `uuid`
//! packages that the casts use, as Go's standard library does them.

use std::net::IpAddr;

use superdb::Value;
use superdb_vector::scode::Prefix;

/// Go's `strconv.ParseBool`.
pub fn parse_bool(b: &[u8]) -> Option<bool> {
    match b {
        b"1" | b"t" | b"T" | b"TRUE" | b"true" | b"True" => Some(true),
        b"0" | b"f" | b"F" | b"FALSE" | b"false" | b"False" => Some(false),
        _ => None,
    }
}

/// Go's `strconv.ParseUint(s, 10, bits)`.
pub fn parse_uint(s: &[u8], bits: u32) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v: u64 = 0;
    for &c in s {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
    }
    if bits < 64 && v >> bits != 0 {
        return None;
    }
    Some(v)
}

/// Go's `strconv.ParseInt(s, 10, bits)`.
pub fn parse_int(s: &[u8], bits: u32) -> Option<i64> {
    let (neg, digits) = match s.first() {
        Some(b'+') => (false, &s[1..]),
        Some(b'-') => (true, &s[1..]),
        _ => (false, s),
    };
    let un = parse_uint(digits, 64)?;
    let cutoff = 1u64 << (bits - 1);
    if !neg && un >= cutoff || neg && un > cutoff {
        return None;
    }
    Some(if neg {
        (un as i64).wrapping_neg()
    } else {
        un as i64
    })
}

/// Go's `strconv.ParseFloat(s, 64)` (and `byteconv.ParseFloat64`): the
/// value, or `None` for a syntax error or a value out of the range of a
/// float64.
pub fn parse_float(b: &[u8]) -> Option<f64> {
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
    if v.is_infinite() {
        // Go's range error.
        return None;
    }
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

/// Go's `netip.ParseAddr` (and `byteconv.ParseIP`).  A zone (which Go
/// allows after an IPv6 address) isn't encoded, so it's dropped.
pub fn parse_ip(b: &[u8]) -> Option<IpAddr> {
    let mut s = std::str::from_utf8(b).ok()?;
    // Go's ParseAddr decides IPv4 or IPv6 by the first '.' or ':'; only
    // IPv6 may have a zone.
    if let Some(k) = s.find('%') {
        let first = s.find(['.', ':'])?;
        if s.as_bytes()[first] != b':' || first > k || k + 1 == s.len() {
            return None;
        }
        s = &s[..k];
    }
    match superdb::sup::parse_primitive("ip", s) {
        Ok(Value::Ip(ip)) => Some(ip),
        _ => None,
    }
}

/// Go's `netip.ParsePrefix`, masked as Go encodes a network.
pub fn parse_prefix(b: &[u8]) -> Option<Prefix> {
    let s = std::str::from_utf8(b).ok()?;
    match superdb::sup::parse_primitive("net", s) {
        Ok(Value::Net(ip, bits)) => Some((ip, bits)),
        _ => None,
    }
}

/// Go's `uuid.Parse`: the 36-character form, possibly in braces or after
/// `urn:uuid:`, or 32 hexadecimal digits.
pub fn parse_uuid(b: &[u8]) -> Option<[u8; 16]> {
    let mut out = [0u8; 16];
    let b = match b.len() {
        45 => b.strip_prefix(b"urn:uuid:")?,
        38 => b.strip_prefix(b"{")?.strip_suffix(b"}")?,
        32 => {
            for (k, pair) in b.chunks(2).enumerate() {
                out[k] = hex_byte(pair)?;
            }
            return Some(out);
        }
        _ => b,
    };
    if b.len() != 36 || b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' {
        return None;
    }
    let mut k = 0;
    for r in [0..8, 9..13, 14..18, 19..23, 24..36] {
        for pair in b[r].chunks(2) {
            out[k] = hex_byte(pair)?;
            k += 1;
        }
    }
    Some(out)
}

fn hex_byte(pair: &[u8]) -> Option<u8> {
    let hi = (pair[0] as char).to_digit(16)?;
    let lo = (pair[1] as char).to_digit(16)?;
    Some((hi << 4 | lo) as u8)
}

/// Go's `uuid.UUID.String`.
pub fn format_uuid(u: &[u8; 16]) -> String {
    let mut s = String::with_capacity(36);
    for (k, b) in u.iter().enumerate() {
        if matches!(k, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Go's `strconv.AppendFloat(v, 'g', -1, bits)` where `bits` is 32 if
/// `single` and 64 otherwise.
pub fn format_float(v: f64, single: bool) -> String {
    superdb::sup::format_float_g(v, single)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats() {
        for (s, want) in [
            ("1.5", Some(1.5)),
            ("-6.9e20", Some(-6.9e20)),
            ("1_000.5", Some(1000.5)),
            ("1__0", None),
            ("_1", None),
            ("1_", None),
            ("1e1_0", Some(1e10)),
            (".5", Some(0.5)),
            ("1.", Some(1.0)),
            ("+.5e-1", Some(0.05)),
            ("1e", None),
            ("", None),
            ("e5", None),
            ("1e309", None),
            ("1e-400", Some(0.0)),
            ("inf", Some(f64::INFINITY)),
            ("-Infinity", Some(f64::NEG_INFINITY)),
            ("infin", None),
            ("-nan", None),
            ("0x1p3", Some(8.0)),
            ("0x1.8p1", Some(3.0)),
            ("0X_1p-2", Some(0.25)),
            ("0x1", None),
            ("0x1p1024", None),
            ("0x1p-1074", Some(f64::from_bits(1))),
            ("0x1p-1075", Some(0.0)),
            ("0x1.8p-1075", Some(f64::from_bits(1))),
            ("0x1fffffffffffffp0", Some(9007199254740991.0)),
            ("0x20000000000001p0", Some(9007199254740992.0)),
            ("0x20000000000003p0", Some(9007199254740996.0)),
            ("0x200000000000000010p0", Some(590295810358705651712.0)),
            ("1 ", None),
        ] {
            assert_eq!(parse_float(s.as_bytes()), want, "{s}");
        }
        assert!(parse_float(b"NaN").unwrap().is_nan());
    }

    #[test]
    fn ints() {
        assert_eq!(parse_int(b"-128", 8), Some(-128));
        assert_eq!(parse_int(b"128", 8), None);
        assert_eq!(parse_int(b"+12", 64), Some(12));
        assert_eq!(parse_int(b"-9223372036854775808", 64), Some(i64::MIN));
        assert_eq!(parse_int(b"9223372036854775808", 64), None);
        assert_eq!(parse_int(b"", 64), None);
        assert_eq!(parse_int(b"-", 64), None);
        assert_eq!(parse_int(b"1_0", 64), None);
        assert_eq!(parse_uint(b"+1", 64), None);
        assert_eq!(parse_uint(b"255", 8), Some(255));
        assert_eq!(parse_uint(b"256", 8), None);
        assert_eq!(parse_uint(b"18446744073709551616", 64), None);
    }

    #[test]
    fn uuids() {
        let u = parse_uuid(b"123e4567-e89b-12d3-a456-426614174000").unwrap();
        assert_eq!(format_uuid(&u), "123e4567-e89b-12d3-a456-426614174000");
        assert_eq!(
            parse_uuid(b"{123E4567-E89B-12D3-A456-426614174000}"),
            Some(u)
        );
        assert_eq!(
            parse_uuid(b"urn:uuid:123e4567-e89b-12d3-a456-426614174000"),
            Some(u)
        );
        assert_eq!(parse_uuid(b"123e4567e89b12d3a456426614174000"), Some(u));
        assert_eq!(parse_uuid(b"{123e4567-e89b-12d3-a456-426614174000"), None);
        assert_eq!(parse_uuid(b"123e4567-e89b-12d3-a456-42661417400g"), None);
    }

    #[test]
    fn ips() {
        assert_eq!(parse_ip(b"fe80::1%eth0"), "fe80::1".parse().ok());
        assert_eq!(parse_ip(b"fe80::1%"), None);
        assert_eq!(parse_ip(b"1.2.3.4%x"), None);
        assert_eq!(parse_ip(b"01.2.3.4"), None);
    }
}
