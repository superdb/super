//! Parsing and formatting of the primitive values that the casts convert
//! from and to strings.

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

/// Parses decimal digits as an unsigned integer of `bits` bits.
pub fn parse_uint(b: &[u8], bits: u32) -> Option<u64> {
    if b.first() == Some(&b'+') {
        return None;
    }
    let v: u64 = std::str::from_utf8(b).ok()?.parse().ok()?;
    (v <= u64::MAX >> (64 - bits)).then_some(v)
}

/// Parses decimal digits, possibly after a sign, as a signed integer of
/// `bits` bits.
pub fn parse_int(b: &[u8], bits: u32) -> Option<i64> {
    let v: i64 = std::str::from_utf8(b).ok()?.parse().ok()?;
    let unused = 64 - bits;
    (v << unused >> unused == v).then_some(v)
}

/// Parses a decimal float, infinity or NaN as a float64.  A number out of
/// the range of a float64, which `str::parse` makes an infinity, is `None`.
pub fn parse_float(b: &[u8]) -> Option<f64> {
    let s = std::str::from_utf8(b).ok()?;
    let v: f64 = s.parse().ok()?;
    let out_of_range = v.is_infinite() && s.bytes().any(|c| c.is_ascii_digit());
    (!out_of_range).then_some(v)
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
            ("1_000.5", None),
            ("0x1p3", None),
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
            ("-1e309", None),
            ("1 ", None),
        ] {
            assert_eq!(parse_float(s.as_bytes()), want, "{s}");
        }
        for s in ["NaN", "nan", "-nan"] {
            assert!(parse_float(s.as_bytes()).unwrap().is_nan(), "{s}");
        }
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
    fn ips() {
        assert_eq!(parse_ip(b"fe80::1%eth0"), "fe80::1".parse().ok());
        assert_eq!(parse_ip(b"fe80::1%"), None);
        assert_eq!(parse_ip(b"1.2.3.4%x"), None);
        assert_eq!(parse_ip(b"01.2.3.4"), None);
    }
}
