//! Checks the foreign keys after a statement has changed rows.
//!
//! This needs no locks. If someone else deletes the parent of a new row at the same time,
//! they have changed what this transaction read, so one of the two cannot commit.

use std::{ops::Bound, sync::Arc};

use super::{change, triggers::Firing};
use crate::{
    Error, Result,
    btree::{Order, WriteTxn},
    relational::{
        Event, ForeignKey, OnDelete, Table, Value,
        rows::{self, Change},
    },
    sql::{check::Checks, prepared::Known},
    store::PageStore,
};

/// How often triggers can change rows that a foreign key has changed.
const MAX_ROUNDS: usize = 1_000;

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
        rows::check_parents(txn, table, foreign_key, &parent, new_rows).await?;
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
    /// After an update, what each of `values` became.
    new_values: Vec<Vec<Value>>,
}

/// Deletes or changes the rows that need one of these rows, which are deleted already. The
/// rows need the columns from `rows::old_columns`.
pub async fn after_delete<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    firing: &mut Firing<'_>,
    table: &Arc<Table>,
    old_rows: Vec<Vec<Value>>,
) -> Result<()> {
    let known = firing.known;
    let mut gone = Vec::new();
    let mut moved = Vec::new();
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
                    new_values: Vec::new(),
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
            let columns = &foreign_key.columns;
            let (event, changed) = match foreign_key.on_delete {
                OnDelete::Cascade => (Event::Delete, &[][..]),
                _ => (Event::Update, &columns[..]),
            };
            let triggers = firing.begin(txn, &child, event, changed).await?;
            if triggers.has_before_row() {
                // A trigger can keep a row as it is.
                gone.push(Gone {
                    foreign_key: position,
                    parent: table.clone(),
                    values,
                    new_values: Vec::new(),
                    child: child.clone(),
                });
            }
            if event == Event::Delete {
                let found = change::delete(txn, firing, &triggers, found).await?;
                firing.end(triggers);
                deleted.push((child, found));
                continue;
            }
            let changes = found.into_iter().map(|old| {
                let mut new = old.clone();
                for column in columns {
                    new[*column] = Value::Null;
                }
                Change { old, new }
            });
            let checks = Checks::new(txn, &child, known)?;
            let keep = triggers.has_before_row();
            let changes = changes.collect();
            let update = change::update(txn, firing, &triggers, &checks, columns, changes, keep);
            let changed = update.await?;
            firing.end(triggers);
            // Others can refer to the columns that are NULL now.
            gone.extend(changed.updated.0);
            if keep {
                moved.push((child.clone(), changed.columns, changed.rows));
            }
        }
    }
    check_gone(txn, gone).await?;
    check_moved(txn, known, moved).await
}

/// A table, the columns that changed there, and the new rows.
type Moved = (Arc<Table>, Vec<usize>, Vec<Vec<Value>>);

/// Triggers can also give other parents to rows.
async fn check_moved<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    known: &Known,
    moved: Vec<Moved>,
) -> Result<()> {
    for (table, columns, rows) in moved {
        check_parents(txn, known, &table, Some(&columns), &rows).await?;
    }
    Ok(())
}

/// What an update takes away from rows that refer to the table.
#[derive(Default)]
pub struct Updated(Vec<Gone>);

impl Updated {
    /// Adds what another row of the same statement takes away. All of it has to be known before
    /// other tables change: if 1 becomes 2, and 2 becomes 3, nothing becomes 3 that was 1.
    pub fn add(&mut self, other: Self) {
        for gone in other.0 {
            let mut known = self.0.iter_mut();
            let is_same = |known: &&mut Gone| {
                known.child.id == gone.child.id && known.foreign_key == gone.foreign_key
            };
            match known.find(is_same) {
                Some(known) => {
                    known.values.extend(gone.values);
                    known.new_values.extend(gone.new_values);
                }
                None => self.0.push(gone),
            }
        }
    }
}

/// Has to be called before an update. `changed` are its columns.
pub async fn before_update<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    firing: &Firing<'_>,
    table: &Arc<Table>,
    changed: &[usize],
    changes: &[Change],
) -> Result<Updated> {
    let gone = changed_values(txn, firing.known, table, changed, changes).await?;
    Ok(Updated(gone))
}

/// Changes the rows that need what the update has changed, for ON UPDATE CASCADE and SET
/// NULL, and then checks that no row needs it any more.
pub async fn after_update<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    firing: &mut Firing<'_>,
    updated: Updated,
) -> Result<()> {
    let known = firing.known;
    let mut pending = updated.0;
    let mut gone = Vec::new();
    let mut moved = Vec::new();
    let mut rounds = 0;
    // Ends, as each round only has values that changed. Only triggers could go on forever, by
    // changing them again.
    while let Some(each) = pending.pop() {
        let child = each.child.clone();
        let foreign_key = &child.foreign_keys[each.foreign_key];
        let action = foreign_key.on_update;
        if action == OnDelete::NoAction {
            gone.push(each);
            continue;
        }
        let mut changes = Vec::new();
        for (old_values, new_values) in each.values.iter().zip(&each.new_values) {
            let mut found = Vec::new();
            find_rows(txn, &child, foreign_key, old_values, &mut found).await?;
            changes.extend(found.into_iter().map(|old| {
                let mut new = old.clone();
                for (column, value) in foreign_key.columns.iter().zip(new_values) {
                    new[*column] = match action {
                        OnDelete::SetNull => Value::Null,
                        _ => value.clone(),
                    };
                }
                Change { old, new }
            }));
        }
        if changes.is_empty() {
            continue;
        }
        let columns = &foreign_key.columns;
        let triggers = firing.begin(txn, &child, Event::Update, columns).await?;
        let checks = Checks::new(txn, &child, known)?;
        let keep = triggers.has_before_row();
        let update = change::update(txn, firing, &triggers, &checks, columns, changes, keep);
        let changed = update.await?;
        firing.end(triggers);
        // Others can refer to the columns that changed.
        pending.extend(changed.updated.0);
        if keep {
            rounds += 1;
            if rounds > MAX_ROUNDS {
                return Err(Error::ChangedByTrigger(child.name.clone()));
            }
            // A trigger can keep a row as it is.
            gone.push(each);
            moved.push((child.clone(), changed.columns, changed.rows));
        }
    }
    check_gone(txn, gone).await?;
    check_moved(txn, known, moved).await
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
        let (mut values, mut new_values) = (Vec::new(), Vec::new());
        for Change { old, new } in changes {
            let old: Vec<_> = columns.iter().map(|column| old[*column].clone()).collect();
            let new = columns.iter().map(|column| {
                let value = new[*column].clone();
                table.columns[*column].stored(value)
            });
            let new = new.collect::<Result<Vec<_>>>()?;
            if !old.contains(&Value::Null) && old != new {
                values.push(old);
                new_values.push(new);
            }
        }
        gone.push(Gone {
            foreign_key: position,
            parent: table.clone(),
            values,
            new_values,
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
        ..
    } in gone
    {
        let foreign_key = &child.foreign_keys[foreign_key];
        for values in &values {
            let is_needed = rows::exists(
                txn,
                rows::start_of_keys(&child, &foreign_key.columns, values)?,
            )
            .await?;
            let key = rows::start_of_keys(&parent, &foreign_key.parent_columns, values)?;
            if is_needed && !rows::exists(txn, key).await? {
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
    let index = child
        .access_by(&foreign_key.columns)
        .ok_or(rows::NO_INDEX)?;
    let key = index.map_or(&child.primary_key, |index| &index.columns);
    let values = rows::in_order(key, &foreign_key.columns, values)?;
    let bound = Bound::Included(&values[..]);
    let mut cursor = rows::scan(txn, child, index, bound, bound, Order::Ascending).await?;
    while let Some(row) = cursor.next().await? {
        found.push(row);
    }
    Ok(())
}

fn overlaps(left: &[usize], right: &[usize]) -> bool {
    left.iter().any(|column| right.contains(column))
}
