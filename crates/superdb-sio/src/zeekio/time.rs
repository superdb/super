//! Zeek time values (Go's `sio/zeekio/time.go`): floating-point seconds
//! since (or, if negative, before) the Unix epoch, formatted and parsed
//! without the precision a float64 would lose.

use crate::Error;
use crate::util::{go_quote, strconv};

/// Go's `formatTime`: `ts` (nanoseconds) as Zeek formats a time value,
/// with six digits after the point unless more are needed (then nine).
pub fn format_time(ts: i64) -> String {
    // Go's nano.Ts.Split: seconds and nanoseconds, both truncated toward
    // zero.
    let mut sec = ts / 1_000_000_000;
    let mut ns = ts % 1_000_000_000;
    let precision = if (ns / 1000) * 1000 != ns { 9 } else { 6 };
    let mut negative = false;
    if sec < 0 {
        sec = -sec;
        negative = true;
    }
    if ns < 0 {
        ns = -ns;
        negative = true;
    }
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(&sec.to_string());
    // Go appends strconv.FormatFloat(ns/1e9, 'f', precision) without its
    // leading "0".  ns/1e9 is below 1 and has at most nine digits, so
    // rounding to six or nine digits never carries into the integer part
    // (a nonzero ns below 1000 with precision 6 can't happen: precision
    // is 9 unless ns is a multiple of 1000).
    let frac = format!("{:.*}", precision, ns as f64 / 1e9);
    out.push_str(&frac[1..]);
    out
}

/// Go's `parseTime`: a Zeek time value as nanoseconds.
pub fn parse_time(b: &[u8]) -> Result<i64, Error> {
    if let Some(ts) = parse_time_decimal(b) {
        return Ok(ts);
    }
    // The slow path, for scientific notation.
    if let Ok(f) = strconv::parse_float64(b) {
        let sec = f.round();
        let ns = f - sec;
        // Go's int64(x) of a float out of range is undefined; Rust's `as`
        // saturates.
        return Ok((sec as i64)
            .wrapping_mul(1_000_000_000)
            .wrapping_add((ns * 1e9) as i64));
    }
    Err(Error::new(format!("invalid time format: {}", go_quote(b))))
}

/// Go's `parseTimeDecimal`: `[-]digits[.digits]`, ignoring digits after
/// the ninth after the point.  It wraps on overflow, as Go's does.
fn parse_time_decimal(b: &[u8]) -> Option<i64> {
    let n = b.len();
    if n == 0 {
        return None;
    }
    let (mut v, mut scale, mut sign) = (0i64, 1_000_000_000i64, 1i64);
    let mut k = 0;
    if b[0] == b'-' {
        if n == 1 {
            return None;
        }
        (sign, k) = (-1, 1);
    }
    while k < n {
        let c = b[k];
        if c != b'.' && !c.is_ascii_digit() {
            return None;
        }
        if c == b'.' {
            for (j, &c) in b[k + 1..].iter().enumerate() {
                if !c.is_ascii_digit() {
                    return None;
                }
                if j > 8 {
                    continue;
                }
                v = v.wrapping_mul(10).wrapping_add(i64::from(c - b'0'));
                scale /= 10;
            }
            break;
        }
        v = v.wrapping_mul(10).wrapping_add(i64::from(c - b'0'));
        k += 1;
    }
    Some(sign.wrapping_mul(v).wrapping_mul(scale))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format() {
        assert_eq!(format_time(1_425_565_514_419_939_000), "1425565514.419939");
        assert_eq!(
            format_time(1_425_565_514_419_939_100),
            "1425565514.419939100"
        );
        assert_eq!(
            format_time(-1_425_565_514_419_939_000),
            "-1425565514.419939"
        );
        assert_eq!(format_time(1_000_000_000), "1.000000");
        assert_eq!(format_time(0), "0.000000");
        assert_eq!(format_time(-1), "-0.000000001");
    }

    #[test]
    fn parse() {
        assert_eq!(parse_time(b"1.123456789").unwrap(), 1_123_456_789);
        assert_eq!(parse_time(b"1.1234567891").unwrap(), 1_123_456_789);
        assert_eq!(parse_time(b"-1.5").unwrap(), -1_500_000_000);
        assert_eq!(parse_time(b"1e3").unwrap(), 1_000_000_000_000);
        assert_eq!(
            parse_time(b"x").unwrap_err().to_string(),
            r#"invalid time format: "x""#
        );
    }
}
