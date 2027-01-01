//! Puts rows into groups, and calculates COUNT, SUM and so on for each one.

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
};

use super::{
    expression::{Expression, TOO_MANY_DIGITS},
    syntax::{Direction, Function},
    time::TimeFunction,
};
use crate::{
    Error, Result,
    memory::{Kept, size_of_row, size_of_value},
    relational::{DecimalSum, Table, Timestamp, Type, Value, encode_equal},
};

/// How to turn rows into groups. The result has a row for each group, with the keys
/// and then the aggregates.
pub struct Grouping {
    /// Rows are in the same group if these are equal. Without any, all rows are one
    /// group, even if there are no rows.
    pub keys: Vec<Expression>,
    pub aggregates: Vec<Aggregate>,
    /// Which groups to keep, calculated from the row of the group.
    pub having: Option<Expression>,
    /// The rows come in such an order that nothing after the first value matters.
    pub only_first: bool,
    /// The rows of each group come one after the other.
    pub is_sorted: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Aggregate {
    pub function: Function,
    /// `None` for `COUNT(*)`.
    pub argument: Option<Expression>,
    /// Use equal values only once.
    pub distinct: bool,
    /// For `string_agg`: what is put between the texts.
    pub separator: Option<String>,
    /// The order in which the values are taken, if not that of the rows.
    pub order: Vec<(Expression, Direction)>,
}

impl Aggregate {
    /// The expressions that it reads from a row.
    pub fn parts(&self) -> impl Iterator<Item = &Expression> {
        let order = self.order.iter().map(|(expression, _)| expression);
        self.argument.iter().chain(order)
    }

    pub fn parts_mut(&mut self) -> impl Iterator<Item = &mut Expression> {
        let order = self.order.iter_mut().map(|(expression, _)| expression);
        self.argument.iter_mut().chain(order)
    }
}

impl Grouping {
    pub fn width(&self) -> usize {
        self.keys.len() + self.aggregates.len()
    }

    /// Returns whether only the number of rows matters, and not what is in them.
    pub fn only_counts(&self) -> bool {
        let mut aggregates = self.aggregates.iter();
        self.keys.is_empty() && aggregates.all(|aggregate| aggregate.argument.is_none())
    }

    /// Returns whether the least and the greatest value of a column, and the number of rows,
    /// are enough for rows that are all in one group. That is so for `count(*)`, and for the
    /// count, the least and the greatest of the column itself.
    fn takes_ranges(&self, column: usize) -> bool {
        let is_column = |argument: &Expression| *argument == Expression::Column(column);
        let is_enough = |aggregate: &Aggregate| {
            let of_column = matches!(
                aggregate.function,
                Function::Count | Function::Min | Function::Max
            ) && aggregate.argument.as_ref().is_some_and(is_column);
            !aggregate.distinct
                && aggregate.order.is_empty()
                && (aggregate.argument.is_none() || of_column)
        };
        !self.only_first
            && self.keys.iter().all(|key| never_falls(key, column))
            && self.aggregates.iter().all(is_enough)
    }
}

/// A key of a grouping that can be calculated for many rows of a block at once.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ArrayKey {
    /// The column that says what a row belongs to. A block is sorted by it.
    Series,
    /// Something that never gets less when the time gets greater.
    Time,
}

/// How a grouping takes the rows of a block as columns, and not one row after the other.
#[derive(Clone, Debug, PartialEq)]
pub struct ArrayShape {
    pub keys: Vec<ArrayKey>,
    /// For each aggregate, the column that it is of. `None` for `count(*)`.
    pub columns: Vec<Option<usize>>,
}

/// The values of one column for all rows of a block, also for rows that are NULL, which have
/// any value.
#[derive(Clone, Copy)]
pub enum Numbers<'a> {
    Integers(&'a [i64]),
    Reals(&'a [f64]),
}

/// A column of a block for an aggregate.
#[derive(Clone, Copy)]
pub struct Array<'a> {
    pub numbers: Numbers<'a>,
    /// Whether each row is NULL. Empty if none is.
    pub nulls: &'a [bool],
    /// The value that a number of the column is in a row.
    pub value: &'a dyn Fn(i64) -> Value,
}

/// In `Groups::add_arrays`: the row is not added.
pub const NO_GROUP: u32 = u32::MAX;

impl Grouping {
    /// Returns how the rows of a block of this time series can be added as columns, if they
    /// can: every key is the series column or follows the time, and every aggregate is a
    /// count, a sum, an average, the least or the greatest of one column of numbers.
    pub fn array_shape(&self, table: &Table) -> Option<ArrayShape> {
        let series = table.series.as_ref()?;
        if self.only_first || self.is_sorted {
            return None;
        }
        let key = |key: &Expression| match key {
            Expression::Column(column) if series.columns.first() == Some(column) => {
                Some(ArrayKey::Series)
            }
            key if never_falls(key, series.time) => Some(ArrayKey::Time),
            _ => None,
        };
        let column = |aggregate: &Aggregate| {
            if aggregate.distinct || !aggregate.order.is_empty() {
                return None;
            }
            let Some(argument) = &aggregate.argument else {
                return (aggregate.function == Function::Count).then_some(None);
            };
            let Expression::Column(column) = argument else {
                return None;
            };
            let column_type = table.columns.get(*column)?.column_type;
            let is_number = matches!(
                column_type,
                Type::Integer | Type::Int32 | Type::Int16 | Type::Real
            );
            let is_time = matches!(column_type, Type::Instant | Type::Date);
            let fits = match aggregate.function {
                Function::Sum | Function::Average => is_number,
                Function::Count | Function::Min | Function::Max => is_number || is_time,
                _ => false,
            };
            fits.then_some(Some(*column))
        };
        Some(ArrayShape {
            keys: self.keys.iter().map(key).collect::<Option<_>>()?,
            columns: self.aggregates.iter().map(column).collect::<Option<_>>()?,
        })
    }
}

/// Returns whether this is the column, or something that never gets less when the column gets
/// greater, and reads nothing else. Then rows between two with the same result have it too.
fn never_falls(expression: &Expression, column: usize) -> bool {
    match expression {
        Expression::Column(found) => *found == column,
        Expression::Time(TimeFunction::Truncate(_) | TimeFunction::Bucket(_), time) => {
            never_falls(time, column)
        }
        _ => false,
    }
}

/// The groups of the rows so far.
pub struct Groups<'p> {
    grouping: &'p Grouping,
    /// The number of each group, by its encoded keys. Not needed for sorted rows.
    numbers: HashMap<Vec<u8>, usize>,
    /// The group of the last row, as the next one is often in the same.
    last: Option<(Vec<u8>, usize)>,
    /// The encoded keys of the current row.
    encoded: Vec<u8>,
    /// The encoded value of the current row, for an aggregate with DISTINCT. Kept from row to
    /// row, so that a value that was seen before needs no memory.
    value: Vec<u8>,
    count: usize,
    /// The keys of all groups, one after the other.
    keys: Vec<Value>,
    /// The aggregates of all groups, one after the other.
    states: Vec<State>,
    /// What the groups take, without the results of their aggregates.
    kept: Kept,
}

struct State {
    result: Partial,
    /// The encoded values so far, if equal ones count only once.
    seen: Option<HashSet<Vec<u8>>>,
    /// With ORDER BY, the values with what they are sorted by, which are added at the end.
    sorted: Option<Vec<(Vec<Value>, Value)>>,
}

impl<'p> Groups<'p> {
    pub fn new(grouping: &'p Grouping) -> Self {
        let mut groups = Self {
            grouping,
            numbers: HashMap::new(),
            last: None,
            encoded: Vec::new(),
            value: Vec::new(),
            count: 0,
            keys: Vec::new(),
            states: Vec::new(),
            kept: Kept::default(),
        };
        if grouping.keys.is_empty() {
            groups.start_group();
        }
        groups
    }

    pub fn add(&mut self, row: &[Value]) -> Result<()> {
        let width = self.grouping.aggregates.len();
        let start = self.find_group(row)? * width;
        let states = &mut self.states[start..start + width];
        for (aggregate, state) in self.grouping.aggregates.iter().zip(states) {
            let Some(argument) = &aggregate.argument else {
                state.result.add_rows(1);
                continue;
            };
            // Most aggregates are of a column, and neither DISTINCT nor sorted.
            if let (Some(value), None, None) = (argument.plain(row), &state.seen, &state.sorted) {
                if *value != Value::Null || aggregate.function == Function::ArrayAgg {
                    state.result.add(value);
                }
                continue;
            }
            let value = argument.evaluate(row)?;
            if *value == Value::Null && aggregate.function != Function::ArrayAgg {
                continue;
            }
            if let Some(seen) = &mut state.seen {
                self.value.clear();
                encode_equal(&mut self.value, &value);
                if seen.contains(&self.value) {
                    continue;
                }
                self.kept.add(self.value.len())?;
                seen.insert(self.value.clone());
            }
            match &mut state.sorted {
                Some(sorted) => {
                    let keys = aggregate.order.iter().map(|(key, _)| key.evaluate(row));
                    let keys = keys.map(|key| key.map(std::borrow::Cow::into_owned));
                    let keys: Vec<Value> = keys.collect::<Result<_>>()?;
                    self.kept.add(size_of_row(&keys) + size_of_value(&value))?;
                    sorted.push((keys, value.into_owned()));
                }
                None => state.result.add(&value),
            }
        }
        Ok(())
    }

    /// Adds many rows that are the same for all aggregates, but for those that have an element
    /// in `extremes`: that is their result for these rows, or NULL.
    pub fn add_same(
        &mut self,
        row: &[Value],
        count: usize,
        extremes: &[Option<Value>],
    ) -> Result<()> {
        let width = self.grouping.aggregates.len();
        let start = self.find_group(row)? * width;
        let states = &mut self.states[start..start + width];
        let aggregates = self.grouping.aggregates.iter().zip(extremes);
        for ((aggregate, extreme), state) in aggregates.zip(states) {
            if let Some(value) = extreme {
                if *value != Value::Null {
                    state.result.add(value);
                }
                continue;
            }
            let Some(argument) = &aggregate.argument else {
                state.result.add_rows(count);
                continue;
            };
            let value = argument.evaluate(row)?;
            if *value == Value::Null {
                continue;
            }
            match &mut state.seen {
                Some(seen) => {
                    let mut encoded = Vec::new();
                    encode_equal(&mut encoded, &value);
                    if !seen.contains(&encoded) {
                        self.kept.add(encoded.len())?;
                        seen.insert(encoded);
                        state.result.add(&value);
                    }
                }
                None if aggregate.function == Function::Count => state.result.add_rows(count),
                None => state.result.add(&value),
            }
        }
        Ok(())
    }

    /// Adds `count` rows of which only the least and the greatest value of a column are known,
    /// and neither is NULL, if that is enough and all of them are in one group. `row` is only
    /// used to calculate with. Returns whether they were added.
    pub fn add_range(
        &mut self,
        row: &mut [Value],
        column: usize,
        (least, greatest): (&Value, &Value),
        count: usize,
    ) -> Result<bool> {
        let grouping = self.grouping;
        if !grouping.takes_ranges(column) {
            return Ok(false);
        }
        let encode = |row: &[Value]| {
            let mut encoded = Vec::new();
            for key in &grouping.keys {
                encode_equal(&mut encoded, &*key.evaluate(row)?);
            }
            Ok::<_, Error>(encoded)
        };
        row[column] = greatest.clone();
        let of_greatest = encode(row)?;
        row[column] = least.clone();
        if encode(row)? != of_greatest {
            return Ok(false);
        }
        let aggregates = grouping.aggregates.iter();
        let extremes = aggregates.map(|aggregate| match aggregate.function {
            Function::Min => Some(least.clone()),
            Function::Max => Some(greatest.clone()),
            _ => None,
        });
        let extremes: Vec<_> = extremes.collect();
        self.add_same(row, count, &extremes)?;
        Ok(true)
    }

    pub fn grouping(&self) -> &'p Grouping {
        self.grouping
    }

    /// Returns the keys of the group of a row, encoded. Two rows are in the same group if
    /// these are the same.
    pub fn keys_of(&self, row: &[Value]) -> Result<Vec<u8>> {
        let mut encoded = Vec::new();
        for key in &self.grouping.keys {
            encode_equal(&mut encoded, &*key.evaluate(row)?);
        }
        Ok(encoded)
    }

    /// Returns a guess of the first time after `micros` at which a row is in another group,
    /// if nothing but the time of the row changes. It is right for `time_bucket` and
    /// `date_trunc` of the time itself. Who asks must check it, as it is wrong for other keys.
    pub fn next_edge(&self, micros: i64) -> Option<i64> {
        let time = Timestamp::new(micros)?;
        let edges = self.grouping.keys.iter().filter_map(|key| match key {
            Expression::Time(function, _) => Some(function.next_edge(time)?.micros()),
            _ => None,
        });
        edges.min()
    }

    /// Returns the number of the group that a row belongs to, which is a new one if it is the
    /// first row of it.
    pub fn group_of(&mut self, row: &[Value]) -> Result<usize> {
        self.find_group(row)
    }

    /// Adds the rows of a block, as for `add`, in their order. `of_rows` has a position in
    /// `numbers` for each row, where the number of its group is, or `NO_GROUP` if the row is
    /// not added. No two elements of `numbers` are the same. `arrays` has an element for each
    /// aggregate, as `Grouping::array_shape` says.
    pub fn add_arrays(&mut self, of_rows: &[u32], numbers: &[usize], arrays: &[Option<Array<'_>>]) {
        let width = self.grouping.aggregates.len();
        let aggregates = self.grouping.aggregates.iter().zip(arrays).enumerate();
        for (position, (aggregate, array)) in aggregates {
            let states = &mut self.states;
            let at = |local: usize| numbers[local] * width + position;
            // Which rows count: those that are added and not NULL.
            let nulls = array.map_or(&[][..], |array| array.nulls);
            let rows = of_rows.iter().enumerate();
            let rows = rows.filter(|(row, local)| {
                **local != NO_GROUP && !nulls.get(*row).copied().unwrap_or(false)
            });
            let rows = rows.map(|(row, local)| (row, *local as usize));
            let mut counts = vec![0_i64; numbers.len()];
            match (
                aggregate.function,
                array.map(|array| (array.numbers, array.value)),
            ) {
                (Function::Count, _) => rows.for_each(|(_, local)| counts[local] += 1),
                (Function::Sum | Function::Average, Some((Numbers::Reals(values), _))) => {
                    // As `Sum::add`, with the same result to the last bit.
                    let start = |local| match states[at(local)].result.sum() {
                        Some(Sum::Real(sum, lost)) => (*sum, *lost, true),
                        _ => (0.0, 0.0, false),
                    };
                    let mut sums: Vec<(f64, f64, bool)> = (0..numbers.len()).map(start).collect();
                    for (row, local) in rows {
                        let value = values[row];
                        let (sum, lost, has_value) = &mut sums[local];
                        counts[local] += 1;
                        if !*has_value {
                            (*sum, *lost, *has_value) = (value, 0.0, true);
                            continue;
                        }
                        let total = *sum + value;
                        *lost += match sum.abs() >= value.abs() {
                            true => (*sum - total) + value,
                            false => (value - total) + *sum,
                        };
                        *sum = total;
                    }
                    for (local, (sum, lost, has_value)) in sums.into_iter().enumerate() {
                        if has_value && let Some(state) = states[at(local)].result.sum() {
                            *state = Sum::Real(sum, lost);
                        }
                    }
                }
                (Function::Sum | Function::Average, Some((Numbers::Integers(values), _))) => {
                    let start = |local| match states[at(local)].result.sum() {
                        Some(Sum::Integer(sum)) => *sum,
                        _ => 0,
                    };
                    let mut sums: Vec<i128> = (0..numbers.len()).map(start).collect();
                    for (row, local) in rows {
                        sums[local] += i128::from(values[row]);
                        counts[local] += 1;
                    }
                    for (local, sum) in sums.into_iter().enumerate() {
                        if counts[local] > 0
                            && let Some(state) = states[at(local)].result.sum()
                        {
                            *state = Sum::Integer(sum);
                        }
                    }
                }
                (Function::Min | Function::Max, Some((Numbers::Integers(values), value))) => {
                    let is_max = aggregate.function == Function::Max;
                    let mut best: Vec<Option<i64>> = vec![None; numbers.len()];
                    for (row, local) in rows {
                        let found = values[row];
                        let is_better = |best: i64| (found > best) == is_max && found != best;
                        if best[local].is_none_or(is_better) {
                            best[local] = Some(found);
                        }
                    }
                    for (local, best) in best.into_iter().enumerate() {
                        if let Some(best) = best {
                            states[at(local)].result.add(&value(best));
                        }
                    }
                }
                (Function::Min | Function::Max, Some((Numbers::Reals(values), _))) => {
                    let wanted = match aggregate.function {
                        Function::Max => Ordering::Greater,
                        _ => Ordering::Less,
                    };
                    // The first of those that are equal, as -0 and 0 are, like `Partial::add`.
                    let mut best: Vec<Option<f64>> = vec![None; numbers.len()];
                    for (row, local) in rows {
                        let found = Value::Real(values[row]);
                        let is_better =
                            |best: f64| found.compare(&Value::Real(best)) == Some(wanted);
                        if best[local].is_none_or(is_better) {
                            best[local] = Some(values[row]);
                        }
                    }
                    for (local, best) in best.into_iter().enumerate() {
                        if let Some(best) = best {
                            states[at(local)].result.add(&Value::Real(best));
                        }
                    }
                }
                // `array_shape` allows nothing else.
                _ => {}
            }
            for (local, count) in counts.into_iter().enumerate() {
                states[at(local)].result.add_count(count);
            }
        }
    }

    pub fn only_counts(&self) -> bool {
        self.grouping.only_counts()
    }

    /// Adds rows of which only the number matters.
    pub fn add_rows(&mut self, count: usize) {
        for state in &mut self.states {
            state.result.add_rows(count);
        }
    }

    /// Takes over the results of other groups for the aggregates at these positions. Both must
    /// have all rows in one group.
    pub fn take(&mut self, positions: &[usize], other: Groups<'_>) {
        for (position, state) in positions.iter().zip(other.states) {
            self.states[*position] = state;
        }
    }

    /// Returns whether more rows would change nothing.
    pub fn is_done(&self) -> bool {
        let has_value = |state: &State| !matches!(state.result, Partial::Extreme(_, None));
        self.grouping.only_first && self.states.iter().all(has_value)
    }

    /// Returns the number of the group that the row belongs to.
    fn find_group(&mut self, row: &[Value]) -> Result<usize> {
        if self.grouping.keys.is_empty() {
            return Ok(0);
        }
        self.encoded.clear();
        for key in &self.grouping.keys {
            match key.plain(row) {
                Some(value) => encode_equal(&mut self.encoded, value),
                None => encode_equal(&mut self.encoded, &*key.evaluate(row)?),
            }
        }
        if let Some((encoded, number)) = &self.last
            && *encoded == self.encoded
        {
            return Ok(*number);
        }
        let known = match self.grouping.is_sorted {
            true => None,
            false => self.numbers.get(&self.encoded),
        };
        let number = match known {
            Some(number) => *number,
            None => {
                // The keys twice, as values and encoded, and the aggregates.
                let keys = self.grouping.keys.len() * size_of::<Value>();
                let states = self.grouping.aggregates.len() * size_of::<State>();
                self.kept.add(keys + 2 * self.encoded.len() + states)?;
                for key in &self.grouping.keys {
                    self.keys.push(key.evaluate(row)?.into_owned());
                }
                if !self.grouping.is_sorted {
                    self.numbers.insert(self.encoded.clone(), self.count);
                }
                self.start_group()
            }
        };
        let (encoded, last) = self.last.get_or_insert_default();
        std::mem::swap(encoded, &mut self.encoded);
        *last = number;
        Ok(number)
    }

    fn start_group(&mut self) -> usize {
        let states = self.grouping.aggregates.iter().map(|aggregate| State {
            result: Partial::new(aggregate),
            seen: aggregate.distinct.then(HashSet::new),
            sorted: (!aggregate.order.is_empty()).then(Vec::new),
        });
        self.states.extend(states);
        self.count += 1;
        self.count - 1
    }

    /// Returns a row for each group, in the order of their first rows.
    pub fn finish(self) -> impl Iterator<Item = Result<Vec<Value>>> {
        let grouping = self.grouping;
        let (keys, aggregates) = (grouping.keys.len(), grouping.aggregates.len());
        let mut all_keys = self.keys.into_iter();
        let mut states = self.states.into_iter();
        (0..self.count).map(move |_| {
            let mut row = Vec::with_capacity(keys + aggregates);
            row.extend(all_keys.by_ref().take(keys));
            for (aggregate, mut state) in grouping.aggregates.iter().zip(states.by_ref()) {
                if let Some(mut sorted) = state.sorted.take() {
                    let directions: Vec<_> =
                        aggregate.order.iter().map(|(_, each)| *each).collect();
                    sorted.sort_by(|(left, _), (right, _)| compare_keys(&directions, left, right));
                    for (_, value) in &sorted {
                        state.result.add(value);
                    }
                }
                row.push(state.result.finish()?);
            }
            Ok(row)
        })
    }
}

/// Compares the values of ORDER BY in an aggregate. The sort is stable, so equal ones keep the
/// order of their rows.
fn compare_keys(directions: &[Direction], left: &[Value], right: &[Value]) -> Ordering {
    for ((direction, left), right) in directions.iter().zip(left).zip(right) {
        let order = match (*left == Value::Null, *right == Value::Null) {
            (true, true) => Ordering::Equal,
            (true, false) if direction.nulls_first => Ordering::Less,
            (true, false) => Ordering::Greater,
            (false, true) if direction.nulls_first => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                let order = left.compare(right).unwrap_or(Ordering::Equal);
                if direction.descending {
                    order.reverse()
                } else {
                    order
                }
            }
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

/// The result of an aggregate for the values so far.
enum Partial {
    Count(i64),
    Sum(Sum),
    Average(Sum, i64),
    /// The smallest or largest value, if it compares like this with all others.
    Extreme(Ordering, Option<Value>),
    /// The texts so far, and what goes between them.
    Texts(Option<String>, String),
    /// The elements of an array so far, as PostgreSQL writes them, or none if there were no
    /// rows.
    Array(Option<Vec<String>>),
}

impl Partial {
    fn new(aggregate: &Aggregate) -> Self {
        match aggregate.function {
            Function::StringAgg => {
                Partial::Texts(None, aggregate.separator.clone().unwrap_or_default())
            }
            Function::ArrayAgg => Partial::Array(None),
            Function::Count => Partial::Count(0),
            Function::Sum => Partial::Sum(Sum::Nothing),
            Function::Average => Partial::Average(Sum::Nothing, 0),
            Function::Min => Partial::Extreme(Ordering::Less, None),
            Function::Max => Partial::Extreme(Ordering::Greater, None),
        }
    }

    /// Adds a value that is not NULL.
    #[inline]
    fn add(&mut self, value: &Value) {
        match self {
            Partial::Count(count) => *count += 1,
            Partial::Sum(sum) => sum.add(value),
            Partial::Average(sum, count) => {
                sum.add(value);
                *count += 1;
            }
            Partial::Extreme(wanted, best) => {
                let is_better = |best: &Value| value.compare(best) == Some(*wanted);
                if best.as_ref().is_none_or(is_better) {
                    *best = Some(value.clone());
                }
            }
            Partial::Array(elements) => {
                let element = match value {
                    Value::Null => "NULL".to_owned(),
                    value => super::pg::functions::array_element(
                        &super::expression::as_text(value).unwrap_or_default(),
                    ),
                };
                elements.get_or_insert_default().push(element);
            }
            Partial::Texts(texts, separator) => {
                let text = crate::sql::expression::as_text(value).unwrap_or_default();
                match texts {
                    Some(texts) => {
                        texts.push_str(separator);
                        texts.push_str(&text);
                    }
                    None => *texts = Some(text),
                }
            }
        }
    }

    fn add_rows(&mut self, rows: usize) {
        if let Partial::Count(count) = self {
            *count += rows as i64;
        }
    }

    /// The sum so far, if this is one.
    fn sum(&mut self) -> Option<&mut Sum> {
        match self {
            Partial::Sum(sum) | Partial::Average(sum, _) => Some(sum),
            _ => None,
        }
    }

    /// Counts values that were added in another way: for a count and for an average.
    fn add_count(&mut self, values: i64) {
        if let Partial::Count(count) | Partial::Average(_, count) = self {
            *count += values;
        }
    }

    fn finish(self) -> Result<Value> {
        Ok(match self {
            Partial::Count(count) => Value::Integer(count),
            Partial::Sum(Sum::Nothing) | Partial::Average(Sum::Nothing, _) => Value::Null,
            Partial::Sum(Sum::Integer(sum)) => {
                let sum = i64::try_from(sum);
                let too_large = Error::Calculation("SUM is too large for an integer");
                Value::Integer(sum.map_err(|_| too_large)?)
            }
            Partial::Sum(Sum::Decimal(sum)) => Value::Decimal(sum.total().ok_or(TOO_MANY_DIGITS)?),
            Partial::Average(Sum::Decimal(sum), count) => {
                Value::Decimal(sum.average(count).ok_or(TOO_MANY_DIGITS)?)
            }
            Partial::Sum(sum) => Value::Real(sum.total()),
            Partial::Average(sum, count) => Value::Real(sum.total() / count as f64),
            Partial::Extreme(_, best) => best.unwrap_or(Value::Null),
            Partial::Texts(texts, _) => texts.map_or(Value::Null, Value::Text),
            Partial::Array(elements) => match elements {
                Some(elements) => Value::Text(format!("{{{}}}", elements.join(","))),
                None => Value::Null,
            },
        })
    }
}

enum Sum {
    Nothing,
    /// Large enough for any number of rows, so only the result has to fit.
    Integer(i128),
    Decimal(DecimalSum),
    /// The sum, and what was lost by rounding it. Without this, adding the same numbers
    /// in another order could give quite another result.
    Real(f64, f64),
}

impl Sum {
    fn add(&mut self, value: &Value) {
        match (&mut *self, value) {
            (Sum::Nothing, Value::Integer(value)) => *self = Sum::Integer(i128::from(*value)),
            (Sum::Nothing, Value::Real(value)) => *self = Sum::Real(*value, 0.0),
            (Sum::Nothing, Value::Decimal(value)) => {
                let mut sum = DecimalSum::default();
                sum.add(*value);
                *self = Sum::Decimal(sum);
            }
            (Sum::Decimal(sum), Value::Decimal(value)) => sum.add(*value),
            (Sum::Integer(sum), Value::Integer(value)) => *sum += i128::from(*value),
            (Sum::Real(sum, lost), Value::Real(value)) => {
                let total = *sum + value;
                *lost += match sum.abs() >= value.abs() {
                    true => (*sum - total) + value,
                    false => (value - total) + *sum,
                };
                *sum = total;
            }
            // All values of an expression have the same type.
            _ => {}
        }
    }

    fn total(&self) -> f64 {
        match self {
            // `finish` does not need it for decimal numbers.
            Sum::Nothing | Sum::Decimal(_) => 0.0,
            Sum::Integer(sum) => *sum as f64,
            // After an infinite value, the lost part makes no sense.
            Sum::Real(sum, _) if !sum.is_finite() => *sum,
            Sum::Real(sum, lost) => sum + lost,
        }
    }
}
