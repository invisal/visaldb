//! Chooses in which order to join tables, and how to find the matching rows.
//!
//! The first table is read like any other. Then each row goes through the other tables
//! one after the other, and can become several rows or none. Every table is tried as
//! the first one, and from there the cheapest table is added until all are joined.

use super::{
    Choice, Goal, INDEX_ROW_COST, Limits, Needed, Relation, SORT_ROW_COST, SelectPlan, Source,
    UNKNOWN_SELECTIVITY, choose, convert,
};
use crate::{
    Error, Result,
    btree::Reader,
    relational::{
        Rounding, Size, Type, Value,
        rows::{self, Columns},
    },
    sql::{expression::Expression, prepared::Known, syntax::Comparison},
};

/// Cost of finding one key, where 1 is the cost of the next row of a table.
const LOOKUP_COST: f64 = 10.0;

/// Cost of putting a row into a hash table.
const BUILD_COST: f64 = 4.0;

/// Cost of looking for a key in a hash table.
const PROBE_COST: f64 = 2.0;

/// Cost of making a row of the result.
const ROW_COST: f64 = 1.0;

/// So that a set of tables fits into an integer.
const MAX_TABLES: usize = 64;

/// How to add the rows of one more table. All expressions without a comment are for
/// rows that have the columns of all tables.
pub struct Join {
    /// How to read all rows of the table that could match anything.
    pub source: Source,
    /// Which rows of the table can match. This is for rows of only this table.
    pub filter: Option<Expression>,
    /// Where the columns of the table start.
    pub start: usize,
    /// Without a match, return the row with NULL for this table.
    pub is_left: bool,
    /// What is needed later, by the position in the table.
    pub columns: Vec<usize>,
    pub method: Method,
    /// What else has to be true for rows to match.
    pub on: Option<Expression>,
    /// Which rows to keep, also of those without a match.
    pub keep: Option<Expression>,
    /// Add only the first match for each row.
    pub only_first: bool,
}

pub enum Method {
    /// Look up the matches for each row.
    Lookup(Lookup),
    /// Put the rows of the table into a hash table. Without keys, all of them match.
    Hash {
        keys: Vec<Expression>,
        /// The keys of the table, for rows of only this table.
        own_keys: Vec<Expression>,
    },
}

pub struct Lookup {
    /// The position of an index in the table, or `None` for the primary key.
    pub index: Option<usize>,
    /// The values of its first columns, which have these types.
    pub keys: Vec<(Expression, Type, Size)>,
    /// These are all columns of the primary key.
    pub is_whole_key: bool,
    pub columns: Columns,
    /// About how many rows there are for each key.
    pub rows: f64,
}

impl Lookup {
    /// Calculates the key for a row. Returns `None` if nothing can be equal to it.
    pub fn key(&self, row: &[Value]) -> Result<Option<Vec<Value>>> {
        let values = self.keys.iter().map(|(key, column_type, size)| {
            let value = key.evaluate(row)?;
            let stored = convert(*column_type, *size, &value, Rounding::Down);
            // For example, no integer is equal to 1.5.
            Ok(stored.filter(|stored| stored.compare(&value).is_some_and(|order| order.is_eq())))
        });
        values.collect()
    }
}

/// A table to join, with the condition after ON.
pub struct Input {
    pub table: Relation,
    pub start: usize,
    pub is_left: bool,
    pub on: Option<Expression>,
}

/// A condition, or a part of it.
struct Condition {
    expression: Expression,
    /// The tables that it uses, one bit for each.
    tables: u64,
}

/// `key = own`, where only `own` uses the table.
struct Equality {
    /// The position of the condition in its list.
    condition: usize,
    key: Expression,
    tables: u64,
    /// For rows of only this table.
    own: Expression,
}

/// What is known about a table before the order is chosen.
struct Candidate<'t> {
    input: &'t Input,
    filter: Option<Expression>,
    limits: Limits<'t>,
    needed: Needed,
    /// For a left join, the parts of its ON. Otherwise these are in the common list.
    on: Vec<Condition>,
    equalities: Vec<Equality>,
    choice: Choice,
    /// About how many rows match the filter.
    rows: f64,
    /// The filter has a whole unique key, so there is at most one row.
    is_single: bool,
    /// About how many rows the table has.
    total: f64,
    /// If it is the last table, only one match is needed for each row.
    only_exists: bool,
}

/// One table after the first one, in a possible order.
struct Step {
    table: usize,
    /// `None` for a hash table.
    lookup: Option<Lookup>,
    /// The conditions that the keys stand for.
    used: Vec<usize>,
    cost: f64,
    /// About how many rows there are after this.
    rows: f64,
}

struct Order {
    first: usize,
    choice: Option<Choice>,
    is_sorted: bool,
    steps: Vec<Step>,
    cost: f64,
}

/// Completes the plan, which has only the condition and everything after it.
pub async fn plan_joins(
    reader: &impl Reader,
    known: &Known,
    inputs: Vec<Input>,
    mut plan: SelectPlan,
) -> Result<SelectPlan> {
    if inputs.len() > MAX_TABLES {
        return Err(Error::Unsupported(format!("more than {MAX_TABLES} tables")));
    }
    let row_width = inputs
        .last()
        .map_or(0, |last| last.start + last.table.columns.len());
    let goal = plan.goal(None);

    // Inner joins only combine rows, so their conditions can be checked at any time.
    let mut conditions = Vec::new();
    let inner = inputs.iter().filter(|input| !input.is_left);
    for condition in plan
        .filter
        .take()
        .into_iter()
        .chain(inner.filter_map(|i| i.on.clone()))
    {
        split_condition(condition, &inputs, &mut conditions);
    }

    let (order, parts) = {
        let mut candidates = Vec::new();
        for position in 0..inputs.len() {
            let used = plan.output_columns(row_width);
            let mut found = candidate(reader, &inputs, position, &conditions, used).await?;
            found.only_exists = plan.only_exists;
            candidates.push(found);
        }
        let order = best_order(reader, known, &mut candidates, &goal).await?;
        let parts = candidates.into_iter().map(|each| Parts {
            filter: each.filter,
            on: each.on,
            equalities: each.equalities,
            choice: each.choice,
            columns: (each.needed.output.iter().enumerate())
                .filter_map(|(column, is_needed)| is_needed.then_some(column))
                .collect(),
        });
        (order, parts.collect::<Vec<_>>())
    };

    let mut inputs: Vec<_> = inputs.into_iter().map(Some).collect();
    let mut parts: Vec<_> = parts.into_iter().map(Some).collect();
    let mut conditions: Vec<_> = conditions.into_iter().map(Some).collect();
    let mut take = |table: usize| inputs[table].take().zip(parts[table].take());

    let Some((first, first_parts)) = take(order.first) else {
        return Ok(plan);
    };
    let choice = order.choice.unwrap_or(first_parts.choice);
    plan.source = Some(Source {
        table: first.table,
        parts: choice.parts,
    });
    plan.filter = first_parts.filter;
    plan.start = first.start;
    plan.row_width = row_width;
    plan.use_order(order.is_sorted, &goal);

    plan.join_cost = order.cost as u64;

    let mut joined = 1 << order.first;
    for step in order.steps {
        let Some((input, parts)) = take(step.table) else {
            continue;
        };
        let bit = 1 << step.table;
        joined |= bit;
        // The conditions for which this was the last missing table.
        let is_new = |condition: &Condition| {
            let is_local = !input.is_left && condition.tables == bit;
            condition.tables & bit != 0 && condition.tables & !joined == 0 && !is_local
        };
        let mut new = Vec::new();
        for (position, condition) in conditions.iter_mut().enumerate() {
            let found = condition.take_if(|condition| is_new(condition));
            // Keys only stand for conditions of this list if it is not a left join.
            new.extend(found.filter(|_| input.is_left || !step.used.contains(&position)));
        }
        let (on, keep) = match input.is_left {
            false => (combine(new), None),
            true => {
                let on = parts
                    .on
                    .into_iter()
                    .enumerate()
                    .filter(|(position, condition)| {
                        condition.tables != bit && !step.used.contains(position)
                    });
                (combine(on.map(|(_, condition)| condition)), combine(new))
            }
        };
        let method = match step.lookup {
            Some(lookup) => Method::Lookup(lookup),
            None => {
                let used = parts.equalities.into_iter();
                let used = used.filter(|equality| step.used.contains(&equality.condition));
                let (keys, own_keys) = used.map(|equality| (equality.key, equality.own)).unzip();
                Method::Hash { keys, own_keys }
            }
        };
        plan.joins.push(Join {
            source: Source {
                table: input.table,
                parts: parts.choice.parts,
            },
            filter: parts.filter,
            start: input.start,
            is_left: input.is_left,
            columns: parts.columns,
            method,
            on,
            keep,
            // Then there are only two tables: the one for the rows that have to exist, and that
            // with the rows for which they are wanted, which must all be found.
            only_first: plan.only_exists && step.table == 0,
        });
    }
    Ok(plan)
}

/// What is left of a candidate when the order is known.
struct Parts {
    filter: Option<Expression>,
    on: Vec<Condition>,
    equalities: Vec<Equality>,
    choice: Choice,
    columns: Vec<usize>,
}

/// Adds each part of `a AND b` to the list.
fn split_condition(expression: Expression, inputs: &[Input], list: &mut Vec<Condition>) {
    match expression {
        Expression::And(all) => {
            for part in all {
                split_condition(part, inputs, list);
            }
        }
        Expression::Constant(Value::Boolean(true)) => {}
        expression => list.push(Condition {
            tables: tables_of(&expression, inputs),
            expression,
        }),
    }
}

fn tables_of(expression: &Expression, inputs: &[Input]) -> u64 {
    let mut used = vec![false; inputs.last().map_or(0, |i| i.start + i.table.columns.len())];
    expression.find_columns(&mut used);
    let is_used = |input: &Input| used[input.start..][..input.table.columns.len()].contains(&true);
    let tables = inputs.iter().enumerate();
    tables.fold(0, |tables, (position, input)| {
        tables | u64::from(is_used(input)) << position
    })
}

fn combine(conditions: impl IntoIterator<Item = Condition>) -> Option<Expression> {
    let mut all: Vec<_> = conditions.into_iter().map(|each| each.expression).collect();
    match all.len() {
        0 | 1 => all.pop(),
        _ => Some(Expression::And(all)),
    }
}

/// Turns an expression for rows of all tables into one for rows of the table that
/// starts here.
fn local(expression: Expression, start: usize) -> Result<Expression> {
    match expression {
        Expression::Column(column) => Ok(Expression::Column(column - start)),
        other => other.map_parts(&mut |part| local(part, start)),
    }
}

async fn candidate<'t>(
    reader: &impl Reader,
    inputs: &'t [Input],
    position: usize,
    conditions: &[Condition],
    mut used: Vec<bool>,
) -> Result<Candidate<'t>> {
    let input = &inputs[position];
    let (table, start, bit) = (&input.table, input.start, 1 << position);
    let mut on = Vec::new();
    if let (true, Some(condition)) = (input.is_left, &input.on) {
        split_condition(condition.clone(), inputs, &mut on);
    }

    // A condition without any table is checked with every table that can be the first.
    let is_local = |condition: &&Condition| match input.is_left {
        true => condition.tables == bit,
        false => condition.tables & !bit == 0,
    };
    let own = if input.is_left { &on[..] } else { conditions };
    let filter = own.iter().filter(is_local).map(|condition| {
        Ok(Condition {
            expression: local(condition.expression.clone(), start)?,
            tables: bit,
        })
    });
    let filter = combine(filter.collect::<Result<Vec<_>>>()?);

    // Everything else needs the columns later.
    for condition in conditions {
        if input.is_left || !is_local(&condition) {
            condition.expression.find_columns(&mut used);
        }
    }
    for condition in on.iter().filter(|condition| !is_local(condition)) {
        condition.expression.find_columns(&mut used);
    }
    let others = inputs.iter().enumerate();
    let others = others.filter(|(other, input)| *other != position && input.is_left);
    for on in others.filter_map(|(_, input)| input.on.as_ref()) {
        on.find_columns(&mut used);
    }
    let mut needed = Needed::new(table, filter.as_ref(), []);
    needed.output = used[start..][..table.columns.len()].to_vec();

    let mut equalities = Vec::new();
    for (condition, Condition { expression, .. }) in own.iter().enumerate() {
        let Expression::Compare(Comparison::Equal, left, right) = expression else {
            continue;
        };
        for (key, own) in [(left, right), (right, left)] {
            let tables = tables_of(key, inputs);
            if tables_of(own, inputs) == bit && tables != 0 && tables & bit == 0 {
                equalities.push(Equality {
                    condition,
                    key: (**key).clone(),
                    tables,
                    own: local((**own).clone(), start)?,
                });
            }
        }
    }

    let mut limits = Limits::none(table);
    if let Some(filter) = &filter {
        limits.add(filter);
    }
    let goal = Goal::of_join(Some(Vec::new()), None, false);
    let choice = choose(reader, table, filter.as_ref(), &needed, &goal).await?;
    let is_known = match &choice.parts[..] {
        [part] => filter.is_none() || part.access.is_exact,
        _ => true,
    };
    let matching = choice.matching as f64;
    Ok(Candidate {
        input,
        is_single: choice.is_single(table),
        limits,
        needed,
        on,
        equalities,
        choice,
        rows: match is_known {
            true => matching,
            false => matching / UNKNOWN_SELECTIVITY as f64,
        },
        total: matching,
        only_exists: false,
        filter,
    })
}

async fn best_order(
    reader: &impl Reader,
    known: &Known,
    candidates: &mut [Candidate<'_>],
    goal: &Goal,
) -> Result<Order> {
    // Nothing is better than to start with one row, unless only some rows are needed.
    let is_single = |each: &Candidate<'_>| each.is_single && !each.input.is_left;
    let single = match goal.rows {
        None => candidates.iter().position(is_single),
        Some(_) => None,
    };
    for (position, candidate) in candidates.iter_mut().enumerate() {
        // Without a filter, all rows were counted already.
        if candidate.filter.is_some() && single != Some(position) {
            let (table, all) = (&candidate.input.table, std::ops::Bound::Unbounded);
            candidate.total = match &table.rows {
                Some(rows) => rows.len() as f64,
                None => rows::estimate(reader, table, None, all, all).await? as f64,
            };
        }
        candidate.total = candidate.total.max(1.0);
    }
    let candidates = &*candidates;
    let mut best: Option<Order> = None;
    for (first, candidate) in candidates.iter().enumerate() {
        if candidate.input.is_left || single.is_some_and(|single| single != first) {
            continue;
        }
        let steps = add_tables(reader, candidates, first, candidate.rows, known).await?;
        let rows = steps.last().map_or(candidate.rows, |step| step.rows);
        let cost = |choice: &Choice, steps: &[Step]| {
            choice.cost as f64 + steps.iter().map(|step| step.cost).sum::<f64>()
        };
        let sort = match goal.has_order() && goal.can_sort {
            true => rows * SORT_ROW_COST as f64,
            false => 0.0,
        };
        let mut order = Order {
            first,
            choice: None,
            is_sorted: !goal.has_order(),
            cost: cost(&candidate.choice, &steps) + sort,
            steps,
        };

        // Maybe the rows of this table can come in the right order, or not all of them
        // are needed. Joining keeps the order.
        if let Some(own_goal) = goal.for_table(candidate, rows)
            && (goal.has_order() || goal.rows.is_some())
        {
            let filter = candidate.filter.as_ref();
            let (table, needed) = (&candidate.input.table, &candidate.needed);
            let choice = choose(reader, table, filter, needed, &own_goal).await?;
            let first_rows = match own_goal.rows {
                Some(wanted) => candidate.rows.min(wanted as f64),
                None => candidate.rows,
            };
            let steps = add_tables(reader, candidates, first, first_rows, known).await?;
            let cost = cost(&choice, &steps);
            if choice.is_sorted && cost <= order.cost {
                order = Order {
                    first,
                    choice: Some(choice),
                    is_sorted: true,
                    steps,
                    cost,
                };
            }
        }
        if best.as_ref().is_none_or(|best| order.cost < best.cost) {
            best = Some(order);
        }
    }
    best.ok_or_else(|| Error::InvalidQuery("no table to start with".into()))
}

impl Goal {
    fn of_join(
        order: Option<Vec<(usize, crate::sql::syntax::Direction)>>,
        rows: Option<u64>,
        can_sort: bool,
    ) -> Self {
        Self {
            order,
            rows,
            skipped: 0,
            can_sort,
            only_counts: false,
        }
    }

    /// Returns the goal for the first table, if its order can be the order of all. Its
    /// rows become about `rows` rows.
    fn for_table(&self, candidate: &Candidate<'_>, rows: f64) -> Option<Self> {
        let start = candidate.input.start;
        let end = start + candidate.input.table.columns.len();
        let order = self.order.as_ref()?.iter().map(|(column, direction)| {
            (start..end)
                .contains(column)
                .then(|| (column - start, *direction))
        });
        let wanted = self.rows.map(|wanted| {
            let share = candidate.rows / rows.max(1.0);
            (wanted as f64 * share).ceil() as u64
        });
        Some(Self::of_join(
            order.collect::<Option<_>>(),
            wanted,
            self.can_sort,
        ))
        .filter(|goal| goal.order.is_some())
    }
}

/// Adds the cheapest table, until all are joined.
async fn add_tables(
    reader: &impl Reader,
    candidates: &[Candidate<'_>],
    first: usize,
    mut rows: f64,
    known: &Known,
) -> Result<Vec<Step>> {
    let mut joined: u64 = 1 << first;
    let mut steps = Vec::new();
    while steps.len() + 1 < candidates.len() {
        let mut best: Option<Step> = None;
        for (table, candidate) in candidates.iter().enumerate() {
            let bit = 1 << table;
            // A left join needs all tables that its ON uses.
            let is_possible = |on: &Condition| on.tables & !(joined | bit) == 0;
            if joined & bit != 0 || !candidate.on.iter().all(is_possible) {
                continue;
            }
            let step = step(reader, candidate, table, joined, rows, known).await?;
            let total = |step: &Step| step.cost + step.rows;
            if best.as_ref().is_none_or(|best| total(&step) < total(best)) {
                best = Some(step);
            }
        }
        // There always is one: those in the order of the text.
        let Some(best) = best else { break };
        joined |= 1 << best.table;
        rows = best.rows;
        steps.push(best);
    }
    Ok(steps)
}

/// Returns the cheapest way to add a table to so many rows.
async fn step(
    reader: &impl Reader,
    candidate: &Candidate<'_>,
    table: usize,
    joined: u64,
    rows: f64,
    known: &Known,
) -> Result<Step> {
    let definition = &candidate.input.table;
    let usable = candidate.equalities.iter();
    let usable: Vec<_> = usable
        .filter(|equality| equality.tables & !joined == 0)
        .collect();

    let mut best: Option<(f64, Lookup, Vec<usize>)> = None;
    let indexes = (0..definition.indexes.len()).map(Some);
    for index in std::iter::once(None).chain(indexes) {
        let columns = match index {
            Some(index) => &definition.indexes[index].columns,
            None => &definition.primary_key,
        };
        let (mut keys, mut used) = (Vec::new(), Vec::new());
        for column in columns {
            let is_column = |each: &&&Equality| definition.position_of(&each.own) == Some(*column);
            let key = match (
                usable.iter().find(is_column),
                &candidate.limits.columns[*column].values,
            ) {
                (Some(equality), _) => {
                    used.push(equality.condition);
                    equality.key.clone()
                }
                (None, Some(values))
                    if let [value] = &values[..]
                        && *value != Value::Null =>
                {
                    Expression::Constant(value.clone())
                }
                _ => break,
            };
            let column = definition.key_column(*column);
            keys.push((key, column.column_type, column.size));
        }
        if used.is_empty() {
            continue;
        }
        // Nothing is equal to NULL, so rows with it in the key are not needed.
        let not_null = &columns[..keys.len()];
        let has_all = |index: usize| {
            let index = &definition.indexes[index];
            candidate.limits.has_all_rows(index, not_null)
        };
        if !index.is_none_or(has_all) {
            continue;
        }
        let is_whole = keys.len() == columns.len();
        let is_unique = is_whole && index.is_none_or(|index| definition.indexes[index].unique);
        let per_key = match is_unique {
            true => 1.0,
            false => {
                let (count, total) = (keys.len(), candidate.total);
                let per_key = known.rows_per_key(reader, definition, index, count, total);
                per_key.await?
            }
        };
        let (condition, output) = (&candidate.needed.condition, &candidate.needed.output);
        let of_index = index.and_then(|index| {
            Columns::of_index(definition, &definition.indexes[index], condition, output)
        });
        let row_cost = match index {
            Some(_) if of_index.is_none() => INDEX_ROW_COST as f64,
            _ => 1.0,
        };
        // It stops after the first match, but nobody knows how many have to be read for it.
        let read = match candidate.only_exists && table == 0 {
            true if candidate.filter.is_none() => per_key.min(1.0),
            true => per_key.min(UNKNOWN_SELECTIVITY as f64),
            false => per_key,
        };
        let cost = rows * (LOOKUP_COST + read * row_cost);
        if best.as_ref().is_none_or(|(lowest, ..)| cost < *lowest) {
            let lookup = Lookup {
                index,
                keys,
                is_whole_key: is_whole && index.is_none(),
                columns: of_index.unwrap_or_else(|| Columns::new(definition, condition, output)),
                rows: per_key,
            };
            best = Some((cost, lookup, used));
        }
    }

    // How many of the rows with the same key match the filter too.
    let share = (candidate.rows / candidate.total).min(1.0);
    let matches = match &best {
        Some((_, lookup, _)) => lookup.rows * share,
        None if usable.is_empty() => candidate.rows,
        // Usually the key is unique on one side.
        None => candidate.rows.max(rows) / rows.max(1.0),
    };
    let mut result = rows * matches;
    if candidate.only_exists && table == 0 {
        result = result.min(rows);
    }
    if candidate.input.is_left {
        result = result.max(rows);
    }
    let build = candidate.choice.cost as f64 + candidate.rows * BUILD_COST;
    let hash_cost = build + rows * PROBE_COST;
    let (cost, lookup, used) = match best {
        Some((cost, lookup, used)) if cost <= hash_cost => (cost, Some(lookup), used),
        _ => {
            let used = usable.iter().map(|equality| equality.condition);
            (hash_cost, None, used.collect())
        }
    };
    Ok(Step {
        table,
        lookup,
        used,
        cost: cost + result * ROW_COST,
        rows: result,
    })
}

impl Join {
    /// Describes the join like `SelectPlan::describe`.
    pub fn describe(&self) -> String {
        let table = &self.source.table;
        let kind = if self.is_left { "left join" } else { "join" };
        match &self.method {
            Method::Lookup(lookup) => {
                let (by, columns) = match lookup.index.map(|index| &table.indexes[index]) {
                    Some(index) => (format!("index {}", index.name), &index.columns),
                    None => ("primary key".to_owned(), &table.primary_key),
                };
                let names = columns[..lookup.keys.len()].iter();
                let names: Vec<_> = names
                    .map(|column| format!("{} =", table.key_name(*column)))
                    .collect();
                let only = match lookup.columns.only_index() {
                    true => ", without reading the table",
                    false => "",
                };
                let (name, names) = (&table.name, names.join(", "));
                let rows = lookup.rows.ceil();
                format!("{kind}: search {name} by {by} ({names}){only}, about {rows} rows for each")
            }
            Method::Hash { keys, .. } => {
                let parts = self.source.parts.iter();
                let parts: Vec<_> = parts.map(|part| part.access.describe(table)).collect();
                let how = match keys.is_empty() {
                    true => "each row with all",
                    false => "with a hash table",
                };
                format!("{kind} {how}: {}", parts.join("; "))
            }
        }
    }
}
