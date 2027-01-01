//! Functions for numbers, for the parts of a time, and `greatest` and `least`, as in PostgreSQL.
//!
//! An index can have any of them but `random`. So what one returns for a value can never
//! change, see `docs/lessons/015-functions-in-indexes.md`.
//!
//! Where we differ from PostgreSQL:
//!
//! - `power` and `sqrt` of a decimal are a real here, and a decimal there.
//! - `round(x, 2)` and `trunc(x, 2)` also take a real, which becomes a decimal first.
//! - `extract` from a date knows the hour, which is 0.
//! - `to_char` is only for times, and knows the patterns in [`PATTERNS`].

use std::borrow::Cow;

use crate::{
    Error, Result,
    relational::{Decimal, MAX_DIGITS, Timestamp, Value, queue},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScalarFunction {
    /// To the closest number, or to so many digits after the point.
    Round,
    /// The same, but always towards zero.
    Truncate,
    Floor,
    Ceiling,
    Power,
    SquareRoot,
    /// The largest one that is not NULL.
    Greatest,
    Least,
    /// A real from 0 up to 1, and another one each time.
    Random,
    /// `extract(part FROM time)`, which is a decimal, or `date_part`, which is a real.
    Part(Part, Exact),
    /// A time as a text, by a pattern such as `YYYY-MM-DD`.
    ToChar,
    /// The time that is so many seconds after the start of 1970.
    ToTimestamp,
    /// The receipt of a message of a queue, from its `visible_at` and its `id`. Nobody can
    /// call it by a name: it is what the column `receipt` of a queue stands for.
    Receipt,
}

/// Whether the result is a decimal, and not a real.
pub type Exact = bool;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    Year,
    Quarter,
    Month,
    /// Of the year, as ISO 8601 counts them: week 1 has the first Thursday.
    Week,
    /// The year that the week belongs to.
    IsoYear,
    Day,
    /// 1 to 366.
    DayOfYear,
    /// 0 is Sunday.
    DayOfWeek,
    /// 1 is Monday, and 7 is Sunday.
    IsoDayOfWeek,
    Hour,
    Minute,
    /// With its parts.
    Second,
    /// The seconds, with their parts, as milliseconds.
    Milliseconds,
    Microseconds,
    /// Seconds since the start of 1970.
    Epoch,
}

const TOO_LARGE: Error = Error::Calculation("the number is too large");
const OUT_OF_RANGE: Error = Error::Calculation("the time is not in the years from 1 to 9999");

const MICROS: i64 = 1_000_000;
const DAY: i64 = 24 * 60 * 60 * MICROS;

impl Part {
    /// By its name, as `extract` and `date_part` take it.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "year" | "years" => Part::Year,
            "quarter" => Part::Quarter,
            "month" | "months" => Part::Month,
            "week" => Part::Week,
            "isoyear" => Part::IsoYear,
            "day" | "days" => Part::Day,
            "doy" => Part::DayOfYear,
            "dow" => Part::DayOfWeek,
            "isodow" => Part::IsoDayOfWeek,
            "hour" | "hours" => Part::Hour,
            "minute" | "minutes" => Part::Minute,
            "second" | "seconds" => Part::Second,
            "millisecond" | "milliseconds" => Part::Milliseconds,
            "microsecond" | "microseconds" => Part::Microseconds,
            "epoch" => Part::Epoch,
            _ => return None,
        })
    }

    /// Returns the part as a whole number, and how many of its last digits are after the point.
    fn of(self, time: Timestamp) -> (i64, u8) {
        let date = Calendar::of(time);
        let in_day = time.micros().rem_euclid(DAY);
        let in_minute = in_day % (60 * MICROS);
        match self {
            Part::Year => (date.year, 0),
            Part::Quarter => ((date.month + 2) / 3, 0),
            Part::Month => (date.month, 0),
            Part::Week => (date.iso_week().1, 0),
            Part::IsoYear => (date.iso_week().0, 0),
            Part::Day => (date.day, 0),
            Part::DayOfYear => (date.day_of_year, 0),
            Part::DayOfWeek => (date.day_of_week % 7, 0),
            Part::IsoDayOfWeek => (date.day_of_week, 0),
            Part::Hour => (in_day / (3600 * MICROS), 0),
            Part::Minute => (in_day / (60 * MICROS) % 60, 0),
            Part::Second => (in_minute, 6),
            Part::Milliseconds => (in_minute, 3),
            Part::Microseconds => (in_minute, 0),
            Part::Epoch => (time.micros(), 6),
        }
    }
}

/// The day that a time is in.
struct Calendar {
    year: i64,
    month: i64,
    day: i64,
    /// From 1.
    day_of_year: i64,
    /// 1 is Monday, and 7 is Sunday.
    day_of_week: i64,
}

impl Calendar {
    fn of(time: Timestamp) -> Self {
        let (year, month, day) = time.date();
        let days = time.micros().div_euclid(DAY);
        const BEFORE: [i64; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
        let after_leap_day = month > 2 && is_leap(year);
        Self {
            year,
            month,
            day,
            day_of_year: BEFORE[month as usize - 1] + day + i64::from(after_leap_day),
            // 1970-01-01 was a Thursday.
            day_of_week: (days + 3).rem_euclid(7) + 1,
        }
    }

    /// The year and the week of ISO 8601.
    fn iso_week(&self) -> (i64, i64) {
        let week = (self.day_of_year - self.day_of_week + 10) / 7;
        if week < 1 {
            (self.year - 1, iso_weeks(self.year - 1))
        } else if week > iso_weeks(self.year) {
            (self.year + 1, 1)
        } else {
            (self.year, week)
        }
    }
}

fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// How many weeks the year has: 53 if it starts or ends with a Thursday.
fn iso_weeks(year: i64) -> i64 {
    let last_day = |year: i64| (year + year / 4 - year / 100 + year / 400) % 7;
    match last_day(year) == 4 || last_day(year - 1) == 3 {
        true => 53,
        false => 52,
    }
}

#[derive(Clone, Copy)]
enum Rounding {
    /// To the closest, and away from zero if two are equally close.
    Nearest,
    TowardsZero,
    Down,
    Up,
}

/// Returns the number with `places` digits after the point. Less than none rounds to tens,
/// hundreds and so on.
fn rounded(number: Decimal, places: i64, rounding: Rounding) -> Result<Decimal> {
    let (digits, scale) = (number.digits(), i64::from(number.scale()));
    let places = places.clamp(-64, MAX_DIGITS.into());
    let power = |exponent: i64| 10_i128.checked_pow(exponent as u32);
    let fits = |digits: i128| digits.unsigned_abs() < 10_u128.pow(MAX_DIGITS.into());
    if places >= scale {
        // Only more zeros. Without them if they do not fit, which is the same number.
        let longer = power(places - scale).and_then(|power| digits.checked_mul(power));
        return Ok(match longer.filter(|longer| fits(*longer)) {
            Some(longer) => Decimal::new(longer, places as u8),
            None => number,
        });
    }
    // More than any number has digits, so nothing is left of it.
    let Some(unit) = power(scale - places) else {
        return Ok(Decimal::new(0, 0));
    };
    let (whole, rest) = (digits / unit, digits % unit);
    let step = match rounding {
        Rounding::Nearest if rest.unsigned_abs() * 2 >= unit.unsigned_abs() => rest.signum(),
        Rounding::Down if rest < 0 => -1,
        Rounding::Up if rest > 0 => 1,
        _ => 0,
    };
    let whole = whole + step;
    if places >= 0 {
        return Ok(Decimal::new(whole, places as u8));
    }
    let digits = power(-places).and_then(|power| whole.checked_mul(power));
    let digits = digits.filter(|digits| fits(*digits)).ok_or(TOO_LARGE)?;
    Ok(Decimal::new(digits, 0))
}

fn real(value: &Value) -> Option<f64> {
    match value {
        Value::Integer(value) => Some(*value as f64),
        Value::Real(value) => Some(*value),
        Value::Decimal(value) => Some(value.to_real()),
        _ => None,
    }
}

fn decimal(value: &Value) -> Result<Option<Decimal>> {
    Ok(match value {
        Value::Integer(value) => Some(Decimal::new(*value, 0)),
        Value::Decimal(value) => Some(*value),
        Value::Real(value) => Some(Decimal::from_real(*value).ok_or(TOO_LARGE)?),
        _ => None,
    })
}

fn time(value: &Value) -> Option<Timestamp> {
    match value {
        Value::Timestamp(time) | Value::Instant(time) => Some(*time),
        Value::Date(date) => Some(date.start()),
        _ => None,
    }
}

impl ScalarFunction {
    /// By its name, for those that are called like any function.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "round" => ScalarFunction::Round,
            "trunc" => ScalarFunction::Truncate,
            "floor" => ScalarFunction::Floor,
            "ceil" | "ceiling" => ScalarFunction::Ceiling,
            "power" | "pow" => ScalarFunction::Power,
            "sqrt" => ScalarFunction::SquareRoot,
            "greatest" => ScalarFunction::Greatest,
            "least" => ScalarFunction::Least,
            "random" => ScalarFunction::Random,
            "to_char" => ScalarFunction::ToChar,
            "to_timestamp" => ScalarFunction::ToTimestamp,
            _ => return None,
        })
    }

    /// Returns whether it can have so many arguments.
    pub fn takes(self, count: usize) -> bool {
        match self {
            ScalarFunction::Round | ScalarFunction::Truncate => (1..=2).contains(&count),
            ScalarFunction::Power | ScalarFunction::ToChar | ScalarFunction::Receipt => count == 2,
            ScalarFunction::Greatest | ScalarFunction::Least => count >= 1,
            ScalarFunction::Random => count == 0,
            _ => count == 1,
        }
    }

    /// The arguments must be of the types that binding allows. NULL gives NULL, but
    /// `greatest` and `least` leave it out.
    pub fn call(self, arguments: &[Cow<'_, Value>]) -> Result<Value> {
        let arguments: Vec<&Value> = arguments.iter().map(|each| &**each).collect();
        match self {
            ScalarFunction::Greatest | ScalarFunction::Least => {
                let mut best: Option<&Value> = None;
                for each in arguments.iter().filter(|each| ***each != Value::Null) {
                    let is_better = best
                        .and_then(|best| each.compare(best))
                        .is_none_or(|order| match self {
                            ScalarFunction::Greatest => order.is_gt(),
                            _ => order.is_lt(),
                        });
                    if is_better {
                        best = Some(each);
                    }
                }
                return Ok(best.cloned().unwrap_or(Value::Null));
            }
            ScalarFunction::Random => {
                let mut bytes = [0; 8];
                getrandom::fill(&mut bytes).map_err(std::io::Error::from)?;
                // The 53 bits that a real between 0 and 1 can have.
                let bits = u64::from_le_bytes(bytes) >> 11;
                return Ok(Value::Real(bits as f64 / (1_u64 << 53) as f64));
            }
            _ if arguments.contains(&&Value::Null) => return Ok(Value::Null),
            _ => {}
        }
        Ok(match (self, &arguments[..]) {
            (ScalarFunction::Round, [Value::Real(value)]) => Value::Real(value.round_ties_even()),
            (ScalarFunction::Truncate, [Value::Real(value)]) => Value::Real(value.trunc()),
            (ScalarFunction::Floor, [Value::Real(value)]) => Value::Real(value.floor()),
            (ScalarFunction::Ceiling, [Value::Real(value)]) => Value::Real(value.ceil()),
            // An integer is a real for these, as in PostgreSQL.
            (
                ScalarFunction::Round
                | ScalarFunction::Truncate
                | ScalarFunction::Floor
                | ScalarFunction::Ceiling,
                [Value::Integer(value)],
            ) => Value::Real(*value as f64),
            (ScalarFunction::Round | ScalarFunction::Truncate, [value, Value::Integer(places)]) => {
                let rounding = match self {
                    ScalarFunction::Round => Rounding::Nearest,
                    _ => Rounding::TowardsZero,
                };
                match decimal(value)? {
                    Some(value) => Value::Decimal(rounded(value, *places, rounding)?),
                    None => Value::Null,
                }
            }
            (
                ScalarFunction::Round
                | ScalarFunction::Truncate
                | ScalarFunction::Floor
                | ScalarFunction::Ceiling,
                [Value::Decimal(value)],
            ) => {
                let rounding = match self {
                    ScalarFunction::Round => Rounding::Nearest,
                    ScalarFunction::Truncate => Rounding::TowardsZero,
                    ScalarFunction::Floor => Rounding::Down,
                    _ => Rounding::Up,
                };
                Value::Decimal(rounded(*value, 0, rounding)?)
            }
            (ScalarFunction::Power, [base, exponent]) => {
                let (Some(base), Some(exponent)) = (real(base), real(exponent)) else {
                    return Ok(Value::Null);
                };
                if base == 0.0 && exponent < 0.0 {
                    let reason = "zero raised to a negative power is undefined";
                    return Err(Error::Calculation(reason));
                }
                if base < 0.0 && exponent.fract() != 0.0 {
                    let reason = "a negative number raised to a power that is not whole has \
                                  no result";
                    return Err(Error::Calculation(reason));
                }
                let result = base.powf(exponent);
                if result.is_infinite() && base.is_finite() && exponent.is_finite() {
                    return Err(TOO_LARGE);
                }
                Value::Real(result)
            }
            (ScalarFunction::SquareRoot, [value]) => match real(value) {
                Some(value) if value < 0.0 => {
                    let reason = "cannot take the square root of a negative number";
                    return Err(Error::Calculation(reason));
                }
                Some(value) => Value::Real(value.sqrt()),
                None => Value::Null,
            },
            (ScalarFunction::Part(part, exact), [value]) => {
                let Some(time) = time(value) else {
                    return Ok(Value::Null);
                };
                let (digits, scale) = part.of(time);
                let exact_value = Decimal::new(digits, scale);
                match exact {
                    true => Value::Decimal(exact_value),
                    false => Value::Real(exact_value.to_real()),
                }
            }
            (ScalarFunction::ToChar, [value, Value::Text(pattern)]) => {
                // A date is at midnight in UTC, as a time with a zone is.
                let zone = (!matches!(value, Value::Timestamp(_))).then_some("UTC");
                match time(value) {
                    Some(time) => Value::Text(to_char(time, zone.unwrap_or(""), pattern)),
                    None => Value::Null,
                }
            }
            (ScalarFunction::Receipt, [visible_at, id]) => queue::receipt(visible_at, id),
            (ScalarFunction::ToTimestamp, [value]) => {
                let Some(seconds) = decimal(value)? else {
                    return Ok(Value::Null);
                };
                let micros = rounded(seconds, 6, Rounding::Nearest)?;
                let micros = match micros.scale() {
                    6 => i64::try_from(micros.digits()).ok(),
                    // It had no room for six more digits.
                    _ => None,
                };
                let time = micros.and_then(Timestamp::new).ok_or(OUT_OF_RANGE)?;
                Value::Instant(time)
            }
            _ => Value::Null,
        })
    }
}

const MONTHS: [&str; 12] = [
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

/// From Monday.
const DAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

/// What `to_char` knows, the longer ones first where one starts like another. They are found
/// in capitals and in small letters, but not in both, so `Dd` is `D` twice. Everything else stays as it is, and so does a text in
/// double quotes. `FM` before a pattern leaves out its zeros and spaces, and `TH` or `th`
/// after a number adds `ST`, `nd`, `rd` or `th`.
///
/// PostgreSQL has more: `BC`, `AD`, `SP`, `TM` and the time zones by name.
pub const PATTERNS: &[&str] = &[
    "MONTH", "MON", "MM", "MI", "MS", "DAY", "DDD", "DD", "DY", "D", "Y,YYY", "YYYY", "YYY", "YY",
    "Y", "IYYY", "IYY", "IY", "IW", "I", "HH24", "HH12", "HH", "SSSSS", "SSSS", "SS", "US", "FF1",
    "FF2", "FF3", "FF4", "FF5", "FF6", "WW", "W", "CC", "J", "Q", "RM", "TZH", "TZM", "TZ", "OF",
    "A.M.", "P.M.", "AM", "PM",
];

const ROMAN: [&str; 12] = [
    "I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII",
];

/// A part of what `to_char` writes.
enum Piece {
    /// With so many digits, unless `FM` is before it.
    Number(i64, usize),
    Text(String),
}

fn to_char(time: Timestamp, zone: &str, pattern: &str) -> String {
    let date = Calendar::of(time);
    let in_day = time.micros().rem_euclid(DAY);
    let hour = in_day / (3600 * MICROS);
    let iso_year = date.iso_week().0;
    let mut result = String::new();
    let mut rest = pattern;
    let mut is_short = false;
    while let Some(first) = rest.chars().next() {
        if first == '"' {
            // To the next quote. A backslash keeps what follows it, also a quote.
            let mut letters = rest[1..].char_indices();
            let mut end = rest.len();
            while let Some((at, letter)) = letters.next() {
                match letter {
                    '"' => {
                        end = at + 2;
                        break;
                    }
                    '\\' => result.extend(letters.next().map(|(_, kept)| kept)),
                    other => result.push(other),
                }
            }
            rest = rest.get(end..).unwrap_or("");
            continue;
        }
        if rest.starts_with("\\\"") {
            result.push('"');
            rest = &rest[2..];
            continue;
        }
        if rest.starts_with("FM") || rest.starts_with("fm") {
            is_short = true;
            rest = &rest[2..];
            continue;
        }
        // All in capitals or all in small letters. Only a name can also be as `Month`.
        let starts = |name: &str| {
            let Some(start) = rest.get(..name.len()) else {
                return false;
            };
            let is_name = ["MONTH", "MON", "DAY", "DY"].contains(&name);
            let is_mixed = start.contains(|l: char| l.is_ascii_uppercase())
                && start.contains(|l: char| l.is_ascii_lowercase());
            start.eq_ignore_ascii_case(name)
                && (!is_mixed || is_name && start[1..] == name[1..].to_ascii_lowercase())
        };
        let Some(name) = PATTERNS.iter().find(|name| starts(name)) else {
            result.push(first);
            rest = &rest[first.len_utf8()..];
            is_short = false;
            continue;
        };
        let written = &rest[..name.len()];
        rest = &rest[name.len()..];
        let is_small = written.starts_with(|letter: char| letter.is_ascii_lowercase());
        // A name is written as the pattern is: MONTH, Month or month.
        let named = |name: &str, width: usize| {
            let mut letters = written.chars();
            let is_upper = |letter: Option<char>| letter.is_some_and(|l| l.is_ascii_uppercase());
            let name = match (is_upper(letters.next()), is_upper(letters.next())) {
                (true, true) => name.to_ascii_uppercase(),
                (true, false) => name.to_owned(),
                _ => name.to_ascii_lowercase(),
            };
            Piece::Text(match is_short {
                true => name,
                false => format!("{name:width$}"),
            })
        };
        let cased = |text: &str| {
            Piece::Text(match is_small {
                true => text.to_ascii_lowercase(),
                false => text.to_owned(),
            })
        };
        let month = MONTHS[date.month as usize - 1];
        let day = DAYS[date.day_of_week as usize - 1];
        let part = in_day % MICROS;
        let piece = match *name {
            "Y,YYY" => Piece::Text(format!("{},{:03}", date.year / 1000, date.year % 1000)),
            "YYYY" => Piece::Number(date.year, 4),
            "YYY" => Piece::Number(date.year % 1000, 3),
            "YY" => Piece::Number(date.year % 100, 2),
            "Y" => Piece::Number(date.year % 10, 1),
            "IYYY" => Piece::Number(iso_year, 4),
            "IYY" => Piece::Number(iso_year % 1000, 3),
            "IY" => Piece::Number(iso_year % 100, 2),
            "I" => Piece::Number(iso_year % 10, 1),
            "IW" => Piece::Number(date.iso_week().1, 2),
            "MM" => Piece::Number(date.month, 2),
            "DDD" => Piece::Number(date.day_of_year, 3),
            "DD" => Piece::Number(date.day, 2),
            // 1 is Sunday.
            "D" => Piece::Number(date.day_of_week % 7 + 1, 1),
            // Of the month and of the year: the first one is the first 7 days.
            "W" => Piece::Number((date.day - 1) / 7 + 1, 1),
            "WW" => Piece::Number((date.day_of_year - 1) / 7 + 1, 2),
            "CC" => Piece::Number((date.year - 1).div_euclid(100) + 1, 2),
            // The days since the start of the Julian period. 1970-01-01 was day 2440588.
            "J" => Piece::Number(time.micros().div_euclid(DAY) + 2_440_588, 1),
            "Q" => Piece::Number((date.month + 2) / 3, 1),
            "HH24" => Piece::Number(hour, 2),
            "HH12" | "HH" => Piece::Number((hour + 11) % 12 + 1, 2),
            "MI" => Piece::Number(in_day / (60 * MICROS) % 60, 2),
            "SS" => Piece::Number(in_day / MICROS % 60, 2),
            // Seconds since midnight.
            "SSSSS" | "SSSS" => Piece::Number(in_day / MICROS, 1),
            "MS" => Piece::Text(format!("{:03}", part / 1000)),
            "US" => Piece::Text(format!("{part:06}")),
            "FF1" | "FF2" | "FF3" | "FF4" | "FF5" | "FF6" => {
                let digits = usize::from(name.as_bytes()[2] - b'0');
                Piece::Text(format!("{part:06}")[..digits].to_owned())
            }
            "RM" => match is_short {
                true => cased(ROMAN[date.month as usize - 1]),
                false => cased(&format!("{:4}", ROMAN[date.month as usize - 1])),
            },
            "TZ" => cased(zone),
            // All times are in UTC.
            "OF" | "TZH" => Piece::Text("+00".into()),
            "TZM" => Piece::Text("00".into()),
            "MONTH" => named(month, 9),
            "MON" => named(&month[..3], 3),
            "DAY" => named(day, 9),
            "DY" => named(&day[..3], 3),
            "A.M." | "P.M." => cased(if hour < 12 { "A.M." } else { "P.M." }),
            // PM is the same as AM: both say which half of the day it is.
            _ => cased(if hour < 12 { "AM" } else { "PM" }),
        };
        match piece {
            Piece::Text(text) => result += &text,
            Piece::Number(value, width) => {
                result += &match is_short {
                    true => value.to_string(),
                    false => format!("{value:0width$}"),
                };
                let suffix = rest.get(..2).filter(|next| next.eq_ignore_ascii_case("th"));
                if let Some(written) = suffix {
                    let ordinal = match (value % 100, value % 10) {
                        (11..=13, _) => "th",
                        (_, 1) => "st",
                        (_, 2) => "nd",
                        (_, 3) => "rd",
                        _ => "th",
                    };
                    result += &match written.starts_with('T') {
                        true => ordinal.to_ascii_uppercase(),
                        false => ordinal.to_owned(),
                    };
                    rest = &rest[2..];
                }
            }
        }
        is_short = false;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(function: ScalarFunction, arguments: &[Value]) -> Result<Value> {
        let arguments: Vec<_> = arguments.iter().map(Cow::Borrowed).collect();
        function.call(&arguments)
    }

    fn decimal(text: &str) -> Value {
        Value::Decimal(Decimal::parse_exact(text).unwrap())
    }

    fn time(text: &str) -> Value {
        Value::Timestamp(Timestamp::parse(text).unwrap())
    }

    /// A decimal with all its digits: 1.500 and 1.5 are equal, but not the same.
    fn shown(value: &Value) -> String {
        match value {
            Value::Decimal(value) => value.to_string(),
            other => format!("{other:?}"),
        }
    }

    /// As PostgreSQL does. `src/sql/tests/like_postgres.rs` has what PostgreSQL 17 answered.
    #[test]
    fn numbers_are_rounded_as_in_postgresql() {
        use ScalarFunction::{Ceiling, Floor, Round, Truncate};
        let int = Value::Integer;
        let cases = [
            (Round, vec![decimal("2.5")], decimal("3")),
            (Round, vec![decimal("-2.5")], decimal("-3")),
            (Round, vec![decimal("2.4")], decimal("2")),
            (Round, vec![decimal("1.567"), int(2)], decimal("1.57")),
            (Round, vec![decimal("1.5"), int(3)], decimal("1.500")),
            (Round, vec![decimal("149.9"), int(-2)], decimal("100")),
            (Round, vec![decimal("150"), int(-2)], decimal("200")),
            (Round, vec![decimal("-150"), int(-2)], decimal("-200")),
            (Round, vec![decimal("4.9"), int(-5)], decimal("0")),
            (Round, vec![int(7), int(2)], decimal("7.00")),
            (Truncate, vec![decimal("1.567"), int(2)], decimal("1.56")),
            (Truncate, vec![decimal("-1.567"), int(2)], decimal("-1.56")),
            (Truncate, vec![decimal("-1.9")], decimal("-1")),
            (Truncate, vec![decimal("199"), int(-2)], decimal("100")),
            (Floor, vec![decimal("-1.5")], decimal("-2")),
            (Floor, vec![decimal("1.5")], decimal("1")),
            (Ceiling, vec![decimal("-1.5")], decimal("-1")),
            (Ceiling, vec![decimal("1.2")], decimal("2")),
            (Ceiling, vec![decimal("3")], decimal("3")),
            // A real rounds a half to the even number.
            (Round, vec![Value::Real(2.5)], Value::Real(2.0)),
            (Round, vec![Value::Real(3.5)], Value::Real(4.0)),
            (Round, vec![Value::Real(-0.4)], Value::Real(-0.0)),
            (Truncate, vec![Value::Real(-1.9)], Value::Real(-1.0)),
            (Floor, vec![Value::Real(-1.5)], Value::Real(-2.0)),
            (Ceiling, vec![Value::Real(1.2)], Value::Real(2.0)),
            (Round, vec![int(7)], Value::Real(7.0)),
            (Floor, vec![int(7)], Value::Real(7.0)),
            (Round, vec![Value::Null], Value::Null),
            (Round, vec![decimal("1.5"), Value::Null], Value::Null),
        ];
        for (function, arguments, expected) in cases {
            let found = call(function, &arguments).unwrap();
            assert_eq!(found, expected, "{function:?} {arguments:?}");
            // 1.500 and 1.5 are equal, so the digits are compared too.
            assert_eq!(
                shown(&found),
                shown(&expected),
                "{function:?} {arguments:?}"
            );
        }
        // A number keeps all its digits when more are asked for than there is room for.
        let long = decimal("123456789012345678901234567890.123456");
        assert_eq!(call(Round, &[long.clone(), int(30)]).unwrap(), long);
    }

    #[test]
    fn powers_and_roots_have_errors_where_there_is_no_result() {
        use ScalarFunction::{Power, SquareRoot};
        let real = Value::Real;
        assert_eq!(
            call(Power, &[Value::Integer(2), Value::Integer(10)]).unwrap(),
            real(1024.0)
        );
        assert_eq!(
            call(Power, &[decimal("2.5"), real(2.0)]).unwrap(),
            real(6.25)
        );
        assert_eq!(call(Power, &[real(-8.0), real(3.0)]).unwrap(), real(-512.0));
        assert_eq!(call(Power, &[real(0.0), real(0.0)]).unwrap(), real(1.0));
        assert_eq!(call(SquareRoot, &[Value::Integer(9)]).unwrap(), real(3.0));
        assert_eq!(call(SquareRoot, &[decimal("2.25")]).unwrap(), real(1.5));
        assert_eq!(call(SquareRoot, &[Value::Null]).unwrap(), Value::Null);
        assert!(call(Power, &[real(0.0), real(-1.0)]).is_err());
        assert!(call(Power, &[real(-8.0), real(0.5)]).is_err());
        assert!(call(Power, &[real(10.0), real(400.0)]).is_err());
        assert!(call(SquareRoot, &[real(-1.0)]).is_err());
    }

    #[test]
    fn the_greatest_and_the_least_leave_out_null() {
        use ScalarFunction::{Greatest, Least};
        let (int, text) = (Value::Integer, |text: &str| Value::Text(text.to_owned()));
        assert_eq!(
            call(Greatest, &[int(1), Value::Null, int(3), int(2)]).unwrap(),
            int(3)
        );
        assert_eq!(call(Least, &[int(2), Value::Null, int(1)]).unwrap(), int(1));
        assert_eq!(call(Least, &[text("b"), text("B")]).unwrap(), text("B"));
        assert_eq!(
            call(Greatest, &[Value::Null, Value::Null]).unwrap(),
            Value::Null
        );
        assert_eq!(call(Greatest, &[int(5)]).unwrap(), int(5));
    }

    #[test]
    fn random_numbers_are_from_0_up_to_1_and_differ() {
        let numbers = (0..100).map(|_| match call(ScalarFunction::Random, &[]).unwrap() {
            Value::Real(number) => number,
            other => panic!("{other:?}"),
        });
        let numbers: Vec<f64> = numbers.collect();
        assert!(numbers.iter().all(|number| (0.0..1.0).contains(number)));
        assert!(numbers.iter().any(|number| *number != numbers[0]));
    }

    /// As PostgreSQL does. `src/sql/tests/like_postgres.rs` has what PostgreSQL 17 answered.
    #[test]
    fn a_time_has_its_parts() {
        let cases = [
            ("2026-12-29 14:05:09.123456", "year", "2026"),
            ("2026-12-29 14:05:09.123456", "quarter", "4"),
            ("2026-12-29 14:05:09.123456", "month", "12"),
            ("2026-12-29 14:05:09.123456", "day", "29"),
            ("2026-12-29 14:05:09.123456", "hour", "14"),
            ("2026-12-29 14:05:09.123456", "minute", "5"),
            ("2026-12-29 14:05:09.123456", "second", "9.123456"),
            ("2026-12-29 14:05:09.123456", "milliseconds", "9123.456"),
            ("2026-12-29 14:05:09.123456", "microseconds", "9123456"),
            ("2026-12-29 14:05:09.123456", "epoch", "1798553109.123456"),
            // A Tuesday.
            ("2026-12-29 14:05:09.123456", "dow", "2"),
            ("2026-12-29 14:05:09.123456", "isodow", "2"),
            ("2026-12-29 14:05:09.123456", "doy", "363"),
            ("2026-12-29 14:05:09.123456", "week", "53"),
            ("2026-12-29 14:05:09.123456", "isoyear", "2026"),
            // A Sunday.
            ("2024-03-03", "dow", "0"),
            ("2024-03-03", "isodow", "7"),
            ("2024-03-03", "doy", "63"),
            ("2024-12-31", "doy", "366"),
            // The first days of a year can be in the last week of the year before, and the
            // last ones in the first week of the next.
            ("2021-01-03", "week", "53"),
            ("2021-01-03", "isoyear", "2020"),
            ("2021-01-04", "week", "1"),
            ("2024-12-30", "week", "1"),
            ("2024-12-30", "isoyear", "2025"),
            ("2023-01-01", "week", "52"),
            ("1969-12-31 23:59:59.5", "epoch", "-0.500000"),
            ("1969-12-31 23:59:59.5", "second", "59.500000"),
            ("1969-12-31 23:59:59.5", "dow", "3"),
            ("0001-01-01", "year", "1"),
            ("0001-01-01", "isodow", "1"),
        ];
        for (text, part, expected) in cases {
            let part = Part::named(part).unwrap();
            let found = call(ScalarFunction::Part(part, true), &[time(text)]).unwrap();
            assert_eq!(shown(&found), expected, "{part:?} of {text}");
        }
        let date_part = ScalarFunction::Part(Part::Second, false);
        let found = call(date_part, &[time("2026-12-29 14:05:09.5")]).unwrap();
        assert_eq!(found, Value::Real(9.5));
        assert_eq!(Part::named("fortnight"), None);
        assert_eq!(Part::named("YEAR"), Some(Part::Year));
    }

    /// As PostgreSQL does. `src/sql/tests/like_postgres.rs` has what PostgreSQL 17 answered.
    #[test]
    fn a_time_becomes_a_text_by_a_pattern() {
        let cases = [
            (
                "2026-01-05 14:05:09.123456",
                "YYYY-MM-DD HH24:MI:SS",
                "2026-01-05 14:05:09",
            ),
            (
                "2026-01-05 14:05:09.123456",
                "yyyy-mm-dd hh24:mi:ss.us",
                "2026-01-05 14:05:09.123456",
            ),
            (
                "2026-01-05 14:05:09.123456",
                "DD/MM/YY HH12:MI AM",
                "05/01/26 02:05 PM",
            ),
            ("2026-01-05 00:05:09", "HH:MI am", "12:05 am"),
            ("2026-01-05 12:05:09", "HH pm", "12 pm"),
            ("2026-01-05 14:05:09.123456", "SS.MS", "09.123"),
            (
                "2026-01-05 14:05:09",
                "Day, DD Month YYYY",
                "Monday   , 05 January   2026",
            ),
            (
                "2026-01-05 14:05:09",
                "FMDay, FMDD FMMonth YYYY",
                "Monday, 5 January 2026",
            ),
            (
                "2026-01-05 14:05:09",
                "DY dy Dy MON mon Mon",
                "MON mon Mon JAN jan Jan",
            ),
            (
                "2026-01-05 14:05:09",
                "MONTH|month|DAY|day",
                "JANUARY  |january  |MONDAY   |monday   ",
            ),
            ("2026-01-05 14:05:09", "Q D DDD IW IYYY", "1 2 005 02 2026"),
            (
                "2026-01-05 14:05:09",
                "\"Year\" YYYY \"MM\"",
                "Year 2026 MM",
            ),
            ("2026-01-05 14:05:09", "FMMM/FMDD FMHH24h", "1/5 14h"),
            ("2026-01-05 14:05:09", "été à YYYY", "été à 2026"),
            ("2026-01-05 14:05:09", "TZ", ""),
            ("2026-01-05 14:05:09", "", ""),
        ];
        for (text, pattern, expected) in cases {
            let pattern = Value::Text(pattern.to_owned());
            let found = call(ScalarFunction::ToChar, &[time(text), pattern.clone()]).unwrap();
            assert_eq!(found, Value::Text(expected.to_owned()), "{pattern:?}");
        }
        let instant = Value::Instant(Timestamp::parse("2026-01-05 14:05:09").unwrap());
        let pattern = Value::Text("HH24 TZ tz".to_owned());
        let found = call(ScalarFunction::ToChar, &[instant, pattern]).unwrap();
        assert_eq!(found, Value::Text("14 UTC utc".to_owned()));
    }

    #[test]
    fn seconds_since_1970_become_a_time() {
        let instant = |text| Value::Instant(Timestamp::parse(text).unwrap());
        let to = |value| call(ScalarFunction::ToTimestamp, &[value]);
        assert_eq!(to(Value::Integer(0)).unwrap(), instant("1970-01-01"));
        assert_eq!(
            to(decimal("1798553109.123456")).unwrap(),
            instant("2026-12-29 14:05:09.123456")
        );
        assert_eq!(
            to(Value::Real(-0.5)).unwrap(),
            instant("1969-12-31 23:59:59.5")
        );
        assert_eq!(to(Value::Null).unwrap(), Value::Null);
        assert!(to(Value::Integer(i64::MAX)).is_err());
        assert!(to(Value::Real(1e300)).is_err());
    }
}
