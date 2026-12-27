//! Finds the last row of each series of a time series, without reading all rows. See
//! `docs/internals/05-timeseries.md`.
//!
//! It is for `SELECT DISTINCT ON (device) ... ORDER BY device, time DESC`, see
//! `SelectPlan::wants_last`. All other rows of a series have an earlier time, and are never
//! in the result, so they are not given to the query at all.

use std::{
    collections::{BTreeMap, HashMap, hash_map::Entry},
    ops::Range,
};

use super::columns::{integers, runs};
use crate::{
    Result,
    btree::Reader,
    interrupt,
    relational::{
        Table, Value,
        blocks::{self, Seal},
        encode_equal,
    },
    sql::plan::BlockLimits,
};

/// The rows of some blocks: for a position in the seals and the number of a block there,
/// the positions of the rows, in order.
pub type Places = BTreeMap<(usize, usize), Vec<usize>>;

/// The greatest time of a series so far, and where the rows with it are: a position in the
/// seals, the number of a block, and rows of it.
type Last = (i64, Vec<(usize, usize, Range<usize>)>);

/// Returns the rows in blocks that have the greatest time of their series, among those with
/// a time from `least` to `greatest`, in microseconds, and a series within the limits. That is
/// more than one row of a series if they have the same time. Every other row in a block has
/// a row of its series here that is later.
///
/// `None` if a block is not as it is expected, and all rows have to be read.
pub async fn find(
    reader: &impl Reader,
    table: &Table,
    seals: &[Seal],
    limits: &BlockLimits,
    (least, greatest): (i64, i64),
) -> Result<Option<Places>> {
    let Some(series) = &table.series else {
        return Ok(None);
    };
    let Some(column) = series.columns.first().copied() else {
        return Ok(None);
    };
    let time = series.time;
    let only = |column: usize| {
        let mut needed = vec![false; table.columns.len()];
        needed[column] = true;
        needed
    };
    let (only_series, only_time) = (only(column), only(time));
    let key_of = |series: &Value| {
        let mut key = Vec::new();
        encode_equal(&mut key, series);
        key
    };
    let mut last: HashMap<Vec<u8>, Last> = HashMap::new();
    // The newest first: mostly, they have the last rows, and the others are not read then.
    for (position, seal) in seals.iter().enumerate().rev() {
        if column >= seal.columns || time >= seal.columns {
            return Ok(None);
        }
        for (number, block) in seal.blocks.iter().enumerate().rev() {
            interrupt::check()?;
            let (Value::Instant(first), Value::Instant(end)) = &block.time else {
                return Ok(None);
            };
            if !limits.can_have(block) || first.micros() > greatest || end.micros() < least {
                continue;
            }
            // No row of this block that matches is later.
            let latest = end.micros().min(greatest);
            // The rows of each series that is asked for.
            let mut of_series = Vec::new();
            match &block.series {
                // What a block of one series belongs to is known without reading it.
                Some((from, to)) if from == to => {
                    if limits.is_series(from) {
                        of_series.push((key_of(from), 0..block.rows));
                    }
                }
                _ => {
                    let rows = blocks::read_block(reader, table, seal, number, &only_series);
                    let rows = rows.await?;
                    let Some(starts) = runs(&rows, column) else {
                        return Ok(None);
                    };
                    for (run, start) in starts.iter().enumerate() {
                        let end = starts.get(run + 1).copied().unwrap_or(rows.rows());
                        let Some(value) = rows.value(column, *start) else {
                            return Ok(None);
                        };
                        if limits.is_series(&value) {
                            of_series.push((key_of(&value), *start..end));
                        }
                    }
                }
            }
            // A series that has a later row than any of this block needs nothing of it.
            of_series.retain(|(key, _)| last.get(key).is_none_or(|(time, _)| *time <= latest));
            if of_series.is_empty() {
                continue;
            }
            let rows = blocks::read_block(reader, table, seal, number, &only_time).await?;
            let Some(times) = integers(&rows, time) else {
                return Ok(None);
            };
            for (key, range) in of_series {
                // The times of a series are in order.
                let Some(times_of) = times.get(range.clone()) else {
                    return Ok(None);
                };
                let end = times_of.partition_point(|time| *time <= greatest);
                let Some(found) = end.checked_sub(1).map(|at| times_of[at]) else {
                    continue;
                };
                if found < least {
                    continue;
                }
                let start = times_of[..end].partition_point(|time| *time < found);
                let place = (position, number, range.start + start..range.start + end);
                match last.entry(key) {
                    Entry::Vacant(entry) => {
                        entry.insert((found, vec![place]));
                    }
                    Entry::Occupied(mut entry) => {
                        let (time, places) = entry.get_mut();
                        if found > *time {
                            *time = found;
                            places.clear();
                        }
                        if found == *time {
                            places.push(place);
                        }
                    }
                }
            }
        }
    }
    let mut places = Places::new();
    for (position, number, rows) in last.into_values().flat_map(|(_, places)| places) {
        places.entry((position, number)).or_default().extend(rows);
    }
    places.values_mut().for_each(|rows| rows.sort_unstable());
    Ok(Some(places))
}
