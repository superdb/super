//! Ports of the parts of Go's `time` package the commands use, with Go's
//! error texts: `time.Parse` with the `RFC3339Nano` layout (what
//! `nano.ParseRFC3339Nano` calls), `time.ParseDuration` and
//! `time.Duration.String`.

/// Go's `time.RFC3339Nano`.
const RFC3339_NANO: &str = "2006-01-02T15:04:05.999999999Z07:00";

const SECOND: u64 = 1_000_000_000;

/// Go's `time.quote`: `s` in double quotes, with `"` and `\` escaped and
/// control and non-ASCII bytes as `\xNN`.
pub fn quote(s: &[u8]) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for &b in s {
        if !(b' '..0x80).contains(&b) {
            out.push_str(&format!("\\x{b:02x}"));
        } else {
            if b == b'"' || b == b'\\' {
                out.push('\\');
            }
            out.push(b as char);
        }
    }
    out.push('"');
    out
}

/// The chunks of the `RFC3339Nano` layout as Go's `nextStdChunk` splits
/// it: each is a literal prefix and the element after it.
#[derive(Clone, Copy, PartialEq)]
enum Elem {
    LongYear,
    ZeroMonth,
    ZeroDay,
    Hour,
    ZeroMinute,
    ZeroSecond,
    FracSecond9,
    ColonTZ,
}

const CHUNKS: [(&str, Elem, &str); 8] = [
    ("", Elem::LongYear, "2006"),
    ("-", Elem::ZeroMonth, "01"),
    ("-", Elem::ZeroDay, "02"),
    ("T", Elem::Hour, "15"),
    (":", Elem::ZeroMinute, "04"),
    (":", Elem::ZeroSecond, "05"),
    ("", Elem::FracSecond9, ".999999999"),
    ("", Elem::ColonTZ, "Z07:00"),
];

/// Go's `getnum`: a one- or two-digit number at the start of `s` (two
/// digits if `fixed`) and the rest of `s`.
fn getnum(s: &[u8], fixed: bool) -> Option<(i64, &[u8])> {
    let digit = |i: usize| s.get(i).is_some_and(u8::is_ascii_digit);
    if !digit(0) {
        return None;
    }
    if !digit(1) {
        if fixed {
            return None;
        }
        return Some(((s[0] - b'0') as i64, &s[1..]));
    }
    Some((((s[0] - b'0') * 10 + (s[1] - b'0')) as i64, &s[2..]))
}

/// Go's `atoi` on unsigned digits: `None` unless `s` is all digits.
fn atoi(s: &[u8]) -> Option<i64> {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    s.iter().try_fold(0i64, |n, &c| {
        n.checked_mul(10)?.checked_add((c - b'0') as i64)
    })
}

/// Go's `daysIn`.
fn days_in(month: i64, year: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to the date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Go's `nano.ParseRFC3339Nano`, which is `time.Parse(time.RFC3339Nano,
/// s)`: the Unix time of `s` in nanoseconds, or Go's error.
pub fn parse_rfc3339_nano(s: &str) -> Result<i64, String> {
    let avalue = s.as_bytes();
    let cannot = |value: &[u8], elem: &str| {
        format!(
            "parsing time {} as {}: cannot parse {} as {}",
            quote(avalue),
            quote(RFC3339_NANO.as_bytes()),
            quote(value),
            quote(elem.as_bytes())
        )
    };
    let message = |m: &str| format!("parsing time {}{m}", quote(avalue));
    let (mut year, mut month, mut day) = (0, 0, 0);
    let (mut hour, mut min, mut sec, mut nsec) = (0, 0, 0, 0);
    let mut zone_offset = 0i64;
    let mut value = avalue;
    for (prefix, elem, stdstr) in CHUNKS {
        // Go's skip.
        if !prefix.is_empty() {
            if !value.starts_with(prefix.as_bytes()) {
                // The prefixes are one byte, so the value where they
                // don't match is the value itself.
                return Err(cannot(value, prefix));
            }
            value = &value[prefix.len()..];
        }
        let hold = value;
        let mut range = "";
        let mut ok = true;
        match elem {
            Elem::LongYear => {
                if value.len() < 4 || !value[0].is_ascii_digit() {
                    ok = false;
                } else {
                    match atoi(&value[..4]) {
                        Some(y) => year = y,
                        None => ok = false,
                    }
                    value = &value[4..];
                }
            }
            Elem::ZeroMonth | Elem::ZeroDay | Elem::Hour | Elem::ZeroMinute | Elem::ZeroSecond => {
                match getnum(value, elem != Elem::Hour) {
                    None => ok = false,
                    Some((n, rest)) => {
                        value = rest;
                        match elem {
                            Elem::ZeroMonth => {
                                month = n;
                                if !(1..=12).contains(&n) {
                                    range = "month";
                                }
                            }
                            // The day is checked against the month below.
                            Elem::ZeroDay => day = n,
                            Elem::Hour => {
                                hour = n;
                                if n >= 24 {
                                    range = "hour";
                                }
                            }
                            Elem::ZeroMinute => {
                                min = n;
                                if n >= 60 {
                                    range = "minute";
                                }
                            }
                            _ => {
                                sec = n;
                                if n >= 60 {
                                    range = "second";
                                }
                            }
                        }
                    }
                }
            }
            Elem::FracSecond9 => {
                // Go's stdFracSecond9: any number of digits after a period
                // or comma, of which the first nine count.
                if value.len() >= 2 && matches!(value[0], b'.' | b',') && value[1].is_ascii_digit()
                {
                    let n = 1 + value[1..].iter().take_while(|c| c.is_ascii_digit()).count();
                    let digits = &value[1..n.min(10)];
                    let ns = atoi(digits).unwrap_or(0);
                    nsec = ns * 10i64.pow((10 - n.min(10)) as u32);
                    value = &value[n..];
                }
            }
            Elem::ColonTZ => {
                if value.first() == Some(&b'Z') {
                    value = &value[1..];
                } else if value.len() < 6 || value[3] != b':' {
                    ok = false;
                } else {
                    let (sign, hh, mm) = (value[0], &value[1..3], &value[4..6]);
                    value = &value[6..];
                    let (mut hr, mut mn) = (0, 0);
                    match getnum(hh, true) {
                        Some((h, _)) => {
                            hr = h;
                            match getnum(mm, true) {
                                Some((m, _)) => mn = m,
                                None => ok = false,
                            }
                        }
                        None => ok = false,
                    }
                    if hr > 24 {
                        range = "time zone offset hour";
                    }
                    if mn > 60 {
                        range = "time zone offset minute";
                    }
                    zone_offset = (hr * 60 + mn) * 60;
                    match sign {
                        b'+' => {}
                        b'-' => zone_offset = -zone_offset,
                        _ => ok = false,
                    }
                }
            }
        }
        if !range.is_empty() {
            return Err(message(&format!(": {range} out of range")));
        }
        if !ok {
            return Err(cannot(hold, stdstr));
        }
    }
    if !value.is_empty() {
        return Err(message(&format!(": extra text: {}", quote(value))));
    }
    if day < 1 || day > days_in(month, year) {
        return Err(message(": day out of range"));
    }
    let secs =
        days_from_civil(year, month, day) * 86400 + hour * 3600 + min * 60 + sec - zone_offset;
    // Go's UnixNano wraps for times outside its range.
    Ok(secs.wrapping_mul(SECOND as i64).wrapping_add(nsec))
}

/// Go's `time.ParseDuration`: nanoseconds, or Go's error.
pub fn parse_duration(orig: &str) -> Result<i64, String> {
    let invalid = || format!("time: invalid duration {}", quote(orig.as_bytes()));
    let mut s = orig.as_bytes();
    let mut neg = false;
    if let Some(&c) = s.first()
        && (c == b'-' || c == b'+')
    {
        neg = c == b'-';
        s = &s[1..];
    }
    if s == b"0" {
        return Ok(0);
    }
    if s.is_empty() {
        return Err(invalid());
    }
    const MAX: u64 = 1 << 63;
    let mut d: u64 = 0;
    while !s.is_empty() {
        if !(s[0] == b'.' || s[0].is_ascii_digit()) {
            return Err(invalid());
        }
        // Go's leadingInt.
        let n = s.iter().take_while(|c| c.is_ascii_digit()).count();
        let mut v: u64 = 0;
        for &c in &s[..n] {
            if v > MAX / 10 {
                return Err(invalid());
            }
            v = v * 10 + (c - b'0') as u64;
            if v > MAX {
                return Err(invalid());
            }
        }
        let pre = n > 0;
        s = &s[n..];
        let (mut f, mut scale, mut post) = (0u64, 1f64, false);
        if s.first() == Some(&b'.') {
            s = &s[1..];
            // Go's leadingFraction.
            let n = s.iter().take_while(|c| c.is_ascii_digit()).count();
            let mut overflow = false;
            for &c in &s[..n] {
                if overflow {
                    continue;
                }
                if f > (MAX - 1) / 10 {
                    overflow = true;
                    continue;
                }
                let y = f * 10 + (c - b'0') as u64;
                if y > MAX {
                    overflow = true;
                    continue;
                }
                f = y;
                scale *= 10.0;
            }
            post = n > 0;
            s = &s[n..];
        }
        if !pre && !post {
            return Err(invalid());
        }
        let i = s
            .iter()
            .position(|&c| c == b'.' || c.is_ascii_digit())
            .unwrap_or(s.len());
        if i == 0 {
            return Err(format!(
                "time: missing unit in duration {}",
                quote(orig.as_bytes())
            ));
        }
        let u = &s[..i];
        s = &s[i..];
        let unit: u64 = match u {
            b"ns" => 1,
            b"us" | [0xc2, 0xb5, b's'] | [0xce, 0xbc, b's'] => 1_000,
            b"ms" => 1_000_000,
            b"s" => SECOND,
            b"m" => 60 * SECOND,
            b"h" => 3600 * SECOND,
            _ => {
                return Err(format!(
                    "time: unknown unit {} in duration {}",
                    quote(u),
                    quote(orig.as_bytes())
                ));
            }
        };
        if v > MAX / unit {
            return Err(invalid());
        }
        v *= unit;
        if f > 0 {
            v += (f as f64 * (unit as f64 / scale)) as u64;
            if v > MAX {
                return Err(invalid());
            }
        }
        d += v;
        if d > MAX {
            return Err(invalid());
        }
    }
    if neg {
        return Ok((d as i64).wrapping_neg());
    }
    if d > MAX - 1 {
        return Err(invalid());
    }
    Ok(d as i64)
}

/// Go's `time.Duration.String`, e.g. `1m0s`, `1.5s`, `2µs`.
pub fn format_duration(d: i64) -> String {
    // Go's fmtFrac: the fraction of `v` to `prec` digits without
    // trailing zeros, and the integer part.
    fn frac(v: u64, prec: u32) -> (String, u64) {
        let p = 10u64.pow(prec);
        let digits = format!("{:0width$}", v % p, width = prec as usize);
        let digits = digits.trim_end_matches('0');
        let s = if digits.is_empty() {
            String::new()
        } else {
            format!(".{digits}")
        };
        (s, v / p)
    }
    let mut u = d.unsigned_abs();
    let mut out = String::new();
    if u < SECOND {
        let (prec, unit) = match u {
            0 => return "0s".into(),
            1..1_000 => (0, "ns"),
            1_000..1_000_000 => (3, "\u{b5}s"),
            _ => (6, "ms"),
        };
        let (f, n) = frac(u, prec);
        out = format!("{n}{f}{unit}");
    } else {
        let (f, n) = frac(u, 9);
        u = n;
        let secs = format!("{}{f}s", u % 60);
        u /= 60;
        if u > 0 {
            let mins = format!("{}m", u % 60);
            u /= 60;
            if u > 0 {
                out = format!("{u}h");
            }
            out.push_str(&mins);
        }
        out.push_str(&secs);
    }
    if d < 0 {
        out.insert(0, '-');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_nano() {
        let ok = [
            ("1970-01-01T00:00:00Z", 0),
            ("2024-01-01T00:00:00.5Z", 1_704_067_200_500_000_000),
            ("2024-01-01T00:00:00+01:00", 1_704_063_600_000_000_000),
            ("2024-01-01T00:00:00,5Z", 1_704_067_200_500_000_000),
            ("2024-01-01T00:00:00.1234567891Z", 1_704_067_200_123_456_789),
            ("2024-01-01T0:00:00Z", 1_704_067_200_000_000_000),
            ("1969-12-31T23:59:59-00:30", 1_799_000_000_000),
        ];
        for (s, ns) in ok {
            assert_eq!(parse_rfc3339_nano(s), Ok(ns), "{s}");
        }
        // Go's errors (go1.25 time.Parse).
        let layout = r#"as "2006-01-02T15:04:05.999999999Z07:00""#;
        let errs = [
            (
                "",
                format!(r#"parsing time "" {layout}: cannot parse "" as "2006""#),
            ),
            (
                "2024-01-01",
                format!(r#"parsing time "2024-01-01" {layout}: cannot parse "" as "T""#),
            ),
            (
                "2024-13-01T00:00:00Z",
                r#"parsing time "2024-13-01T00:00:00Z": month out of range"#.into(),
            ),
            (
                "2024-02-30T00:00:00Z",
                r#"parsing time "2024-02-30T00:00:00Z": day out of range"#.into(),
            ),
            (
                "2024-01-01T24:00:00Z",
                r#"parsing time "2024-01-01T24:00:00Z": hour out of range"#.into(),
            ),
            (
                "2024-01-01T00:00:00",
                format!(
                    r#"parsing time "2024-01-01T00:00:00" {layout}: cannot parse "" as "Z07:00""#
                ),
            ),
            (
                "2024-01-01T00:00:00Zx",
                r#"parsing time "2024-01-01T00:00:00Zx": extra text: "x""#.into(),
            ),
            (
                "2024-01-01T00:00:00+25:00",
                r#"parsing time "2024-01-01T00:00:00+25:00": time zone offset hour out of range"#
                    .into(),
            ),
            (
                "2024-01-01T00:00:00-00:61",
                r#"parsing time "2024-01-01T00:00:00-00:61": time zone offset minute out of range"#
                    .into(),
            ),
            (
                "2024-1-01T00:00:00Z",
                format!(
                    r#"parsing time "2024-1-01T00:00:00Z" {layout}: cannot parse "1-01T00:00:00Z" as "01""#
                ),
            ),
            (
                "2024-01-01T00:00:00.Z",
                format!(
                    r#"parsing time "2024-01-01T00:00:00.Z" {layout}: cannot parse ".Z" as "Z07:00""#
                ),
            ),
            (
                "2024-01-01t00:00:00z",
                format!(
                    r#"parsing time "2024-01-01t00:00:00z" {layout}: cannot parse "t00:00:00z" as "T""#
                ),
            ),
            (
                "é",
                format!(r#"parsing time "\xc3\xa9" {layout}: cannot parse "\xc3\xa9" as "2006""#),
            ),
            (
                "2024-01-01T00:00:00+01:00:00",
                r#"parsing time "2024-01-01T00:00:00+01:00:00": extra text: ":00""#.into(),
            ),
            (
                "2024-01-01T00:00:00+0100",
                format!(
                    r#"parsing time "2024-01-01T00:00:00+0100" {layout}: cannot parse "+0100" as "Z07:00""#
                ),
            ),
        ];
        for (s, e) in errs {
            assert_eq!(parse_rfc3339_nano(s), Err(e), "{s}");
        }
    }

    #[test]
    fn durations() {
        let ok = [
            ("0", 0),
            ("-1m", -60 * SECOND as i64),
            ("1.5h", 5400 * SECOND as i64),
            ("1h2m3.5s", 3_723_500_000_000),
            ("100us", 100_000),
            ("3\u{b5}s", 3_000),
            (".5s", 500_000_000),
            ("-9223372036854775808ns", i64::MIN),
        ];
        for (s, d) in ok {
            assert_eq!(parse_duration(s), Ok(d), "{s}");
        }
        let errs = [
            ("", r#"time: invalid duration """#),
            ("2d", r#"time: unknown unit "d" in duration "2d""#),
            ("60", r#"time: missing unit in duration "60""#),
            ("5.", r#"time: missing unit in duration "5.""#),
            ("1e3s", r#"time: unknown unit "e" in duration "1e3s""#),
            (
                "9223372036854775808ns",
                r#"time: invalid duration "9223372036854775808ns""#,
            ),
            ("2562048h", r#"time: invalid duration "2562048h""#),
            ("true", r#"time: invalid duration "true""#),
        ];
        for (s, e) in errs {
            assert_eq!(parse_duration(s), Err(e.to_string()), "{s}");
        }
        let strings = [
            (0, "0s"),
            (1, "1ns"),
            (1_500, "1.5\u{b5}s"),
            (1_500_000, "1.5ms"),
            (60 * SECOND as i64, "1m0s"),
            (3_723_500_000_000, "1h2m3.5s"),
            (-90 * SECOND as i64, "-1m30s"),
            (i64::MIN, "-2562047h47m16.854775808s"),
        ];
        for (d, s) in strings {
            assert_eq!(format_duration(d), s, "{d}");
        }
    }
}
