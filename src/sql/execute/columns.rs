//! Adds the rows of a block of a time series to groups as whole columns, and not one row after
//! the other. The result is the same to the last bit: values are added in the order of the
//! rows. See `docs/internals/05-timeseries.md`.
//!
//! It is for one shape of query, see `Grouping::array_shape`, and for a condition that is only
//! about the time and the series. Everything else reads rows.

use std::{borrow::Cow, cmp::Ordering, collections::HashMap, ops::Bound};

use super::Target;
use crate::{
    Result,
    btree::Reader,
    relational::{
        Table, Type, Value,
        blocks::{self, BlockRows, Seal},
    },
    series::Values,
    sql::{
        group::{Array, ArrayKey, ArrayShape, NO_GROUP, Numbers},
        plan::{BlockLimits, ColumnLimit},
    },
};

/// What is asked of each block.
pub struct Columnar<'p> {
    pub shape: &'p ArrayShape,
    pub limits: &'p BlockLimits,
    /// What the condition says about other columns than the time and the series.
    pub others: &'p [(usize, ColumnLimit)],
    /// Only rows with a time from the first to the second match, in microseconds.
    pub times: (i64, i64),
}

/// The numbers of a column, with one for each row.
enum ByRow<'b> {
    Integers(Cow<'b, [i64]>),
    Reals(Cow<'b, [f64]>),
}

/// Adds the rows that match of a block, which is a seal and its number there, to `output`.
/// Returns `false` if nothing was added, because this block needs to be read as rows.
pub async fn add_block(
    reader: &impl Reader,
    table: &Table,
    (seal, number): (&Seal, usize),
    columnar: &Columnar<'_>,
    row: &mut [Value],
    output: &mut impl Target,
) -> Result<bool> {
    let Columnar {
        shape,
        limits,
        others,
        times: (least, greatest),
    } = *columnar;
    let (Some(series), Some(block)) = (&table.series, seal.blocks.get(number)) else {
        return Ok(false);
    };
    let (Value::Instant(first), Value::Instant(last)) = &block.time else {
        return Ok(false);
    };
    // The times that a row of this block can have, if it matches.
    let (block_first, block_last) = (first.micros(), last.micros());
    let (first, last) = (block_first.max(least), block_last.min(greatest));
    if first > last {
        return Ok(true);
    }
    let time = series.time;
    let series_column = series.columns.first().copied();
    let by_series = shape.keys.contains(&ArrayKey::Series);
    let by_time = shape.keys.contains(&ArrayKey::Time);
    // A column that is not needed is not read: mostly, all times of a block match.
    let check_series = limits.has_series() && !limits.has_all_series(block);
    let check_time = first != block_first || last != block_last;
    let mut needed = vec![false; table.columns.len()];
    for column in shape.columns.iter().flatten() {
        needed[*column] = true;
    }
    for (column, _) in others {
        needed[*column] = true;
    }
    needed[time] |= by_time || check_time;
    if let Some(column) = series_column {
        needed[column] |= by_series || check_series;
    }
    // A column that was added after the seal has its default, which rows know how to read.
    let is_missing = |(column, needed): (usize, &bool)| *needed && column >= seal.columns;
    if needed.iter().enumerate().any(is_missing) {
        return Ok(false);
    }
    // The times of the block in parts, with the last time of each. All times of a part are
    // in the same group.
    let time_value = |micros: i64| blocks::from_integer(&table.columns[time], micros);
    let ends = match by_time {
        true => {
            let edge = |micros: i64| output.next_edge(micros);
            let mut keys = |micros: i64| {
                row[time] = time_value(micros);
                output.keys_of(row)
            };
            // A part takes about as long as a few rows. With many groups in a block, rows
            // are not slower.
            match parts(first, last, block.rows / 4 + 64, &mut keys, &edge) {
                Ok(Some(ends)) => ends,
                // Or the keys cannot be calculated for a time, which a row may have or not.
                _ => return Ok(false),
            }
        }
        false => vec![i64::MAX],
    };
    let rows = blocks::read_block(reader, table, seal, number, &needed).await?;
    let count = rows.rows();
    let times = match needed[time] {
        true => match integers(&rows, time) {
            Some(times) => times,
            None => return Ok(false),
        },
        false => &[],
    };
    // Where each series begins. Without one, all rows are one.
    let series_values = series_column.filter(|column| needed[*column]);
    let runs = match series_values.map(|column| runs(&rows, column)) {
        Some(Some(runs)) => runs,
        Some(None) => return Ok(false),
        None => vec![0],
    };
    let run_end = |run: usize| runs.get(run + 1).copied().unwrap_or(count);

    // Which rows match.
    let mut of_rows = vec![0_u32; count];
    if check_time {
        for (of_row, time) in of_rows.iter_mut().zip(times) {
            if *time < first || *time > last {
                *of_row = NO_GROUP;
            }
        }
    }
    if let (true, Some(column)) = (check_series, series_values) {
        for (run, start) in runs.iter().enumerate() {
            let Some(value) = rows.value(column, *start) else {
                return Ok(false);
            };
            if !limits.is_series(&value) {
                of_rows[*start..run_end(run)].fill(NO_GROUP);
            }
        }
    }
    for (column, limit) in others {
        let Some(values) = rows.column(*column) else {
            return Ok(false);
        };
        // Numbers are compared as they are, which is several times faster.
        let reals = limit.bounds(|value| match value {
            Value::Real(real) => Some(*real),
            _ => None,
        });
        let integers = limit.bounds(|value| match value {
            Value::Integer(integer) => Some(*integer),
            _ => None,
        });
        let is_integer = matches!(
            table.columns[*column].column_type,
            Type::Integer | Type::Int32 | Type::Int16
        );
        let is_right = match (&values.values, reals, integers) {
            (Values::Reals(numbers), Some(bounds), _) => keep(&mut of_rows, &values.nulls, |at| {
                let number = *numbers.get(at)?;
                Some(is_within(&bounds, |bound| compare_reals(number, *bound)))
            }),
            (Values::Integers(numbers), _, Some(bounds)) if is_integer => {
                keep(&mut of_rows, &values.nulls, |at| {
                    let number = *numbers.get(at)?;
                    Some(is_within(&bounds, |bound| number.cmp(bound)))
                })
            }
            _ => keep(&mut of_rows, &values.nulls, |at| {
                Some(limit.has(&rows.value(*column, at)?))
            }),
        };
        if !is_right {
            return Ok(false);
        }
    }

    // Which group each of them is in.
    let mut numbers = Vec::new();
    if shape.keys.is_empty() {
        numbers.push(output.group_of(row)?);
    } else {
        let mut by_number = HashMap::new();
        let mut of_parts = vec![NO_GROUP; ends.len()];
        for (run, start) in runs.iter().enumerate() {
            of_parts.fill(NO_GROUP);
            let mut part = 0;
            for position in *start..run_end(run) {
                if of_rows[position] == NO_GROUP {
                    continue;
                }
                if by_time {
                    let time = times[position];
                    if time < first || time > last {
                        return Ok(false); // The seal is wrong about its block.
                    }
                    if time > ends[part] || part > 0 && time <= ends[part - 1] {
                        part = ends.partition_point(|end| *end < time);
                    }
                }
                if of_parts[part] == NO_GROUP {
                    if by_time {
                        row[time] = time_value(times[position]);
                    }
                    if let (true, Some(column)) = (by_series, series_values) {
                        let Some(value) = rows.value(column, *start) else {
                            return Ok(false);
                        };
                        row[column] = value;
                    }
                    let number = output.group_of(row)?;
                    // Two parts can be in the same group.
                    of_parts[part] = *by_number.entry(number).or_insert_with(|| {
                        numbers.push(number);
                        numbers.len() as u32 - 1
                    });
                }
                of_rows[position] = of_parts[part];
            }
        }
    }

    // The columns of the aggregates.
    let mut by_row: Vec<Option<ByRow<'_>>> = table.columns.iter().map(|_| None).collect();
    for column in shape.columns.iter().flatten() {
        if by_row[*column].is_none() {
            let Some(numbers) = numbers_by_row(&rows, *column) else {
                return Ok(false);
            };
            by_row[*column] = Some(numbers);
        }
    }
    let values = table.columns.iter();
    let values = values.map(|column| move |number: i64| blocks::from_integer(column, number));
    let values: Vec<_> = values.collect();
    let arrays = shape.columns.iter().map(|column| {
        let column = (*column)?;
        Some(Array {
            numbers: match by_row[column].as_ref()? {
                ByRow::Integers(numbers) => Numbers::Integers(numbers),
                ByRow::Reals(numbers) => Numbers::Reals(numbers),
            },
            nulls: &rows.column(column)?.nulls,
            value: &values[column],
        })
    });
    let arrays: Vec<_> = arrays.collect();
    output.add_arrays(&of_rows, &numbers, &arrays);
    #[cfg(test)]
    BLOCKS.with(|blocks| blocks.set(blocks.get() + 1));
    Ok(true)
}

#[cfg(test)]
thread_local! {
    static BLOCKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Returns how many blocks this thread has read and added as columns.
#[cfg(test)]
pub fn blocks_added() -> u64 {
    BLOCKS.with(std::cell::Cell::get)
}

/// Takes out the rows for which `matches` is not true, and those that are NULL. It gets the
/// position of the value of a row among those that are not NULL. Returns `false` if it has no
/// answer for a row, which is when the column is not as long as the block.
fn keep(of_rows: &mut [u32], nulls: &[bool], matches: impl Fn(usize) -> Option<bool>) -> bool {
    let mut at = 0;
    for (row, of_row) in of_rows.iter_mut().enumerate() {
        if nulls.get(row).copied().unwrap_or(false) {
            *of_row = NO_GROUP;
            continue;
        }
        if *of_row != NO_GROUP {
            match matches(at) {
                Some(true) => {}
                Some(false) => *of_row = NO_GROUP,
                None => return false,
            }
        }
        at += 1;
    }
    true
}

/// Returns whether a number is from the first bound to the second. `compare` compares it with
/// a bound.
fn is_within<T>((start, end): &(Bound<T>, Bound<T>), compare: impl Fn(&T) -> Ordering) -> bool {
    let after_start = match start {
        Bound::Unbounded => true,
        Bound::Included(start) => compare(start) != Ordering::Less,
        Bound::Excluded(start) => compare(start) == Ordering::Greater,
    };
    let before_end = match end {
        Bound::Unbounded => true,
        Bound::Included(end) => compare(end) != Ordering::Greater,
        Bound::Excluded(end) => compare(end) == Ordering::Less,
    };
    after_start && before_end
}

/// As two values that are reals compare: NaN equals itself, and is greater than all others.
fn compare_reals(a: f64, b: f64) -> Ordering {
    let both = Value::Real(a).compare(&Value::Real(b));
    both.unwrap_or(Ordering::Equal)
}

/// Returns a column of whole numbers of which no row is NULL.
pub(super) fn integers<'b>(rows: &'b BlockRows<'_>, column: usize) -> Option<&'b [i64]> {
    match rows.column(column)? {
        column if !column.nulls.is_empty() => None,
        column => match &column.values {
            Values::Integers(values) if values.len() == rows.rows() => Some(values),
            _ => None,
        },
    }
}

/// Returns the rows at which the value of a column is another one than in the row before,
/// with the first row. `None` if a row is NULL, which a series never is.
pub(super) fn runs(rows: &BlockRows<'_>, column: usize) -> Option<Vec<usize>> {
    fn starts<T: PartialEq>(values: &[T]) -> Vec<usize> {
        let is_start =
            |position: &usize| *position == 0 || values[*position] != values[*position - 1];
        (0..values.len()).filter(is_start).collect()
    }
    let column = rows.column(column)?;
    let starts = match &column.values {
        Values::Integers(values) if values.len() == rows.rows() => starts(values),
        Values::Bytes(values) if values.len() == rows.rows() => starts(values),
        _ => return None,
    };
    column.nulls.is_empty().then_some(starts)
}

/// Returns the numbers of a column with one for each row. A row that is NULL gets 0.
fn numbers_by_row<'b>(rows: &'b BlockRows<'_>, column: usize) -> Option<ByRow<'b>> {
    fn spread<'b, T: Copy + Default>(
        values: &'b [T],
        nulls: &[bool],
        rows: usize,
    ) -> Option<Cow<'b, [T]>> {
        if nulls.is_empty() {
            return (values.len() == rows).then_some(Cow::Borrowed(values));
        }
        let mut values = values.iter();
        let mut all = Vec::with_capacity(rows);
        for is_null in nulls {
            all.push(match is_null {
                true => T::default(),
                false => *values.next()?,
            });
        }
        (all.len() == rows).then_some(Cow::Owned(all))
    }
    let count = rows.rows();
    let column = rows.column(column)?;
    Some(match &column.values {
        Values::Integers(values) => ByRow::Integers(spread(values, &column.nulls, count)?),
        Values::Reals(values) => ByRow::Reals(spread(values, &column.nulls, count)?),
        _ => return None,
    })
}

/// Cuts the times from `first` to `last` into parts of which all times have the same keys, and
/// returns the last time of each, in order. `keys` never gets less for a later time, so the
/// times with the same keys are one after the other.
///
/// `edge` is a guess of where the part of a time ends: the first time after it with other
/// keys. A right guess costs two calls of `keys`, and a wrong one is searched for, which costs
/// one for each bit of the time. Returns `None` if all that takes more than `budget` steps.
fn parts(
    first: i64,
    last: i64,
    mut budget: usize,
    keys: &mut impl FnMut(i64) -> Result<Vec<u8>>,
    edge: &impl Fn(i64) -> Option<i64>,
) -> Result<Option<Vec<i64>>> {
    let mut ends = Vec::new();
    let of_last = keys(last)?;
    let (mut start, mut of_start) = (first, keys(first)?);
    while of_start != of_last {
        if budget == 0 {
            return Ok(None);
        }
        budget -= 1;
        // The first time of the next part, and its keys.
        let mut next = None;
        if let Some(guess) = edge(start).filter(|guess| *guess > start && *guess <= last)
            && keys(guess - 1)? == of_start
        {
            let of_guess = keys(guess)?;
            if of_guess != of_start {
                next = Some((guess, of_guess));
            }
        }
        let (next, of_next) = match next {
            Some(next) => next,
            None => {
                // `same` has the keys of the start, and `other` has not.
                let (mut same, mut other) = (start, last);
                while other - same > 1 {
                    if budget == 0 {
                        return Ok(None);
                    }
                    budget -= 1;
                    let middle = same + (other - same) / 2;
                    match keys(middle)? == of_start {
                        true => same = middle,
                        false => other = middle,
                    }
                }
                (other, keys(other)?)
            }
        };
        ends.push(next - 1);
        (start, of_start) = (next, of_next);
    }
    ends.push(last);
    Ok(Some(ends))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Groups of 10.
    fn keys(time: i64) -> Result<Vec<u8>> {
        Ok(time.div_euclid(10).to_be_bytes().to_vec())
    }

    fn ends_of(first: i64, last: i64) -> Vec<i64> {
        let ends = (first.div_euclid(10)..last.div_euclid(10)).map(|group| group * 10 + 9);
        ends.chain([last]).collect()
    }

    #[test]
    fn times_are_cut_where_the_keys_change() {
        let right = |time: i64| Some(time.div_euclid(10) * 10 + 10);
        let none = |_: i64| None;
        // Wrong in every way: too early, too late, not after the time, and past the end.
        let wrong =
            |time: i64| Some([time + 1, time + 13, time, time - 5, i64::MAX][time as usize % 5]);
        for (first, last) in [
            (-25, 1017),
            (30, 39),
            (7, 7),
            (39, 40),
            (0, 9),
            (9, 10),
            (-1, 0),
        ] {
            let expected = ends_of(first, last);
            for guess in [&right as &dyn Fn(i64) -> Option<i64>, &none, &wrong] {
                let edge = |time: i64| guess(time);
                let found = parts(first, last, 100_000, &mut keys, &edge);
                assert_eq!(found.unwrap(), Some(expected.clone()), "{first} to {last}");
            }
        }
    }

    #[test]
    fn a_right_guess_takes_few_steps() {
        let right = |time: i64| Some(time.div_euclid(10) * 10 + 10);
        let none = |_: i64| None;
        // 104 parts, in a range of a thousand million.
        let (first, last) = (500_000_000, 500_001_037);
        let mut asked = 0;
        let mut counted = |time: i64| {
            asked += 1;
            keys(time)
        };
        let found = parts(first, last, 104, &mut counted, &right).unwrap();
        assert_eq!(found, Some(ends_of(first, last)));
        assert!(asked <= 2 + 2 * 104, "{asked}");
        // One step too few. And without a guess, each part is searched for.
        assert_eq!(parts(first, last, 102, &mut keys, &right).unwrap(), None);
        assert_eq!(parts(first, last, 104, &mut keys, &none).unwrap(), None);
        // One group needs no step at all.
        assert_eq!(parts(30, 39, 0, &mut keys, &none).unwrap(), Some(vec![39]));
        assert_eq!(parts(39, 40, 0, &mut keys, &right).unwrap(), None);
    }
}
