//! Chooses how to find the rows that a statement needs.
//!
//! The rows can come from the table, which is sorted by primary key, or from an
//! index. Of both, only the ranges that can match the condition are read. The
//! planner counts how many rows are in them, and takes the cheapest way.
//!
//! Ranges may have rows that do not match, so the whole condition is still checked
//! for each row. A wrong choice is slow, but the result is always correct.

use std::{cmp::Ordering, fmt, ops::Bound};

use super::{
    bind::{Output, Scope},
    expression::Expression,
    syntax::{Comparison, Select},
};
use crate::{
    Result,
    btree::Reader,
    relational::{Index, Table, Type, Value, find_table, rows},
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

pub struct Source {
    pub table: Table,
    pub access: Access,
}

/// Which rows to read from a table.
#[derive(Clone, Debug, PartialEq)]
pub struct Access {
    /// The position of an index in the table, or `None` to read the table itself.
    pub index: Option<usize>,
    /// Sorted, and without overlaps, so that no row is read twice. Empty if the
    /// condition can never be true.
    pub ranges: Vec<Range>,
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
    let source = match table {
        Some(table) => {
            let access = choose(reader, &table, filter.as_ref()).await?;
            Some(Source { table, access })
        }
        None => None,
    };
    Ok(SelectPlan {
        source,
        filter,
        outputs,
    })
}

async fn choose(
    reader: &impl Reader,
    table: &Table,
    filter: Option<&Expression>,
) -> Result<Access> {
    let mut ways = ways(table, filter);
    // At most one row, so nothing can be better.
    let is_point = |way: &Access| way.ranges.len() <= 1 && way.is_unique(table);
    if let Some(found) = ways.iter().position(is_point) {
        let mut way = ways.swap_remove(found);
        way.rows = way.ranges.len() as u64;
        return Ok(way);
    }

    let mut best: Option<(u64, Access)> = None;
    for mut way in ways {
        way.rows = way.count_rows(reader, table).await?;
        let cost = way.cost();
        if best.as_ref().is_none_or(|(lowest, _)| cost < *lowest) {
            best = Some((cost, way));
        }
    }
    Ok(best.expect("the table can always be read").1)
}

/// Returns every useful way to read the rows that can match, each without its
/// number of rows. The first one reads the table itself.
fn ways(table: &Table, filter: Option<&Expression>) -> Vec<Access> {
    let mut limits = Limits::none(table);
    if let Some(filter) = filter {
        limits.add(filter);
    }
    let mut ways = vec![limits.access(None, &table.primary_key)];
    for (position, index) in table.indexes.iter().enumerate() {
        let way = limits.access(Some(position), &index.columns);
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
            Some(_) => INDEX_ROW_COST,
        };
        self.ranges.len() as u64 * RANGE_COST + self.rows * row_cost
    }
}

/// What the condition says about each column of the table.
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

    /// Returns the ranges to read from something that is sorted by `columns`.
    fn access(&self, index: Option<usize>, columns: &[usize]) -> Access {
        let mut access = Access {
            index,
            ranges: Vec::new(),
            equal: 0,
            has_limits: false,
            rows: 0,
        };
        // Every combination of the known values of the first columns.
        let mut prefixes = vec![Vec::new()];
        for column in columns {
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
        let next = columns.get(access.equal).map(|next| &self.columns[*next]);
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

/// Describes the plan, such as `search users by index by_age (age > ?), about 12
/// rows`. Shows no values, as they can be long.
impl fmt::Display for SelectPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(Source { table, access }) = &self.source else {
            return f.write_str("no table");
        };
        let name = &table.name;
        if access.ranges.is_empty() {
            return write!(f, "nothing to read, the condition is never true");
        }
        let columns = match access.index(table) {
            Some(index) => {
                write!(f, "search {name} by index {}", index.name)?;
                &index.columns
            }
            None if access.equal == 0 && !access.has_limits => {
                return write!(f, "read all of {name}, about {} rows", access.rows);
            }
            None => {
                write!(f, "search {name} by primary key")?;
                &table.primary_key
            }
        };
        let used = access.equal + usize::from(access.has_limits);
        let columns = columns[..used].iter().enumerate().map(|(i, column)| {
            let column = &table.columns[*column].name;
            let limit = if i < access.equal { "=" } else { "in a range" };
            format!("{column} {limit}")
        });
        let columns = columns.collect::<Vec<_>>().join(", ");
        write!(f, " ({columns})")?;
        if access.ranges.len() > 1 {
            write!(f, " in {} places", access.ranges.len())?;
        }
        write!(f, ", about {} rows", access.rows)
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
        for _ in 0..20_000 {
            let conditions: Vec<_> = (0..1 + random.below(4))
                .map(|_| condition(&mut random))
                .collect();
            let sql = format!("SELECT * FROM r WHERE {}", conditions.join(" AND "));
            let mut plan = run(plan_select(&snapshot, parsed(&sql), &[])).unwrap();
            let source = plan.source.as_mut().unwrap();
            let chosen = source.access.clone();
            let table = source.table.clone();
            let mut read_all = ways(&table, None);
            let mut ways = ways(&table, plan.filter.as_ref());
            assert!(ways.iter().any(|way| way.ranges == chosen.ranges));
            ways.append(&mut read_all);

            let mut results = Vec::new();
            for way in ways.iter().rev() {
                used[way.index.map_or(0, |index| index + 1)] += 1;
                plan.source.as_mut().unwrap().access = way.clone();
                let mut rows = run(execute::run_select(&snapshot, &plan)).unwrap().rows;
                rows.sort_by(|left, right| left[4].compare(&right[4]).unwrap());
                results.push(rows);
            }
            for (way, rows) in ways.iter().rev().zip(&results) {
                assert_eq!(rows, &results[0], "{sql}\n{way:?}");
            }
            with_rows += usize::from(!results[0].is_empty());
        }
        assert!(with_rows > 2_000, "only {with_rows} queries found rows");
        assert!(used.iter().all(|count| *count > 2_000), "{used:?}");
    }

    fn explain(db: &Database<MemoryStore>, condition: &str) -> String {
        let sql = format!("EXPLAIN SELECT * FROM p WHERE {condition}");
        let result = run(db.execute(MAIN_BRANCH, &sql, &[])).unwrap();
        match &result.rows[..] {
            [row] => match &row[..] {
                [Value::Text(text)] => text.clone(),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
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
            ("age = 5 OR id = 3", "read all of p, about 10000 rows"),
            ("id = NULL", "nothing to read, the condition is never true"),
            ("id = 1.5", "nothing to read, the condition is never true"),
            (
                "id = 1 AND false",
                "nothing to read, the condition is never true",
            ),
        ] {
            assert_eq!(explain(&db, condition), expected, "{condition}");
        }
    }
}
