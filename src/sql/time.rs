//! Calculating with times: `time + interval '1 day'`, `date_trunc` and `time_bucket`.
//!
//! There is no type for a length of time. So it is not an argument like others, but a
//! part of the function, and must be written in the statement:
//!
//! ```sql
//! now() - interval '1 day'      time + '90 minutes'::interval      interval '1' hour + time
//! date_trunc('hour', time)
//! time_bucket('15 minutes', time)     time_bucket(interval '1 day', time)
//! ```
//!
//! All of them work for `TIMESTAMP`, `TIMESTAMPTZ` and `DATE`. A date becomes a timestamp,
//! as it does in PostgreSQL. All times are UTC, so a day is always 24 hours.

use sqlparser::ast::{self, Expr};

use crate::{
    Error, Result,
    relational::{Interval, Timestamp, Unit, Value},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TimeFunction {
    /// The time and this interval.
    Shift(Interval),
    /// `date_trunc`: the start of the unit that the time is in.
    Truncate(Unit),
    /// `time_bucket`: the start of the bucket of this width that the time is in. It is
    /// always a width, see [`Interval::is_width`].
    Bucket(Interval),
}

const OUT_OF_RANGE: Error = Error::Calculation("the time is not in the years from 1 to 9999");

impl TimeFunction {
    /// Returns NULL for NULL, and for what is not a time, which binding does not allow.
    pub fn apply(self, value: &Value) -> Result<Value> {
        let apply = |time: Timestamp| {
            let result = match self {
                TimeFunction::Shift(interval) => time.plus(interval),
                TimeFunction::Truncate(unit) => time.truncated(unit),
                TimeFunction::Bucket(width) => time.bucket(width),
            };
            result.ok_or(OUT_OF_RANGE)
        };
        Ok(match value {
            Value::Timestamp(time) => Value::Timestamp(apply(*time)?),
            Value::Instant(time) => Value::Instant(apply(*time)?),
            Value::Date(date) => Value::Timestamp(apply(date.start())?),
            _ => Value::Null,
        })
    }

    /// Returns the first time after `time` for which this gives another result than for
    /// `time`, if it is one that cuts time into pieces. `None` if there is no such time in
    /// the years that a time can have.
    pub fn next_edge(self, time: Timestamp) -> Option<Timestamp> {
        match self {
            TimeFunction::Shift(_) => None,
            TimeFunction::Truncate(unit) => time.truncated(unit)?.plus(unit.length()),
            TimeFunction::Bucket(width) => time.bucket(width)?.plus(width),
        }
    }

    /// How an error calls it.
    pub fn name(self) -> &'static str {
        match self {
            TimeFunction::Shift(_) => "an interval",
            TimeFunction::Truncate(_) => "date_trunc",
            TimeFunction::Bucket(_) => "time_bucket",
        }
    }
}

/// Returns the interval that this is, or `None` if it is something else:
/// `interval '1 day'`, `interval '1' day` or `'1 day'::interval`.
pub fn interval(expr: &Expr) -> Result<Option<Interval>> {
    let text = |expr: &Expr| match expr {
        Expr::Value(ast::ValueWithSpan {
            value: ast::Value::SingleQuotedString(text),
            ..
        }) => Ok(text.clone()),
        _ => Err(Error::Unsupported(
            "an interval that is not a text in quotes".into(),
        )),
    };
    let text = match expr {
        Expr::Nested(inner) => return interval(inner),
        Expr::Interval(ast::Interval {
            value,
            leading_field,
            leading_precision: None,
            last_field: None,
            fractional_seconds_precision: None,
        }) => match leading_field {
            // `interval '1' day`.
            Some(unit) => format!("{} {unit}", text(value)?),
            None => text(value)?,
        },
        Expr::Interval(_) => {
            return Err(Error::Unsupported(
                "an interval with a precision or with TO".into(),
            ));
        }
        Expr::Cast {
            kind: ast::CastKind::Cast | ast::CastKind::DoubleColon,
            expr,
            data_type:
                ast::DataType::Interval {
                    fields: None,
                    precision: None,
                },
            format: None,
        } => text(expr)?,
        _ => return Ok(None),
    };
    parse_interval(&text).map(Some)
}

/// The width of `time_bucket`, which can also be only a text.
pub fn width(expr: &Expr) -> Result<Interval> {
    let width = match (interval(expr)?, expr) {
        (Some(width), _) => width,
        (
            None,
            Expr::Value(ast::ValueWithSpan {
                value: ast::Value::SingleQuotedString(text),
                ..
            }),
        ) => parse_interval(text)?,
        _ => {
            let reason = "the width of time_bucket must be written in the statement, such as \
                          '1 hour'";
            return Err(Error::Unsupported(reason.into()));
        }
    };
    if !width.is_width() {
        let reason = "the width of time_bucket must be more than nothing, and either months \
                      or days and less";
        return Err(Error::InvalidQuery(reason.into()));
    }
    Ok(width)
}

/// The unit of `date_trunc`.
pub fn unit(expr: &Expr) -> Result<Unit> {
    let Expr::Value(ast::ValueWithSpan {
        value: ast::Value::SingleQuotedString(name),
        ..
    }) = expr
    else {
        let reason = "the unit of date_trunc must be written in the statement, such as 'hour'";
        return Err(Error::Unsupported(reason.into()));
    };
    Unit::parse(name).ok_or_else(|| {
        Error::InvalidQuery(format!(
            "date_trunc does not know the unit {name}. It knows microseconds, milliseconds, \
             second, minute, hour, day, week, month, quarter and year"
        ))
    })
}

fn parse_interval(text: &str) -> Result<Interval> {
    Interval::parse(text).ok_or_else(|| {
        Error::InvalidQuery(format!(
            "{text} is not an interval. Write a number and a unit, such as 1 day, 90 minutes \
             or 3 months"
        ))
    })
}
