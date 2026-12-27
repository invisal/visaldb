//! The rules of a table that is a time series. See `docs/internals/05-timeseries.md`.
//!
//! Its rows are only added. Old rows are stored by column, and each type of column needs an
//! encoding in `crate::series`. So the types are few, and what is refused here can be allowed
//! later, but not the other way round.

use std::fmt;

use super::{
    Column, DefaultValue, Interval, Numbering, Series, Size, Table, Timestamp, Type, Value,
};
use crate::{Error, Result};

/// The most columns that a time series can have.
pub const MAX_COLUMNS: usize = 16;

/// The most characters that a text in a time series can have.
pub const MAX_TEXT: usize = 255;

/// The most digits of a DECIMAL, so that all of them fit into 64 bits.
const MAX_DIGITS: u8 = 18;

/// Why a time series has no primary key and no unique index.
pub const NO_DUPLICATES: &str =
    "a time series does not check for duplicates, so it has no primary key and nothing unique";

fn invalid<T>(reason: String) -> Result<T> {
    Err(Error::InvalidTable(reason))
}

/// Checks a column of a time series.
pub(super) fn check_column(column: &Column) -> Result<()> {
    let name = &column.name;
    let instead = match (column.column_type, column.size) {
        (Type::Boolean | Type::Integer | Type::Int32 | Type::Int16 | Type::Real, _) => None,
        (Type::Text | Type::Uuid | Type::Date | Type::Instant, _) => None,
        (Type::Decimal, Size::Digits { precision, .. }) if precision <= MAX_DIGITS => None,
        (Type::Decimal, _) => Some(format!("Say how many digits, {MAX_DIGITS} at most")),
        (Type::Timestamp, _) => Some("Use TIMESTAMPTZ".to_owned()),
        (Type::Character, _) => Some("Use TEXT".to_owned()),
        (Type::Json | Type::Jsonb | Type::Blob, _) => {
            Some("Put it into a table that you join".to_owned())
        }
    };
    if let Some(instead) = instead {
        let column_type = column.column_type;
        return invalid(format!(
            "a time series cannot have {column_type}, as column {name:?} is. {instead}"
        ));
    }
    if column.numbering != Numbering::None {
        return invalid(format!(
            "a time series cannot give numbers to its rows, as column {name:?} wants"
        ));
    }
    Ok(())
}

pub(super) fn check_count(columns: usize) -> Result<()> {
    match columns > MAX_COLUMNS {
        true => invalid(format!(
            "a time series can have {MAX_COLUMNS} columns, not {columns}"
        )),
        false => Ok(()),
    }
}

/// Checks the columns of a new time series, and makes those that say what a row belongs to
/// NOT NULL. The time is the current one if a row has none. Returns where the columns of
/// `series` are, and that with the time.
pub(super) fn define(
    columns: &mut [Column],
    series: &[&str],
    time: &str,
) -> Result<(Vec<usize>, usize)> {
    check_count(columns.len())?;
    for column in columns.iter() {
        check_column(column)?;
    }
    let find = |name: &str| {
        let found = columns.iter().position(|column| column.is_called(name));
        found.ok_or_else(|| Error::ColumnNotFound(name.to_owned()))
    };
    let time = find(time)?;
    if columns[time].column_type != Type::Instant {
        return invalid(format!(
            "the last column in SERIES is the time, so {:?} must be a TIMESTAMPTZ",
            columns[time].name
        ));
    }
    if series.len() > 1 {
        return invalid(
            "SERIES can have one column before the time, which says what a row belongs to".into(),
        );
    }
    let series = series.iter().map(|name| find(name));
    let series = series.collect::<Result<Vec<_>>>()?;
    for position in &series {
        let column = &columns[*position];
        let is_possible = column.column_type.is_integer()
            || matches!(column.column_type, Type::Text | Type::Uuid);
        if !is_possible {
            return invalid(format!(
                "column {:?} says what a row belongs to, so it must be an integer, a TEXT or a \
                 UUID",
                column.name
            ));
        }
    }
    for position in series.iter().chain([&time]) {
        columns[*position].not_null = true;
    }
    if columns[time].default == DefaultValue::default() {
        columns[time].default = DefaultValue::Now;
    }
    Ok((series, time))
}

/// How long a time series keeps its rows, as it was written: `KEEP 30 DAYS`. Months and
/// years are those of the calendar: with one month, a row of March 31 is kept until the
/// end of April 30.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keep {
    count: u32,
    unit: KeepUnit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeepUnit {
    Hours,
    Days,
    Weeks,
    Months,
    Years,
}

/// The names of the units, in the order of their numbers in the catalog.
const UNITS: [(KeepUnit, &str); 5] = [
    (KeepUnit::Hours, "hour"),
    (KeepUnit::Days, "day"),
    (KeepUnit::Weeks, "week"),
    (KeepUnit::Months, "month"),
    (KeepUnit::Years, "year"),
];

/// Longer than this is forever, and is written without `KEEP`.
const MAX_KEEP_YEARS: u32 = 1000;

impl Keep {
    /// From a number and a unit, such as `day` or `DAYS`. `None` if it is not from one hour
    /// to 1000 years.
    pub fn new(count: i64, unit: &str) -> Option<Self> {
        let unit = unit.to_ascii_lowercase();
        let unit = unit.strip_suffix('s').unwrap_or(&unit);
        let (unit, _) = UNITS.iter().find(|(_, name)| *name == unit)?;
        let count = u32::try_from(count).ok().filter(|count| *count > 0)?;
        let years = match unit {
            KeepUnit::Hours => count.div_ceil(365 * 24),
            KeepUnit::Days => count.div_ceil(365),
            KeepUnit::Weeks => count.div_ceil(52),
            KeepUnit::Months => count.div_ceil(12),
            KeepUnit::Years => count,
        };
        (years <= MAX_KEEP_YEARS).then_some(Self { count, unit: *unit })
    }

    /// As it is in the catalog: the number, and the number of the unit.
    pub(super) fn stored(self) -> (i64, i64) {
        let unit = UNITS.iter().position(|(unit, _)| *unit == self.unit);
        (self.count.into(), unit.unwrap_or_default() as i64)
    }

    pub(super) fn from_stored(count: i64, unit: i64) -> Option<Self> {
        let (_, name) = UNITS.get(usize::try_from(unit).ok()?)?;
        Self::new(count, name)
    }

    /// Returns the time before which rows are not kept, at this moment. `None` if that is
    /// before the first year.
    fn before(self, now: Timestamp) -> Option<Timestamp> {
        let interval = Interval::parse(&self.to_string())?;
        now.plus(interval.negated())
    }
}

impl fmt::Display for Keep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = UNITS.iter().find(|(unit, _)| *unit == self.unit);
        let name = name.map_or("", |(_, name)| name);
        let plural = if self.count == 1 { "" } else { "s" };
        write!(f, "{} {name}{plural}", self.count)
    }
}

impl Series {
    /// Returns the time before which the table has no rows, for anyone who began at `now`.
    /// They may still be stored, and are deleted later. `None` if it keeps all rows.
    pub fn cutoff(&self, now: Timestamp) -> Option<Timestamp> {
        let by_age = self.keep.and_then(|keep| keep.before(now));
        match (by_age, self.floor) {
            (Some(by_age), Some(floor)) => Some(by_age.max(floor)),
            (by_age, floor) => by_age.or(floor),
        }
    }

    /// Changes how long rows are kept, at the moment `now`. What was too old before stays
    /// away, also if rows are kept for longer from now on: some of it is deleted already, and
    /// nobody can say what.
    pub(super) fn set_keep(&mut self, keep: Option<Keep>, now: Timestamp) {
        self.floor = self.cutoff(now);
        self.keep = keep;
    }
}

/// Returns whether a row with this time is there, if the table has none from before `cutoff`.
/// The row of exactly that moment is. Every place that asks this asks here, so that a row
/// cannot be there for one of them and gone for another.
pub fn is_kept(cutoff: Timestamp, time: &Value) -> bool {
    !matches!(time, Value::Instant(time) if *time < cutoff)
}

/// Checks a new row of a time series, which has the values as they are stored. `now` is when
/// its transaction began.
pub(super) fn check_row(table: &Table, row: &[Value], now: Timestamp) -> Result<()> {
    let Some(series) = &table.series else {
        return Ok(());
    };
    if let (Some(cutoff), Some(Value::Instant(time))) = (series.cutoff(now), row.get(series.time))
        && !is_kept(cutoff, &Value::Instant(*time))
    {
        let name = &table.name;
        // By the age if that is the reason, as it is what the user wrote.
        let by_age = series
            .keep
            .filter(|keep| keep.before(now).is_some_and(|before| *time < before));
        return Err(Error::RowTooOld(match by_age {
            Some(keep) => format!("this row is older than the {keep} that {name} keeps"),
            None => format!(
                "this row is from before {cutoff}+00, and {name} has no rows from before then any more"
            ),
        }));
    }
    for (column, value) in table.columns.iter().zip(row) {
        if let Value::Text(text) = value
            && text.len() > MAX_TEXT
            && text.chars().count() > MAX_TEXT
        {
            return Err(Error::TextTooLong {
                column: column.name.clone(),
                max: MAX_TEXT as u32,
            });
        }
    }
    Ok(())
}

/// Fails for a time series, whose rows never change.
pub(crate) fn refuse_update(table: &Table) -> Result<()> {
    match table.series {
        Some(_) => Err(Error::Unsupported(format!(
            "{} is a time series, and its rows cannot be changed",
            table.name
        ))),
        None => Ok(()),
    }
}

/// Fails for a time series, whose rows are only deleted when they are old.
pub(crate) fn refuse_delete(table: &Table) -> Result<()> {
    match table.series {
        Some(_) => Err(Error::Unsupported(format!(
            "{} is a time series, and its rows are only deleted by their age",
            table.name
        ))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relational::UnknownFields;

    fn at(text: &str) -> Timestamp {
        Timestamp::parse(text).unwrap()
    }

    fn series(keep: Option<Keep>, floor: Option<Timestamp>) -> Series {
        Series {
            blocks: 101,
            columns: Vec::new(),
            time: 0,
            keep,
            floor,
            unknown: UnknownFields::default(),
        }
    }

    #[test]
    fn keep_is_from_one_hour_to_a_thousand_years() {
        for (count, unit, shown) in [
            (1, "HOUR", "1 hour"),
            (1, "hours", "1 hour"),
            (36, "Hour", "36 hours"),
            (30, "DAYS", "30 days"),
            (1, "week", "1 week"),
            (18, "months", "18 months"),
            (1000, "YEARS", "1000 years"),
            (12_000, "months", "12000 months"),
        ] {
            let keep = Keep::new(count, unit).unwrap();
            assert_eq!(keep.to_string(), shown);
            let (count, unit) = keep.stored();
            assert_eq!(Keep::from_stored(count, unit), Some(keep));
        }
        for (count, unit) in [
            (0, "days"),
            (-1, "days"),
            (1, "minute"),
            (1, "second"),
            (1, ""),
            (1, "s"),
            (1, "dayss"),
            (1001, "years"),
            (12_001, "months"),
            (i64::MAX, "hours"),
        ] {
            assert_eq!(Keep::new(count, unit), None, "{count} {unit}");
        }
        assert_eq!(Keep::from_stored(1, 5), None);
        assert_eq!(Keep::from_stored(1, -1), None);
        assert_eq!(Keep::from_stored(0, 0), None);
    }

    /// The first time that is kept is the same moment that many units ago, by the calendar.
    #[test]
    fn rows_are_kept_from_the_same_moment_that_long_ago() {
        let now = at("2026-03-31 10:30:00");
        for (count, unit, first) in [
            (1, "hour", "2026-03-31 09:30:00"),
            (36, "hours", "2026-03-29 22:30:00"),
            (30, "days", "2026-03-01 10:30:00"),
            (2, "weeks", "2026-03-17 10:30:00"),
            // February has no day 31.
            (1, "month", "2026-02-28 10:30:00"),
            (13, "months", "2025-02-28 10:30:00"),
            (2, "years", "2024-03-31 10:30:00"),
            (1000, "years", "1026-03-31 10:30:00"),
        ] {
            let series = series(Keep::new(count, unit), None);
            assert_eq!(series.cutoff(now), Some(at(first)), "{count} {unit}");
        }
        // Before the first year there is no time, so everything is kept.
        let early = at("0500-01-01 00:00:00");
        assert_eq!(series(Keep::new(1000, "years"), None).cutoff(early), None);
        assert_eq!(series(None, None).cutoff(now), None);
    }

    /// The moment of the limit itself is kept, and the one before is not. The tests with a
    /// clock stay away from this edge, so it is asked here.
    #[test]
    fn a_row_of_the_limit_itself_is_kept() {
        let limit = at("2026-03-01 10:30:00");
        let before = Timestamp::new(limit.micros() - 1).unwrap();
        let after = Timestamp::new(limit.micros() + 1).unwrap();
        assert!(is_kept(limit, &Value::Instant(limit)));
        assert!(is_kept(limit, &Value::Instant(after)));
        assert!(!is_kept(limit, &Value::Instant(before)));
        // A time is never NULL, and what is no time is not left out here.
        assert!(is_kept(limit, &Value::Null));
    }

    /// What was too old once never comes back.
    #[test]
    fn a_change_of_keep_does_not_bring_rows_back() {
        let now = at("2026-03-31 10:30:00");
        let later = at("2026-04-02 10:30:00");
        let mut series = series(Keep::new(30, "days"), None);
        series.set_keep(Keep::new(90, "days"), now);
        assert_eq!(series.floor, Some(at("2026-03-01 10:30:00")));
        // The age says an earlier time for a long while, and the later of the two counts.
        assert_eq!(series.cutoff(later), Some(at("2026-03-01 10:30:00")));
        assert_eq!(
            series.cutoff(at("2026-07-01 10:30:00")),
            Some(at("2026-04-02 10:30:00"))
        );
        // Shorter: the age counts at once.
        series.set_keep(Keep::new(1, "day"), later);
        assert_eq!(series.floor, Some(at("2026-03-01 10:30:00")));
        assert_eq!(series.cutoff(later), Some(at("2026-04-01 10:30:00")));
        // Forever: from the last moment that was too old.
        series.set_keep(None, later);
        assert_eq!(series.floor, Some(at("2026-04-01 10:30:00")));
        assert_eq!(series.cutoff(at("2030-01-01 00:00:00")), series.floor);
        // And a table that kept everything has nothing that is too old.
        let mut all = self::series(None, None);
        all.set_keep(Keep::new(1, "hour"), now);
        assert_eq!(all.floor, None);
    }
}
