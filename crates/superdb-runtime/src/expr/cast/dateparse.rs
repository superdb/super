//! `github.com/araddon/dateparse`'s `ParseAny`, which casting a string to a
//! timestamp, SQL's `DATE` and `TIMESTAMP` literals and the infer operator
//! use.
//!
//! `ParseAny` reads a string with a state machine that overwrites a copy of
//! the string with the reference time of Go's `time.Parse`, and then parses
//! the string with that copy as the layout (see [`super::timeparse`]).  What
//! it doesn't overwrite stays in the layout, where it can still act as one of
//! the reference time's elements.  So which strings parse, and as what,
//! follows from the details of both, and the states here are Go's.

use superdb_regexp::unicode::{is_digit, is_letter};

use super::timeparse::{self, Civil, nanoseconds};

/// The result of [`parse_any`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parsed {
    /// The time in nanoseconds since the Unix epoch.
    Time(i64),
    /// `ParseAny` fails.
    Fail,
    /// `ParseAny` parses a time that's out of the range of a timestamp,
    /// whose nanoseconds Go's `Time.UnixNano` wraps.  This includes every
    /// time without a year, which is in year 0.
    Overflow,
}

/// Go's `dateparse.ParseAny(s)` followed by `Time.UnixNano`.
pub fn parse_any(s: &[u8]) -> Parsed {
    if let Some(ns) = iso(s) {
        return ns;
    }
    parse_any_layout(s)
}

/// [`parse_any`] without the fast path.
fn parse_any_layout(mut s: &[u8]) -> Parsed {
    // ParseAny starts over after a weekday.
    while s.len() > 3 && s[3] == b' ' && is_day(&s[..3]) {
        s = &s[4..];
    }
    let mut s = s.to_vec();
    loop {
        let mut p = Parser::new(s);
        match p.run() {
            Ok(parsed) => return parsed,
            Err(Stop::Fail) => return Parsed::Fail,
            Err(Stop::Restart(t)) => s = t,
        }
    }
}

fn is_day(b: &[u8]) -> bool {
    [b"mon", b"tue", b"wed", b"thu", b"fri", b"sat", b"sun"]
        .iter()
        .any(|d| b.eq_ignore_ascii_case(*d))
}

fn is_month_full(b: &[u8]) -> bool {
    timeparse::LONG_MONTHS
        .iter()
        .any(|m| b.eq_ignore_ascii_case(m.as_bytes()))
}

/// Go's `utf8.DecodeRune` of a string that isn't empty.
fn decode_rune(b: &[u8]) -> (char, usize) {
    if b[0].is_ascii() {
        return (char::from(b[0]), 1);
    }
    (2..=b.len().min(4))
        .find_map(|n| Some((std::str::from_utf8(&b[..n]).ok()?.chars().next()?, n)))
        .unwrap_or((char::REPLACEMENT_CHARACTER, 1))
}

/// Why [`Parser::run`] stops without a time.
enum Stop {
    Fail,
    /// Go calls `parseTime` again with this string.
    Restart(Vec<u8>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Date {
    Start,
    Digit,
    DigitSt,
    YearDash,
    YearDashAlphaDash,
    YearDashDash,
    YearDashDashWs,
    YearDashDashT,
    YearDashDashOffset,
    DigitDash,
    DigitDashAlpha,
    DigitDashAlphaDash,
    DigitDot,
    DigitDotDot,
    DigitSlash,
    DigitYearSlash,
    DigitSlashAlpha,
    DigitColon,
    DigitChineseYear,
    DigitChineseYearWs,
    DigitWs,
    DigitWsMoYear,
    DigitWsMolong,
    Alpha,
    AlphaWs,
    AlphaWsDigit,
    AlphaWsDigitMore,
    AlphaWsDigitMoreWs,
    AlphaWsDigitMoreWsYear,
    AlphaWsMonth,
    AlphaWsDigitYearmaybe,
    AlphaWsMonthMore,
    AlphaWsMonthSuffix,
    AlphaWsMore,
    AlphaWsAlpha,
    AlphaPeriodWsDigit,
    WeekdayComma,
    WeekdayAbbrevComma,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Time {
    Ignore,
    Start,
    Ws,
    WsAlpha,
    WsAlphaWs,
    WsAlphaZoneOffset,
    WsAlphaZoneOffsetWs,
    WsAlphaZoneOffsetWsYear,
    WsAlphaZoneOffsetWsExtra,
    WsAmPmMaybe,
    WsAmPm,
    WsOffset,
    WsOffsetWs,
    WsOffsetColon,
    WsOffsetColonAlpha,
    WsYear,
    Offset,
    OffsetColon,
    Period,
    PeriodOffset,
    PeriodOffsetColon,
    PeriodOffsetColonWs,
    PeriodWs,
    PeriodWsAlpha,
    PeriodWsOffset,
    PeriodWsOffsetWsAlpha,
    PeriodWsOffsetColon,
    PeriodWsOffsetColonAlpha,
    Z,
}

/// Go's `parser`.  The fields that end in `i` are the positions in the
/// string of the parts of the time (0 if not known), and those that end in
/// `len` are their lengths.
struct Parser {
    date: Date,
    time: Time,
    /// The string, of which `end` bytes are parsed.
    s: Vec<u8>,
    end: usize,
    /// The layout, which starts as a copy of the string.
    layout: Vec<u8>,
    /// The length of the full month name the string starts with, or 0.
    full_month: usize,
    skip: usize,
    extra: usize,
    part1_len: usize,
    yeari: usize,
    yearlen: usize,
    moi: usize,
    molen: usize,
    dayi: usize,
    daylen: usize,
    houri: usize,
    hourlen: usize,
    mini: usize,
    minlen: usize,
    seci: usize,
    seclen: usize,
    msi: usize,
    mslen: usize,
    offseti: usize,
    tzi: usize,
}

impl Parser {
    fn new(s: Vec<u8>) -> Parser {
        Parser {
            date: Date::Start,
            time: Time::Ignore,
            end: s.len(),
            layout: s.clone(),
            s,
            full_month: 0,
            skip: 0,
            extra: 0,
            part1_len: 0,
            yeari: 0,
            yearlen: 0,
            moi: 0,
            molen: 0,
            dayi: 0,
            daylen: 0,
            houri: 0,
            hourlen: 0,
            mini: 0,
            minlen: 0,
            seci: 0,
            seclen: 0,
            msi: 0,
            mslen: 0,
            offseti: 0,
            tzi: 0,
        }
    }

    /// Go's `parseTime` followed by `parser.parse`.
    fn run(&mut self) -> Result<Parsed, Stop> {
        let mut i = self.scan_date()?;
        self.coalesce_date(i);
        if self.time == Time::Start {
            // Skip the character that ended the date and any spaces.
            if i < self.s.len() {
                i += 1;
            }
            while self.s.get(i) == Some(&b' ') {
                i += 1;
            }
            i = self.scan_time(i)?;
            self.end_time(i)?;
            self.coalesce_time(i);
        }
        if self.date == Date::Digit
            && let Some(parsed) = self.digits()?
        {
            return Ok(parsed);
        }
        self.end_date(i)?;
        let mut s = &self.s[..self.end];
        if self.full_month > 0 && self.moi == 0 {
            let rest = self.layout.split_off(self.full_month);
            self.layout = [b"January", &rest[..]].concat();
        }
        let mut layout = &self.layout[..];
        if self.skip > 0 && layout.len() > self.skip {
            layout = &layout[self.skip..];
            s = &s[self.skip..];
        }
        Ok(timeparse::parse(layout, s))
    }

    /// The first loop of Go's `parseTime`, over the date.  It returns the
    /// position where it stops.
    fn scan_date(&mut self) -> Result<usize, Stop> {
        let mut i = 0;
        while i < self.s.len() {
            let (r, width) = decode_rune(&self.s[i..]);
            i += width - 1;
            match self.date {
                Date::Start => {
                    if is_digit(r) {
                        self.date = Date::Digit;
                    } else if is_letter(r) {
                        self.date = Date::Alpha;
                    } else {
                        return Err(Stop::Fail);
                    }
                }
                Date::Digit => {
                    if self.first_part(r, i)? {
                        self.part1_len = i;
                    }
                }
                Date::DigitSt => {
                    // 171113 14:14:20
                    self.set(0, "060102");
                    self.time = Time::Start;
                    return Ok(i - 1);
                }
                Date::YearDash => {
                    if r == '-' {
                        self.molen = i - self.moi;
                        self.dayi = i + 1;
                        self.date = Date::YearDashDash;
                        self.set_month();
                    } else if is_letter(r) {
                        self.date = Date::YearDashAlphaDash;
                    }
                }
                Date::YearDashDash => match r {
                    '+' | '-' => {
                        // 2020-07-20+00:00
                        self.offseti = i;
                        self.daylen = i - self.dayi;
                        self.date = Date::YearDashDashOffset;
                        self.set_day();
                    }
                    ' ' | 'T' => {
                        self.daylen = i - self.dayi;
                        self.date = if r == ' ' {
                            Date::YearDashDashWs
                        } else {
                            Date::YearDashDashT
                        };
                        self.time = Time::Start;
                        self.set_day();
                        return Ok(i);
                    }
                    _ => {}
                },
                Date::YearDashDashOffset => {
                    if r == ':' {
                        self.set(self.offseti, "-07:00");
                    }
                }
                Date::YearDashAlphaDash => {
                    // 2013-Feb-03
                    if r == '-' {
                        self.molen = i - self.moi;
                        self.set(self.moi, "Jan");
                        self.dayi = i + 1;
                    }
                }
                Date::DigitDash => {
                    // 13-Feb-03
                    if !is_letter(r) {
                        return Err(Stop::Fail);
                    }
                    self.date = Date::DigitDashAlpha;
                    self.moi = i;
                }
                Date::DigitDashAlpha => {
                    if r == '-' {
                        self.molen = i - self.moi;
                        self.set(self.moi, "Jan");
                        self.yeari = i + 1;
                        self.date = Date::DigitDashAlphaDash;
                    }
                }
                Date::DigitDashAlphaDash => {
                    if r == ' ' {
                        self.day_month_year(i);
                        self.time = Time::Start;
                        return Ok(i);
                    }
                }
                Date::DigitYearSlash => match r {
                    // 2014/07/10 06:55:38.156283
                    ' ' | ':' => {
                        self.time = Time::Start;
                        if self.daylen == 0 {
                            self.daylen = i - self.dayi;
                            self.set_day();
                        }
                        return Ok(i);
                    }
                    '/' if self.molen == 0 => {
                        self.molen = i - self.moi;
                        self.set_month();
                        self.dayi = i + 1;
                    }
                    _ => {}
                },
                Date::DigitSlashAlpha => match r {
                    // 06/May/2008
                    '/' if self.molen == 0 => {
                        self.set(self.moi, "Jan");
                        self.yeari = i + 1;
                    }
                    ' ' | ':' => {
                        self.time = Time::Start;
                        if self.yearlen == 0 {
                            self.end_year(i);
                        }
                        return Ok(i);
                    }
                    _ => {}
                },
                Date::DigitSlash => match r {
                    // 3/1/2012 10:11:59
                    '/' if self.daylen == 0 => {
                        self.daylen = i - self.dayi;
                        self.set_day();
                        self.yeari = i + 1;
                    }
                    ' ' => {
                        self.time = Time::Start;
                        if self.yearlen == 0 {
                            self.end_year(i);
                        }
                        return Ok(i);
                    }
                    _ => {}
                },
                Date::DigitColon => match r {
                    // 2014:07:10 06:55:38.156283
                    // 3:1:2012 10:11:59
                    ' ' => {
                        self.time = Time::Start;
                        if self.yearlen == 0 {
                            self.end_year(i);
                        } else if self.daylen == 0 {
                            self.daylen = i - self.dayi;
                            self.set_day();
                        }
                        return Ok(i);
                    }
                    ':' if self.yearlen > 0 => {
                        if self.molen == 0 {
                            self.molen = i - self.moi;
                            self.set_month();
                            self.dayi = i + 1;
                        }
                    }
                    ':' if self.daylen == 0 => {
                        self.daylen = i - self.dayi;
                        self.set_day();
                        self.yeari = i + 1;
                    }
                    _ => {}
                },
                Date::DigitWs => {
                    // 02 Jan 2018 23:59
                    if r == ' ' {
                        self.yeari = i + 1;
                        self.dayi = 0;
                        self.daylen = self.part1_len;
                        self.set_day();
                        self.time = Time::Start;
                        if i > self.daylen + " Sep".len() {
                            self.date = Date::DigitWsMolong;
                        } else {
                            self.moi = self.daylen + 1;
                            self.molen = i - self.moi;
                            self.set(self.moi, "Jan");
                            self.date = Date::DigitWsMoYear;
                        }
                    }
                }
                Date::DigitWsMoYear => match r {
                    // 12 Feb 2006, 19:17
                    ',' => {
                        self.end_year(i);
                        return Ok(i + 1);
                    }
                    ' ' => {
                        self.end_year(i);
                        return Ok(i);
                    }
                    _ => {}
                },
                Date::DigitWsMolong | Date::DigitDotDot => {}
                Date::DigitChineseYear => {
                    if r == ' ' {
                        self.date = Date::DigitChineseYearWs;
                    }
                }
                Date::DigitDot => {
                    if r == '.' {
                        if self.moi == 0 {
                            // 3.31.2014
                            self.daylen = i - self.dayi;
                            self.yeari = i + 1;
                            self.set_day();
                        } else {
                            // 2018.09.30
                            self.molen = i - self.moi;
                            self.dayi = i + 1;
                            self.set_month();
                        }
                        self.date = Date::DigitDotDot;
                    }
                }
                Date::Alpha => match r {
                    ' ' if i > 3 => {
                        // April 8, 2009
                        if is_month_full(&self.s[..i]) {
                            self.full_month = i;
                            self.date = if self.s.len() - i < 10 {
                                Date::AlphaWsMonth
                            } else {
                                Date::AlphaWsMore
                            };
                            self.dayi = i + 1;
                        }
                    }
                    // A weekday here is left to parse_any_layout, except
                    // after a restart.
                    ' ' if is_day(&self.s[..i]) => {
                        return Err(Stop::Restart(self.s[i + 1..].to_vec()));
                    }
                    ' ' => self.date = Date::AlphaWs,
                    ',' if i == 3 => {
                        // Mon, 02 Jan 2006
                        self.date = Date::WeekdayAbbrevComma;
                        self.set(0, "Mon");
                    }
                    ',' => {
                        self.date = Date::WeekdayComma;
                        self.skip = i + 2;
                        i += 1;
                    }
                    '.' if i == 3 => {
                        // jan. 28, 2017
                        self.date = Date::AlphaPeriodWsDigit;
                        self.molen = i;
                        self.set(0, "Jan");
                    }
                    '.' if i == 4 => {
                        // sept. 28, 2017
                        self.s.remove(i - 1);
                        return Err(self.restart());
                    }
                    '.' => return Err(Stop::Fail),
                    _ => {}
                },
                Date::AlphaWs => {
                    if is_letter(r) {
                        self.set(0, "Mon");
                        self.date = Date::AlphaWsAlpha;
                        self.set(i, "Jan");
                    } else if is_digit(r) {
                        self.set(0, "Jan");
                        self.date = Date::AlphaWsDigit;
                        self.dayi = i;
                    }
                }
                Date::AlphaWsDigit => {
                    if r == ',' {
                        // oct 1, 1970
                        self.daylen = i - self.dayi;
                        self.set_day();
                        self.date = Date::AlphaWsDigitMore;
                    } else if r == ' ' {
                        self.daylen = i - self.dayi;
                        self.set_day();
                        self.yeari = i + 1;
                        self.date = Date::AlphaWsDigitYearmaybe;
                        self.time = Time::Start;
                    } else if is_letter(r) {
                        self.date = Date::AlphaWsMonthSuffix;
                        i -= 1;
                    }
                }
                Date::AlphaWsDigitYearmaybe => {
                    if r == ':' {
                        // May 8 17:57:51 2009
                        self.date = Date::AlphaWsDigit;
                        self.yeari = 0;
                        return Ok(i - 3);
                    } else if r == ' ' {
                        // May 8 2009 5:57:51 PM
                        self.end_year(i);
                        return Ok(i);
                    }
                }
                Date::AlphaWsDigitMore => {
                    if r == ' ' {
                        self.yeari = i + 1;
                        self.date = Date::AlphaWsDigitMoreWs;
                    }
                }
                Date::AlphaWsDigitMoreWs => match r {
                    // oct 7, '70
                    '\'' => self.yeari = i + 1,
                    ' ' | ',' => {
                        self.date = Date::AlphaWsDigitMoreWsYear;
                        self.end_year(i);
                        self.time = Time::Start;
                        return Ok(i);
                    }
                    _ => {}
                },
                Date::AlphaWsMonth => match r {
                    // April 8, 2009
                    ' ' | ',' => {
                        if self.daylen == 0 {
                            self.daylen = i - self.dayi;
                            self.set_day();
                        }
                    }
                    's' | 'S' | 'r' | 'R' | 't' | 'T' | 'n' | 'N' => {
                        i -= 1;
                        self.date = Date::AlphaWsMonthSuffix;
                    }
                    _ => {
                        if self.daylen > 0 && self.yeari == 0 {
                            self.yeari = i;
                        }
                    }
                },
                Date::AlphaWsMonthMore => match r {
                    // January 02, 2006, 15:04:05
                    ',' | ' ' => {
                        self.end_year(i);
                        self.time = Time::Start;
                        return Ok(if r == ',' { i + 1 } else { i });
                    }
                    _ => {}
                },
                Date::AlphaWsMonthSuffix => {
                    // April 8th, 2009
                    let next = match r.to_ascii_lowercase() {
                        't' => b'h',
                        'n' | 'r' => b'd',
                        's' => b't',
                        _ => 0,
                    };
                    if next != 0
                        && self.s.len() > i + 2
                        && self.s[i + 1].eq_ignore_ascii_case(&next)
                    {
                        self.s.drain(i..i + 2);
                        return Err(self.restart());
                    }
                }
                Date::AlphaWsMore => {
                    if r == ',' {
                        // January 02, 2006, 15:04:05
                        if self.next_is(i, b' ') {
                            self.daylen = i - self.dayi;
                            self.set_day();
                            self.yeari = i + 2;
                            self.date = Date::AlphaWsMonthMore;
                            i += 1;
                        }
                    } else if r == ' ' {
                        // January 02 2006, 15:04:05
                        self.daylen = i - self.dayi;
                        self.set_day();
                        self.yeari = i + 1;
                        self.date = Date::AlphaWsMonthMore;
                    } else if is_letter(r) {
                        // January 2nd, 2006, 15:04:05
                        self.daylen = i - self.dayi;
                        self.set_day();
                        self.date = Date::AlphaWsMonthSuffix;
                        i -= 1;
                    }
                }
                Date::AlphaPeriodWsDigit => {
                    // oct. 7, '70
                    if is_digit(r) {
                        self.date = Date::AlphaWsDigit;
                        self.dayi = i;
                    } else if r != ' ' {
                        return Err(Stop::Fail);
                    }
                }
                Date::WeekdayComma => {
                    // Monday, 02-Jan-06 15:04:05 MST
                    if self.dayi == 0 {
                        self.dayi = i;
                    }
                    if r == ' ' || r == '-' {
                        if self.moi == 0 {
                            self.moi = i + 1;
                            self.daylen = i - self.dayi;
                            self.set_day();
                        } else if self.yeari == 0 {
                            self.yeari = i + 1;
                            self.molen = i - self.moi;
                            self.set(self.moi, "Jan");
                        } else {
                            self.time = Time::Start;
                            return Ok(i);
                        }
                    }
                }
                Date::WeekdayAbbrevComma => {
                    // Mon, 02 Jan 2006 15:04:05 MST
                    if r == ' ' || r == '-' {
                        if self.dayi == 0 {
                            self.dayi = i + 1;
                        } else if self.moi == 0 {
                            self.daylen = i - self.dayi;
                            self.set_day();
                            self.moi = i + 1;
                        } else if self.yeari == 0 {
                            self.molen = i - self.moi;
                            self.set(self.moi, "Jan");
                            self.yeari = i + 1;
                        } else {
                            self.end_year(i);
                            self.time = Time::Start;
                            return Ok(i);
                        }
                    }
                }
                Date::YearDashDashWs
                | Date::YearDashDashT
                | Date::DigitChineseYearWs
                | Date::AlphaWsDigitMoreWsYear
                | Date::AlphaWsAlpha => return Ok(i),
            }
            i += 1;
        }
        Ok(i)
    }

    /// The part of [`Parser::scan_date`] for the state [`Date::Digit`].  It
    /// returns whether the character `r` at `i` ends the date's first part.
    fn first_part(&mut self, r: char, i: usize) -> Result<bool, Stop> {
        match r {
            '-' | '\u{2212}' => {
                if i == 4 {
                    // 2006-01-02
                    self.date = Date::YearDash;
                    self.yearlen = i;
                    self.moi = i + 1;
                    self.set(0, "2006");
                } else {
                    // 13-Feb-03
                    self.date = Date::DigitDash;
                }
            }
            '/' => {
                if i == 4 {
                    // 2014/02/24
                    self.date = Date::DigitYearSlash;
                    self.yearlen = i;
                    self.moi = i + 1;
                    self.set_year();
                } else if i + 2 < self.s.len() && is_letter(char::from(self.s[i + 1])) {
                    // 08/May/2005
                    self.date = Date::DigitSlashAlpha;
                    self.moi = i + 1;
                    self.daylen = 2;
                    self.dayi = 0;
                    self.set_day();
                    return Ok(false);
                } else {
                    // 03/31/2005
                    self.date = Date::DigitSlash;
                    self.molen = i;
                    self.set_month();
                    self.dayi = i + 1;
                }
            }
            ':' => {
                self.date = Date::DigitColon;
                if i == 4 {
                    self.yearlen = i;
                    self.moi = i + 1;
                    self.set_year();
                } else {
                    self.molen = i;
                    self.set_month();
                    self.dayi = i + 1;
                }
            }
            '.' => {
                // 3.31.2014
                // 2014.05
                self.date = Date::DigitDot;
                if i == 4 {
                    self.yearlen = i;
                    self.moi = i + 1;
                    self.set_year();
                } else {
                    self.molen = i;
                    self.set_month();
                    self.dayi = i + 1;
                }
            }
            ' ' => {
                if i == 6 {
                    self.date = Date::DigitSt;
                } else {
                    // 18 January 2018
                    self.date = Date::DigitWs;
                    self.daylen = i;
                }
            }
            '年' => self.date = Date::DigitChineseYear,
            ',' => return Err(Stop::Fail),
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The second loop of Go's `parseTime`, over the time from `i`.  It
    /// returns the position where it stops.
    fn scan_time(&mut self, mut i: usize) -> Result<usize, Stop> {
        while i < self.s.len() {
            // Go reads bytes as runes here.
            let r = char::from(self.s[i]);
            match self.time {
                Time::Start => {
                    if self.houri == 0 {
                        self.houri = i;
                    }
                    match r {
                        ',' => {
                            // 08:20:13,787
                            self.s[i] = b'.';
                            return Err(self.restart());
                        }
                        '-' | '+' => {
                            // 03:21:51+00:00
                            self.time = Time::Offset;
                            if self.seci == 0 {
                                self.minlen = i.saturating_sub(self.mini);
                            } else if self.seclen == 0 {
                                self.seclen = i - self.seci;
                            }
                            if self.seci > 0 && self.msi > 0 && self.mslen == 0 {
                                self.mslen = i - self.msi;
                            }
                            self.offseti = i;
                        }
                        '.' => {
                            self.time = Time::Period;
                            self.seclen = i - self.seci;
                            self.msi = i + 1;
                        }
                        'Z' => {
                            self.time = Time::Z;
                            if self.seci == 0 {
                                self.minlen = i - self.mini;
                            } else {
                                self.seclen = i - self.seci;
                            }
                        }
                        'a' | 'A' if self.next_is(i, b't') || self.next_is(i, b'T') => {
                            // September 17, 2012 at 5:00pm UTC-05
                            i += 1;
                            if self.next_is(i, b' ') {
                                i += 1;
                                self.houri = 0;
                            }
                        }
                        'a' if self.next_is(i, b'm') => {
                            self.coalesce_time(i);
                            self.set(i, "am");
                        }
                        'p' if self.next_is(i, b'm') => {
                            self.coalesce_time(i);
                            self.set(i, "pm");
                        }
                        'A' | 'P' if self.next_is(i, b'M') => {
                            self.coalesce_time(i);
                            self.set(i, "PM");
                        }
                        ' ' => {
                            self.coalesce_time(i);
                            self.time = Time::Ws;
                        }
                        ':' => {
                            if self.mini == 0 {
                                self.mini = i + 1;
                                self.hourlen = i - self.houri;
                            } else if self.seci == 0 {
                                self.seci = i + 1;
                                self.minlen = i - self.mini;
                            } else {
                                // 18:31:59:257
                                self.seclen = i - self.seci;
                                self.set(self.seci, "05");
                                self.msi = i + 1;
                                self.set(i, ".");
                                self.s[i] = b'.';
                            }
                        }
                        _ => {}
                    }
                }
                Time::Offset => {
                    if r == ':' {
                        self.time = Time::OffsetColon;
                    }
                }
                Time::Ws => match r {
                    'A' | 'P' => {
                        // 05:24:37 PM, or a zone such as PST
                        self.tzi = i;
                        self.time = Time::WsAmPmMaybe;
                    }
                    '+' | '-' => {
                        self.offseti = i;
                        self.time = Time::WsOffset;
                    }
                    _ => {
                        if is_letter(r) {
                            // 06:20:00 UTC
                            self.tzi = i;
                            self.time = Time::WsAlpha;
                        } else if is_digit(r) {
                            // 00:12:00 2008
                            self.time = Time::WsYear;
                            self.yeari = i;
                        }
                    }
                },
                Time::WsAlpha => {
                    if matches!(r, '+' | '-' | ' ') {
                        match i - self.tzi {
                            4 => self.set(self.tzi, " MST"),
                            3 => self.set(self.tzi, "MST"),
                            _ => {}
                        }
                        if r == ' ' {
                            // 17:57:51 MST 2009
                            self.time = Time::WsAlphaWs;
                            self.yeari = i + 1;
                        } else {
                            // 06:20:00 UTC-05
                            self.time = Time::WsAlphaZoneOffset;
                            self.offseti = i;
                        }
                    }
                }
                Time::WsAlphaZoneOffset => {
                    if r == ' ' {
                        self.set(self.offseti, "-0700");
                        if self.yeari == 0 {
                            self.yeari = i + 1;
                        }
                        self.time = Time::WsAlphaZoneOffsetWs;
                    }
                }
                Time::WsAlphaZoneOffsetWs => {
                    if is_digit(r) {
                        // 15:44:11 UTC+0100 2015
                        self.time = Time::WsAlphaZoneOffsetWsYear;
                    } else {
                        // 18:04:07 GMT+0100 (GMT Daylight Time)
                        self.extra = i - 1;
                        self.time = Time::WsAlphaZoneOffsetWsExtra;
                    }
                }
                Time::WsAlphaZoneOffsetWsYear => {
                    if is_digit(r) {
                        self.year_digit(i);
                    }
                }
                Time::WsAmPmMaybe => {
                    if r == 'M' {
                        self.time = Time::WsAmPm;
                        self.set(i - 1, "PM");
                        match self.hourlen {
                            2 => self.set(self.houri, "03"),
                            1 => self.set(self.houri, "3"),
                            _ => {}
                        }
                    } else {
                        self.time = Time::WsAlpha;
                    }
                }
                Time::WsOffset => match r {
                    ':' => self.time = Time::WsOffsetColon,
                    ' ' => {
                        // 17:57:51 -0700 2009
                        self.set(self.offseti, "-0700");
                        self.yeari = i + 1;
                        self.time = Time::WsOffsetWs;
                    }
                    _ => {}
                },
                Time::WsOffsetWs => match r {
                    '=' => self.monotonic_clock(i),
                    '+' | '-' | '(' => {
                        // 00:00:00 +0300 +03
                        self.extra = i - 1;
                        self.time = Time::WsOffset;
                        self.trim_extra();
                    }
                    _ => {
                        if is_digit(r) {
                            self.year_digit(i);
                        } else if is_letter(r) && self.tzi == 0 {
                            // 15:04:05 -0700 MST
                            self.tzi = i;
                        }
                    }
                },
                Time::WsOffsetColon => {
                    if is_letter(r) {
                        // 00:12:00 +00:00 UTC
                        self.time = Time::WsOffsetColonAlpha;
                        return Ok(i);
                    }
                }
                Time::Period => match r {
                    ' ' => {
                        self.mslen = i - self.msi;
                        self.time = Time::PeriodWs;
                    }
                    '+' | '-' => {
                        self.mslen = i - self.msi;
                        self.offseti = i;
                        self.time = Time::PeriodOffset;
                    }
                    _ => {
                        if is_letter(r) {
                            self.mslen = i - self.msi;
                            self.time = Time::PeriodWsAlpha;
                            self.am_after_fraction(i);
                        }
                    }
                },
                Time::PeriodOffset => {
                    if r == ':' {
                        self.time = Time::PeriodOffsetColon;
                    }
                }
                Time::PeriodOffsetColon => {
                    if r == ' ' {
                        // 13:31:51.999-07:00 MST
                        self.set(self.offseti, "-07:00");
                        self.time = Time::PeriodOffsetColonWs;
                        self.tzi = i + 1;
                    }
                }
                Time::PeriodWs => {
                    if self.offseti == 0 {
                        self.offseti = i;
                    }
                    if r == '+' || r == '-' {
                        // 00:07:31.945167 +0000
                        self.mslen = i - self.msi - 1;
                        self.time = Time::PeriodWsOffset;
                    } else if is_letter(r) {
                        // 06:20:00.000 UTC
                        self.time = Time::PeriodWsOffsetWsAlpha;
                        self.am_after_fraction(i);
                        return Ok(i);
                    }
                }
                Time::PeriodWsOffset => match r {
                    ':' => self.time = Time::PeriodWsOffsetColon,
                    ' ' => self.set(self.offseti, "-0700"),
                    '+' | '-' => {
                        // 00:00:00.000 +0300 +03
                        self.extra = i - 1;
                        self.trim_extra();
                    }
                    _ => {
                        if is_letter(r) {
                            // 00:07:31.945167 +0000 UTC
                            self.time = Time::PeriodWsOffsetWsAlpha;
                        }
                    }
                },
                Time::PeriodWsOffsetWsAlpha => {
                    if r == '=' {
                        self.monotonic_clock(i);
                    }
                }
                Time::PeriodWsOffsetColon => {
                    if r == ' ' {
                        self.set(self.offseti, "-07:00");
                    } else if is_letter(r) {
                        // 13:31:51.999 -07:00 MST
                        self.tzi = i;
                        self.time = Time::PeriodWsOffsetColonAlpha;
                    }
                }
                Time::Ignore
                | Time::WsAlphaWs
                | Time::WsAlphaZoneOffsetWsExtra
                | Time::WsAmPm
                | Time::WsOffsetColonAlpha
                | Time::WsYear
                | Time::OffsetColon
                | Time::PeriodOffsetColonWs
                | Time::PeriodWsAlpha
                | Time::PeriodWsOffsetColonAlpha
                | Time::Z => {}
            }
            i += 1;
        }
        Ok(i)
    }

    /// The switch on the time's state after the second loop of Go's
    /// `parseTime`, which stopped at `i`.
    fn end_time(&mut self, i: usize) -> Result<(), Stop> {
        match self.time {
            Time::WsAlpha => match self.end.saturating_sub(self.tzi) {
                3 => self.set(self.tzi, "MST"),
                4 => {
                    self.set(self.tzi, "MST");
                    self.extra = self.end - 1;
                    self.trim_extra();
                }
                _ => {}
            },
            Time::WsAlphaWs | Time::WsYear => self.end_year(i),
            Time::WsAlphaZoneOffsetWsExtra => self.trim_extra(),
            Time::WsAlphaZoneOffset => {
                if i - self.offseti < 4 {
                    self.set(self.offseti, "-07");
                } else {
                    self.set(self.offseti, "-0700");
                }
            }
            Time::Period => self.mslen = i - self.msi,
            Time::Offset => match self.end - self.offseti {
                0 | 1 | 2 | 4 => return Err(Stop::Fail),
                3 => self.set(self.offseti, "-07"),
                5 => self.set(self.offseti, "-0700"),
                _ => {}
            },
            Time::WsOffset | Time::PeriodOffset | Time::PeriodWsOffset => {
                self.set(self.offseti, "-0700");
            }
            Time::WsOffsetWs if self.tzi > 0 => self.set_zone(self.end),
            Time::WsOffsetColon | Time::OffsetColon | Time::PeriodOffsetColon => {
                self.set(self.offseti, "-07:00");
            }
            Time::PeriodWsOffsetColonAlpha => self.set_zone(i),
            _ => {}
        }
        Ok(())
    }

    /// The case for [`Date::Digit`] of the switch at the end of Go's
    /// `parseTime`: a string with none of the characters that
    /// [`Parser::first_part`] looks for.  It returns the time if the string
    /// is a number of units since the epoch, or else sets the layout.
    fn digits(&mut self) -> Result<Option<Parsed>, Stop> {
        let scale: i64 = match self.s.len() {
            19 => 1,
            16 => 1_000,
            13 => 1_000_000,
            10 => 1_000_000_000,
            n @ (4 | 8 | 14) => {
                self.layout = b"20060102150405"[..n].to_vec();
                return Ok(None);
            }
            _ => return Err(Stop::Fail),
        };
        let v: i64 = std::str::from_utf8(&self.s)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(Stop::Fail)?;
        Ok(Some(match v.checked_mul(scale) {
            Some(ns) => Parsed::Time(ns),
            None => Parsed::Overflow,
        }))
    }

    /// The rest of the switch at the end of Go's `parseTime`.
    fn end_date(&mut self, i: usize) -> Result<(), Stop> {
        match self.date {
            Date::YearDashDashOffset => match self.end - self.offseti {
                5 => self.set(self.offseti, "-0700"),
                6 => self.set(self.offseti, "-07:00"),
                _ => {}
            },
            Date::YearDashAlphaDash => {
                self.daylen = i.saturating_sub(self.dayi);
                self.set_day();
            }
            Date::DigitDashAlphaDash => self.day_month_year(self.s.len()),
            Date::DigitDot => {
                self.molen = i - self.moi;
                self.set_month();
            }
            Date::DigitWsMolong => {
                self.layout = if self.daylen == 2 {
                    b"02 January 2006".to_vec()
                } else {
                    b"2 January 2006".to_vec()
                };
            }
            Date::AlphaWsMonth | Date::AlphaWsDigitMoreWs => self.end_year(i),
            Date::DigitChineseYear => {
                self.layout = "2006年01月02日".into();
            }
            Date::DigitChineseYearWs => {
                self.layout = "2006年01月02日 15:04:05".into();
            }
            Date::Start
            | Date::DigitDash
            | Date::DigitDashAlpha
            | Date::DigitWs
            | Date::Alpha
            | Date::AlphaWs
            | Date::AlphaWsDigitMore
            | Date::AlphaWsMonthSuffix
            | Date::AlphaWsMore
            | Date::AlphaPeriodWsDigit => return Err(Stop::Fail),
            _ => {}
        }
        Ok(())
    }

    /// Restarts with the string as changed.
    fn restart(&mut self) -> Stop {
        Stop::Restart(std::mem::take(&mut self.s))
    }

    fn next_is(&self, i: usize, b: u8) -> bool {
        self.s.get(i + 1) == Some(&b)
    }

    fn set(&mut self, start: usize, val: &str) {
        if let Some(b) = self.layout.get_mut(start..start + val.len()) {
            b.copy_from_slice(val.as_bytes());
        }
    }

    fn set_month(&mut self) {
        match self.molen {
            2 => self.set(self.moi, "01"),
            1 => self.set(self.moi, "1"),
            _ => {}
        }
    }

    fn set_day(&mut self) {
        match self.daylen {
            2 => self.set(self.dayi, "02"),
            1 => self.set(self.dayi, "2"),
            _ => {}
        }
    }

    fn set_year(&mut self) {
        match self.yearlen {
            2 => self.set(self.yeari, "06"),
            4 => self.set(self.yeari, "2006"),
            _ => {}
        }
    }

    /// Sets a zone's name, which ends at `end`.
    fn set_zone(&mut self, end: usize) {
        match end.saturating_sub(self.tzi) {
            3 => self.set(self.tzi, "MST"),
            4 => self.set(self.tzi, "MST "),
            _ => {}
        }
    }

    /// Ends the year at `i`.
    fn end_year(&mut self, i: usize) {
        self.yearlen = i.saturating_sub(self.yeari);
        self.set_year();
    }

    /// Extends the year with the digit at `i`.
    fn year_digit(&mut self, i: usize) {
        self.yearlen = (i + 1).saturating_sub(self.yeari);
        if self.yearlen == 4 {
            self.set_year();
        }
    }

    /// Sets the day and year of `29-Jun-2016` or `13-Feb-03`, which ends at
    /// `end`.
    fn day_month_year(&mut self, end: usize) {
        let n = end.saturating_sub(self.moi + self.molen + 1);
        if n == 4 || n == 2 {
            self.yearlen = n;
            self.set_year();
            self.dayi = 0;
            self.daylen = self.part1_len;
            self.set_day();
        }
    }

    fn coalesce_date(&mut self, end: usize) {
        if self.yeari > 0 {
            if self.yearlen == 0 {
                self.yearlen = end.saturating_sub(self.yeari);
            }
            self.set_year();
        }
        if self.moi > 0 && self.molen == 0 {
            self.molen = end.saturating_sub(self.moi);
            self.set_month();
        }
        if self.dayi > 0 && self.daylen == 0 {
            self.daylen = end.saturating_sub(self.dayi);
            self.set_day();
        }
    }

    fn coalesce_time(&mut self, end: usize) {
        if self.houri > 0 {
            match self.hourlen {
                2 => self.set(self.houri, "15"),
                1 => self.set(self.houri, "3"),
                _ => {}
            }
        }
        if self.mini > 0 {
            if self.minlen == 0 {
                self.minlen = end - self.mini;
            }
            self.set(self.mini, if self.minlen == 2 { "04" } else { "4" });
        }
        if self.seci > 0 {
            if self.seclen == 0 {
                self.seclen = end - self.seci;
            }
            self.set(self.seci, if self.seclen == 2 { "05" } else { "5" });
        }
        if self.msi > 0 {
            let ms = self.layout.iter_mut().skip(self.msi);
            ms.take(self.mslen).for_each(|b| *b = b'0');
        }
    }

    /// Drops the `m=+0.000000001` that Go prints after a time with a
    /// monotonic clock, given the position of the `=`.
    fn monotonic_clock(&mut self, i: usize) {
        if self.s[i - 1] == b'm' {
            self.extra = i - 2;
            self.trim_extra();
        }
    }

    fn trim_extra(&mut self) {
        if self.extra > 0 && self.layout.len() > self.extra {
            self.layout.truncate(self.extra);
            self.end = self.extra;
        }
    }

    /// Makes an `AM` at `i`, after a fraction of a second, an element of the
    /// layout, as it is without a fraction.  Go leaves it as text, so 12 AM
    /// is noon ("cast: 12 AM with fractional seconds is noon" in
    /// port/DIVERGENCES.md).
    fn am_after_fraction(&mut self, i: usize) {
        if self.s[i..] == *b"AM" || self.s[i..].starts_with(b"AM ") {
            self.set(i, "PM");
        }
    }
}

/// A fast path for the most common layout: `2006-01-02`, optionally followed
/// by `T` or a space, a time `15:04:05[.999999999]`, and an offset `Z` or
/// `-07:00`.  It's `None` for a string that isn't a time in that layout.
fn iso(b: &[u8]) -> Option<Parsed> {
    let num = |k: usize| -> Option<i64> {
        let (tens, ones) = (b.get(k)?, b.get(k + 1)?);
        (tens.is_ascii_digit() && ones.is_ascii_digit())
            .then(|| i64::from(tens - b'0') * 10 + i64::from(ones - b'0'))
    };
    let is = |k: usize, c: u8| b.get(k) == Some(&c);
    let mut t = Civil {
        year: num(0)? * 100 + num(2)?,
        month: num(5)?,
        day: num(8)?,
        ..Civil::default()
    };
    if !is(4, b'-') || !is(7, b'-') {
        return None;
    }
    if b.len() == 10 {
        return t.parsed();
    }
    if !(is(10, b'T') || is(10, b' ')) || !is(13, b':') || !is(16, b':') {
        return None;
    }
    (t.hour, t.min, t.sec) = (num(11)?, num(14)?, num(17)?);
    let mut k = 19;
    if is(k, b'.') {
        k += 1;
        let n = b[k..].iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        t.nsec = nanoseconds(&b[k..k + n]);
        k += n;
    }
    match &b[k..] {
        b"" | b"Z" => {}
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (hour, min) = (num(k + 1)?, num(k + 4)?);
            if hour > 23 || min > 59 {
                return None;
            }
            t.offset = (hour * 60 + min) * 60;
            if *sign == b'-' {
                t.offset = -t.offset;
            }
        }
        _ => return None,
    }
    t.parsed()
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
        at("Mon Jan 2 15:04:05 2006", "2006-01-02T15:04:05Z");
        at("Mon Jan  2 15:04:05 MST 2006", "2006-01-02T15:04:05Z");
        at("Mon Jan 02 15:04:05 -0700 2006", "2006-01-02T22:04:05Z");
        at("Mon Tue Jan 2 2006", "2006-01-02");
        at("Mon, 02 Jan 2006 15:04:05 MST", "2006-01-02T15:04:05Z");
        at("Mon, 02 Jan 2006 15:04:05 -0700", "2006-01-02T22:04:05Z");
        at("Monday, 02-Jan-06 15:04:05 MST", "2006-01-02T15:04:05Z");
        at(
            "Fri Jul 03 2015 18:04:07 GMT+0100 (GMT Daylight Time)",
            "2015-07-03T17:04:07Z",
        );
        at("Mon Aug 10 15:44:11 UTC+0100 2015", "2015-08-10T15:44:11Z");
        at("May 8, 2009 9:05  PM", "2009-05-08T21:05:00Z");
        at("May 8, 2009 10:11:59 UTC", "2009-05-08T10:11:59Z");
        at("May 8, 2009 12:30:07.5 AM", "2009-05-08T00:30:07.5Z");
        at("5/26/20 10:11:59 +0100", "2020-05-26T09:11:59Z");
        at("May 8 17:57:51 2009", "2009-05-08T17:57:51Z");
        at("Sept. 1, 2025", "2025-09-01");
        at(
            "September 17th, 2012 at 5:00pm UTC-05",
            "2012-09-17T17:00:00Z",
        );
        at("3.31.2014", "2014-03-31");
        at("2018.09.30", "2018-09-30");
        at("2014.05", "2014-05-01");
        at("2014:07:10 06:55:38.156283", "2014-07-10T06:55:38.156283Z");
        at("2014年04月08日", "2014-04-08");
        at("2013-Feb-03", "2013-02-03");
        at("29-Jun-2016", "2016-06-29");
        at("06/May/2008:08:11:17 -0700", "2008-05-06T15:11:17Z");
        at("171113 14:14:20", "2017-11-13T14:14:20Z");
        at("2014-05-11 08:20:13,787", "2014-05-11T08:20:13.787Z");
        at(
            "2015-02-08 03:02:00.001 +0300 MSK m=+0.000000001",
            "2015-02-08T00:02:00.001Z",
        );
        at("2006-01", "2006-01-01");
        at("2006-01-02 15", "2006-01-02T15:00:00Z");
        at("2006-01-02 15:04:05 CEST", "2006-01-02T15:04:05Z");
        at("2020-07-20+08:00", "2020-07-19T16:00:00Z");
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
            "9999999999999999999",
            "Sept 1, 2025",
            "May 8, 2009 9:05.5",
            "May 8 2009, 5:57",
            "June 1, 2025 9:05Am",
            "2006-01-02T15:04:05Z07:00",
            "12 February 2006 19:17",
            "192.168.1.1",
            "10.0.0.0/8",
            "2001:db8::1",
            "word1",
            "10 apples",
            "１２",
            "Mon ",
        ] {
            assert_eq!(t(s), Parsed::Fail, "{s}");
        }
        for s in [
            "0000",
            "9999999999999",
            "2300-01-01",
            "Apr 12, 2262",
            // Without a year, a time is in year 0.
            "1.5",
            "1:2",
            "1.2.3.4",
        ] {
            assert_eq!(t(s), Parsed::Overflow, "{s}");
        }
    }

    /// The fast path gives what the layout does.
    #[test]
    fn fast_path() {
        for date in ["2006-01-02", "2024-02-29", "2023-02-29", "2006-13-01"] {
            for time in ["", "T15:04:05", " 23:59:59", "T24:00:00", "T15:04:60"] {
                for frac in ["", ".5", ".1234567891", "."] {
                    for zone in ["", "Z", "+01:30", "-07:00", "+24:00", "+0100", "-07", "x"] {
                        let s = format!("{date}{time}{frac}{zone}");
                        assert_eq!(t(&s), parse_any_layout(s.as_bytes()), "{s}");
                    }
                }
            }
        }
        assert!(iso(b"2006-01-02T15:04:05.5-07:00").is_some());
    }
}
