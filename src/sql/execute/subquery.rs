//! Runs the subqueries of a statement.
//!
//! One that uses no column of the queries around it runs once, before the statement.
//! Others have a result for each row. The first one shows what it costs to run for one row.
//! After that, there are two faster ways, if the subquery allows it:
//!
//! - For a batch of rows, the values that it needs from them are joined with its own tables.
//!   This plans once and not for each row, and is best with an index.
//! - The results for all rows are found at once, without looking at the rows. That is done when
//!   it costs no more than the batches so far, with those that are expected. So the cost is
//!   never much more than that of the better way, without having to know it before.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
};

use super::{Given, combine::combine, join::encode_keys, run_select};
use crate::{
    Error, Result,
    btree::Reader,
    relational::{Column, Numbering, Size, Table, Type, Value, encode_equal},
    sql::{
        bind::{Context, Found, FoundResult, Inputs, OuterColumn, ResultColumn},
        expression::{Expression, List},
        plan::{
            AllAtOnce, Apply, LastWay, Relation, is_in_view, plan_all_at_once, plan_batch,
            plan_subquery,
        },
        syntax::{Subquery, Wanted},
    },
};

/// Cost of planning and starting a subquery, where 1 is the cost of reading a row.
const RUN_COST: u64 = 80;

/// The same for a batch, which has to be planned as a join.
const BATCH_COST: u64 = 400;

/// If the rows cost less than this one by one, looking for something better takes too long.
const MIN_COST: u64 = 1_200;

/// Cost of reading a row and adding it to a hash table.
const ALL_ROW_COST: u64 = 5;

/// How many results to remember.
const MAX_REMEMBERED: usize = 10_000;

/// Runs those that need no row of the statement.
pub async fn run_subqueries(
    reader: &impl Reader,
    context: &Context<'_>,
    given: Given<'_>,
) -> Result<Vec<Found>> {
    let mut found: Vec<Found> = Vec::new();
    for (position, info) in context.infos.iter().enumerate() {
        let result = match info.outer.is_empty() {
            // A function in FROM that uses the tables before it is inline too.
            _ if info.is_inline => FoundResult::Inline,
            true => {
                let inputs = Inputs {
                    parameters: given.parameters,
                    variables: given.variables,
                    subqueries: &found,
                    context: Some(context),
                    now: reader.started().into(),
                    ..Inputs::default()
                };
                run(reader, context, position, inputs).await?
            }
            false => FoundResult::ForEachRow,
        };
        found.push(Found {
            value_type: info.value_type,
            result,
        });
    }
    Ok(found)
}

/// Runs one subquery. The inputs have the values of its outer columns. This is boxed
/// because there can be others inside of it.
fn run<'a, R: Reader>(
    reader: &'a R,
    context: &'a Context<'a>,
    position: usize,
    inputs: Inputs<'a>,
) -> Pin<Box<dyn Future<Output = Result<FoundResult>> + Send + 'a>> {
    Box::pin(async move {
        Ok(run_with_cost(reader, context, position, inputs, None)
            .await?
            .0)
    })
}

async fn run_with_cost(
    reader: &impl Reader,
    context: &Context<'_>,
    position: usize,
    inputs: Inputs<'_>,
    last: Option<&LastWay>,
) -> Result<(FoundResult, u64)> {
    let is_in_view = is_in_view(context.subqueries, position);
    let inputs = Inputs {
        variables: inputs.variables.filter(|_| !is_in_view),
        ..inputs
    };
    // Those that only use columns from further out have one result for this whole run.
    let mut found = Cow::Borrowed(inputs.subqueries);
    for (inner, info) in context.infos[..position].iter().enumerate() {
        let is_inside = context.subqueries[inner].parent == Some(position);
        if !is_inside || info.outer.is_empty() || info.outer.iter().any(|each| each.level == 0) {
            continue;
        }
        let values = info.outer.iter().map(|column| inputs.outer_value(column));
        let values: Vec<_> = values.collect::<Result<_>>()?;
        let inner_inputs = Inputs {
            outer: &info.outer,
            values: Some(&values),
            ..inputs
        };
        let result = run(reader, context, inner, inner_inputs).await?;
        found.to_mut()[inner].result = result;
    }
    let inputs = Inputs {
        subqueries: &found,
        ..inputs
    };
    let subquery = &context.subqueries[position];
    if !subquery.combined.is_empty() {
        let columns = &context.infos[position].columns;
        let rows = combine(&subquery.combined, &found, columns)?;
        let cost = RUN_COST + rows.len() as u64;
        return Ok((result_rows(subquery, columns, rows), cost));
    }
    let plan = plan_subquery(reader, context.known, subquery, inputs, last).await?;
    let rows = run_select(reader, &plan, inputs).await?.rows;
    if subquery.wanted == Wanted::Rows {
        let rows = result_rows(subquery, &context.infos[position].columns, rows);
        return Ok((rows, RUN_COST + plan.rows_read()));
    }
    let count = rows.len();
    let mut values = rows.into_iter().flatten();
    let result = match subquery.wanted {
        Wanted::Exists => FoundResult::Value(Value::Boolean(count > 0)),
        Wanted::List => FoundResult::List(Arc::new(List::new(values.collect()))),
        Wanted::Value if count > 1 => return Err(Error::TooManyRows),
        Wanted::Value => FoundResult::Value(values.next().unwrap_or(Value::Null)),
        Wanted::Rows => FoundResult::ForEachRow, // Returned above.
    };
    Ok((result, RUN_COST + plan.rows_read()))
}

fn result_rows(
    subquery: &Subquery,
    columns: &[ResultColumn],
    rows: Vec<Vec<Value>>,
) -> FoundResult {
    FoundResult::Rows(Relation {
        table: Arc::new(result_table(subquery, columns)),
        rows: Some(Arc::new(rows)),
    })
}

/// Returns a definition for the rows of a query in FROM, as if it was a table. Like one
/// without a primary key, it has a hidden last column, but with nothing in it.
fn result_table(subquery: &Subquery, columns: &[ResultColumn]) -> Table {
    let mut columns: Vec<_> = (columns.iter())
        .map(|column| Column {
            name: column.name.clone(),
            // Any type will do if all values are NULL.
            column_type: column.value_type.unwrap_or(Type::Text),
            size: Size::Any,
            missing: Value::Null,
            numbering: Numbering::None,
            not_null: false,
            default: Value::Null.into(),
            unknown: crate::relational::UnknownFields::default(),
        })
        .collect();
    columns.push(Column::hidden_key());
    Table {
        id: 0,
        name: match subquery.name.is_empty() {
            true => "the query in FROM".to_owned(),
            false => subquery.name.clone(),
        },
        primary_key: vec![columns.len() - 1],
        columns,
        indexes: Vec::new(),
        searches: Vec::new(),
        computed: Vec::new(),
        foreign_keys: Vec::new(),
        checks: Vec::new(),
        triggers: Vec::new(),
        referenced_by: Vec::new(),
        series: None,
        queue: None,
        unknown: crate::relational::UnknownFields::default(),
    }
}

/// Finds the result of a subquery for each row that comes by.
pub struct ApplyStage<'p> {
    pub apply: &'p Apply,
    inputs: Inputs<'p>,
    context: &'p Context<'p>,
    /// About how many rows will come by, or 0 if nobody knows.
    rows: u64,
    state: Mutex<State>,
    /// How the subquery found its rows for the row before.
    last: LastWay,
}

#[derive(Default)]
struct State {
    /// The results so far, by the encoded arguments.
    results: HashMap<Vec<u8>, FoundResult>,
    all: All,
    runs: u64,
    /// The cost of all runs.
    spent: u64,
    no_batches: bool,
    /// The result of an aggregate for no rows, if it is known. It is the same for all.
    of_nothing: Option<FoundResult>,
}

/// The results for all rows.
#[derive(Default)]
enum All {
    #[default]
    NotPlanned,
    Planned(Box<AllAtOnce>),
    Impossible,
    Found(AllResults),
}

struct AllResults {
    keys: Vec<Expression>,
    /// `None` if there is more than one value where only one is allowed.
    results: HashMap<Vec<u8>, Option<FoundResult>>,
    /// The result for keys without rows. `None` if nobody needed it yet.
    without_rows: Option<FoundResult>,
}

impl<'p> ApplyStage<'p> {
    pub fn new(apply: &'p Apply, inputs: Inputs<'p>, rows: u64) -> Result<Self> {
        let Some(context) = inputs.context else {
            return Err(Error::Unsupported("a subquery in this place".into()));
        };
        let is_in_view = is_in_view(context.subqueries, apply.subquery);
        let inputs = Inputs {
            variables: inputs.variables.filter(|_| !is_in_view),
            ..inputs
        };
        Ok(Self {
            apply,
            inputs,
            context,
            rows,
            state: Mutex::default(),
            last: LastWay::default(),
        })
    }

    /// Sets the column with the result in each row.
    pub async fn run(&self, reader: &impl Reader, rows: &mut [Value], width: usize) -> Result<()> {
        // Only one batch is here at a time. Taking it means not to wait with a lock.
        let lock = || self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut state = std::mem::take(&mut *lock());
        let result = self.run_batch(reader, rows, width, &mut state).await;
        *lock() = state;
        result
    }

    async fn run_batch(
        &self,
        reader: &impl Reader,
        rows: &mut [Value],
        width: usize,
        state: &mut State,
    ) -> Result<()> {
        if let All::Found(all) = &state.all
            && all.without_rows.is_some()
        {
            return self.take_results(all, rows, width);
        }
        if state.results.len() > MAX_REMEMBERED {
            state.results.clear();
        }
        let mut keys = Vec::new();
        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        for row in rows.chunks_exact(width) {
            let mut key = Vec::new();
            let mut arguments = Vec::new();
            for argument in &self.apply.arguments {
                let value = argument.evaluate(row)?.into_owned();
                encode_equal(&mut key, &value);
                arguments.push(value);
            }
            if !state.results.contains_key(&key) && seen.insert(key.clone()) {
                missing.push((key.clone(), arguments));
            }
            keys.push(key);
        }
        let mut missing = missing.into_iter();
        while let Some((key, arguments)) = missing.next() {
            let result = self.find(reader, &arguments, missing.len() as u64 + 1, state);
            let result = result.await?;
            state.results.insert(key, result);
            if missing.len() > 1 {
                let found = self.find_batch(reader, missing.as_slice(), state).await?;
                if let Some(found) = found {
                    let keys = missing.map(|(key, _)| key);
                    state.results.extend(keys.zip(found));
                    break;
                }
            }
        }
        for (row, key) in rows.chunks_exact_mut(width).zip(keys) {
            self.set_result(&state.results[&key], row)?;
        }
        Ok(())
    }

    /// Sets the column in each row to one of the results that were found for all rows.
    fn take_results(&self, all: &AllResults, rows: &mut [Value], width: usize) -> Result<()> {
        let mut key = Vec::new();
        let mut arguments = Vec::new();
        for row in rows.chunks_exact_mut(width) {
            arguments.clear();
            for argument in &self.apply.arguments {
                arguments.push(argument.evaluate(row)?.into_owned());
            }
            let found = match encode_keys(&all.keys, &arguments, &mut key)? {
                true => all.results.get(&key),
                false => None,
            };
            let result = match found {
                Some(result) => result.as_ref().ok_or(Error::TooManyRows)?,
                None => all
                    .without_rows
                    .as_ref()
                    .unwrap_or(&FoundResult::ForEachRow),
            };
            self.set_result(result, row)?;
        }
        Ok(())
    }

    fn set_result(&self, result: &FoundResult, row: &mut [Value]) -> Result<()> {
        row[self.apply.column] = match (result, &self.apply.value) {
            (FoundResult::Value(value), _) => value.clone(),
            (FoundResult::List(list), Some(value)) => match list.contains(&*value.evaluate(row)?) {
                Some(contains) => Value::Boolean(contains),
                None => Value::Null,
            },
            _ => Value::Null,
        };
        Ok(())
    }

    /// Returns the result for one row. `left` is how many are still needed at least.
    async fn find(
        &self,
        reader: &impl Reader,
        arguments: &[Value],
        left: u64,
        state: &mut State,
    ) -> Result<FoundResult> {
        if let Some(average) = state.spent.checked_div(state.runs) {
            self.prepare_all(reader, left * average, state).await;
        }
        if let All::Found(all) = &state.all {
            let mut key = Vec::new();
            let has_key = encode_keys(&all.keys, arguments, &mut key)?;
            let result = all.results.get(&key).filter(|_| has_key);
            if let Some(result) = result {
                return result.clone().ok_or(Error::TooManyRows);
            }
            if let Some(result) = &all.without_rows {
                return Ok(result.clone());
            }
        }
        let inputs = Inputs {
            outer: &self.context.infos[self.apply.subquery].outer,
            values: Some(arguments),
            ..self.inputs
        };
        let last = Some(&self.last);
        let running = run_with_cost(reader, self.context, self.apply.subquery, inputs, last);
        let (result, cost) = running.await?;
        state.runs += 1;
        state.spent += cost;
        if let All::Found(all) = &mut state.all {
            all.without_rows = Some(result.clone());
        }
        Ok(result)
    }

    /// Finds the results for several rows with one run. Returns `None` if that is not possible,
    /// or not worth it.
    async fn find_batch(
        &self,
        reader: &impl Reader,
        rows: &[(Vec<u8>, Vec<Value>)],
        state: &mut State,
    ) -> Result<Option<Vec<FoundResult>>> {
        let (context, position) = (self.context, self.apply.subquery);
        let (subquery, info) = (&context.subqueries[position], &context.infos[position]);
        let count = rows.len() as u64;
        let one_by_one = count * state.spent / state.runs.max(1);
        let is_found = matches!(state.all, All::Found(_));
        if state.no_batches || is_found || one_by_one < MIN_COST {
            return Ok(None);
        }
        // One inside of it that uses columns from further out would need them for each row.
        let inner = context.subqueries[..position].iter().zip(context.infos);
        let mut inner = inner.filter(|(inner, _)| inner.parent == Some(position));
        if inner.any(|(_, info)| !info.outer.is_empty()) {
            state.no_batches = true;
            return Ok(None);
        }
        let mut columns: Vec<_> = info.outer.iter().map(OuterColumn::as_result).collect();
        columns.push(ResultColumn {
            name: "number".to_owned(),
            value_type: Some(Type::Integer),
        });
        let values = rows.iter().enumerate().map(|(number, (_, arguments))| {
            let number = Value::Integer(number as i64);
            arguments.iter().cloned().chain([number]).collect()
        });
        let values = Relation {
            table: Arc::new(result_table(subquery, &columns)),
            rows: Some(Arc::new(values.collect())),
        };
        let inputs = Inputs {
            outer: &info.outer,
            values: None,
            ..self.inputs
        };
        // An error comes again when running for one row, if that needs the same.
        let plan = plan_batch(reader, context.known, subquery, values, inputs).await;
        let Ok(Some(batch)) = plan else {
            state.no_batches = true;
            return Ok(None);
        };
        let cost = BATCH_COST + batch.plan.join_cost;
        let cheapest = cost.min(one_by_one);
        let after = self.rows.saturating_sub(state.runs + count);
        let expected = cheapest + after * cheapest / count;
        self.prepare_all(reader, expected, state).await;
        if matches!(state.all, All::Found(_)) || one_by_one <= cost {
            return Ok(None);
        }

        // It can also calculate more than what is needed for each row. If something in that is
        // an error, the statement must not fail.
        let Ok(result) = run_select(reader, &batch.plan, inputs).await else {
            state.no_batches = true;
            return Ok(None);
        };
        let mut found: Vec<Option<FoundResult>> = vec![None; rows.len()];
        let mut lists: Vec<Vec<Value>> = Vec::new();
        if subquery.wanted == Wanted::List {
            lists.resize_with(rows.len(), Vec::new);
        }
        for mut row in result.rows {
            let value = row.pop().unwrap_or(Value::Null);
            let number = match (subquery.wanted, &row[..]) {
                (Wanted::Exists, _) => &value,
                (_, [number]) => number,
                _ => &Value::Null,
            };
            let Value::Integer(number) = number else {
                state.no_batches = true;
                return Ok(None);
            };
            let number = *number as usize;
            match subquery.wanted {
                Wanted::Exists => found[number] = Some(FoundResult::Value(Value::Boolean(true))),
                Wanted::List => lists[number].push(value),
                Wanted::Value if found[number].is_none() => {
                    found[number] = Some(FoundResult::Value(value));
                }
                Wanted::Value => return Err(Error::TooManyRows),
                Wanted::Rows => return Ok(None),
            }
        }
        for (list, found) in lists.into_iter().zip(&mut found) {
            *found = Some(FoundResult::List(Arc::new(List::new(list))));
        }
        for (found, (_, arguments)) in found.iter_mut().zip(rows) {
            if found.is_some() {
                continue;
            }
            *found = Some(match (&state.of_nothing, subquery.wanted) {
                (_, Wanted::Exists) => FoundResult::Value(Value::Boolean(false)),
                (_, _) if !batch.is_aggregate => FoundResult::Value(Value::Null),
                (Some(known), _) => known.clone(),
                (None, _) => {
                    let inputs = Inputs {
                        values: Some(arguments),
                        ..inputs
                    };
                    let result = run(reader, context, position, inputs).await?;
                    state.of_nothing.insert(result).clone()
                }
            });
        }
        state.runs += count;
        state.spent += cost;
        #[cfg(test)]
        tests::BATCHES.set(tests::BATCHES.get() + 1);
        Ok(found.into_iter().collect())
    }

    /// Finds the results for all rows if this is worth it by now. `expected` is what the rows
    /// that are left would cost without this.
    async fn prepare_all(&self, reader: &impl Reader, expected: u64, state: &mut State) {
        let expected = state.spent.saturating_add(expected);
        if expected < MIN_COST {
            return;
        }
        let (context, position) = (self.context, self.apply.subquery);
        let subquery = &context.subqueries[position];
        if let All::NotPlanned = state.all {
            let inputs = Inputs {
                outer: &context.infos[position].outer,
                values: None,
                ..self.inputs
            };
            let plan = plan_all_at_once(reader, context.known, subquery, inputs).await;
            state.all = match plan {
                Ok(Some(all)) => All::Planned(Box::new(all)),
                // An error comes again when running for one row, if that needs the same.
                _ => All::Impossible,
            };
        }
        let All::Planned(all) = &state.all else {
            return;
        };
        if expected < RUN_COST + all.plan.rows_read() * ALL_ROW_COST {
            return;
        }
        let All::Planned(all) = std::mem::replace(&mut state.all, All::Impossible) else {
            return;
        };
        // This also calculates values for rows that match nothing. If one of them is an
        // error, such as a division by zero, the statement must not fail.
        if let Ok(Some(results)) = self.run_all(reader, *all, subquery.wanted).await {
            state.all = All::Found(results);
            #[cfg(test)]
            tests::ALL.set(tests::ALL.get() + 1);
        }
    }

    async fn run_all(
        &self,
        reader: &impl Reader,
        all: AllAtOnce,
        wanted: Wanted,
    ) -> Result<Option<AllResults>> {
        let rows = run_select(reader, &all.plan, self.inputs).await?.rows;
        let own_keys: Vec<_> = (0..all.keys.len()).map(Expression::Column).collect();
        let mut results = HashMap::new();
        let mut lists: HashMap<_, Vec<Value>> = HashMap::new();
        let mut key = Vec::new();
        for mut row in rows {
            if !encode_keys(&own_keys, &row, &mut key)? {
                continue; // NULL is equal to nothing.
            }
            let value = row.pop().unwrap_or(Value::Null);
            match wanted {
                Wanted::Exists if results.contains_key(&key) => {}
                Wanted::Exists => {
                    let exists = FoundResult::Value(Value::Boolean(true));
                    results.insert(key.clone(), Some(exists));
                }
                Wanted::List => match lists.get_mut(&key) {
                    Some(list) => list.push(value),
                    None => {
                        lists.insert(key.clone(), vec![value]);
                    }
                },
                Wanted::Rows => return Ok(None),
                Wanted::Value => {
                    let result = Some(FoundResult::Value(value));
                    if let Some(other) = results.insert(key.clone(), result) {
                        if all.is_aggregate {
                            // Two groups have keys that are equal but not the same, such
                            // as 0.0 and -0.0.
                            return Ok(None);
                        }
                        drop(other);
                        results.insert(key.clone(), None);
                    }
                }
            }
        }
        for (key, list) in lists {
            let list = FoundResult::List(Arc::new(List::new(list)));
            results.insert(key, Some(list));
        }
        let without_rows = match wanted {
            Wanted::Exists => Some(FoundResult::Value(Value::Boolean(false))),
            Wanted::List => Some(FoundResult::List(Arc::new(List::new(Vec::new())))),
            // COUNT is 0 then, so this is not always NULL.
            Wanted::Value if all.is_aggregate => None,
            Wanted::Value => Some(FoundResult::Value(Value::Null)),
            Wanted::Rows => return Ok(None),
        };
        Ok(Some(AllResults {
            keys: all.keys,
            results,
            without_rows,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use crate::{
        Database,
        relational::Value,
        sql::plan::tests::{AGAIN, EACH_TIME},
        store::{MAIN_BRANCH, MemoryStore},
        test_util::{Random, run},
    };

    thread_local! {
        /// How often the results for a batch, and those for all rows, were found.
        pub static BATCHES: Cell<usize> = const { Cell::new(0) };
        pub static ALL: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn every_way_to_run_a_subquery_gives_the_same_results() {
        let db = Database::new(MemoryStore::new());
        let mut random = Random(23);
        let mut rows = |count: usize, columns: usize| {
            let rows = (0..count).map(|id| {
                let values = (0..columns).map(|_| match random.below(6) {
                    0 => "NULL".to_owned(),
                    _ => random.below(count / 3).to_string(),
                });
                format!("({id}, {})", values.collect::<Vec<_>>().join(", "))
            });
            rows.collect::<Vec<_>>().join(", ")
        };
        for sql in [
            "CREATE TABLE o (id INT PRIMARY KEY, a INT, x REAL)",
            "CREATE TABLE s (id INT PRIMARY KEY, k INT, v INT)",
            "CREATE TABLE l (id INT PRIMARY KEY, k INT, v INT)",
            "CREATE INDEX s_k ON s (k)",
            "CREATE INDEX l_k ON l (k, v)",
            &format!("INSERT INTO o VALUES {}", rows(700, 2)),
            &format!("INSERT INTO s VALUES {}", rows(150, 2)),
            &format!("INSERT INTO l VALUES {}", rows(6_000, 2)),
        ] {
            run(db.execute(MAIN_BRANCH, sql, &[])).unwrap();
        }
        let find = |sql: &str| {
            let result = run(db.execute(MAIN_BRANCH, sql, &[]));
            result.map(|result| result.rows).map_err(|e| e.to_string())
        };
        let (mut with_rows, mut errors) = (0, 0);
        for _ in 0..600 {
            let t = ["s", "l"][random.below(2)];
            let own = ["t.k", "t.k", "t.id", "t.v", "t.k + 1"][random.below(5)];
            let outer = ["o.id", "o.a", "o.x", "o.id * 5"][random.below(4)];
            let mut condition = format!("{own} = {outer}");
            condition += match random.below(7) {
                0 => " AND t.v < o.a",
                1 => " AND t.v < 40",
                2 => " AND t.v IS NOT NULL AND t.id > 20",
                3 => " AND 10 / (t.v - 7) < 3",
                4 => " AND o.a < 90",
                _ => "",
            };
            let from = match random.below(6) {
                0 => format!("{t} t JOIN s u ON u.id = t.v"),
                1 => format!("{t} t LEFT JOIN s u ON u.k = t.v AND u.v > 5"),
                _ => format!("{t} t"),
            };
            let (before, wanted, after) = match random.below(8) {
                0 | 1 => ("EXISTS (", "1", ")"),
                2 => ("NOT EXISTS (", "*", ")"),
                3 => ("o.a IN (", "t.v", ")"),
                4 => ("o.id NOT IN (", "t.v + o.a", ")"),
                5 => ("(", "count(*)", ")"),
                6 => ("(", "coalesce(sum(t.v + o.a), -1)", ")"),
                _ => ("(", "t.v", ")"),
            };
            let count = [5, 40, 400, 700][random.below(4)];
            let of = if random.below(2) == 0 {
                "o.id"
            } else {
                "700 - o.id"
            };
            let sql = |limit: &str| {
                format!(
                    "SELECT id, {before}SELECT {wanted} FROM {from} WHERE {condition}{limit}{after} \
                     FROM o WHERE {of} < {count} ORDER BY id"
                )
            };
            let found = find(&sql(""));
            // This has to run for one row after the other.
            let ways = (BATCHES.get(), ALL.get());
            let expected = find(&sql(" LIMIT 100000"));
            assert_eq!(ways, (BATCHES.get(), ALL.get()));
            assert_eq!(found, expected, "{}", sql(""));
            // And planned for each row, without the way of the row before.
            EACH_TIME.set(true);
            let again = AGAIN.get();
            let each_time = find(&sql(" LIMIT 100000"));
            assert_eq!(again, AGAIN.get());
            EACH_TIME.set(false);
            assert_eq!(found, each_time, "{}", sql(""));
            match found {
                Ok(rows) => {
                    let is_something = |row: &Vec<Value>| {
                        !matches!(
                            row[1],
                            Value::Null | Value::Boolean(false) | Value::Integer(0)
                        )
                    };
                    with_rows += usize::from(rows.iter().any(is_something));
                }
                Err(_) => errors += 1,
            }
        }
        assert!(with_rows > 200, "{with_rows}");
        assert!(errors > 20, "{errors}");
        assert!(BATCHES.get() > 100, "{}", BATCHES.get());
        assert!(ALL.get() > 50, "{}", ALL.get());
        assert!(AGAIN.get() > 20_000, "{}", AGAIN.get());
    }
}
