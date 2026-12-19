//! Reading and changing the rows of a table.
//!
//! ```text
//! [table ID][primary key columns]  -> the other columns, in table order
//! ```
//!
//! A row is a list with one value for each column, in table order. Functions
//! that change rows check everything first, so after an error about the row
//! itself, such as a duplicate key, the transaction is unchanged.

use std::ops::Bound;

use super::{Row, Table, Value, decode_key, encode_key, encode_row, prefix_range};
use crate::{
    Error, Result,
    btree::{Cursor, Reader, WriteTxn},
    store::PageStore,
};

/// Adds a row. Fails if there already is one with the same primary key.
pub async fn insert<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    row: Vec<Value>,
) -> Result<()> {
    let (key, value) = encode(table, row)?;
    if txn.contains(&key).await? {
        return Err(Error::DuplicateKey(table.name.clone()));
    }
    txn.put(&key, &value).await
}

/// Returns the row with this primary key.
pub async fn get(
    reader: &impl Reader,
    table: &Table,
    primary_key: &[Value],
) -> Result<Option<Vec<Value>>> {
    let key = full_key(table, primary_key)?;
    match reader.get(&key).await? {
        Some(value) => Ok(Some(decode(table, &key, &value)?)),
        None => Ok(None),
    }
}

/// Replaces the row with this primary key. The new row can have another primary
/// key, as long as no other row has it. Returns false if there is no such row.
pub async fn update<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    primary_key: &[Value],
    row: Vec<Value>,
) -> Result<bool> {
    let old_key = full_key(table, primary_key)?;
    let (key, value) = encode(table, row)?;
    if !txn.contains(&old_key).await? {
        return Ok(false);
    }
    if key != old_key && txn.contains(&key).await? {
        return Err(Error::DuplicateKey(table.name.clone()));
    }
    // The new key may be too large, so write it before deleting the old one.
    txn.put(&key, &value).await?;
    if key != old_key {
        txn.delete(&old_key).await?;
    }
    Ok(true)
}

/// Deletes the row with this primary key. Returns false if there is none.
pub async fn delete<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    primary_key: &[Value],
) -> Result<bool> {
    txn.delete(&full_key(table, primary_key)?).await
}

/// Starts reading rows in primary key order.
///
/// A bound can have fewer values than the primary key has columns. It then
/// stands for all rows that start with those values: in a table with the key
/// `(year, month)`, the range from including 2020 to excluding 2022 has all
/// months of 2020 and 2021.
pub async fn scan<'r, R: Reader>(
    reader: &'r R,
    table: &'r Table,
    start: Bound<&[Value]>,
    end: Bound<&[Value]>,
) -> Result<RowCursor<'r, R::Store>> {
    let (table_start, table_end) = prefix_range(encode_key(table.id, &[]));
    // `prefix_range` ends right after the last key with the prefix.
    let after = |values| Ok::<_, Error>(prefix_range(partial_key(table, values)?).1);
    let start = match start {
        Bound::Unbounded => table_start,
        Bound::Included(values) => Bound::Included(partial_key(table, values)?),
        Bound::Excluded(values) => match after(values)? {
            Bound::Excluded(key) => Bound::Included(key),
            other => other,
        },
    };
    let end = match end {
        Bound::Unbounded => table_end,
        Bound::Included(values) => after(values)?,
        Bound::Excluded(values) => Bound::Excluded(partial_key(table, values)?),
    };
    let cursor = reader.scan((start, end)).await?;
    Ok(RowCursor { cursor, table })
}

/// Reads rows one at a time.
pub struct RowCursor<'r, S> {
    cursor: Cursor<'r, S>,
    table: &'r Table,
}

impl<S: PageStore> RowCursor<'_, S> {
    /// Returns the next row, or `None` at the end of the range.
    pub async fn next(&mut self) -> Result<Option<Vec<Value>>> {
        match self.cursor.next().await? {
            Some(entry) => {
                let value = entry.value().await?;
                Ok(Some(decode(self.table, entry.key(), &value)?))
            }
            None => Ok(None),
        }
    }
}

impl Table {
    /// Makes a row from some of its columns. The others get their default.
    pub fn row(&self, values: Vec<(&str, Value)>) -> Result<Vec<Value>> {
        let defaults = self.columns.iter().map(|column| column.default.clone());
        let mut row: Vec<_> = defaults.collect();
        for (name, value) in values {
            let found = self
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name));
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

/// Checks a row and returns its key and value in the tree.
fn encode(table: &Table, row: Vec<Value>) -> Result<(Vec<u8>, Vec<u8>)> {
    check_count(table.columns.len(), row.len())?;
    let mut checked = Vec::with_capacity(row.len());
    for (index, value) in row.into_iter().enumerate() {
        let value = check_type(table, index, value)?;
        let column = &table.columns[index];
        if column.not_null && value == Value::Null {
            return Err(Error::NullNotAllowed(column.name.clone()));
        }
        checked.push(value);
    }

    let key = encode_key(table.id, &table.key_of(&checked));
    let others = checked.into_iter().enumerate();
    let others: Vec<_> = others
        .filter(|(index, _)| !table.primary_key.contains(index))
        .map(|(_, value)| value)
        .collect();
    Ok((key, encode_row(&others)))
}

fn decode(table: &Table, key: &[u8], value: &[u8]) -> Result<Vec<Value>> {
    let (_, key_values) = decode_key(key)?;
    if key_values.len() != table.primary_key.len() {
        return Err(Error::CorruptKey("wrong number of primary key columns"));
    }
    let mut row = vec![Value::Null; table.columns.len()];
    for (index, value) in table.primary_key.iter().zip(key_values) {
        row[*index] = value;
    }

    let stored = Row::open(value)?;
    let others = (0..row.len()).filter(|index| !table.primary_key.contains(index));
    for (position, index) in others.enumerate() {
        // Rows written before a column was added do not have it.
        row[index] = match stored.get(position)? {
            Some(value) => value,
            None => table.columns[index].default.clone(),
        };
    }
    Ok(row)
}

fn full_key(table: &Table, values: &[Value]) -> Result<Vec<u8>> {
    check_count(table.primary_key.len(), values.len())?;
    partial_key(table, values)
}

/// Encodes values for the first columns of the primary key.
fn partial_key(table: &Table, values: &[Value]) -> Result<Vec<u8>> {
    if values.len() > table.primary_key.len() {
        check_count(table.primary_key.len(), values.len())?;
    }
    let values: Vec<_> = table
        .primary_key
        .iter()
        .zip(values)
        .map(|(index, value)| check_type(table, *index, value.clone()))
        .collect::<Result<_>>()?;
    Ok(encode_key(table.id, &values))
}

fn check_count(expected: usize, found: usize) -> Result<()> {
    if expected == found {
        Ok(())
    } else {
        Err(Error::WrongValueCount { expected, found })
    }
}

/// Returns the value as the column stores it.
fn check_type(table: &Table, index: usize, value: Value) -> Result<Value> {
    let column = &table.columns[index];
    let accepted = column.column_type.accept(value);
    accepted.ok_or_else(|| Error::WrongType(column.name.clone()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        btree::Snapshot,
        relational::{Column, Type, create_table},
        store::{MAIN_BRANCH, MemoryStore},
        test_util::{Random, run},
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
        let column = |name: &str, column_type, not_null, default| Column {
            name: name.to_owned(),
            column_type,
            not_null,
            default,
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
        let mut cursor = run(scan(reader, table, start, end)).unwrap();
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
            not_null: true,
            default: integer(18),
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
        let mut cursor = run(scan(&txn, &table, Bound::Unbounded, Bound::Unbounded)).unwrap();
        assert_send(cursor.next());
    }
}
