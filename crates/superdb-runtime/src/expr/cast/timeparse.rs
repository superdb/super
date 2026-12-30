//! Go's `time.Parse`, for the layouts [`super::dateparse`] makes.

use std::ops::RangeInclusive;

use super::dateparse::Parsed;

pub(super) const LONG_MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

const LONG_DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// The days before each month of a year that isn't a leap year.
const DAYS_BEFORE: [i64; 13] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 365];

/// An element of a layout.  `fixed` numbers have a leading zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Std {
    LongMonth,
    Month,
    NumMonth {
        fixed: bool,
    },
    LongWeekDay,
    WeekDay,
    Day {
        fixed: bool,
    },
    UnderDay,
    YearDay {
        fixed: bool,
    },
    LongYear,
    Year,
    Hour,
    Hour12 {
        fixed: bool,
    },
    Minute {
        fixed: bool,
    },
    Second {
        fixed: bool,
    },
    /// `PM` or `pm`.
    Pm {
        upper: bool,
    },
    /// `MST`.
    Zone,
    /// `-0700` and the like, or `Z0700` and the like if `z`.
    Offset {
        z: bool,
        form: OffsetForm,
    },
    /// `.000`, with the number of zeros.
    Frac0(usize),
    /// `.999`.
    Frac9,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OffsetForm {
    Hour,
    HourMin,
    HourColonMin,
    HourMinSec,
    HourColonMinColonSec,
}

/// Go's `nextStdChunk`: the first element in the layout and the positions
/// where it starts and ends.
fn next_std(layout: &[u8]) -> Option<(usize, Std, usize)> {
    (0..layout.len()).find_map(|i| {
        let b = &layout[i..];
        let (std, n) = match b[0] {
            b'J' if b.starts_with(b"January") => (Std::LongMonth, 7),
            b'J' if b.starts_with(b"Jan") && !lowercase_at(b, 3) => (Std::Month, 3),
            b'M' if b.starts_with(b"Monday") => (Std::LongWeekDay, 6),
            b'M' if b.starts_with(b"Mon") && !lowercase_at(b, 3) => (Std::WeekDay, 3),
            b'M' if b.starts_with(b"MST") => (Std::Zone, 3),
            b'0' => match b.get(1)? {
                b'1' => (Std::NumMonth { fixed: true }, 2),
                b'2' => (Std::Day { fixed: true }, 2),
                b'3' => (Std::Hour12 { fixed: true }, 2),
                b'4' => (Std::Minute { fixed: true }, 2),
                b'5' => (Std::Second { fixed: true }, 2),
                b'6' => (Std::Year, 2),
                b'0' if b.get(2) == Some(&b'2') => (Std::YearDay { fixed: true }, 3),
                _ => return None,
            },
            b'1' if b.get(1) == Some(&b'5') => (Std::Hour, 2),
            b'1' => (Std::NumMonth { fixed: false }, 1),
            b'2' if b.starts_with(b"2006") => (Std::LongYear, 4),
            b'2' => (Std::Day { fixed: false }, 1),
            // The _ of _2006 is text.
            b'_' if b.starts_with(b"_2") && !b.starts_with(b"_2006") => (Std::UnderDay, 2),
            b'_' if b.starts_with(b"__2") => (Std::YearDay { fixed: false }, 3),
            b'3' => (Std::Hour12 { fixed: false }, 1),
            b'4' => (Std::Minute { fixed: false }, 1),
            b'5' => (Std::Second { fixed: false }, 1),
            b'P' if b.starts_with(b"PM") => (Std::Pm { upper: true }, 2),
            b'p' if b.starts_with(b"pm") => (Std::Pm { upper: false }, 2),
            c @ (b'-' | b'Z') => {
                let (form, n) = [
                    (OffsetForm::HourMinSec, &b"070000"[..]),
                    (OffsetForm::HourColonMinColonSec, b"07:00:00"),
                    (OffsetForm::HourMin, b"0700"),
                    (OffsetForm::HourColonMin, b"07:00"),
                    (OffsetForm::Hour, b"07"),
                ]
                .into_iter()
                .find(|(_, text)| b[1..].starts_with(text))
                .map(|(form, text)| (form, 1 + text.len()))?;
                (Std::Offset { z: c == b'Z', form }, n)
            }
            b'.' | b',' => {
                let c = *b.get(1).filter(|c| matches!(c, b'0' | b'9'))?;
                let n = b[1..].iter().take_while(|d| **d == c).count();
                if digit_at(b, 1 + n) {
                    return None;
                }
                let std = if c == b'0' { Std::Frac0(n) } else { Std::Frac9 };
                (std, 1 + n)
            }
            _ => return None,
        };
        Some((i, std, i + n))
    })
}

fn lowercase_at(b: &[u8], i: usize) -> bool {
    b.get(i).is_some_and(u8::is_ascii_lowercase)
}

fn digit_at(b: &[u8], i: usize) -> bool {
    b.get(i).is_some_and(u8::is_ascii_digit)
}

/// Go's `time.Parse(layout, value)` followed by `Time.UnixNano`.  A time with
/// the name of a zone but no offset is taken as UTC.  Go does that too, but
/// for the names of the local time zone, whose offset it uses ("cast: a time
/// zone's name is ignored" in port/DIVERGENCES.md).
pub(super) fn parse(layout: &[u8], value: &[u8]) -> Parsed {
    match (Parser { value }).parse(layout) {
        Some(t) => t.parsed().unwrap_or(Parsed::Fail),
        None => Parsed::Fail,
    }
}

struct Parser<'a> {
    /// What's left of the value.
    value: &'a [u8],
}

impl<'a> Parser<'a> {
    fn parse(&mut self, mut layout: &[u8]) -> Option<Civil> {
        let mut t = Civil::default();
        let (mut month, mut day, mut yday) = (None, None, None);
        let (mut am, mut pm) = (false, false);
        while let Some((start, std, end)) = next_std(layout) {
            self.skip(&layout[..start])?;
            layout = &layout[end..];
            match std {
                Std::LongMonth => month = Some(self.name(&LONG_MONTHS, usize::MAX)?),
                Std::Month => month = Some(self.name(&LONG_MONTHS, 3)?),
                Std::NumMonth { fixed } => month = Some(self.num(fixed, 1..=12)?),
                Std::LongWeekDay => {
                    self.name(&LONG_DAYS, usize::MAX)?;
                }
                Std::WeekDay => {
                    self.name(&LONG_DAYS, 3)?;
                }
                Std::Day { fixed } => day = Some(self.num(fixed, 0..=99)?),
                Std::UnderDay => {
                    self.eat(b' ');
                    day = Some(self.num(false, 0..=99)?);
                }
                Std::YearDay { fixed } => {
                    if !fixed {
                        self.eat(b' ');
                        self.eat(b' ');
                    }
                    let n = self.digits().min(3);
                    if n == 0 || fixed && n != 3 {
                        return None;
                    }
                    yday = Some(atoi(self.take(n)?)?);
                }
                Std::LongYear => {
                    if !digit_at(self.value, 0) {
                        return None;
                    }
                    t.year = atoi(self.take(4)?)?;
                }
                Std::Year => {
                    let y = atoi(self.take(2)?)?;
                    t.year = if y >= 69 { 1900 + y } else { 2000 + y };
                }
                Std::Hour => t.hour = self.num(false, 0..=23)?,
                Std::Hour12 { fixed } => t.hour = self.num(fixed, 0..=12)?,
                Std::Minute { fixed } => t.min = self.num(fixed, 0..=59)?,
                Std::Second { fixed } => {
                    t.sec = self.num(fixed, 0..=59)?;
                    // A fraction may follow though the layout has none.
                    if matches!(self.value.first(), Some(b'.' | b','))
                        && digit_at(self.value, 1)
                        && !matches!(next_std(layout), Some((_, Std::Frac0(_) | Std::Frac9, _)))
                    {
                        t.nsec = self.fraction()?;
                    }
                }
                Std::Pm { upper } => {
                    let text = self.take(2)?;
                    let text = if upper {
                        text
                    } else if text.iter().all(u8::is_ascii_lowercase) {
                        &text.to_ascii_uppercase()
                    } else {
                        return None;
                    };
                    match text {
                        b"PM" => pm = true,
                        b"AM" => am = true,
                        _ => return None,
                    }
                }
                Std::Zone => {
                    let name = self.take(zone_name(self.value)?)?;
                    t.utc |= name == b"UTC";
                }
                Std::Offset { z: true, .. } if self.eat(b'Z') => t.utc = true,
                Std::Offset { form, .. } => t.offset = self.offset(form)?,
                Std::Frac0(n) => {
                    let text = self.take(1 + n)?;
                    if !matches!(text[0], b'.' | b',') {
                        return None;
                    }
                    let digits = &text[1..text.len().min(10)];
                    if !digits.iter().all(u8::is_ascii_digit) {
                        return None;
                    }
                    t.nsec = nanoseconds(digits);
                }
                Std::Frac9 => {
                    if matches!(self.value.first(), Some(b'.' | b',')) && digit_at(self.value, 1) {
                        t.nsec = self.fraction()?;
                    }
                }
            }
        }
        self.skip(layout)?;
        if !self.value.is_empty() {
            return None;
        }
        if pm && t.hour < 12 {
            t.hour += 12;
        } else if am && t.hour == 12 {
            t.hour = 0;
        }
        (t.month, t.day) = match yday {
            Some(yday) => {
                let (m, d) = month_day(yday, t.year)?;
                if month.is_some_and(|month| month != m) || day.is_some_and(|day| day != d) {
                    return None;
                }
                (m, d)
            }
            None => (month.unwrap_or(1), day.unwrap_or(1)),
        };
        Some(t)
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (text, rest) = self.value.split_at_checked(n)?;
        self.value = rest;
        Some(text)
    }

    fn eat(&mut self, c: u8) -> bool {
        let eat = self.value.first() == Some(&c);
        if eat {
            self.value = &self.value[1..];
        }
        eat
    }

    /// The number of digits that the value starts with.
    fn digits(&self) -> usize {
        self.value.iter().take_while(|c| c.is_ascii_digit()).count()
    }

    /// Go's `getnum`: a number in `range` of two digits, or of one unless
    /// `fixed`.
    fn num(&mut self, fixed: bool, range: RangeInclusive<i64>) -> Option<i64> {
        let n = self.digits().min(2);
        if n == 0 || fixed && n == 1 {
            return None;
        }
        atoi(self.take(n)?).filter(|v| range.contains(v))
    }

    /// Go's `lookup`: the number, from 1, of the first of `names`, cut to
    /// `len` letters, that the value starts with.
    fn name(&mut self, names: &[&str], len: usize) -> Option<i64> {
        let (i, n) = names.iter().enumerate().find_map(|(i, name)| {
            let name = &name.as_bytes()[..name.len().min(len)];
            self.value
                .get(..name.len())?
                .eq_ignore_ascii_case(name)
                .then_some((i, name.len()))
        })?;
        self.take(n)?;
        Some(i as i64 + 1)
    }

    /// Go's `skip`: the text of the layout before an element, whose spaces
    /// stand for any number of spaces.
    fn skip(&mut self, mut text: &[u8]) -> Option<()> {
        while let Some(&c) = text.first() {
            if c == b' ' {
                if self.value.first().is_some_and(|c| *c != b' ') {
                    return None;
                }
                while self.eat(b' ') {}
                while let Some(rest) = text.strip_prefix(b" ") {
                    text = rest;
                }
                continue;
            }
            if !self.eat(c) {
                return None;
            }
            text = &text[1..];
        }
        Some(())
    }

    /// A fraction of a second of any number of digits, in nanoseconds.
    fn fraction(&mut self) -> Option<i64> {
        self.take(1)?;
        let n = self.digits();
        self.take(n).map(nanoseconds)
    }

    /// An offset from UTC in seconds.
    fn offset(&mut self, form: OffsetForm) -> Option<i64> {
        let sign = match self.take(1)? {
            b"+" => 1,
            b"-" => -1,
            _ => return None,
        };
        let colon = matches!(
            form,
            OffsetForm::HourColonMin | OffsetForm::HourColonMinColonSec
        );
        // Go allows 24 hours, 60 minutes and 60 seconds.
        let hour = self.num(true, 0..=24)?;
        let (mut min, mut sec) = (0, 0);
        if form != OffsetForm::Hour {
            if colon && !self.eat(b':') {
                return None;
            }
            min = self.num(true, 0..=60)?;
        }
        if matches!(
            form,
            OffsetForm::HourMinSec | OffsetForm::HourColonMinColonSec
        ) {
            if colon && !self.eat(b':') {
                return None;
            }
            sec = self.num(true, 0..=60)?;
        }
        Some(sign * ((hour * 60 + min) * 60 + sec))
    }
}

/// Go's `atoi` for the few digits of a time's parts, which may have a sign.
fn atoi(b: &[u8]) -> Option<i64> {
    let (sign, digits) = match b {
        [b'-', digits @ ..] => (-1, digits),
        [b'+', digits @ ..] => (1, digits),
        _ => (1, b),
    };
    digits
        .iter()
        .try_fold(0, |v, c| {
            c.is_ascii_digit().then(|| v * 10 + i64::from(c - b'0'))
        })
        .map(|v| sign * v)
}

/// The nanoseconds of the digits of a fraction of a second.  Go ignores
/// digits after the ninth.
pub(super) fn nanoseconds(digits: &[u8]) -> i64 {
    (0..9).fold(0, |v, i| {
        v * 10 + digits.get(i).map_or(0, |c| i64::from(c - b'0'))
    })
}

/// Go's `parseTimeZone`: the length of the name of a time zone.
fn zone_name(b: &[u8]) -> Option<usize> {
    if b.starts_with(b"UTC") {
        return Some(3);
    }
    if b.starts_with(b"ChST") || b.starts_with(b"MeST") {
        return Some(4);
    }
    if let Some(rest) = b.strip_prefix(b"GMT") {
        return Some(3 + signed_offset(rest));
    }
    if matches!(b.first(), Some(b'+' | b'-')) && b.len() >= 3 {
        return Some(signed_offset(b)).filter(|n| *n > 0);
    }
    let upper = b.iter().take_while(|c| c.is_ascii_uppercase()).count();
    match upper {
        5 if b[4] == b'T' => Some(5),
        4 if b[3] == b'T' || b.starts_with(b"WITA") => Some(4),
        3 => Some(3),
        _ => None,
    }
}

/// Go's `parseSignedOffset`: the length of an offset in hours, or 0.
fn signed_offset(b: &[u8]) -> usize {
    let Some((b'+' | b'-', rest)) = b.split_first() else {
        return 0;
    };
    let n = rest.iter().take_while(|c| c.is_ascii_digit()).count();
    let hours = rest[..n].iter().fold(0u64, |v, c| {
        v.saturating_mul(10).saturating_add(u64::from(c - b'0'))
    });
    if n == 0 || hours > 23 { 0 } else { 1 + n }
}

/// The month and day of a day of the year.
fn month_day(mut yday: i64, year: i64) -> Option<(i64, i64)> {
    if is_leap(year) {
        if yday == 31 + 29 {
            return Some((2, 29));
        }
        if yday > 31 + 29 {
            yday -= 1;
        }
    }
    if !(1..=365).contains(&yday) {
        return None;
    }
    let month = DAYS_BEFORE.partition_point(|before| *before < yday);
    Some((month as i64, yday - DAYS_BEFORE[month - 1]))
}

fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// The parts of a time.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Civil {
    pub year: i64,
    pub month: i64,
    pub day: i64,
    pub hour: i64,
    pub min: i64,
    pub sec: i64,
    pub nsec: i64,
    /// Seconds east of UTC.
    pub offset: i64,
    /// Whether the time is in UTC whatever `offset` is.
    pub utc: bool,
}

impl Civil {
    /// The time, or `None` if a part is out of range.
    pub fn parsed(&self) -> Option<Parsed> {
        let &Civil {
            year, month, day, ..
        } = self;
        if !(1..=12).contains(&month) || self.hour > 23 || self.min > 59 || self.sec > 59 {
            return None;
        }
        let days_in = DAYS_BEFORE[month as usize] - DAYS_BEFORE[month as usize - 1]
            + i64::from(month == 2 && is_leap(year));
        if !(1..=days_in).contains(&day) {
            return None;
        }
        let offset = if self.utc { 0 } else { self.offset };
        let secs = days_from_civil(year, month, day) * 86_400
            + (self.hour * 60 + self.min) * 60
            + self.sec
            - offset;
        let ns = i128::from(secs) * 1_000_000_000 + i128::from(self.nsec);
        Some(i64::try_from(ns).map_or(Parsed::Overflow, Parsed::Time))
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
