//! Changes rows, together with the triggers for each of them.
//!
//! Without a trigger BEFORE a row, all rows change at once, so that they can take over keys from
//! each other. With one, they change one after the other, as in PostgreSQL: the function sees
//! what happened to the rows before.

use std::sync::Arc;

use super::{
    foreign::{self, Updated},
    triggers::{Firing, Triggers},
};
use crate::{
    Error, Result,
    btree::WriteTxn,
    relational::{
        Table, Value,
        rows::{self, Change},
    },
    sql::check::Checks,
    store::PageStore,
};

/// Runs the triggers BEFORE a row is added. Returns `None` if one of them leaves it out.
pub async fn before_insert<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    firing: &Firing<'_>,
    triggers: &Triggers,
    mut row: Vec<Value>,
) -> Result<Option<Vec<Value>>> {
    if !triggers.has_before_row() {
        return Ok(Some(row));
    }
    let table = &triggers.table;
    // The function can already use the number of the row.
    rows::set_number(txn, table, &mut row).await?;
    let mut new = Some(stored(table, row)?);
    if !firing.before(txn, triggers, None, &mut new).await? {
        return Ok(None);
    }
    if let (Some(column), Some(row)) = (table.numbered_column(), &new)
        && row[table.primary_key[0]] == Value::Null
    {
        // Otherwise it would get another number, which the function did not see.
        return Err(Error::NullNotAllowed(column.name.clone()));
    }
    Ok(new)
}

/// What an update did.
pub struct Changed {
    pub count: u64,
    /// The columns that can have new values.
    pub columns: Vec<usize>,
    /// The new rows, if the caller wants them.
    pub rows: Vec<Vec<Value>>,
    /// What other tables may still need.
    pub updated: Updated,
}

/// Updates rows. `assigned` are the columns that the statement sets, but a trigger can change
/// others too. If the table has triggers, the old rows need all columns.
pub async fn update<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    firing: &mut Firing<'_>,
    triggers: &Arc<Triggers>,
    checks: &Checks<'_>,
    assigned: &[usize],
    mut changes: Vec<Change>,
    keep_rows: bool,
) -> Result<Changed> {
    let table = &triggers.table;
    if !triggers.has_before_row() {
        if triggers.has_before() {
            for change in &changes {
                check_same(txn, table, &change.old).await?;
            }
        }
        checks.changes(assigned, &mut changes)?;
        let mut kept = Vec::new();
        if keep_rows || triggers.has_after_row() {
            for Change { old, new } in &changes {
                let new = stored(table, new.clone())?;
                firing.changed(triggers, Some(old), Some(&new))?;
                kept.extend(keep_rows.then_some(new));
            }
        }
        let count = changes.len() as u64;
        let updated = foreign::before_update(txn, firing, table, assigned, &changes).await?;
        rows::update_all(txn, table, assigned, changes).await?;
        return Ok(Changed {
            count,
            columns: assigned.to_vec(),
            rows: kept,
            updated,
        });
    }

    let mut all = Changed {
        count: 0,
        columns: assigned.to_vec(),
        rows: Vec::new(),
        updated: Updated::default(),
    };
    for Change { old, new } in changes {
        let mut new = Some(stored(table, new)?);
        if !firing.before(txn, triggers, Some(&old), &mut new).await? {
            continue;
        }
        let Some(new) = new else { continue };
        check_same(txn, table, &old).await?;
        let mut columns = assigned.to_vec();
        let others = (0..new.len()).filter(|column| !is_same(&old[*column], &new[*column]));
        columns.extend(others.filter(|column| !assigned.contains(column)));
        for column in &columns {
            if !all.columns.contains(column) {
                all.columns.push(*column);
            }
        }
        checks.row(&new)?;
        let changes = vec![Change {
            old: old.clone(),
            new: new.clone(),
        }];
        let updated = foreign::before_update(txn, firing, table, &columns, &changes).await?;
        all.updated.add(updated);
        rows::update_all(txn, table, &columns, changes).await?;
        firing.changed(triggers, Some(&old), Some(&new))?;
        all.count += 1;
        all.rows.extend(keep_rows.then_some(new));
    }
    Ok(all)
}

/// Deletes rows, and returns those that no trigger has kept. If the table has triggers, the
/// rows need all columns.
pub async fn delete<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    firing: &mut Firing<'_>,
    triggers: &Arc<Triggers>,
    found: Vec<Vec<Value>>,
) -> Result<Vec<Vec<Value>>> {
    let table = &triggers.table;
    if !triggers.has_before_row() {
        if triggers.has_before() {
            for row in &found {
                check_same(txn, table, row).await?;
            }
        }
        rows::delete_all(txn, table, &found).await?;
        if triggers.has_after_row() {
            for row in &found {
                firing.changed(triggers, Some(row), None)?;
            }
        }
        return Ok(found);
    }
    let mut deleted = Vec::new();
    for row in found {
        if !firing.before(txn, triggers, Some(&row), &mut None).await? {
            continue;
        }
        check_same(txn, table, &row).await?;
        rows::delete_all(txn, table, std::slice::from_ref(&row)).await?;
        firing.changed(triggers, Some(&row), None)?;
        deleted.push(row);
    }
    Ok(deleted)
}

/// Fails if a trigger has changed or deleted this row after it was found.
async fn check_same<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    table: &Table,
    row: &[Value],
) -> Result<()> {
    let now = rows::find_conflict(txn, table, None, row).await?;
    let is_same_row = |now: Vec<Value>| {
        now.iter()
            .zip(row)
            .all(|(now, before)| is_same(now, before))
    };
    match now.is_some_and(is_same_row) {
        true => Ok(()),
        false => Err(Error::ChangedByTrigger(table.name.clone())),
    }
}

/// Also true for two NaN.
fn is_same(one: &Value, other: &Value) -> bool {
    one == other || one.compare(other).is_some_and(|order| order.is_eq())
}

fn stored(table: &Table, row: Vec<Value>) -> Result<Vec<Value>> {
    let values = row.into_iter().zip(&table.columns);
    values.map(|(value, column)| column.stored(value)).collect()
}
