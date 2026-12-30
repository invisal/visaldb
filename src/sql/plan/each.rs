//! Plans to read an index whose first column has no condition, when the next one has.
//!
//! An index on `(team, created_at)` is sorted by team first. So the tickets of May are not next
//! to each other: each team has its own. Without a condition on the team, the index seems to be
//! of no use, and all rows of the table are read.
//!
//! But if there are few teams, it is far less work to find out which there are, by hopping
//! from one to the next as `GROUP BY team` does, and then to read the range of May for each of
//! them. This is what `team IN (all teams) AND created_at >= ...` would do.

use std::ops::Bound;

use super::{Access, Limits, MAX_RANGES, Needed, RANGE_COST, hops::HOP_COST, way};
use crate::{
    Result,
    btree::{Order, Reader},
    relational::{
        Value,
        rows::{self, Columns, GroupCursor},
    },
};

/// Does not look for this if everything costs less, as planning takes time too.
const MIN_COST: u64 = 200;

/// Returns the ways to read the rows that look up each value of the first column of an index,
/// or of the primary key, with what it costs to find these values. Only those that could cost
/// less than `lowest`.
pub(super) async fn ways(
    reader: &impl Reader,
    limits: &Limits<'_>,
    needed: &Needed,
    lowest: u64,
) -> Result<Vec<(u64, Access)>> {
    let table = limits.table;
    let mut found = Vec::new();
    if lowest < MIN_COST || limits.is_impossible {
        return Ok(found);
    }
    let indexes = (0..table.indexes.len()).map(Some);
    for position in std::iter::once(None).chain(indexes) {
        let index = position.map(|position| &table.indexes[position]);
        let sorted_by = match index {
            Some(index) => &index.columns,
            // The blocks of a time series are not sorted like this.
            None if table.series.is_some() => continue,
            None => &table.primary_key,
        };
        let [first, second, ..] = sorted_by[..] else {
            continue;
        };
        let is_free = |column: usize| !limits.columns[column].is_limited();
        // Only a column of the table can be read from the key as it is.
        if first >= table.columns.len() || !is_free(first) || is_free(second) {
            continue;
        }
        // A partial index that does not have all rows that match.
        if index.is_some_and(|index| !limits.has_all_rows(index, &[])) {
            continue;
        }
        let mut wanted = vec![false; table.columns.len()];
        wanted[first] = true;
        let nothing = vec![false; table.columns.len()];
        let columns = match index {
            Some(index) => Columns::of_index(table, index, &wanted, &nothing),
            None => Some(Columns::new(table, &wanted, &nothing)),
        };
        let Some(columns) = columns.filter(Columns::only_key) else {
            continue;
        };
        // No more values than this, or finding them costs more than what there is already.
        let most = (lowest / (HOP_COST + RANGE_COST)).min(MAX_RANGES as u64);
        let all = Bound::Unbounded;
        let total = rows::estimate(reader, table, index, all, all).await?;
        let same = rows::rows_per_key(reader, table, index, 1).await?;
        if total as f64 / same.max(1.0) > most as f64 {
            continue;
        }
        let Some(values) = values(reader, limits, position, &columns, first, most).await? else {
            continue;
        };
        let mut each = limits.clone();
        let hops = values.len() as u64 * HOP_COST;
        each.columns[first].values = Some(values);
        if let Some(mut access) = way(&each, needed, position) {
            access.each = 1;
            found.push((hops, access));
        }
    }
    Ok(found)
}

/// Returns the values that a column has, which is the first one of an index or of the primary
/// key, sorted. Returns `None` if there are more than `most`.
async fn values(
    reader: &impl Reader,
    limits: &Limits<'_>,
    position: Option<usize>,
    columns: &Columns,
    column: usize,
    most: u64,
) -> Result<Option<Vec<Value>>> {
    let table = limits.table;
    let index = position.map(|position| &table.indexes[position]);
    let all = (Bound::Unbounded, Bound::Unbounded);
    let mut groups = GroupCursor::new(reader, table, index, all, Order::Ascending, 1)?;
    let mut row = vec![Value::Null; table.columns.len()];
    let mut values = Vec::new();
    while groups.next(columns, &mut row).await? {
        if values.len() as u64 >= most {
            return Ok(None);
        }
        values.push(std::mem::replace(&mut row[column], Value::Null));
    }
    // The values of a limit are sorted, also where the index is not.
    if index.is_some_and(|index| index.orders.first() == Some(&Order::Descending)) {
        values.reverse();
    }
    Ok(Some(values))
}
