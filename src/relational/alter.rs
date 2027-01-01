//! Changes of a table after it was created, besides new columns and constraints, which are in
//! `catalog`: other names, dropped columns and constraints, other types, defaults and NOT NULL.
//!
//! Rows have their columns by position, and keys the values of the primary key. So a new name
//! or default changes only the definition. A dropped column writes each row again with the
//! same key, and another type writes the whole table again with a new ID.

use std::ops::Bound;

use super::{
    Column, DefaultValue, ForeignKey, Numbering, Table, Value,
    catalog::{
        adjust_indexes, check_column, check_name_is_free, delete_all, drop_index, find_table,
        next_rows, rebuild, store, table_key,
    },
    queue, rows, sequence,
    trigger::still_needed as needed_by_trigger,
};
use crate::{
    Error, Result,
    btree::{Order, WriteTxn},
    sql::{self, Renamed},
    store::PageStore,
};

/// Gives a table another name. Its rows keep their keys, which have its ID and not its name.
pub async fn rename_table<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    new_name: &str,
) -> Result<Table> {
    let mut table = find_table(txn, name).await?;
    if new_name.is_empty() {
        return Err(Error::InvalidTable("the name is empty".into()));
    }
    let old = table.name.clone();
    if !old.eq_ignore_ascii_case(new_name) {
        check_name_is_free(txn, new_name).await?;
    }
    let renamed = Renamed::Table {
        old: &old,
        new: new_name,
    };
    table.change_texts(|text| sql::rename(text, renamed))?;
    table.name = new_name.to_owned();
    let rename = |name: &mut String| {
        if name.eq_ignore_ascii_case(&old) {
            *name = new_name.to_owned();
        }
    };
    // It can refer to itself.
    table.referenced_by.iter_mut().for_each(rename);
    (table.foreign_keys.iter_mut()).for_each(|key| rename(&mut key.parent));
    for child in &table.referenced_by {
        if *child != table.name {
            let mut child = find_table(txn, child).await?;
            (child.foreign_keys.iter_mut()).for_each(|key| rename(&mut key.parent));
            store(txn, &child).await?;
        }
    }
    for parent in parents(&table) {
        let mut parent = find_table(txn, &parent).await?;
        parent.referenced_by.iter_mut().for_each(rename);
        store(txn, &parent).await?;
    }
    sequence::rename_owner(txn, &old, new_name, None).await?;
    txn.delete(&table_key(&old)).await?;
    store(txn, &table).await?;
    Ok(table)
}

/// Gives a column another name, also in the checks and indexes that use it.
pub async fn rename_column<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    name: &str,
    new_name: &str,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    let position = visible_position(&table, name)?;
    queue::check_column_change(&table, position, Some(new_name))?;
    if new_name.is_empty() {
        return Err(Error::InvalidTable("a column name is empty".into()));
    }
    let mut others = table.columns.iter().enumerate();
    if others.any(|(other, column)| other != position && column.is_called(new_name)) {
        return Err(Error::ColumnExists(new_name.to_owned()));
    }
    let old = std::mem::replace(&mut table.columns[position].name, new_name.to_owned());
    let renamed = Renamed::Column {
        old: &old,
        new: new_name,
    };
    table.change_texts(|text| sql::rename(text, renamed))?;
    // They only have columns, after `new.` or `old.`. Functions are not changed, as in
    // PostgreSQL.
    for condition in table.triggers.iter_mut().flat_map(|t| &mut t.condition) {
        *condition = sql::rename(condition, renamed)?;
    }
    let column = Some((old.as_str(), new_name));
    sequence::rename_owner(txn, &table.name, &table.name, column).await?;
    store(txn, &table).await?;
    Ok(table)
}

/// Drops a column, with the indexes, checks and foreign keys that use it. If a foreign key of
/// another table refers to it, or a trigger names it, this is an error, or with `cascade` that
/// one is dropped too.
///
/// If this fails, the transaction must not be committed.
pub async fn drop_column<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    name: &str,
    cascade: bool,
) -> Result<Table> {
    let old = find_table(txn, table_name).await?;
    old.refuse_series("drop a column")?;
    old.refuse_queue("drop a column")?;
    let position = visible_position(&old, name)?;
    let column_name = old.columns[position].name.clone();
    if old.primary_key.contains(&position) {
        let reason = format!("dropping column {column_name:?}, which is in the primary key");
        return Err(Error::Unsupported(reason));
    }
    if old.visible_columns().len() == 1 {
        return Err(Error::Unsupported("a table without columns".into()));
    }
    let mut table = old.clone();
    let still_needed = |foreign_key: &ForeignKey| {
        Err(Error::StillNeeded {
            name: column_name.clone(),
            foreign_key: foreign_key.name.clone(),
        })
    };
    let shift = |position_in: &mut usize| {
        if *position_in > position {
            *position_in -= 1;
        }
    };

    let mut triggers = Vec::new();
    for mut trigger in std::mem::take(&mut table.triggers) {
        if !sql::trigger_uses(&old, &trigger, position)? {
            trigger.update_columns.iter_mut().for_each(shift);
            triggers.push(trigger);
        } else if !cascade {
            return Err(needed_by_trigger(&column_name, &trigger, &old));
        }
    }
    table.triggers = triggers;

    // Foreign keys of other tables to this one.
    for child_name in &old.referenced_by {
        if child_name.eq_ignore_ascii_case(&old.name) {
            continue; // Below, with its own.
        }
        let mut child = find_table(txn, child_name).await?;
        let needs = |key: &ForeignKey| key.is_to(&old) && key.parent_columns.contains(&position);
        if let Some(key) = child.foreign_keys.iter().find(|key| needs(key)) {
            if !cascade {
                return still_needed(key);
            }
            child.foreign_keys.retain(|key| !needs(key));
            adjust_indexes(txn, &mut child).await?;
        }
        for key in child.foreign_keys.iter_mut().filter(|key| key.is_to(&old)) {
            key.parent_columns.iter_mut().for_each(shift);
        }
        if !child.foreign_keys.iter().any(|key| key.is_to(&old)) {
            table.referenced_by.retain(|each| each != child_name);
        }
        store(txn, &child).await?;
    }

    // Its own foreign keys, also those to itself.
    let parents_before = parents(&table);
    let mut kept = Vec::new();
    for key in std::mem::take(&mut table.foreign_keys) {
        let is_to_itself = key.is_to(&old);
        if is_to_itself && key.parent_columns.contains(&position) && !cascade {
            return still_needed(&key);
        }
        let uses = key.columns.contains(&position)
            || is_to_itself && key.parent_columns.contains(&position);
        if !uses {
            kept.push(key);
        }
    }
    table.foreign_keys = kept;
    for parent in parents_before {
        if parents(&table).contains(&parent) {
            continue;
        }
        if parent.eq_ignore_ascii_case(&old.name) {
            table.referenced_by.retain(|each| *each != old.name);
        } else {
            let mut parent = find_table(txn, &parent).await?;
            parent.referenced_by.retain(|each| *each != old.name);
            store(txn, &parent).await?;
        }
    }

    // Indexes and checks.
    let mut indexes = Vec::new();
    for index in std::mem::take(&mut table.indexes) {
        let uses = index.used_columns(&old).any(|used| *used == position);
        match uses {
            true => delete_all(txn, index.id).await?,
            false => indexes.push(index),
        }
    }
    table.indexes = indexes;
    let mut searches = Vec::new();
    for search in std::mem::take(&mut table.searches) {
        let uses = search
            .index
            .used_columns(&old)
            .any(|used| *used == position);
        match uses {
            true => delete_all(txn, search.index.id).await?,
            false => searches.push(search),
        }
    }
    table.searches = searches;
    let mut checks = Vec::new();
    for check in std::mem::take(&mut table.checks) {
        let condition = sql::read_condition(&old, &check.condition)?;
        let mut used = vec![false; old.columns.len()];
        condition.find_columns(&mut used);
        if !used[position] {
            checks.push(check);
        }
    }
    table.checks = checks;

    table.columns.remove(position);
    table.primary_key.iter_mut().for_each(shift);
    table.index_columns_mut().for_each(shift);
    for key in &mut table.foreign_keys {
        key.columns.iter_mut().for_each(shift);
        if key.is_to(&old) {
            key.parent_columns.iter_mut().for_each(shift);
        }
    }
    let mut table = table.rebind()?;

    let mut last_key = None;
    loop {
        let batch = next_rows(txn, &old, &mut last_key).await?;
        if batch.is_empty() {
            break;
        }
        for mut row in batch {
            row.remove(position);
            rows::rewrite(txn, &table, row).await?;
        }
    }
    adjust_indexes(txn, &mut table).await?;
    store(txn, &table).await?;
    Ok(table)
}

/// Lets a column be NULL, or not any more. The latter fails if a row has NULL in it.
pub async fn set_not_null<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    name: &str,
    not_null: bool,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    table.refuse_series("change whether a column can be NULL")?;
    table.refuse_queue("change whether a column can be NULL")?;
    let position = visible_position(&table, name)?;
    let column_name = table.columns[position].name.clone();
    if !not_null && table.primary_key.contains(&position) {
        let reason = format!("column {column_name:?} is in the primary key, so it is NOT NULL");
        return Err(Error::InvalidTable(reason));
    }
    if not_null && !table.columns[position].not_null {
        let mut cursor = rows::scan(
            txn,
            &table,
            None,
            Bound::Unbounded,
            Bound::Unbounded,
            Order::Ascending,
        )
        .await?;
        while let Some(row) = cursor.next().await? {
            if row[position] == Value::Null {
                return Err(Error::NullNotAllowed(column_name));
            }
        }
    }
    table.columns[position].not_null = not_null;
    store(txn, &table).await?;
    Ok(table)
}

/// Gives a column another default for new rows. Without one, it is NULL. Rows that are
/// stored already keep their values.
pub async fn set_default<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    name: &str,
    default: Option<DefaultValue>,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    let position = visible_position(&table, name)?;
    queue::check_column_change(&table, position, None)?;
    let column = &mut table.columns[position];
    match column.numbering {
        Numbering::None => {}
        // As in PostgreSQL, where the numbers come from the default.
        Numbering::IfMissing | Numbering::Serial if default.is_none() => {
            column.numbering = Numbering::None;
        }
        Numbering::IfMissing | Numbering::Always | Numbering::Serial => {
            let reason = format!(
                "another default for column {:?}, which has numbers",
                column.name
            );
            return Err(Error::Unsupported(reason));
        }
    }
    column.default = default.unwrap_or_default();
    check_column(column)?;
    store(txn, &table).await?;
    Ok(table)
}

/// Gives a column another type, or another limit, and writes all rows again with the values
/// that `convert` returns for it. It gets the old row.
///
/// If this fails, for example because a value does not fit, the transaction must not be
/// committed.
pub async fn change_column<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    name: &str,
    mut column: Column,
    mut convert: impl FnMut(&[Value]) -> Result<Value>,
) -> Result<Table> {
    let old = find_table(txn, table_name).await?;
    old.refuse_series("change the type of a column")?;
    old.refuse_queue("change the type of a column")?;
    let position = visible_position(&old, name)?;
    let before = &old.columns[position];
    column.name.clone_from(&before.name);
    column.numbering = before.numbering;
    column.unknown.clone_from(&before.unknown);
    let is_integer = before.column_type.is_integer() && column.column_type.is_integer();
    if !is_integer && (column.column_type, column.size) != (before.column_type, before.size) {
        let mut keys = old.foreign_keys.iter().map(|key| &key.columns);
        let mut is_in_key = keys.any(|columns| columns.contains(&position));
        for child in &old.referenced_by {
            let child = match child.eq_ignore_ascii_case(&old.name) {
                true => old.clone(),
                false => find_table(txn, child).await?,
            };
            let mut keys = child.foreign_keys.iter().filter(|key| key.is_to(&old));
            is_in_key |= keys.any(|key| key.parent_columns.contains(&position));
        }
        if is_in_key {
            let reason = format!(
                "another type for column {:?}, which is in a foreign key",
                before.name
            );
            return Err(Error::Unsupported(reason));
        }
    }
    for trigger in &old.triggers {
        if sql::trigger_uses(&old, trigger, position)? {
            return Err(needed_by_trigger(&before.name, trigger, &old));
        }
    }
    check_column(&mut column)?;
    let mut new = old.clone();
    new.columns[position] = column;
    let new = new.rebind()?;
    rebuild(txn, &old, new, |mut row| {
        row[position] = convert(&row)?;
        Ok(row)
    })
    .await
}

/// Drops a check, foreign key or unique constraint. A unique constraint is an index, which a
/// foreign key can need.
///
/// If this fails, the transaction must not be committed.
pub async fn drop_constraint<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    name: &str,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    let is_called = |each: &str| each.eq_ignore_ascii_case(name);
    if let Some(position) = table.checks.iter().position(|check| is_called(&check.name)) {
        table.checks.remove(position);
        store(txn, &table).await?;
        return Ok(table);
    }
    if let Some(position) = table
        .foreign_keys
        .iter()
        .position(|key| is_called(&key.name))
    {
        let key = table.foreign_keys.remove(position);
        if !parents(&table).iter().any(|parent| is_parent(parent, &key)) {
            if key.is_to(&table) {
                table.referenced_by.retain(|each| *each != table.name);
            } else {
                let mut parent = find_table(txn, &key.parent).await?;
                parent.referenced_by.retain(|each| *each != table.name);
                store(txn, &parent).await?;
            }
        }
        adjust_indexes(txn, &mut table).await?;
        store(txn, &table).await?;
        return Ok(table);
    }
    let mut indexes = table.indexes.iter();
    if indexes.any(|index| index.unique && !index.is_automatic && is_called(&index.name)) {
        drop_index(txn, name).await?;
        return find_table(txn, table_name).await;
    }
    if is_called(&format!("{}_pkey", table.name)) {
        return Err(Error::Unsupported("dropping a primary key".into()));
    }
    Err(Error::ConstraintNotFound(name.to_owned()))
}

/// Gives a check, foreign key or unique constraint another name.
pub async fn rename_constraint<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    name: &str,
    new_name: &str,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    let is_called = |each: &str| each.eq_ignore_ascii_case(name);
    if new_name.is_empty() || (!is_called(new_name) && table.has_constraint(new_name)) {
        let reason =
            format!("constraint {new_name:?} needs a name that the table does not have yet");
        return Err(Error::InvalidTable(reason));
    }
    if let Some(check) = table.checks.iter_mut().find(|check| is_called(&check.name)) {
        check.name = new_name.to_owned();
        table.checks.sort_by(|a, b| a.name.cmp(&b.name));
    } else if let Some(key) = (table.foreign_keys.iter_mut()).find(|key| is_called(&key.name)) {
        key.name = new_name.to_owned();
    } else if let Some(index) = (table.indexes.iter_mut())
        .find(|index| index.unique && !index.is_automatic && is_called(&index.name))
    {
        // It is an index too, and those share their names with tables.
        if !is_called(new_name) {
            check_name_is_free(txn, new_name).await?;
        }
        index.name = new_name.to_owned();
    } else {
        return Err(Error::ConstraintNotFound(name.to_owned()));
    }
    store(txn, &table).await?;
    Ok(table)
}

/// Returns the position of a column that users can see.
fn visible_position(table: &Table, name: &str) -> Result<usize> {
    let found = table
        .visible_columns()
        .iter()
        .position(|column| column.is_called(name));
    found.ok_or_else(|| Error::ColumnNotFound(name.to_owned()))
}

/// Returns the names of the tables that the foreign keys of a table refer to, each once.
fn parents(table: &Table) -> Vec<String> {
    let mut parents: Vec<String> = Vec::new();
    for key in &table.foreign_keys {
        if !parents
            .iter()
            .any(|parent| parent.eq_ignore_ascii_case(&key.parent))
        {
            parents.push(key.parent.clone());
        }
    }
    parents
}

fn is_parent(parent: &str, key: &ForeignKey) -> bool {
    parent.eq_ignore_ascii_case(&key.parent)
}
