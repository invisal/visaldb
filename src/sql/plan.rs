//! Chooses how to find the rows that a statement needs.
//!
//! The rows can come from the table, which is sorted by primary key, or from an
//! index. Of both, only the ranges that can match the condition are read. The
//! planner counts how many rows are in them, and takes the cheapest way.
//!
//! Ranges may have rows that do not match, so the whole condition is still checked
//! for each row. A wrong choice is slow, but the result is always correct.

use std::{cmp::Ordering, collections::HashMap, ops::Bound};

use super::{
    bind::{Output, Scope},
    expression::Expression,
    syntax::{self, Comparison, Delete, Select, TableReference, Update},
};
use crate::{
    Result,
    btree::Reader,
    relational::{
        Index, Table, Type, Value, find_table,
        rows::{self, Columns},
    },
};

/// Cost of reading one row through an index, where 1 is the cost of the next row
/// of a table. The index only has the primary key, with which the row is then
/// looked up. Measured with all pages in memory: an index is faster until it finds
/// about a fifth of the table.
const INDEX_ROW_COST: u64 = 5;

/// Cost of going down the tree to the start of a range.
const RANGE_COST: u64 = 5;

/// Most ranges to read, as with `a IN (...) AND b IN (...)` each combination is one.
const MAX_RANGES: usize = 1_000;

/// Most parts to split an OR into. Each one has to be planned.
const MAX_PARTS: usize = 50;

/// Number of ranges in which to count rows. With more, the others are assumed to
/// have as many.
const COUNTED_RANGES: usize = 8;

/// How to run a SELECT.
///
/// ```text
/// outputs             calculates the columns of the result
///   filter            keeps the rows where this is true
///     source          reads rows of the table, or one empty row without a table
/// ```
pub struct SelectPlan {
    pub source: Option<Source>,
    pub filter: Option<Expression>,
    pub outputs: Vec<Output>,
}

/// The rows of all parts together.
pub struct Source {
    pub table: Table,
    /// Usually one. For `a = 1 OR b = 2` there can be one for each side.
    pub parts: Vec<Part>,
}

pub struct Part {
    pub access: Access,
    /// The side of the OR that this part is for. Only rows that match it belong to
    /// this part, and a row can belong to several.
    pub condition: Option<Expression>,
}

/// Which rows to read from a table.
#[derive(Clone, Debug, PartialEq)]
pub struct Access {
    /// The position of an index in the table, or `None` to read the table itself.
    pub index: Option<usize>,
    /// Sorted, and without overlaps, so that no row is read twice. Empty if the
    /// condition can never be true.
    pub ranges: Vec<Range>,
    pub columns: Columns,
    /// Number of the first columns with known values.
    equal: usize,
    /// The column after them is limited too.
    has_limits: bool,
    /// About how many rows will be read.
    rows: u64,
}

/// The values of the first columns of a primary key or index.
#[derive(Clone, Debug, PartialEq)]
pub struct Range {
    pub start: Bound<Vec<Value>>,
    pub end: Bound<Vec<Value>>,
}

impl Range {
    pub fn start(&self) -> Bound<&[Value]> {
        self.start.as_ref().map(Vec::as_slice)
    }

    pub fn end(&self) -> Bound<&[Value]> {
        self.end.as_ref().map(Vec::as_slice)
    }
}

pub async fn plan_select(
    reader: &impl Reader,
    select: &Select,
    parameters: &[Value],
) -> Result<SelectPlan> {
    let outputs = |scope: &Scope<'_>| scope.outputs(&select.items);
    let (from, filter) = (select.from.as_ref(), select.filter.as_ref());
    plan(reader, from, filter, parameters, outputs).await
}

/// Plans how to find the rows to delete. The result has what `rows::delete_all` needs.
pub async fn plan_delete(
    reader: &impl Reader,
    delete: &Delete,
    parameters: &[Value],
) -> Result<SelectPlan> {
    let outputs = |scope: &Scope<'_>| {
        let table = scope.table.map(|(table, _)| table);
        let every = |table: &Table| (0..table.columns.len()).collect::<Vec<_>>();
        Ok(table.map_or(Vec::new(), |table| old_row(table, &every(table))))
    };
    let filter = delete.filter.as_ref();
    plan(reader, Some(&delete.table), filter, parameters, outputs).await
}

/// Plans how to find the rows to update. The result has the old row, as far as
/// `rows::update_all` needs it, followed by the new one.
pub async fn plan_update(
    reader: &impl Reader,
    update: &Update,
    parameters: &[Value],
) -> Result<SelectPlan> {
    let outputs = |scope: &Scope<'_>| {
        let Some((table, _)) = scope.table else {
            return Ok(Vec::new());
        };
        let assigned = assigned_columns(table, update)?;
        let mut outputs = old_row(table, &assigned);
        let new_row = outputs.len();
        outputs.extend((0..table.columns.len()).map(|column| column_output(table, column)));
        for (column, (_, value)) in assigned.into_iter().zip(&update.assignments) {
            outputs[new_row + column].expression = scope.assigned(value, &table.columns[column])?;
        }
        Ok(outputs)
    };
    let filter = update.filter.as_ref();
    plan(reader, Some(&update.table), filter, parameters, outputs).await
}

pub fn assigned_columns(table: &Table, update: &Update) -> Result<Vec<usize>> {
    let names = update.assignments.iter().map(|(name, _)| name);
    table.positions(&names.collect::<Vec<_>>())
}

/// Returns all columns, with NULL for those that are not needed. Returns nothing if
/// none is needed.
fn old_row(table: &Table, changed: &[usize]) -> Vec<Output> {
    let needed = rows::old_columns(table, changed).unwrap_or_default();
    let outputs = needed.iter().enumerate().map(|(column, is_needed)| {
        let mut output = column_output(table, column);
        if !is_needed {
            output.expression = Expression::Constant(Value::Null);
        }
        output
    });
    outputs.collect()
}

fn column_output(table: &Table, column: usize) -> Output {
    Output {
        name: table.columns[column].name.clone(),
        expression: Expression::Column(column),
    }
}

async fn plan(
    reader: &impl Reader,
    from: Option<&TableReference>,
    filter: Option<&syntax::Expression>,
    parameters: &[Value],
    outputs: impl FnOnce(&Scope<'_>) -> Result<Vec<Output>>,
) -> Result<SelectPlan> {
    let table = match from {
        Some(from) => Some(find_table(reader, &from.name).await?),
        None => None,
    };
    let name = from.map_or("", |from| from.alias.as_ref().unwrap_or(&from.name));
    let scope = Scope {
        table: table.as_ref().map(|table| (table, name)),
        parameters,
    };
    let outputs = outputs(&scope)?;
    let filter = filter.map(|filter| scope.condition(filter)).transpose()?;
    let source = match table {
        Some(table) => {
            let needed = Needed::new(&table, filter.as_ref(), &outputs);
            let parts = choose(reader, &table, filter.as_ref(), &needed).await?;
            Some(Source { table, parts })
        }
        None => None,
    };
    Ok(SelectPlan {
        source,
        filter,
        outputs,
    })
}

/// The columns that are needed, with one element for each column of the table.
struct Needed {
    condition: Vec<bool>,
    output: Vec<bool>,
}

impl Needed {
    fn new(table: &Table, filter: Option<&Expression>, outputs: &[Output]) -> Self {
        let mut condition = vec![false; table.columns.len()];
        let mut output = condition.clone();
        if let Some(filter) = filter {
            filter.find_columns(&mut condition);
        }
        for each in outputs {
            each.expression.find_columns(&mut output);
        }
        Self { condition, output }
    }
}

async fn choose(
    reader: &impl Reader,
    table: &Table,
    filter: Option<&Expression>,
    needed: &Needed,
) -> Result<Vec<Part>> {
    let mut limits = Limits::none(table);
    if let Some(filter) = filter {
        limits.add(filter);
    }
    let (mut lowest, access) = cheapest(reader, &limits, needed).await?;
    let mut best = vec![Part {
        access,
        condition: None,
    }];
    for sides in filter.map(splits).unwrap_or_default() {
        if let Some((cost, parts)) = split(reader, &limits, sides, needed, lowest).await? {
            (lowest, best) = (cost, parts);
        }
    }
    Ok(best)
}

/// Returns the cheapest single way to read the rows, and its cost.
async fn cheapest(
    reader: &impl Reader,
    limits: &Limits<'_>,
    needed: &Needed,
) -> Result<(u64, Access)> {
    let mut ways = ways(limits, needed);
    // At most one row, so nothing can be better.
    let is_point = |way: &Access| way.ranges.len() <= 1 && way.is_unique(limits.table);
    if let Some(found) = ways.iter().position(is_point) {
        let mut way = ways.swap_remove(found);
        way.rows = way.ranges.len() as u64;
        return Ok((way.cost(), way));
    }

    let mut best: Option<(u64, Access)> = None;
    for mut way in ways {
        way.rows = way.count_rows(reader, limits.table).await?;
        let cost = way.cost();
        if best.as_ref().is_none_or(|(lowest, _)| cost < *lowest) {
            best = Some((cost, way));
        }
    }
    Ok(best.expect("the table can always be read"))
}

/// Returns the sides of each OR that has to be true, and that could be split.
fn splits(filter: &Expression) -> Vec<Vec<Expression>> {
    match filter {
        Expression::And(all) => all.iter().flat_map(splits).collect(),
        Expression::Or(all) => {
            let sides = merge_sides(all);
            match (2..=MAX_PARTS).contains(&sides.len()) {
                true => vec![sides],
                false => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// Replaces `a = 1 OR a = 2` with `a IN (1, 2)`, wherever they are in the list.
fn merge_sides(sides: &[Expression]) -> Vec<Expression> {
    let mut merged: Vec<Expression> = Vec::new();
    // Where the list of values for each column is.
    let mut lists: HashMap<usize, usize> = HashMap::new();
    for side in sides {
        let Some((column, values)) = known_values(side) else {
            merged.push(side.clone());
            continue;
        };
        let position = *lists.entry(column).or_insert(merged.len());
        if position == merged.len() {
            let column = Box::new(Expression::Column(column));
            merged.push(Expression::In(column, Vec::new()));
        }
        if let Expression::In(_, list) = &mut merged[position] {
            list.extend_from_slice(values);
        }
    }
    merged
}

/// Returns the column and the constants of `a = 1` and `a IN (1, 2)`.
fn known_values(condition: &Expression) -> Option<(usize, &[Expression])> {
    use Expression as E;

    let (column, values) = match condition {
        E::Compare(Comparison::Equal, left, right) => match (&**left, &**right) {
            (E::Column(column), value) | (value, E::Column(column)) => {
                (*column, std::slice::from_ref(value))
            }
            _ => return None,
        },
        E::In(value, list) => match **value {
            E::Column(column) => (column, list.as_slice()),
            _ => return None,
        },
        _ => return None,
    };
    let is_constant = |value| matches!(value, &E::Constant(_));
    values.iter().all(is_constant).then_some((column, values))
}

/// Reads the rows for each side of an OR on its own. Returns `None` if this does not
/// cost less than `limit`.
async fn split(
    reader: &impl Reader,
    limits: &Limits<'_>,
    sides: Vec<Expression>,
    needed: &Needed,
    limit: u64,
) -> Result<Option<(u64, Vec<Part>)>> {
    let mut parts = Vec::new();
    let mut total = 0;
    for side in sides {
        let mut limits = limits.clone();
        limits.add(&side);
        let (cost, access) = cheapest(reader, &limits, needed).await?;
        total += cost;
        if total >= limit {
            return Ok(None);
        }
        parts.push(Part {
            access,
            condition: Some(side),
        });
    }
    Ok(Some((total, parts)))
}

/// Returns every useful way to read the rows within the limits, each without its
/// number of rows. The first one reads the table itself.
fn ways(limits: &Limits<'_>, needed: &Needed) -> Vec<Access> {
    let table = limits.table;
    let (condition, output) = (&needed.condition, &needed.output);
    let of_rows = Columns::new(table, condition, output);
    let mut ways = vec![limits.access(None, &table.primary_key, of_rows.clone())];
    for (position, index) in table.indexes.iter().enumerate() {
        let of_index = Columns::of_index(table, index, condition, output);
        let columns = of_index.unwrap_or_else(|| of_rows.clone());
        let way = limits.access(Some(position), &index.columns, columns);
        if way.equal > 0 || way.has_limits {
            ways.push(way);
        }
    }
    ways
}

impl Access {
    /// Returns whether each range has at most one row.
    fn is_unique(&self, table: &Table) -> bool {
        match self.index(table) {
            None => self.equal == table.primary_key.len(),
            Some(index) => {
                // There can be many rows with NULL.
                let has_null = |range: &Range| match &range.start {
                    Bound::Included(values) => values.contains(&Value::Null),
                    _ => true,
                };
                let is_complete = index.unique && self.equal == index.columns.len();
                is_complete && !self.ranges.iter().any(has_null)
            }
        }
    }

    fn index<'t>(&self, table: &'t Table) -> Option<&'t Index> {
        self.index.map(|position| &table.indexes[position])
    }

    async fn count_rows(&self, reader: &impl Reader, table: &Table) -> Result<u64> {
        let total = self.ranges.len();
        if self.is_unique(table) {
            return Ok(total as u64);
        }
        let mut rows = 0;
        let step = total.div_ceil(COUNTED_RANGES).max(1);
        let counted = self.ranges.iter().step_by(step);
        let count = counted.len() as u64;
        for range in counted {
            let index = self.index(table);
            rows += rows::estimate(reader, table, index, range.start(), range.end()).await?;
        }
        Ok((rows * total as u64).div_ceil(count.max(1)))
    }

    fn cost(&self) -> u64 {
        let row_cost = match self.index {
            None => 1,
            Some(_) if self.columns.only_index() => 1,
            Some(_) => INDEX_ROW_COST,
        };
        self.ranges.len() as u64 * RANGE_COST + self.rows * row_cost
    }
}

/// What the condition says about each column of the table.
#[derive(Clone)]
struct Limits<'t> {
    table: &'t Table,
    columns: Vec<Limit>,
    /// The condition is never true.
    is_impossible: bool,
}

/// A column can only have these values. All of them fit the type of the column.
#[derive(Clone)]
struct Limit {
    /// Sorted, and without duplicates.
    values: Option<Vec<Value>>,
    start: Bound<Value>,
    end: Bound<Value>,
}

impl<'t> Limits<'t> {
    fn none(table: &'t Table) -> Self {
        let limit = Limit {
            values: None,
            start: Bound::Unbounded,
            end: Bound::Unbounded,
        };
        Self {
            table,
            columns: vec![limit; table.columns.len()],
            is_impossible: false,
        }
    }

    /// Adds what follows from a condition that has to be true. Conditions that are
    /// not understood are skipped, as they are checked for each row anyway.
    fn add(&mut self, condition: &Expression) {
        use Expression as E;

        match condition {
            E::And(all) => all.iter().for_each(|condition| self.add(condition)),
            E::Constant(value) => self.is_impossible |= *value != Value::Boolean(true),
            E::Compare(comparison, left, right) => match (&**left, &**right) {
                (E::Column(column), E::Constant(value)) => {
                    self.compare(*column, *comparison, value);
                }
                (E::Constant(value), E::Column(column)) => {
                    self.compare(*column, comparison.reversed(), value);
                }
                _ => {}
            },
            E::Between(value, low, high) => {
                let E::Column(column) = **value else { return };
                if let E::Constant(low) = &**low {
                    self.compare(column, Comparison::GreaterOrEqual, low);
                }
                if let E::Constant(high) = &**high {
                    self.compare(column, Comparison::LessOrEqual, high);
                }
            }
            E::In(value, list) => {
                let values = list.iter().map(|item| match item {
                    E::Constant(value) => Some(value),
                    _ => None,
                });
                if let (E::Column(column), Some(values)) = (&**value, values.collect()) {
                    self.one_of(*column, values);
                }
            }
            E::Or(all) => {
                if let [only] = &merge_sides(all)[..] {
                    self.add(only);
                }
            }
            E::IsNull(value) => {
                if let E::Column(column) = **value {
                    self.set_values(column, vec![Value::Null]);
                }
            }
            _ => {}
        }
    }

    fn compare(&mut self, column: usize, comparison: Comparison, value: &Value) {
        if *value == Value::Null {
            self.is_impossible = true;
            return;
        }
        let column_type = self.table.columns[column].column_type;
        let limit = &mut self.columns[column];
        match comparison {
            Comparison::Equal => self.one_of(column, vec![value]),
            Comparison::NotEqual => {}
            Comparison::Greater | Comparison::GreaterOrEqual => {
                let is_included = comparison == Comparison::GreaterOrEqual;
                let start = bound(column_type, value, is_included, f64::ceil);
                if is_tighter(&start, &limit.start, Ordering::Greater) {
                    limit.start = start;
                }
            }
            Comparison::Less | Comparison::LessOrEqual => {
                let is_included = comparison == Comparison::LessOrEqual;
                let end = bound(column_type, value, is_included, f64::floor);
                if is_tighter(&end, &limit.end, Ordering::Less) {
                    limit.end = end;
                }
            }
        }
    }

    fn one_of(&mut self, column: usize, values: Vec<&Value>) {
        let column_type = self.table.columns[column].column_type;
        let stored = values.into_iter().filter_map(|value| {
            let stored = convert(column_type, value, f64::floor)?;
            // Otherwise no row can have it, such as 1.5 in an integer column.
            (stored.compare(value) == Some(Ordering::Equal)).then_some(stored)
        });
        let mut stored: Vec<_> = stored.collect();
        // All have the same type, and none is NULL.
        stored.sort_by(|a, b| a.compare(b).unwrap_or(Ordering::Equal));
        stored.dedup_by(|a, b| a.compare(b) == Some(Ordering::Equal));
        self.set_values(column, stored);
    }

    fn set_values(&mut self, column: usize, values: Vec<Value>) {
        self.is_impossible |= values.is_empty();
        let known = &mut self.columns[column].values;
        if known
            .as_ref()
            .is_none_or(|known| values.len() < known.len())
        {
            *known = Some(values);
        }
    }

    /// Returns the ranges to read from something that is sorted by some columns.
    fn access(&self, index: Option<usize>, sorted_by: &[usize], columns: Columns) -> Access {
        let mut access = Access {
            index,
            ranges: Vec::new(),
            columns,
            equal: 0,
            has_limits: false,
            rows: 0,
        };
        // Every combination of the known values of the first columns.
        let mut prefixes = vec![Vec::new()];
        for column in sorted_by {
            let Some(values) = &self.columns[*column].values else {
                break;
            };
            if prefixes.len() * values.len() > MAX_RANGES {
                break;
            }
            let longer = prefixes.iter().flat_map(|prefix| {
                let prefix: &Vec<Value> = prefix;
                let values = values.iter().cloned();
                values.map(|value| [prefix.as_slice(), &[value]].concat())
            });
            prefixes = longer.collect();
            access.equal += 1;
        }
        let next = sorted_by.get(access.equal).map(|next| &self.columns[*next]);
        let (start, end) = next.map_or((&Bound::Unbounded, &Bound::Unbounded), |next| {
            (&next.start, &next.end)
        });
        access.has_limits = (start, end) != (&Bound::Unbounded, &Bound::Unbounded);
        if self.is_impossible {
            return access;
        }
        let ranges = prefixes.into_iter().map(|prefix| {
            let with = |value: &Value| [prefix.as_slice(), std::slice::from_ref(value)].concat();
            let whole = || match prefix.is_empty() {
                true => Bound::Unbounded,
                false => Bound::Included(prefix.clone()),
            };
            let start = match start {
                // NULL sorts first, but is not less than anything.
                Bound::Unbounded if access.has_limits => Bound::Excluded(with(&Value::Null)),
                Bound::Unbounded => whole(),
                start => start.as_ref().map(with),
            };
            let end = match end {
                Bound::Unbounded => whole(),
                end => end.as_ref().map(with),
            };
            Range { start, end }
        });
        access.ranges = ranges.collect();
        access
    }
}

/// Returns a limit for a column of this type. It may let more values through than
/// the original one, but never less.
fn bound(
    column_type: Type,
    value: &Value,
    is_included: bool,
    round: fn(f64) -> f64,
) -> Bound<Value> {
    match convert(column_type, value, round) {
        Some(stored) if is_included || stored.value_type() != value.value_type() => {
            Bound::Included(stored)
        }
        Some(stored) => Bound::Excluded(stored),
        None => Bound::Unbounded,
    }
}

/// Returns the value, or one close to it, as a column of this type can have it.
fn convert(column_type: Type, value: &Value, round: fn(f64) -> f64) -> Option<Value> {
    match (column_type, value) {
        (Type::Integer, Value::Real(value)) if value.is_nan() => None,
        // Too large ones become the largest integer.
        (Type::Integer, Value::Real(value)) => Some(Value::Integer(round(*value) as i64)),
        (Type::Real, Value::Integer(value)) => Some(Value::Real(*value as f64)),
        (_, Value::Null) => None,
        _ => Some(value.clone()),
    }
}

/// `tighter` is how the value of a tighter bound compares with that of another.
fn is_tighter(new: &Bound<Value>, old: &Bound<Value>, tighter: Ordering) -> bool {
    let value = |bound: &Bound<Value>| match bound {
        Bound::Included(value) | Bound::Excluded(value) => Some(value.clone()),
        Bound::Unbounded => None,
    };
    match (value(new), value(old)) {
        (None, _) => false,
        (_, None) => true,
        (Some(new_value), Some(old_value)) => match new_value.compare(&old_value) {
            Some(Ordering::Equal) => matches!(new, Bound::Excluded(_)),
            order => order == Some(tighter),
        },
    }
}

impl SelectPlan {
    /// Returns a line for each part of the plan, such as `search users by index by_age
    /// (age =), about 12 rows`. Shows no values, as they can be long.
    pub fn describe(&self) -> Vec<String> {
        match &self.source {
            Some(Source { table, parts }) => {
                let parts = parts.iter();
                parts.map(|part| part.access.describe(table)).collect()
            }
            None => vec!["no table".to_owned()],
        }
    }
}

impl Access {
    fn describe(&self, table: &Table) -> String {
        let name = &table.name;
        let rows = self.rows;
        if self.ranges.is_empty() {
            return "nothing to read, the condition is never true".to_owned();
        }
        let (by, columns) = match self.index(table) {
            Some(index) => (format!("index {}", index.name), &index.columns),
            None if self.equal == 0 && !self.has_limits => {
                return format!("read all of {name}, about {rows} rows");
            }
            None => ("primary key".to_owned(), &table.primary_key),
        };
        let used = self.equal + usize::from(self.has_limits);
        let columns = columns[..used].iter().enumerate().map(|(i, column)| {
            let column = &table.columns[*column].name;
            let limit = if i < self.equal { "=" } else { "in a range" };
            format!("{column} {limit}")
        });
        let columns = columns.collect::<Vec<_>>().join(", ");
        let places = match self.ranges.len() {
            1 => String::new(),
            places => format!(" in {places} places"),
        };
        let only = match self.columns.only_index() {
            true => ", without reading the table",
            false => "",
        };
        format!("search {name} by {by} ({columns}){places}{only}, about {rows} rows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Database,
        sql::{execute, parse, syntax::Statement},
        store::{MAIN_BRANCH, MemoryStore},
        test_util::{Random, run},
    };

    fn execute_all(db: &Database<MemoryStore>, statements: &[&str]) {
        for sql in statements {
            run(db.execute(MAIN_BRANCH, sql, &[])).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    fn parsed(sql: &str) -> Select {
        match parse::parse(sql).unwrap().0 {
            Statement::Select(select) => select,
            other => panic!("{other:?}"),
        }
    }

    /// Returns a number that is often close to the ones in the tables.
    fn number(random: &mut Random) -> String {
        match random.below(12) {
            0 => "NULL".into(),
            1 => "1e300".into(),
            2 => "-1e300".into(),
            3 => "9007199254740993".into(),
            4 => "-9223372036854775808".into(),
            5 => "9223372036854775807".into(),
            6..8 => format!("{}.5", random.below(7)),
            8 => format!("{}.0", random.below(7)),
            _ => format!("{}", random.below(8)),
        }
    }

    fn text(random: &mut Random) -> String {
        ["''", "'a'", "'ab'", "'b'", "NULL"][random.below(5)].into()
    }

    fn condition(random: &mut Random) -> String {
        if random.below(4) == 0 {
            let sides = (0..2 + random.below(3)).map(|_| match random.below(3) {
                0 => format!("{} AND {}", simple(random), simple(random)),
                _ => simple(random),
            });
            return format!("({})", sides.collect::<Vec<_>>().join(" OR "));
        }
        simple(random)
    }

    fn simple(random: &mut Random) -> String {
        let (column, value): (_, fn(&mut Random) -> String) = [
            ("a", number as _),
            ("b", number as _),
            ("x", number as _),
            ("t", text as _),
        ][random.below(4)];
        let operator = ["=", "=", "<", "<=", ">", ">=", "<>"][random.below(7)];
        let mut value = || value(random);
        let (first, second, third) = (value(), value(), value());
        match random.below(12) {
            0 => format!("{column} BETWEEN {first} AND {second}"),
            1 | 2 => format!("{column} IN ({first}, {second}, {third})"),
            3 => format!("{column} IS NULL"),
            4 => format!("{first} {operator} {column}"),
            5 => format!("NOT {column} {operator} {first}"),
            6 => format!("({column} = {first} OR {column} = {second})"),
            _ => format!("{column} {operator} {first}"),
        }
    }

    #[test]
    fn every_way_to_read_gives_the_same_rows() {
        let db = Database::new(MemoryStore::new());
        execute_all(
            &db,
            &[
                "CREATE TABLE r (a INT, b INT, x REAL, t TEXT, id INT, PRIMARY KEY (a, x, id))",
                "CREATE INDEX by_b ON r (b)",
                "CREATE INDEX by_tb ON r (t, b)",
                "CREATE INDEX by_xat ON r (x, a, t)",
                "CREATE UNIQUE INDEX by_btid ON r (b, t, id)",
            ],
        );
        let mut random = Random(1);
        for id in 0..400 {
            // The first two are the primary key.
            let key = |text: String| if text == "NULL" { "3".into() } else { text };
            let a = match random.below(20) {
                0 => "9223372036854775807".into(),
                1 => "-9223372036854775808".into(),
                _ => random.below(8).to_string(),
            };
            let x = key(number(&mut random));
            let b = match random.below(6) {
                0 => "NULL".into(),
                _ => random.below(8).to_string(),
            };
            let t = text(&mut random);
            let sql = format!("INSERT INTO r VALUES ({a}, {b}, {x}, {t}, {id})");
            execute_all(&db, &[&sql]);
        }
        let snapshot = run(db.read(MAIN_BRANCH)).unwrap();

        let (mut with_rows, mut used) = (0, [0; 5]);
        let (mut only_index, mut split_count) = (0, 0);
        let read = |plan: &SelectPlan| {
            let mut rows = run(execute::run_select(&snapshot, plan)).unwrap().rows;
            let id = |row: &Vec<Value>| row.last().unwrap().clone();
            rows.sort_by(|left, right| id(left).compare(&id(right)).unwrap());
            rows
        };
        for _ in 0..20_000 {
            let conditions: Vec<_> = (0..1 + random.below(4))
                .map(|_| condition(&mut random))
                .collect();
            let outputs = ["*", "id", "b, b + 1, b, id", "t, a, id", "x, id"][random.below(5)];
            let sql = format!("SELECT {outputs} FROM r WHERE {}", conditions.join(" AND "));
            let mut plan = run(plan_select(&snapshot, &parsed(&sql), &[])).unwrap();
            let mut results = vec![(String::new(), read(&plan))];
            let table = plan.source.as_ref().unwrap().table.clone();
            let needed = Needed::new(&table, plan.filter.as_ref(), &plan.outputs);
            let mut limits = Limits::none(&table);
            let read_all = ways(&limits, &needed);
            limits.add(plan.filter.as_ref().unwrap());

            let mut choices = Vec::new();
            for access in read_all.into_iter().chain(ways(&limits, &needed)) {
                used[access.index.map_or(0, |index| index + 1)] += 1;
                only_index += usize::from(access.columns.only_index());
                choices.push(vec![Part {
                    access,
                    condition: None,
                }]);
            }
            for sides in splits(plan.filter.as_ref().unwrap()) {
                let parts = run(split(&snapshot, &limits, sides, &needed, u64::MAX)).unwrap();
                choices.push(parts.unwrap().1);
                split_count += 1;
            }
            for parts in choices {
                let parts = std::mem::replace(&mut plan.source.as_mut().unwrap().parts, parts);
                results.push((plan.describe().join("\n"), read(&plan)));
                drop(parts);
            }
            for (way, rows) in &results {
                assert_eq!(rows, &results[0].1, "{sql}\n{way}");
            }
            let results: Vec<_> = results.into_iter().map(|(_, rows)| rows).collect();
            with_rows += usize::from(!results[0].is_empty());
        }
        assert!(with_rows > 2_000, "only {with_rows} queries found rows");
        assert!(
            only_index > 2_000 && split_count > 2_000,
            "{only_index} {split_count}"
        );
        assert!(used.iter().all(|count| *count > 2_000), "{used:?}");
    }

    fn explain(db: &Database<MemoryStore>, condition: &str) -> String {
        explain_select(db, &format!("* FROM p WHERE {condition}"))
    }

    fn explain_select(db: &Database<MemoryStore>, select: &str) -> String {
        let sql = format!("EXPLAIN SELECT {select}");
        let result = run(db.execute(MAIN_BRANCH, &sql, &[])).unwrap();
        let lines = result.rows.iter().map(|row| match &row[..] {
            [Value::Text(line)] => line.clone(),
            other => panic!("{other:?}"),
        });
        lines.collect::<Vec<_>>().join("; ")
    }

    #[test]
    fn an_index_does_not_change_the_sign_of_zero() {
        let db = Database::new(MemoryStore::new());
        execute_all(
            &db,
            &[
                "CREATE TABLE z (id INT PRIMARY KEY, x REAL)",
                "CREATE INDEX by_x ON z (x)",
                "INSERT INTO z VALUES (1, -0.0), (2, 1), (3, 2), (4, 3), (5, 4), (6, 5)",
            ],
        );
        let result = run(db.execute(MAIN_BRANCH, "SELECT x FROM z WHERE x = 0", &[])).unwrap();
        // -0.0 equals 0.0, so compare the text.
        assert_eq!(format!("{:?}", result.rows), "[[Real(-0.0)]]");
    }

    #[test]
    fn every_number_is_less_than_nan() {
        let db = Database::new(MemoryStore::new());
        execute_all(
            &db,
            &[
                "CREATE TABLE n (id INT PRIMARY KEY)",
                "INSERT INTO n VALUES (-5), (0), (5)",
            ],
        );
        for (condition, expected) in [("id < ?", 3), ("id > ?", 0), ("id = ?", 0)] {
            let sql = format!("SELECT id FROM n WHERE {condition}");
            let result = run(db.execute(MAIN_BRANCH, &sql, &[Value::Real(f64::NAN)])).unwrap();
            assert_eq!(result.rows.len(), expected, "{condition}");
        }
    }

    #[test]
    fn the_cheapest_way_is_chosen() {
        let db = Database::new(MemoryStore::new());
        execute_all(
            &db,
            &[
                "CREATE TABLE p (id INT PRIMARY KEY, email TEXT UNIQUE, age INT, city INT)",
                "CREATE INDEX by_age ON p (age)",
                "CREATE INDEX by_city_age ON p (city, age)",
            ],
        );
        let rows = (0..10_000).map(|id| format!("({id}, 'e{id}', {}, {})", id % 100, id % 7));
        let rows = rows.collect::<Vec<_>>().join(", ");
        execute_all(&db, &[&format!("INSERT INTO p VALUES {rows}")]);

        for (condition, expected) in [
            (
                "id > 9000 AND id > 9900 AND id > 9500 AND id IN (id)",
                "search p by primary key (id in a range), about 99 rows",
            ),
            (
                "id > 99.5 AND id < 101.5",
                "search p by primary key (id in a range), about 2 rows",
            ),
            (
                "email IS NULL",
                "search p by index p_email_key (email =), about 0 rows",
            ),
            ("true", "read all of p, about 10000 rows"),
            ("id = 5", "search p by primary key (id =), about 1 rows"),
            (
                "id = 5 AND age = 5",
                "search p by primary key (id =), about 1 rows",
            ),
            ("id = 2 + 3", "search p by primary key (id =), about 1 rows"),
            (
                "id IN (5, 3, 5)",
                "search p by primary key (id =) in 2 places, about 2 rows",
            ),
            (
                "id >= 100 AND 200 > id",
                "search p by primary key (id in a range), about 100 rows",
            ),
            (
                "email = 'e7'",
                "search p by index p_email_key (email =), about 1 rows",
            ),
            (
                "age = 5",
                "search p by index by_age (age =), about 100 rows",
            ),
            // Reading everything in order is faster than many single rows.
            ("age < 90", "read all of p, about 10000 rows"),
            (
                "age < 3",
                "search p by index by_age (age in a range), about 300 rows",
            ),
            (
                "age = 5 AND id < 50",
                "search p by primary key (id in a range), about 50 rows",
            ),
            (
                "city = 3 AND age = 5",
                "search p by index by_city_age (city =, age =), about 14 rows",
            ),
            (
                "age IS NULL",
                "search p by index by_age (age =), about 0 rows",
            ),
            (
                "age = 5 OR id = 3",
                "search p by index by_age (age =), about 100 rows; search p by primary key (id =), about 1 rows",
            ),
            (
                "id = 5 OR 7 = id OR id IN (9, 5)",
                "search p by primary key (id =) in 3 places, about 3 rows",
            ),
            ("age = 5 OR city + 1 = 3", "read all of p, about 10000 rows"),
            ("age < 50 OR id = 3", "read all of p, about 10000 rows"),
            ("id = NULL", "nothing to read, the condition is never true"),
            ("id = 1.5", "nothing to read, the condition is never true"),
            (
                "id = 1 AND false",
                "nothing to read, the condition is never true",
            ),
        ] {
            assert_eq!(explain(&db, condition), expected, "{condition}");
        }

        for (select, expected) in [
            (
                "id, age FROM p WHERE age < 90",
                "search p by index by_age (age in a range), without reading the table, about 9000 rows",
            ),
            (
                "id FROM p WHERE age < 3 AND city = 1",
                "search p by index by_city_age (city =, age in a range), without reading the table, about 43 rows",
            ),
            (
                "id FROM p WHERE age < 3 AND email > 'x'",
                "search p by index p_email_key (email in a range), about 0 rows",
            ),
        ] {
            assert_eq!(explain_select(&db, select), expected, "{select}");
        }
    }
}
