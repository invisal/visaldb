//! CHECK: conditions that no row of a table may break. A row for which one is NULL is fine.

use std::{ops::Bound, sync::Arc};

use super::{
    bind::{Inputs, Parameters, Scope, ScopeColumns, ScopeTable},
    expression::Expression,
    parse::parse_condition,
    prepared::Known,
    syntax::{self, CheckDefinition},
};
use crate::{
    Error, Result,
    btree::{Order, WriteTxn},
    relational::{
        self, Check, Table, Timestamp, Type, Value,
        rows::{self, Change},
    },
    store::PageStore,
};

/// The conditions of a table, for the rows of one statement.
pub struct Checks<'t> {
    table: &'t Table,
    conditions: Vec<(&'t str, Expression)>,
}

impl<'t> Checks<'t> {
    pub fn new<S: PageStore>(
        txn: &WriteTxn<'_, S>,
        table: &'t Table,
        known: &Known,
    ) -> Result<Self> {
        let conditions = table.checks.iter().map(|check| {
            let condition: Arc<_> = known.condition(&check.condition)?;
            Ok((
                check.name.as_str(),
                bind(txn.started().into(), table, &condition)?,
            ))
        });
        Ok(Self {
            table,
            conditions: conditions.collect::<Result<_>>()?,
        })
    }

    /// Fails if a condition is false for the row, which must be as the table stores it.
    pub fn row(&self, row: &[Value]) -> Result<()> {
        for (name, condition) in &self.conditions {
            if condition.is_true(row)? == Some(false) {
                return Err(Error::CheckFailed {
                    check: (*name).to_owned(),
                    table: self.table.name.clone(),
                });
            }
        }
        Ok(())
    }

    /// Checks the new rows of an update of the columns `changed`.
    pub fn changes(&self, changed: &[usize], changes: &mut [Change]) -> Result<()> {
        if self.conditions.is_empty() {
            return Ok(());
        }
        for Change { new, .. } in changes {
            for column in changed {
                let value = std::mem::replace(&mut new[*column], Value::Null);
                new[*column] = self.table.columns[*column].stored(value)?;
            }
            self.row(new)?;
        }
        Ok(())
    }
}

/// Reads the condition of a partial index.
pub(crate) fn read_condition(table: &Table, text: &str) -> Result<Expression> {
    bind(Timestamp::default(), table, &parse_condition(text)?)
}

/// Reads an expression of an index. Also returns its type.
pub(crate) fn read_computed(table: &Table, text: &str) -> Result<(Expression, Type)> {
    let expression = parse_condition(text)?;
    let bind = |scope: &Scope<'_>| scope.typed(&expression);
    match with_scope(Timestamp::default(), table, bind)? {
        (expression, Some(found)) => Ok((expression, found)),
        (_, None) => Err(Error::InvalidTable(format!("{text} has no type"))),
    }
}

/// Reads an expression over a row of the table, such as USING of ALTER COLUMN TYPE.
pub(crate) fn read_value(
    now: Timestamp,
    table: &Table,
    expression: &syntax::Expression,
) -> Result<Expression> {
    with_scope(now, table, |scope| scope.typed(expression)).map(|(expression, _)| expression)
}

/// Fails if a row of the table breaks one of its checks.
pub async fn check_all<S: PageStore>(txn: &WriteTxn<'_, S>, table: &Table) -> Result<()> {
    if table.checks.is_empty() {
        return Ok(());
    }
    let checks = Checks::new(txn, table, &Known::default())?;
    let mut cursor = rows::scan(
        txn,
        table,
        None,
        Bound::Unbounded,
        Bound::Unbounded,
        Order::Ascending,
    )
    .await?;
    while let Some(row) = cursor.next().await? {
        checks.row(&row)?;
    }
    Ok(())
}

/// Conditions can use the columns of the table. `now` is the current time.
fn bind(now: Timestamp, table: &Table, condition: &syntax::Expression) -> Result<Expression> {
    with_scope(now, table, |scope| scope.condition(condition))
}

fn with_scope<T>(
    now: Timestamp,
    table: &Table,
    bind: impl FnOnce(&Scope<'_>) -> Result<T>,
) -> Result<T> {
    let tables = [ScopeTable {
        name: &table.name,
        start: 0,
        width: table.columns.len(),
        columns: ScopeColumns::Table(table),
        merged: &[],
    }];
    let scope = Scope {
        tables: &tables,
        parameters: Parameters::Values(Inputs {
            now,
            ..Inputs::default()
        }),
        aggregates: None,
        is_exact: false,
        applied: None,
    };
    bind(&scope)
}

/// Adds a condition to a table, whose rows must all meet it already. If this fails, the
/// transaction must not be committed.
pub async fn add<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    new: &CheckDefinition,
) -> Result<()> {
    let table = relational::find_table(txn, table_name).await?;
    // Also finds mistakes, such as a column that is not there.
    let condition = bind(txn.started().into(), &table, &new.condition)?;
    let check = Check {
        name: match &new.name {
            Some(name) => name.clone(),
            None => default_name(&table, &condition),
        },
        condition: new.text.clone(),
        unknown: relational::UnknownFields::default(),
    };
    let table = relational::add_check(txn, table_name, check).await?;
    check_all(txn, &table).await
}

/// Returns the name that PostgreSQL would choose. It has the column if there is only one.
fn default_name(table: &Table, condition: &Expression) -> String {
    let mut used = vec![false; table.columns.len()];
    condition.find_columns(&mut used);
    let mut used = table.columns.iter().zip(used).filter(|(_, used)| *used);
    let start = match (used.next(), used.next()) {
        (Some((column, _)), None) => format!("{}_{}_check", table.name, column.name),
        _ => format!("{}_check", table.name),
    };
    let numbered = (1..).map(|number| format!("{start}{number}"));
    let mut names = std::iter::once(start.clone()).chain(numbered);
    let name = names.find(|name| !table.has_constraint(name));
    name.expect("there are more names than constraints")
}
