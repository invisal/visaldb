//! Checks the foreign keys after a statement has changed rows.
//!
//! This needs no locks. If someone else deletes the parent of a new row at the same time,
//! they have changed what this transaction read, so one of the two cannot commit.

use std::{collections::BTreeSet, ops::Bound, sync::Arc};

use crate::{
    Error, Result,
    btree::{Order, WriteTxn},
    relational::{
        ForeignKey, OnDelete, Table, Value, encode_key, prefix_range,
        rows::{self, Change},
    },
    sql::prepared::Known,
    store::PageStore,
};

/// Checks that new or updated rows have their parents. `changed` has the columns that can
/// have new values, or is `None` for all of them.
pub async fn check_parents<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    known: &Known,
    table: &Table,
    changed: Option<&[usize]>,
    new_rows: &[Vec<Value>],
) -> Result<()> {
    for foreign_key in &table.foreign_keys {
        if changed.is_some_and(|changed| !overlaps(&foreign_key.columns, changed)) {
            continue;
        }
        let parent = known.table(txn, &foreign_key.parent).await?;
        // Many rows can have the same parent.
        let mut keys = BTreeSet::new();
        for row in new_rows {
            let values = foreign_key.columns.iter().map(|column| {
                let value = row[*column].clone();
                table.columns[*column].stored(value)
            });
            let values = values.collect::<Result<Vec<_>>>()?;
            if !values.contains(&Value::Null) {
                keys.insert(row_key(&parent, &foreign_key.parent_columns, &values)?);
            }
        }
        for key in keys {
            if !exists(txn, key).await? {
                return Err(Error::MissingParent {
                    foreign_key: foreign_key.name.clone(),
                    parent: parent.name.clone(),
                });
            }
        }
    }
    Ok(())
}

/// Values that a parent had, and that no row may need any more.
struct Gone {
    child: Arc<Table>,
    /// The position of the foreign key in the child.
    foreign_key: usize,
    parent: Arc<Table>,
    values: Vec<Vec<Value>>,
}

/// Deletes or changes the rows that need one of these rows, which are deleted already. The
/// rows need the columns from `rows::old_columns`.
pub async fn after_delete<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    known: &Known,
    table: &Arc<Table>,
    old_rows: Vec<Vec<Value>>,
) -> Result<()> {
    let mut gone = Vec::new();
    let mut deleted = vec![(table.clone(), old_rows)];
    // Ends, as each round only has rows that were still there.
    while let Some((table, old_rows)) = deleted.pop() {
        for (child, position) in children(txn, known, &table).await? {
            let foreign_key = &child.foreign_keys[position];
            let values = old_rows.iter().map(|row| {
                let values = foreign_key.parent_columns.iter();
                values
                    .map(|column| row[*column].clone())
                    .collect::<Vec<_>>()
            });
            let values: Vec<_> = values.filter(|each| !each.contains(&Value::Null)).collect();
            if foreign_key.on_delete == OnDelete::NoAction {
                gone.push(Gone {
                    foreign_key: position,
                    parent: table.clone(),
                    values,
                    child,
                });
                continue;
            }
            let mut found = Vec::new();
            for values in &values {
                find_rows(txn, &child, foreign_key, values, &mut found).await?;
            }
            if found.is_empty() {
                continue;
            }
            if foreign_key.on_delete == OnDelete::Cascade {
                rows::delete_all(txn, &child, &found).await?;
                deleted.push((child, found));
                continue;
            }
            let changes = found.into_iter().map(|old| {
                let mut new = old.clone();
                for column in &foreign_key.columns {
                    new[*column] = Value::Null;
                }
                Change { old, new }
            });
            let changes: Vec<_> = changes.collect();
            // Others can refer to the columns that are NULL now.
            let columns = &foreign_key.columns;
            gone.extend(changed_values(txn, known, &child, columns, &changes).await?);
            rows::update_all(txn, &child, columns, changes).await?;
        }
    }
    check_gone(txn, gone).await
}

/// What an update takes away from rows that refer to the table.
pub struct Updated(Vec<Gone>);

/// Has to be called before an update. `changed` are its columns.
pub async fn before_update<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    known: &Known,
    table: &Arc<Table>,
    changed: &[usize],
    changes: &[Change],
) -> Result<Updated> {
    let gone = changed_values(txn, known, table, changed, changes).await?;
    Ok(Updated(gone))
}

/// Checks that no row needs what the update has changed.
pub async fn after_update<S: PageStore>(txn: &WriteTxn<'_, S>, updated: Updated) -> Result<()> {
    check_gone(txn, updated.0).await
}

async fn changed_values<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    known: &Known,
    table: &Arc<Table>,
    changed: &[usize],
    changes: &[Change],
) -> Result<Vec<Gone>> {
    let mut gone = Vec::new();
    for (child, position) in children(txn, known, table).await? {
        let columns = &child.foreign_keys[position].parent_columns;
        if !overlaps(columns, changed) {
            continue;
        }
        let mut values = Vec::new();
        for Change { old, new } in changes {
            let old: Vec<_> = columns.iter().map(|column| old[*column].clone()).collect();
            let new = columns.iter().map(|column| {
                let value = new[*column].clone();
                table.columns[*column].stored(value)
            });
            if !old.contains(&Value::Null) && old != new.collect::<Result<Vec<_>>>()? {
                values.push(old);
            }
        }
        gone.push(Gone {
            foreign_key: position,
            parent: table.clone(),
            values,
            child,
        });
    }
    Ok(gone)
}

/// This is at the end, when everything else has changed: the rows can be deleted too by
/// now, or another row can have the values that they need.
async fn check_gone<S: PageStore>(txn: &WriteTxn<'_, S>, gone: Vec<Gone>) -> Result<()> {
    for Gone {
        child,
        foreign_key,
        parent,
        values,
    } in gone
    {
        let foreign_key = &child.foreign_keys[foreign_key];
        for values in &values {
            let is_needed = exists(txn, row_key(&child, &foreign_key.columns, values)?).await?;
            let key = row_key(&parent, &foreign_key.parent_columns, values)?;
            if is_needed && !exists(txn, key).await? {
                return Err(Error::StillReferenced {
                    foreign_key: foreign_key.name.clone(),
                    child: child.name.clone(),
                });
            }
        }
    }
    Ok(())
}

/// Returns the foreign keys to this table, each as a table and the position in it.
async fn children<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    known: &Known,
    table: &Table,
) -> Result<Vec<(Arc<Table>, usize)>> {
    let mut children = Vec::new();
    for name in &table.referenced_by {
        let child = known.table(txn, name).await?;
        for (position, foreign_key) in child.foreign_keys.iter().enumerate() {
            if foreign_key.is_to(table) {
                children.push((child.clone(), position));
            }
        }
    }
    Ok(children)
}

/// Finds the rows of a child with these values, with all their columns.
async fn find_rows<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    child: &Table,
    foreign_key: &ForeignKey,
    values: &[Value],
    found: &mut Vec<Vec<Value>>,
) -> Result<()> {
    let index = child.access_by(&foreign_key.columns).ok_or(NO_INDEX)?;
    let key = index.map_or(&child.primary_key, |index| &index.columns);
    let values = in_order(key, &foreign_key.columns, values)?;
    let bound = Bound::Included(&values[..]);
    let mut cursor = rows::scan(txn, child, index, bound, bound, Order::Ascending).await?;
    while let Some(row) = cursor.next().await? {
        found.push(row);
    }
    Ok(())
}

/// Returns the start of the keys of all rows with these values: of the rows themselves, or
/// of their entries in an index.
fn row_key(table: &Table, columns: &[usize], values: &[Value]) -> Result<Vec<u8>> {
    let index = table.access_by(columns).ok_or(NO_INDEX)?;
    let key = index.map_or(&table.primary_key, |index| &index.columns);
    let values = in_order(key, columns, values)?;
    Ok(match index {
        Some(index) => index.key_of(&values),
        None => encode_key(table.id, &values),
    })
}

/// Puts the values of `columns` in the order that they have in a key.
fn in_order(key: &[usize], columns: &[usize], values: &[Value]) -> Result<Vec<Value>> {
    let ordered = key.iter().take(columns.len()).map(|column| {
        let position = columns.iter().position(|each| each == column);
        position.map(|position| values[position].clone())
    });
    ordered.collect::<Option<_>>().ok_or(NO_INDEX)
}

const NO_INDEX: Error = Error::CorruptRow("a foreign key without an index");

async fn exists<S: PageStore>(txn: &WriteTxn<'_, S>, key: Vec<u8>) -> Result<bool> {
    let mut cursor = txn.scan(prefix_range(key)).await?;
    Ok(cursor.next().await?.is_some())
}

fn overlaps(left: &[usize], right: &[usize]) -> bool {
    left.iter().any(|column| right.contains(column))
}
