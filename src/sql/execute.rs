use super::{
    QueryResult,
    bind::Scope,
    expression::Expression,
    plan::{Part, SelectPlan, Source, plan_delete, plan_select, plan_update},
    syntax::{CreateIndex, CreateTable, Delete, Insert, Select, Statement, Update},
};
use crate::{
    Error, Result,
    btree::{Reader, WriteTxn},
    relational::{self, Column, Value, find_table, rows},
    store::PageStore,
};

/// Runs a statement in a transaction. If this fails, it may have changed some rows
/// already, so the transaction must not be committed.
pub async fn run<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    statement: &Statement,
    parameters: &[Value],
) -> Result<QueryResult> {
    match statement {
        Statement::Select(query) => select(txn, query, parameters).await,
        Statement::Explain(statement) => explain(txn, statement, parameters).await,
        Statement::Insert(statement) => insert(txn, statement, parameters).await,
        Statement::Update(statement) => update(txn, statement, parameters).await,
        Statement::Delete(statement) => delete(txn, statement, parameters).await,
        Statement::CreateTable(statement) => create_table(txn, statement, parameters).await,
        Statement::CreateIndex(statement) => create_index(txn, statement).await,
        Statement::Begin | Statement::Commit | Statement::Rollback => Err(Error::Unsupported(
            "BEGIN and COMMIT without a connection".into(),
        )),
    }
}

pub async fn select(
    reader: &impl Reader,
    select: &Select,
    parameters: &[Value],
) -> Result<QueryResult> {
    let plan = plan_select(reader, select, parameters).await?;
    run_select(reader, &plan).await
}

/// Describes how the rows for a statement would be found, without running it.
pub async fn explain(
    reader: &impl Reader,
    statement: &Statement,
    parameters: &[Value],
) -> Result<QueryResult> {
    let plan = match statement {
        Statement::Select(select) => plan_select(reader, select, parameters).await?,
        Statement::Update(update) => plan_update(reader, update, parameters).await?,
        Statement::Delete(delete) => plan_delete(reader, delete, parameters).await?,
        _ => return Err(Error::Unsupported("EXPLAIN for this statement".into())),
    };
    let lines = plan.describe().into_iter();
    Ok(QueryResult {
        columns: vec!["plan".to_owned()],
        rows: lines.map(|line| vec![Value::Text(line)]).collect(),
        changes: 0,
    })
}

pub async fn run_select(reader: &impl Reader, plan: &SelectPlan) -> Result<QueryResult> {
    let mut output = Output::new(plan);
    match &plan.source {
        None => {
            if plan.matches(&[])? {
                output.add(&mut [])?;
            }
        }
        Some(Source { table, parts }) => {
            let mut row = vec![Value::Null; table.columns.len()];
            for (position, part) in parts.iter().enumerate() {
                // Each row is returned by the first part that it belongs to. The ranges
                // of a part can have rows that belong only to other parts.
                let matches = |row: &[Value]| {
                    Ok(plan.matches(row)?
                        && !is_in_any(&parts[..position], row)?
                        && is_in_any(std::slice::from_ref(part), row)?)
                };
                let columns = &part.access.columns;
                for range in &part.access.ranges {
                    let (start, end) = (range.start(), range.end());
                    match part.access.index {
                        None => {
                            let mut cursor = rows::scan(reader, table, start, end).await?;
                            while cursor.next_match(columns, &mut row, matches).await? {
                                output.add(&mut row)?;
                            }
                        }
                        Some(index) => {
                            let index = &table.indexes[index];
                            let cursor = rows::scan_index(reader, table, index, start, end);
                            let mut cursor = cursor.await?;
                            while cursor.next_match(columns, &mut row, matches).await? {
                                output.add(&mut row)?;
                            }
                        }
                    }
                }
            }
        }
    }
    let names = plan.outputs.iter().map(|output| output.name.clone());
    Ok(QueryResult {
        columns: names.collect(),
        rows: output.rows,
        changes: 0,
    })
}

fn is_in_any(parts: &[Part], row: &[Value]) -> Result<bool> {
    for part in parts {
        let is_in = match &part.condition {
            Some(condition) => condition.is_true(row)? == Some(true),
            None => true,
        };
        if is_in {
            return Ok(true);
        }
    }
    Ok(false)
}

impl SelectPlan {
    fn matches(&self, row: &[Value]) -> Result<bool> {
        match &self.filter {
            Some(filter) => Ok(filter.is_true(row)? == Some(true)),
            None => Ok(true),
        }
    }
}

/// Collects the rows of the result.
struct Output<'p> {
    plan: &'p SelectPlan,
    /// For each column of the result, the column of the table if its value can be
    /// moved instead of copied, because nothing after it needs it.
    moved: Vec<Option<usize>>,
    rows: Vec<Vec<Value>>,
}

impl<'p> Output<'p> {
    fn new(plan: &'p SelectPlan) -> Self {
        let width = plan.source.as_ref().map_or(0, |s| s.table.columns.len());
        let mut used = vec![false; width];
        let from_last = plan.outputs.iter().rev().map(|output| {
            let moved = match output.expression {
                Expression::Column(column) if !used[column] => Some(column),
                _ => None,
            };
            output.expression.find_columns(&mut used);
            moved
        });
        let mut moved: Vec<_> = from_last.collect();
        moved.reverse();
        Self {
            plan,
            moved,
            rows: Vec::new(),
        }
    }

    fn add(&mut self, row: &mut [Value]) -> Result<()> {
        let mut values = Vec::with_capacity(self.moved.len());
        for (output, moved) in self.plan.outputs.iter().zip(&self.moved) {
            values.push(match moved {
                Some(column) => std::mem::replace(&mut row[*column], Value::Null),
                None => output.expression.evaluate(row)?.into_owned(),
            });
        }
        self.rows.push(values);
        Ok(())
    }
}

async fn insert<S: PageStore>(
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

async fn update<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    update: &Update,
    parameters: &[Value],
) -> Result<QueryResult> {
    let plan = plan_update(txn, update, parameters).await?;
    // All rows are found before the first one changes. Otherwise a row that moves in
    // an index could be found again.
    let found = run_select(txn, &plan).await?.rows;
    let Some(Source { table, .. }) = &plan.source else {
        return Ok(QueryResult::default());
    };
    let changes = found.len() as u64;
    let key_length = table.primary_key.len();

    let names = update.assignments.iter().map(|(name, _)| name);
    let assigned = table.positions(&names.collect::<Vec<_>>())?;
    let unique = table.indexes.iter().filter(|index| index.unique);
    let mut unique = unique.flat_map(|index| &index.columns);
    let changes_key = assigned
        .iter()
        .any(|column| table.primary_key.contains(column))
        || unique.any(|column| assigned.contains(column));
    if changes_key && changes > 1 {
        // With `SET id = id + 1`, a row can get the key that another one still has. So
        // take them all out first.
        for row in &found {
            rows::delete(txn, table, &row[..key_length]).await?;
        }
        for mut row in found {
            rows::insert(txn, table, row.split_off(key_length)).await?;
        }
    } else {
        for mut row in found {
            let new = row.split_off(key_length);
            rows::update(txn, table, &row, new).await?;
        }
    }
    Ok(QueryResult {
        changes,
        ..QueryResult::default()
    })
}

async fn delete<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    delete: &Delete,
    parameters: &[Value],
) -> Result<QueryResult> {
    let plan = plan_delete(txn, delete, parameters).await?;
    let found = run_select(txn, &plan).await?.rows;
    if let Some(Source { table, .. }) = &plan.source {
        for key in &found {
            rows::delete(txn, table, key).await?;
        }
    }
    Ok(QueryResult {
        changes: found.len() as u64,
        ..QueryResult::default()
    })
}

async fn create_table<S: PageStore>(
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

async fn create_index<S: PageStore>(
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
