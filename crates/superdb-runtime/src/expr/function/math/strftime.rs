//! strftime-style formatting of times (Go's `github.com/lestrrat-go/strftime`
//! v1.2.1 with its default specification set, which Go's `strftime`
//! function uses).
//!
//! The Go package formats most conversions with Go's `time.AppendFormat`
//! layouts and combines adjacent layouts and verbatim text into one
//! layout, so verbatim text next to a conversion can change the
//! conversion's meaning (e.g., `_%e` gives the day of the year, as the
//! layout `__2`).  Here each conversion is formatted on its own, which is
//! what the package means to do (see port/DIVERGENCES.md).

use std::fmt::Write;

use super::gotime::{MONTHS, Time, WEEKDAYS};

/// A compiled pattern (Go's `strftime.Strftime`).
#[derive(Clone, Debug)]
pub struct Strftime {
    pattern: String,
    compiled: Vec<Appender>,
}

/// A part of a pattern (Go's `Appender`).
#[derive(Clone, Debug)]
enum Appender {
    /// Text copied to the output (Go's `Verbatim`).
    Verbatim(String),
    /// A conversion of the default specification set, by its letter.
    Spec(u8),
    /// A conversion with its padding removed (Go's `unpadded`), for `%-x`
    /// and `%#x`.
    Unpadded(u8),
}

impl Strftime {
    /// Go's `strftime.New`: compiles `pattern`, or returns Go's error
    /// message.
    pub fn new(pattern: &str) -> Result<Strftime, String> {
        let compiled =
            compile(pattern).map_err(|err| format!("failed to compile format: {err}"))?;
        Ok(Strftime {
            pattern: pattern.to_string(),
            compiled,
        })
    }

    /// Go's `Pattern`.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Go's `FormatString`: the time `t` formatted.
    pub fn format(&self, t: &Time) -> String {
        let mut out = String::with_capacity(self.pattern.len() + 10);
        for a in &self.compiled {
            match a {
                Appender::Verbatim(s) => out.push_str(s),
                Appender::Spec(c) => append_spec(&mut out, *c, t),
                Appender::Unpadded(c) => {
                    let mut s = String::new();
                    append_spec(&mut s, *c, t);
                    append_unpadded(&mut out, &s);
                }
            }
        }
        out
    }
}

/// Go's `compile`.
fn compile(mut p: &str) -> Result<Vec<Appender>, String> {
    let mut list = Vec::new();
    while !p.is_empty() {
        let l = p.len();
        let Some(i) = p.find('%') else {
            list.push(Appender::Verbatim(p.to_string()));
            break;
        };
        if i == l - 1 {
            return Err("stray % at the end of pattern".into());
        }
        if i > 0 {
            list.push(Appender::Verbatim(p[..i].to_string()));
            p = &p[i..];
        }
        let b = p.as_bytes();
        let mut spec_idx = 1;
        let mut no_pad = false;
        if b[1] == b'-' || b[1] == b'#' {
            if b.len() < 3 {
                return Err("stray % at the end of pattern".into());
            }
            no_pad = true;
            spec_idx = 2;
        }
        let c = b[spec_idx];
        if !is_spec(c) {
            // Go formats the byte with %c, as the rune of its value.
            return Err(format!(
                "pattern compilation failed: lookup failed: '%{}' was not found in specification set",
                char::from(c)
            ));
        }
        if no_pad && !is_standard_non_numeric_specification(c) {
            list.push(Appender::Unpadded(c));
        } else {
            list.push(Appender::Spec(c));
        }
        // The spec is ASCII, so this is a char boundary.
        p = &p[spec_idx + 1..];
    }
    Ok(list)
}

/// Whether `c` is in Go's `defaultSpecifications`.
fn is_spec(c: u8) -> bool {
    matches!(
        c,
        b'A' | b'a'
            | b'B'
            | b'b'
            | b'C'
            | b'c'
            | b'D'
            | b'd'
            | b'e'
            | b'G'
            | b'g'
            | b'F'
            | b'H'
            | b'h'
            | b'I'
            | b'j'
            | b'k'
            | b'l'
            | b'M'
            | b'm'
            | b'n'
            | b'p'
            | b'R'
            | b'r'
            | b'S'
            | b'T'
            | b't'
            | b'U'
            | b'u'
            | b'V'
            | b'v'
            | b'W'
            | b'w'
            | b'X'
            | b'x'
            | b'Y'
            | b'y'
            | b'Z'
            | b'z'
            | b'%'
    )
}

/// Go's `isStandardNonNumericSpecification`.
fn is_standard_non_numeric_specification(c: u8) -> bool {
    matches!(
        c,
        b'%' | b'A'
            | b'a'
            | b'B'
            | b'b'
            | b'c'
            | b'D'
            | b'F'
            | b'h'
            | b'n'
            | b'p'
            | b'R'
            | b'r'
            | b'T'
            | b't'
            | b'v'
            | b'X'
            | b'x'
            | b'Z'
    )
}

/// Appends `v` zero-padded to `width` digits (Go's `appendInt` in the
/// time package).
fn append_int(out: &mut String, v: i64, width: usize) {
    if v < 0 {
        out.push('-');
    }
    let _ = write!(out, "{:0width$}", v.unsigned_abs());
}

/// Go's layout "Mon".
fn abbrev(s: &str) -> &str {
    &s[..3]
}

/// Go's `stdZeroHour12`.
fn hour12(t: &Time) -> u32 {
    match t.hour % 12 {
        0 => 12,
        h => h,
    }
}

/// Appends conversion `c` of `t`.
fn append_spec(out: &mut String, c: u8, t: &Time) {
    let wd = WEEKDAYS[t.weekday as usize];
    let mon = MONTHS[t.month as usize - 1];
    match c {
        b'A' => out.push_str(wd),
        b'a' => out.push_str(abbrev(wd)),
        b'B' => out.push_str(mon),
        b'b' | b'h' => out.push_str(abbrev(mon)),
        b'C' => {
            // Go's appendCentury.
            let n = t.year / 100;
            if n < 10 {
                out.push('0');
            }
            let _ = write!(out, "{n}");
        }
        b'c' => {
            // "Mon Jan _2 15:04:05 2006"
            let _ = write!(
                out,
                "{} {} {:2} {:02}:{:02}:{:02} ",
                abbrev(wd),
                abbrev(mon),
                t.day,
                t.hour,
                t.minute,
                t.second
            );
            append_int(out, t.year, 4);
        }
        b'D' | b'x' => {
            // "01/02/06"
            let _ = write!(out, "{:02}/{:02}/", t.month, t.day);
            append_int(out, t.year % 100, 2);
        }
        b'd' => {
            let _ = write!(out, "{:02}", t.day);
        }
        b'e' => {
            let _ = write!(out, "{:2}", t.day);
        }
        b'F' => {
            // "2006-01-02"
            append_int(out, t.year, 4);
            let _ = write!(out, "-{:02}-{:02}", t.month, t.day);
        }
        b'G' => {
            // Go's appendWeekYear.
            let (mut year, _) = t.iso_week();
            if year < 0 {
                out.push('-');
                year = -year;
            }
            let _ = write!(out, "{year:04}");
        }
        b'g' => {
            // Go's appendWeekYearNoCentury.
            let (mut year, _) = t.iso_week();
            if year < 0 {
                out.push('-');
                year = -year;
            }
            let _ = write!(out, "{:02}", year % 100);
        }
        b'H' => {
            let _ = write!(out, "{:02}", t.hour);
        }
        b'I' => {
            let _ = write!(out, "{:02}", hour12(t));
        }
        b'j' => {
            let _ = write!(out, "{:03}", t.yday);
        }
        b'k' => {
            let _ = write!(out, "{:2}", t.hour);
        }
        b'l' => {
            let _ = write!(out, "{:2}", hour12(t));
        }
        b'M' => {
            let _ = write!(out, "{:02}", t.minute);
        }
        b'm' => {
            let _ = write!(out, "{:02}", t.month);
        }
        b'n' => out.push('\n'),
        b'p' => out.push_str(if t.hour >= 12 { "PM" } else { "AM" }),
        b'R' => {
            let _ = write!(out, "{:02}:{:02}", t.hour, t.minute);
        }
        b'r' => {
            // Go's hmsWAMPM.
            let _ = write!(
                out,
                "{:02}:{:02}:{:02} {}",
                hour12(t),
                t.minute,
                t.second,
                if t.hour < 12 { "AM" } else { "PM" }
            );
        }
        b'S' => {
            let _ = write!(out, "{:02}", t.second);
        }
        b'T' | b'X' => {
            let _ = write!(out, "{:02}:{:02}:{:02}", t.hour, t.minute, t.second);
        }
        b't' => out.push('\t'),
        b'U' | b'W' => {
            // Go's weeknumberOffset.
            let mut offset = t.weekday;
            if c == b'U' {
                offset = 6 - offset;
            } else if offset != 0 {
                offset = 7 - offset;
            }
            let _ = write!(out, "{:02}", (t.yday + offset) / 7);
        }
        b'u' | b'w' => {
            // Go's weekday.
            let mut n = t.weekday;
            if c == b'u' && n < 1 {
                n += 7;
            }
            let _ = write!(out, "{n}");
        }
        b'V' => {
            let (_, n) = t.iso_week();
            let _ = write!(out, "{n:02}");
        }
        b'v' => {
            // "_2-Jan-2006"
            let _ = write!(out, "{:2}-{}-", t.day, abbrev(mon));
            append_int(out, t.year, 4);
        }
        b'Y' => append_int(out, t.year, 4),
        b'y' => append_int(out, t.year % 100, 2),
        b'Z' => out.push_str("UTC"),
        b'z' => out.push_str("+0000"),
        b'%' => out.push('%'),
        _ => unreachable!("compile admits only specifications"),
    }
}

/// Go's `unpadded.Append`: `s` with its leading spaces and zeros
/// removed, unless it's not a number.
fn append_unpadded(out: &mut String, s: &str) {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i] == b' ' {
        i += 1;
    }
    let mut digits = i;
    if digits < b.len() && (b[digits] == b'+' || b[digits] == b'-') {
        digits += 1;
    }
    if digits == b.len() || !b[digits..].iter().all(u8::is_ascii_digit) {
        out.push_str(s);
        return;
    }
    let mut s = &s[i..];
    if s.starts_with(['+', '-']) {
        out.push_str(&s[..1]);
        s = &s[1..];
    }
    let b = s.as_bytes();
    let mut j = 0;
    while j + 1 < b.len() && b[j] == b'0' {
        j += 1;
    }
    out.push_str(&s[j..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(p: &str, ts: i64) -> String {
        match Strftime::new(p) {
            Ok(f) => f.format(&Time::from_ts(ts)),
            Err(e) => format!("error: {e}"),
        }
    }

    #[test]
    fn conversions() {
        // 2024-03-05T07:08:09.123Z, a Tuesday.
        let ts = 1_709_622_489_123_000_000;
        assert_eq!(
            fmt("%A %a %B %b %C %c|%D %d %e %F %G %g %H %h %I %j %k %l", ts),
            "Tuesday Tue March Mar 20 Tue Mar  5 07:08:09 2024|03/05/24 05  5 2024-03-05 2024 24 07 Mar 07 065  7  7"
        );
        assert_eq!(
            fmt(
                "%M %m%n%p %R %r %S %T%t%U %u %V %v %W %w %X %x %Y %y %Z %z %%",
                ts
            ),
            "08 03\nAM 07:08 07:08:09 AM 09 07:08:09\t09 2 10  5-Mar-2024 10 2 07:08:09 03/05/24 2024 24 UTC +0000 %"
        );
        assert_eq!(
            fmt("%-d %#e %-j %-z %-A %-H %-M", ts),
            "5 5 65 +0 Tuesday 7 8"
        );
        // The Go package formats this as " 65" (see the module comment).
        assert_eq!(fmt("_%e", ts), "_ 5");
    }

    #[test]
    fn hours() {
        // 1970-01-04T00:00:00Z (Sunday) and 12:00 and 13:00.
        let day = 3 * 86_400 * 1_000_000_000;
        let hour = 3_600 * 1_000_000_000;
        assert_eq!(fmt("%I %l %p %r %u %w", day), "12 12 AM 12:00:00 AM 7 0");
        assert_eq!(fmt("%I %l %p %r", day + 12 * hour), "12 12 PM 12:00:00 PM");
        assert_eq!(fmt("%I %l %p %r", day + 13 * hour), "01  1 PM 01:00:00 PM");
    }

    #[test]
    fn errors() {
        assert_eq!(
            fmt("abc%", 0),
            "error: failed to compile format: stray % at the end of pattern"
        );
        assert_eq!(
            fmt("%-", 0),
            "error: failed to compile format: stray % at the end of pattern"
        );
        assert_eq!(
            fmt("%Q", 0),
            "error: failed to compile format: pattern compilation failed: lookup failed: '%Q' was not found in specification set"
        );
        assert_eq!(
            fmt("%é", 0),
            "error: failed to compile format: pattern compilation failed: lookup failed: '%Ã' was not found in specification set"
        );
        assert_eq!(fmt("", 0), "");
        assert_eq!(fmt("héllo", 0), "héllo");
    }
}
