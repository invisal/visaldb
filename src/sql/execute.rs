use std::{cmp::Ordering, collections::HashSet};

use super::{
    QueryResult,
    bind::evaluate,
    expression::Expression,
    group::Groups,
    plan::{
        Part, SelectPlan, SortKey, Source, assigned_columns, plan_delete, plan_select, plan_update,
    },
    syntax::{CreateIndex, CreateTable, Delete, Direction, Insert, Select, Statement, Update},
};
use crate::{
    Error, Result,
    btree::{Order, Reader, WriteTxn},
    relational::{
        self, Column, Value, encode_value, find_table,
        rows::{self, Change},
    },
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
    if output.is_done() {
        // LIMIT 0.
    } else if let Some(group) = &plan.group {
        let mut groups = Groups::new(group);
        read(reader, plan, &mut groups).await?;
        for row in groups.finish() {
            let mut row = row?;
            let having = group.having.as_ref();
            if having.map_or(Ok(Some(true)), |having| having.is_true(&row))? == Some(true) {
                output.add(&mut row)?;
            }
            if output.is_done() {
                break;
            }
        }
    } else {
        read(reader, plan, &mut output).await?;
    }
    let names = plan.outputs[..plan.width].iter();
    Ok(QueryResult {
        columns: names.map(|output| output.name.clone()).collect(),
        rows: output.finish(),
        changes: 0,
    })
}

/// What to do with the rows that match the condition.
trait Target {
    /// May take values out of the row.
    fn add(&mut self, row: &mut [Value]) -> Result<()>;

    /// Returns whether no more rows are needed.
    fn is_done(&self) -> bool;

    /// Adds rows of which only the number matters, if that is enough.
    fn counter(&mut self) -> Option<impl FnOnce(usize)>;
}

impl Target for Groups<'_> {
    fn add(&mut self, row: &mut [Value]) -> Result<()> {
        self.add(row)
    }

    fn is_done(&self) -> bool {
        self.is_done()
    }

    fn counter(&mut self) -> Option<impl FnOnce(usize)> {
        let only_counts = self.only_counts();
        only_counts.then_some(|count| self.add_rows(count))
    }
}

impl Target for Output<'_> {
    fn add(&mut self, row: &mut [Value]) -> Result<()> {
        self.add(row)
    }

    fn is_done(&self) -> bool {
        self.is_done()
    }

    fn counter(&mut self) -> Option<impl FnOnce(usize)> {
        None::<fn(usize)>
    }
}

/// Passes all matching rows to `output`, until it has enough.
async fn read(
    reader: &impl Reader,
    plan: &SelectPlan,
    output: &mut (impl Target + Send),
) -> Result<()> {
    let mut skip = match plan.is_direct() {
        true => plan.limit.offset,
        false => 0,
    };
    match &plan.source {
        None => {
            if skip == 0 && plan.matches(&[])? {
                output.add(&mut [])?;
            }
        }
        Some(Source { table, parts }) => {
            let mut row = vec![Value::Null; table.columns.len()];
            for (position, part) in parts.iter().enumerate() {
                // Each row is returned by the first part that it belongs to. The ranges
                // of a part can have rows that belong only to other parts.
                let is_only = parts.len() == 1 && part.condition.is_none();
                let matches = |row: &[Value]| {
                    if is_only {
                        return plan.matches(row);
                    }
                    Ok(plan.matches(row)?
                        && !is_in_any(&parts[..position], row)?
                        && is_in_any(std::slice::from_ref(part), row)?)
                };
                let access = &part.access;
                let index = access.index.map(|index| &table.indexes[index]);
                let count = access.ranges.len();
                for position in 0..count {
                    let range = match access.order {
                        Order::Ascending => &access.ranges[position],
                        Order::Descending => &access.ranges[count - 1 - position],
                    };
                    let (start, end) = (range.start(), range.end());
                    let cursor = rows::scan(reader, table, index, start, end, access.order);
                    let mut cursor = cursor.await?;
                    if plan.has_exact_ranges() {
                        skip -= cursor.skip(skip).await?;
                        if let Some(add_rows) = output.counter() {
                            add_rows(cursor.skip(usize::MAX).await?);
                            continue;
                        }
                    }
                    if skip > 0 {
                        let count_down = |_: &mut [Value]| {
                            skip -= 1;
                            Ok(skip > 0)
                        };
                        let columns = &access.skip_columns;
                        let skipping =
                            cursor.for_each_match(columns, &mut row, matches, count_down);
                        skipping.await?;
                    }
                    if skip > 0 {
                        continue;
                    }
                    let add = |row: &mut [Value]| {
                        output.add(row)?;
                        Ok(!output.is_done())
                    };
                    let reading = cursor.for_each_match(&access.columns, &mut row, matches, add);
                    reading.await?;
                    if output.is_done() {
                        return Ok(());
                    }
                }
            }
        }
    }
    Ok(())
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
    /// How many rows are needed, with those that are skipped here and not before.
    needed: Option<usize>,
    /// When sorting, rows from here on are not needed.
    last: Option<Vec<Value>>,
    /// With DISTINCT, the rows so far, encoded.
    seen: HashSet<Vec<u8>>,
}

impl<'p> Output<'p> {
    fn new(plan: &'p SelectPlan) -> Self {
        let width = match (&plan.group, &plan.source) {
            (Some(group), _) => group.width(),
            (None, Some(source)) => source.table.columns.len(),
            (None, None) => 0,
        };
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
            needed: match plan.is_direct() {
                true => plan.limit.count,
                false => plan.limit.needed(),
            },
            last: None,
            seen: HashSet::new(),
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
        if self.plan.distinct {
            let mut encoded = Vec::new();
            for value in &values {
                encode_value(&mut encoded, value);
            }
            if !self.seen.insert(encoded) {
                return Ok(());
            }
        }
        if let Some(last) = &self.last
            && compare_rows(&self.plan.sort, &values, last).is_ge()
        {
            return Ok(()); // There are enough rows before this one.
        }
        self.rows.push(values);
        if let Some(needed) = self.needed
            && !self.plan.sort.is_empty()
            && self.rows.len() >= needed.max(MIN_SORT).saturating_mul(2)
        {
            self.sort();
            self.rows.truncate(needed);
            self.last = self.rows.last().cloned();
        }
        Ok(())
    }

    /// Returns whether no more rows are needed.
    fn is_done(&self) -> bool {
        let limit = match self.plan.sort.is_empty() {
            true => self.needed,
            false => self.needed.filter(|needed| *needed == 0),
        };
        limit.is_some_and(|needed| self.rows.len() >= needed)
    }

    fn sort(&mut self) {
        // Keeps the order of equal rows, so that earlier ones stay first.
        self.rows
            .sort_by(|left, right| compare_rows(&self.plan.sort, left, right));
    }

    fn finish(mut self) -> Vec<Vec<Value>> {
        let plan = self.plan;
        if !plan.sort.is_empty() {
            self.sort();
        }
        if !plan.is_direct() {
            self.rows.truncate(self.needed.unwrap_or(usize::MAX));
            self.rows.drain(..plan.limit.offset.min(self.rows.len()));
        }
        if plan.width < plan.outputs.len() {
            self.rows
                .iter_mut()
                .for_each(|row| row.truncate(plan.width));
        }
        self.rows
    }
}

/// With a limit, rows that are too many are removed only when there are at least twice
/// as many as this, so that sorting does not happen all the time.
const MIN_SORT: usize = 500;

fn compare_rows(keys: &[SortKey], left: &[Value], right: &[Value]) -> Ordering {
    let compare = |key: &SortKey| {
        let (left, right) = (&left[key.output], &right[key.output]);
        let Direction {
            descending,
            nulls_first,
        } = key.direction;
        match (left == &Value::Null, right == &Value::Null) {
            (true, true) => Ordering::Equal,
            (true, false) if nulls_first => Ordering::Less,
            (true, false) => Ordering::Greater,
            (false, true) if nulls_first => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                let order = left.compare(right).unwrap_or(Ordering::Equal);
                if descending { order.reverse() } else { order }
            }
        }
    };
    let mut orders = keys.iter().map(compare);
    orders
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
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
            row[*position] = evaluate(value, parameters)?;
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
    let count = found.len() as u64;
    let changes = found.into_iter().map(|mut old| {
        let new = old.split_off(old.len() - table.columns.len());
        Change { old, new }
    });
    let assigned = assigned_columns(table, update)?;
    rows::update_all(txn, table, &assigned, changes.collect()).await?;
    Ok(QueryResult {
        changes: count,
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
        rows::delete_all(txn, table, &found).await?;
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
    let columns = create.columns.iter().map(|column| {
        let default = match &column.default {
            Some(default) => evaluate(default, parameters)?,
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
