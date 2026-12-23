//! Parsing and formatting of SUP's primitive literals as Go's standard
//! library does: `strconv`'s integers and floats, `time.Parse` with
//! `time.RFC3339Nano`, `nano.ParseDuration` and `nano.Duration.String`,
//! `netip.ParseAddr` and `netip.ParsePrefix`, and `uuid.Parse`.
//!
//! Go source: `sup/parservalues.go` (`matchPrimitive`), `sup/builder.go`
//! (`BuildPrimitive`), and `pkg/nano`.

use std::net::IpAddr;

use super::lexer::{msg, LexResult};

/// Go's classification of a primitive literal in `matchPrimitive`: the name
/// of its type, or `None` if it isn't one.  A `0x` literal with an odd
/// number of digits is an error.
pub(crate) fn classify(s: &str) -> LexResult<Option<&'static str>> {
    Ok(Some(if s == "true" || s == "false" {
        "bool"
    } else if s == "null" {
        "null"
    } else if s == "missing" {
        "missing"
    } else if s == "none" {
        "none"
    } else if s.len() == 36 && parse_uuid(s.as_bytes()).is_some() {
        "uuid"
    } else if parse_int(s).is_some() {
        "int64"
    } else if parse_uint(s).is_some() {
        "uint64"
    } else if parse_float(s, 64).is_some() {
        "float64"
    } else if parse_time(s).is_some() {
        "timestamp"
    } else if parse_duration(s).is_some() {
        "duration"
    } else if parse_prefix(s).is_some() {
        "net"
    } else if parse_addr(s).is_some() {
        "ip"
    } else if let Some(hex) = s.strip_prefix("0x") {
        if hex.len() % 2 != 0 {
            return msg("encoding/hex: odd length hex string");
        }
        "bytes"
    } else {
        return Ok(None);
    }))
}

/// Go's `strconv.ParseInt(s, 10, 64)`.
pub(crate) fn parse_int(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Go's `strconv.ParseUint(s, 10, 64)`.
pub(crate) fn parse_uint(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Go's `strconv.ParseFloat(s, bits)` for the decimal syntax the lexer
/// passes it (its hexadecimal syntax needs a `p`, which the lexer doesn't
/// allow): an overflow is an error.
pub(crate) fn parse_float(s: &str, bits: u32) -> Option<f64> {
    let body = s.strip_prefix(['+', '-']).unwrap_or(s);
    let lower = body.to_ascii_lowercase();
    if lower == "inf" || lower == "infinity" {
        return Some(if s.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    if lower == "nan" {
        // Go's math.NaN().
        return Some(f64::from_bits(0x7ff8_0000_0000_0001));
    }
    // Go's decimal syntax: digits with at most one period and at least one
    // digit, and an optional exponent with at least one digit.
    let (mant, exp) = match body.find(['e', 'E']) {
        Some(k) => (&body[..k], Some(&body[k + 1..])),
        None => (body, None),
    };
    let ndigits = mant.bytes().filter(u8::is_ascii_digit).count();
    let nperiods = mant.bytes().filter(|&b| b == b'.').count();
    if ndigits == 0 || nperiods > 1 || ndigits + nperiods != mant.len() {
        return None;
    }
    if let Some(exp) = exp {
        let e = exp.strip_prefix(['+', '-']).unwrap_or(exp);
        if e.is_empty() || !e.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let v = if bits == 32 {
        f64::from(s.parse::<f32>().ok()?)
    } else {
        s.parse::<f64>().ok()?
    };
    if v.is_infinite() {
        return None;
    }
    Some(v)
}

/// Go's `time.Parse(time.RFC3339Nano, s)`: nanoseconds since the Unix
/// epoch, exactly (Go's `Time.UnixNano` wraps outside the years 1678 to
/// 2262; see port/DIVERGENCES.md).
pub(crate) fn parse_time(s: &str) -> Option<i128> {
    let b = s.as_bytes();
    let mut v = b;
    // getnum: one or two digits, or exactly two if fixed.
    fn getnum(v: &[u8], fixed: bool) -> Option<(i64, &[u8])> {
        let d = |k: usize| {
            v.get(k)
                .filter(|c| c.is_ascii_digit())
                .map(|c| i64::from(c - b'0'))
        };
        let d0 = d(0)?;
        match d(1) {
            Some(d1) => Some((d0 * 10 + d1, &v[2..])),
            None if fixed => None,
            None => Some((d0, &v[1..])),
        }
    }
    fn lit(v: &[u8], c: u8) -> Option<&[u8]> {
        (v.first() == Some(&c)).then(|| &v[1..])
    }
    // 2006
    if v.len() < 4 || !v[..4].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let year = std::str::from_utf8(&v[..4]).ok()?.parse::<i64>().ok()?;
    v = lit(&v[4..], b'-')?;
    // 01
    let (month, rest) = getnum(v, true)?;
    if !(1..=12).contains(&month) {
        return None;
    }
    v = lit(rest, b'-')?;
    // 02
    let (day, rest) = getnum(v, true)?;
    v = lit(rest, b'T')?;
    // 15
    let (hour, rest) = getnum(v, false)?;
    if hour >= 24 {
        return None;
    }
    v = lit(rest, b':')?;
    // 04
    let (min, rest) = getnum(v, true)?;
    if min >= 60 {
        return None;
    }
    v = lit(rest, b':')?;
    // 05
    let (sec, rest) = getnum(v, true)?;
    if sec >= 60 {
        return None;
    }
    v = rest;
    // .999999999
    let mut nsec = 0;
    if v.len() >= 2 && v[0] == b'.' && v[1].is_ascii_digit() {
        let n = 1 + v[1..].iter().take_while(|c| c.is_ascii_digit()).count();
        let digits = &v[1..n.min(10)];
        nsec = std::str::from_utf8(digits).ok()?.parse::<i64>().ok()?;
        for _ in digits.len()..9 {
            nsec *= 10;
        }
        v = &v[n..];
    }
    // Z07:00
    let mut offset = 0;
    if v.first() == Some(&b'Z') {
        v = &v[1..];
    } else {
        if v.len() < 6 || v[3] != b':' {
            return None;
        }
        let (hr, _) = getnum(&v[1..3], true)?;
        let (mm, _) = getnum(&v[4..6], true)?;
        if hr > 24 || mm > 60 {
            return None;
        }
        offset = (hr * 60 + mm) * 60;
        match v[0] {
            b'+' => {}
            b'-' => offset = -offset,
            _ => return None,
        }
        v = &v[6..];
    }
    if !v.is_empty() {
        return None;
    }
    if day < 1 || day > days_in(month, year) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let unix = days * 86_400 + hour * 3600 + min * 60 + sec - offset;
    Some(i128::from(unix) * 1_000_000_000 + i128::from(nsec))
}

fn days_in(month: i64, year: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

const UNITS: [(&str, i64); 9] = [
    ("ns", 1),
    ("us", 1_000),
    ("ms", 1_000_000),
    ("s", 1_000_000_000),
    ("m", 60_000_000_000),
    ("h", 3_600_000_000_000),
    ("d", 86_400_000_000_000),
    ("w", 7 * 86_400_000_000_000),
    ("y", 365 * 86_400_000_000_000),
];

/// Go's `nano.ParseDuration`, but exact: nanoseconds as an `i128`, which
/// may be out of the range of a duration (Go's arithmetic wraps on
/// overflow; see port/DIVERGENCES.md).  The number of each unit is an
/// int64, as Go parses it.  A sum past the range of an `i128` is
/// `i128::MAX` (or `-i128::MAX`), which is out of range too.
pub(crate) fn parse_duration(s: &str) -> Option<i128> {
    let (negative, s) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    if s.is_empty() || !duration_syntax(s.as_bytes()) {
        return None;
    }
    // Go's parseRE, ([.0-9]+)(ns|us|ms|s|m|h|d|w|y), finds the parts
    // leftmost-first, so a two-letter unit wins.
    let b = s.as_bytes();
    let mut k = 0;
    // Each term is less than 2^127 / 2^9, so it can't overflow, but the
    // sum of many can.
    let mut d: i128 = 0;
    let add = |d: i128, n: i128| d.checked_add(n).unwrap_or(i128::MAX);
    while k < b.len() {
        let n = b[k..]
            .iter()
            .take_while(|&&c| c == b'.' || c.is_ascii_digit())
            .count();
        let num = &s[k..k + n];
        k += n;
        let (unit_name, unit) = UNITS
            .iter()
            .copied()
            .find(|(name, _)| s[k..].starts_with(name))?;
        let mut unit = i128::from(unit);
        k += unit_name.len();
        if let Some(val) = parse_int(num).filter(|_| !num.starts_with('+')) {
            d = add(d, i128::from(val) * unit);
            continue;
        }
        let parts: Vec<&str> = num.split('.').collect();
        if parts.len() != 2 {
            return None;
        }
        if !parts[0].is_empty() {
            let whole = parse_int(parts[0])?;
            d = add(d, i128::from(whole) * unit);
        }
        let frac = parts[1].trim_end_matches('0');
        let mut extra: i128 = 0;
        for digit in frac.bytes() {
            extra += i128::from(digit - b'0') * unit;
            unit /= 10;
        }
        d = add(d, (extra + 5) / 10);
    }
    Some(if negative { -d } else { d })
}

/// Go's `^([.0-9]+(ns|us|ms|s|m|h|d|w|y))+$`.
fn duration_syntax(b: &[u8]) -> bool {
    // reach[k]: a match of the parts so far ends at k.
    let mut reach = vec![false; b.len() + 1];
    reach[0] = true;
    for k in 0..b.len() {
        if !reach[k] {
            continue;
        }
        let n = b[k..]
            .iter()
            .take_while(|&&c| c == b'.' || c.is_ascii_digit())
            .count();
        if n == 0 {
            continue;
        }
        for (unit, _) in UNITS {
            if b[k + n..].starts_with(unit.as_bytes()) {
                reach[k + n + unit.len()] = true;
            }
        }
    }
    reach[b.len()]
}

/// Go's `nano.Duration.String`.
pub(crate) fn format_duration(d: i64) -> String {
    if d == i64::MIN {
        return "-292y171d23h47m16.854775808s".into();
    }
    if d == 0 {
        return "0s".into();
    }
    let mut b = String::new();
    let mut ns = d;
    if ns < 0 {
        ns = -ns;
        b.push('-');
    }
    for (name, size) in [
        ("y", 365 * 86_400_000_000_000),
        ("d", 86_400_000_000_000),
        ("h", 3_600_000_000_000),
        ("m", 60_000_000_000),
    ] {
        if ns >= size {
            let n = ns / size;
            ns -= n * size;
            if n > 0 {
                b.push_str(&n.to_string());
                b.push_str(name);
            }
            if ns == 0 {
                return b;
            }
        }
    }
    let fixed = |b: &mut String, mut ns: i64, mut scale: i64| {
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
    };
    if ns % 1_000_000_000 == 0 {
        b.push_str(&(ns / 1_000_000_000).to_string());
        b.push('s');
    } else if ns > 1_000_000_000 {
        fixed(&mut b, ns, 1_000_000_000);
        b.push('s');
    } else if ns % 1_000_000 == 0 {
        b.push_str(&(ns / 1_000_000).to_string());
        b.push_str("ms");
    } else if ns > 1_000_000 {
        fixed(&mut b, ns, 1_000_000);
        b.push_str("ms");
    } else if ns % 1_000 == 0 {
        b.push_str(&(ns / 1_000).to_string());
        b.push_str("us");
    } else if ns > 1_000 {
        fixed(&mut b, ns, 1_000);
        b.push_str("us");
    } else {
        b.push_str(&ns.to_string());
        b.push_str("ns");
    }
    b
}

/// Go's `netip.ParseAddr` for the addresses the lexer passes it (which
/// have no zone, since the lexer doesn't allow `%`).
pub(crate) fn parse_addr(s: &str) -> Option<IpAddr> {
    if s.contains(':') {
        // Go and Rust accept the same IPv6 syntax, including an embedded
        // IPv4 address (which Rust checks for leading zeros as Go does).
        return s.parse::<std::net::Ipv6Addr>().ok().map(IpAddr::V6);
    }
    parse_ip4(s).map(IpAddr::V4)
}

/// Go's `parseIPv4`: four decimal fields without leading zeros.
fn parse_ip4(s: &str) -> Option<std::net::Ipv4Addr> {
    let fields: Vec<&str> = s.split('.').collect();
    if fields.len() != 4 {
        return None;
    }
    let mut out = [0u8; 4];
    for (k, f) in fields.iter().enumerate() {
        if f.is_empty() || f.len() > 3 || !f.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if f.len() > 1 && f.starts_with('0') {
            return None;
        }
        out[k] = f.parse().ok()?;
    }
    Some(out.into())
}

/// Go's `netip.ParsePrefix`, masked as Go's builder does (`Prefix.Masked`):
/// the network's address and prefix length.
pub(crate) fn parse_prefix(s: &str) -> Option<(IpAddr, u8)> {
    let (addr, bits) = s.rsplit_once('/')?;
    let ip = parse_addr(addr)?;
    // Go rejects a sign and leading zeros.
    if bits.is_empty()
        || !bits.bytes().all(|b| b.is_ascii_digit())
        || (bits.len() > 1 && bits.starts_with('0'))
    {
        return None;
    }
    let bits: u32 = bits.parse().ok()?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    if bits > max {
        return None;
    }
    Some((mask(ip, bits), bits as u8))
}

fn mask(ip: IpAddr, bits: u32) -> IpAddr {
    match ip {
        IpAddr::V4(a) => {
            let m = if bits == 0 {
                0
            } else {
                u32::MAX << (32 - bits)
            };
            IpAddr::V4((u32::from(a) & m).into())
        }
        IpAddr::V6(a) => {
            let m = if bits == 0 {
                0
            } else {
                u128::MAX << (128 - bits)
            };
            IpAddr::V6((u128::from(a) & m).into())
        }
    }
}

/// Go's `uuid.Parse` for a UUID in its 36-character form (the only form
/// the lexer passes it).
pub(crate) fn parse_uuid(s: &[u8]) -> Option<[u8; 16]> {
    if s.len() != 36 || s[8] != b'-' || s[13] != b'-' || s[18] != b'-' || s[23] != b'-' {
        return None;
    }
    let mut out = [0u8; 16];
    let mut k = 0;
    for (i, chunk) in [0..8, 9..13, 14..18, 19..23, 24..36]
        .into_iter()
        .enumerate()
    {
        let _ = i;
        let hex = &s[chunk];
        for pair in hex.chunks(2) {
            out[k] = hex_byte(pair[0], pair[1])?;
            k += 1;
        }
    }
    Some(out)
}

fn hex_byte(hi: u8, lo: u8) -> Option<u8> {
    let (h, l) = (super::lexer::unhex(hi), super::lexer::unhex(lo));
    if h > 15 || l > 15 {
        return None;
    }
    Some(h << 4 | l)
}

/// Go's `hex.DecodeString`.
pub(crate) fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 2);
    for pair in b.chunks(2) {
        if pair.len() < 2 {
            if super::lexer::unhex(pair[0]) > 15 {
                return Err(format!(
                    "encoding/hex: invalid byte: {}",
                    go_quote_rune(pair[0] as char)
                ));
            }
            return Err("encoding/hex: odd length hex string".into());
        }
        match hex_byte(pair[0], pair[1]) {
            Some(v) => out.push(v),
            None => {
                let bad = if super::lexer::unhex(pair[0]) > 15 {
                    pair[0]
                } else {
                    pair[1]
                };
                return Err(format!(
                    "encoding/hex: invalid byte: {}",
                    go_quote_rune(bad as char)
                ));
            }
        }
    }
    Ok(out)
}

/// Go's `%#U` of a byte, as `hex.InvalidByteError` formats it.
fn go_quote_rune(c: char) -> String {
    format!("U+{:04X} {}", c as u32, go_quote_char(c))
}

fn go_quote_char(c: char) -> String {
    let mut s = String::from("'");
    push_escaped(&mut s, c, '\'');
    s.push('\'');
    s
}

/// Go's `strconv.Quote` (`%q`), escaping control characters as Go does.
/// (Go also escapes runes that aren't printable by its tables; this
/// escapes only control characters.)
pub(crate) fn go_quote(v: &str) -> String {
    let mut s = String::from("\"");
    for c in v.chars() {
        push_escaped(&mut s, c, '"');
    }
    s.push('"');
    s
}

fn push_escaped(s: &mut String, c: char, quote: char) {
    match c {
        '\u{7}' => s.push_str("\\a"),
        '\u{8}' => s.push_str("\\b"),
        '\u{c}' => s.push_str("\\f"),
        '\n' => s.push_str("\\n"),
        '\r' => s.push_str("\\r"),
        '\t' => s.push_str("\\t"),
        '\u{b}' => s.push_str("\\v"),
        '\\' => s.push_str("\\\\"),
        c if c == quote => {
            s.push('\\');
            s.push(c);
        }
        c if (c as u32) < 0x20 || c == '\u{7f}' => s.push_str(&format!("\\x{:02x}", c as u32)),
        c if c.is_control() => {
            if (c as u32) < 0x10000 {
                s.push_str(&format!("\\u{:04x}", c as u32));
            } else {
                s.push_str(&format!("\\U{:08x}", c as u32));
            }
        }
        c => s.push(c),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_format_as_go() {
        let cases = [
            (0, "0s"),
            (1, "1ns"),
            (1_500, "1.5us"),
            (300_000_000_000, "5m"),
            (3_600_000_000_000, "1h"),
            (3_723_000_000_000, "1h2m3s"),
            (90_500_000_000, "1m30.5s"),
            (-2_000_000, "-2ms"),
            (7 * 86_400_000_000_000, "7d"),
            (9 * 365 * 86_400_000_000_000, "9y"),
            (3_600_000_000_000 + 30_000_000_000, "1h30s"),
            (i64::MIN, "-292y171d23h47m16.854775808s"),
            (i64::MAX, "292y171d23h47m16.854775807s"),
        ];
        for (d, want) in cases {
            assert_eq!(format_duration(d), want, "{d}");
            assert_eq!(parse_duration(want), Some(i128::from(d)), "{want}");
        }
    }

    #[test]
    fn durations_parse_as_go() {
        assert_eq!(parse_duration("1.5s"), Some(1_500_000_000));
        assert_eq!(parse_duration(".5s"), Some(500_000_000));
        assert_eq!(parse_duration("1ms"), Some(1_000_000));
        assert_eq!(parse_duration("2w"), Some(14 * 86_400_000_000_000));
        assert_eq!(parse_duration("1h-5m"), None);
        assert_eq!(parse_duration("1.2.3s"), None);
        assert_eq!(parse_duration("5"), None);
        // Exact past the range of a duration, where Go wraps.
        assert_eq!(
            parse_duration("2562048h"),
            Some(2_562_048 * 3_600_000_000_000)
        );
        assert_eq!(
            parse_duration("-2562048h"),
            Some(-2_562_048 * 3_600_000_000_000)
        );
        assert_eq!(
            parse_duration("9223372036854775807ns1ns"),
            Some(i128::from(i64::MAX) + 1)
        );
    }

    #[test]
    fn times_parse_as_go() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_time("2024-03-01T12:34:56.789Z"),
            Some(1_709_296_496_789_000_000)
        );
        assert_eq!(parse_time("1970-01-01T01:00:00+01:00"), Some(0));
        assert_eq!(parse_time("1970-01-01T1:00:00+01:00"), Some(0));
        assert_eq!(parse_time("2023-02-29T00:00:00Z"), None);
        assert_eq!(parse_time("2023-02-28T24:00:00Z"), None);
        // Exact outside the range of a timestamp, where Go wraps.
        assert_eq!(
            parse_time("2262-04-11T23:47:16.854775808Z"),
            Some(i128::from(i64::MAX) + 1)
        );
        assert_eq!(
            parse_time("1677-09-21T00:12:43.145224191Z"),
            Some(i128::from(i64::MIN) - 1)
        );
        assert_eq!(
            parse_time("1600-01-01T00:00:00Z"),
            Some(-11_676_096_000 * 1_000_000_000)
        );
    }

    #[test]
    fn floats_parse_as_go() {
        assert_eq!(parse_float("1e400", 64), None);
        assert_eq!(parse_float("1e39", 32), None);
        assert_eq!(parse_float("1.", 64), Some(1.0));
        assert_eq!(parse_float(".5", 64), Some(0.5));
        assert_eq!(parse_float("-Inf", 64), Some(f64::NEG_INFINITY));
        assert_eq!(parse_float(".", 64), None);
        assert_eq!(parse_float("1e", 64), None);
        assert_eq!(parse_float("1_0", 64), None);
    }
}
