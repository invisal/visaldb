//! Runs the subqueries of a statement.
//!
//! One that uses no column of the queries around it runs once, before the statement.
//! Others have a result for each row. At first, they run for one row after the other, which
//! is best for a few rows and with an index. After this has cost about as much as finding
//! the results for all rows at once, that is done, if it is possible. So the cost is never
//! much more than that of the better way, without having to know it before.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
};

use super::{join::encode_keys, run_select};
use crate::{
    Error, Result,
    btree::Reader,
    relational::{Value, encode_value},
    sql::{
        bind::{Context, Found, FoundResult, Inputs},
        expression::{Expression, List},
        plan::{AllAtOnce, Apply, plan_all_at_once, plan_subquery},
        syntax::Wanted,
    },
};

/// Cost of planning and starting a subquery, where 1 is the cost of reading a row.
const RUN_COST: u64 = 200;

/// Cost of reading a row and adding it to a hash table.
const ALL_ROW_COST: u64 = 5;

/// How many results to remember.
const MAX_REMEMBERED: usize = 10_000;

/// Runs those that need no row of the statement.
pub async fn run_subqueries(
    reader: &impl Reader,
    context: &Context<'_>,
    parameters: &[Value],
) -> Result<Vec<Found>> {
    let mut found: Vec<Found> = Vec::new();
    for (position, info) in context.infos.iter().enumerate() {
        let result = match info.outer.is_empty() {
            true => {
                let inputs = Inputs {
                    parameters,
                    subqueries: &found,
                    context: Some(context),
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
    Box::pin(async move { Ok(run_with_cost(reader, context, position, inputs).await?.0) })
}

async fn run_with_cost(
    reader: &impl Reader,
    context: &Context<'_>,
    position: usize,
    inputs: Inputs<'_>,
) -> Result<(FoundResult, u64)> {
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
    let plan = plan_subquery(reader, context.known, subquery, inputs).await?;
    let rows = run_select(reader, &plan, inputs).await?.rows;
    let count = rows.len();
    let mut values = rows.into_iter().flatten();
    let result = match subquery.wanted {
        Wanted::Exists => FoundResult::Value(Value::Boolean(count > 0)),
        Wanted::List => FoundResult::List(Arc::new(List::new(values.collect()))),
        Wanted::Value if count > 1 => return Err(Error::TooManyRows),
        Wanted::Value => FoundResult::Value(values.next().unwrap_or(Value::Null)),
    };
    Ok((result, RUN_COST + plan.rows_read()))
}

/// Finds the result of a subquery for each row that comes by.
pub struct ApplyStage<'p> {
    pub apply: &'p Apply,
    inputs: Inputs<'p>,
    context: &'p Context<'p>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The results so far, by the encoded arguments.
    results: HashMap<Vec<u8>, FoundResult>,
    all: All,
    runs: u64,
    /// The cost of all runs.
    spent: u64,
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
    pub fn new(apply: &'p Apply, inputs: Inputs<'p>) -> Result<Self> {
        let Some(context) = inputs.context else {
            return Err(Error::Unsupported("a subquery in this place".into()));
        };
        Ok(Self {
            apply,
            inputs,
            context,
            state: Mutex::default(),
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
                encode_value(&mut key, &value);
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
        }
        for (row, key) in rows.chunks_exact_mut(width).zip(keys) {
            row[self.apply.column] = match (&state.results[&key], &self.apply.value) {
                (FoundResult::Value(value), _) => value.clone(),
                (FoundResult::List(list), Some(value)) => {
                    match list.contains(&*value.evaluate(row)?) {
                        Some(contains) => Value::Boolean(contains),
                        None => Value::Null,
                    }
                }
                _ => Value::Null,
            };
        }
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
        self.prepare_all(reader, left, state).await;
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
        let running = run_with_cost(reader, self.context, self.apply.subquery, inputs);
        let (result, cost) = running.await?;
        state.runs += 1;
        state.spent += cost;
        if let All::Found(all) = &mut state.all {
            all.without_rows = Some(result.clone());
        }
        Ok(result)
    }

    /// Finds the results for all rows if this is worth it by now.
    async fn prepare_all(&self, reader: &impl Reader, left: u64, state: &mut State) {
        if state.runs == 0 {
            return; // Nobody knows what it costs to run for one row.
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
        let expected = state.spent.saturating_add(left * state.spent / state.runs);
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
        };
        Ok(Some(AllResults {
            keys: all.keys,
            results,
            without_rows,
        }))
    }
}
