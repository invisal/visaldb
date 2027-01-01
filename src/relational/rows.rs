//! Reading and changing the rows of a table.
//!
//! ```text
//! [table ID][primary key columns]                   -> the other columns
//! [index ID][indexed columns][primary key columns]  -> empty
//! ```
//!
//! A full-text index has many entries for a row, see `search`.
//!
//! A row is a list with one value for each column, in table order. Functions
//! that change rows check everything first, so after an error about the row
//! itself, such as a duplicate key, the transaction is unchanged.
//!
//! They do not check foreign keys, as that is only possible at the end of a statement.

mod groups;

use std::{borrow::Cow, collections::BTreeSet, ops::Bound, time::SystemTime};

use super::{
    Column, ForeignKey, Index, Search, Size, Table, Type, Value, blocks,
    catalog::numbers_key,
    decode_row, encode_key, encode_row,
    key::{
        decode_value as decode_key_value, encode_ordered, encode_value as encode_key_value,
        skip_value, split_key,
    },
    prefix_range, queue,
    row::decode_some,
    sequence::check_missing,
    series,
};
use crate::{
    Error, Result,
    btree::{Cursor, Finder, KeyRange, MAX_KEY_SIZE, Order, Reader, WriteTxn},
    rows_read::{self, Count},
    store::PageStore,
};

pub use groups::GroupCursor;

/// Adds a row. Fails if there already is one with the same primary key, or with
/// the same values in a unique index.
///
/// If a column that gets numbers is NULL, this takes the next one. Returns the row as it
/// is stored.
pub async fn insert<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    mut row: Vec<Value>,
) -> Result<Vec<Value>> {
    set_number(txn, table, &mut row).await?;
    check_missing(table, &row)?;
    let new = encode(table, row)?;
    series::check_row(table, &new.row, txn.started().into())?;
    if table.series.is_some() {
        txn.added_to_series(&table.name);
    }
    check_unique(txn, table, &new, None).await?;
    if !txn.insert(&new.key, &new.value).await? {
        return Err(Error::DuplicateKey(table.name.clone()));
    }
    for key in new.index_keys.iter().flatten() {
        txn.put(key, &[]).await?;
    }
    for (key, value) in &new.search_entries {
        txn.put(key, value).await?;
    }
    Ok(new.row)
}

/// Stores a row again with the same key, for a table whose columns changed but whose key and
/// indexes did not. The row must have the new columns.
pub(super) async fn rewrite<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    row: Vec<Value>,
) -> Result<()> {
    let (key, value, _) = encode_record(table, row)?;
    txn.put(&key, &value).await
}

/// Returns a new row as `insert` would store it, but does not add it.
pub(crate) async fn complete<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    mut row: Vec<Value>,
) -> Result<Vec<Value>> {
    set_number(txn, table, &mut row).await?;
    check_missing(table, &row)?;
    Ok(encode_record(table, row)?.2)
}

/// Returns the row that has the same values in a unique index, or in the primary key if
/// there is no index. The new row must be from `complete`.
pub(crate) async fn find_conflict<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    table: &Table,
    index: Option<&Index>,
    row: &[Value],
) -> Result<Option<Vec<Value>>> {
    let Some(index) = index else {
        let key = key(table, row);
        return txn.read(&key, |value| decode(table, &key, value)).await;
    };
    if index_key(table, index, row)?.is_none() {
        return Ok(None);
    }
    let computed = index.computed_values(table, row)?;
    let values = index.values_of(row, &computed);
    if values.clone().any(|value| *value == Value::Null) {
        return Ok(None);
    }
    let mut cursor = txn.scan(prefix_range(index.key_of(values))).await?;
    let key = match cursor.next().await? {
        Some(entry) => row_key(table, index, entry.key())?,
        None => return Ok(None),
    };
    let found = txn.read(&key, |value| decode(table, &key, value)).await?;
    found.ok_or(NO_ROW).map(Some)
}

/// Returns the key of a row, which must be as the table stores it.
pub(crate) fn key(table: &Table, row: &[Value]) -> Vec<u8> {
    encode_key(
        table.id,
        table.primary_key.iter().map(|column| &row[*column]),
    )
}

/// If the table gives numbers to its rows, this gives one to the row, or remembers the one
/// that it has.
pub(crate) async fn set_number<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    row: &mut [Value],
) -> Result<()> {
    if table.queue.is_some() {
        return queue::set_id(txn, table, row).await;
    }
    if table.numbered_column().is_some()
        && let Some(value) = row.get_mut(table.primary_key[0])
    {
        match value {
            Value::Null => *value = Value::Integer(next_number(txn, table).await?),
            Value::Integer(number) => txn.skip_number(table.id, *number, false),
            _ => {} // This is an error below.
        }
    }
    Ok(())
}

/// Returns a number for a new row that no row ever had.
async fn next_number<S: PageStore>(txn: &mut WriteTxn<'_, S>, table: &Table) -> Result<i64> {
    if !txn.knows_numbers(table.id) {
        let mut highest = highest_number(txn, table).await?.unwrap_or(0);
        let saved = txn.get_untracked(&numbers_key(table.id)).await?;
        if let Some(saved) = saved {
            let saved = <[u8; 8]>::try_from(&saved[..]);
            let saved = saved.map_err(|_| Error::CorruptRow("damaged highest row number"))?;
            highest = highest.max(i64::from_be_bytes(saved));
        }
        txn.skip_number(table.id, highest, true);
    }
    let column = &table.columns[table.primary_key[0]];
    let number = txn.take_number(table.id);
    let number = number.filter(|number| column.column_type.fits(*number));
    number.ok_or_else(|| Error::NoNumbersLeft(column.name.clone()))
}

/// Returns the highest number in the first column of the primary key.
async fn highest_number<S: PageStore>(txn: &WriteTxn<'_, S>, table: &Table) -> Result<Option<i64>> {
    let range = prefix_range(encode_key(table.id, &[]));
    let Some(key) = txn.last_key(range).await? else {
        return Ok(None);
    };
    match decode_key_value(&mut split_key(&key)?.1)? {
        Value::Integer(number) => Ok(Some(number)),
        _ => Err(Error::CorruptKey("a row number is missing")),
    }
}

/// Must be called after rows got other numbers or were deleted. `old` and `new` are the
/// values of the first column of the primary key.
///
/// The highest row shows which numbers were used. Only if it goes away, its number has
/// to be saved.
async fn numbers_changed<'v, S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    old: impl Iterator<Item = &'v Value>,
    new: impl Iterator<Item = &'v Value>,
) -> Result<()> {
    if table.numbered_column().is_none_or(Column::is_hidden) {
        return Ok(()); // Nobody can see when a hidden number is used again.
    }
    let number = |value: &Value| match value {
        Value::Integer(number) => Some(*number),
        _ => None,
    };
    if let Some(new) = new.filter_map(number).max() {
        txn.skip_number(table.id, new, false);
    }
    if let Some(old) = old.filter_map(number).max().filter(|old| *old > 0)
        && highest_number(txn, table)
            .await?
            .is_none_or(|highest| highest < old)
    {
        let key = numbers_key(table.id);
        txn.put_highest(&key, &old.to_be_bytes()).await?;
    }
    Ok(())
}

/// Returns the row with this primary key.
pub async fn get(
    reader: &impl Reader,
    table: &Table,
    primary_key: &[Value],
) -> Result<Option<Vec<Value>>> {
    let key = full_key(table, primary_key)?;
    let found = reader
        .read(&key, |value| decode(table, &key, value))
        .await?;
    rows_read::add(found.is_some().into());
    Ok(found)
}

/// Replaces the row with this primary key. The new row can have another primary
/// key, as long as no other row has it. Returns false if there is no such row.
pub async fn update<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    primary_key: &[Value],
    row: Vec<Value>,
) -> Result<bool> {
    series::refuse_update(table)?;
    let old_key = full_key(table, primary_key)?;
    let new = encode(table, row)?;
    let Some((old_index_keys, old_search_entries)) = stored_entries(txn, table, &old_key).await?
    else {
        return Ok(false);
    };
    if new.key != old_key && txn.contains(&new.key).await? {
        return Err(Error::DuplicateKey(table.name.clone()));
    }
    check_unique(txn, table, &new, Some(&old_index_keys)).await?;

    if new.key != old_key {
        txn.delete(&old_key).await?;
    }
    txn.put(&new.key, &new.value).await?;
    for (old, new) in old_index_keys.iter().zip(&new.index_keys) {
        if old != new {
            if let Some(old) = old {
                txn.delete(old).await?;
            }
            if let Some(new) = new {
                txn.put(new, &[]).await?;
            }
        }
    }
    let (gone, added) = changed_entries(old_search_entries, &new.search_entries);
    remove(txn, gone).await?;
    for (key, value) in added {
        txn.put(key, value).await?;
    }
    if new.key != old_key {
        let new = new.row.get(table.primary_key[0]);
        numbers_changed(txn, table, primary_key.first().into_iter(), new.into_iter()).await?;
    }
    Ok(true)
}

/// Deletes the row with this primary key. Returns false if there is none.
pub async fn delete<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    primary_key: &[Value],
) -> Result<bool> {
    series::refuse_delete(table)?;
    let key = full_key(table, primary_key)?;
    let Some((index_keys, search_entries)) = stored_entries(txn, table, &key).await? else {
        return Ok(false);
    };
    txn.delete(&key).await?;
    for key in index_keys.iter().flatten() {
        txn.delete(key).await?;
    }
    for (key, _) in &search_entries {
        txn.delete(key).await?;
    }
    numbers_changed(txn, table, primary_key.first().into_iter(), [].iter()).await?;
    Ok(true)
}

/// Adds an existing row to a new index, if it belongs there.
pub(super) async fn add_to_index<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    index: &Index,
    row: &[Value],
) -> Result<()> {
    let Some(key) = index_key(table, index, row)? else {
        return Ok(());
    };
    if index.unique {
        check_unique_index(txn, table, index, row, None).await?;
    }
    txn.put(&key, &[]).await
}

/// Adds an existing row to a new full-text index.
pub(super) async fn add_to_search<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    search: &Search,
    row: &[Value],
) -> Result<()> {
    for (key, value) in search.entries(table, row)? {
        txn.put(&key, &value).await?;
    }
    Ok(())
}

/// Returns the key of each index entry of a stored row, and its entries in the full-text
/// indexes, or `None` if there is no such row.
async fn stored_entries<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    table: &Table,
    key: &[u8],
) -> Result<Option<(IndexKeys, SearchEntries)>> {
    if table.indexes.is_empty() && table.searches.is_empty() {
        // Without indexes there is no need to read the row.
        return Ok(txn.contains(key).await?.then(Default::default));
    }
    let decode = |value: &[u8]| {
        let row = decode(table, key, value)?;
        Ok((
            index_keys(table, &row)?,
            search_entries(&table.searches, table, &row)?,
        ))
    };
    txn.read(key, decode).await
}

/// Returns what to do to make the entries of a row in full-text indexes those of the row
/// that replaces it: the keys to delete, and the entries to write. Most words of a document
/// are often the same after a change, and their entries are left alone.
fn changed_entries(
    old: SearchEntries,
    new: &SearchEntries,
) -> (Vec<Vec<u8>>, impl Iterator<Item = &(Vec<u8>, Vec<u8>)>) {
    let find = |entries: &SearchEntries, key: &[u8]| {
        let found = entries.binary_search_by(|(each, _)| each.as_slice().cmp(key));
        found.ok().map(|position| entries[position].1.clone())
    };
    let added: Vec<_> = new
        .iter()
        .filter(|(key, value)| find(&old, key).as_ref() != Some(value))
        .collect();
    let gone = old.into_iter().map(|(key, _)| key);
    let gone = gone.filter(|key| find(new, key).is_none()).collect();
    (gone, added.into_iter())
}

/// Checks all unique indexes for a new row. `old_index_keys` are the entries of
/// the row it replaces, which do not count as duplicates.
async fn check_unique<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    table: &Table,
    new: &Encoded,
    old_index_keys: Option<&IndexKeys>,
) -> Result<()> {
    for (position, index) in table.indexes.iter().enumerate() {
        let old_key = old_index_keys.and_then(|keys| keys[position].as_deref());
        let new_key = new.index_keys[position].as_deref();
        if index.unique && new_key.is_some() && old_key != new_key {
            check_unique_index(txn, table, index, &new.row, old_key).await?;
        }
    }
    Ok(())
}

async fn check_unique_index<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    table: &Table,
    index: &Index,
    row: &[Value],
    old_key: Option<&[u8]>,
) -> Result<()> {
    let computed = index.computed_values(table, row)?;
    let values = index.values_of(row, &computed);
    if values.clone().any(|value| *value == Value::Null) {
        return Ok(());
    }
    let range = prefix_range(index.key_of(values));
    let mut cursor = txn.scan(range).await?;
    while let Some(entry) = cursor.next().await? {
        if Some(entry.key()) != old_key {
            return Err(Error::DuplicateValue(index.name.clone()));
        }
    }
    Ok(())
}

/// Starts reading rows in the order of the primary key, or of an index of the table.
/// The bounds are values of those columns.
///
/// A bound can have fewer values than there are columns. It then stands for all rows
/// that start with those values: in a table with the key `(year, month)`, the range
/// from including 2020 to excluding 2022 has all months of 2020 and 2021.
///
/// NULL sorts before all other values, so a range without a start has the rows with
/// NULL too.
///
/// The start is always the smaller bound, whatever the order of the columns in the index
/// is. If that is not the same for all columns of the bounds, the rows are only together if
/// the bounds just differ in their last column, so anything else is an error.
pub async fn scan<'r, R: Reader>(
    reader: &'r R,
    table: &'r Table,
    index: Option<&'r Index>,
    start: Bound<&[Value]>,
    end: Bound<&[Value]>,
    order: Order,
) -> Result<RowCursor<'r, R>> {
    let range = key_range(table, index, start, end)?;
    Ok(RowCursor {
        cursor: reader.scan(range, order).await?,
        reader,
        table,
        index,
        finder: Finder::default(),
        count: Count::default(),
    })
}

/// Returns about how many rows have the same values in the first `count` columns of the
/// primary key or an index, from looking at a few of them.
pub async fn rows_per_key(
    reader: &impl Reader,
    table: &Table,
    index: Option<&Index>,
    count: usize,
) -> Result<f64> {
    const SAMPLES: u32 = 4;

    let id = index.map_or(table.id, |index| index.id);
    let all = prefix_range(encode_key(id, &[]));
    let (mut samples, mut keys) = (0.0, 0.0);
    for sample in 0..SAMPLES {
        let part = (f64::from(sample) + 0.5) / f64::from(SAMPLES);
        let Some(key) = reader.sample(&all, part).await? else {
            continue;
        };
        let (_, mut rest) = split_key(&key)?;
        for _ in 0..count {
            skip_value(&mut rest)?;
        }
        let prefix = key[..key.len() - rest.len()].to_vec();
        let same = reader.estimate(&prefix_range(prefix)).await?;
        // A key with more rows is found more often, so each row counts as a part of it.
        samples += 1.0;
        keys += 1.0 / same.max(1) as f64;
    }
    Ok(if samples > 0.0 { samples / keys } else { 1.0 })
}

/// Reads the row with this primary key into `row`, if it exists and `matches` returns
/// true. Works like `RowCursor::for_each_match`.
pub async fn find_match(
    reader: &impl Reader,
    finder: &mut Finder,
    table: &Table,
    key: &[Value],
    columns: &Columns,
    row: &mut [Value],
    mut matches: impl FnMut(&[Value]) -> Result<bool> + Send,
) -> Result<bool> {
    let key = encode_key(table.id, key);
    let decode = |value: &[u8]| columns.decode(table, &key, value, row, &mut matches);
    let found = reader.read_near(finder, &key, decode).await?;
    rows_read::add(found.is_some().into());
    Ok(found.unwrap_or(false))
}

/// Like `find_match`, for a primary key as it is at the end of an entry of an index.
pub async fn find_match_at(
    reader: &impl Reader,
    finder: &mut Finder,
    table: &Table,
    primary_key: &[u8],
    columns: &Columns,
    row: &mut [Value],
    mut matches: impl FnMut(&[Value]) -> Result<bool> + Send,
) -> Result<bool> {
    let key = [&table.id.to_be_bytes(), primary_key].concat();
    let decode = |value: &[u8]| columns.decode(table, &key, value, row, &mut matches);
    let found = reader.read_near(finder, &key, decode).await?;
    rows_read::add(found.is_some().into());
    Ok(found.unwrap_or(false))
}

/// Returns about how many rows `scan` would find, without reading them all.
pub async fn estimate(
    reader: &impl Reader,
    table: &Table,
    index: Option<&Index>,
    start: Bound<&[Value]>,
    end: Bound<&[Value]>,
) -> Result<u64> {
    let range = key_range(table, index, start, end)?;
    let rows = reader.estimate(&range).await?;
    // The range is of the recent rows of a time series. The others are in blocks.
    match (index, &table.series) {
        (None, Some(_)) => Ok(rows + blocks::estimate(reader, table).await?),
        _ => Ok(rows),
    }
}

/// Returns the range of keys between values of the first columns of an index, or of the
/// primary key.
fn key_range<'v>(
    table: &Table,
    index: Option<&Index>,
    mut start: Bound<&'v [Value]>,
    mut end: Bound<&'v [Value]>,
) -> Result<KeyRange> {
    let id = index.map_or(table.id, |index| index.id);
    if let Some(index) = index
        && is_reversed(index, start, end)?
    {
        (start, end) = (end, start);
    }
    let (all_start, all_end) = prefix_range(encode_key(id, &[]));
    let encode = |values| partial_key(table, index, values);
    // `prefix_range` ends right after the last key with the prefix.
    let after = |values| Ok::<_, Error>(prefix_range(encode(values)?).1);
    if let (Bound::Included(first), Bound::Included(last)) = (start, end)
        && first == last
    {
        return Ok(prefix_range(encode(first)?));
    }
    let start = match start {
        Bound::Unbounded => all_start,
        Bound::Included(values) => Bound::Included(encode(values)?),
        Bound::Excluded(values) => match after(values)? {
            Bound::Excluded(key) => Bound::Included(key),
            other => other,
        },
    };
    let end = match end {
        Bound::Unbounded => all_end,
        Bound::Included(values) => after(values)?,
        Bound::Excluded(values) => Bound::Excluded(encode(values)?),
    };
    Ok((start, end))
}

/// Returns whether the keys of larger values come first.
fn is_reversed(index: &Index, start: Bound<&[Value]>, end: Bound<&[Value]>) -> Result<bool> {
    let values = |bound| match bound {
        Bound::Included(values) | Bound::Excluded(values) => values,
        Bound::Unbounded => &[][..],
    };
    let (start, end) = (values(start), values(end));
    let count = start.len().max(end.len()).min(index.orders.len());
    let Some((last, others)) = index.orders[..count].split_last() else {
        return Ok(false);
    };
    if others.iter().any(|order| order != last) {
        // Equal values can look different, such as 0.0 and -0.0.
        let first = |values: &[Value]| values.get(..others.len()).map(|all| encode_key(0, all));
        if first(start).is_none() || first(start) != first(end) {
            let reason = "a range over columns with different orders";
            return Err(Error::Unsupported(reason.to_owned()));
        }
    }
    Ok(*last == Order::Descending)
}

/// A stored row, and what it becomes.
pub struct Change {
    /// Only needs the columns from `old_columns`, or nothing at all if that is `None`.
    pub old: Vec<Value>,
    pub new: Vec<Value>,
}

/// Returns which columns of the old rows `update_all` needs, if any. `changed` has the
/// columns in which the rows can differ. `delete_all` needs the same as if all of them
/// changed.
pub fn old_columns(table: &Table, changed: &[usize]) -> Option<Vec<bool>> {
    let indexes = changed_indexes(table, changed);
    let searches = changed_searches(table, changed).map(|search| &search.index);
    let indexes: Vec<_> = indexes.chain(searches).collect();
    if indexes.is_empty() && !changes_key(table, changed) {
        return None;
    }
    let mut needed = vec![false; table.columns.len()];
    let indexes = indexes.into_iter();
    let columns = indexes.flat_map(|index| index.used_columns(table));
    for column in columns.chain(&table.primary_key) {
        needed[*column] = true;
    }
    Some(needed)
}

/// Returns the indexes whose entries can change.
fn changed_indexes<'t>(table: &'t Table, changed: &[usize]) -> impl Iterator<Item = &'t Index> {
    // Every entry has the primary key too.
    let all = changes_key(table, changed);
    let indexes = table.indexes.iter();
    indexes.filter(move |index| all || index.used_columns(table).any(|c| changed.contains(c)))
}

/// Returns the full-text indexes whose entries can change.
fn changed_searches<'t>(table: &'t Table, changed: &[usize]) -> impl Iterator<Item = &'t Search> {
    let all = changes_key(table, changed);
    let uses = move |search: &&Search| {
        all || search
            .index
            .used_columns(table)
            .any(|c| changed.contains(c))
    };
    table.searches.iter().filter(uses)
}

fn changes_key(table: &Table, changed: &[usize]) -> bool {
    table.primary_key.iter().any(|c| changed.contains(c))
}

/// Updates many rows, which must be stored like this. This is faster than `update`,
/// as it does not read them again. It also lets rows take over keys and unique values
/// from each other, as only the result must not have duplicates.
///
/// If this fails, the transaction must not be committed.
pub async fn update_all<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    changed: &[usize],
    changes: Vec<Change>,
) -> Result<()> {
    series::refuse_update(table)?;
    let changes_key = changes_key(table, changed);
    let indexes: Vec<_> = changed_indexes(table, changed).collect();
    let has_unique = indexes.iter().any(|index| index.unique);

    let mut old_keys = Vec::new();
    let (mut old_numbers, mut new_numbers) = (Vec::new(), Vec::new());
    let mut new_records = Vec::new();
    let mut new_rows = Vec::new();
    let mut entries: Vec<_> = indexes.iter().map(|_| Entries::default()).collect();
    let searches: Vec<Search> = changed_searches(table, changed).cloned().collect();
    let (mut gone, mut added) = (Vec::new(), Vec::new());
    for (position, Change { old, new }) in changes.into_iter().enumerate() {
        let (key, value, new) = encode_record(table, new)?;
        if !searches.is_empty() {
            let before = search_entries(&searches, table, &old)?;
            let after = search_entries(&searches, table, &new)?;
            let (old_keys, new_entries) = changed_entries(before, &after);
            gone.extend(old_keys);
            added.extend(new_entries.cloned());
        }
        for (index, entries) in indexes.iter().zip(&mut entries) {
            let (before, after) = (
                index_key(table, index, &old)?,
                index_key(table, index, &new)?,
            );
            if before != after {
                entries.old.extend(before);
                entries.new.extend(after.map(|after| (after, position)));
            }
        }
        if changes_key {
            old_numbers.push(old[table.primary_key[0]].clone());
            new_numbers.push(new[table.primary_key[0]].clone());
        }
        if has_unique {
            new_rows.push(new);
        }
        if changes_key {
            let old = table.primary_key.iter().map(|column| &old[*column]);
            old_keys.push(encode_key(table.id, old));
            new_records.push((key, value));
        } else {
            txn.put(&key, &value).await?;
        }
    }

    // First remove everything old, so that only new duplicates are found.
    remove(txn, old_keys).await?;
    for entries in &mut entries {
        remove(txn, std::mem::take(&mut entries.old)).await?;
    }
    for (key, value) in &new_records {
        if !txn.insert(key, value).await? {
            return Err(Error::DuplicateKey(table.name.clone()));
        }
    }
    for (index, mut entries) in indexes.into_iter().zip(entries) {
        entries.new.sort_unstable();
        for (key, position) in &entries.new {
            if index.unique {
                check_unique_index(txn, table, index, &new_rows[*position], None).await?;
            }
            txn.put(key, &[]).await?;
        }
    }
    // A row can get the key that another one had, so first all that is old goes away.
    remove(txn, gone).await?;
    added.sort_unstable();
    for (key, value) in &added {
        txn.put(key, value).await?;
    }
    numbers_changed(txn, table, old_numbers.iter(), new_numbers.iter()).await
}

/// What changes in one index.
#[derive(Default)]
struct Entries {
    old: Vec<Vec<u8>>,
    /// Each with the position of its row in the list.
    new: Vec<(Vec<u8>, usize)>,
}

/// Deletes many rows, which must be stored like this. Faster than `delete`.
///
/// If this fails, the transaction must not be committed.
pub async fn delete_all<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    rows: &[Vec<Value>],
) -> Result<()> {
    series::refuse_delete(table)?;
    let keys = rows.iter().map(|row| {
        let key = table.primary_key.iter().map(|column| &row[*column]);
        encode_key(table.id, key)
    });
    remove(txn, keys.collect()).await?;
    for index in &table.indexes {
        let keys = rows.iter().map(|row| index_key(table, index, row));
        let keys = keys.filter_map(Result::transpose);
        remove(txn, keys.collect::<Result<_>>()?).await?;
    }
    for search in &table.searches {
        let mut keys = Vec::new();
        for row in rows {
            let entries = search.entries(table, row)?.into_iter();
            keys.extend(entries.map(|(key, _)| key));
        }
        remove(txn, keys).await?;
    }
    let old = rows.iter().map(|row| &row[table.primary_key[0]]);
    numbers_changed(txn, table, old, [].iter()).await
}

/// Deletes keys in order, as neighbors are often in the same page.
async fn remove<S: PageStore>(txn: &mut WriteTxn<'_, S>, mut keys: Vec<Vec<u8>>) -> Result<()> {
    keys.sort_unstable();
    for key in &keys {
        if !txn.delete(key).await? {
            return Err(Error::CorruptKey("a row or index entry is missing"));
        }
    }
    Ok(())
}

/// Which columns a scan has to decode. The others are NULL in its rows.
#[derive(Clone, Debug, PartialEq)]
pub struct Columns {
    /// What the condition needs. Most rows may not match it, so the rest is only
    /// decoded for those that do.
    condition: Projection,
    rest: Projection,
    /// They all come from the entries of an index, not from the rows.
    only_index: bool,
}

/// Where to put each column of a record. Ends after the last one that is needed.
#[derive(Clone, Debug, PartialEq)]
struct Projection {
    key: Vec<Option<usize>>,
    value: Vec<Option<usize>>,
    /// Those of `value` that are stored as an integer, a blob or a text, but are something
    /// else.
    converted: Vec<usize>,
}

impl Columns {
    /// Both lists have one element for each column of the table.
    pub fn new(table: &Table, condition: &[bool], output: &[bool]) -> Self {
        let is_stored = |column: &usize| !table.primary_key.contains(column);
        let stored: Vec<_> = (0..table.columns.len()).filter(is_stored).collect();
        let project = |needed: &dyn Fn(usize) -> bool| Projection {
            key: targets(&table.primary_key, needed),
            value: targets(&stored, needed),
            converted: (stored.iter().copied())
                .filter(|column| {
                    let column_type = table.columns[*column].column_type;
                    let is_converted = matches!(
                        column_type,
                        Type::Decimal
                            | Type::Timestamp
                            | Type::Date
                            | Type::Instant
                            | Type::Uuid
                            | Type::Json
                            | Type::Jsonb
                    );
                    needed(*column) && is_converted
                })
                .collect(),
        };
        Self {
            condition: project(&|column| condition[column]),
            rest: project(&|column| output[column] && !condition[column]),
            only_index: false,
        }
    }

    /// Like `new`, but for reading only the index and not the rows. Returns `None`
    /// if it does not have all columns.
    pub fn of_index(
        table: &Table,
        index: &Index,
        condition: &[bool],
        output: &[bool],
    ) -> Option<Self> {
        let columns = [index.columns.as_slice(), &table.primary_key].concat();
        let has = |column: usize| {
            // A key does not keep the difference between 0.0 and -0.0, or 1.5 and 1.50.
            let found = &table.columns[column];
            let is_number = matches!(found.column_type, Type::Real | Type::Decimal);
            let is_exact = !is_number || matches!(found.size, Size::Digits { .. });
            table.primary_key.contains(&column) || is_exact && columns.contains(&column)
        };
        let mut needed = (0..table.columns.len()).filter(|i| condition[*i] || output[*i]);
        // Nothing needs the computed values themselves.
        let is_in = |list: &[bool], column: usize| list.get(column) == Some(&true);
        let project = |needed: &dyn Fn(usize) -> bool| Projection {
            key: targets(&columns, needed),
            value: Vec::new(),
            converted: Vec::new(),
        };
        needed.all(has).then(|| Self {
            condition: project(&|column| is_in(condition, column)),
            rest: project(&|column| is_in(output, column) && !is_in(condition, column)),
            only_index: true,
        })
    }

    pub fn only_index(&self) -> bool {
        self.only_index
    }

    /// Returns for each of the first `count` columns of the table whether it is decoded.
    pub fn wanted(&self, count: usize) -> Vec<bool> {
        let mut wanted = vec![false; count];
        let parts = [&self.condition, &self.rest];
        let lists = parts.iter().flat_map(|part| [&part.key, &part.value]);
        for column in lists.flatten().flatten() {
            if let Some(wanted) = wanted.get_mut(*column) {
                *wanted = true;
            }
        }
        wanted
    }

    /// Returns whether all of them are in the keys, of an index or of the table.
    pub fn only_key(&self) -> bool {
        !self.needs_value()
    }

    /// Decodes a record into `row`. Returns false if it does not match, and then
    /// `row` is not complete.
    fn decode(
        &self,
        table: &Table,
        key: &[u8],
        value: &[u8],
        row: &mut [Value],
        matches: &mut impl FnMut(&[Value]) -> Result<bool>,
    ) -> Result<bool> {
        self.condition.decode(table, key, value, row)?;
        if !matches(row)? {
            return Ok(false);
        }
        self.rest.decode(table, key, value, row)?;
        Ok(true)
    }

    fn needs_value(&self) -> bool {
        !(self.condition.value.is_empty() && self.rest.value.is_empty())
    }

    /// Returns whether any column comes from the key. If none does, `decode` does not look
    /// at the key.
    fn needs_key(&self) -> bool {
        !(self.condition.key.is_empty() && self.rest.key.is_empty())
    }
}

fn targets(columns: &[usize], needed: &dyn Fn(usize) -> bool) -> Vec<Option<usize>> {
    let targets = columns
        .iter()
        .map(|column| needed(*column).then_some(*column));
    let mut targets: Vec<_> = targets.collect();
    while targets.pop_if(|target| target.is_none()).is_some() {}
    targets
}

impl Projection {
    #[inline]
    fn decode(&self, table: &Table, key: &[u8], value: &[u8], row: &mut [Value]) -> Result<()> {
        if !self.key.is_empty() {
            let (_, mut key_values) = split_key(key)?;
            for target in &self.key {
                match target {
                    Some(target) => {
                        let value = decode_key_value(&mut key_values)?;
                        row[*target] = table.columns[*target].read_key(value);
                    }
                    None => skip_value(&mut key_values)?,
                }
            }
        }
        if !self.value.is_empty() {
            let count = decode_some(value, &self.value, row)?;
            // Rows written before a column was added do not have it.
            for target in self.value.iter().skip(count).flatten() {
                row[*target] = table.columns[*target].missing.clone();
            }
            for column in &self.converted {
                let value = std::mem::replace(&mut row[*column], Value::Null);
                row[*column] = table.columns[*column].read(value);
            }
        }
        Ok(())
    }
}

/// Reads rows one at a time.
pub struct RowCursor<'r, R: Reader> {
    cursor: Cursor<'r, R::Store>,
    reader: &'r R,
    table: &'r Table,
    /// The cursor reads the entries of this index. Without one, it reads the rows.
    index: Option<&'r Index>,
    /// Where the row of the last entry was.
    finder: Finder,
    /// The rows that it has read.
    count: Count,
}

impl<R: Reader> RowCursor<'_, R> {
    /// Returns the next row, or `None` at the end of the range.
    pub async fn next(&mut self) -> Result<Option<Vec<Value>>> {
        let Some(entry) = self.cursor.next().await? else {
            return Ok(None);
        };
        self.count.one();
        let Some(index) = self.index else {
            let value = entry.value().await?;
            return Ok(Some(decode(self.table, entry.key(), &value)?));
        };
        let key = row_key(self.table, index, entry.key())?;
        let decode = |value: &[u8]| decode(self.table, &key, value);
        let row = self
            .reader
            .read_near(&mut self.finder, &key, decode)
            .await?;
        row.map(Some).ok_or(NO_ROW)
    }

    /// Calls `add` for each row for which `matches` returns true, until it returns false
    /// or there are no more rows. Both get a row with one value for each column of the
    /// table, of which `add` can only use those in `columns`.
    pub async fn for_each_match(
        &mut self,
        columns: &Columns,
        row: &mut [Value],
        mut matches: impl FnMut(&[Value]) -> Result<bool> + Send,
        mut add: impl FnMut(&mut [Value]) -> Result<bool> + Send,
    ) -> Result<()> {
        let needs_value = columns.needs_value();
        let needs_key = columns.needs_key();
        let needs_table = self.index.is_some() && !columns.only_index;
        loop {
            // All that are left in a page, without waiting in between.
            while !needs_table && let Some((key, value)) = self.cursor.next_loaded(needs_key) {
                self.count.one();
                if columns.decode(self.table, key, value, row, &mut matches)? && !add(row)? {
                    return Ok(());
                }
            }
            let Some(entry) = self.cursor.next().await? else {
                return Ok(());
            };
            self.count.one();
            let is_match = match self.index {
                Some(index) if needs_table => {
                    let key = row_key(self.table, index, entry.key())?;
                    let decode =
                        |value: &[u8]| columns.decode(self.table, &key, value, row, &mut matches);
                    let found = self.reader.read_near(&mut self.finder, &key, decode);
                    found.await?.ok_or(NO_ROW)?
                }
                _ => {
                    let value = match needs_value {
                        true => entry.value().await?,
                        false => Cow::Borrowed(&[][..]),
                    };
                    columns.decode(self.table, entry.key(), &value, row, &mut matches)?
                }
            };
            if is_match && !add(row)? {
                return Ok(());
            }
        }
    }

    /// Skips up to `count` rows without reading them. Returns how many, which is less
    /// only at the end of the range.
    pub async fn skip(&mut self, count: usize) -> Result<usize> {
        self.cursor.skip(count).await
    }
}

const NO_ROW: Error = Error::CorruptKey("index entry without a row");

/// Returns the key of the row that an index entry is for.
fn row_key(table: &Table, index: &Index, entry: &[u8]) -> Result<Vec<u8>> {
    // The entry ends with the primary key as it is in the key of the row.
    let (_, mut primary_key) = split_key(entry)?;
    for _ in &index.columns {
        skip_value(&mut primary_key)?;
    }
    Ok([&table.id.to_be_bytes(), primary_key].concat())
}

impl Index {
    /// Returns the start of the keys of all entries with these values in the first columns.
    pub(crate) fn key_of<'v>(&self, values: impl IntoIterator<Item = &'v Value>) -> Vec<u8> {
        let mut key = encode_key(self.id, []);
        for (value, order) in values.into_iter().zip(&self.orders) {
            encode_ordered(&mut key, value, *order);
        }
        key
    }
}

impl Table {
    /// Makes a row from some of its columns. The others get their default.
    pub fn row(&self, values: Vec<(&str, Value)>) -> Result<Vec<Value>> {
        let now = SystemTime::now().into();
        let defaults = self.columns.iter().map(|column| column.default.value(now));
        let mut row = defaults.collect::<Result<Vec<_>>>()?;
        for (name, value) in values {
            let found = self
                .columns
                .iter()
                .position(|column| column.is_called(name));
            let index = found.ok_or_else(|| Error::ColumnNotFound(name.to_owned()))?;
            row[index] = value;
        }
        Ok(row)
    }

    /// Returns the primary key values of a row.
    pub fn key_of(&self, row: &[Value]) -> Vec<Value> {
        let key = self.primary_key.iter();
        key.map(|index| row[*index].clone()).collect()
    }
}

/// A checked row, with everything that is stored for it.
pub(super) struct Encoded {
    row: Vec<Value>,
    pub key: Vec<u8>,
    value: Vec<u8>,
    pub index_keys: IndexKeys,
    search_entries: SearchEntries,
}

/// The key of a row in each index of its table, or `None` if a partial index does not have
/// the row.
type IndexKeys = Vec<Option<Vec<u8>>>;

/// The keys and values of a row in full-text indexes, sorted by key.
type SearchEntries = Vec<(Vec<u8>, Vec<u8>)>;

/// Returns the entries of a row in these full-text indexes of its table.
fn search_entries(searches: &[Search], table: &Table, row: &[Value]) -> Result<SearchEntries> {
    let mut entries = Vec::new();
    for search in searches {
        entries.extend(search.entries(table, row)?);
    }
    // Each has its own ID, and they may not be in the order of those.
    if searches.len() > 1 {
        entries.sort_unstable();
    }
    Ok(entries)
}

pub(super) fn encode(table: &Table, row: Vec<Value>) -> Result<Encoded> {
    let (key, value, row) = encode_record(table, row)?;
    Ok(Encoded {
        index_keys: index_keys(table, &row)?,
        search_entries: search_entries(&table.searches, table, &row)?,
        row,
        key,
        value,
    })
}

/// Checks a row. Returns its key and value, and the row as it is stored.
fn encode_record(table: &Table, mut row: Vec<Value>) -> Result<(Vec<u8>, Vec<u8>, Vec<Value>)> {
    check_count(table.columns.len(), row.len())?;
    for (index, value) in row.iter_mut().enumerate() {
        let column = &table.columns[index];
        if value.value_type() != Some(column.column_type) {
            let old = std::mem::replace(value, Value::Null);
            *value = column.accept(Cow::Owned(old))?.into_owned();
            if column.not_null && *value == Value::Null {
                return Err(Error::NullNotAllowed(column.name.clone()));
            }
        }
        column.fit(value)?;
        // The key does not keep zeros at the end, so others must not see them either.
        if let (Value::Decimal(number), Size::Any) = (&mut *value, column.size)
            && table.primary_key.contains(&index)
        {
            *number = number.shortest().as_free();
        }
    }

    let key = encode_key(table.id, table.primary_key.iter().map(|i| &row[*i]));
    check_key_size(&key)?;
    let others = row.iter().enumerate();
    let others = others
        .filter(|(index, _)| !table.primary_key.contains(index))
        .map(|(_, value)| value);
    let value = encode_row(others);
    Ok((key, value, row))
}

fn index_keys(table: &Table, row: &[Value]) -> Result<IndexKeys> {
    let indexes = table.indexes.iter();
    indexes.map(|index| index_key(table, index, row)).collect()
}

/// Ends with the primary key, so that rows with equal values have other keys. Returns `None`
/// if the row does not belong into the index.
fn index_key(table: &Table, index: &Index, row: &[Value]) -> Result<Option<Vec<u8>>> {
    if let Some(condition) = &index.condition
        && !condition.is_met(row)?
    {
        return Ok(None);
    }
    let computed = index.computed_values(table, row)?;
    let mut key = index.key_of(index.values_of(row, &computed));
    for column in &table.primary_key {
        encode_key_value(&mut key, &row[*column]);
    }
    check_key_size(&key)?;
    Ok(Some(key))
}

/// The tree checks this too, but only after some keys may have been written.
fn check_key_size(key: &[u8]) -> Result<()> {
    if key.len() > MAX_KEY_SIZE {
        return Err(Error::KeyTooLarge(key.len()));
    }
    Ok(())
}

pub(super) fn decode(table: &Table, key: &[u8], value: &[u8]) -> Result<Vec<Value>> {
    let count = table.columns.len();
    let mut row = Vec::with_capacity(count);
    // The primary key is not in the value. It is set below, as the key may have
    // another order.
    let skip_key = |row: &mut Vec<Value>| {
        while table.primary_key.contains(&row.len()) {
            row.push(Value::Null);
        }
    };
    skip_key(&mut row);
    decode_row(value, |value| {
        // There can be too many, which is checked below.
        let column = table.columns.get(row.len());
        row.push(match column {
            Some(column) => column.read(value),
            None => value,
        });
        skip_key(&mut row);
    })?;
    // Rows written before a column was added do not have it.
    while row.len() < count {
        row.push(table.columns[row.len()].missing.clone());
        skip_key(&mut row);
    }
    if row.len() > count {
        return Err(Error::CorruptRow("more columns than the table has"));
    }

    let (_, mut key_values) = split_key(key)?;
    for index in &table.primary_key {
        row[*index] = table.columns[*index].read_key(decode_key_value(&mut key_values)?);
    }
    if !key_values.is_empty() {
        return Err(Error::CorruptKey("too many primary key columns"));
    }
    Ok(row)
}

fn full_key(table: &Table, values: &[Value]) -> Result<Vec<u8>> {
    check_count(table.primary_key.len(), values.len())?;
    partial_key(table, None, values)
}

/// Encodes the start of a key of an index, or of the primary key, from its first values.
fn partial_key(table: &Table, index: Option<&Index>, values: &[Value]) -> Result<Vec<u8>> {
    let columns = index.map_or(&table.primary_key, |index| &index.columns);
    if values.len() > columns.len() {
        check_count(columns.len(), values.len())?;
    }
    let values = columns.iter().zip(values);
    let values =
        values.map(|(column, value)| table.key_column(*column).accept_key(Cow::Borrowed(value)));
    let values = values.collect::<Result<Vec<_>>>()?;
    let values = values.iter().map(|value| &**value);
    Ok(match index {
        Some(index) => index.key_of(values),
        None => encode_key(table.id, values),
    })
}

/// Checks that rows have their parents in a foreign key.
pub(crate) async fn check_parents<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    table: &Table,
    foreign_key: &ForeignKey,
    parent: &Table,
    rows: &[Vec<Value>],
) -> Result<()> {
    // Many rows can have the same parent.
    let mut keys = BTreeSet::new();
    for row in rows {
        add_parent_key(table, foreign_key, parent, row, &mut keys)?;
    }
    check_parent_keys(txn, foreign_key, parent, keys).await
}

/// Adds the key that the parent of a row must have, for `check_parent_keys`.
pub(crate) fn add_parent_key(
    table: &Table,
    foreign_key: &ForeignKey,
    parent: &Table,
    row: &[Value],
    keys: &mut BTreeSet<Vec<u8>>,
) -> Result<()> {
    let values = foreign_key.columns.iter().map(|column| {
        let value = row[*column].clone();
        table.columns[*column].stored(value)
    });
    let values = values.collect::<Result<Vec<_>>>()?;
    if !values.contains(&Value::Null) {
        keys.insert(start_of_keys(parent, &foreign_key.parent_columns, &values)?);
    }
    Ok(())
}

pub(crate) async fn check_parent_keys<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    foreign_key: &ForeignKey,
    parent: &Table,
    keys: BTreeSet<Vec<u8>>,
) -> Result<()> {
    for key in keys {
        if !exists(txn, key).await? {
            return Err(Error::MissingParent {
                foreign_key: foreign_key.name.clone(),
                parent: parent.name.clone(),
            });
        }
    }
    Ok(())
}

/// Returns the start of the keys of all rows with these values: of the rows themselves, or
/// of their entries in an index.
pub(crate) fn start_of_keys(table: &Table, columns: &[usize], values: &[Value]) -> Result<Vec<u8>> {
    let index = table.access_by(columns).ok_or(NO_INDEX)?;
    let key = index.map_or(&table.primary_key, |index| &index.columns);
    let values = in_order(key, columns, values)?;
    Ok(match index {
        Some(index) => index.key_of(&values),
        None => encode_key(table.id, &values),
    })
}

/// Puts the values of `columns` in the order that they have in a key.
pub(crate) fn in_order(key: &[usize], columns: &[usize], values: &[Value]) -> Result<Vec<Value>> {
    let ordered = key.iter().take(columns.len()).map(|column| {
        let position = columns.iter().position(|each| each == column);
        position.map(|position| values[position].clone())
    });
    ordered.collect::<Option<_>>().ok_or(NO_INDEX)
}

pub(crate) const NO_INDEX: Error = Error::CorruptRow("a foreign key without an index");

/// Returns whether a key starts with this.
pub(crate) async fn exists<S: PageStore>(txn: &WriteTxn<'_, S>, key: Vec<u8>) -> Result<bool> {
    let mut cursor = txn.scan(prefix_range(key)).await?;
    Ok(cursor.next().await?.is_some())
}

fn check_count(expected: usize, found: usize) -> Result<()> {
    if expected == found {
        Ok(())
    } else {
        Err(Error::WrongValueCount { expected, found })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        btree::Snapshot,
        relational::{
            Column, KeyPart, Numbering, Size, Type, create_index, create_partial_index,
            create_table, drop_index, drop_table, find_table,
        },
        store::{MAIN_BRANCH, MemoryStore},
        test_util::{Random, for_long, run},
    };

    fn begin(store: &MemoryStore) -> WriteTxn<'_, MemoryStore> {
        run(WriteTxn::begin(store, MAIN_BRANCH)).unwrap()
    }

    fn integer(value: i64) -> Value {
        Value::Integer(value)
    }

    fn text(value: &str) -> Value {
        Value::Text(value.to_owned())
    }

    /// `(name TEXT, id INTEGER, score REAL NOT NULL DEFAULT 1, region TEXT)`,
    /// with the primary key `(region, id)`.
    fn create_users(txn: &mut WriteTxn<MemoryStore>) -> Table {
        let column = |name: &str, column_type, not_null, default: Value| Column {
            name: name.to_owned(),
            column_type,
            size: Size::Any,
            missing: Value::Null,
            numbering: Numbering::None,
            not_null,
            default: default.into(),
            unknown: crate::relational::UnknownFields::default(),
        };
        let columns = vec![
            column("name", Type::Text, false, Value::Null),
            column("id", Type::Integer, false, Value::Null),
            column("score", Type::Real, true, integer(1)),
            column("region", Type::Text, false, Value::Null),
        ];
        run(create_table(txn, "users", columns, &["region", "id"])).unwrap()
    }

    fn user(region: &str, id: i64, name: &str) -> Vec<Value> {
        vec![text(name), integer(id), Value::Real(0.5), text(region)]
    }

    fn read_all(
        reader: &impl Reader,
        table: &Table,
        start: Bound<&[Value]>,
        end: Bound<&[Value]>,
    ) -> Vec<Vec<Value>> {
        let mut cursor = run(scan(reader, table, None, start, end, Order::Ascending)).unwrap();
        let mut rows = vec![];
        while let Some(row) = run(cursor.next()).unwrap() {
            rows.push(row);
        }
        rows
    }

    #[test]
    fn random_changes_match_btreemap() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        let table = create_users(&mut txn);
        let mut random = Random(1);
        let mut model: BTreeMap<(String, i64), Vec<Value>> = BTreeMap::new();

        for _ in 0..5_000 {
            let mut key = || {
                let region = ["", "asia", "asia\0", "europe"][random.below(4)];
                (region.to_owned(), random.below(200) as i64 - 100)
            };
            let (old, new) = (key(), key());
            let old_values = [text(&old.0), integer(old.1)];
            let name = "x".repeat(random.below(2_000));
            let row = user(&new.0, new.1, &name);
            match random.below(4) {
                0 | 1 => {
                    let result = run(insert(&mut txn, &table, row.clone()));
                    match result {
                        Err(Error::DuplicateKey(_)) => assert!(model.contains_key(&new)),
                        result => {
                            result.unwrap();
                            assert!(model.insert(new, row).is_none());
                        }
                    }
                }
                2 => {
                    let result = run(update(&mut txn, &table, &old_values, row.clone()));
                    if !model.contains_key(&old) {
                        assert!(!result.unwrap());
                    } else if new != old && model.contains_key(&new) {
                        assert!(matches!(result, Err(Error::DuplicateKey(_))));
                    } else {
                        assert!(result.unwrap());
                        model.remove(&old);
                        model.insert(new, row);
                    }
                }
                _ => {
                    let deleted = run(delete(&mut txn, &table, &old_values)).unwrap();
                    assert_eq!(deleted, model.remove(&old).is_some());
                }
            }
            let found = run(get(&txn, &table, &old_values)).unwrap();
            assert!(found.is_none_or(|row| row[3] == old_values[0] && row[1] == old_values[1]));
        }

        run(txn.commit()).unwrap();
        let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
        let rows = read_all(&snapshot, &table, Bound::Unbounded, Bound::Unbounded);
        assert!(rows.len() > 100);
        assert!(rows.iter().eq(model.values()));
        for row in &rows {
            let found = run(get(&snapshot, &table, &table.key_of(row))).unwrap();
            assert!(found.as_ref() == Some(row));
        }
    }

    /// Creates users with an index on `(name, score)` and a unique one on `score`.
    fn create_indexed_users(txn: &mut WriteTxn<MemoryStore>) -> Table {
        create_users(txn);
        run(create_index(
            txn,
            "by_name",
            "users",
            &[("name", Order::Ascending), ("score", Order::Descending)],
            false,
        ))
        .unwrap();
        run(create_index(
            txn,
            "by_score",
            "users",
            &[("score", Order::Descending)],
            true,
        ))
        .unwrap()
    }

    /// Checks that each index has exactly the rows of the table, in its order.
    fn check_indexes(reader: &impl Reader, table: &Table) {
        use Bound::Unbounded;
        let rows = read_all(reader, table, Unbounded, Unbounded);
        for index in &table.indexes {
            let key = |row: &Vec<Value>| index_key(table, index, row).unwrap();
            let mut expected = rows.clone();
            expected.retain(|row| key(row).is_some());
            expected.sort_by_key(key);
            let cursor = run(scan(
                reader,
                table,
                Some(index),
                Unbounded,
                Unbounded,
                Order::Ascending,
            ))
            .unwrap();
            assert!(read_index(cursor) == expected);
        }
    }

    fn read_index(mut cursor: RowCursor<impl Reader>) -> Vec<Vec<Value>> {
        let mut rows = vec![];
        while let Some(row) = run(cursor.next()).unwrap() {
            rows.push(row);
        }
        rows
    }

    /// Returns how many changes there were, and how many had a value that was there already.
    fn check_indexes_after_random_changes(mut random: Random) -> (usize, usize) {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        create_indexed_users(&mut txn);
        let mut table = find_table_now(&txn);
        let (mut duplicates, mut changed) = (0, 0);
        for step in 0..5_000 {
            let mut key = || {
                let region = ["asia", "europe"][random.below(2)];
                [text(region), integer(random.below(100) as i64)]
            };
            let (old, new) = (key(), key());
            let name = match random.below(4) {
                0 => Value::Null,
                n => text(["a", "a\0", "b"][n - 1]),
            };
            let score = Value::Real(random.below(300) as f64);
            let row = vec![name, new[1].clone(), score, new[0].clone()];

            let before = if step % 10 == 0 {
                read_all(&txn, &table, Bound::Unbounded, Bound::Unbounded)
            } else {
                vec![]
            };
            let result = match random.below(5) {
                0..=2 => run(insert(&mut txn, &table, row)).map(|_| true),
                3 => run(update(&mut txn, &table, &old, row)),
                _ => run(delete(&mut txn, &table, &old)),
            };
            match result {
                Ok(true) => changed += 1,
                Ok(false) | Err(Error::DuplicateKey(_)) => {}
                Err(Error::DuplicateValue(name)) => {
                    assert_eq!(name, "by_score");
                    duplicates += 1;
                    if step % 10 == 0 {
                        let after = read_all(&txn, &table, Bound::Unbounded, Bound::Unbounded);
                        assert!(after == before);
                    }
                }
                Err(error) => panic!("{error}"),
            }
            if step % 50 == 0 {
                check_indexes(&txn, &table);
            }
            if step == 2_500 {
                // An index created now must also have the rows from before.
                let columns = [("region", Order::Descending), ("name", Order::Ascending)];
                run(create_index(&mut txn, "late", "users", &columns, false)).unwrap();
                let part = KeyPart::Expression("lower(name) || region".to_owned());
                let (columns, condition) = ([(part, Order::Ascending)], "score < 100");
                let partial = create_partial_index(
                    &mut txn,
                    "partial",
                    "users",
                    &columns,
                    false,
                    Some(condition),
                );
                table = run(partial).unwrap();
            }
        }
        check_indexes(&txn, &table);

        let rows = read_all(&txn, &table, Bound::Unbounded, Bound::Unbounded);
        let mut scores: Vec<_> = rows.iter().map(|row| encode_key(0, &row[2..3])).collect();
        scores.sort();
        scores.dedup();
        assert_eq!(scores.len(), rows.len(), "scores must be unique");
        (changed, duplicates)
    }

    #[test]
    fn indexes_follow_random_changes() {
        let (changed, duplicates) = check_indexes_after_random_changes(Random(1));
        assert!(changed > 1_000 && duplicates > 100);
    }

    #[test]
    #[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
    fn indexes_follow_random_changes_with_new_seeds() {
        for_long(|seed| {
            check_indexes_after_random_changes(Random::from_seed(seed));
        });
    }

    fn find_table_now(reader: &impl Reader) -> Table {
        run(find_table(reader, "users")).unwrap()
    }

    #[test]
    fn unique_index_allows_nulls_and_keeping_the_same_value() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        create_users(&mut txn);
        let table = run(create_index(
            &mut txn,
            "by_name",
            "users",
            &[("name", Order::Ascending)],
            true,
        ))
        .unwrap();
        let without_name = |id| {
            let mut row = user("asia", id, "");
            row[0] = Value::Null;
            row
        };
        run(insert(&mut txn, &table, without_name(1))).unwrap();
        run(insert(&mut txn, &table, without_name(2))).unwrap();
        run(insert(&mut txn, &table, user("asia", 3, "Carol"))).unwrap();
        assert!(matches!(
            run(insert(&mut txn, &table, user("asia", 4, "Carol"))),
            Err(Error::DuplicateValue(_))
        ));
        // The row itself is not a duplicate, also if its primary key changes.
        let key = [text("asia"), integer(3)];
        assert!(run(update(&mut txn, &table, &key, user("asia", 4, "Carol"))).unwrap());
        check_indexes(&txn, &table);
    }

    #[test]
    fn index_scan_ranges() {
        use Bound::{Excluded, Included, Unbounded};
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        create_users(&mut txn);
        let table = run(create_index(
            &mut txn,
            "by_name",
            "users",
            &[("name", Order::Ascending)],
            false,
        ))
        .unwrap();
        for (id, name) in ["b", "a", "b", "c"].into_iter().enumerate() {
            run(insert(&mut txn, &table, user("asia", id as i64, name))).unwrap();
        }
        let ids = |start, end| -> Vec<Value> {
            let cursor = run(scan(
                &txn,
                &table,
                Some(&table.indexes[0]),
                start,
                end,
                Order::Ascending,
            ))
            .unwrap();
            let rows = read_index(cursor).into_iter();
            rows.map(|row| row[1].clone()).collect()
        };
        let b = [text("b")];
        assert_eq!(ids(Unbounded, Unbounded), [1, 0, 2, 3].map(integer));
        assert_eq!(ids(Included(&b), Included(&b)), [0, 2].map(integer));
        assert_eq!(ids(Excluded(&b), Unbounded), [integer(3)]);
        assert_eq!(ids(Unbounded, Excluded(&b)), [integer(1)]);
    }

    #[test]
    fn creating_and_dropping_indexes() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        let table = create_indexed_users(&mut txn);
        assert_eq!(find_table_now(&txn), table);
        run(insert(&mut txn, &table, user("asia", 1, "Alice"))).unwrap();

        let mut create = |name, columns: &[&str]| {
            let columns = columns.iter().map(|name| (*name, Order::Ascending));
            let columns: Vec<_> = columns.collect();
            run(create_index(&mut txn, name, "users", &columns, false))
        };
        assert!(matches!(
            create("BY_NAME", &["name"]),
            Err(Error::IndexExists(_))
        ));
        assert!(matches!(
            create("x", &["age"]),
            Err(Error::ColumnNotFound(_))
        ));
        assert!(matches!(create("x", &[]), Err(Error::InvalidTable(_))));

        let count_keys = |txn: &WriteTxn<_>| {
            let mut cursor = run(txn.scan(..)).unwrap();
            let mut count = 0;
            while run(cursor.next()).unwrap().is_some() {
                count += 1;
            }
            count
        };
        // The definition, the next ID, the row and two index entries.
        assert_eq!(count_keys(&txn), 5);
        run(drop_index(&mut txn, "By_Name")).unwrap();
        assert_eq!(count_keys(&txn), 4);
        assert_eq!(find_table_now(&txn).indexes.len(), 1);
        assert!(matches!(
            run(drop_index(&mut txn, "by_name")),
            Err(Error::IndexNotFound(_))
        ));
        run(drop_table(&mut txn, "users")).unwrap();
        assert_eq!(count_keys(&txn), 1);
    }

    #[test]
    fn unique_index_cannot_be_created_with_duplicates() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        let table = create_users(&mut txn);
        for id in 0..2 {
            run(insert(&mut txn, &table, user("asia", id, "Alice"))).unwrap();
        }
        assert!(matches!(
            run(create_index(
                &mut txn,
                "x",
                "users",
                &[("name", Order::Ascending)],
                true
            )),
            Err(Error::DuplicateValue(_))
        ));
    }

    #[test]
    fn too_large_index_key_changes_nothing() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        let table = create_indexed_users(&mut txn);
        let row = user("asia", 1, &"x".repeat(2_000));
        assert!(matches!(
            run(insert(&mut txn, &table, row)),
            Err(Error::KeyTooLarge(_))
        ));
        assert!(read_all(&txn, &table, Bound::Unbounded, Bound::Unbounded).is_empty());
    }

    #[test]
    fn wrong_rows_are_rejected_and_change_nothing() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        let table = create_users(&mut txn);
        let good = user("asia", 1, "Alice");
        run(insert(&mut txn, &table, good.clone())).unwrap();

        let with = |index: usize, value| {
            let mut row = user("asia", 2, "Bob");
            row[index] = value;
            row
        };
        let check = |error: Error, expected: &str| assert_eq!(error.to_string(), expected);
        let mut try_both = |row: Vec<Value>, expected: &str| {
            check(
                run(insert(&mut txn, &table, row.clone())).unwrap_err(),
                expected,
            );
            let key = [text("asia"), integer(1)];
            check(
                run(update(&mut txn, &table, &key, row)).unwrap_err(),
                expected,
            );
        };
        try_both(with(0, integer(5)), "wrong type for column \"name\"");
        try_both(with(1, text("2")), "wrong type for column \"id\"");
        try_both(with(2, Value::Null), "column \"score\" cannot be NULL");
        try_both(with(3, Value::Null), "column \"region\" cannot be NULL");
        try_both(vec![integer(1)], "expected 4 values, found 1");
        try_both(
            with(3, text(&"x".repeat(2_000))),
            "key of 2016 bytes is too large",
        );

        let rows = read_all(&txn, &table, Bound::Unbounded, Bound::Unbounded);
        assert_eq!(rows, [good]);
    }

    #[test]
    fn columns_left_out_get_their_default() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        let table = create_users(&mut txn);
        let values = vec![("ID", integer(1)), ("region", text("asia"))];
        run(insert(&mut txn, &table, table.row(values).unwrap())).unwrap();
        let row = run(get(&txn, &table, &[text("asia"), integer(1)])).unwrap();
        let expected = vec![Value::Null, integer(1), Value::Real(1.0), text("asia")];
        assert_eq!(row, Some(expected));
        assert!(matches!(
            table.row(vec![("age", integer(1))]),
            Err(Error::ColumnNotFound(_))
        ));
    }

    #[test]
    fn rows_from_before_a_column_was_added_get_its_default() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        let mut table = create_users(&mut txn);
        run(insert(&mut txn, &table, user("asia", 1, "Alice"))).unwrap();
        table.columns.push(Column {
            name: "age".to_owned(),
            column_type: Type::Integer,
            size: Size::Any,
            missing: integer(18),
            numbering: Numbering::None,
            not_null: true,
            default: integer(18).into(),
            unknown: crate::relational::UnknownFields::default(),
        });
        let row = run(get(&txn, &table, &[text("asia"), integer(1)])).unwrap();
        let mut expected = user("asia", 1, "Alice");
        expected.push(integer(18));
        assert_eq!(row, Some(expected));
    }

    #[test]
    fn scan_ranges_can_use_part_of_the_key() {
        use Bound::{Excluded, Included, Unbounded};

        let store = MemoryStore::new();
        let mut txn = begin(&store);
        let table = create_users(&mut txn);
        for region in ["africa", "asia", "europe"] {
            for id in 1..=3 {
                run(insert(&mut txn, &table, user(region, id, ""))).unwrap();
            }
        }
        // Another table after this one must never show up.
        let columns = table.columns.clone();
        let other = run(create_table(&mut txn, "other", columns, &["region", "id"])).unwrap();
        run(insert(&mut txn, &other, user("asia", 9, ""))).unwrap();

        let asia = [text("asia")];
        let asia_2 = [text("asia"), integer(2)];
        let count = |start, end| read_all(&txn, &table, start, end).len();
        assert_eq!(count(Unbounded, Unbounded), 9);
        assert_eq!(count(Included(&asia), Included(&asia)), 3);
        assert_eq!(count(Included(&asia), Unbounded), 6);
        assert_eq!(count(Excluded(&asia), Unbounded), 3);
        assert_eq!(count(Unbounded, Included(&asia)), 6);
        assert_eq!(count(Unbounded, Excluded(&asia)), 3);
        assert_eq!(count(Included(&asia_2), Included(&asia)), 2);
        assert_eq!(count(Excluded(&asia_2), Included(&asia)), 1);
        assert_eq!(count(Included(&asia_2), Included(&asia_2)), 1);
        assert_eq!(count(Excluded(&asia_2), Excluded(&asia_2)), 0);
    }

    #[test]
    fn ranges_of_mixed_orders_must_be_together() {
        use Bound::{Excluded, Included, Unbounded};

        let store = MemoryStore::new();
        let mut txn = begin(&store);
        create_users(&mut txn);
        let columns = [("name", Order::Ascending), ("score", Order::Descending)];
        let table = run(create_index(&mut txn, "mixed", "users", &columns, false)).unwrap();
        let (low, high) = ([text("a"), integer(1)], [text("a"), integer(5)]);
        let other = [text("b"), integer(5)];
        let check = |start, end| {
            let scan = scan(
                &txn,
                &table,
                table.indexes.first(),
                start,
                end,
                Order::Ascending,
            );
            run(scan).is_ok()
        };
        assert!(check(Included(&low), Excluded(&high)));
        assert!(check(Included(&low[..1]), Excluded(&high)));
        assert!(check(Included(&low[..1]), Excluded(&other[..1])));
        assert!(!check(Included(&low), Excluded(&other)));
        assert!(!check(Included(&low), Unbounded));
    }

    /// Multi-threaded async runtimes can only run futures that are `Send`.
    #[test]
    fn futures_are_send() {
        fn assert_send(_: impl Send) {}
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        let table = create_users(&mut txn);
        assert_send(insert(&mut txn, &table, vec![]));
        assert_send(update(&mut txn, &table, &[], vec![]));
        assert_send(delete(&mut txn, &table, &[]));
        assert_send(get(&txn, &table, &[]));
        let mut cursor = run(scan(
            &txn,
            &table,
            None,
            Bound::Unbounded,
            Bound::Unbounded,
            Order::Ascending,
        ))
        .unwrap();
        assert_send(cursor.next());
        assert_send(drop_index(&mut begin(&store), "x"));
        assert_send(create_index(&mut begin(&store), "x", "t", &[], false));
    }

    #[test]
    fn columns_missing_from_old_rows_have_their_default() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        let mut table = create_users(&mut txn);
        run(insert(&mut txn, &table, user("eu", 1, "ann"))).unwrap();
        table.columns.push(Column {
            name: "level".to_owned(),
            column_type: Type::Integer,
            size: Size::Any,
            missing: integer(7),
            numbering: Numbering::None,
            not_null: false,
            default: integer(7).into(),
            unknown: crate::relational::UnknownFields::default(),
        });
        let none = [false; 5];
        let columns = Columns::new(&table, &none, &[false, true, false, false, true]);
        let all = Bound::Unbounded;
        let mut cursor = run(scan(&txn, &table, None, all, all, Order::Ascending)).unwrap();
        let mut row = vec![Value::Null; 5];
        let mut found = Vec::new();
        let add = |row: &mut [Value]| {
            found.push(row.to_vec());
            Ok(true)
        };
        run(cursor.for_each_match(&columns, &mut row, |_| Ok(true), add)).unwrap();
        let expected = [
            Value::Null,
            integer(1),
            Value::Null,
            Value::Null,
            integer(7),
        ];
        assert_eq!(found, [expected]);
    }
}
