//! Adds the matching rows of other tables to the rows of the first one.
//!
//! Rows go through the joins in batches, as finding the matches can have to wait for the
//! store. A batch is done before the next one starts, so the order of the first table is
//! kept, and only a few rows are in memory. Of a hash table, all rows are in memory.

use std::{collections::HashMap, pin::Pin};

use super::{MIN_SORT, Target, compare_rows, matches, read_source, subquery::ApplyStage};
use crate::{
    Result,
    btree::{Finder, Order, Reader},
    interrupt::{self, Sometimes},
    memory::{Kept, size_of_row, size_of_value},
    relational::{
        Decimal, Value, encode_equal,
        rows::{self, find_match},
    },
    sql::{
        bind::Inputs,
        expression::Expression,
        plan::{First, Join, Method, SelectPlan, Source},
    },
};

const MAX_BATCH: usize = 256;

/// Reads the rows of all tables.
pub async fn read_joined(
    reader: &impl Reader,
    plan: &SelectPlan,
    inputs: Inputs<'_>,
    output: &mut (impl Target + Send),
) -> Result<()> {
    let Some(source) = &plan.source else {
        return Ok(());
    };
    let mut stages = Vec::new();
    for join in &plan.joins {
        let table = match &join.method {
            Method::Lookup(_) => None,
            Method::Hash { own_keys, .. } => {
                let mut table = HashTable::new(own_keys, &join.columns);
                read_source(reader, &join.source, join.filter.as_ref(), 0, &mut table).await?;
                if table.count == 0 && !join.is_left {
                    return Ok(());
                }
                Some(table)
            }
        };
        stages.push(Stage::Join(join, table));
    }
    for apply in &plan.applies {
        let stage = ApplyStage::new(apply, inputs, plan.rows_to_apply())?;
        stages.push(Stage::Apply(Box::new(stage)));
    }
    let mut batches = Batches {
        reader,
        stages: &stages,
        width: plan.row_width,
        start: plan.start,
        rows: Vec::new(),
        size: plan.first_batch().clamp(1, MAX_BATCH),
        output,
    };
    let Some(first) = &plan.first else {
        read_source(reader, source, plan.filter.as_ref(), 0, &mut batches).await?;
        return batches.flush().await;
    };
    let mut rows = FirstRows::new(first);
    read_source(reader, source, plan.filter.as_ref(), 0, &mut rows).await?;
    for mut row in rows.finish() {
        batches.add(&mut row)?;
        if batches.is_full() {
            batches.flush().await?;
            if batches.is_done() {
                return Ok(());
            }
        }
    }
    batches.flush().await
}

/// Collects the rows of the first table that are the first ones in some order, see `First`.
struct FirstRows<'p> {
    first: &'p First,
    /// Each row with its number, as their order is kept.
    rows: Vec<(usize, Vec<Value>)>,
    /// What `rows` takes.
    kept: Kept,
    /// How many rows there were.
    count: usize,
    /// Rows from here on are not needed.
    last: Option<Vec<Value>>,
}

impl<'p> FirstRows<'p> {
    fn new(first: &'p First) -> Self {
        Self {
            first,
            rows: Vec::new(),
            kept: Kept::default(),
            count: 0,
            last: None,
        }
    }

    /// Only keeps the rows that are needed, sorted.
    fn cut(&mut self) {
        // Keeps the order of equal rows, so that earlier ones stay first, as they do when
        // all rows are sorted at the end.
        let keys = &self.first.keys;
        self.rows
            .sort_by(|(_, left), (_, right)| compare_rows(keys, left, right));
        if self.rows.len() > self.first.rows {
            let dropped = self.rows[self.first.rows..].iter();
            self.kept
                .give_back(dropped.map(|(_, row)| size_of_row(row)).sum());
            self.rows.truncate(self.first.rows);
            self.last = self.rows.last().map(|(_, row)| row.clone());
        }
    }

    /// Returns the rows in the order in which they came.
    fn finish(mut self) -> impl Iterator<Item = Vec<Value>> {
        self.cut();
        self.rows.sort_by_key(|(number, _)| *number);
        self.rows.into_iter().map(|(_, row)| row)
    }
}

impl Target for FirstRows<'_> {
    fn add(&mut self, row: &mut [Value]) -> Result<()> {
        self.count += 1;
        // An equal row that comes later is after it too.
        if let Some(last) = &self.last
            && compare_rows(&self.first.keys, row, last).is_ge()
        {
            return Ok(());
        }
        self.kept.add_row(row)?;
        let taken = row.iter_mut();
        let taken = taken.map(|value| std::mem::replace(value, Value::Null));
        self.rows.push((self.count, taken.collect()));
        if self.rows.len() >= self.first.rows.max(MIN_SORT).saturating_mul(2) {
            self.cut();
        }
        Ok(())
    }

    fn is_done(&self) -> bool {
        false
    }
}

impl SelectPlan {
    /// Returns about how many rows need the results of the subqueries, or 0 if nobody knows.
    fn rows_to_apply(&self) -> u64 {
        let is_exact = self.source.as_ref().is_some_and(Source::is_exact);
        let is_first = self.joins.is_empty() && self.applies.len() == 1;
        match self.first_batch() {
            MAX_BATCH if is_first && is_exact => self.source_rows(),
            _ => 0,
        }
    }

    /// Returns how many rows to join at first. If a few could be enough, joining many
    /// would be a waste.
    fn first_batch(&self) -> usize {
        match &self.group {
            Some(group) if group.only_first => 1,
            None if self.sort.is_empty() => self.limit.needed().unwrap_or(MAX_BATCH),
            _ => MAX_BATCH,
        }
    }
}

enum Stage<'p> {
    /// There is no hash table if the matches are looked up.
    Join(&'p Join, Option<HashTable<'p>>),
    Apply(Box<ApplyStage<'p>>),
}

/// Collects the rows of the first table.
struct Batches<'a, R, T> {
    reader: &'a R,
    stages: &'a [Stage<'a>],
    /// The number of columns of all tables.
    width: usize,
    /// Where the columns of the first table start.
    start: usize,
    /// Rows with the columns of all tables, one after the other.
    rows: Vec<Value>,
    /// How many rows to collect.
    size: usize,
    output: &'a mut T,
}

impl<R: Reader, T: Target + Send> Target for Batches<'_, R, T> {
    fn add(&mut self, row: &mut [Value]) -> Result<()> {
        // Each value is written once: NULL before the columns of the first table, these
        // themselves, and NULL for the tables and subqueries after them.
        let end = self.rows.len() + self.width;
        self.rows.reserve(self.width);
        self.rows.resize(self.rows.len() + self.start, Value::Null);
        let taken = row.iter_mut();
        self.rows
            .extend(taken.map(|value| std::mem::replace(value, Value::Null)));
        self.rows.resize(end, Value::Null);
        Ok(())
    }

    fn is_full(&self) -> bool {
        self.rows.len() >= self.size * self.width
    }

    async fn flush(&mut self) -> Result<()> {
        join(
            self.reader,
            self.stages,
            &mut self.rows,
            self.width,
            self.output,
        )
        .await?;
        self.rows.clear();
        self.size = (self.size * 2).min(MAX_BATCH);
        Ok(())
    }

    fn is_done(&self) -> bool {
        self.output.is_done()
    }
}

/// Passes rows through all stages. This is boxed because it calls itself for the next
/// stage.
fn join<'a, R: Reader, T: Target + Send>(
    reader: &'a R,
    stages: &'a [Stage<'a>],
    rows: &'a mut [Value],
    width: usize,
    output: &'a mut T,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        let [stage, rest @ ..] = stages else {
            return Ok(());
        };
        let mut next = Next {
            reader,
            stages: rest,
            // More would only wait here if the output needs just a few.
            size: rows.len(),
            rows: Vec::new(),
            width,
            output,
        };
        let (join, hash_table) = match stage {
            Stage::Join(join, hash_table) => (join, hash_table),
            Stage::Apply(stage) => {
                stage.run(reader, rows, width).await?;
                for row in rows.chunks_exact_mut(width) {
                    interrupt::check()?;
                    if matches(stage.apply.filter.as_ref(), row)? {
                        next.add(row)?;
                    }
                    if next.is_full() {
                        next.flush().await?;
                        if next.output.is_done() {
                            return Ok(());
                        }
                    }
                }
                return next.flush().await;
            }
        };
        let table = &join.source.table;
        let mut found = vec![Value::Null; table.columns.len()];
        let mut key = Vec::new();
        let mut finder = Finder::default();
        let mut sometimes = Sometimes::default();
        for row in rows.chunks_exact_mut(width) {
            // Each lookup also checks, as it reads a page.
            sometimes.check()?;
            let mut has_match = false;
            match (&join.method, hash_table) {
                (Method::Lookup(lookup), _) => {
                    let is_match = |row: &[Value]| matches(join.filter.as_ref(), row);
                    match lookup.key(row)? {
                        None => {}
                        Some(key) if lookup.is_whole_key => {
                            let columns = &lookup.columns;
                            let search = find_match(
                                reader,
                                &mut finder,
                                table,
                                &key,
                                columns,
                                &mut found,
                                is_match,
                            );
                            if search.await? {
                                join.take(&mut found, row);
                                has_match = join.add(row, &mut next)?;
                            }
                        }
                        Some(key) => {
                            let index = lookup.index.map(|index| &table.indexes[index]);
                            let bound = std::ops::Bound::Included(&key[..]);
                            let order = Order::Ascending;
                            let cursor = rows::scan(reader, table, index, bound, bound, order);
                            let mut cursor = cursor.await?;
                            loop {
                                let mut is_full = false;
                                let add = |found: &mut [Value]| {
                                    join.take(found, row);
                                    has_match |= join.add(row, &mut next)?;
                                    is_full = next.is_full();
                                    Ok(!is_full && !(has_match && join.only_first))
                                };
                                let columns = &lookup.columns;
                                let reading =
                                    cursor.for_each_match(columns, &mut found, is_match, add);
                                reading.await?;
                                if !is_full {
                                    break;
                                }
                                next.flush().await?;
                                if next.output.is_done() {
                                    return Ok(());
                                }
                                if has_match && join.only_first {
                                    break;
                                }
                            }
                        }
                    }
                }
                (Method::Hash { keys, .. }, Some(table)) => {
                    let mut position = table.first(keys, row, &mut key)?;
                    while let Some(current) = position {
                        sometimes.check()?;
                        for (column, value) in join.columns.iter().zip(table.row(current)) {
                            row[join.start + column].clone_from(value);
                        }
                        has_match |= join.add(row, &mut next)?;
                        if next.is_full() {
                            next.flush().await?;
                            if next.output.is_done() {
                                return Ok(());
                            }
                        }
                        if has_match && join.only_first {
                            break;
                        }
                        position = table.next(current);
                    }
                }
                (Method::Hash { .. }, None) => {}
            }
            if !has_match && join.is_left {
                row[join.start..][..table.columns.len()].fill(Value::Null);
                if matches(join.keep.as_ref(), row)? {
                    next.add(row)?;
                }
            }
            if next.is_full() {
                next.flush().await?;
                if next.output.is_done() {
                    return Ok(());
                }
            }
        }
        next.flush().await
    })
}

impl Join {
    /// Moves the columns of the table into the row of all tables.
    #[inline]
    fn take(&self, found: &mut [Value], row: &mut [Value]) {
        for column in &self.columns {
            std::mem::swap(&mut row[self.start + column], &mut found[*column]);
        }
    }

    /// Passes on the row if it should be in the result. Returns whether it is a match,
    /// which is not the same for a left join.
    #[inline]
    fn add<R: Reader, T: Target + Send>(
        &self,
        row: &mut [Value],
        next: &mut Next<'_, R, T>,
    ) -> Result<bool> {
        if !matches(self.on.as_ref(), row)? {
            return Ok(false);
        }
        if matches(self.keep.as_ref(), row)? {
            next.add(row)?;
        }
        Ok(true)
    }
}

/// Where the rows of a stage go: to the next one, or to the output after the last.
struct Next<'a, R, T> {
    reader: &'a R,
    stages: &'a [Stage<'a>],
    rows: Vec<Value>,
    /// How many values to collect.
    size: usize,
    width: usize,
    output: &'a mut T,
}

impl<R: Reader, T: Target + Send> Next<'_, R, T> {
    #[inline]
    fn add(&mut self, row: &mut [Value]) -> Result<()> {
        if self.stages.is_empty() {
            return self.output.add(row);
        }
        self.rows.extend_from_slice(row);
        Ok(())
    }

    #[inline]
    fn is_full(&self) -> bool {
        match self.stages.is_empty() {
            true => self.output.is_done(),
            false => self.rows.len() >= self.size,
        }
    }

    async fn flush(&mut self) -> Result<()> {
        if !self.rows.is_empty() {
            let (stages, width) = (self.stages, self.width);
            join(self.reader, stages, &mut self.rows, width, self.output).await?;
            self.rows.clear();
        }
        Ok(())
    }
}

/// The rows of a table by their keys. Without keys, all rows have the same.
struct HashTable<'p> {
    keys: &'p [Expression],
    columns: &'p [usize],
    /// Only `columns` of each row, one row after the other.
    values: Vec<Value>,
    count: usize,
    /// The first and the last row with each key.
    ends: HashMap<Vec<u8>, (usize, usize)>,
    /// For each row, the next one with the same key.
    next: Vec<Option<usize>>,
    key: Vec<u8>,
    /// What all of it takes.
    kept: Kept,
}

impl<'p> HashTable<'p> {
    fn new(keys: &'p [Expression], columns: &'p [usize]) -> Self {
        Self {
            keys,
            columns,
            values: Vec::new(),
            count: 0,
            ends: HashMap::new(),
            next: Vec::new(),
            key: Vec::new(),
            kept: Kept::default(),
        }
    }

    /// Returns the first match for a row. `key` is only a buffer.
    fn first(
        &self,
        keys: &[Expression],
        row: &[Value],
        key: &mut Vec<u8>,
    ) -> Result<Option<usize>> {
        if !encode_keys(keys, row, key)? {
            return Ok(None);
        }
        Ok(self.ends.get(key).map(|(first, _)| *first))
    }

    fn next(&self, position: usize) -> Option<usize> {
        self.next[position]
    }

    fn row(&self, position: usize) -> &[Value] {
        let width = self.columns.len();
        &self.values[position * width..][..width]
    }
}

impl Target for HashTable<'_> {
    fn add(&mut self, row: &mut [Value]) -> Result<()> {
        if !encode_keys(self.keys, row, &mut self.key)? {
            return Ok(());
        }
        let values = self
            .columns
            .iter()
            .map(|column| size_of_value(&row[*column]));
        // With its place in `next`, and its key if it is the first with it.
        self.kept
            .add(values.sum::<usize>() + size_of::<Option<usize>>() + self.key.len())?;
        match self.ends.get_mut(&self.key) {
            Some((_, last)) => {
                self.next[*last] = Some(self.count);
                *last = self.count;
            }
            None => {
                let ends = (self.count, self.count);
                self.ends.insert(self.key.clone(), ends);
            }
        }
        self.next.push(None);
        self.count += 1;
        let values = self.columns.iter();
        self.values
            .extend(values.map(|column| std::mem::replace(&mut row[*column], Value::Null)));
        Ok(())
    }

    fn is_done(&self) -> bool {
        false
    }
}

/// Encodes values so that equal ones have the same bytes. Returns false if one is NULL,
/// as that is equal to nothing.
pub fn encode_keys(keys: &[Expression], row: &[Value], encoded: &mut Vec<u8>) -> Result<bool> {
    encoded.clear();
    for key in keys {
        match &*key.evaluate(row)? {
            Value::Null => return Ok(false),
            // 2.0 is equal to the integer 2. The limit is the first that is too large.
            Value::Real(value) if value.trunc() == *value && (-LIMIT..LIMIT).contains(value) => {
                encode_equal(encoded, &Value::Integer(*value as i64));
            }
            // A decimal number can be equal to it.
            Value::Real(value) => {
                let closest = Decimal::from_real(*value)
                    .filter(|closest| closest.compare_real(*value).is_eq());
                encode_equal(
                    encoded,
                    &closest.map_or(Value::Real(*value), Value::Decimal),
                );
            }
            value => encode_equal(encoded, value),
        }
    }
    Ok(true)
}

const LIMIT: f64 = 9_223_372_036_854_775_808.0;
