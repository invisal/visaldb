//! `INSERT ... ON CONFLICT`: what to do with a new row if there already is one with the same
//! values in a unique index.

use std::{collections::HashSet, sync::Arc};

use super::{
    bind::{Parameters, Scope, ScopeColumns, ScopeTable},
    check::{Checks, read_computed},
    execute::{
        change,
        foreign::{self, Updated},
        triggers::{Firing, Triggers},
    },
    expression::Expression,
    plan::{Limits, assigned_columns},
    syntax::{ConflictTarget, OnConflict},
};
use crate::{
    Error, Result,
    btree::WriteTxn,
    relational::{
        KeyPart, Table, Value,
        rows::{self, Change},
    },
    store::PageStore,
};

/// How the new row is called.
const NEW_ROW: &str = "excluded";

pub struct Upsert {
    /// The unique indexes in which to look for the other row. `None` is the primary key.
    indexes: Vec<Option<usize>>,
    /// Without this, the new row is left out.
    update: Option<Update>,
}

/// The expressions use a row with the columns of the old row, and then those of the new one.
struct Update {
    /// The columns that change.
    columns: Vec<usize>,
    values: Vec<Expression>,
    filter: Option<Expression>,
}

/// What a statement did so far.
#[derive(Default)]
pub struct Progress {
    /// The keys of all rows that it added or changed.
    changed: HashSet<Vec<u8>>,
    /// What other tables may still need.
    updated: Updated,
}

impl Upsert {
    pub fn new(table: &Table, conflict: &OnConflict, parameters: Parameters<'_>) -> Result<Self> {
        let width = table.columns.len();
        let scope_table = |name, start| ScopeTable {
            name,
            start,
            width,
            columns: ScopeColumns::Table(table),
            merged: &[],
        };
        let tables = [scope_table(&table.name, 0), scope_table(NEW_ROW, width)];
        let scope = Scope {
            tables: &tables,
            parameters,
            aggregates: None,
            is_exact: false,
            applied: None,
        };
        let only_old = Scope {
            tables: &tables[..1],
            ..scope
        };
        let indexes = find_indexes(table, conflict.target.as_ref(), &only_old)?;
        let Some(update) = &conflict.update else {
            return Ok(Self {
                indexes,
                update: None,
            });
        };
        let columns = assigned_columns(table, &update.assignments)?;
        let values = columns.iter().zip(&update.assignments);
        let values =
            values.map(|(column, (_, value))| scope.assigned(value, &table.columns[*column]));
        let filter = update.filter.as_ref();
        Ok(Self {
            indexes,
            update: Some(Update {
                values: values.collect::<Result<_>>()?,
                filter: filter.map(|filter| scope.condition(filter)).transpose()?,
                columns,
            }),
        })
    }

    /// Adds a row, or does what the statement says if there is a conflict. Returns the row that
    /// is in the table now, or `None` if this changed nothing.
    pub async fn apply<S: PageStore>(
        &self,
        txn: &mut WriteTxn<'_, S>,
        firing: &mut Firing<'_>,
        triggers: (&Arc<Triggers>, Option<&Arc<Triggers>>),
        checks: &Checks<'_>,
        row: Vec<Value>,
        progress: &mut Progress,
    ) -> Result<Option<Vec<Value>>> {
        let (for_insert, for_update) = triggers;
        let table = &for_insert.table;
        // As in PostgreSQL, the row has to be valid even if it is not added.
        let row = rows::complete(txn, table, row).await?;
        checks.row(&row)?;
        let mut found = None;
        for index in &self.indexes {
            let index = index.map(|index| &table.indexes[index]);
            found = rows::find_conflict(txn, table, index, &row).await?;
            if found.is_some() {
                break;
            }
        }
        let Some(old) = found else {
            let row = rows::insert(txn, table, row).await?;
            if self.update.is_some() {
                progress.changed.insert(rows::key(table, &row));
            }
            firing.changed(for_insert, None, Some(&row))?;
            return Ok(Some(row));
        };
        let (Some(update), Some(for_update)) = (&self.update, for_update) else {
            return Ok(None);
        };
        // Otherwise the result would depend on the order of the rows.
        if progress.changed.contains(&rows::key(table, &old)) {
            return Err(Error::ChangedTwice);
        }
        let both = [old, row].concat();
        if let Some(filter) = &update.filter
            && filter.is_true(&both)? != Some(true)
        {
            return Ok(None);
        }
        let mut new = both[..table.columns.len()].to_vec();
        for (column, value) in update.columns.iter().zip(&update.values) {
            let value = value.evaluate(&both)?.into_owned();
            new[*column] = table.columns[*column].stored(value)?;
        }
        let mut old = both;
        old.truncate(table.columns.len());
        let changes = vec![Change { old, new }];
        let columns = &update.columns;
        let update = change::update(txn, firing, for_update, checks, columns, changes, true);
        let mut changed = update.await?;
        progress.updated.add(changed.updated);
        let row = changed.rows.pop();
        if let Some(row) = &row {
            progress.changed.insert(rows::key(table, row));
        }
        Ok(row)
    }

    /// Returns the columns that DO UPDATE sets, if there is one.
    pub fn updated_columns(&self) -> Option<&[usize]> {
        self.update.as_ref().map(|update| &update.columns[..])
    }
}

impl Progress {
    /// Must be called after all rows, as other rows can have what an updated one had.
    pub async fn finish<S: PageStore>(
        self,
        txn: &mut WriteTxn<'_, S>,
        firing: &mut Firing<'_>,
    ) -> Result<()> {
        foreign::after_update(txn, firing, self.updated).await
    }
}

/// Finds the unique indexes that the statement means. Without a target, these are all.
fn find_indexes(
    table: &Table,
    target: Option<&ConflictTarget>,
    scope: &Scope<'_>,
) -> Result<Vec<Option<usize>>> {
    let unique = table.indexes.iter().enumerate();
    let unique = unique.filter(|(_, index)| index.unique);
    let found: Vec<_> = match target {
        None => {
            // Nobody can choose a hidden number, so it never has a conflict.
            let is_hidden = |column: &usize| table.columns[*column].is_hidden();
            let primary = (!table.primary_key.iter().any(is_hidden)).then_some(None);
            let all = primary
                .into_iter()
                .chain(unique.map(|(position, _)| Some(position)));
            return Ok(all.collect());
        }
        Some(ConflictTarget::Constraint(name)) => {
            let is_primary = name.eq_ignore_ascii_case(&format!("{}_pkey", table.name));
            // As in PostgreSQL, a partial index is not a constraint.
            let mut unique = unique.filter(|(_, index)| {
                index.condition.is_none() && index.name.eq_ignore_ascii_case(name)
            });
            let index = unique.next().map(|(position, _)| Some(position));
            index.or(is_primary.then_some(None)).into_iter().collect()
        }
        Some(ConflictTarget::Columns { parts, condition }) => {
            let no_index = || Error::NoUniqueIndex(table.name.clone());
            let position = |part: &KeyPart| match part {
                KeyPart::Column(name) => {
                    let mut columns = table.columns.iter();
                    let found = columns.position(|column| column.is_called(name));
                    found.ok_or_else(|| Error::ColumnNotFound(name.clone()))
                }
                KeyPart::Expression(text) => {
                    let (expression, _) = read_computed(table, text)?;
                    table.position_of(&expression).ok_or_else(no_index)
                }
            };
            let mut wanted = parts.iter().map(position).collect::<Result<Vec<_>>>()?;
            wanted.sort_unstable();
            wanted.dedup();
            let has_columns = |columns: &[usize]| {
                let mut columns = columns.to_vec();
                columns.sort_unstable();
                columns == wanted
            };
            let mut limits = Limits::none(table);
            if let Some(condition) = condition {
                limits.add(&scope.condition(condition)?);
            }
            let unique = unique.filter(|(_, index)| {
                has_columns(&index.columns) && limits.has_all_rows(index, &[])
            });
            let primary = has_columns(&table.primary_key).then_some(None);
            let unique = unique.map(|(position, _)| Some(position));
            primary.into_iter().chain(unique).collect()
        }
    };
    match found.is_empty() {
        true => Err(Error::NoUniqueIndex(table.name.clone())),
        false => Ok(found),
    }
}
