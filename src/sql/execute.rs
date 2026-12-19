use std::ops::Bound;

use super::{
    QueryResult,
    bind::{Output, Scope},
    expression::Expression,
    syntax::{CreateIndex, CreateTable, Insert, Select},
};
use crate::{
    Error, Result,
    btree::{Reader, WriteTxn},
    relational::{self, Column, Table, Value, find_table, rows},
    store::PageStore,
};

/// How to run a SELECT.
///
/// ```text
/// outputs             calculates the columns of the result
///   filter            keeps the rows where this is true
///     table           reads all rows, or one empty row without a table
/// ```
struct SelectPlan {
    table: Option<Table>,
    filter: Option<Expression>,
    outputs: Vec<Output>,
}

pub async fn select(
    reader: &impl Reader,
    select: Select,
    parameters: &[Value],
) -> Result<QueryResult> {
    let plan = plan_select(reader, select, parameters).await?;
    let mut rows = Vec::new();
    match &plan.table {
        None => plan.add_row(&[], &mut rows)?,
        Some(table) => {
            let all = Bound::Unbounded;
            let mut cursor = rows::scan(reader, table, all, all).await?;
            while let Some(row) = cursor.next().await? {
                plan.add_row(&row, &mut rows)?;
            }
        }
    }
    let columns = plan.outputs.into_iter();
    Ok(QueryResult {
        columns: columns.map(|output| output.name).collect(),
        rows,
        changes: 0,
    })
}

async fn plan_select(
    reader: &impl Reader,
    select: Select,
    parameters: &[Value],
) -> Result<SelectPlan> {
    let table = match &select.from {
        Some(from) => Some(find_table(reader, &from.name).await?),
        None => None,
    };
    let name = select.from.as_ref();
    let name = name.map_or("", |from| from.alias.as_ref().unwrap_or(&from.name));
    let scope = Scope {
        table: table.as_ref().map(|table| (table, name)),
        parameters,
    };
    let outputs = scope.outputs(select.items)?;
    let filter = select.filter.as_ref();
    let filter = filter.map(|filter| scope.condition(filter)).transpose()?;
    Ok(SelectPlan {
        table,
        filter,
        outputs,
    })
}

impl SelectPlan {
    /// Adds the result for a row of the table, if there is one.
    fn add_row(&self, row: &[Value], rows: &mut Vec<Vec<Value>>) -> Result<()> {
        if let Some(filter) = &self.filter
            && filter.is_true(row)? != Some(true)
        {
            return Ok(());
        }
        let outputs = self.outputs.iter();
        let values = outputs.map(|output| Ok(output.expression.evaluate(row)?.into_owned()));
        rows.push(values.collect::<Result<_>>()?);
        Ok(())
    }
}

pub async fn insert<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    insert: &Insert,
    parameters: &[Value],
) -> Result<QueryResult> {
    let table = find_table(txn, &insert.table).await?;
    // The position in the table of each inserted value.
    let positions = match &insert.columns {
        Some(names) => table.positions(names)?,
        None => (0..table.columns.len()).collect(),
    };
    let scope = Scope {
        table: None,
        parameters,
    };
    let defaults = table.columns.iter().map(|column| column.default.clone());
    let defaults: Vec<_> = defaults.collect();
    for values in &insert.rows {
        if values.len() != positions.len() {
            return Err(Error::WrongValueCount {
                expected: positions.len(),
                found: values.len(),
            });
        }
        let mut row = defaults.clone();
        for (position, value) in positions.iter().zip(values) {
            row[*position] = scope.expression(value)?.evaluate(&[])?.into_owned();
        }
        rows::insert(txn, &table, row).await?;
    }
    Ok(QueryResult {
        changes: insert.rows.len() as u64,
        ..QueryResult::default()
    })
}

pub async fn create_table<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    create: &CreateTable,
    parameters: &[Value],
) -> Result<QueryResult> {
    let scope = Scope {
        table: None,
        parameters,
    };
    let columns = create.columns.iter().map(|column| {
        let default = match &column.default {
            Some(default) => scope.expression(default)?.evaluate(&[])?.into_owned(),
            None => Value::Null,
        };
        Ok(Column {
            name: column.name.clone(),
            column_type: column.column_type,
            not_null: column.not_null,
            default,
        })
    });
    let columns = columns.collect::<Result<_>>()?;
    match relational::create_table(txn, &create.name, columns, &names(&create.primary_key)).await {
        Err(Error::TableExists(_)) if create.if_not_exists => return Ok(QueryResult::default()),
        result => result?,
    };
    for unique in &create.unique {
        let default_name = || format!("{}_{}_key", create.name, unique.columns.join("_"));
        let name = unique.name.clone().unwrap_or_else(default_name);
        relational::create_index(txn, &name, &create.name, &names(&unique.columns), true).await?;
    }
    Ok(QueryResult::default())
}

pub async fn create_index<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    create: &CreateIndex,
) -> Result<QueryResult> {
    let columns = names(&create.columns);
    let result =
        relational::create_index(txn, &create.name, &create.table, &columns, create.unique).await;
    match result {
        Err(Error::IndexExists(_)) if create.if_not_exists => {}
        result => {
            result?;
        }
    }
    Ok(QueryResult::default())
}

fn names(names: &[String]) -> Vec<&str> {
    names.iter().map(String::as_str).collect()
}
