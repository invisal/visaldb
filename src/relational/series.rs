//! The rules of a table that is a time series. See `docs/timeseries/plan.md`.
//!
//! Its rows are only added. Old rows are stored by column, and each type of column needs an
//! encoding in `crate::series`. So the types are few, and what is refused here can be allowed
//! later, but not the other way round.

use super::{Column, DefaultValue, Numbering, Size, Table, Type, Value};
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

/// Checks a new row of a time series, which has the values as they are stored.
pub(super) fn check_row(table: &Table, row: &[Value]) -> Result<()> {
    if table.series.is_none() {
        return Ok(());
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
