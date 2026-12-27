//! Lengths of time, such as `1 day` or `3 months`, and what they do to a time.
//!
//! There is no type for them: a column or a result cannot be one. They only exist as a
//! constant in a statement, to be added to a time, or to be the width of a bucket.
//!
//! As in PostgreSQL, a length has three parts that cannot be turned into each other: a month
//! has 28 to 31 days. A day always has 24 hours here, as all times are UTC.

use super::{DAY, HOUR, MINUTE, SECOND, Timestamp, date_of, days_in, days_until};

/// Months, days and microseconds. Each can be below zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Interval {
    months: i64,
    days: i64,
    micros: i64,
}

/// What `date_trunc` can cut a time to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Microsecond,
    Millisecond,
    Second,
    Minute,
    Hour,
    Day,
    /// Weeks begin on Monday.
    Week,
    Month,
    Quarter,
    Year,
}

/// Longer than any time between two years from 1 to 9999, in each part. So adding parts
/// never overflows.
const MOST_MONTHS: i64 = 10_000 * 12;
const MOST_DAYS: i64 = 10_000 * 366;
const MOST_MICROS: i64 = MOST_DAYS * DAY;

/// Buckets of days and less are counted from this Monday, as TimescaleDB does, so that
/// buckets of a week begin on a Monday: 2000-01-03.
const BUCKET_START_DAY: i64 = 10_959;
/// Buckets of months are counted from January 2000.
const BUCKET_START_MONTH: i64 = 2000 * 12;

impl Interval {
    /// Reads a text as PostgreSQL does, such as `1 day`, `90 minutes`, `1 hour 30 min`,
    /// `1.5 hours`, `-1 week`, `2 mons`, `01:30:00` or `1 day ago`. A number without a unit
    /// is in seconds. Only whole months and years are allowed.
    pub fn parse(text: &str) -> Option<Self> {
        let mut words = text.split_ascii_whitespace().peekable();
        if words.peek() == Some(&"@") {
            words.next();
        }
        let mut interval = Self::default();
        let mut count = 0;
        let mut is_ago = false;
        while let Some(word) = words.next() {
            if word.eq_ignore_ascii_case("ago") && count > 0 && words.peek().is_none() {
                is_ago = true;
                break;
            }
            count += 1;
            if word.contains(':') {
                interval = interval.plus(Self::clock(word)?)?;
                continue;
            }
            // `1 day` and `1day`.
            let digits = word.trim_end_matches(|letter: char| letter.is_ascii_alphabetic());
            let mut unit = &word[digits.len()..];
            if unit.is_empty() {
                let is_unit =
                    |next: &&str| next.starts_with(|letter: char| letter.is_ascii_alphabetic());
                unit = words
                    .next_if(|next| is_unit(next) && !next.eq_ignore_ascii_case("ago"))
                    .unwrap_or("second");
            }
            interval = interval.plus(Self::of(Number::parse(digits)?, unit)?)?;
        }
        if count == 0 {
            return None;
        }
        match is_ago {
            true => Some(interval.negated()),
            false => Some(interval),
        }
    }

    /// `number` of a unit, by its name.
    fn of(number: Number, unit: &str) -> Option<Self> {
        let unit = unit.to_ascii_lowercase();
        let micros = |unit: i64| {
            Some(Self {
                micros: number.times(unit)?,
                ..Self::default()
            })
        };
        let whole = number.whole();
        match unit.as_str() {
            "us" | "usec" | "usecs" | "microsecond" | "microseconds" => micros(1),
            "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => micros(1000),
            "s" | "sec" | "secs" | "second" | "seconds" => micros(SECOND),
            "m" | "min" | "mins" | "minute" | "minutes" => micros(MINUTE),
            "h" | "hr" | "hrs" | "hour" | "hours" => micros(HOUR),
            "d" | "day" | "days" | "w" | "week" | "weeks" => {
                let days = if unit.starts_with('w') { 7 } else { 1 };
                // What is left of a day is time, as in PostgreSQL: 1.5 days are 1 day 12:00.
                let all = number.times(days * DAY)?;
                Some(Self {
                    months: 0,
                    days: all / DAY,
                    micros: all % DAY,
                })
            }
            "mon" | "mons" | "month" | "months" => Some(Self {
                months: whole?,
                ..Self::default()
            }),
            "y" | "yr" | "yrs" | "year" | "years" => Some(Self {
                months: whole?.checked_mul(12)?,
                ..Self::default()
            }),
            _ => None,
        }
        .filter(Self::is_possible)
    }

    /// `1:30`, `01:30:15.5` or `-1:30`: hours, minutes and seconds.
    fn clock(text: &str) -> Option<Self> {
        let (is_negative, text) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text.strip_prefix('+').unwrap_or(text)),
        };
        let mut parts = text.split(':');
        let hours = Number::parse(parts.next()?)?.whole()?;
        let minutes = Number::parse(parts.next()?)?.whole()?;
        let seconds = match parts.next() {
            Some(seconds) => Number::parse(seconds)?.times(SECOND)?,
            None => 0,
        };
        let is_clock = hours >= 0 && (0..60).contains(&minutes) && (0..MINUTE).contains(&seconds);
        if parts.next().is_some() || !is_clock {
            return None;
        }
        let micros = hours.checked_mul(HOUR)? + minutes * MINUTE + seconds;
        let interval = Self {
            micros,
            ..Self::default()
        };
        match is_negative {
            true => Some(interval.negated()),
            false => Some(interval),
        }
        .filter(Self::is_possible)
    }

    fn plus(self, other: Self) -> Option<Self> {
        let sum = Self {
            months: self.months + other.months,
            days: self.days + other.days,
            micros: self.micros + other.micros,
        };
        Some(sum).filter(Self::is_possible)
    }

    fn is_possible(&self) -> bool {
        self.months.abs() <= MOST_MONTHS
            && self.days.abs() <= MOST_DAYS
            && self.micros.abs() <= MOST_MICROS
    }

    pub fn negated(self) -> Self {
        Self {
            months: -self.months,
            days: -self.days,
            micros: -self.micros,
        }
    }

    /// Returns whether it can be the width of a bucket: more than nothing, and either whole
    /// months or no months, as a month has no fixed length.
    pub fn is_width(&self) -> bool {
        match self.months {
            0 => self.days >= 0 && self.micros >= 0 && self.days + self.micros > 0,
            months => months > 0 && self.days == 0 && self.micros == 0,
        }
    }
}

impl Unit {
    /// By its name, as `date_trunc` takes it.
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.trim_ascii().to_ascii_lowercase().as_str() {
            "microsecond" | "microseconds" => Unit::Microsecond,
            "millisecond" | "milliseconds" => Unit::Millisecond,
            "second" | "seconds" => Unit::Second,
            "minute" | "minutes" => Unit::Minute,
            "hour" | "hours" => Unit::Hour,
            "day" | "days" => Unit::Day,
            "week" | "weeks" => Unit::Week,
            "month" | "months" => Unit::Month,
            "quarter" | "quarters" => Unit::Quarter,
            "year" | "years" => Unit::Year,
            _ => return None,
        })
    }

    /// How long one of it is.
    pub fn length(self) -> Interval {
        let (months, days, micros) = match self {
            Unit::Microsecond => (0, 0, 1),
            Unit::Millisecond => (0, 0, 1000),
            Unit::Second => (0, 0, SECOND),
            Unit::Minute => (0, 0, MINUTE),
            Unit::Hour => (0, 0, HOUR),
            Unit::Day => (0, 1, 0),
            Unit::Week => (0, 7, 0),
            Unit::Month => (1, 0, 0),
            Unit::Quarter => (3, 0, 0),
            Unit::Year => (12, 0, 0),
        };
        Interval {
            months,
            days,
            micros,
        }
    }
}

impl Timestamp {
    /// Adds the months first, then the days, then the rest, as PostgreSQL does. A day that
    /// the new month does not have becomes its last day: one month after January 31 is the
    /// last day of February. `None` if the year is not from 1 to 9999 then.
    pub fn plus(self, interval: Interval) -> Option<Self> {
        let (days, time) = (self.0.div_euclid(DAY), self.0.rem_euclid(DAY));
        let days = match interval.months {
            0 => days,
            months => {
                let (year, month, day) = date_of(days);
                let (year, month) = split_months(year * 12 + month - 1 + months);
                days_until(year, month, day.min(days_in(year, month)))
            }
        };
        Self::new((days + interval.days) * DAY + time + interval.micros)
    }

    /// The start of the unit that this time is in. `None` if that is before the year 1,
    /// which only a week can be.
    pub fn truncated(self, unit: Unit) -> Option<Self> {
        let days = self.0.div_euclid(DAY);
        let (year, month, _) = date_of(days);
        let start_of = |micros: i64| self.0.div_euclid(micros) * micros;
        Self::new(match unit {
            Unit::Microsecond => self.0,
            Unit::Millisecond => start_of(1000),
            Unit::Second => start_of(SECOND),
            Unit::Minute => start_of(MINUTE),
            Unit::Hour => start_of(HOUR),
            Unit::Day => days * DAY,
            // 1970-01-01 was a Thursday.
            Unit::Week => (days - (days + 3).rem_euclid(7)) * DAY,
            Unit::Month => days_until(year, month, 1) * DAY,
            Unit::Quarter => days_until(year, (month - 1) / 3 * 3 + 1, 1) * DAY,
            Unit::Year => days_until(year, 1, 1) * DAY,
        })
    }

    /// The start of the bucket of this width that the time is in, as `time_bucket` of
    /// TimescaleDB gives it. `None` if the width is not one, see [`Interval::is_width`], or
    /// the start is before the year 1.
    pub fn bucket(self, width: Interval) -> Option<Self> {
        if !width.is_width() {
            return None;
        }
        if width.months > 0 {
            let (year, month, _) = date_of(self.0.div_euclid(DAY));
            let since = year * 12 + month - 1 - BUCKET_START_MONTH;
            let start = since.div_euclid(width.months) * width.months + BUCKET_START_MONTH;
            let (year, month) = split_months(start);
            return Self::new(days_until(year, month, 1) * DAY);
        }
        let width = width.days * DAY + width.micros;
        let first = BUCKET_START_DAY * DAY;
        Self::new((self.0 - first).div_euclid(width) * width + first)
    }
}

/// From months since the year 0 to a year and a month from 1 to 12.
fn split_months(months: i64) -> (i64, i64) {
    (months.div_euclid(12), months.rem_euclid(12) + 1)
}

/// A decimal number as it is written, so that `0.1` is exact.
#[derive(Clone, Copy)]
struct Number {
    is_negative: bool,
    whole: i64,
    /// The digits after the point, as a number.
    fraction: i64,
    /// 10 to the power of how many such digits there are.
    scale: i64,
}

impl Number {
    fn parse(text: &str) -> Option<Self> {
        let (is_negative, text) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text.strip_prefix('+').unwrap_or(text)),
        };
        let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
        let is_digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
        // Nothing that is measured needs more digits, and with these nothing overflows.
        if whole.len() + fraction.len() == 0
            || whole.len() > 9
            || fraction.len() > 9
            || !is_digits(whole)
            || !is_digits(fraction)
        {
            return None;
        }
        let number = |text: &str| {
            if text.is_empty() {
                Some(0)
            } else {
                text.parse().ok()
            }
        };
        Some(Self {
            is_negative,
            whole: number(whole)?,
            fraction: number(fraction)?,
            scale: 10_i64.pow(fraction.len() as u32),
        })
    }

    /// `None` if it has digits after the point that are not 0.
    fn whole(self) -> Option<i64> {
        let whole = if self.is_negative {
            -self.whole
        } else {
            self.whole
        };
        (self.fraction == 0).then_some(whole)
    }

    /// This number of a unit, rounded to a whole number, a half away from zero.
    fn times(self, unit: i64) -> Option<i64> {
        let whole = self.whole.checked_mul(unit)?;
        let fraction = (i128::from(self.fraction) * i128::from(unit) * 2 + i128::from(self.scale))
            / (i128::from(self.scale) * 2);
        let all = whole.checked_add(i64::try_from(fraction).ok()?)?;
        Some(if self.is_negative { -all } else { all })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(text: &str) -> Timestamp {
        Timestamp::parse(text).unwrap()
    }

    fn interval(text: &str) -> Interval {
        Interval::parse(text).unwrap_or_else(|| panic!("{text} is no interval"))
    }

    #[test]
    fn intervals_are_read_as_postgresql_reads_them() {
        let parts = |text| {
            let Interval {
                months,
                days,
                micros,
            } = interval(text);
            (months, days, micros)
        };
        assert_eq!(parts("1 day"), (0, 1, 0));
        assert_eq!(parts("  2 DAYS "), (0, 2, 0));
        assert_eq!(parts("1 hour"), (0, 0, HOUR));
        assert_eq!(parts("90 minutes"), (0, 0, 90 * MINUTE));
        assert_eq!(parts("1 hour 30 min"), (0, 0, 90 * MINUTE));
        assert_eq!(parts("1.5 hours"), (0, 0, 90 * MINUTE));
        assert_eq!(parts("1h 30m 5s"), (0, 0, 90 * MINUTE + 5 * SECOND));
        assert_eq!(parts("1 week"), (0, 7, 0));
        assert_eq!(parts("1.5 days"), (0, 1, 12 * HOUR));
        assert_eq!(parts("3 months"), (3, 0, 0));
        assert_eq!(parts("2 mons"), (2, 0, 0));
        assert_eq!(parts("1 year 2 months 3 days"), (14, 3, 0));
        assert_eq!(parts("-1 day"), (0, -1, 0));
        assert_eq!(parts("1 day ago"), (0, -1, 0));
        assert_eq!(parts("@ 1 day -2 hours"), (0, 1, -2 * HOUR));
        assert_eq!(parts("30"), (0, 0, 30 * SECOND));
        assert_eq!(parts("0.5"), (0, 0, SECOND / 2));
        assert_eq!(parts("01:30:00"), (0, 0, 90 * MINUTE));
        assert_eq!(parts("1 day 01:30"), (0, 1, 90 * MINUTE));
        assert_eq!(parts("-00:00:01.5"), (0, 0, -3 * SECOND / 2));
        assert_eq!(parts("250 ms"), (0, 0, 250_000));
        assert_eq!(parts("1 microsecond"), (0, 0, 1));
        assert_eq!(parts("0.0000004 seconds"), (0, 0, 0));
        assert_eq!(parts("0.0000005 seconds"), (0, 0, 1));
        assert_eq!(parts("0 days"), (0, 0, 0));
    }

    #[test]
    fn what_is_no_interval_is_refused() {
        for text in [
            "",
            " ",
            "day",
            "1 fortnight",
            "1.5 months",
            "0.5 years",
            "one day",
            "ago",
            "1 day ago ago",
            "1:2:3:4",
            "1:60",
            "1:00:60",
            "1e3 days",
            "1 day 2 parsecs",
            "99999999999 days",
            "9999999 years",
            "--1 day",
            "1..5 hours",
            "1 d ay",
        ] {
            assert_eq!(Interval::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn adding_months_keeps_the_day_if_the_month_has_it() {
        let plus = |start: &str, length: &str| time(start).plus(interval(length)).unwrap();
        assert_eq!(
            plus("2024-01-31 10:00", "1 month"),
            time("2024-02-29 10:00")
        );
        assert_eq!(plus("2023-01-31", "1 month"), time("2023-02-28"));
        assert_eq!(plus("2024-03-31", "-1 month"), time("2024-02-29"));
        assert_eq!(plus("2024-11-15", "3 months"), time("2025-02-15"));
        assert_eq!(plus("2024-02-29", "1 year"), time("2025-02-28"));
        assert_eq!(plus("2024-01-15", "-13 months"), time("2022-12-15"));
        // First the months, then the days.
        assert_eq!(plus("2024-01-31", "1 month 1 day"), time("2024-03-01"));
        assert_eq!(plus("2024-03-10 08:00", "-1 day"), time("2024-03-09 08:00"));
        assert_eq!(
            plus("2024-12-31 23:59:59", "2 seconds"),
            time("2025-01-01 00:00:01")
        );
        assert_eq!(
            plus("1969-12-31 23:00", "2 hours"),
            time("1970-01-01 01:00")
        );
        assert_eq!(time("9999-12-31").plus(interval("1 day")), None);
        assert_eq!(time("0001-01-01").plus(interval("-1 microsecond")), None);
        assert_eq!(time("2024-01-01").plus(interval("9000 years")), None);
    }

    #[test]
    fn a_time_is_cut_to_the_start_of_its_unit() {
        let cut = |unit| time("2024-08-15 13:47:25.123456").truncated(unit).unwrap();
        assert_eq!(cut(Unit::Microsecond), time("2024-08-15 13:47:25.123456"));
        assert_eq!(cut(Unit::Millisecond), time("2024-08-15 13:47:25.123"));
        assert_eq!(cut(Unit::Second), time("2024-08-15 13:47:25"));
        assert_eq!(cut(Unit::Minute), time("2024-08-15 13:47"));
        assert_eq!(cut(Unit::Hour), time("2024-08-15 13:00"));
        assert_eq!(cut(Unit::Day), time("2024-08-15"));
        // A Thursday.
        assert_eq!(cut(Unit::Week), time("2024-08-12"));
        assert_eq!(cut(Unit::Month), time("2024-08-01"));
        assert_eq!(cut(Unit::Quarter), time("2024-07-01"));
        assert_eq!(cut(Unit::Year), time("2024-01-01"));
        // Before 1970, where the number of microseconds is below zero.
        let early = time("1969-12-31 23:59:59.5");
        assert_eq!(
            early.truncated(Unit::Second),
            Some(time("1969-12-31 23:59:59"))
        );
        assert_eq!(early.truncated(Unit::Day), Some(time("1969-12-31")));
        assert_eq!(early.truncated(Unit::Week), Some(time("1969-12-29")));
        // A Monday is the start of its own week, and a Sunday is the end of one.
        assert_eq!(
            time("2024-08-12").truncated(Unit::Week),
            Some(time("2024-08-12"))
        );
        assert_eq!(
            time("2024-08-18 23:00").truncated(Unit::Week),
            Some(time("2024-08-12"))
        );
        // 0001-01-01 was a Monday, so even the first week begins in the year 1.
        assert_eq!(
            time("0001-01-03").truncated(Unit::Week),
            Some(time("0001-01-01"))
        );
        for name in ["hour", " HOURS ", "Quarter"] {
            assert!(Unit::parse(name).is_some());
        }
        assert_eq!(Unit::parse("fortnight"), None);
    }

    #[test]
    fn buckets_are_as_timescaledb_has_them() {
        let bucket = |width: &str, at: &str| time(at).bucket(interval(width));
        assert_eq!(
            bucket("1 hour", "2024-08-15 13:47:25"),
            Some(time("2024-08-15 13:00"))
        );
        assert_eq!(
            bucket("5 minutes", "2024-08-15 13:47:25"),
            Some(time("2024-08-15 13:45"))
        );
        assert_eq!(
            bucket("1 day", "2024-08-15 13:47:25"),
            Some(time("2024-08-15"))
        );
        // Weeks begin on a Monday.
        assert_eq!(
            bucket("1 week", "2024-08-15 13:47:25"),
            Some(time("2024-08-12"))
        );
        assert_eq!(
            bucket("7 days", "2024-08-18 23:59:59"),
            Some(time("2024-08-12"))
        );
        assert_eq!(bucket("1 month", "2024-08-15"), Some(time("2024-08-01")));
        assert_eq!(bucket("3 months", "2024-08-15"), Some(time("2024-07-01")));
        assert_eq!(bucket("1 year", "2024-08-15"), Some(time("2024-01-01")));
        assert_eq!(bucket("5 months", "2000-05-31"), Some(time("2000-01-01")));
        assert_eq!(bucket("5 months", "2000-06-01"), Some(time("2000-06-01")));
        assert_eq!(bucket("5 months", "1999-12-31"), Some(time("1999-08-01")));
        // A time on the edge is in the bucket that begins there.
        assert_eq!(
            bucket("15 minutes", "2024-08-15 13:45"),
            Some(time("2024-08-15 13:45"))
        );
        assert_eq!(
            bucket("1 hour", "1969-12-31 23:30"),
            Some(time("1969-12-31 23:00"))
        );
        assert_eq!(
            bucket("1.5 days", "2000-01-04 13:00"),
            Some(time("2000-01-04 12:00"))
        );
        for width in [
            "0 seconds",
            "-1 hour",
            "1 month 1 day",
            "-1 month",
            "1 day -25 hours",
        ] {
            assert_eq!(bucket(width, "2024-08-15"), None, "{width}");
        }
        // The first bucket of 10 years would begin before the year 1.
        assert_eq!(bucket("7000 days", "0001-06-01"), None);
    }

    /// Cutting to a unit is the same as the bucket of that unit, where both exist.
    #[test]
    fn cutting_and_buckets_agree() {
        let mut micros = time("1900-01-01").micros();
        let end = time("2100-01-01").micros();
        let pairs = [
            (Unit::Minute, "1 minute"),
            (Unit::Hour, "1 hour"),
            (Unit::Day, "1 day"),
            (Unit::Week, "1 week"),
            (Unit::Month, "1 month"),
            (Unit::Quarter, "3 months"),
            (Unit::Year, "1 year"),
        ];
        while micros < end {
            let at = Timestamp::new(micros).unwrap();
            for (unit, width) in pairs {
                let (cut, bucket) = (at.truncated(unit), at.bucket(interval(width)));
                assert_eq!(cut, bucket, "{at} by {width}");
                assert!(cut.unwrap() <= at);
            }
            // A step that is no multiple of anything above.
            micros += 37 * DAY + 5 * HOUR + 1_234_567;
        }
    }
}
