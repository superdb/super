//! The parts of Go's `time.Time` in UTC that the time functions use, for
//! a timestamp in nanoseconds since the Unix epoch (Go's
//! `nano.Ts.Time()`).

/// A time in UTC, broken into its parts as Go's `time.Time` methods give
/// them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Time {
    /// Go's `Year`.
    pub year: i64,
    /// Go's `Month`, 1 to 12.
    pub month: u32,
    /// Go's `Day`, 1 to 31.
    pub day: u32,
    /// Go's `Hour`.
    pub hour: u32,
    /// Go's `Minute`.
    pub minute: u32,
    /// Go's `Second`.
    pub second: u32,
    /// Go's `Nanosecond`.
    pub nanosecond: u32,
    /// Go's `Weekday`, with Sunday 0.
    pub weekday: u32,
    /// Go's `YearDay`, 1 to 366.
    pub yday: u32,
    /// Days since 1970-01-01.
    days: i64,
}

const NS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;

impl Time {
    /// Go's `nano.Ts(ts).Time()`.
    pub fn from_ts(ts: i64) -> Time {
        let sec = ts.div_euclid(NS_PER_SEC);
        let nanosecond = ts.rem_euclid(NS_PER_SEC) as u32;
        let days = sec.div_euclid(SECS_PER_DAY);
        let sod = sec.rem_euclid(SECS_PER_DAY) as u32;
        let (year, month, day) = civil_from_days(days);
        let yday = (days - days_from_civil(year, 1, 1) + 1) as u32;
        Time {
            year,
            month,
            day,
            hour: sod / 3600,
            minute: sod / 60 % 60,
            second: sod % 60,
            nanosecond,
            // 1970-01-01 was a Thursday.
            weekday: (days + 4).rem_euclid(7) as u32,
            yday,
            days,
        }
    }

    /// Go's `ISOWeek`: the ISO 8601 year and week number.
    pub fn iso_week(&self) -> (i64, u32) {
        // Weeks start on Monday and the week holding a year's first
        // Thursday is its week 1, so a day's ISO year and week are those
        // of the Thursday of its week.
        let monday_based = (self.weekday + 6) % 7;
        let thursday = self.days - i64::from(monday_based) + 3;
        let (year, _, _) = civil_from_days(thursday);
        let yday = thursday - days_from_civil(year, 1, 1);
        (year, (yday / 7 + 1) as u32)
    }
}

/// Go's `Weekday.String`.
pub const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// Go's `Month.String`.
pub const MONTHS: [&str; 12] = [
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

/// The civil date of `z` days since 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// The days since 1970-01-01 of a civil date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts() {
        let t = Time::from_ts(0);
        assert_eq!(
            (t.year, t.month, t.day, t.weekday, t.yday),
            (1970, 1, 1, 4, 1)
        );
        // 1969-12-31T23:59:59.999999999Z
        let t = Time::from_ts(-1);
        assert_eq!(
            (
                t.year,
                t.month,
                t.day,
                t.hour,
                t.minute,
                t.second,
                t.nanosecond
            ),
            (1969, 12, 31, 23, 59, 59, 999_999_999)
        );
        assert_eq!((t.weekday, t.yday), (3, 365));
        // 2024-12-30T12:34:56Z is a Monday in ISO week 1 of 2025.
        let t = Time::from_ts(1_735_562_096 * NS_PER_SEC);
        assert_eq!(
            (t.year, t.month, t.day, t.hour, t.minute, t.second),
            (2024, 12, 30, 12, 34, 56)
        );
        assert_eq!((t.weekday, t.yday, t.iso_week()), (1, 365, (2025, 1)));
        // 2021-01-03 is a Sunday in ISO week 53 of 2020.
        let t = Time::from_ts(1_609_632_000 * NS_PER_SEC);
        assert_eq!(
            (t.month, t.day, t.weekday, t.iso_week()),
            (1, 3, 0, (2020, 53))
        );
        // The extremes don't overflow.
        let t = Time::from_ts(i64::MIN);
        assert_eq!((t.year, t.month, t.day), (1677, 9, 21));
        let t = Time::from_ts(i64::MAX);
        assert_eq!((t.year, t.month, t.day), (2262, 4, 11));
    }
}
