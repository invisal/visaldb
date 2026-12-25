//! Goes from one group of rows to the next, instead of reading every row.
//!
//! Rows with the same values in the first columns of an index, or of the primary key, are next
//! to each other. So the first one tells what is in the group, and after that the next group can
//! be looked up. How many rows are in between is known from the tree, which counts them.

use std::{cmp::Ordering, ops::Bound};

use super::{Columns, RowCursor, key_range};
use crate::{
    Result,
    btree::{Finder, KeyRange, Order, Reader},
    interrupt,
    relational::{
        Index, Table, Value,
        key::{encode_ordered, prefix_range, skip_value, split_key},
    },
    rows_read::Count,
};

/// The groups in a range of a table or an index.
pub struct GroupCursor<'r, R> {
    reader: &'r R,
    table: &'r Table,
    index: Option<&'r Index>,
    /// So many of the first columns are the same in a group.
    count: usize,
    order: Order,
    /// The keys that are left.
    rest: KeyRange,
    /// The keys of the current group.
    group: KeyRange,
    /// The part of the key that all rows of the group have.
    prefix: Vec<u8>,
}

impl<'r, R: Reader> GroupCursor<'r, R> {
    /// The range is as for `rows::scan`.
    pub fn new(
        reader: &'r R,
        table: &'r Table,
        index: Option<&'r Index>,
        (start, end): (Bound<&[Value]>, Bound<&[Value]>),
        order: Order,
        count: usize,
    ) -> Result<Self> {
        let rest = key_range(table, index, start, end)?;
        Ok(Self {
            reader,
            table,
            index,
            count,
            order,
            group: rest.clone(),
            rest,
            prefix: Vec::new(),
        })
    }

    /// Goes to the next group, and reads its first row into `row`. Returns false if there is
    /// none. `columns` must all be in the key.
    pub async fn next(&mut self, columns: &Columns, row: &mut [Value]) -> Result<bool> {
        interrupt::check()?;
        if is_empty(&self.rest) {
            return Ok(false);
        }
        let mut cursor = self.reader.scan(self.rest.clone(), self.order).await?;
        let Some(entry) = cursor.next().await? else {
            return Ok(false);
        };
        Count::default().one();
        let key = entry.key();
        columns.decode(self.table, key, &[], row, &mut |_| Ok(true))?;
        let (_, mut others) = split_key(key)?;
        for _ in 0..self.count {
            skip_value(&mut others)?;
        }
        self.prefix = key[..key.len() - others.len()].to_vec();
        let (start, end) = prefix_range(self.prefix.clone());
        self.group = match self.order {
            Order::Ascending => {
                let group = (
                    Bound::Included(key.to_vec()),
                    smaller_end(end.clone(), &self.rest.1),
                );
                self.rest.0 = match end {
                    Bound::Excluded(next) => Bound::Included(next),
                    // Nothing comes after it, so this leaves nothing.
                    _ => {
                        self.rest.1 = Bound::Excluded(self.prefix.clone());
                        Bound::Included(self.prefix.clone())
                    }
                };
                group
            }
            Order::Descending => {
                let group = (
                    larger_start(start, &self.rest.0),
                    Bound::Included(key.to_vec()),
                );
                self.rest.1 = Bound::Excluded(self.prefix.clone());
                group
            }
        };
        Ok(true)
    }

    /// Returns how many rows the group has, without reading them.
    pub async fn rows(&self) -> Result<usize> {
        let scan = self.reader.scan(self.group.clone(), Order::Ascending);
        scan.await?.skip(usize::MAX).await
    }

    /// Reads the row of the group with the smallest or the largest value in the column after
    /// those that are the same, which has this order. Returns false if all are NULL.
    pub async fn extreme(
        &self,
        is_max: bool,
        order: Order,
        columns: &Columns,
        row: &mut [Value],
    ) -> Result<bool> {
        // NULL is the smallest value, but is neither MIN nor MAX.
        let mut null = self.prefix.clone();
        encode_ordered(&mut null, &Value::Null, order);
        let (nulls_start, nulls_end) = prefix_range(null);
        let (start, end) = self.group.clone();
        let range = match order {
            Order::Ascending => {
                let after = match nulls_end {
                    Bound::Excluded(key) => Bound::Included(key),
                    other => other,
                };
                (larger_start(after, &start), end)
            }
            Order::Descending => {
                let before = match nulls_start {
                    Bound::Included(key) => Bound::Excluded(key),
                    other => other,
                };
                (start, smaller_end(before, &end))
            }
        };
        if is_empty(&range) {
            return Ok(false);
        }
        let from = match is_max == (order == Order::Ascending) {
            true => Order::Descending,
            false => Order::Ascending,
        };
        let mut cursor = self.reader.scan(range, from).await?;
        let Some(entry) = cursor.next().await? else {
            return Ok(false);
        };
        Count::default().one();
        columns.decode(self.table, entry.key(), &[], row, &mut |_| Ok(true))
    }

    /// Returns a cursor for all rows after the current group.
    pub async fn into_rest(self) -> Result<RowCursor<'r, R>> {
        Ok(RowCursor {
            cursor: self.reader.scan(self.rest, self.order).await?,
            reader: self.reader,
            table: self.table,
            index: self.index,
            finder: Finder::default(),
            count: Count::default(),
        })
    }
}

fn key(bound: &Bound<Vec<u8>>) -> Option<&Vec<u8>> {
    match bound {
        Bound::Included(key) | Bound::Excluded(key) => Some(key),
        Bound::Unbounded => None,
    }
}

/// Returns whether no key can be in the range.
fn is_empty((start, end): &KeyRange) -> bool {
    match (key(start), key(end)) {
        (Some(first), Some(last)) => match first.cmp(last) {
            Ordering::Less => false,
            Ordering::Equal => !matches!((start, end), (Bound::Included(_), Bound::Included(_))),
            Ordering::Greater => true,
        },
        _ => false,
    }
}

/// Returns the end that lets less through.
fn smaller_end(one: Bound<Vec<u8>>, other: &Bound<Vec<u8>>) -> Bound<Vec<u8>> {
    match (key(&one), key(other)) {
        (_, None) => one,
        (None, _) => other.clone(),
        (Some(first), Some(second)) => match first.cmp(second) {
            Ordering::Less => one,
            Ordering::Equal if matches!(one, Bound::Excluded(_)) => one,
            _ => other.clone(),
        },
    }
}

/// Returns the start that lets less through.
fn larger_start(one: Bound<Vec<u8>>, other: &Bound<Vec<u8>>) -> Bound<Vec<u8>> {
    match (key(&one), key(other)) {
        (_, None) => one,
        (None, _) => other.clone(),
        (Some(first), Some(second)) => match first.cmp(second) {
            Ordering::Greater => one,
            Ordering::Equal if matches!(one, Bound::Excluded(_)) => one,
            _ => other.clone(),
        },
    }
}
