//! Dates, and dates with a time but without a time zone.

use std::{
    fmt,
    time::{SystemTime, UNIX_EPOCH},
};

mod interval;

pub use interval::{Interval, Unit};

const SECOND: i64 = 1_000_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// A date and a time, in microseconds since the start of 1970. Like the TIMESTAMP of
/// PostgreSQL, it does not know for which place it is. The current time is always UTC.
///
/// The years are from 1 to 9999.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

impl Timestamp {
    /// Returns `None` if the year is not from 1 to 9999.
    pub fn new(micros: i64) -> Option<Self> {
        let (year, _, _) = date_of(micros.div_euclid(DAY));
        (1..=9999).contains(&year).then_some(Self(micros))
    }

    /// The last time that there is: the end of the year 9999.
    pub fn last() -> Self {
        Self(days_until(10_000, 1, 1) * DAY - 1)
    }

    /// For one that was checked before.
    pub(super) fn stored(micros: i64) -> Self {
        Self(micros)
    }

    /// Rounds to this many digits after the second, as PostgreSQL does: a half away from
    /// the start of 2000, which is its zero. `None` if the year is not from 1 to 9999 then.
    pub fn rounded(self, digits: u8) -> Option<Self> {
        const START_OF_2000: i64 = 946_684_800_000_000;
        let unit = 10_i64.pow(6 - u32::from(digits.min(6)));
        let half = unit / 2;
        let since = self.0 - START_OF_2000;
        let since = match since >= 0 {
            true => (since + half) / unit * unit,
            false => -((-since + half) / unit * unit),
        };
        Self::new(since + START_OF_2000)
    }

    /// Returns the microseconds since the start of 1970.
    pub fn micros(self) -> i64 {
        self.0
    }

    /// Returns the year, the month and the day.
    pub fn date(self) -> (i64, i64, i64) {
        date_of(self.0.div_euclid(DAY))
    }

    /// Reads a text such as `2024-02-29 12:30:00.5`. The time can be left out. As in
    /// PostgreSQL, a time zone at the end is allowed, but means nothing.
    pub fn parse(text: &str) -> Option<Self> {
        Self::parse_parts(text).map(|(time, _)| time)
    }

    /// Like `parse`, but returns the time in UTC. Without a time zone, it already is.
    pub fn parse_with_zone(text: &str) -> Option<Self> {
        let (time, offset) = Self::parse_parts(text)?;
        Self::new(time.0 - offset)
    }

    /// Also returns how much later it is there than in UTC.
    fn parse_parts(text: &str) -> Option<(Self, i64)> {
        let mut rest = text.trim_ascii();
        let year = number(&mut rest, 4, 4)?;
        let month = number(after(&mut rest, "-")?, 1, 2)?;
        let day = number(after(&mut rest, "-")?, 1, 2)?;
        if year == 0 || !(1..=12).contains(&month) || !(1..=days_in(year, month)).contains(&day) {
            return None;
        }
        let mut micros = days_until(year, month, day) * DAY;
        if rest.is_empty() {
            return Some((Self(micros), 0));
        }
        rest = match rest.strip_prefix(['T', 't']) {
            Some(rest) => rest,
            None => {
                let after = rest.trim_ascii_start();
                // A zone without a time, as JDBC writes a date: `2024-02-29 +00`.
                if after.starts_with('+') || after.len() < rest.len() && !starts_with_digit(after) {
                    return Some((Self(micros), zone(after)?));
                }
                rest.strip_prefix(' ')?.trim_ascii_start()
            }
        };
        let hour = number(&mut rest, 1, 2)?;
        let minute = number(after(&mut rest, ":")?, 2, 2)?;
        let mut second = 0;
        if after(&mut rest, ":").is_some() {
            second = number(&mut rest, 2, 2)?;
            if after(&mut rest, ".").is_some() {
                micros += fraction(&mut rest);
            }
        }
        if hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        micros += hour * HOUR + minute * MINUTE + second * SECOND;
        let offset = zone(rest.trim_ascii_start())?;
        // Rounding up can give the year 10000.
        Some((Self::new(micros)?, offset))
    }
}

/// A day, as the number of days since 1970-01-01. The years are from 1 to 9999.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date(i64);

impl Date {
    /// Returns `None` if the year is not from 1 to 9999.
    pub fn new(days: i64) -> Option<Self> {
        let micros = days.checked_mul(DAY)?;
        Timestamp::new(micros).map(Self::from)
    }

    /// For one that was checked before.
    pub(super) fn stored(days: i64) -> Self {
        Self(days)
    }

    /// Returns the days since 1970-01-01.
    pub fn days(self) -> i64 {
        self.0
    }

    /// Reads a text such as `2024-02-29`. As in PostgreSQL, a time after it is allowed, but
    /// means nothing.
    pub fn parse(text: &str) -> Option<Self> {
        Timestamp::parse(text).map(Self::from)
    }

    /// Returns the time at which the day starts.
    pub fn start(self) -> Timestamp {
        Timestamp(self.0.saturating_mul(DAY))
    }
}

impl From<Timestamp> for Date {
    fn from(time: Timestamp) -> Self {
        Self(time.0.div_euclid(DAY))
    }
}

impl Date {
    fn write(self, text: &mut [u8; 10]) {
        let (year, month, day) = date_of(self.0);
        write_digits(&mut text[..4], year);
        write_digits(&mut text[5..7], month);
        write_digits(&mut text[8..], day);
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = *b"0000-00-00";
        self.write(&mut text);
        f.write_str(str::from_utf8(&text).expect("only has digits"))
    }
}

impl From<SystemTime> for Timestamp {
    /// A clock that is completely wrong gives the closest time that is possible.
    fn from(time: SystemTime) -> Self {
        let last = days_until(10_000, 1, 1) * DAY - 1;
        match time.duration_since(UNIX_EPOCH) {
            Ok(after) => Self(i64::try_from(after.as_micros()).map_or(last, |now| now.min(last))),
            Err(_) => Self(0),
        }
    }
}

impl fmt::Display for Timestamp {
    /// Like PostgreSQL, such as `2024-02-29 12:30:00.5`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Many times are in most results, and `write!` for each part takes much longer.
        let mut text = *b"0000-00-00 00:00:00.000000";
        let time = self.0.rem_euclid(DAY);
        let (date, _) = text.split_first_chunk_mut().expect("is longer than a date");
        Date::from(*self).write(date);
        write_digits(&mut text[11..13], time / HOUR);
        write_digits(&mut text[14..16], time / MINUTE % 60);
        write_digits(&mut text[17..19], time / SECOND % 60);
        write_digits(&mut text[20..], time % SECOND);
        let mut end = text.len();
        while end > 20 && text[end - 1] == b'0' {
            end -= 1;
        }
        if end == 20 {
            end = 19; // Not only the point.
        }
        f.write_str(str::from_utf8(&text[..end]).expect("only has digits"))
    }
}

/// Writes a number with zeros before it, as long as the text is.
fn write_digits(text: &mut [u8], mut value: i64) {
    for digit in text.iter_mut().rev() {
        *digit = b'0' + (value % 10) as u8;
        value /= 10;
    }
}

/// Removes `start` from the text, and returns what is left.
fn after<'t, 'r>(text: &'r mut &'t str, start: &str) -> Option<&'r mut &'t str> {
    *text = text.strip_prefix(start)?;
    Some(text)
}

fn starts_with_digit(text: &str) -> bool {
    text.starts_with(|first: char| first.is_ascii_digit())
}

/// Removes a number with this many digits from the text.
fn number(text: &mut &str, least: usize, most: usize) -> Option<i64> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    if !(least..=most).contains(&digits) {
        return None;
    }
    let (number, rest) = text.split_at(digits);
    *text = rest;
    number.parse().ok()
}

/// Removes the digits after the point, and returns them as microseconds.
fn fraction(text: &mut &str) -> i64 {
    let end = text.bytes().take_while(u8::is_ascii_digit).count();
    let (digits, rest) = text.split_at(end);
    *text = rest;
    let digit = |index| digits.as_bytes().get(index).map_or(0, |digit| digit - b'0');
    let micros = (0..6).fold(0, |micros, index| micros * 10 + i64::from(digit(index)));
    micros + i64::from(digit(6) >= 5)
}

/// Reads a time zone such as `Z`, `+07` or `-03:30`.
fn zone(text: &str) -> Option<i64> {
    if text.is_empty() || ["z", "utc", "gmt"].contains(&text.to_ascii_lowercase().as_str()) {
        return Some(0);
    }
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let mut rest = text.strip_prefix(['+', '-'])?;
    let hours = number(&mut rest, 1, 4)?;
    let (hours, mut minutes) = match text.len() - rest.len() {
        ..=3 => (hours, 0),
        _ => (hours / 100, hours % 100),
    };
    if after(&mut rest, ":").is_some() {
        minutes = number(&mut rest, 2, 2)?;
    }
    let is_valid = rest.is_empty() && hours <= 15 && minutes <= 59;
    is_valid.then_some(sign * (hours * HOUR + minutes * MINUTE))
}

fn days_in(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The calendar repeats after 400 years, which have this many days.
const CYCLE: i64 = 146_097;
/// From 0000-03-01 to 1970-01-01.
const DAYS_BEFORE_1970: i64 = 719_468;

/// Returns the number of days from 1970-01-01 to this date. Years start in March here, so
/// that a leap day is the last day of a year.
fn days_until(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let in_cycle = year.rem_euclid(400);
    let month = (month + 9) % 12;
    let day_of_year = (153 * month + 2) / 5 + day - 1;
    let day = in_cycle * 365 + in_cycle / 4 - in_cycle / 100 + day_of_year;
    year.div_euclid(400) * CYCLE + day - DAYS_BEFORE_1970
}

/// Returns the year, month and day. This is the opposite of `days_until`.
fn date_of(days: i64) -> (i64, i64, i64) {
    let days = days + DAYS_BEFORE_1970;
    let day = days.rem_euclid(CYCLE);
    let in_cycle = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day_of_year = day - (365 * in_cycle + in_cycle / 4 - in_cycle / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = days.div_euclid(CYCLE) * 400 + in_cycle + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_shown_without_zeros_at_the_end() {
        for text in [
            "0001-01-01 00:00:00",
            "1969-12-31 23:59:59.999999",
            "2024-02-29 12:30:00.5",
            "2024-02-29 01:02:03.00004",
            "2024-10-20 10:20:30",
            "9999-12-31 23:59:59.10203",
        ] {
            assert_eq!(Timestamp::parse(text).unwrap().to_string(), text);
        }
    }

    #[test]
    fn every_day_has_its_date() {
        let mut days = days_until(1, 1, 1);
        assert_eq!(days, -719_162);
        for year in 1..=9999 {
            for month in 1..=12 {
                for day in 1..=days_in(year, month) {
                    assert_eq!(days_until(year, month, day), days);
                    assert_eq!(date_of(days), (year, month, day));
                    days += 1;
                }
            }
        }
        assert!(Timestamp::new(days * DAY - 1).is_some());
        assert!(Timestamp::new(days * DAY).is_none());
        assert!(Timestamp::new(-719_162 * DAY).is_some());
        for micros in [-719_162 * DAY - 1, i64::MIN, i64::MAX] {
            assert!(Timestamp::new(micros).is_none());
        }
    }

    #[test]
    fn texts_are_read_and_shown() {
        for (text, expected) in [
            ("2024-02-29", "2024-02-29 00:00:00"),
            (" 2024-2-9 1:02 ", "2024-02-09 01:02:00"),
            ("2024-02-29T23:59:59.999999Z", "2024-02-29 23:59:59.999999"),
            ("2024-12-31 23:59:59.9999995", "2025-01-01 00:00:00"),
            ("2024-01-01 00:00:00.120", "2024-01-01 00:00:00.12"),
            ("1969-12-31 23:59:59.5", "1969-12-31 23:59:59.5"),
            ("0001-01-01 00:00:00 utc", "0001-01-01 00:00:00"),
            ("2024-01-01 10:00:00+07", "2024-01-01 10:00:00"),
            ("2024-01-01 10:00:00 -0330", "2024-01-01 10:00:00"),
            ("2024-01-01 +00", "2024-01-01 00:00:00"),
            ("2024-01-01+07", "2024-01-01 00:00:00"),
        ] {
            let time = Timestamp::parse(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(time.to_string(), expected, "{text}");
            assert_eq!(Timestamp::parse(expected), Some(time));
        }
        for (text, expected) in [
            ("2024-01-01 10:00:00+07", "2024-01-01 03:00:00"),
            ("2024-01-01 22:00:00 -03:30", "2024-01-02 01:30:00"),
            ("2024-01-02 +07", "2024-01-01 17:00:00"),
            ("2024-01-01 22:00:00", "2024-01-01 22:00:00"),
        ] {
            let time = Timestamp::parse_with_zone(text).unwrap();
            assert_eq!(time.to_string(), expected, "{text}");
        }
        for text in [
            "",
            "now",
            "2024",
            "2024-01",
            "24-01-01",
            "2023-02-29",
            "1900-02-29",
            "2024-13-01",
            "2024-00-01",
            "2024-01-00",
            "0000-01-01",
            "12024-01-01",
            "2024-01-01 ",
            "2024-01-01x",
            "2024-01-01 24:00:00",
            "2024-01-01 10",
            "2024-01-01 10:60",
            "2024-01-01 10:00:60",
            "2024-01-01 10:00:00 Mars",
            "2024-01-01 10:00:00+16",
            "9999-12-31 23:59:59.9999999",
            "2024-01-01 1é:00",
        ] {
            let is_date = text.trim_ascii() == "2024-01-01";
            assert_eq!(Timestamp::parse(text).is_some(), is_date, "{text}");
        }
    }
}
