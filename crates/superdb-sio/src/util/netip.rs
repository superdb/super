//! Go's `netip.ParseAddr` and `netip.ParsePrefix`, with Go's error
//! messages.  An IPv6 zone (`fe80::1%eth0`) is parsed and dropped, as
//! Go's `super.AppendIP` drops it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use super::go_quote;
use crate::Error;

fn addr_error(input: &str, msg: &str, at: &str) -> Error {
    let mut s = format!("ParseAddr({}): {msg}", go_quote(input.as_bytes()));
    if !at.is_empty() {
        s.push_str(&format!(" (at {})", go_quote(at.as_bytes())));
    }
    Error::new(s)
}

/// An address and whether it had a zone.
struct Addr {
    ip: IpAddr,
    zone: bool,
}

/// Go's `netip.ParseAddr`.
pub fn parse_addr(s: &str) -> Result<IpAddr, Error> {
    parse(s).map(|a| a.ip)
}

fn parse(s: &str) -> Result<Addr, Error> {
    for c in s.bytes() {
        match c {
            b'.' => {
                return parse_ipv4(s).map(|ip| Addr {
                    ip: IpAddr::V4(ip),
                    zone: false,
                });
            }
            b':' => return parse_ipv6(s),
            b'%' => return Err(addr_error(s, "missing IPv6 address", "")),
            _ => {}
        }
    }
    Err(addr_error(s, "unable to parse IP", ""))
}

/// Go's `parseIPv4Fields` on `input[off..end]`.  Errors name all of
/// `input`.
fn parse_ipv4_fields(input: &str, off: usize, end: usize) -> Result<[u8; 4], Error> {
    let s = &input.as_bytes()[off..end];
    let mut fields = [0u8; 4];
    let (mut val, mut pos, mut dig_len) = (0u32, 0usize, 0);
    for i in 0..s.len() {
        let c = s[i];
        if c.is_ascii_digit() {
            if dig_len == 1 && val == 0 {
                return Err(addr_error(
                    input,
                    "IPv4 field has octet with leading zero",
                    "",
                ));
            }
            val = val * 10 + u32::from(c - b'0');
            dig_len += 1;
            if val > 255 {
                return Err(addr_error(input, "IPv4 field has value >255", ""));
            }
        } else if c == b'.' {
            if i == 0 || i == s.len() - 1 || s[i - 1] == b'.' {
                return Err(addr_error(
                    input,
                    "IPv4 field must have at least one digit",
                    &input[off + i..end],
                ));
            }
            if pos == 3 {
                return Err(addr_error(input, "IPv4 address too long", ""));
            }
            fields[pos] = val as u8;
            pos += 1;
            val = 0;
            dig_len = 0;
        } else {
            return Err(addr_error(
                input,
                "unexpected character",
                &String::from_utf8_lossy(&s[i..]),
            ));
        }
    }
    if pos < 3 {
        return Err(addr_error(input, "IPv4 address too short", ""));
    }
    fields[3] = val as u8;
    Ok(fields)
}

fn parse_ipv4(s: &str) -> Result<Ipv4Addr, Error> {
    parse_ipv4_fields(s, 0, s.len()).map(Ipv4Addr::from)
}

/// Go's `parseIPv6`.
fn parse_ipv6(input: &str) -> Result<Addr, Error> {
    let mut s = input.as_bytes();
    let mut zone: &[u8] = b"";
    if let Some(i) = s.iter().position(|&c| c == b'%') {
        (s, zone) = (&s[..i], &s[i + 1..]);
        if zone.is_empty() {
            return Err(addr_error(input, "zone must be a non-empty string", ""));
        }
    }
    let has_zone = !zone.is_empty();
    // The rest of input from s on (for "at" in errors).
    let at = |s: &[u8]| String::from_utf8_lossy(s).into_owned();
    let mut ip = [0u8; 16];
    let mut ellipsis: Option<usize> = None;
    if s.len() >= 2 && s[0] == b':' && s[1] == b':' {
        ellipsis = Some(0);
        s = &s[2..];
        if s.is_empty() {
            return Ok(Addr {
                ip: IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                zone: has_zone,
            });
        }
    }
    let mut i = 0;
    while i < 16 {
        let mut off = 0;
        let mut acc: u32 = 0;
        while off < s.len() {
            let c = s[off];
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => break,
            };
            acc = (acc << 4) + u32::from(d);
            if off > 3 {
                return Err(addr_error(
                    input,
                    "each group must have 4 or less digits",
                    &at(s),
                ));
            }
            if acc > 0xffff {
                return Err(addr_error(input, "IPv6 field has value >=2^16", &at(s)));
            }
            off += 1;
        }
        if off == 0 {
            return Err(addr_error(
                input,
                "each colon-separated field must have at least one digit",
                &at(s),
            ));
        }
        if off < s.len() && s[off] == b'.' {
            if ellipsis.is_none() && i != 12 {
                return Err(addr_error(
                    input,
                    "embedded IPv4 address must replace the final 2 fields of the address",
                    &at(s),
                ));
            }
            if i + 4 > 16 {
                return Err(addr_error(
                    input,
                    "too many hex fields to fit an embedded IPv4 at the end of the address",
                    &at(s),
                ));
            }
            let mut end = input.len();
            if has_zone {
                end -= zone.len() + 1;
            }
            let f = parse_ipv4_fields(input, end - s.len(), end)?;
            ip[i..i + 4].copy_from_slice(&f);
            s = b"";
            i += 4;
            break;
        }
        ip[i] = (acc >> 8) as u8;
        ip[i + 1] = acc as u8;
        i += 2;
        s = &s[off..];
        if s.is_empty() {
            break;
        }
        if s[0] != b':' {
            return Err(addr_error(
                input,
                "unexpected character, want colon",
                &at(s),
            ));
        } else if s.len() == 1 {
            return Err(addr_error(
                input,
                "colon must be followed by more characters",
                &at(s),
            ));
        }
        s = &s[1..];
        if s[0] == b':' {
            if ellipsis.is_some() {
                return Err(addr_error(input, "multiple :: in address", &at(s)));
            }
            ellipsis = Some(i);
            s = &s[1..];
            if s.is_empty() {
                break;
            }
        }
    }
    if !s.is_empty() {
        return Err(addr_error(input, "trailing garbage after address", &at(s)));
    }
    if i < 16 {
        let Some(e) = ellipsis else {
            return Err(addr_error(input, "address string too short", ""));
        };
        let n = 16 - i;
        for j in (e..i).rev() {
            ip[j + n] = ip[j];
        }
        ip[e..e + n].fill(0);
    } else if ellipsis.is_some() {
        return Err(addr_error(
            input,
            "the :: must expand to at least one field of zeros",
            "",
        ));
    }
    Ok(Addr {
        ip: IpAddr::V6(Ipv6Addr::from(ip)),
        zone: has_zone,
    })
}

/// Go's `netip.ParsePrefix`, masked (as Go's `super.AppendNet` masks
/// it): the network's address and its prefix length.
pub fn parse_prefix(s: &str) -> Result<(IpAddr, u8), Error> {
    let err = |msg: &str| {
        Error::new(format!(
            "netip.ParsePrefix({}): {msg}",
            go_quote(s.as_bytes())
        ))
    };
    let Some(i) = s.rfind('/') else {
        return Err(err("no '/'"));
    };
    let addr = parse(&s[..i]).map_err(|e| err(&e.to_string()))?;
    if addr.ip.is_ipv6() && addr.zone {
        return Err(err("IPv6 zones cannot be present in a prefix"));
    }
    let bits_str = &s[i + 1..];
    let bad_bits = || {
        err(&format!(
            "bad bits after slash: {}",
            go_quote(bits_str.as_bytes())
        ))
    };
    let b = bits_str.as_bytes();
    if b.len() > 1 && !(b'1'..=b'9').contains(&b[0]) {
        return Err(bad_bits());
    }
    // Go's strconv.Atoi, which allows a sign (only "+0", "-0" and the
    // like get past the check above with one, as one character).
    let bits: i64 = match b {
        [] => return Err(bad_bits()),
        _ => {
            let (neg, digits) = match b[0] {
                b'+' => (false, &b[1..]),
                b'-' => (true, &b[1..]),
                _ => (false, b),
            };
            if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) || digits.len() > 18 {
                return Err(bad_bits());
            }
            let v: i64 = std::str::from_utf8(digits).unwrap().parse().unwrap();
            if neg { -v } else { v }
        }
    };
    let max_bits = if addr.ip.is_ipv6() { 128 } else { 32 };
    if !(0..=max_bits).contains(&bits) {
        return Err(err("prefix length out of range"));
    }
    Ok((mask(addr.ip, bits as u8), bits as u8))
}

/// Returns `ip` with the bits after the first `bits` cleared.
pub fn mask(ip: IpAddr, bits: u8) -> IpAddr {
    match ip {
        IpAddr::V4(a) => {
            let m = if bits == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(bits))
            };
            IpAddr::V4(Ipv4Addr::from(u32::from(a) & m))
        }
        IpAddr::V6(a) => {
            let m = if bits == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(bits))
            };
            IpAddr::V6(Ipv6Addr::from(u128::from(a) & m))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addrs() {
        assert_eq!(parse_addr("10.1.2.3").unwrap().to_string(), "10.1.2.3");
        assert_eq!(parse_addr("fe80::1%eth0").unwrap().to_string(), "fe80::1");
        assert_eq!(
            parse_addr("::ffff:1.2.3.4").unwrap().to_string(),
            "::ffff:1.2.3.4"
        );
        assert_eq!(
            parse_addr("1.2.3").unwrap_err().to_string(),
            r#"ParseAddr("1.2.3"): IPv4 address too short"#
        );
        assert_eq!(
            parse_addr("1.2..3").unwrap_err().to_string(),
            r#"ParseAddr("1.2..3"): IPv4 field must have at least one digit (at ".3")"#
        );
        assert_eq!(
            parse_addr("x").unwrap_err().to_string(),
            r#"ParseAddr("x"): unable to parse IP"#
        );
        assert_eq!(
            parse_addr("1::2::3").unwrap_err().to_string(),
            r#"ParseAddr("1::2::3"): multiple :: in address (at ":3")"#
        );
    }

    #[test]
    fn prefixes() {
        assert_eq!(
            parse_prefix("10.1.2.3/8").unwrap(),
            ("10.0.0.0".parse().unwrap(), 8)
        );
        assert_eq!(
            parse_prefix("10.0.0.0/33").unwrap_err().to_string(),
            r#"netip.ParsePrefix("10.0.0.0/33"): prefix length out of range"#
        );
        assert_eq!(
            parse_prefix("10.0.0.0/08").unwrap_err().to_string(),
            r#"netip.ParsePrefix("10.0.0.0/08"): bad bits after slash: "08""#
        );
        assert_eq!(
            parse_prefix("10.0.0.0").unwrap_err().to_string(),
            r#"netip.ParsePrefix("10.0.0.0"): no '/'"#
        );
    }
}
