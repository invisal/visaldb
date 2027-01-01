//! Chooses how to find the rows that a statement needs.
//!
//! The rows can come from the table, which is sorted by primary key, or from an
//! index. Of both, only the ranges that can match the condition are read. The
//! planner counts how many rows are in them, and takes the cheapest way.
//!
//! Ranges may have rows that do not match, so the whole condition is still checked
//! for each row. A wrong choice is slow, but the result is always correct.

mod each;
mod from;
mod hops;
mod implied;
mod join;
mod subquery;

use std::{
    borrow::Cow,
    cell::RefCell,
    cmp::Ordering,
    collections::HashMap,
    ops::Bound,
    sync::{Arc, Mutex, PoisonError},
};

use super::{
    bind::{
        Inputs, Output, Outside, Parameters, Scope, ScopeColumns, ScopeTable, SubqueryInfo,
        expect_sortable, expect_type_of,
    },
    expression::Expression,
    group::{Aggregate, Grouping},
    like::{Rest, after_prefix},
    plpgsql::Variables,
    prepared::Known,
    search::SearchFunction,
    syntax::{
        self, Comparison, Delete, Direction, FromTable, Function, Insert, InsertSource, Select,
        Statement, Subquery, TableReference, Update,
    },
    upsert::Upsert,
};
pub use from::Relation;
use from::{Conditions, Joined, Tables, bind_from, described, find_tables, read_tables};
pub use hops::Hops;
use join::{Input, plan_joins};
pub use join::{Join, Method};
use subquery::take_conditions;
pub use subquery::{
    AllAtOnce, Applied, Apply, analyze, is_in_view, plan_all_at_once, plan_batch, plan_subquery,
};

use crate::{
    Error, Result,
    btree::{Order, Reader},
    relational::{
        Column, Date, Decimal, Event, Index, MAX_SMALL_DIGITS, Numbering, Rounding, Size, Table,
        Type, Value,
        blocks::Block,
        queue,
        rows::{self, Columns},
    },
    search::{Lookup, Query},
};

/// Cost of reading one row through an index, where 1 is the cost of the next row
/// of a table. The index only has the primary key, with which the row is then
/// looked up. Measured with all pages in memory: an index is faster until it finds
/// about a fifth of the table.
const INDEX_ROW_COST: u64 = 5;

/// Cost of going down the tree to the start of a range.
const RANGE_COST: u64 = 5;
/// Making the text of a row into terms, to check it against a full-text query.
const TERMS_ROW_COST: u64 = 20;

/// Most ranges to read, as with `a IN (...) AND b IN (...)` each combination is one.
const MAX_RANGES: usize = 10_000;

/// Most parts to split an OR into. Each one has to be planned.
const MAX_PARTS: usize = 50;

/// Number of ranges in which to count rows. With more, the others are assumed to
/// have as many.
const COUNTED_RANGES: usize = 8;

/// Cost of sorting one row, where 1 is the cost of reading it.
const SORT_ROW_COST: u64 = 2;

/// How many rows to expect for each that matches a condition about which the planner
/// knows nothing.
const UNKNOWN_SELECTIVITY: u64 = 10;

/// How to run a SELECT.
///
/// ```text
/// limit               skips the first rows, and stops after enough of them
///   sort              if the rows do not come in the right order already
///     row numbers     counts the rows for each `row_number()`, once all are there
///     distinct        removes rows that are equal to an earlier one; or for DISTINCT ON,
///                     after sorting, those with the keys of the one before
///       outputs       calculates the columns of the result
///         group       makes one row of each group of rows
///         hops        or reads only one row of each group, which is then in no other step
///           applies   add the results of subqueries that depend on the row
///             joins   add the matching rows of other tables
///             filter  keeps the rows where this is true
///             source  reads rows of the table, or one empty row without a table
/// ```
pub struct SelectPlan {
    pub source: Option<Source>,
    /// With joins, this is only for the first table.
    pub filter: Option<Expression>,
    pub joins: Vec<Join>,
    /// With joins, a row has the columns of all tables. Those of the first one start here.
    pub start: usize,
    /// The subqueries that have to run for each row. Each one adds a column after those of
    /// the tables.
    pub applies: Vec<Apply>,
    pub row_width: usize,
    /// With this, the outputs use the rows of the groups.
    pub group: Option<Grouping>,
    /// If not empty, the aggregates of the group are found with these, and not with the source.
    pub apart: Vec<Apart>,
    /// Reads one row of each group. The source has one part, and is where the groups are.
    pub hops: Option<Hops>,
    pub distinct: bool,
    /// DISTINCT ON: the positions in the outputs of the keys. Of sorted rows with equal keys,
    /// only the first is kept.
    pub distinct_on: Vec<usize>,
    /// The columns of the result, followed by others that are only for sorting.
    pub outputs: Vec<Output>,
    /// Number of columns in the result.
    pub width: usize,
    pub row_numbers: Vec<RowNumber>,
    /// Empty if there is no need to sort.
    pub sort: Vec<SortKey>,
    pub limit: Limit,
    /// What all joins cost, where 1 is the cost of the next row of a table.
    pub join_cost: u64,
    /// Of the rows that the last join adds to a row, one is as good as all.
    pub only_exists: bool,
    /// Only so many rows of the first table are needed, before the joins and subqueries.
    pub first: Option<First>,
}

/// The rows of the first table that can be in the result: the first ones in this order.
///
/// `SELECT t.id, count(c.id) FROM tickets t LEFT JOIN comments c ON ... WHERE t.team = 7
/// GROUP BY t.id ORDER BY t.id DESC LIMIT 20` has a row for each ticket of the team, in an
/// order that only the ticket decides. So the 20 tickets are known before the join, and the
/// comments of the others are not looked for.
#[derive(Debug, PartialEq)]
pub struct First {
    /// What to sort by, where `output` is a column of the first table.
    pub keys: Vec<SortKey>,
    pub rows: usize,
}

/// Some of the aggregates, with their own way to read the rows. For `min(id), max(id)`, the first
/// one stops after the first row, and the other one after the last.
pub struct Apart {
    /// Has only these aggregates, and no keys.
    pub grouping: Grouping,
    /// Where they are in the group of the plan.
    pub positions: Vec<usize>,
    pub source: Source,
}

/// A `row_number() OVER (PARTITION BY ... ORDER BY ...)`.
pub struct RowNumber {
    /// Position in the outputs.
    pub output: usize,
    /// Rows with the same values of these are counted together. The directions mean nothing.
    pub partition: Vec<SortKey>,
    pub order: Vec<SortKey>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    /// Position in the outputs.
    pub output: usize,
    pub direction: Direction,
}

/// Which rows of the result to return.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Limit {
    pub offset: usize,
    /// `None` returns all of them.
    pub count: Option<usize>,
}

impl Limit {
    /// Returns how many rows are needed, with those that are skipped.
    pub fn needed(self) -> Option<usize> {
        self.count.map(|count| count.saturating_add(self.offset))
    }
}

/// Everything that comes after finding the rows.
struct Shape {
    group: Option<Grouping>,
    distinct: bool,
    distinct_on: Vec<usize>,
    outputs: Vec<Output>,
    width: usize,
    row_numbers: Vec<RowNumber>,
    sort: Vec<SortKey>,
    limit: Limit,
    only_exists: bool,
}

impl Shape {
    fn unsorted(outputs: Vec<Output>) -> Self {
        Self {
            group: None,
            distinct: false,
            distinct_on: Vec::new(),
            width: outputs.len(),
            outputs,
            row_numbers: Vec::new(),
            sort: Vec::new(),
            limit: Limit::default(),
            only_exists: false,
        }
    }
}

/// The rows of all parts together.
pub struct Source {
    pub table: Relation,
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
/// What a full-text index is asked.
#[derive(Debug, PartialEq)]
pub struct SearchQuery {
    pub query: Query,
    /// The `document @@ query` of the filter that this is from.
    pub condition: Expression,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Access {
    /// The position of an index in the table, or `None` to read the table itself.
    pub index: Option<usize>,
    /// The position of a full-text index in the table, if the rows are found by their
    /// words. Then there is no other index, and each range is for one term or for all that
    /// start the same.
    pub search: Option<usize>,
    /// What that index is asked. The rows come from `Search::find` then, and the ranges
    /// only say about how many there are.
    pub query: Option<Arc<SearchQuery>>,
    /// Sorted, and without overlaps, so that no row is read twice. Empty if the
    /// condition can never be true.
    pub ranges: Vec<Range>,
    pub columns: Columns,
    /// The columns for rows that are only skipped.
    pub skip_columns: Columns,
    /// Also goes through the ranges in this order.
    pub order: Order,
    /// The ranges have all rows that match the condition, and no others.
    pub is_exact: bool,
    /// Number of the first columns with known values.
    equal: usize,
    /// The column after them is limited too.
    has_limits: bool,
    /// So many of the first columns have no condition: their values are all that the index
    /// has, see `plan/each.rs`.
    each: usize,
    /// About how many rows will be read.
    rows: u64,
    /// For a time series: which of its blocks can have rows that match.
    pub blocks: Option<BlockLimits>,
}

/// What the condition says about the two columns that the blocks of a time series are
/// sorted by. A block whose rows are all outside of one of them is not read.
#[derive(Clone, Debug, PartialEq)]
pub struct BlockLimits {
    pub time: ColumnLimit,
    /// Of the column that says what a row belongs to, if the table has one.
    pub series: Option<ColumnLimit>,
    /// What it says about the other columns, for those that it says something about.
    others: Vec<(usize, ColumnLimit)>,
    /// All of these limits together say the same as the condition, so it is true for all rows
    /// within them, and for no others.
    is_exact: bool,
}

impl BlockLimits {
    fn new(limits: &Limits<'_>) -> Option<Self> {
        let series = limits.table.series.as_ref()?;
        let of = |column: &usize| limits.columns[*column].clone();
        let first = series.columns.first();
        let others = limits.columns.iter().enumerate();
        let others = others.filter(|(column, limit)| {
            *column != series.time && Some(column) != first && limit.is_limited()
        });
        let others: Vec<_> = others
            .map(|(column, limit)| (column, limit.clone()))
            .collect();
        // A limit on something that is no column is not looked at here.
        let columns = limits.table.columns.len();
        Some(Self {
            time: of(&series.time),
            series: first.map(of),
            is_exact: limits.is_exact && others.iter().all(|(column, _)| *column < columns),
            others,
        })
    }

    /// Returns whether all rows of a block match the condition, so that what is known about
    /// the block is enough, and its rows are not read. `false` if that is not sure.
    pub fn has_all(&self, block: &Block) -> bool {
        let (least, greatest) = &block.time;
        self.is_exact
            && self.others.is_empty()
            && self.has_all_series(block)
            && self.time.has_all(least, greatest)
    }

    /// Returns whether the series of every row of a block is within its limit.
    pub fn has_all_series(&self, block: &Block) -> bool {
        match (&self.series, &block.series) {
            (Some(limit), Some((first, last))) => limit.has_all(first, last),
            (Some(limit), None) => !limit.is_limited(),
            (None, _) => true,
        }
    }

    /// Returns what the condition says about the columns that are neither the time nor the
    /// series, if a row matches exactly when its time is in `time_range`, its series is
    /// within its limit, and each of these columns has a value of its limit: see
    /// `ColumnLimit::has`. `None` if that is not the same as the condition.
    pub fn others(&self) -> Option<&[(usize, ColumnLimit)]> {
        // `IS NULL` is a list with NULL, which `has` does not find.
        let has_null = |(_, limit): &(usize, ColumnLimit)| {
            let values = limit.values.as_deref().unwrap_or_default();
            values.contains(&Value::Null)
        };
        (self.is_exact && !self.others.iter().any(has_null)).then_some(&self.others[..])
    }

    /// Returns the least and the greatest time that a row can have, in microseconds, if the
    /// condition says no more about the time than that it is from one to the other. `None` if
    /// it says something else. For the other columns, see `others`.
    pub fn time_range(&self) -> Option<(i64, i64)> {
        if !self.is_exact || self.time.values.is_some() {
            return None;
        }
        let micros = |value: &Value| match value {
            Value::Instant(time) => Some(time.micros()),
            _ => None,
        };
        let least = match &self.time.start {
            Bound::Unbounded => i64::MIN,
            Bound::Included(start) => micros(start)?,
            Bound::Excluded(start) => micros(start)?.checked_add(1)?,
        };
        let greatest = match &self.time.end {
            Bound::Unbounded => i64::MAX,
            Bound::Included(end) => micros(end)?,
            Bound::Excluded(end) => micros(end)?.checked_sub(1)?,
        };
        Some((least, greatest))
    }

    /// Returns whether the condition says anything about the series of a row.
    pub fn has_series(&self) -> bool {
        self.series.as_ref().is_some_and(ColumnLimit::is_limited)
    }

    /// Returns whether a row of this series can match.
    pub fn is_series(&self, series: &Value) -> bool {
        let limit = self.series.as_ref();
        limit.is_none_or(|limit| limit.can_have(series, series))
    }

    /// Returns whether a block can have a row that matches.
    pub fn can_have(&self, block: &Block) -> bool {
        let (least, greatest) = &block.time;
        let in_series = match (&self.series, &block.series) {
            (Some(limit), Some((first, last))) => limit.can_have(first, last),
            _ => true,
        };
        in_series && self.time.can_have(least, greatest)
    }
}

impl ColumnLimit {
    /// Returns whether a value is within the limit. NULL never is.
    pub fn has(&self, value: &Value) -> bool {
        self.has_all(value, value)
    }

    /// Returns the limit as a first and a last number, if it is no more than that, for a
    /// column whose values are of the kind that `number` takes out of a value.
    pub fn bounds<T>(&self, number: impl Fn(&Value) -> Option<T>) -> Option<(Bound<T>, Bound<T>)> {
        let bound = |bound: &Bound<Value>| {
            Some(match bound {
                Bound::Unbounded => Bound::Unbounded,
                Bound::Included(value) => Bound::Included(number(value)?),
                Bound::Excluded(value) => Bound::Excluded(number(value)?),
            })
        };
        match self.values {
            Some(_) => None,
            None => Some((bound(&self.start)?, bound(&self.end)?)),
        }
    }

    /// Returns whether it says anything.
    fn is_limited(&self) -> bool {
        self.values.is_some() || self.start != Bound::Unbounded || self.end != Bound::Unbounded
    }

    /// Returns whether every value from `least` to `greatest`, which are not NULL, is within
    /// the limit. What cannot be compared counts as outside.
    fn has_all(&self, least: &Value, greatest: &Value) -> bool {
        let is = |a: &Value, b: &Value, wanted: &[Ordering]| {
            a.compare(b).is_some_and(|order| wanted.contains(&order))
        };
        let (less, more) = (Ordering::Less, Ordering::Greater);
        let after_start = match &self.start {
            Bound::Unbounded => true,
            Bound::Included(start) => is(least, start, &[more, Ordering::Equal]),
            Bound::Excluded(start) => is(least, start, &[more]),
        };
        let before_end = match &self.end {
            Bound::Unbounded => true,
            Bound::Included(end) => is(greatest, end, &[less, Ordering::Equal]),
            Bound::Excluded(end) => is(greatest, end, &[less]),
        };
        // Only a block of one value can be all within a list of them.
        let is_value = |value: &Value| {
            is(least, value, &[Ordering::Equal]) && is(greatest, value, &[Ordering::Equal])
        };
        let is_listed = self
            .values
            .as_ref()
            .is_none_or(|values| values.iter().any(is_value));
        after_start && before_end && is_listed
    }

    /// Returns whether a value from `least` to `greatest`, which are not NULL, can be within
    /// the limit. What cannot be compared counts as possible.
    fn can_have(&self, least: &Value, greatest: &Value) -> bool {
        let is = |a: &Value, b: &Value, wanted: &[Ordering]| {
            a.compare(b).is_none_or(|order| wanted.contains(&order))
        };
        let (less, more) = (Ordering::Less, Ordering::Greater);
        let after_start = match &self.start {
            Bound::Unbounded => true,
            Bound::Included(start) => is(greatest, start, &[more, Ordering::Equal]),
            Bound::Excluded(start) => is(greatest, start, &[more]),
        };
        let before_end = match &self.end {
            Bound::Unbounded => true,
            Bound::Included(end) => is(least, end, &[less, Ordering::Equal]),
            Bound::Excluded(end) => is(least, end, &[less]),
        };
        let is_inside = |value: &Value| {
            // The columns are never NULL.
            *value != Value::Null
                && is(least, value, &[less, Ordering::Equal])
                && is(greatest, value, &[more, Ordering::Equal])
        };
        let has_value = self
            .values
            .as_ref()
            .is_none_or(|values| values.iter().any(is_inside));
        after_start && before_end && has_value
    }
}

/// The values of the first columns of a primary key or index.
#[derive(Clone, Debug, PartialEq)]
pub struct Range {
    pub start: Bound<Vec<Value>>,
    pub end: Bound<Vec<Value>>,
}

impl Part {
    /// Returns whether all rows in the ranges match, and no others.
    pub fn is_exact(&self) -> bool {
        self.condition.is_none() && self.access.is_exact
    }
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
    known: &Known,
    select: &Select,
    inputs: Inputs<'_>,
) -> Result<SelectPlan> {
    let shape = |scope: &Scope<'_>| shape(select, scope);
    let filter = select.filter.as_ref();
    plan(reader, known, &select.from, filter, inputs, shape).await
}

fn shape(select: &Select, scope: &Scope<'_>) -> Result<Shape> {
    let aggregates = RefCell::new(Vec::new());
    let scope = Scope {
        aggregates: Some(&aggregates),
        ..*scope
    };
    let mut outputs = scope.outputs(&select.items)?;
    let width = outputs.len();
    let keys = select.group.iter();
    let keys = keys.map(|key| scope.group_key(key, &outputs));
    let keys = keys.collect::<Result<Vec<_>>>()?;
    let having = select.having.as_ref();
    let having = having.map(|having| scope.condition(having)).transpose()?;

    // The position of an expression in the outputs, which gets one that nobody sees if it
    // is not there yet.
    let position_of = |expression: Expression, outputs: &mut Vec<Output>| {
        let same = outputs
            .iter()
            .position(|each| each.expression == expression);
        let output = same.unwrap_or(outputs.len());
        if output == outputs.len() {
            outputs.push(Output {
                name: String::new(),
                is_alias: false,
                expression,
                value_type: None,
            });
        }
        output
    };
    let mut distinct_on = Vec::new();
    for key in &select.distinct_on {
        let expression = scope.order_term(key, &outputs[..width])?;
        let output = position_of(expression, &mut outputs);
        expect_sortable(outputs[output].value_type, "DISTINCT ON")?;
        distinct_on.push(output);
    }
    let mut sort = Vec::new();
    for term in &select.order {
        let expression = scope.order_term(&term.expression, &outputs[..width])?;
        sort.push(SortKey {
            output: position_of(expression, &mut outputs),
            direction: term.direction,
        });
    }
    if !distinct_on.is_empty() && sort.is_empty() {
        let ascending = Direction {
            descending: false,
            nulls_first: true,
        };
        let keys = distinct_on.iter().map(|output| SortKey {
            output: *output,
            direction: ascending,
        });
        sort = keys.collect();
    } else if !distinct_on.is_empty() {
        // Rows with equal keys must be next to each other: ORDER BY starts with all of them.
        let mut covered = Vec::new();
        for key in &sort {
            if distinct_on.iter().all(|each| covered.contains(each)) {
                break;
            }
            if !distinct_on.contains(&key.output) {
                break;
            }
            covered.push(key.output);
        }
        if !distinct_on.iter().all(|each| covered.contains(each)) {
            let reason = "SELECT DISTINCT ON expressions must match initial ORDER BY expressions";
            return Err(Error::InvalidQuery(reason.to_owned()));
        }
    }
    if select.distinct && outputs.len() > width {
        let reason = "with DISTINCT, ORDER BY can only use columns of the result";
        return Err(Error::InvalidQuery(reason.to_owned()));
    }

    if select.distinct {
        (outputs.iter()).try_for_each(|each| expect_sortable(each.value_type, "DISTINCT"))?;
    }

    // After DISTINCT was checked, as this adds columns.
    let mut row_numbers = Vec::new();
    for (partition, order) in select.row_numbers() {
        if select.distinct {
            return Err(Error::Unsupported("DISTINCT with row_number()".into()));
        }
        let ascending = Direction {
            descending: false,
            nulls_first: true,
        };
        let mut keys = |expression, direction, what| {
            let (bound, found) = scope.typed(expression)?;
            expect_sortable(found, what)?;
            Ok(SortKey {
                output: position_of(bound, &mut outputs),
                direction,
            })
        };
        let partition = partition
            .iter()
            .map(|each| keys(each, ascending, "PARTITION BY"));
        let partition = partition.collect::<Result<_>>()?;
        let order = order
            .iter()
            .map(|term| keys(&term.expression, term.direction, "ORDER BY"));
        let order = order.collect::<Result<_>>()?;
        let number = Expression::RowNumber(row_numbers.len());
        row_numbers.push(RowNumber {
            output: position_of(number, &mut outputs),
            partition,
            order,
        });
    }

    let has_aggregates = !aggregates.borrow().is_empty();
    let group = if !keys.is_empty() || having.is_some() || has_aggregates {
        for output in &mut outputs {
            let expression = std::mem::replace(&mut output.expression, NOTHING);
            output.expression = scope.of_group(expression, &keys)?;
        }
        let having = having.map(|having| scope.of_group(having, &keys));
        Some(Grouping {
            having: having.transpose()?,
            keys,
            aggregates: aggregates.take(),
            only_first: false,
            is_sorted: false,
        })
    } else {
        None
    };
    let count = |part: &Option<_>, what| {
        let part = part.as_ref();
        part.map(|part| scope.row_count(part, what)).transpose()
    };
    Ok(Shape {
        group,
        distinct: select.distinct,
        distinct_on,
        outputs,
        width,
        row_numbers,
        sort,
        limit: Limit {
            count: count(&select.limit, "LIMIT")?,
            offset: count(&select.offset, "OFFSET")?.unwrap_or(0),
        },
        only_exists: false,
    })
}

const NOTHING: Expression = Expression::Constant(Value::Null);

/// Plans how to find the rows to delete. The result has what `rows::delete_all` needs.
pub async fn plan_delete(
    reader: &impl Reader,
    known: &Known,
    delete: &Delete,
    inputs: Inputs<'_>,
) -> Result<SelectPlan> {
    let outputs = |scope: &Scope<'_>| {
        let table = scope.tables.first().and_then(ScopeTable::table);
        if let Some(table) = table {
            crate::relational::series::refuse_delete(table)?;
        }
        let every = |table: &Table| (0..table.columns.len()).collect::<Vec<_>>();
        let outputs = table.map_or(Vec::new(), |table| match delete.returning.is_empty() {
            true if !has_trigger(table, Event::Delete) => old_row(table, &every(table)),
            // RETURNING and triggers can use any column.
            _ => (0..table.columns.len())
                .map(|column| column_output(table, column))
                .collect(),
        });
        Ok(Shape::unsorted(outputs))
    };
    let filter = delete.filter.as_ref();
    plan(
        reader,
        known,
        &[only(&delete.table)],
        filter,
        inputs,
        outputs,
    )
    .await
}

/// Plans how to find the rows to update. The result has the old row, as far as
/// `rows::update_all` needs it, followed by the new one.
pub async fn plan_update(
    reader: &impl Reader,
    known: &Known,
    update: &Update,
    inputs: Inputs<'_>,
) -> Result<SelectPlan> {
    let outputs = |scope: &Scope<'_>| {
        let Some(table) = scope.tables.first().and_then(ScopeTable::table) else {
            return Ok(Shape::unsorted(Vec::new()));
        };
        crate::relational::series::refuse_update(table)?;
        let assigned = assigned_columns(table, &update.assignments)?;
        let mut outputs = match has_trigger(table, Event::Update) {
            true => (0..table.columns.len())
                .map(|column| column_output(table, column))
                .collect(),
            false => old_row(table, &assigned),
        };
        let new_row = outputs.len();
        outputs.extend((0..table.columns.len()).map(|column| column_output(table, column)));
        for (column, (_, value)) in assigned.into_iter().zip(&update.assignments) {
            outputs[new_row + column].expression = scope.assigned(value, &table.columns[column])?;
        }
        Ok(Shape::unsorted(outputs))
    };
    let filter = update.filter.as_ref();
    plan(
        reader,
        known,
        &[only(&update.table)],
        filter,
        inputs,
        outputs,
    )
    .await
}

fn has_trigger(table: &Table, event: Event) -> bool {
    table.triggers.iter().any(|trigger| trigger.runs_for(event))
}

pub fn assigned_columns(
    table: &Table,
    assignments: &[(String, syntax::Expression)],
) -> Result<Vec<usize>> {
    let names = assignments.iter().map(|(name, _)| name);
    let positions = table.positions(&names.collect::<Vec<_>>())?;
    check_numbers(table, &positions)?;
    queue::check_updated(table, &positions)?;
    Ok(positions)
}

/// Checks that a statement sets no column that only the database can set.
fn check_numbers(table: &Table, positions: &[usize]) -> Result<()> {
    let mut columns = positions.iter().map(|position| &table.columns[*position]);
    match columns.find(|column| column.numbering == Numbering::Always) {
        Some(column) => Err(Error::InvalidQuery(format!(
            "column {:?} always gets its number from the database",
            column.name
        ))),
        None => Ok(()),
    }
}

/// Returns what an INSERT, UPDATE or DELETE returns for each row.
pub fn returning(
    table: &Table,
    items: &[syntax::SelectItem],
    inputs: Inputs<'_>,
) -> Result<Vec<Output>> {
    let tables = [ScopeTable {
        name: &table.name,
        start: 0,
        width: table.columns.len(),
        columns: ScopeColumns::Table(table),
        merged: &[],
    }];
    let scope = Scope {
        tables: &tables,
        parameters: Parameters::Values(inputs),
        aggregates: None,
        is_exact: false,
        applied: None,
    };
    let outputs = scope.outputs(items)?;
    match outputs.iter().any(|each| each.expression.has_row_number()) {
        true => Err(Error::InvalidQuery(
            "row_number() cannot be used in RETURNING".into(),
        )),
        false => Ok(outputs),
    }
}

/// Returns what TAKE returns for each message: all columns, and its receipt.
pub fn taken_outputs(table: &Table) -> Vec<Output> {
    let columns = (0..table.columns.len()).map(|column| column_output(table, column));
    let receipt = Output {
        name: queue::RECEIPT.to_owned(),
        is_alias: false,
        expression: Expression::receipt(0),
        value_type: Some(Type::Text),
    };
    columns.chain([receipt]).collect()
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
        is_alias: false,
        expression: Expression::Column(column),
        value_type: Some(table.columns[column].column_type),
    }
}

fn only(table: &TableReference) -> FromTable {
    FromTable {
        table: table.clone(),
        query: None,
        is_left: false,
        on: None,
        using: Vec::new(),
    }
}

/// How a table is called in the statement.
fn name(from: &FromTable) -> &str {
    from.table.alias.as_ref().unwrap_or(&from.table.name)
}

struct BoundParts {
    shape: Shape,
    filter: Option<Expression>,
    /// For each table that is joined.
    on: Vec<Option<Expression>>,
}

/// Finds the columns for all expressions.
fn bind(
    from: &[FromTable],
    tables: &Tables<'_>,
    filter: Option<&syntax::Expression>,
    parameters: Parameters<'_>,
    applied: &RefCell<Vec<Applied>>,
    shape: impl FnOnce(&Scope<'_>) -> Result<Shape>,
) -> Result<BoundParts> {
    let scope = Scope {
        tables: &[],
        parameters,
        aggregates: None,
        is_exact: false,
        applied: Some(applied),
    };
    let mut conditions = Conditions::new();
    let bind = |scope: &Scope<'_>| {
        let filter = filter.map(|filter| scope.condition(filter));
        Ok((shape(scope)?, filter.transpose()?))
    };
    let (shape, filter) = bind_from(from, tables, &scope, &mut conditions, bind)?;
    Ok(BoundParts {
        shape,
        filter: all_of(filter.into_iter().chain(conditions.filters).collect()),
        on: conditions.on,
    })
}

fn all_of(mut conditions: Vec<Expression>) -> Option<Expression> {
    match conditions.len() {
        0 | 1 => conditions.pop(),
        _ => Some(Expression::And(conditions)),
    }
}

/// Finds out the types of the parameters, and returns the columns of the result.
pub async fn describe(
    reader: &impl Reader,
    known: &Known,
    statement: &Statement,
    subqueries: &[Subquery],
    types: &mut Vec<Option<Type>>,
) -> Result<Vec<Output>> {
    let found = analyze(reader, known, &from_of(statement), subqueries, types, None).await?;
    let table = |table: &TableReference| Cow::Owned(vec![only(table)]);
    let (from, filter) = match statement {
        Statement::Select(select) => (Cow::Borrowed(&select.from), select.filter.as_ref()),
        Statement::Update(update) => (table(&update.table), update.filter.as_ref()),
        Statement::Delete(delete) => (table(&delete.table), delete.filter.as_ref()),
        Statement::Insert(insert) => {
            let table = TableReference {
                name: insert.table.clone(),
                alias: None,
            };
            (Cow::Owned(vec![only(&table)]), None)
        }
        Statement::Take(take) => {
            let table = known.table(reader, &take.table).await?;
            if table.queue.is_none() {
                let reason = format!(
                    "{} is no queue, so nothing can be taken from it",
                    table.name
                );
                return Err(Error::InvalidQuery(reason));
            }
            return Ok(taken_outputs(&table));
        }
        Statement::Sequence(statement) => {
            let output = statement.output().map(|(name, value_type)| Output {
                name: name.to_owned(),
                is_alias: false,
                expression: Expression::Constant(Value::Null),
                value_type: Some(value_type),
            });
            return Ok(output.into_iter().collect());
        }
        _ => return Ok(Vec::new()),
    };
    let tables = read_tables(reader, known, &from).await?;
    if let (Statement::Insert(insert), [Some(table)]) = (statement, &tables[..])
        && let InsertSource::Query(select) = &insert.source
    {
        let tables = read_tables(reader, known, &select.from).await?;
        let tables = described(&select.from, &tables, &found);
        let outputs = |scope: &Scope<'_>| shape(select, scope);
        let filter = select.filter.as_ref();
        let outputs = infer_types(
            &select.from,
            &tables,
            filter,
            types,
            (&found, None, None),
            outputs,
        )?;
        let columns: Vec<_> = outputs.iter().map(|output| output.value_type).collect();
        check_inserted(table, &insert_positions(table, insert)?, &columns)?;
    }
    let outputs = |scope: &Scope<'_>| match (statement, &tables[..]) {
        (Statement::Select(select), _) => shape(select, scope),
        (Statement::Update(update), [Some(table)]) => {
            let assigned = assigned_columns(table, &update.assignments)?;
            for (column, (_, value)) in assigned.into_iter().zip(&update.assignments) {
                scope.assigned(value, &table.columns[column])?;
            }
            Ok(Shape::unsorted(scope.outputs(&update.returning)?))
        }
        (Statement::Delete(delete), [Some(_)]) => {
            Ok(Shape::unsorted(scope.outputs(&delete.returning)?))
        }
        (Statement::Insert(insert), [Some(table)]) => {
            let positions = insert_positions(table, insert)?;
            let returning = scope.outputs(&insert.returning)?;
            if let Some(conflict) = &insert.on_conflict {
                Upsert::new(table, conflict, scope.parameters)?;
            }
            let scope = Scope {
                tables: &[],
                ..*scope
            };
            if let InsertSource::Values(rows) = &insert.source {
                for row in rows {
                    for (column, value) in positions.iter().zip(row) {
                        let Some(value) = value else { continue };
                        scope.assigned(value, &table.columns[*column])?;
                    }
                }
            }
            Ok(Shape::unsorted(returning))
        }
        _ => Ok(Shape::unsorted(Vec::new())),
    };
    let described = described(&from, &tables, &found);
    infer_types(
        &from,
        &described,
        filter,
        types,
        (&found, None, None),
        outputs,
    )
}

/// Returns the tables that subqueries directly in a statement can refer to.
pub fn from_of(statement: &Statement) -> Cow<'_, [FromTable]> {
    match statement {
        Statement::Explain(statement) => from_of(statement),
        Statement::Select(select) => Cow::Borrowed(&select.from),
        Statement::Update(update) => Cow::Owned(vec![only(&update.table)]),
        Statement::Delete(delete) => Cow::Owned(vec![only(&delete.table)]),
        Statement::Insert(Insert {
            source: InsertSource::Query(select),
            ..
        }) => Cow::Borrowed(&select.from),
        _ => Cow::Borrowed(&[]),
    }
}

/// Binds a statement until no more types of parameters are found. Returns the columns of
/// the result.
fn infer_types(
    from: &[FromTable],
    tables: &Tables<'_>,
    filter: Option<&syntax::Expression>,
    types: &mut Vec<Option<Type>>,
    (subqueries, outside, variables): (
        &[SubqueryInfo],
        Option<Outside<'_>>,
        Option<&Variables<'_>>,
    ),
    outputs: impl Fn(&Scope<'_>) -> Result<Shape>,
) -> Result<Vec<Output>> {
    loop {
        let before = types.iter().flatten().count();
        let found = RefCell::new(std::mem::take(types));
        let parameters = Parameters::Types {
            parameters: &found,
            subqueries,
            outside,
            variables,
        };
        let applied = RefCell::default();
        let bound = bind(from, tables, filter, parameters, &applied, &outputs);
        *types = found.into_inner();
        let mut shape = bound?.shape;
        // A type can be what it takes to find out that of something before it.
        if types.iter().flatten().count() == before {
            shape.outputs.truncate(shape.width);
            return Ok(shape.outputs);
        }
    }
}

/// Returns the position in the table of each value of a row.
///
/// Without names of columns, VALUES can leave out the last ones, like in PostgreSQL. A column
/// that always gets its number from the database can only get DEFAULT.
pub fn insert_positions(table: &Table, insert: &Insert) -> Result<Vec<usize>> {
    let mut positions = match &insert.columns {
        Some(names) => table.positions(names)?,
        None => table.given_columns().collect(),
    };
    queue::check_inserted(table, &positions)?;
    let InsertSource::Values(rows) = &insert.source else {
        check_numbers(table, &positions)?;
        return Ok(positions); // `check_inserted` checks this.
    };
    let found = rows.first().map_or(0, Vec::len);
    if insert.columns.is_none() && found < positions.len() {
        positions.truncate(found);
    }
    if let Some(row) = rows.iter().find(|row| row.len() != positions.len()) {
        return Err(Error::WrongValueCount {
            expected: positions.len(),
            found: row.len(),
        });
    }
    let given = positions.iter().enumerate();
    let given = given.filter(|(index, _)| rows.iter().any(|row| row[*index].is_some()));
    let given: Vec<_> = given.map(|(_, position)| *position).collect();
    check_numbers(table, &given)?;
    Ok(positions)
}

/// Checks that the result of a query, with columns of these types, can be added to a table.
pub fn check_inserted(table: &Table, positions: &[usize], types: &[Option<Type>]) -> Result<()> {
    if types.len() != positions.len() {
        return Err(Error::WrongValueCount {
            expected: positions.len(),
            found: types.len(),
        });
    }
    let mut columns = positions.iter().zip(types);
    columns.try_for_each(|(position, found)| expect_type_of(&table.columns[*position], *found))
}

async fn plan(
    reader: &impl Reader,
    known: &Known,
    from: &[FromTable],
    filter: Option<&syntax::Expression>,
    inputs: Inputs<'_>,
    shape: impl FnOnce(&Scope<'_>) -> Result<Shape>,
) -> Result<SelectPlan> {
    plan_again(reader, known, from, filter, inputs, shape, None).await
}

/// Plans like [`plan`]. With `last`, the rows of a single table are found in the way that
/// is remembered there, if that is still possible. Otherwise, the way that is chosen is
/// remembered.
async fn plan_again(
    reader: &impl Reader,
    known: &Known,
    from: &[FromTable],
    filter: Option<&syntax::Expression>,
    inputs: Inputs<'_>,
    shape: impl FnOnce(&Scope<'_>) -> Result<Shape>,
    last: Option<&LastWay>,
) -> Result<SelectPlan> {
    let tables = find_tables(reader, known, from, inputs).await?;
    let parameters = Parameters::Values(inputs);
    let applied = RefCell::default();
    let bound = bind(from, &tables, filter, parameters, &applied, shape)?;
    plan_bound(reader, known, tables, bound, applied.into_inner(), last).await
}

async fn plan_bound(
    reader: &impl Reader,
    known: &Known,
    tables: Tables<'_>,
    bound: BoundParts,
    applied: Vec<Applied>,
    last: Option<&LastWay>,
) -> Result<SelectPlan> {
    let BoundParts {
        mut shape,
        mut filter,
        mut on,
    } = bound;
    let mut tables = tables.joined;
    if let Some(group) = &mut shape.group {
        count_rows(&mut group.aggregates, &tables);
    }
    let mut conditions = Vec::new();
    take_conditions(&mut filter, &mut conditions);
    for (on, from) in on.iter_mut().zip(&tables) {
        if !from.is_left {
            take_conditions(on, &mut conditions);
        } else if on.as_ref().is_some_and(Expression::has_subquery) {
            let reason = "a subquery that uses other tables after ON of a LEFT JOIN";
            return Err(Error::Unsupported(reason.to_owned()));
        }
    }
    let mut plan = SelectPlan {
        applies: subquery::order(applied, conditions),
        source: None,
        filter,
        joins: Vec::new(),
        start: 0,
        row_width: 0,
        group: shape.group,
        apart: Vec::new(),
        hops: None,
        distinct: shape.distinct,
        distinct_on: shape.distinct_on,
        outputs: shape.outputs,
        width: shape.width,
        row_numbers: shape.row_numbers,
        sort: shape.sort,
        limit: shape.limit,
        join_cost: 0,
        only_exists: shape.only_exists,
        first: None,
    };
    if tables.len() > 1 {
        let mut start = 0;
        let inputs = tables.into_iter().zip(on).map(|(joined, on)| {
            let first = start;
            start += joined.relation.columns.len();
            Input {
                table: joined.relation,
                start: first,
                is_left: joined.is_left,
                on,
            }
        });
        let mut plan = plan_joins(reader, known, inputs.collect(), plan).await?;
        plan.place_subqueries();
        plan.first = plan.first_rows();
        return Ok(plan);
    }
    if let Some(table) = tables.pop().map(|joined| joined.relation) {
        plan.row_width = table.columns.len();
        let (needed, goal) = (plan.needed(&table), plan.goal(Some(&table)));
        let filter = plan.filter.as_ref();
        let again = last.and_then(|last| last.choice(&table, filter, &needed, &goal));
        let choice = match again {
            Some(choice) => choice,
            None => {
                let choice = choose(reader, &table, filter, &needed, &goal).await?;
                if let Some(last) = last {
                    last.remember(&choice);
                }
                choice
            }
        };
        plan.apart = plan.read_apart(reader, &table, choice.cost).await?;
        let hops = plan.find_hops(reader, known, &table, &needed, &goal, choice.cost);
        if let Some(found) = hops.await? {
            plan.use_hops(table, found, &goal);
        } else {
            plan.use_order(choice.is_sorted, &goal);
            plan.source = Some(Source {
                table,
                parts: choice.parts,
            });
        }
    }
    plan.place_subqueries();
    plan.first = plan.first_rows();
    Ok(plan)
}

/// Makes `count(a)` a `count(*)` if `a` is never NULL, as that needs no column, and often no
/// row. Many libraries count the key.
fn count_rows(aggregates: &mut [Aggregate], tables: &[Joined]) {
    let is_never_null = |mut position: usize| {
        for joined in tables {
            let columns = &joined.relation.columns;
            if let Some(column) = columns.get(position) {
                // Without a match, a LEFT JOIN adds NULLs.
                return column.not_null && !joined.is_left;
            }
            position -= columns.len();
        }
        false
    };
    for aggregate in aggregates {
        if let (Function::Count, false, Some(Expression::Column(column))) =
            (aggregate.function, aggregate.distinct, &aggregate.argument)
            && is_never_null(*column)
        {
            aggregate.argument = None;
            aggregate.order.clear();
        }
    }
}

impl SelectPlan {
    /// Returns which rows of the first table are enough, if not all are needed: with a
    /// limit, an order that only this table decides, and joins and subqueries that add
    /// something to each of its rows but never remove one.
    fn first_rows(&self) -> Option<First> {
        let source = self.source.as_ref()?;
        let table = &source.table;
        let rows = self.limit.needed()?;
        let is_plain = !self.distinct
            && self.distinct_on.is_empty()
            && self.row_numbers.is_empty()
            && self.hops.is_none()
            && self.apart.is_empty()
            && table.rows.is_none();
        let keeps = |join: &Join| join.is_left && join.keep.is_none();
        let keeps_all =
            self.joins.iter().all(keeps) && self.applies.iter().all(|apply| apply.filter.is_none());
        // Without joins and subqueries, the rows are sorted once anyway.
        let adds = !self.joins.is_empty() || !self.applies.is_empty();
        if !is_plain || !keeps_all || !adds || self.sort.is_empty() {
            return None;
        }
        let own = self.start..self.start + table.columns.len();
        if let Some(group) = &self.group {
            // Each row of the table must have groups of its own, which is so if they are by
            // its whole key. And all groups must be in the result.
            let is_key = |column: &usize| {
                let column = Expression::Column(self.start + column);
                group.keys.contains(&column)
            };
            let key = &table.primary_key;
            if group.having.is_some() || key.is_empty() || !key.iter().all(is_key) {
                return None;
            }
        }
        // The rows that are sorted are those of the groups, if there are any.
        let column_of = |position: usize| match &self.group {
            Some(group) => match group.keys.get(position)? {
                Expression::Column(column) if own.contains(column) => Some(column - self.start),
                _ => None,
            },
            None => own.contains(&position).then(|| position - self.start),
        };
        let keys = self.sort.iter().map(|key| {
            let Expression::Column(position) = self.outputs[key.output].expression else {
                return None;
            };
            Some(SortKey {
                output: column_of(position)?,
                direction: key.direction,
            })
        });
        Some(First {
            keys: keys.collect::<Option<_>>()?,
            rows,
        })
    }

    /// Returns whether this asks for one row of each series of a time series, and takes the
    /// one with the greatest time: `DISTINCT ON (device) ... ORDER BY device, time DESC`, with
    /// anything after that. Then a row is never in the result if another one of its series
    /// that matches is later. Which rows match is not looked at here.
    pub fn wants_last(&self, table: &Table) -> bool {
        let Some(series) = &table.series else {
            return false;
        };
        let Some(by) = series.columns.first() else {
            return false;
        };
        let is_column = |output: usize, column: usize| {
            let expression = self.outputs.get(output).map(|output| &output.expression);
            matches!(expression, Some(Expression::Column(found)) if *found == self.start + column)
        };
        // Nothing that counts rows, or that needs the others.
        let is_plain = self.joins.is_empty()
            && self.applies.is_empty()
            && self.group.is_none()
            && self.apart.is_empty()
            && self.hops.is_none()
            && self.row_numbers.is_empty()
            && !self.distinct;
        let is_each = matches!(&self.distinct_on[..], [key] if is_column(*key, *by));
        let is_latest = match &self.sort[..] {
            [first, second, ..] => {
                self.distinct_on.first() == Some(&first.output)
                    && second.direction.descending
                    && is_column(second.output, series.time)
            }
            _ => false,
        };
        is_plain && is_each && is_latest
    }
}

impl SelectPlan {
    /// Returns whether the rows that were read are the rows of the result. Then those
    /// for OFFSET need not be read.
    pub fn is_direct(&self) -> bool {
        self.joins.is_empty()
            && self.applies.is_empty()
            && self.group.is_none()
            && !self.distinct
            && self.distinct_on.is_empty()
            && self.row_numbers.is_empty()
            && self.sort.is_empty()
    }

    /// Leaves out what is not needed if the rows come in the order of the goal.
    fn use_order(&mut self, is_sorted: bool, goal: &Goal) {
        match &mut self.group {
            Some(group) if group.keys.is_empty() => {
                group.only_first = is_sorted && goal.has_order();
            }
            Some(group) => group.is_sorted = is_sorted,
            None if is_sorted => self.sort.clear(),
            None => {}
        }
    }

    /// Returns how to read the rows for each `min(a)`, `max(a)` and `count(*)` on its own, or
    /// nothing if that costs no less than reading them once for all.
    async fn read_apart(
        &self,
        reader: &impl Reader,
        table: &Relation,
        cost: u64,
    ) -> Result<Vec<Apart>> {
        let group = match &self.group {
            Some(group) if group.keys.is_empty() && self.applies.is_empty() => group,
            _ => return Ok(Vec::new()),
        };
        // All rows are there already, in no order.
        if table.rows.is_some() || self.filter.as_ref().is_some_and(Expression::is_random) {
            return Ok(Vec::new());
        }
        let mut sets: Vec<Vec<usize>> = Vec::new();
        for (position, aggregate) in group.aggregates.iter().enumerate() {
            let is_quick = match aggregate.function {
                Function::Min | Function::Max => true,
                Function::Count => aggregate.argument.is_none(),
                _ => false,
            };
            if !is_quick {
                return Ok(Vec::new()); // It needs every row anyway.
            }
            let is_same = |set: &&mut Vec<usize>| {
                let first = &group.aggregates[set[0]];
                (first.function, &first.argument) == (aggregate.function, &aggregate.argument)
            };
            match sets.iter_mut().find(is_same) {
                Some(set) => set.push(position),
                None => sets.push(vec![position]),
            }
        }
        // Each has to go down the tree at least once.
        if sets.len() < 2 || cost <= sets.len() as u64 * RANGE_COST {
            return Ok(Vec::new());
        }
        let mut total = 0;
        let mut apart = Vec::new();
        for positions in sets {
            let aggregates = positions.iter().map(|each| group.aggregates[*each].clone());
            let aggregates: Vec<_> = aggregates.collect();
            let goal = goal_of_aggregates(Some(table), &aggregates);
            let arguments = aggregates.iter().flat_map(Aggregate::parts);
            let needed = Needed::new(table, self.filter.as_ref(), arguments);
            let choice = choose(reader, table, self.filter.as_ref(), &needed, &goal).await?;
            total += choice.cost;
            if total >= cost {
                return Ok(Vec::new());
            }
            apart.push(Apart {
                grouping: Grouping {
                    keys: Vec::new(),
                    aggregates,
                    having: None,
                    only_first: choice.is_sorted && goal.has_order(),
                    is_sorted: false,
                },
                positions,
                source: Source {
                    table: table.clone(),
                    parts: choice.parts,
                },
            });
        }
        Ok(apart)
    }

    fn needed(&self, table: &Table) -> Needed {
        let mut needed = Needed::new(table, self.filter.as_ref(), []);
        needed.output = self.output_columns(table.columns.len());
        needed
    }

    /// Returns for each column of a row whether something after the joins uses it.
    fn output_columns(&self, width: usize) -> Vec<bool> {
        let mut used = vec![false; width];
        match &self.group {
            Some(group) => {
                let arguments = group.aggregates.iter().flat_map(|each| each.parts());
                let parts = group.keys.iter().chain(arguments);
                parts.for_each(|part| part.find_columns(&mut used));
            }
            None => {
                let outputs = self.outputs.iter();
                outputs.for_each(|output| output.expression.find_columns(&mut used));
            }
        }
        for apply in &self.applies {
            let parts = apply.arguments.iter().chain(&apply.value);
            let parts = parts.chain(&apply.filter);
            parts.for_each(|part| part.find_columns(&mut used));
        }
        used
    }

    /// The table is the only one, if there is only one.
    fn goal(&self, table: Option<&Table>) -> Goal {
        let mut goal = self.goal_of_rows(table);
        if self.applies.iter().any(|apply| apply.filter.is_some()) {
            // Nobody knows how many rows are left after that.
            (goal.rows, goal.skipped) = (None, 0);
        }
        goal.only_counts &= self.applies.is_empty();
        goal
    }

    fn goal_of_rows(&self, table: Option<&Table>) -> Goal {
        let Some(group) = &self.group else {
            let mut goal = Goal::new(table, &self.sort, &self.outputs, self.limit);
            if self.distinct || !self.distinct_on.is_empty() || !self.row_numbers.is_empty() {
                // Nobody knows how many rows this takes, or it takes all.
                (goal.rows, goal.skipped) = (None, 0);
            }
            return goal;
        };
        if !group.keys.is_empty() {
            let direction = Direction {
                descending: false,
                nulls_first: true,
            };
            let keys = group.keys.iter();
            let keys = keys.map(|key| Some((position_of(table, key)?, direction)));
            return Goal {
                order: keys.collect(),
                rows: None,
                skipped: 0,
                // A hash table costs about as much as sorting.
                can_sort: true,
                only_counts: false,
            };
        }
        goal_of_aggregates(table, &group.aggregates)
    }
}

/// The goal for the aggregates of all rows.
fn goal_of_aggregates(table: Option<&Table>, aggregates: &[Aggregate]) -> Goal {
    // The smallest value of a column is the first one in its order.
    let extreme = match aggregates {
        [first, others @ ..] => match (first.function, &first.argument) {
            (Function::Min | Function::Max, Some(argument))
                if others.iter().all(|other| {
                    (other.function, &other.argument) == (first.function, &first.argument)
                }) =>
            {
                let is_max = first.function == Function::Max;
                let direction = Direction {
                    descending: is_max,
                    nulls_first: !is_max,
                };
                position_of(table, argument).map(|column| (column, direction))
            }
            _ => None,
        },
        _ => None,
    };
    Goal {
        rows: extreme.is_some().then_some(1),
        order: Some(extreme.into_iter().collect()),
        skipped: 0,
        can_sort: false,
        only_counts: aggregates.iter().all(|each| each.argument.is_none()),
    }
}

/// Returns the column that an expression is, or its position in the indexes of the table.
fn position_of(table: Option<&Table>, expression: &Expression) -> Option<usize> {
    match (table, expression) {
        (_, Expression::Column(column)) => Some(*column),
        (table, expression) => table?.position_of(expression),
    }
}

/// What the result should be like.
struct Goal {
    /// The columns to sort by, or `None` if it is not only what an index can have.
    order: Option<Vec<(usize, Direction)>>,
    /// Stop after so many rows.
    rows: Option<u64>,
    /// How many of those are only skipped.
    skipped: u64,
    /// Rows in another order will be sorted. Otherwise, the order only helps to stop early.
    can_sort: bool,
    /// Only the number of rows is needed.
    only_counts: bool,
}

impl Goal {
    fn new(table: Option<&Table>, sort: &[SortKey], outputs: &[Output], limit: Limit) -> Self {
        let columns = sort.iter().map(|key| {
            let column = position_of(table, &outputs[key.output].expression)?;
            Some((column, key.direction))
        });
        Self {
            order: columns.collect(),
            rows: limit.needed().map(|rows| rows as u64),
            skipped: limit.offset as u64,
            can_sort: true,
            only_counts: false,
        }
    }

    fn has_order(&self) -> bool {
        self.order.as_ref().is_none_or(|order| !order.is_empty())
    }

    /// Returns how to go through the rows to get them in the right order without sorting,
    /// if that is possible.
    fn order_of(&self, way: &Access, limits: &Limits<'_>) -> Option<Order> {
        if way.ranges.len() <= 1 && way.is_unique(limits.table) {
            return Some(Order::Ascending); // One row is always in order.
        }
        if way.search.is_some() {
            return None; // Its entries are sorted by term, which is nothing to sort rows by.
        }
        let order = self.order.as_ref()?;
        let key = &limits.table.primary_key;
        let of_index = way.index(limits.table).into_iter();
        let of_index = of_index.flat_map(|index| index.columns.iter().zip(&index.orders));
        // The entries of an index end with the primary key.
        let of_key = key.iter().map(|column| (column, &Order::Ascending));
        let mut sorted_by = of_index.chain(of_key);
        // A column that always has the same value changes nothing.
        let is_fixed = |column: &usize| {
            let values = &limits.columns[*column].values;
            values.as_ref().is_some_and(|values| values.len() <= 1)
        };
        let mut seen = Vec::new();
        let mut found = None;
        let is_met = order.iter().all(|(column, direction)| {
            // After the whole primary key, there are no equal rows left to sort.
            let is_known = |column: &usize| is_fixed(column) || seen.contains(column);
            if is_known(column) || key.iter().all(is_known) {
                return true;
            }
            seen.push(*column);
            let mut others = sorted_by.by_ref().filter(|(column, _)| !is_fixed(column));
            let Some((next, next_order)) = others.next() else {
                return false;
            };
            let order = match direction.descending == (*next_order == Order::Descending) {
                true => Order::Ascending,
                false => Order::Descending,
            };
            // NULL is the smallest value, and so it is last if the largest one is first.
            let has_nulls = !limits.table.key_column(*column).not_null && !key.contains(column);
            let nulls_fit = direction.nulls_first != direction.descending || !has_nulls;
            nulls_fit && next == column && *found.get_or_insert(order) == order
        });
        is_met.then(|| found.unwrap_or(Order::Ascending))
    }
}

/// The columns that are needed, with one element for each column of the table.
struct Needed {
    condition: Vec<bool>,
    output: Vec<bool>,
}

impl Needed {
    fn new<'e>(
        table: &Table,
        filter: Option<&Expression>,
        outputs: impl IntoIterator<Item = &'e Expression>,
    ) -> Self {
        let mut condition = vec![false; table.columns.len()];
        let mut output = condition.clone();
        if let Some(filter) = filter {
            filter.find_columns(&mut condition);
        }
        for each in outputs {
            each.find_columns(&mut output);
        }
        Self { condition, output }
    }
}

/// The cheapest way to read the rows of a table.
struct Choice {
    parts: Vec<Part>,
    cost: u64,
    /// At most about so many rows match.
    matching: u64,
    /// The rows come in the right order.
    is_sorted: bool,
}

impl Choice {
    /// Returns whether there is at most one row.
    fn is_single(&self, table: &Table) -> bool {
        match &self.parts[..] {
            [part] => part.access.ranges.len() <= 1 && part.access.is_unique(table),
            _ => false,
        }
    }
}

/// How a subquery found the rows of its table for one row of the query around it. For the
/// next row it is planned again, as its ranges are made of other values. But the same index
/// is the best one again, unless the table has far more rows for some values than for others.
/// So it is taken without making the other ways, and without counting the rows of any.
///
/// It is only used again if the new values limit as many columns of the index, in as many
/// ranges. A way that reads the whole table is never remembered: it can be the best one for
/// a value that half of the rows have, and the worst one for the next value.
#[derive(Default)]
pub struct LastWay(Mutex<Option<Way>>);

#[derive(Clone, Copy)]
struct Way {
    index: Option<usize>,
    equal: usize,
    has_limits: bool,
    ranges: usize,
    /// Of the row that it was chosen for. For the next one, this is the best guess.
    rows: u64,
    cost: u64,
    matching: u64,
}

impl LastWay {
    fn remember(&self, choice: &Choice) {
        let way = match &choice.parts[..] {
            [part] if part.condition.is_none() => Some(&part.access),
            _ => None,
        };
        let is_plain = |way: &&Access| way.search.is_none() && way.each == 0;
        let is_limited = |way: &&Access| way.equal > 0 || way.has_limits;
        let way = way.filter(is_plain).filter(is_limited);
        let way = way.filter(|way| !way.ranges.is_empty()).map(|way| Way {
            index: way.index,
            equal: way.equal,
            has_limits: way.has_limits,
            ranges: way.ranges.len(),
            rows: way.rows,
            cost: choice.cost,
            matching: choice.matching,
        });
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = way;
    }

    /// Returns the same way for another filter, if there is one.
    fn choice(
        &self,
        table: &Relation,
        filter: Option<&Expression>,
        needed: &Needed,
        goal: &Goal,
    ) -> Option<Choice> {
        let last = (*self.0.lock().unwrap_or_else(PoisonError::into_inner))?;
        #[cfg(test)]
        if tests::EACH_TIME.get() {
            return None;
        }
        if table.rows.is_some() || last.index.is_some_and(|index| index >= table.indexes.len()) {
            return None;
        }
        let mut limits = Limits::none(table);
        limits.add(filter?);
        let mut access = way(&limits, needed, last.index)?;
        let is_same = (access.equal, access.has_limits, access.ranges.len())
            == (last.equal, last.has_limits, last.ranges);
        if !is_same {
            return None;
        }
        access.rows = last.rows;
        let order = goal.order_of(&access, &limits);
        access.order = order.unwrap_or(Order::Ascending);
        #[cfg(test)]
        tests::AGAIN.set(tests::AGAIN.get() + 1);
        Some(Choice {
            parts: vec![Part {
                access,
                condition: None,
            }],
            cost: last.cost,
            matching: last.matching,
            is_sorted: order.is_some(),
        })
    }
}

/// Returns the cheapest way to read the rows.
async fn choose(
    reader: &impl Reader,
    table: &Relation,
    filter: Option<&Expression>,
    needed: &Needed,
    goal: &Goal,
) -> Result<Choice> {
    let mut limits = Limits::none(table);
    if let Some(filter) = filter {
        limits.add(filter);
    }
    if let Some(rows) = &table.rows {
        let mut access = ways(&limits, needed, goal).swap_remove(0);
        access.rows = match access.ranges.is_empty() {
            true => 0,
            false => rows.len() as u64,
        };
        return Ok(Choice {
            cost: access.rows,
            matching: access.rows,
            is_sorted: !goal.has_order(),
            parts: vec![Part {
                access,
                condition: None,
            }],
        });
    }
    let mut best_split: Option<(u64, Vec<Part>)> = None;
    let mut at_most = u64::MAX;
    for sides in filter
        .map(|filter| splits(table, filter))
        .unwrap_or_default()
    {
        let (cost, parts) = split(reader, &limits, sides, needed, goal).await?;
        at_most = at_most.min(parts.iter().map(|part| part.access.rows).sum());
        if best_split.as_ref().is_none_or(|(lowest, _)| cost < *lowest) {
            best_split = Some((cost, parts));
        }
    }
    let (cost, matching, access) = cheapest(reader, &limits, needed, goal, at_most).await?;
    if let Some((split_cost, parts)) = best_split
        && split_cost < cost
    {
        return Ok(Choice {
            parts,
            cost: split_cost,
            matching,
            is_sorted: !goal.has_order(),
        });
    }
    let is_sorted = goal.order_of(&access, &limits).is_some();
    let part = Part {
        access,
        condition: None,
    };
    Ok(Choice {
        parts: vec![part],
        cost,
        matching,
        is_sorted,
    })
}

/// Returns the cheapest single way to read the rows, after its cost and about how many
/// rows match. These are no more than `at_most`.
async fn cheapest(
    reader: &impl Reader,
    limits: &Limits<'_>,
    needed: &Needed,
    goal: &Goal,
    at_most: u64,
) -> Result<(u64, u64, Access)> {
    let table = limits.table;
    // At most one row, so nothing can be better.
    if let Some(mut way) = point_way(limits, needed) {
        way.rows = way.ranges.len() as u64;
        return Ok((way.cost(way.rows, 0), way.rows, way));
    }
    let mut ways = ways(limits, needed, goal);

    for way in &mut ways {
        way.rows = way.count_rows(reader, table).await?;
    }
    // No way finds fewer rows than match, so this is the best guess.
    let fewest = |ways: &[Access]| ways.iter().map(|way| way.rows).min().unwrap_or(0);
    let mut matching = fewest(&ways).min(at_most);
    let cost = |way: &Access, matching: u64| {
        if goal.only_counts && way.is_exact {
            return way.cost(0, 0);
        }
        if goal.order_of(way, limits).is_none() {
            let sorted = if goal.can_sort { matching } else { 0 };
            return way.cost(way.rows, 0) + sorted * SORT_ROW_COST;
        }
        // How many to read for so many that match, which are assumed to be spread evenly.
        let read = |wanted: u64| {
            let mut read = wanted as u128 * way.rows as u128 / matching.max(1) as u128;
            if !way.covers(needed, table) {
                read *= UNKNOWN_SELECTIVITY as u128;
            }
            read.min(way.rows as u128) as u64
        };
        way.cost(goal.rows.map_or(way.rows, read), read(goal.skipped))
    };
    // Rows whose text is made into terms to check them: all that are read, unless the index
    // says which match. This costs far more than reading the row.
    let checked = |way: &Access| match (&way.query, limits.searches.is_empty()) {
        (_, true) => 0,
        (Some(search), _) if !search.query.has_phrase() => 0,
        _ => way.rows * TERMS_ROW_COST,
    };
    let costs = ways.iter().map(|way| cost(way, matching) + checked(way));
    let mut costs = costs.collect::<Vec<_>>();
    // An index whose first column has no condition, for each value that the column has.
    let lowest = costs.iter().copied().min().unwrap_or(u64::MAX);
    for (hops, mut way) in each::ways(reader, limits, needed, lowest).await? {
        way.rows = way.count_rows(reader, table).await?;
        matching = matching.min(way.rows);
        costs.push(hops + cost(&way, matching) + checked(&way));
        ways.push(way);
    }
    let best = costs.iter().enumerate().min_by_key(|(_, cost)| **cost);
    let (position, cost) = best.expect("the table can always be read");
    let mut way = ways.swap_remove(position);
    way.order = goal.order_of(&way, limits).unwrap_or(Order::Ascending);
    Ok((*cost, matching, way))
}

/// Returns the first way that finds at most one row: by the primary key, or by a unique index.
/// Most statements of an app look for one row by its key, so this does not make the other
/// ways first, which costs more than reading the row.
fn point_way(limits: &Limits<'_>, needed: &Needed) -> Option<Access> {
    let table = limits.table;
    // Without one value at most for each column of a key, there is more than one range.
    let is_single = |column: &usize| {
        let values = limits.columns[*column].values.as_ref();
        values.is_some_and(|values| values.len() <= 1)
    };
    let indexes = table.indexes.iter().enumerate();
    let unique = indexes.filter(|(_, index)| index.unique && index.columns.iter().all(is_single));
    let keys = table.primary_key.iter().all(is_single).then_some(None);
    let mut ways = keys
        .into_iter()
        .chain(unique.map(|(position, _)| Some(position)));
    ways.find_map(|position| {
        let way = way(limits, needed, position)?;
        (way.ranges.len() <= 1 && way.is_unique(table)).then_some(way)
    })
}

/// Returns the sides of each OR that has to be true, and that could be split.
fn splits(table: &Table, filter: &Expression) -> Vec<Vec<Expression>> {
    match filter {
        Expression::And(all) => all.iter().flat_map(|each| splits(table, each)).collect(),
        Expression::Or(all) => {
            let sides = merge_sides(table, all);
            match (2..=MAX_PARTS).contains(&sides.len()) {
                true => vec![sides],
                false => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// Replaces `a = 1 OR a = 2` with `a IN (1, 2)`, wherever they are in the list.
fn merge_sides(table: &Table, sides: &[Expression]) -> Vec<Expression> {
    let mut merged: Vec<Expression> = Vec::new();
    // Where the list of values for each column is.
    let mut lists: HashMap<usize, usize> = HashMap::new();
    for side in sides {
        let Some((column, value, values)) = known_values(table, side) else {
            merged.push(side.clone());
            continue;
        };
        let position = *lists.entry(column).or_insert(merged.len());
        if position == merged.len() {
            merged.push(Expression::In(Box::new(value.clone()), Vec::new()));
        }
        if let Expression::In(_, list) = &mut merged[position] {
            list.extend_from_slice(values);
        }
    }
    merged
}

/// Returns the column and the constants of `a = 1` and `a IN (1, 2)`, where `a` can also be an
/// expression that an index has.
fn known_values<'e>(
    table: &Table,
    condition: &'e Expression,
) -> Option<(usize, &'e Expression, &'e [Expression])> {
    use Expression as E;

    let is_constant = |value: &E| matches!(value, E::Constant(_));
    let (value, values) = match condition {
        E::Compare(Comparison::Equal, left, right) => match (&**left, &**right) {
            (value, constant) | (constant, value) if is_constant(constant) => {
                (value, std::slice::from_ref(constant))
            }
            _ => return None,
        },
        E::In(value, list) if list.iter().all(is_constant) => (&**value, list.as_slice()),
        _ => return None,
    };
    Some((table.position_of(value)?, value, values))
}

/// Reads the rows for each side of an OR on its own. Also returns the cost.
async fn split(
    reader: &impl Reader,
    limits: &Limits<'_>,
    sides: Vec<Expression>,
    needed: &Needed,
    goal: &Goal,
) -> Result<(u64, Vec<Part>)> {
    // The parts are not in order together, so all rows are needed to sort them.
    let part_goal = Goal {
        order: Some(Vec::new()),
        rows: goal.rows.filter(|_| !goal.has_order()),
        skipped: 0,
        can_sort: false,
        only_counts: false,
    };
    let mut parts = Vec::new();
    let mut total = 0;
    for side in sides {
        let mut limits = limits.clone();
        limits.add(&side);
        let (cost, _, access) = cheapest(reader, &limits, needed, &part_goal, u64::MAX).await?;
        total += cost;
        if goal.has_order() && goal.can_sort {
            total += access.rows * SORT_ROW_COST;
        }
        parts.push(Part {
            access,
            condition: Some(side),
        });
    }
    Ok((total, parts))
}

/// Returns every useful way to read the rows within the limits, each without its
/// number of rows. The first one reads the table itself.
fn ways(limits: &Limits<'_>, needed: &Needed, goal: &Goal) -> Vec<Access> {
    let table = limits.table;
    let mut ways: Vec<_> = way(limits, needed, None).into_iter().collect();
    for (position, index) in table.indexes.iter().enumerate() {
        let Some(way) = way(limits, needed, Some(position)) else {
            continue;
        };
        if way.equal > 0
            || way.has_limits
            || index.condition.is_some() // It can have far fewer rows than the table.
            || goal.has_order() && goal.order_of(&way, limits).is_some()
        {
            ways.push(way);
        }
    }
    if !limits.is_impossible {
        for (search, query, lookups) in &limits.searches {
            let found = lookups.iter();
            ways.extend(found.map(|lookups| search_way(limits, needed, *search, query, lookups)));
        }
    }
    ways
}

/// Returns how to read the rows that a full-text index finds for a query. The ranges are
/// those of some terms of which every row that matches has one, so they say at most how many
/// rows there are. The rows themselves come from all terms of the query.
fn search_way(
    limits: &Limits<'_>,
    needed: &Needed,
    search: usize,
    query: &Arc<SearchQuery>,
    lookups: &[Lookup],
) -> Access {
    let table = limits.table;
    let condition = &needed.condition;
    let nothing = vec![false; needed.output.len()];
    // Sorted, and one that asks for the start of a term before one that asks for all of it.
    let mut lookups: Vec<&Lookup> = lookups.iter().collect();
    lookups.sort_by(|a, b| (&a.text, !a.is_prefix).cmp(&(&b.text, !b.is_prefix)));
    let mut ranges = Vec::new();
    let mut last_start: Option<&str> = None;
    for lookup in lookups {
        // Everything with that start is in the range before.
        if last_start.is_some_and(|start| lookup.text.starts_with(start)) {
            continue;
        }
        let term = vec![Value::Text(lookup.text.clone())];
        ranges.push(match lookup.is_prefix {
            false => Range {
                start: Bound::Included(term.clone()),
                end: Bound::Included(term),
            },
            true => {
                last_start = Some(&lookup.text);
                let after = after_prefix(&lookup.text);
                Range {
                    // The entries with NULL for the term are no words.
                    start: match lookup.text.is_empty() {
                        true => Bound::Excluded(vec![Value::Null]),
                        false => Bound::Included(term),
                    },
                    end: after.map_or(Bound::Unbounded, |after| {
                        Bound::Excluded(vec![Value::Text(after)])
                    }),
                }
            }
        });
    }
    Access {
        index: None,
        search: Some(search),
        // Without a phrase, the entries say exactly which rows match. So when nothing else
        // is asked, no row has to be looked at.
        is_exact: limits.leaves == 1 && !query.query.has_phrase(),
        query: Some(query.clone()),
        ranges,
        columns: Columns::new(table, condition, &needed.output),
        skip_columns: Columns::new(table, condition, &nothing),
        order: Order::Ascending,
        each: 0,
        equal: 0,
        has_limits: false,
        rows: 0,
        blocks: None,
    }
}

/// Returns how to read the rows within the limits from an index, or from the table itself.
/// Returns nothing if the index does not have all of them.
fn way(limits: &Limits<'_>, needed: &Needed, position: Option<usize>) -> Option<Access> {
    let table = limits.table;
    let (condition, output) = (&needed.condition, &needed.output);
    let nothing = vec![false; output.len()];
    // Skipped rows only need the condition.
    let of_rows = |output| Columns::new(table, condition, output);
    let Some(index) = position.map(|position| &table.indexes[position]) else {
        let (read, skip) = (of_rows(output), of_rows(&nothing));
        let mut access = limits.access(None, &table.primary_key, &[], read, skip);
        access.blocks = BlockLimits::new(limits);
        return Some(access);
    };
    if !limits.has_all_rows(index, &[]) {
        return None;
    }
    let columns = |output| {
        let of_index = Columns::of_index(table, index, condition, output);
        of_index.unwrap_or_else(|| of_rows(output))
    };
    let (read, skip) = (columns(output), columns(&nothing));
    Some(limits.access(position, &index.columns, &index.orders, read, skip))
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

    /// Returns the index whose entries are read, of either kind.
    pub fn index<'t>(&self, table: &'t Table) -> Option<&'t Index> {
        match self.search {
            Some(position) => Some(&table.searches[position].index),
            None => self.index.map(|position| &table.indexes[position]),
        }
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

    /// Returns whether the condition is only about columns that this way looks for.
    fn covers(&self, needed: &Needed, table: &Table) -> bool {
        let columns = match self.index(table) {
            Some(index) => &index.columns,
            None => &table.primary_key,
        };
        let used = &columns[..self.equal + usize::from(self.has_limits)];
        let condition = needed.condition.iter().enumerate();
        let mut condition = condition.filter(|(_, is_needed)| **is_needed);
        self.is_exact || condition.all(|(column, _)| used.contains(&column))
    }

    /// Returns the cost of reading this many of the rows, of which some are only skipped.
    fn cost(&self, rows: u64, skipped: u64) -> u64 {
        let has_index = self.index.is_some() || self.search.is_some();
        let row_cost = |columns: &Columns| match has_index && !columns.only_index() {
            true => INDEX_ROW_COST,
            false => 1,
        };
        let skipped = skipped.min(rows);
        self.ranges.len() as u64 * RANGE_COST
            + skipped
                * if self.is_exact {
                    0
                } else {
                    row_cost(&self.skip_columns)
                }
            + (rows - skipped) * row_cost(&self.columns)
    }
}

/// What the condition says about each column of the table, and each computed value of its
/// indexes.
#[derive(Clone)]
pub struct Limits<'t> {
    table: &'t Table,
    columns: Vec<ColumnLimit>,
    /// All that has to be true. Only partial indexes need this, so without any, it is empty.
    conditions: Vec<Expression>,
    /// What a full-text index can find: its position in the table, and the lists of terms
    /// of which one is enough, see `Query::lookups`.
    searches: Vec<(usize, Arc<SearchQuery>, Vec<Vec<Lookup>>)>,
    /// How many conditions were added, without those that are several with AND in between.
    leaves: usize,
    /// The condition is never true.
    is_impossible: bool,
    /// The limits say the same as the condition, so it is true for all rows within them.
    is_exact: bool,
}

/// A column can only have these values. All of them fit the type of the column.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnLimit {
    /// Sorted, and without duplicates.
    values: Option<Vec<Value>>,
    start: Bound<Value>,
    end: Bound<Value>,
}

/// What one side of an OR, or several, say about a column.
struct Side {
    values: Option<Vec<Value>>,
    /// Never wider than the values.
    start: Bound<Value>,
    end: Bound<Value>,
}

impl Side {
    fn new(limit: ColumnLimit) -> Self {
        let (mut start, mut end) = (limit.start, limit.end);
        // A range never has NULL, so such values are not one.
        let values = limit.values.as_deref().unwrap_or_default();
        if let (Some(first), Some(last)) = (values.first(), values.last())
            && !values.contains(&Value::Null)
        {
            start = Bound::Included(first.clone());
            end = Bound::Included(last.clone());
        }
        Self {
            values: limit.values,
            start,
            end,
        }
    }

    /// Returns what is true if one of them is.
    fn or(self, other: Self) -> Self {
        let values = self.values.zip(other.values).map(|(mut values, others)| {
            values.extend(others);
            // NULL is the smallest, and does not compare.
            let is_value = |value: &Value| *value != Value::Null;
            let compare = |a: &Value, b: &Value| {
                let nulls = || is_value(a).cmp(&is_value(b));
                a.compare(b).unwrap_or_else(nulls)
            };
            values.sort_by(compare);
            values.dedup_by(|a, b| compare(a, b).is_eq());
            values
        });
        let wider = |one: Bound<Value>, other: Bound<Value>, tighter| match (&one, &other) {
            (Bound::Unbounded, _) | (_, Bound::Unbounded) => Bound::Unbounded,
            _ if is_tighter(&one, &other, tighter) => other,
            _ => one,
        };
        Self {
            values: values.filter(|values| values.len() <= MAX_RANGES),
            start: wider(self.start, other.start, Ordering::Greater),
            end: wider(self.end, other.end, Ordering::Less),
        }
    }
}

impl<'t> Limits<'t> {
    pub fn none(table: &'t Table) -> Self {
        let limit = ColumnLimit {
            values: None,
            start: Bound::Unbounded,
            end: Bound::Unbounded,
        };
        Self {
            table,
            columns: vec![limit; table.columns.len() + table.computed.len()],
            conditions: Vec::new(),
            searches: Vec::new(),
            leaves: 0,
            is_impossible: false,
            is_exact: true,
        }
    }

    /// Adds what follows from a condition that has to be true. Conditions that are
    /// not understood are skipped, as they are checked for each row anyway.
    pub fn add(&mut self, condition: &Expression) {
        use Expression as E;

        let table = self.table;
        self.leaves += usize::from(!matches!(condition, E::And(_)));
        let position = |value: &E| table.position_of(value);
        let mut indexes = self.table.indexes.iter();
        if indexes.any(|index| index.condition.is_some()) {
            self.conditions.push(condition.clone());
        }
        // An index can have the condition as a whole.
        let is_column = matches!(condition, E::Column(_));
        let whole = position(condition).filter(|_| !is_column);
        if let Some(column) = whole {
            self.set_values(column, vec![Value::Boolean(true)]);
        }
        match condition {
            E::And(all) => all.iter().for_each(|condition| self.add(condition)),
            E::Column(column) => self.set_values(*column, vec![Value::Boolean(true)]),
            E::Not(value) if let Some(column) = position(value) => {
                self.set_values(column, vec![Value::Boolean(false)]);
            }
            E::Constant(value) => self.is_impossible |= *value != Value::Boolean(true),
            E::Compare(Comparison::Equal, left, right)
                if let Some(receipts) = self
                    .receipts(left, std::slice::from_ref(&**right))
                    .or_else(|| self.receipts(right, std::slice::from_ref(&**left))) =>
            {
                self.add_receipts(&receipts);
            }
            E::In(value, list) if let Some(receipts) = self.receipts(value, list) => {
                self.add_receipts(&receipts);
            }
            E::InList(value, list) if self.is_receipt(value) => {
                let texts = list.values.iter().map(|value| match value {
                    Value::Text(text) => Some(text.as_str()),
                    _ => None,
                });
                self.add_receipts(&texts.collect::<Vec<_>>());
            }
            E::Compare(comparison, left, right) => match (&**left, &**right) {
                (value, E::Constant(constant)) if let Some(column) = position(value) => {
                    self.compare(column, *comparison, constant);
                }
                (E::Constant(constant), value) if let Some(column) = position(value) => {
                    self.compare(column, comparison.reversed(), constant);
                }
                _ => self.is_exact &= whole.is_some(),
            },
            E::Between(value, low, high) => {
                let Some(column) = position(value) else {
                    self.is_exact = false;
                    return;
                };
                let is_constant = |value: &E| matches!(value, E::Constant(_));
                self.is_exact &= is_constant(low) && is_constant(high);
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
                if let (Some(column), Some(values)) = (position(value), values.collect()) {
                    self.one_of(column, values);
                } else {
                    self.is_exact = false;
                }
            }
            E::InList(value, list) => match position(value) {
                // With too many, they could not be used anyway.
                Some(column) if list.values.len() <= MAX_RANGES => {
                    self.one_of(column, list.values.iter().collect());
                }
                _ => self.is_exact = false,
            },
            E::Or(all) => {
                let sides = merge_sides(table, all);
                if let [only] = &sides[..] {
                    self.add(only);
                } else {
                    self.is_exact = false;
                    if sides.len() <= MAX_PARTS {
                        self.add_sides(&sides);
                    }
                }
            }
            E::Like(value, pattern, like) => match (position(value), &**pattern) {
                (Some(column), E::Constant(Value::Null)) => {
                    self.set_values(column, Vec::new());
                }
                (Some(column), E::Constant(Value::Text(pattern))) => {
                    self.starts_with(column, like.prefix(pattern));
                }
                _ => self.is_exact = false,
            },
            E::IsNull(value) => {
                if let Some(column) = position(value) {
                    self.set_values(column, vec![Value::Null]);
                } else {
                    self.is_exact &= whole.is_some();
                }
            }
            E::Search(SearchFunction::Matches, sides) => {
                self.is_exact = false;
                self.add_search(sides, condition);
            }
            _ => self.is_exact &= whole.is_some(),
        }
    }

    /// Returns the texts that the receipt of a message of this queue is compared with, if
    /// `value` is that receipt and all of them are known. `None` stands for one that is NULL.
    fn receipts<'e>(
        &self,
        value: &Expression,
        texts: &'e [Expression],
    ) -> Option<Vec<Option<&'e str>>> {
        if !self.is_receipt(value) {
            return None;
        }
        let texts = texts.iter().map(|text| match text {
            Expression::Constant(Value::Text(text)) => Some(Some(text.as_str())),
            Expression::Constant(Value::Null) => Some(None),
            _ => None,
        });
        texts.collect()
    }

    /// Returns whether this is the receipt of a message of this table, which is a queue.
    fn is_receipt(&self, value: &Expression) -> bool {
        self.table.queue.is_some() && *value == Expression::receipt(0)
    }

    /// Adds what follows from the receipt of a message being one of these: the key of the
    /// message is one of theirs. The condition is still checked for each row, so with
    /// several receipts only their times are used, which are as good as the keys.
    fn add_receipts(&mut self, receipts: &[Option<&str>]) {
        self.is_exact = false;
        let keys = receipts.iter().flatten();
        let keys: Vec<_> = keys.filter_map(|text| queue::read_receipt(text)).collect();
        self.one_of(
            queue::VISIBLE_AT,
            keys.iter().map(|(time, _)| time).collect(),
        );
        if let [(_, id)] = &keys[..] {
            self.one_of(queue::ID, vec![id]);
        }
    }

    /// Adds what `to_tsvector(...) @@ query` says, if a full-text index has these documents
    /// and the query is known.
    fn add_search(&mut self, sides: &[Expression], condition: &Expression) {
        let [document, Expression::Constant(query)] = sides else {
            return;
        };
        let Value::Text(query) = query else {
            self.is_impossible = true; // NULL matches nothing.
            return;
        };
        let column = self.table.position_of(document);
        let searches = self.table.searches.iter();
        let found = column.and_then(|column| {
            let mut searches = searches;
            searches.position(|search| search.index.columns == [column])
        });
        match (found, Query::parse(query)) {
            // A query without terms matches nothing.
            (_, Ok(None)) => self.is_impossible = true,
            (Some(search), Ok(Some(query))) => {
                let lookups = query.lookups();
                // Not for one such as `!a`, which most rows match.
                if !lookups.is_empty() && query.is_bounded(false) {
                    let condition = condition.clone();
                    let query = Arc::new(SearchQuery { query, condition });
                    self.searches.push((search, query, lookups));
                }
            }
            // An error is one when a row is checked.
            _ => {}
        }
    }

    /// Adds what is true for each side of an OR. For `a < 5 OR (a = 5 AND b < 3)`, with which
    /// apps ask for the next page, that is `a <= 5`.
    fn add_sides(&mut self, sides: &[Expression]) {
        let mut all: Option<Vec<Side>> = None;
        for side in sides {
            let mut limits = Limits::none(self.table);
            limits.add(side);
            if limits.is_impossible {
                continue; // The others have all rows.
            }
            let columns = limits.columns.into_iter().map(Side::new);
            all = Some(match all {
                None => columns.collect(),
                Some(before) => {
                    let both = before.into_iter().zip(columns);
                    both.map(|(one, other)| one.or(other)).collect()
                }
            });
        }
        let Some(all) = all else {
            self.is_impossible = true;
            return;
        };
        for (column, side) in all.into_iter().enumerate() {
            if let Some(values) = side.values {
                self.set_values(column, values);
            }
            let limit = &mut self.columns[column];
            if is_tighter(&side.start, &limit.start, Ordering::Greater) {
                limit.start = side.start;
            }
            if is_tighter(&side.end, &limit.end, Ordering::Less) {
                limit.end = side.end;
            }
        }
    }

    /// Adds what a pattern says about the start of a text.
    fn starts_with(&mut self, column: usize, prefix: Option<(String, Rest)>) {
        let Some((prefix, rest)) = prefix else {
            self.is_exact = false;
            return;
        };
        let after = after_prefix(&prefix);
        let prefix = Value::Text(prefix);
        if rest == Rest::Nothing {
            self.one_of(column, vec![&prefix]);
            return;
        }
        // An empty one also leaves out NULL.
        self.compare(column, Comparison::GreaterOrEqual, &prefix);
        if let Some(after) = after {
            self.compare(column, Comparison::Less, &Value::Text(after));
        }
        self.is_exact &= rest == Rest::Anything;
    }

    fn compare(&mut self, column: usize, comparison: Comparison, value: &Value) {
        match comparison {
            // Also true for NULL.
            Comparison::Distinct => {
                self.is_exact = false;
                return;
            }
            Comparison::NotDistinct if *value == Value::Null => {
                self.set_values(column, vec![Value::Null]);
                return;
            }
            _ => {}
        }
        if *value == Value::Null {
            self.is_impossible = true;
            return;
        }
        let definition = self.table.key_column(column);
        let is_rounded = || {
            let (column_type, size) = (definition.column_type, definition.size);
            let stored = convert(column_type, size, value, Rounding::Down);
            stored.is_none_or(|stored| stored.compare(value) != Some(Ordering::Equal))
        };
        if !matches!(comparison, Comparison::Equal | Comparison::NotDistinct) && is_rounded() {
            self.is_exact = false;
        }
        let limit = &mut self.columns[column];
        match comparison {
            Comparison::Equal | Comparison::NotDistinct => self.one_of(column, vec![value]),
            Comparison::NotEqual | Comparison::Distinct => self.is_exact = false,
            Comparison::Greater | Comparison::GreaterOrEqual => {
                let is_included = comparison == Comparison::GreaterOrEqual;
                let start = bound(definition, value, is_included, Rounding::Up);
                if is_tighter(&start, &limit.start, Ordering::Greater) {
                    limit.start = start;
                }
            }
            Comparison::Less | Comparison::LessOrEqual => {
                let is_included = comparison == Comparison::LessOrEqual;
                let end = bound(definition, value, is_included, Rounding::Down);
                if is_tighter(&end, &limit.end, Ordering::Less) {
                    limit.end = end;
                }
            }
        }
    }

    fn one_of(&mut self, column: usize, values: Vec<&Value>) {
        let definition = self.table.key_column(column);
        let stored = values.into_iter().filter_map(|value| {
            let stored = convert(
                definition.column_type,
                definition.size,
                value,
                Rounding::Down,
            )?;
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
        // Only one of the lists is used.
        self.is_exact &= known.is_none();
        if known
            .as_ref()
            .is_none_or(|known| values.len() < known.len())
        {
            *known = Some(values);
        }
    }

    /// Returns the ranges to read from something that is sorted by some columns, in the
    /// order that they have there. Columns without an element in `orders` are ascending.
    fn access(
        &self,
        index: Option<usize>,
        sorted_by: &[usize],
        orders: &[Order],
        columns: Columns,
        skip_columns: Columns,
    ) -> Access {
        let mut access = Access {
            index,
            search: None,
            query: None,
            ranges: Vec::new(),
            columns,
            skip_columns,
            order: Order::Ascending,
            is_exact: false,
            equal: 0,
            has_limits: false,
            each: 0,
            rows: 0,
            blocks: None,
        };
        // Every combination of the known values of the first columns.
        let mut prefixes = vec![Vec::new()];
        for (position, column) in sorted_by.iter().enumerate() {
            let Some(values) = &self.columns[*column].values else {
                break;
            };
            if prefixes.len() * values.len() > MAX_RANGES {
                break;
            }
            let mut values = values.clone();
            if orders.get(position) == Some(&Order::Descending) {
                values.reverse();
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
            access.is_exact = true;
            return access;
        }
        // Each limit must be in the ranges. Known values are, for the first columns, and
        // then a start and an end, for one more.
        let is_used = |column: usize, limit: &ColumnLimit| {
            let has_bounds = (&limit.start, &limit.end) != (&Bound::Unbounded, &Bound::Unbounded);
            match sorted_by.iter().position(|each| *each == column) {
                Some(position) if position < access.equal => !has_bounds,
                Some(position) if position == access.equal => limit.values.is_none(),
                _ => limit.values.is_none() && !has_bounds,
            }
        };
        let mut limits = self.columns.iter().enumerate();
        access.is_exact = self.is_exact && limits.all(|(column, limit)| is_used(column, limit));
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
fn bound(column: &Column, value: &Value, is_included: bool, rounding: Rounding) -> Bound<Value> {
    match convert(column.column_type, column.size, value, rounding) {
        // If it was rounded, the limit itself is on the right side of the original one.
        Some(stored) if is_included || stored.compare(value) != Some(Ordering::Equal) => {
            Bound::Included(stored)
        }
        Some(stored) => Bound::Excluded(stored),
        None => Bound::Unbounded,
    }
}

/// Returns the value, or one close to it, as a column of this type can have it. Only reals
/// are always rounded to the nearest one.
fn convert(column_type: Type, size: Size, value: &Value, rounding: Rounding) -> Option<Value> {
    let round = |value: f64| match rounding {
        Rounding::Up => value.ceil(),
        _ => value.floor(),
    };
    match (column_type, value) {
        (to, Value::Real(value)) if to.is_integer() && value.is_nan() => None,
        // Too large ones become the largest integer.
        (to, Value::Real(value)) if to.is_integer() => Some(Value::Integer(round(*value) as i64)),
        (to, Value::Decimal(value)) if to.is_integer() => {
            Some(Value::Integer(value.at_scale(0, rounding) as i64))
        }
        (Type::Real, Value::Integer(value)) => Some(Value::Real(*value as f64)),
        (Type::Real, Value::Decimal(value)) => Some(Value::Real(value.to_real())),
        (Type::Decimal, Value::Integer(_) | Value::Real(_) | Value::Decimal(_)) => {
            let Size::Digits { precision, scale } = size else {
                let accepted = column_type.accept(Cow::Borrowed(value));
                return accepted.map(Cow::into_owned);
            };
            let digits = match value {
                Value::Integer(value) => Decimal::new(*value, 0).at_scale(scale, rounding),
                Value::Decimal(value) => value.at_scale(scale, rounding),
                Value::Real(value) => Decimal::round_real(*value, scale, rounding)?,
                _ => return None,
            };
            // Larger than all that a column can have, but still in order.
            // The key of a small column has only 64 bits.
            let most = 10_i128.pow(precision.max(MAX_SMALL_DIGITS).into()) - 1;
            Some(Value::Decimal(Decimal::new(
                digits.clamp(-most, most),
                scale,
            )))
        }
        (Type::Timestamp | Type::Instant, Value::Date(_))
        | (Type::Timestamp, Value::Instant(_))
        | (Type::Instant, Value::Timestamp(_)) => {
            let accepted = column_type.accept(Cow::Borrowed(value));
            accepted.map(Cow::into_owned)
        }
        (Type::Date, Value::Timestamp(time) | Value::Instant(time)) => {
            let date = Date::from(*time);
            Some(Value::Date(match rounding {
                Rounding::Up if date.start() < *time => Date::new(date.days() + 1)?,
                _ => date,
            }))
        }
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
    /// Returns whether all rows in the ranges match, and no others.
    fn has_exact_ranges(&self) -> bool {
        match &self.source {
            Some(source) if self.joins.is_empty() && self.applies.is_empty() => source.is_exact(),
            _ => false,
        }
    }

    /// Returns a line for each part of the plan, such as `search users by index by_age
    /// (age =), about 12 rows`. Shows no values, as they can be long.
    pub fn describe(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for Apart {
            grouping, source, ..
        } in &self.apart
        {
            lines.extend(source.describe());
            lines.push(grouping.describe(source.is_exact()).to_owned());
        }
        match &self.source {
            _ if !self.apart.is_empty() => {}
            Some(source) => lines.extend(source.describe()),
            None => lines.push("no table".to_owned()),
        }
        if let Some(hops) = &self.hops {
            let groups = hops.groups;
            lines.push(format!(
                "hop from one group to the next, about {groups} of them"
            ));
        }
        if let Some(first) = &self.first {
            let rows = first.rows;
            lines.push(format!(
                "sort, and only keep the first {rows} rows, before the rest"
            ));
        }
        lines.extend(self.joins.iter().map(Join::describe));
        for apply in &self.applies {
            lines.push(format!("find subquery {} for each row", apply.subquery + 1));
        }
        if let (Some(group), true) = (&self.group, self.apart.is_empty()) {
            lines.push(group.describe(self.has_exact_ranges()).to_owned());
        }
        if !self.row_numbers.is_empty() {
            lines.push("number the rows".to_owned());
        }
        if self.distinct {
            lines.push("remove duplicates".to_owned());
        }
        if !self.distinct_on.is_empty() {
            lines.push("keep the first row of each key of DISTINCT ON".to_owned());
        }
        let keep = match self.limit.needed() {
            Some(rows) => format!("the first {rows} rows"),
            None => String::new(),
        };
        match (self.sort.is_empty(), keep.is_empty()) {
            (true, true) => {}
            (true, false) => lines.push(format!("stop after {keep}")),
            (false, true) => lines.push("sort".to_owned()),
            (false, false) => lines.push(format!("sort, and only keep {keep}")),
        }
        lines
    }
}

impl Source {
    /// Returns whether all rows in the ranges match, and no others.
    pub fn is_exact(&self) -> bool {
        // With several parts, a row can be in more than one.
        matches!(&self.parts[..], [part] if part.is_exact())
    }

    fn describe(&self) -> impl Iterator<Item = String> {
        let parts = self.parts.iter();
        parts.map(|part| part.access.describe(&self.table))
    }
}

impl Grouping {
    /// `is_exact` is whether all rows that would be read match.
    fn describe(&self, is_exact: bool) -> &'static str {
        match self {
            group if group.is_sorted => "group neighbors",
            group if !group.keys.is_empty() => "group",
            group if group.only_first => "stop after the first value",
            group if group.only_counts() && is_exact => "count without reading the rows",
            _ => "make one row of all",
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
        let mut how = String::new();
        if self.columns.only_index() {
            how += ", without reading the table";
        }
        if self.order == Order::Descending {
            how += ", backwards";
        }
        if let Some(search) = self.search {
            let index = &table.searches[search].index.name;
            return format!("search {name} by full-text index {index}, about {rows} rows");
        }
        let (by, columns) = match self.index(table) {
            Some(index) if self.equal == 0 && !self.has_limits => {
                let order = format!("in the order of index {}", index.name);
                return format!("read all of {name} {order}{how}, about {rows} rows");
            }
            Some(index) => (format!("index {}", index.name), &index.columns),
            None if self.equal == 0 && !self.has_limits => {
                return format!("read all of {name}{how}, about {rows} rows");
            }
            None => ("primary key".to_owned(), &table.primary_key),
        };
        let used = self.equal + usize::from(self.has_limits);
        let columns = columns[..used].iter().enumerate().map(|(i, column)| {
            let column = table.key_name(*column);
            match i {
                _ if i < self.each => format!("each {column}"),
                _ if i < self.equal => format!("{column} ="),
                _ => format!("{column} in a range"),
            }
        });
        let columns = columns.collect::<Vec<_>>().join(", ");
        let places = match self.ranges.len() {
            1 => String::new(),
            places => format!(" in {places} places"),
        };
        format!("search {name} by {by} ({columns}){places}{how}, about {rows} rows")
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    thread_local! {
        /// How often a subquery found its rows in the way of the row before.
        pub static AGAIN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// With this, it never does.
        pub static EACH_TIME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    use crate::{
        Database,
        sql::{execute, parse, syntax::Statement},
        store::{MAIN_BRANCH, MemoryStore},
        test_util::{Random, for_long, run},
    };

    fn execute_all(db: &Database<MemoryStore>, statements: &[&str]) {
        for sql in statements {
            run(db.execute(MAIN_BRANCH, sql, &[])).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    fn parsed(sql: &str) -> Select {
        match parse::parse(sql).unwrap().statement {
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
            // Indexes can have these too.
            ("coalesce(b, 3)", number as _),
            ("(x / 2)", number as _),
            ("substr(t, 1, 1)", text as _),
        ][random.below(7)];
        let operators = [
            "=",
            "=",
            "<",
            "<=",
            ">",
            ">=",
            "<>",
            "IS DISTINCT FROM",
            "IS NOT DISTINCT FROM",
        ];
        let operator = operators[random.below(operators.len())];
        let mut value = || value(random);
        let (first, second, third) = (value(), value(), value());
        if random.below(8) == 0 {
            let patterns = [
                "'a%'", "'a%b'", "'%'", "'b'", "'_%'", "'a\\%'", "'%a'", "NULL", "'ab%%'",
            ];
            let not = ["", "NOT "][random.below(2)];
            let value = ["t", "substr(t, 1, 1)", "lower(t)"][random.below(3)];
            let pattern = patterns[random.below(patterns.len())];
            return format!("{value} {not}LIKE {pattern}");
        }
        match random.below(14) {
            12 => "b IS NULL".into(),
            13 => ["b > a", "NOT b > a", "(b > a) IS NULL"][random.below(3)].into(),
            0 => format!("{column} BETWEEN {first} AND {second}"),
            1 | 2 => format!("{column} IN ({first}, {second}, {third})"),
            3 => format!("{column} IS NULL"),
            4 => format!("{first} {operator} {column}"),
            5 => format!("NOT {column} {operator} {first}"),
            6 => format!("({column} = {first} OR {column} = {second})"),
            _ => format!("{column} {operator} {first}"),
        }
    }

    /// What `read_in_every_way` really did.
    #[derive(Debug)]
    struct Reads {
        /// How often counting did not have to look at the condition.
        exact: usize,
        /// How many queries found rows.
        with_rows: usize,
        only_index: usize,
        split_count: usize,
        /// How often the table and each index were read.
        used: [usize; 9],
        /// How often for each value of the first column, see `each.rs`, and how often that
        /// found rows.
        each: usize,
        each_with_rows: usize,
    }

    /// Fills a table with random rows, and runs each random query in every way there is.
    fn read_in_every_way(mut random: Random, queries: usize) -> Reads {
        let db = Database::new(MemoryStore::new());
        execute_all(
            &db,
            &[
                "CREATE TABLE r (a BIGINT, b BIGINT, x REAL, t TEXT, id INT, PRIMARY KEY (a, x, id))",
                "CREATE INDEX by_b ON r (b)",
                "CREATE INDEX by_tb ON r (t, b)",
                "CREATE INDEX by_xat ON r (x DESC, a, t DESC)",
                "CREATE UNIQUE INDEX by_btid ON r (b, t DESC, id)",
                "CREATE INDEX by_value ON r (coalesce(b, 3), lower(t) DESC, a)",
                "CREATE INDEX by_half ON r ((x / 2) DESC, b)",
                "CREATE INDEX by_first ON r (substr(t, 1, 1), (x / 2))",
                "CREATE INDEX by_test ON r ((b > a), (b IS NULL))",
            ],
        );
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

        let (mut with_rows, mut used) = (0, [0; 9]);
        let (mut only_index, mut split_count, mut exact) = (0, 0, 0);
        let (mut each, mut each_with_rows) = (0, 0);
        let read = |plan: &SelectPlan| {
            let mut rows = run(execute::run_select(&snapshot, plan, Inputs::default()))
                .unwrap()
                .rows;
            let id = |row: &Vec<Value>| row.last().unwrap().clone();
            rows.sort_by(|left, right| id(left).compare(&id(right)).unwrap());
            rows
        };
        for _ in 0..queries {
            let conditions: Vec<_> = (0..1 + random.below(4))
                .map(|_| condition(&mut random))
                .collect();
            let outputs = ["*", "id", "b, b + 1, b, id", "t, a, id", "x, id"][random.below(5)];
            let sql = format!("SELECT {outputs} FROM r WHERE {}", conditions.join(" AND "));
            let mut plan = run(plan_select(
                &snapshot,
                &Known::default(),
                &parsed(&sql),
                Inputs::default(),
            ))
            .unwrap();
            let mut results = vec![(String::new(), read(&plan))];
            let table = plan.source.as_ref().unwrap().table.clone();
            let needed = plan.needed(&table);
            let mut limits = Limits::none(&table);
            let goal = Goal::new(Some(&table), &[], &plan.outputs, plan.limit);
            limits.is_exact = false; // It ignores the condition.
            let read_all = ways(&limits, &needed, &goal);
            limits.is_exact = true;
            limits.add(plan.filter.as_ref().unwrap());

            let mut choices = Vec::new();
            for access in read_all.into_iter().chain(ways(&limits, &needed, &goal)) {
                used[access.index.map_or(0, |index| index + 1)] += 1;
                only_index += usize::from(access.columns.only_index());
                choices.push(vec![Part {
                    access,
                    condition: None,
                }]);
            }
            let for_each = run(each::ways(&snapshot, &limits, &needed, u64::MAX)).unwrap();
            let for_each = for_each.into_iter().map(|(_, access)| access);
            let for_each: Vec<_> = for_each.collect();
            for access in &for_each {
                assert!(access.ranges.len() > 1, "{sql}\n{access:?}");
                each += 1;
                each_with_rows += usize::from(!results[0].1.is_empty());
                choices.push(vec![Part {
                    access: access.clone(),
                    condition: None,
                }]);
            }
            for sides in splits(&table, plan.filter.as_ref().unwrap()) {
                let parts = run(split(&snapshot, &limits, sides, &needed, &goal)).unwrap();
                choices.push(parts.1);
                split_count += 1;
            }
            // Counting does not look at rows that have to match anyway.
            let count = parsed(&sql.replace(&format!("SELECT {outputs}"), "SELECT count(*)"));
            let mut count = run(plan_select(
                &snapshot,
                &Known::default(),
                &count,
                Inputs::default(),
            ))
            .unwrap();
            let expected = vec![vec![Value::Integer(results[0].1.len() as i64)]];
            let chosen = run(execute::run_select(&snapshot, &count, Inputs::default())).unwrap();
            assert_eq!(chosen.rows, expected, "{sql}\n{:?}", count.describe());
            count.hops = None; // These are only for the way that was chosen.
            for access in ways(&limits, &needed, &goal).into_iter().chain(for_each) {
                exact += usize::from(access.is_exact && !results[0].1.is_empty());
                count.source.as_mut().unwrap().parts = vec![Part {
                    access,
                    condition: None,
                }];
                let rows = run(execute::run_select(&snapshot, &count, Inputs::default()))
                    .unwrap()
                    .rows;
                assert_eq!(rows, expected, "{sql}\n{:?}", count.describe());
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
        Reads {
            exact,
            with_rows,
            only_index,
            split_count,
            used,
            each,
            each_with_rows,
        }
    }

    #[test]
    fn every_way_to_read_gives_the_same_rows() {
        let reads = read_in_every_way(Random(1), 20_000);
        assert!(reads.exact > 1_000, "{reads:?}");
        assert!(reads.with_rows > 2_000, "{reads:?}");
        assert!(
            reads.only_index > 2_000 && reads.split_count > 2_000,
            "{reads:?}"
        );
        assert!(reads.used.iter().all(|count| *count > 2_000), "{reads:?}");
        assert!(
            reads.each > 5_000 && reads.each_with_rows > 2_000,
            "{reads:?}"
        );
    }

    #[test]
    #[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
    fn every_way_to_read_gives_the_same_rows_with_new_seeds() {
        for_long(|seed| {
            // Few, so that there are many different tables.
            read_in_every_way(Random::from_seed(seed), 1_000);
        });
    }

    /// If the planner thought that a partial index has all rows of a query, but it does not,
    /// rows would be missing.
    #[test]
    fn partial_indexes_have_all_rows_that_are_read_from_them() {
        let mut random = Random(5);
        let (mut used, mut unused, mut found) = (0, 0, 0);
        for _ in 0..60 {
            let db = Database::new(MemoryStore::new());
            execute_all(
                &db,
                &[
                    "CREATE TABLE r (id INT PRIMARY KEY, a BIGINT, b BIGINT, x REAL, t TEXT, o BOOLEAN)",
                ],
            );
            let boolean = |random: &mut Random| ["true", "false", "NULL"][random.below(3)];
            let any = |random: &mut Random| match random.below(6) {
                0 => ["o", "NOT o", "o = true"][random.below(3)].to_owned(),
                1 => format!("{} IS NOT NULL", ["a", "b", "x", "t"][random.below(4)]),
                _ => condition(random),
            };
            let mut conditions = Vec::new();
            for index in 0..6 {
                let columns = ["a", "b DESC", "t, a", "x", "id DESC", "o, b"][random.below(6)];
                let sides = (0..1 + random.below(2)).map(|_| any(&mut random));
                let condition = sides.collect::<Vec<_>>().join(" AND ");
                let sql = format!("CREATE INDEX i{index} ON r ({columns}) WHERE {condition}");
                execute_all(&db, &[&sql]);
                conditions.push(condition);
            }
            for id in 0..80 {
                let (a, b) = (number(&mut random), random.below(6));
                let (x, t, o) = (number(&mut random), text(&mut random), boolean(&mut random));
                let a = if a.contains('.') || a.contains('e') {
                    "2".into()
                } else {
                    a
                };
                let old = random.below(80);
                let (o2, t2) = (boolean(&mut random), text(&mut random));
                execute_all(
                    &db,
                    &[
                        &format!("INSERT INTO r VALUES ({id}, {a}, {b}, {x}, {t}, {o})"),
                        &format!(
                            "UPDATE r SET b = {}, o = {o2} WHERE id = {old}",
                            random.below(6)
                        ),
                        &format!(
                            "UPDATE r SET t = {t2}, a = NULL WHERE id = {}",
                            random.below(300)
                        ),
                        &format!("DELETE FROM r WHERE id = {}", random.below(400)),
                    ],
                );
            }
            let snapshot = run(db.read(MAIN_BRANCH)).unwrap();
            let problems = run(crate::relational::check_integrity(&snapshot)).unwrap();
            assert_eq!(problems, [""; 0], "{conditions:?}");
            for _ in 0..150 {
                let mut sides = vec![any(&mut random)];
                if random.below(3) > 0 {
                    sides.push(conditions[random.below(conditions.len())].clone());
                }
                let sql = format!("SELECT id FROM r WHERE {}", sides.join(" AND "));
                let mut plan = run(plan_select(
                    &snapshot,
                    &Known::default(),
                    &parsed(&sql),
                    Inputs::default(),
                ))
                .unwrap();
                let read = |plan: &SelectPlan| {
                    let result = run(execute::run_select(&snapshot, plan, Inputs::default()));
                    let ids = result
                        .unwrap()
                        .rows
                        .into_iter()
                        .map(|row| format!("{row:?}"));
                    let mut ids = ids.collect::<Vec<_>>();
                    ids.sort();
                    ids
                };
                let chosen = read(&plan);
                let table = plan.source.as_ref().unwrap().table.clone();
                let (needed, goal) = (plan.needed(&table), plan.goal(Some(&table)));
                let mut limits = Limits::none(&table);
                limits.add(plan.filter.as_ref().unwrap());
                let mut expected = None;
                let all = ways(&limits, &needed, &goal);
                used += all.len() - 1;
                unused += table.indexes.len() + 1 - all.len();
                for access in all {
                    plan.source.as_mut().unwrap().parts = vec![Part {
                        access,
                        condition: None,
                    }];
                    let rows = read(&plan);
                    // The first one reads the table.
                    let expected = expected.get_or_insert_with(|| rows.clone());
                    assert_eq!(
                        rows,
                        *expected,
                        "{sql}\n{:?}\n{conditions:?}",
                        plan.describe()
                    );
                    assert_eq!(chosen, *expected, "{sql}\n{conditions:?}");
                }
                found += usize::from(!chosen.is_empty());
            }
        }
        assert!(
            used > 5_000 && unused > 5_000 && found > 4_000,
            "{used} {unused} {found}"
        );
    }

    #[test]
    fn every_way_to_sort_gives_the_same_rows() {
        let db = Database::new(MemoryStore::new());
        execute_all(
            &db,
            &[
                "CREATE TABLE r (a INT, b INT, t TEXT, id INT, PRIMARY KEY (a, id))",
                "CREATE INDEX by_b ON r (b)",
                "CREATE INDEX by_b_back ON r (b DESC, t)",
                "CREATE INDEX by_bt ON r (b, t DESC, a)",
                "CREATE INDEX by_tb ON r (t, b)",
                "CREATE UNIQUE INDEX by_id ON r (id)",
                "CREATE INDEX by_sum ON r ((b + a), t)",
                "CREATE INDEX by_minus ON r ((-id) DESC)",
            ],
        );
        let mut random = Random(5);
        let rows = (0..1_500).map(|id| {
            let b = match random.below(6) {
                0 => "NULL".into(),
                _ => random.below(8).to_string(),
            };
            let id = id * 7 % 1_500;
            format!("({}, {b}, {}, {id})", random.below(8), text(&mut random))
        });
        let rows = rows.collect::<Vec<_>>().join(", ");
        execute_all(&db, &[&format!("INSERT INTO r VALUES {rows}")]);
        let snapshot = run(db.read(MAIN_BRANCH)).unwrap();

        let (mut without_sort, mut backwards, mut split_count) = (0, 0, 0);
        for _ in 0..3_000 {
            let condition = match random.below(5) {
                0 => "true".to_owned(),
                1 => format!("a = {}", random.below(8)),
                2 => format!("b IN ({}, {})", random.below(8), random.below(8)),
                3 => format!("t = 'a' AND b < {}", random.below(8)),
                _ => format!("b = {} OR t = 'ab'", random.below(8)),
            };
            // The last one makes the order complete, so that only one result is right.
            let mut terms: Vec<_> = (0..random.below(3))
                .map(|_| {
                    let column = ["a", "b", "t", "b + a", "-id"][random.below(5)];
                    let direction = ["", "", "", "ASC", "DESC", "NULLS LAST"][random.below(6)];
                    format!("{column} {direction}")
                })
                .collect();
            let last = ["id", "id", "id DESC"][random.below(3)];
            terms.push(last.into());
            let mut sql = format!(
                "SELECT a, t, b FROM r WHERE {condition} ORDER BY {}",
                terms.join(", ")
            );
            let all = parsed(&sql);
            let (count, offset) = (random.below(700), random.below(3) * random.below(40));
            sql += &format!(" LIMIT {count} OFFSET {offset}");

            // Reads everything, then sorts everything.
            let mut plan = run(plan_select(
                &snapshot,
                &Known::default(),
                &all,
                Inputs::default(),
            ))
            .unwrap();
            let table = plan.source.as_ref().unwrap().table.clone();
            let needed = plan.needed(&table);
            let mut limits = Limits::none(&table);
            let nothing = Goal::new(None, &[], &[], Limit::default());
            let one = |access| {
                vec![Part {
                    access,
                    condition: None,
                }]
            };
            limits.is_exact = false; // It ignores the condition.
            let read_all = ways(&limits, &needed, &nothing).swap_remove(0);
            limits.is_exact = true;
            plan.source.as_mut().unwrap().parts = one(read_all);
            let unsorted = run(plan_select(
                &snapshot,
                &Known::default(),
                &parsed(&sql),
                Inputs::default(),
            ))
            .unwrap();
            let expected_plan = run(plan_select(
                &snapshot,
                &Known::default(),
                &all,
                Inputs::default(),
            ))
            .unwrap();
            plan.sort = sort_keys(&all, &expected_plan);
            let rows = run(execute::run_select(&snapshot, &plan, Inputs::default()))
                .unwrap()
                .rows;
            let expected: Vec<_> = rows.into_iter().skip(offset).take(count).collect();

            let chosen = run(execute::run_select(&snapshot, &unsorted, Inputs::default()))
                .unwrap()
                .rows;
            assert_eq!(chosen, expected, "{sql}\n{:?}", unsorted.describe());

            let goal = Goal::new(Some(&table), &plan.sort, &plan.outputs, unsorted.limit);
            if let Some(filter) = &plan.filter {
                limits.add(filter);
            }
            let sort = plan.sort.clone();
            plan.limit = unsorted.limit;
            for mut access in ways(&limits, &needed, &goal) {
                let order = goal.order_of(&access, &limits);
                without_sort += usize::from(order.is_some());
                backwards += usize::from(order == Some(Order::Descending));
                access.order = order.unwrap_or(Order::Ascending);
                plan.sort = match order {
                    Some(_) => Vec::new(),
                    None => sort.clone(),
                };
                plan.source.as_mut().unwrap().parts = one(access);
                let rows = run(execute::run_select(&snapshot, &plan, Inputs::default()))
                    .unwrap()
                    .rows;
                assert_eq!(rows, expected, "{sql}\n{:?}", plan.describe());
            }
            plan.sort = sort;
            for sides in splits(&table, plan.filter.as_ref().unwrap()) {
                let parts = split(&snapshot, &limits, sides, &needed, &goal);
                plan.source.as_mut().unwrap().parts = run(parts).unwrap().1;
                let rows = run(execute::run_select(&snapshot, &plan, Inputs::default()))
                    .unwrap()
                    .rows;
                assert_eq!(rows, expected, "{sql}\n{:?}", plan.describe());
                split_count += 1;
            }
        }
        assert!(without_sort > 300, "{without_sort}");
        assert!(backwards > 100, "{backwards}");
        assert!(split_count > 300, "{split_count}");
    }

    #[test]
    fn aggregates_that_are_found_apart_are_the_same() {
        let db = Database::new(MemoryStore::new());
        execute_all(
            &db,
            &[
                "CREATE TABLE r (a INT, b INT, t TEXT, id INT, PRIMARY KEY (a, id))",
                "CREATE INDEX by_b ON r (b)",
                "CREATE INDEX by_bt ON r (b, t DESC)",
                "CREATE INDEX by_t ON r (t DESC)",
                "CREATE INDEX by_sum ON r ((b + a))",
                "CREATE INDEX some ON r (id) WHERE b = 3",
            ],
        );
        let mut random = Random(11);
        let rows = (0..1_500).map(|id| {
            let b = match random.below(3) {
                0 => "NULL".into(),
                _ => random.below(8).to_string(),
            };
            format!("({}, {b}, {}, {id})", random.below(8), text(&mut random))
        });
        let rows = rows.collect::<Vec<_>>().join(", ");
        execute_all(&db, &[&format!("INSERT INTO r VALUES {rows}")]);
        let snapshot = run(db.read(MAIN_BRANCH)).unwrap();
        let select = |sql: &str| {
            let plan = run(plan_select(
                &snapshot,
                &Known::default(),
                &parsed(sql),
                Inputs::default(),
            ))
            .unwrap();
            let result = run(execute::run_select(&snapshot, &plan, Inputs::default()));
            (plan, result.unwrap().rows)
        };

        let mut apart = 0;
        for _ in 0..2_000 {
            let condition = match random.below(8) {
                0 | 1 => "true".to_owned(),
                2 => format!("a = {}", random.below(9)),
                3 => format!("b IN ({}, {})", random.below(9), random.below(9)),
                4 => format!("t = 'a' AND b < {}", random.below(8)),
                5 => format!("b = 3 AND id > {}", random.below(1_600)),
                6 => "b IS NULL".to_owned(),
                _ => format!("b = {} OR t = 'ab'", random.below(8)),
            };
            let wanted: Vec<_> = (0..2 + random.below(3))
                .map(|_| {
                    let column = ["a", "b", "t", "id", "b + a", "DISTINCT b"][random.below(6)];
                    match random.below(5) {
                        0 => "count(*)".to_owned(),
                        1 | 2 => format!("min({column})"),
                        _ => format!("max({column})"),
                    }
                })
                .collect();
            let having = ["", "", "HAVING count(*) > 100"][random.below(3)];
            let sql = |more: &str| {
                let wanted = wanted.join(", ");
                format!("SELECT {wanted}{more} FROM r WHERE {condition} {having}")
            };
            let (plan, found) = select(&sql(""));
            apart += usize::from(!plan.apart.is_empty());
            // The sum needs every row.
            let (all, mut expected) = select(&sql(", sum(id)"));
            assert!(all.apart.is_empty());
            expected.iter_mut().for_each(|row| {
                row.pop();
            });
            assert_eq!(found, expected, "{}\n{:?}", sql(""), plan.describe());
        }
        assert!(apart > 300, "{apart}");
    }

    #[test]
    fn counting_a_key_is_counting_rows() {
        let db = Database::new(MemoryStore::new());
        let find = |sql: &str| {
            let result = run(db.execute(MAIN_BRANCH, sql, &[])).unwrap();
            let rows = result.rows.into_iter();
            let show = |value: &Value| match value {
                Value::Text(text) => text.clone(),
                Value::Integer(value) => value.to_string(),
                other => format!("{other:?}"),
            };
            let row = |row: Vec<Value>| row.iter().map(show).collect::<Vec<_>>().join("|");
            rows.map(row).collect::<Vec<_>>().join("; ")
        };
        find("CREATE TABLE a (id INT PRIMARY KEY, x INT, y INT NOT NULL)");
        find("INSERT INTO a VALUES (1, NULL, 1), (2, 1, 1), (3, 1, 2)");
        for (sql, expected) in [
            ("SELECT count(id), count(y), count(x) FROM a", "3|3|2"),
            ("SELECT count(DISTINCT y) FROM a", "2"),
            ("SELECT count(id ORDER BY x) FROM a WHERE id > 1", "2"),
            (
                "SELECT count(a.id), count(b.id), count(b.y) FROM a LEFT JOIN a b ON b.id = a.x",
                "3|2|2",
            ),
            ("SELECT count(b.id) FROM a JOIN a b ON b.id = a.x", "2"),
            (
                "SELECT count(z) FROM (SELECT y AS z FROM a UNION ALL SELECT NULL) t",
                "3",
            ),
            (
                "SELECT (SELECT count(b.id) FROM a b WHERE b.x = a.id) FROM a ORDER BY id",
                "2; 0; 0",
            ),
        ] {
            assert_eq!(find(sql), expected, "{sql}");
        }
        for id in 4..400 {
            find(&format!("INSERT INTO a VALUES ({id}, 1, 1)"));
        }
        let plan = |what: &str| find(&format!("EXPLAIN SELECT count({what}) FROM a WHERE id > 5"));
        assert_eq!(plan("id"), plan("*"));
        assert_ne!(plan("x"), plan("*"));
    }

    #[test]
    fn hops_from_group_to_group_find_the_same_as_reading_all_rows() {
        let db = Database::new(MemoryStore::new());
        execute_all(
            &db,
            &[
                "CREATE TABLE r (a INT, b INT, t TEXT, id INT, PRIMARY KEY (a, id))",
                "CREATE INDEX by_b ON r (b)",
                "CREATE INDEX by_bt ON r (b, t DESC)",
                "CREATE INDEX by_t_back ON r (t DESC, b DESC, a)",
                "CREATE INDEX by_t ON r (t, a, b)",
                "CREATE INDEX some ON r (t, id) WHERE b = 3",
            ],
        );
        let mut random = Random(17);
        let rows = (0..4_000).map(|id| {
            let b = match random.below(4) {
                0 => "NULL".into(),
                _ => random.below(8).to_string(),
            };
            format!("({}, {b}, {}, {id})", random.below(8), text(&mut random))
        });
        let rows = rows.collect::<Vec<_>>().join(", ");
        execute_all(&db, &[&format!("INSERT INTO r VALUES {rows}")]);
        // A transaction has to see its own changes too, for which no counts are in the tree.
        let mut txn = run(db.write(MAIN_BRANCH)).unwrap();
        for sql in [
            "DELETE FROM r WHERE id % 5 = 0 AND a < 3",
            "UPDATE r SET b = 9, t = 'new' WHERE id % 50 = 1",
            "DELETE FROM r WHERE a = 6",
        ] {
            let prepared = db.prepare(sql).unwrap();
            let given = execute::Given {
                parameters: &[],
                variables: None,
                session: &Default::default(),
                messages: &Default::default(),
                depth: 0,
            };
            run(execute::run(&mut txn, &prepared, given)).unwrap();
        }
        let snapshot = run(db.read(MAIN_BRANCH)).unwrap();

        let (mut hopped, mut stopped, mut backwards) = (0, 0, 0);
        for round in 0..3_000 {
            let condition = match random.below(9) {
                0..3 => "true".to_owned(),
                3 => format!("a = {}", random.below(9)),
                4 => format!("b IN ({}, {})", random.below(9), random.below(9)),
                5 => format!("t = 'a' AND b < {}", random.below(8)),
                6 => format!("b <> {}", random.below(9)),
                7 => "b = 3".to_owned(),
                _ => format!("t > 'a' AND a <> {}", random.below(8)),
            };
            let keys = ["a", "b", "t", "b, t", "t, b", "b + 1", "t, a"][random.below(7)];
            let sql = if random.below(3) == 0 {
                // By all columns, so that only one order is right.
                let order = match random.below(4) {
                    0 | 1 => String::new(),
                    2 => format!("ORDER BY {} DESC", keys.replace(',', " DESC,")),
                    _ => format!("ORDER BY {keys} LIMIT 3"),
                };
                format!("SELECT DISTINCT {keys} FROM r WHERE {condition} {order}")
            } else {
                let wanted: Vec<_> = (0..1 + random.below(3))
                    .map(|_| {
                        let column = ["a", "b", "t", "id", "b + a"][random.below(5)];
                        match random.below(6) {
                            0 | 1 => "count(*)".to_owned(),
                            2 => format!("count({column})"),
                            3 => format!("min({column})"),
                            4 => format!("max({column})"),
                            _ => format!("count(DISTINCT {column})"),
                        }
                    })
                    .collect();
                let wanted = wanted.join(", ");
                match random.below(6) {
                    0 => format!("SELECT {wanted} FROM r WHERE {condition}"),
                    _ => {
                        format!("SELECT {keys}, {wanted} FROM r WHERE {condition} GROUP BY {keys}")
                    }
                }
            };
            let select = parsed(&sql);
            // As each row has another ID, no two of them are the same for this one.
            let every_row = format!("WHERE id + 0 IS NOT NULL AND {condition}");
            let every_row = sql.replace(&format!("WHERE {condition}"), &every_row);
            let every_row = parsed(&every_row.replace("LIMIT 3", ""));
            let limit = if sql.contains("LIMIT 3") {
                3
            } else {
                usize::MAX
            };
            type Find<'f> = &'f dyn Fn(&Select) -> (SelectPlan, Vec<Vec<Value>>);
            let mut check = |find: Find<'_>| {
                let (plan, found) = find(&select);
                let (all, mut expected) = find(&every_row);
                expected.truncate(limit);
                assert!(all.hops.is_none());
                let sorted = |rows: Vec<Vec<Value>>| {
                    let mut rows: Vec<_> = rows.iter().map(|row| format!("{row:?}")).collect();
                    if !sql.contains("ORDER BY") {
                        rows.sort();
                    }
                    rows
                };
                assert_eq!(
                    sorted(found),
                    sorted(expected),
                    "{sql}\n{:?}",
                    plan.describe()
                );
                if let (Some(hops), Some(source)) = (&plan.hops, &plan.source) {
                    hopped += 1;
                    stopped += usize::from(hops.most < hops.groups);
                    let order = source.parts[0].access.order;
                    backwards += usize::from(order == Order::Descending);
                }
            };
            // Sometimes it gives up after a few groups.
            let most = (random.below(3) == 0).then(|| random.below(6) as u64);
            if round % 2 == 0 {
                check(&|select| find(&snapshot, select, most));
            } else {
                check(&|select| find(&*txn, select, most));
            }
        }
        assert!(hopped > 800, "{hopped}");
        assert!(stopped > 100, "{stopped}");
        assert!(backwards > 20, "{backwards}");
    }

    /// Runs a query. If it uses hops, these stop after `most`.
    fn find(
        reader: &impl Reader,
        select: &Select,
        most: Option<u64>,
    ) -> (SelectPlan, Vec<Vec<Value>>) {
        let known = Known::default();
        let planning = plan_select(reader, &known, select, Inputs::default());
        let mut plan = run(planning).unwrap();
        if let (Some(hops), Some(most)) = (&mut plan.hops, most) {
            hops.most = most;
        }
        let result = run(execute::run_select(reader, &plan, Inputs::default()));
        (plan, result.unwrap().rows)
    }

    /// Returns how to sort, also if the plan found that this is not needed.
    fn sort_keys(select: &Select, plan: &SelectPlan) -> Vec<SortKey> {
        let table = &plan.source.as_ref().unwrap().table;
        let scope = Scope {
            tables: &[ScopeTable {
                name: "r",
                start: 0,
                width: table.columns.len(),
                columns: ScopeColumns::Table(table),
                merged: &[],
            }],
            parameters: Parameters::Values(Inputs::default()),
            aggregates: None,
            is_exact: false,
            applied: None,
        };
        let keys = select.order.iter().map(|term| {
            let key = scope.order_term(&term.expression, &plan.outputs).unwrap();
            let mut outputs = plan.outputs.iter();
            SortKey {
                output: outputs.position(|output| output.expression == key).unwrap(),
                direction: term.direction,
            }
        });
        keys.collect()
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
                "count(*) FROM p",
                "read all of p, about 10000 rows; count without reading the rows",
            ),
            (
                "count(*), count(*) + 1 FROM p WHERE age < 90",
                "search p by index by_age (age in a range), without reading the table, about 9000 rows; count without reading the rows",
            ),
            (
                "count(*) FROM p WHERE city = 3 AND age > 5",
                "search p by index by_city_age (city =, age in a range), without reading the table, about 1343 rows; count without reading the rows",
            ),
            (
                "count(*) FROM p WHERE age <> 5",
                "read all of p in the order of index by_age, without reading the table, about 10000 rows; hop from one group to the next, about 100 of them; make one row of all",
            ),
            (
                "count(id) FROM p WHERE id < 10",
                "search p by primary key (id in a range), about 10 rows; count without reading the rows",
            ),
            (
                "count(age) FROM p WHERE id < 10",
                "search p by primary key (id in a range), about 10 rows; make one row of all",
            ),
            (
                "max(id) FROM p",
                "read all of p, backwards, about 10000 rows; stop after the first value",
            ),
            (
                "min(age) FROM p WHERE city = 3",
                "search p by index by_city_age (city =), without reading the table, about 1429 rows; stop after the first value",
            ),
            (
                "min(age), max(age) FROM p",
                "read all of p in the order of index by_age, without reading the table, about 10000 rows; stop after the first value; read all of p in the order of index by_age, without reading the table, backwards, about 10000 rows; stop after the first value",
            ),
            (
                "max(id), count(*), max(id) + 1 FROM p",
                "read all of p, backwards, about 10000 rows; stop after the first value; read all of p, about 10000 rows; count without reading the rows",
            ),
            // One of them needs all rows, so the others can use them too.
            (
                "min(id), max(email || 'x') FROM p",
                "read all of p, about 10000 rows; make one row of all",
            ),
            (
                "min(id), max(id), sum(id) FROM p",
                "read all of p, about 10000 rows; make one row of all",
            ),
            (
                "min(id), max(id) FROM p WHERE id < 2",
                "search p by primary key (id in a range), about 2 rows; make one row of all",
            ),
            (
                "city, count(*) FROM p GROUP BY city ORDER BY 2 LIMIT 3",
                "read all of p in the order of index by_city_age, without reading the table, about 10000 rows; hop from one group to the next, about 7 of them; group neighbors; sort, and only keep the first 3 rows",
            ),
            (
                "id % 7, count(*) FROM p GROUP BY id % 7",
                "read all of p, about 10000 rows; group",
            ),
            (
                "city, max(email) FROM p GROUP BY city",
                "read all of p, about 10000 rows; group",
            ),
            (
                "DISTINCT city FROM p WHERE id < 10",
                "search p by primary key (id in a range), about 10 rows; remove duplicates",
            ),
            (
                "DISTINCT age FROM p WHERE city = 3 ORDER BY age DESC LIMIT 4",
                "search p by index by_city_age (city =), without reading the table, backwards, about 1429 rows; hop from one group to the next, about 99 of them; remove duplicates; stop after the first 4 rows",
            ),
            (
                "city, max(age), count(*) FROM p GROUP BY city",
                "read all of p in the order of index by_city_age, without reading the table, about 10000 rows; hop from one group to the next, about 7 of them; group neighbors",
            ),
            // There is one row in each group.
            (
                "email, count(*) FROM p GROUP BY email",
                "read all of p in the order of index p_email_key, without reading the table, about 10000 rows; group neighbors",
            ),
            // The next page, after a row with 50 and 200.
            (
                "* FROM p WHERE city = 3 AND (age < 50 OR age = 50 AND id < 200) ORDER BY age DESC, id DESC LIMIT 5",
                "search p by index by_city_age (city =, age in a range), backwards, about 729 rows; stop after the first 5 rows",
            ),
            (
                "* FROM p WHERE age = 5 AND city = 1 OR age = 5 AND city = 2",
                "search p by index by_city_age (city =, age =) in 2 places, about 28 rows",
            ),
            ("* FROM p ORDER BY id", "read all of p, about 10000 rows"),
            (
                "* FROM p ORDER BY id, age DESC",
                "read all of p, about 10000 rows",
            ),
            (
                "* FROM p ORDER BY id DESC NULLS FIRST",
                "read all of p, backwards, about 10000 rows",
            ),
            (
                "* FROM p ORDER BY age DESC, id DESC LIMIT 5",
                "read all of p in the order of index by_age, backwards, about 10000 rows; stop after the first 5 rows",
            ),
            (
                "* FROM p ORDER BY age DESC, id LIMIT 5",
                "read all of p, about 10000 rows; sort, and only keep the first 5 rows",
            ),
            (
                "* FROM p WHERE city = 3 ORDER BY age DESC LIMIT 5",
                "search p by index by_city_age (city =), backwards, about 1429 rows; stop after the first 5 rows",
            ),
            // Skipping only needs the index.
            (
                "* FROM p ORDER BY age LIMIT 5 OFFSET 8000",
                "read all of p in the order of index by_age, about 10000 rows; stop after the first 8005 rows",
            ),
            (
                "* FROM p ORDER BY id DESC",
                "read all of p, backwards, about 10000 rows",
            ),
            (
                "* FROM p LIMIT 5",
                "read all of p, about 10000 rows; stop after the first 5 rows",
            ),
            (
                "* FROM p ORDER BY age LIMIT 5 OFFSET 2",
                "read all of p in the order of index by_age, about 10000 rows; stop after the first 7 rows",
            ),
            // Looking up every row is slower than sorting.
            (
                "* FROM p ORDER BY age",
                "read all of p, about 10000 rows; sort",
            ),
            (
                "id FROM p ORDER BY age",
                "read all of p in the order of index by_age, without reading the table, about 10000 rows",
            ),
            (
                "* FROM p ORDER BY age LIMIT 9000",
                "read all of p, about 10000 rows; sort, and only keep the first 9000 rows",
            ),
            (
                "* FROM p WHERE city = 3 ORDER BY age, id LIMIT 5",
                "search p by index by_city_age (city =), about 1429 rows; stop after the first 5 rows",
            ),
            (
                "* FROM p WHERE city = 3 ORDER BY city, age LIMIT 5",
                "search p by index by_city_age (city =), about 1429 rows; stop after the first 5 rows",
            ),
            (
                "* FROM p WHERE id = 3 ORDER BY age + 1",
                "search p by primary key (id =), about 1 rows",
            ),
            // Only 100 rows match, so it is faster to find them all first.
            (
                "* FROM p WHERE age = 5 ORDER BY id + 1 LIMIT 1",
                "search p by index by_age (age =), about 100 rows; sort, and only keep the first 1 rows",
            ),
            (
                "* FROM p WHERE age = 5 OR id = 3 LIMIT 2",
                "search p by index by_age (age =), about 100 rows; search p by primary key (id =), about 1 rows; stop after the first 2 rows",
            ),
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

    /// Random queries with a limit, whose order only the first table decides, run with all
    /// of its rows and with only the first ones. Rows that are equal in the order are there
    /// on purpose: which of them are in the result must not change either.
    #[test]
    fn the_first_rows_before_the_joins_give_the_same_rows() {
        let db = Database::new(MemoryStore::new());
        execute_all(
            &db,
            &[
                "CREATE TABLE r (a INT, b INT, t TEXT, id INT, PRIMARY KEY (a, id))",
                "CREATE INDEX by_b ON r (b)",
                "CREATE TABLE c (id INT PRIMARY KEY, r_a INT, r_id INT, x INT)",
                "CREATE INDEX c_by_r ON c (r_a, r_id)",
            ],
        );
        let mut random = Random(11);
        let rows = (0..1_500).map(|id| {
            let b = match random.below(6) {
                0 => "NULL".into(),
                _ => random.below(8).to_string(),
            };
            format!("({}, {b}, {}, {id})", id % 8, text(&mut random))
        });
        let rows = rows.collect::<Vec<_>>().join(", ");
        execute_all(&db, &[&format!("INSERT INTO r VALUES {rows}")]);
        // Some rows of `r` have none of these, and some have several.
        let rows = (0..2_500).map(|id| {
            let of = random.below(1_800);
            format!("({id}, {}, {of}, {})", of % 8, random.below(5))
        });
        let rows = rows.collect::<Vec<_>>().join(", ");
        execute_all(&db, &[&format!("INSERT INTO c VALUES {rows}")]);
        let snapshot = run(db.read(MAIN_BRANCH)).unwrap();

        let (mut used, mut unused, mut read_less, mut with_rows) = (0, 0, 0, 0);
        let mut subqueries = 0;
        for _ in 0..1_500 {
            let condition = match random.below(4) {
                0 | 1 => "true".to_owned(),
                2 => format!("r.a < {}", 1 + random.below(8)),
                _ => format!("r.b IN ({}, {})", random.below(8), random.below(8)),
            };
            let mut terms: Vec<_> = (0..1 + random.below(3))
                .map(|_| {
                    let column = ["r.a", "r.b", "r.t", "r.id"][random.below(4)];
                    let direction = ["", "", "ASC", "DESC", "NULLS LAST", "DESC NULLS LAST"];
                    format!("{column} {}", direction[random.below(6)])
                })
                .collect();
            let on = "c.r_a = r.a AND c.r_id = r.id";
            let sql = match random.below(8) {
                0..=2 => format!(
                    "SELECT r.a, r.id, r.t, r.b, count(c.id), sum(c.x) FROM r \
                    LEFT JOIN c ON {on} WHERE {condition} GROUP BY r.a, r.id, r.t, r.b"
                ),
                3 | 4 => {
                    format!("SELECT r.id, r.t, c.x FROM r LEFT JOIN c ON {on} WHERE {condition}")
                }
                5 | 6 => format!(
                    "SELECT r.id, r.t, (SELECT count(*) FROM c WHERE {on}) FROM r WHERE {condition}"
                ),
                // These cannot do it: a join that removes rows, and an order by what it adds.
                _ if random.below(2) == 0 => {
                    format!("SELECT r.id, r.t, c.x FROM r JOIN c ON {on} WHERE {condition}")
                }
                _ => {
                    terms.insert(0, "count(c.id) DESC".into());
                    format!(
                        "SELECT r.a, r.id, count(c.id) FROM r LEFT JOIN c ON {on} \
                        WHERE {condition} GROUP BY r.a, r.id, r.t, r.b"
                    )
                }
            };
            let (count, offset) = (random.below(700), random.below(3) * random.below(40));
            if sql.contains("(SELECT") {
                // Compared with another plan below, so only one result may be right.
                terms.push("r.a, r.id".into());
            }
            let order = terms.join(", ");
            let all = format!("{sql} ORDER BY {order}");
            let sql = format!("{all} LIMIT {count} OFFSET {offset}");
            if sql.contains("(SELECT") {
                // A subquery only runs in a whole statement. Without a limit, all rows of
                // the first table are needed, and sorted in the same way.
                let rows = |sql: &str| run(db.execute(MAIN_BRANCH, sql, &[])).unwrap().rows;
                let (first, all) = (rows(&sql), rows(&all));
                let expected = all.into_iter().skip(offset).take(count);
                assert_eq!(first, expected.collect::<Vec<_>>(), "{sql}");
                let plan = rows(&format!("EXPLAIN {sql}"));
                let is_first = |line: &Vec<Value>| matches!(&line[..], [Value::Text(line)] if line.contains("before the rest"));
                // Not if an index has the order already.
                subqueries += usize::from(plan.iter().any(is_first));
                continue;
            }
            let mut plan = run(plan_select(
                &snapshot,
                &Known::default(),
                &parsed(&sql),
                Inputs::default(),
            ))
            .unwrap();
            let read = |plan: &SelectPlan| {
                let before = crate::rows_read();
                let rows = run(execute::run_select(&snapshot, plan, Inputs::default()));
                (rows.unwrap().rows, crate::rows_read() - before)
            };
            let (first, read_first) = read(&plan);
            if plan.first.take().is_none() {
                unused += 1;
                continue;
            }
            let (all, read_all) = read(&plan);
            assert_eq!(first, all, "{sql}");
            used += 1;
            read_less += usize::from(read_first < read_all);
            with_rows += usize::from(!all.is_empty());
        }
        let counts = (used, unused, subqueries, read_less, with_rows);
        assert!(used > 700 && unused > 200, "{counts:?}");
        // With a hash table for the other table, as many rows are read as before.
        assert!(subqueries > 250 && read_less > 100, "{counts:?}");
        assert!(with_rows > 700, "{counts:?}");
    }
}
