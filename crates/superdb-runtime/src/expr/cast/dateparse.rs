//! The parts of `github.com/araddon/dateparse`'s `ParseAny` that casting a
//! string to a timestamp uses.
//!
//! `ParseAny` recognizes a great many layouts with a state machine that
//! builds a Go `time.Parse` layout.  Only the common layouts below are
//! ported; for a string in another layout [`parse_any`] says so, and the
//! cast is refused as unsupported rather than guessed at.  A string that
//! `ParseAny` certainly fails on (e.g., one that doesn't start with a
//! digit or letter, or a word with no digits) fails here too, so the cast
//! falls back to parsing a float as Go's does.
//!
//! Ported layouts (all in UTC unless they have an offset):
//!
//! * all digits: 4 (year), 8 (`20060102`), 14 (`20060102150405`), and
//!   10, 13, 16 and 19 (Unix seconds, milliseconds, microseconds and
//!   nanoseconds), and other lengths (which fail);
//! * `2006-01-02`, optionally followed by `T` or a space and a time
//!   `15:04[:05[.999999999]]` and an offset `Z`, `-07`, `-0700`,
//!   `-07:00`, or one of the last three or `UTC` after a space (with
//!   one-digit months, days, hours and minutes allowed);
//! * `2006/01/02` optionally followed by a space and
//!   `15:04[:05[.999999999]]`, and `1/2/2006` or `1/2/06` optionally
//!   followed by a space and `15:04[:05]`;
//! * `2 Jan 2006` or `2 Jan 06` optionally followed by a space or `, ` and
//!   `15:04[:05]`, and `2 January 2006`;
//! * `Jan 2, 2006` or `Jan 2 2006` (or with a two-digit year), and
//!   `January 2, 2006` or `January 2 2006`.

/// The result of [`parse_any`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parsed {
    /// The time in nanoseconds since the Unix epoch.
    Time(i64),
    /// `ParseAny` fails.
    Fail,
    /// `ParseAny` parses a time that's out of the range of a timestamp,
    /// whose nanoseconds Go's `Time.UnixNano` wraps.
    Overflow,
    /// The layout isn't ported.
    Unsupported,
}

/// Go's `dateparse.ParseAny(s)` followed by `Time.UnixNano`.
pub fn parse_any(b: &[u8]) -> Parsed {
    let Some(&c0) = b.first() else {
        return Parsed::Fail;
    };
    let Ok(s) = std::str::from_utf8(b) else {
        if c0.is_ascii() && !c0.is_ascii_alphanumeric() {
            return Parsed::Fail;
        }
        return Parsed::Unsupported;
    };
    let first = s.chars().next().unwrap();
    if !first.is_ascii_digit() {
        if first.is_alphabetic() {
            // A time needs a year, so a layout of only words fails (or
            // gives year 0, which is out of range).
            if s.chars().any(char::is_numeric) {
                return month_day_year(s.as_bytes());
            }
            return Parsed::Fail;
        }
        if first.is_numeric() {
            return Parsed::Unsupported;
        }
        return Parsed::Fail;
    }
    // ParseAny's dateDigit state ends at the first of these characters.
    let special = s
        .char_indices()
        .find(|&(_, c)| matches!(c, '-' | '\u{2212}' | '/' | ':' | '.' | ' ' | '年' | ','));
    let Some((i, c)) = special else {
        return all_digits(s.as_bytes());
    };
    match c {
        ',' => Parsed::Fail,
        '-' if i == 4 => iso(s.as_bytes()),
        '/' => slash(s.as_bytes(), i),
        ' ' if i != 6 => day_month_year(s.as_bytes()),
        _ => Parsed::Unsupported,
    }
}

/// ParseAny's `dateDigit` layouts, which end with no special character.
fn all_digits(b: &[u8]) -> Parsed {
    let digits = b.iter().all(u8::is_ascii_digit);
    let n = b.len();
    if n < 4 {
        return Parsed::Fail;
    }
    match n {
        4 | 8 | 14 => {
            if !digits {
                return Parsed::Fail;
            }
            let num = |r: std::ops::Range<usize>| -> i64 {
                b[r].iter().fold(0, |v, c| v * 10 + i64::from(c - b'0'))
            };
            let year = num(0..4);
            let (month, day) = if n >= 8 {
                (num(4..6), num(6..8))
            } else {
                (1, 1)
            };
            let (hour, min, sec) = if n == 14 {
                (num(8..10), num(10..12), num(12..14))
            } else {
                (0, 0, 0)
            };
            civil(year, month, day, hour, min, sec, 0, 0)
        }
        10 | 13 | 16 | 19 => {
            if !digits {
                return Parsed::Unsupported;
            }
            // Go saturates 19 digits past the range of an int64.
            let Some(v) = std::str::from_utf8(b)
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
            else {
                return Parsed::Overflow;
            };
            let scale: i64 = match n {
                10 => 1_000_000_000,
                13 => 1_000_000,
                16 => 1_000,
                _ => 1,
            };
            match v.checked_mul(scale) {
                Some(ns) => Parsed::Time(ns),
                None => Parsed::Overflow,
            }
        }
        // ParseAny fails on the other lengths.
        _ => Parsed::Fail,
    }
}

/// A cursor over the bytes of a string being parsed.
struct Cursor<'a> {
    b: &'a [u8],
    k: usize,
}

impl Cursor<'_> {
    fn done(&self) -> bool {
        self.k == self.b.len()
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.k).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.k += 1;
            return true;
        }
        false
    }

    fn eat_str(&mut self, s: &[u8]) -> bool {
        if self.b[self.k..].starts_with(s) {
            self.k += s.len();
            return true;
        }
        false
    }

    /// Between `min` and `max` digits and their value.
    fn num(&mut self, min: usize, max: usize) -> Option<(i64, usize)> {
        let n = self.b[self.k..]
            .iter()
            .take(max)
            .take_while(|c| c.is_ascii_digit())
            .count();
        if n < min {
            return None;
        }
        let v = self.b[self.k..self.k + n]
            .iter()
            .fold(0, |v, c| v * 10 + i64::from(c - b'0'));
        self.k += n;
        Some((v, n))
    }

    /// A time `15:04[:05]`, or with `frac`, `15:04[:05[.999999999]]`, with
    /// two-digit hours and minutes unless `short`.
    fn time(&mut self, short: bool, frac: bool) -> Option<(i64, i64, i64, i64)> {
        let min = if short { 1 } else { 2 };
        let (hour, _) = self.num(min, 2)?;
        if !self.eat(b':') {
            return None;
        }
        let (minute, _) = self.num(min, 2)?;
        let (mut sec, mut nsec) = (0, 0);
        if self.eat(b':') {
            (sec, _) = self.num(2, 2)?;
            if frac && self.eat(b'.') {
                let n = self.b[self.k..]
                    .iter()
                    .take_while(|c| c.is_ascii_digit())
                    .count();
                if n == 0 {
                    return None;
                }
                // Go's time.Parse ignores digits past nanoseconds.
                let digits = &self.b[self.k..self.k + n.min(9)];
                nsec = digits.iter().fold(0, |v, c| v * 10 + i64::from(c - b'0'))
                    * 10i64.pow(9 - digits.len() as u32);
                self.k += n;
            }
        }
        Some((hour, minute, sec, nsec))
    }
}

impl Cursor<'_> {
    /// A time of day as ParseAny takes it after a month-first date
    /// (`Jan 2, 2006` or `1/2/2006`): `15:04[:05[.999999999]]` with
    /// one- or two-digit fields, then nothing or one of the suffixes
    /// below.  `None` for anything else (offsets, zones, other suffixes,
    /// extra spaces), whose handling isn't ported.  ParseAny turns the
    /// string into a layout for Go's `time.Parse`, so the suffixes act as
    /// that layout's tokens: `PM` and `pm` (attached or after a space)
    /// add 12 to an hour below 12; `AM`, the uppercase token's other
    /// value, makes hour 12 midnight; and a lowercase `am` isn't a token
    /// but literal text, so it changes nothing (`12:05am` is 12:05).  An
    /// hour, minute or second out of range fails (in [`civil`]).
    fn clock(&mut self) -> Option<(i64, i64, i64, i64)> {
        let (mut hour, _) = self.num(1, 2)?;
        if !self.eat(b':') {
            return None;
        }
        let (min, _) = self.num(1, 2)?;
        let (mut sec, mut nsec) = (0, 0);
        if self.eat(b':') {
            (sec, _) = self.num(1, 2)?;
            if self.eat(b'.') {
                let n = self.b[self.k..]
                    .iter()
                    .take_while(|c| c.is_ascii_digit())
                    .count();
                if n == 0 {
                    return None;
                }
                // Go's time.Parse ignores digits past nanoseconds.
                let digits = &self.b[self.k..self.k + n.min(9)];
                nsec = digits.iter().fold(0, |v, c| v * 10 + i64::from(c - b'0'))
                    * 10i64.pow(9 - digits.len() as u32);
                self.k += n;
            }
        }
        if !self.done() {
            self.eat(b' ');
            match &self.b[self.k..] {
                b"PM" | b"pm" if hour < 12 => hour += 12,
                b"AM" if hour == 12 => hour = 0,
                b"PM" | b"pm" | b"AM" | b"am" => {}
                _ => return None,
            }
            self.k = self.b.len();
        }
        Some((hour, min, sec, nsec))
    }
}

/// `2006-01-02` with an optional time and offset.
fn iso(b: &[u8]) -> Parsed {
    let mut c = Cursor { b, k: 0 };
    let parse = |c: &mut Cursor| -> Option<Parsed> {
        let (year, _) = c.num(4, 4)?;
        if !c.eat(b'-') {
            return None;
        }
        let (month, _) = c.num(1, 2)?;
        if !c.eat(b'-') {
            return None;
        }
        let (day, _) = c.num(1, 2)?;
        if c.done() {
            return Some(civil(year, month, day, 0, 0, 0, 0, 0));
        }
        if !c.eat(b'T') && !c.eat(b' ') {
            return None;
        }
        let (hour, min, sec, nsec) = c.time(true, true)?;
        let mut offset = 0;
        let space = c.eat(b' ');
        if !space && c.eat(b'Z') || space && c.eat_str(b"UTC") {
        } else if let Some(sign @ (b'+' | b'-')) = c.peek() {
            c.k += 1;
            let (hh, _) = c.num(2, 2)?;
            let mut mm = 0;
            if !c.done() {
                c.eat(b':');
                (mm, _) = c.num(2, 2)?;
            }
            if hh > 23 || mm > 59 {
                return None;
            }
            offset = (hh * 60 + mm) * 60;
            if sign == b'-' {
                offset = -offset;
            }
        }
        if !c.done() {
            return None;
        }
        Some(civil(year, month, day, hour, min, sec, nsec, offset))
    };
    parse(&mut c).unwrap_or(Parsed::Unsupported)
}

/// `2006/01/02`, or `1/2/2006` or `1/2/06` with an optional time.  `i` is
/// the position of the first slash.
fn slash(b: &[u8], i: usize) -> Parsed {
    let mut c = Cursor { b, k: 0 };
    let parse = |c: &mut Cursor| -> Option<Parsed> {
        if i == 4 {
            let (year, _) = c.num(4, 4)?;
            c.eat(b'/');
            let (month, _) = c.num(1, 2)?;
            if !c.eat(b'/') {
                return None;
            }
            let (day, _) = c.num(1, 2)?;
            let (mut hour, mut min, mut sec, mut nsec) = (0, 0, 0, 0);
            if c.eat(b' ') {
                (hour, min, sec, nsec) = c.time(false, true)?;
            }
            if !c.done() {
                return None;
            }
            return Some(civil(year, month, day, hour, min, sec, nsec, 0));
        }
        let (month, _) = c.num(1, 2)?;
        if !c.eat(b'/') {
            return None;
        }
        let (day, _) = c.num(1, 2)?;
        if !c.eat(b'/') {
            return None;
        }
        let year = match c.num(2, 4)? {
            (y, 4) => y,
            (y, 2) => two_digit_year(y),
            _ => return None,
        };
        let (mut hour, mut min, mut sec, mut nsec) = (0, 0, 0, 0);
        if c.eat(b' ') {
            (hour, min, sec, nsec) = c.clock()?;
        }
        if !c.done() {
            return None;
        }
        Some(civil(year, month, day, hour, min, sec, nsec, 0))
    };
    parse(&mut c).unwrap_or(Parsed::Unsupported)
}

/// `2 Jan 2006` or `2 Jan 06` with an optional time.
fn day_month_year(b: &[u8]) -> Parsed {
    const MONTHS: [&[u8]; 12] = [
        b"jan", b"feb", b"mar", b"apr", b"may", b"jun", b"jul", b"aug", b"sep", b"oct", b"nov",
        b"dec",
    ];
    const FULL_MONTHS: [&[u8]; 12] = [
        b"january",
        b"february",
        b"march",
        b"april",
        b"may",
        b"june",
        b"july",
        b"august",
        b"september",
        b"october",
        b"november",
        b"december",
    ];
    let mut c = Cursor { b, k: 0 };
    let parse = |c: &mut Cursor| -> Option<Parsed> {
        let (day, _) = c.num(1, 2)?;
        if !c.eat(b' ') {
            return None;
        }
        let name = c.b.get(c.k..c.k + 3)?.to_ascii_lowercase();
        let month = MONTHS.iter().position(|m| *m == name)? as i64 + 1;
        c.k += 3;
        // A full month name (with no time after the year).
        let rest = &FULL_MONTHS[month as usize - 1][3..];
        let full = !rest.is_empty()
            && c.b
                .get(c.k..c.k + rest.len())
                .map(<[u8]>::to_ascii_lowercase)
                == Some(rest.to_vec());
        if full {
            c.k += rest.len();
        }
        if !c.eat(b' ') {
            return None;
        }
        let year = match c.num(2, 4)? {
            (y, 4) => y,
            (y, 2) => two_digit_year(y),
            _ => return None,
        };
        let (mut hour, mut min, mut sec) = (0, 0, 0);
        if !full && (c.eat_str(b", ") || c.eat(b' ')) {
            (hour, min, sec, _) = c.time(false, false)?;
        }
        if !c.done() {
            return None;
        }
        Some(civil(year, month, day, hour, min, sec, 0, 0))
    };
    parse(&mut c).unwrap_or(Parsed::Unsupported)
}

/// `Jan 2, 2006`, `Jan 2, 06`, `Jan 2 2006` or `Jan 2 06` (with a
/// three-letter month), or `January 2, 2006` or `January 2 2006` (with a
/// full month name), optionally followed by a time ([`Cursor::clock`]).
/// Other layouts that start with a word
/// are unsupported, since ParseAny's handling of them (weekdays, times,
/// day suffixes like `2nd`, and day numbers of more than two digits) isn't
/// ported.
fn month_day_year(b: &[u8]) -> Parsed {
    const MONTHS: [&[u8]; 12] = [
        b"january",
        b"february",
        b"march",
        b"april",
        b"may",
        b"june",
        b"july",
        b"august",
        b"september",
        b"october",
        b"november",
        b"december",
    ];
    let mut c = Cursor { b, k: 0 };
    let parse = |c: &mut Cursor| -> Option<Parsed> {
        let n = c.b.iter().take_while(|c| c.is_ascii_alphabetic()).count();
        let word = c.b[..n].to_ascii_lowercase();
        // ParseAny takes a word of three letters for a month abbreviation
        // and a longer one for a full month name.
        let month = if n == 3 {
            MONTHS.iter().position(|m| m[..3] == word[..])?
        } else {
            MONTHS.iter().position(|m| *m == word)?
        } as i64
            + 1;
        c.k = n;
        if !c.eat(b' ') {
            return None;
        }
        let (day, _) = c.num(1, 2)?;
        let comma = c.eat(b',');
        if !c.eat(b' ') {
            return None;
        }
        let year = match c.num(2, 4)? {
            (y, 4) => y,
            // A two-digit year goes only with a month abbreviation here.
            (y, 2) if n == 3 => two_digit_year(y),
            _ => return None,
        };
        let (mut hour, mut min, mut sec, mut nsec) = (0, 0, 0, 0);
        // A time follows the year after a space, or, if a comma follows
        // the day, after a comma and a space too.
        if !c.done() && (comma && c.eat_str(b", ") || c.eat(b' ')) {
            (hour, min, sec, nsec) = c.clock()?;
        }
        if !c.done() {
            return None;
        }
        Some(civil(year, month, day, hour, min, sec, nsec, 0))
    };
    parse(&mut c).unwrap_or(Parsed::Unsupported)
}

/// Go's `time.Parse` of a two-digit year.
fn two_digit_year(y: i64) -> i64 {
    if y >= 69 { 1900 + y } else { 2000 + y }
}

/// The time of a date and time in UTC less `offset` seconds, or `Fail`
/// for a field out of range as Go's `time.Parse` checks them.
#[allow(clippy::too_many_arguments)]
fn civil(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    min: i64,
    sec: i64,
    nsec: i64,
    offset: i64,
) -> Parsed {
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in(month, year)
        || hour > 23
        || min > 59
        || sec > 59
    {
        return Parsed::Fail;
    }
    let days = days_from_civil(year, month, day);
    let secs = i128::from(days) * 86_400 + i128::from(hour * 3600 + min * 60 + sec - offset);
    let ns = secs * 1_000_000_000 + i128::from(nsec);
    match i64::try_from(ns) {
        Ok(ns) => Parsed::Time(ns),
        Err(_) => Parsed::Overflow,
    }
}

fn days_in(month: i64, year: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Parsed {
        parse_any(s.as_bytes())
    }

    #[test]
    fn layouts() {
        // Expected values are from Go's dateparse.ParseAny.
        assert_eq!(
            t("2023-10-19T23:11:20.999803Z"),
            Parsed::Time(1697757080999803000)
        );
        assert_eq!(
            t("2015-03-05T16:07:13.154566+0100"),
            Parsed::Time(1425568033154566000)
        );
        assert_eq!(
            t("2015-03-05T16:07:13.154566+01:00"),
            Parsed::Time(1425568033154566000)
        );
        assert_eq!(
            t("2006-01-02T15:04:05+01"),
            Parsed::Time(1136210645000000000)
        );
        assert_eq!(t("2006-1-2"), Parsed::Time(1136160000000000000));
        assert_eq!(t("2006-01-02T15:4"), Parsed::Time(1136214240000000000));
        assert_eq!(
            t("2006-01-02T15:04:05.1234567891Z"),
            Parsed::Time(1136214245123456789)
        );
        assert_eq!(t("1/2/2020"), Parsed::Time(1577923200000000000));
        assert_eq!(t("1/2/20"), Parsed::Time(1577923200000000000));
        assert_eq!(t("1/2/2020 10:11"), Parsed::Time(1577959860000000000));
        assert_eq!(t("2020/01/02"), Parsed::Time(1577923200000000000));
        assert_eq!(t("12 Feb 2006 19:17"), Parsed::Time(1139771820000000000));
        assert_eq!(
            t("12 FEB 2006, 19:17:22"),
            Parsed::Time(1139771842000000000)
        );
        assert_eq!(t("12 Feb 06"), Parsed::Time(1139702400000000000));
        assert_eq!(t("2006"), Parsed::Time(1136073600000000000));
        assert_eq!(t("2006/01/02 15:04"), Parsed::Time(1136214240000000000));
        assert_eq!(
            t("2006/1/2 15:04:05.123"),
            Parsed::Time(1136214245123000000)
        );
        assert_eq!(
            t("2006-01-02 15:04:05 +01:00"),
            Parsed::Time(1136210645000000000)
        );
        assert_eq!(
            t("2006-01-02 15:04:05 -0700"),
            Parsed::Time(1136239445000000000)
        );
        assert_eq!(
            t("2006-01-02 15:04:05 UTC"),
            Parsed::Time(1136214245000000000)
        );
        assert_eq!(
            t("2006-01-02T15:04:05 UTC"),
            Parsed::Time(1136214245000000000)
        );
        assert_eq!(t("12 february 2006"), Parsed::Time(1139702400000000000));
        assert_eq!(t("12 FEBRUARY 2006"), Parsed::Time(1139702400000000000));
        assert_eq!(t("2 May 2006"), Parsed::Time(1146528000000000000));
        assert_eq!(t("Jun 1, 2025"), Parsed::Time(1748736000000000000));
        assert_eq!(t("jUn 12, 2025"), Parsed::Time(1749686400000000000));
        assert_eq!(t("Jun 01 2025"), Parsed::Time(1748736000000000000));
        assert_eq!(t("Jun 1, 25"), Parsed::Time(1748736000000000000));
        assert_eq!(t("Jun 1 25"), Parsed::Time(1748736000000000000));
        assert_eq!(t("Jun 1, 69"), Parsed::Time(-18489600000000000));
        assert_eq!(t("Feb 12 2006"), Parsed::Time(1139702400000000000));
        assert_eq!(t("Feb 29, 2024"), Parsed::Time(1709164800000000000));
        assert_eq!(t("May 1 2025"), Parsed::Time(1746057600000000000));
        assert_eq!(t("June 1 2025"), Parsed::Time(1748736000000000000));
        assert_eq!(t("JUNE 01, 2025"), Parsed::Time(1748736000000000000));
        assert_eq!(t("September 30, 2025"), Parsed::Time(1759190400000000000));
        assert_eq!(t("December 31, 1969"), Parsed::Time(-86400000000000));
        // Times after a month-first date, as Go gives them (the first
        // two are the book's cast.md and bucket.md examples).
        let at = |s: &str, date: &str| {
            assert_eq!(
                t(s),
                Parsed::Time(match t(date) {
                    Parsed::Time(ns) => ns,
                    p => panic!("{date}: {p:?}"),
                }),
                "{s}"
            )
        };
        at("May 8, 2009 5:57:51 PM", "2009-05-08T17:57:51Z");
        at("5/26/2020 3:27pm", "2020-05-26T15:27:00Z");
        at("Jun 1, 2025 10:00", "2025-06-01T10:00:00Z");
        at("May 8 2009 5:57:51PM", "2009-05-08T17:57:51Z");
        at("May 8, 2009, 3:27 pm", "2009-05-08T15:27:00Z");
        at("May 8 09 9:5:7", "2009-05-08T09:05:07Z");
        at("June 1, 2025 12:05 AM", "2025-06-01T00:05:00Z");
        at("oct 7, 1970 12:05AM", "1970-10-07T00:05:00Z");
        at("5/26/20 12:05am", "2020-05-26T12:05:00Z");
        at("5/26/20 12:05 am", "2020-05-26T12:05:00Z");
        at("5/26/20 13:00 PM", "2020-05-26T13:00:00Z");
        at("5/26/20 0:05 PM", "2020-05-26T12:05:00Z");
        at("5/26/2020 5:57:51.123 PM", "2020-05-26T17:57:51.123Z");
        at("05/26/2020 15:27:01", "2020-05-26T15:27:01Z");
        assert_eq!(t("20060102150405"), Parsed::Time(1136214245000000000));
        assert_eq!(t("1332151919"), Parsed::Time(1332151919000000000));
        assert_eq!(t("1332151919000"), Parsed::Time(1332151919000000000));
        assert_eq!(t("1499979795437000"), Parsed::Time(1499979795437000000));
        assert_eq!(t("1499979655583057426"), Parsed::Time(1499979655583057426));
    }

    #[test]
    fn failures() {
        for s in [
            "",
            "123",
            "12345",
            "200601021504",
            "1e5",
            "1e18",
            "20060230",
            "-1e9",
            ".5",
            "foo",
            "inf",
            "January",
            "31/12/2020",
            "2006-02-30",
            "2006-01-02T25:04:05Z",
            "1,5",
            "Feb 29, 2023",
            "May 8, 2009 24:00",
            "5/26/20 23:60",
            "5/26/20 12:00:60",
            "Jun 0, 2025",
        ] {
            assert_eq!(t(s), Parsed::Fail, "{s}");
        }
        for s in [
            "0000",
            "9999999999999",
            "9999999999999999999",
            "2300-01-01",
            "Apr 12, 2262",
        ] {
            assert_eq!(t(s), Parsed::Overflow, "{s}");
        }
        for s in [
            "1.5",
            "1:2",
            "Jun 001, 2025",
            "Juni 1, 2025",
            "Sept 1, 2025",
            "Mon Jan 2 15:04:05 2006",
            "May 8, 2009 9:05 P",
            "May 8, 2009 9:05 Pm",
            "May 8, 2009 9:05  PM",
            "May 8, 2009 9:05 PM ",
            "May 8, 2009 9:05.5",
            "May 8, 2009 10:11:59 UTC",
            "5/26/20 10:11:59 +0100",
            "May 8 2009, 5:57",
            "May 8 17:57:51 2009",
            "June 1, 2025 9:05Am",
            "2006-01-02T15:04:05Z07:00",
            "2006-01-02T15:04:05 PST",
            "2006-01-02 15",
            "12 February 2006 19:17",
            "12 Februar 2006",
            "１２",
        ] {
            assert_eq!(t(s), Parsed::Unsupported, "{s}");
        }
    }
}
