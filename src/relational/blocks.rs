//! The blocks of a time series: its older rows, sorted by series and time, with each column
//! stored on its own. See `docs/internals/05-timeseries.md`.
//!
//! ```text
//! [blocks ID][0][seal]                  -> what each block of the seal has, see `Seal`
//! [blocks ID][1][seal][block][column]   -> the values of one column, see `crate::series`
//! ```
//!
//! A row is with the recent rows of its table, or in one block, and never in both. Only
//! `seal` moves rows, in one transaction. A block never changes.

use std::cmp::Ordering;

use super::{
    Column, Date, Decimal, Row, Size, Table, Timestamp, Type, Uuid, Value, encode_key, encode_row,
    prefix_range, rows,
};
use crate::{
    Error, Result,
    btree::{Order, Reader, WriteTxn},
    rows_read,
    series::{self, Values},
    store::PageStore,
};

/// A seal takes this many rows, once a table has them.
pub const SEAL_ROWS: usize = 128_000;

/// How many rows a block has. The last one of a seal can have fewer. With more, a query for
/// one series decodes more rows of other series, and with fewer, reading everything is slower:
/// see `docs/internals/05-timeseries.md`. A seal says how many rows each of its blocks has,
/// so this can change, and blocks of the size before are read as they are.
pub const BLOCK_ROWS: usize = 2_000;

/// How the entry of a seal is written. Another number is from a newer version.
const FORMAT: i64 = 1;

/// The second part of a key: the entries of seals, or the columns of blocks.
const SEALS: i64 = 0;
const COLUMNS: i64 = 1;

const DAMAGED: Error = Error::CorruptRow("a block of a time series is damaged");

/// What one seal wrote: some blocks, which together have the rows that were recent then.
#[derive(Clone, Debug, PartialEq)]
pub struct Seal {
    pub number: i64,
    /// How many columns the table had, without the hidden one. Columns that were added
    /// later are not in the blocks, and have their default.
    pub columns: usize,
    pub blocks: Vec<Block>,
}

/// What is known about a block without reading it. A row that is outside of this is not in
/// the block.
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub rows: usize,
    /// The least and the greatest time.
    pub time: (Value, Value),
    /// The first and the last value of the column that says what a row belongs to, if the
    /// table has one. The rows are sorted by it.
    pub series: Option<(Value, Value)>,
}

impl Seal {
    pub fn rows(&self) -> usize {
        self.blocks.iter().map(|block| block.rows).sum()
    }

    fn encode(&self, table: &Table) -> Result<Vec<u8>> {
        let integer = |number: usize| Value::Integer(number as i64);
        let mut values = vec![Value::Integer(FORMAT), integer(self.columns)];
        for block in &self.blocks {
            values.push(integer(block.rows));
            values.extend([stored(&block.time.0)?, stored(&block.time.1)?]);
            if let Some((first, last)) = &block.series {
                values.extend([stored(first)?, stored(last)?]);
            }
        }
        debug_assert_eq!(
            series_column(table).is_some(),
            self.blocks[0].series.is_some()
        );
        Ok(encode_row(&values))
    }

    fn decode(number: i64, bytes: &[u8], table: &Table) -> Result<Self> {
        let row = Row::open(bytes)?;
        let get = |position: usize| row.get(position)?.ok_or(DAMAGED);
        let count = |position: usize| match get(position)? {
            Value::Integer(count) => usize::try_from(count).map_err(|_| DAMAGED),
            _ => Err(DAMAGED),
        };
        if get(0)? != Value::Integer(FORMAT) {
            return Err(Error::NewerDefinition(table.name.clone()));
        }
        let columns = count(1)?;
        let time = &table.columns[time_column(table)?];
        let series = series_column(table).map(|column| &table.columns[column]);
        let width = 3 + 2 * usize::from(series.is_some());
        if columns == 0 || columns >= table.columns.len() || (row.len() - 2) % width != 0 {
            return Err(DAMAGED);
        }
        let mut blocks = Vec::with_capacity((row.len() - 2) / width);
        for at in (2..row.len()).step_by(width) {
            let value = |column: &Column, position: usize| read(column, get(position)?);
            blocks.push(Block {
                rows: count(at)?,
                time: (value(time, at + 1)?, value(time, at + 2)?),
                series: match series {
                    Some(series) => Some((value(series, at + 3)?, value(series, at + 4)?)),
                    None => None,
                },
            });
        }
        Ok(Self {
            number,
            columns,
            blocks,
        })
    }
}

fn blocks_id(table: &Table) -> Result<u32> {
    let series = table.series.as_ref();
    Ok(series.ok_or(Error::CorruptRow("not a time series"))?.blocks)
}

fn time_column(table: &Table) -> Result<usize> {
    let series = table.series.as_ref();
    Ok(series.ok_or(Error::CorruptRow("not a time series"))?.time)
}

/// Returns the column that says what a row belongs to. There is one at most.
fn series_column(table: &Table) -> Option<usize> {
    table.series.as_ref()?.columns.first().copied()
}

fn seals_prefix(blocks: u32) -> Vec<u8> {
    encode_key(blocks, &[Value::Integer(SEALS)])
}

fn seal_key(blocks: u32, seal: i64) -> Vec<u8> {
    encode_key(blocks, &[Value::Integer(SEALS), Value::Integer(seal)])
}

fn column_key(blocks: u32, seal: i64, block: usize, column: usize) -> Vec<u8> {
    let integer = |number: usize| Value::Integer(number as i64);
    let parts = [
        Value::Integer(COLUMNS),
        Value::Integer(seal),
        integer(block),
        integer(column),
    ];
    encode_key(blocks, &parts)
}

/// Returns the number of a seal from the key of its entry.
fn seal_number(key: &[u8]) -> Result<i64> {
    match &super::decode_key(key)?.1[..] {
        [Value::Integer(SEALS), Value::Integer(number)] => Ok(*number),
        _ => Err(DAMAGED),
    }
}

/// Returns all seals of a time series, oldest first. This reads no block.
pub async fn seals(reader: &impl Reader, table: &Table) -> Result<Vec<Seal>> {
    let range = prefix_range(seals_prefix(blocks_id(table)?));
    let mut cursor = reader.scan(range, Order::Ascending).await?;
    let mut seals = Vec::new();
    while let Some(entry) = cursor.next().await? {
        let number = seal_number(entry.key())?;
        seals.push(Seal::decode(number, &entry.value().await?, table)?);
    }
    Ok(seals)
}

/// Returns about how many rows are in blocks, without reading the entries of the seals.
pub async fn estimate(reader: &impl Reader, table: &Table) -> Result<u64> {
    let range = prefix_range(seals_prefix(blocks_id(table)?));
    Ok(reader.estimate(&range).await? * SEAL_ROWS as u64)
}

/// Returns whether the table has rows in blocks.
pub async fn has_rows(reader: &impl Reader, table: &Table) -> Result<bool> {
    let range = prefix_range(seals_prefix(blocks_id(table)?));
    let mut cursor = reader.scan(range, Order::Ascending).await?;
    Ok(cursor.next().await?.is_some())
}

/// The columns of one block that were asked for.
pub struct BlockRows<'t> {
    table: &'t Table,
    /// One for each column of the table. `None` if it was not asked for, or came later.
    columns: Vec<Option<series::Column>>,
    /// For each of them, where the value of the next row is, as those that are NULL have
    /// none.
    next: Vec<usize>,
    row: usize,
    rows: usize,
}

/// Reads those columns of a block for which `needed` is true. It has one element for each
/// column of the table.
pub async fn read_block<'t>(
    reader: &impl Reader,
    table: &'t Table,
    seal: &Seal,
    block: usize,
    needed: &[bool],
) -> Result<BlockRows<'t>> {
    let blocks = blocks_id(table)?;
    let rows = seal.blocks.get(block).ok_or(DAMAGED)?.rows;
    let mut columns = Vec::with_capacity(table.columns.len());
    for (position, definition) in table.columns.iter().enumerate() {
        if position >= seal.columns || !needed.get(position).copied().unwrap_or(false) {
            columns.push(None);
            continue;
        }
        let key = column_key(blocks, seal.number, block, position);
        let column = reader.read(&key, series::decode).await?.ok_or(DAMAGED)?;
        if column.rows() != rows || !fits(definition, &column.values) {
            return Err(DAMAGED);
        }
        columns.push(Some(column));
    }
    rows_read::add(rows as u64);
    Ok(BlockRows {
        table,
        next: vec![0; columns.len()],
        columns,
        row: 0,
        rows,
    })
}

impl BlockRows<'_> {
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Returns a column as it was read, for all rows of the block. `None` if it was not asked
    /// for, or the block is from before the column was added.
    pub fn column(&self, column: usize) -> Option<&series::Column> {
        self.columns.get(column)?.as_ref()
    }

    /// Returns a value of a column that was read as a row has it, by its position among those
    /// that are not NULL.
    pub fn value(&self, column: usize, at: usize) -> Option<Value> {
        let values = &self.column(column)?.values;
        let has = match values {
            Values::Booleans(values) => at < values.len(),
            Values::Reals(values) => at < values.len(),
            Values::Integers(values) => at < values.len(),
            Values::Bytes(values) => at < values.len(),
        };
        has.then(|| value_at(&self.table.columns[column], values, at))
    }

    /// Returns the value that the next row has in a column, if the column was read and there
    /// is a next row. NULL is a value.
    pub fn peek(&self, column: usize) -> Option<Value> {
        let values = self.columns.get(column)?.as_ref()?;
        if self.row >= self.rows {
            return None;
        }
        if values.nulls.get(self.row).copied().unwrap_or(false) {
            return Some(Value::Null);
        }
        let definition = &self.table.columns[column];
        Some(value_at(definition, &values.values, self.next[column]))
    }

    /// Goes past the next row without reading it.
    pub fn skip(&mut self) {
        if self.row >= self.rows {
            return;
        }
        for (position, values) in self.columns.iter().enumerate() {
            if let Some(values) = values {
                let is_null = values.nulls.get(self.row).copied().unwrap_or(false);
                self.next[position] += usize::from(!is_null);
            }
        }
        self.row += 1;
    }

    /// Puts the next row into `row`, which has one value for each column of the table. Only
    /// the columns for which `wanted` is true are set, and those that the block does not have
    /// get their default. Returns false after the last row.
    pub fn next(&mut self, wanted: &[bool], row: &mut [Value]) -> bool {
        if self.row >= self.rows {
            return false;
        }
        for (position, column) in self.table.columns.iter().enumerate() {
            let Some(values) = &self.columns[position] else {
                if wanted.get(position).copied().unwrap_or(false) {
                    row[position] = column.default.constant();
                }
                continue;
            };
            let is_null = values.nulls.get(self.row).copied().unwrap_or(false);
            let at = self.next[position];
            self.next[position] += usize::from(!is_null);
            if wanted.get(position).copied().unwrap_or(false) {
                row[position] = match is_null {
                    true => Value::Null,
                    false => value_at(column, &values.values, at),
                };
            }
        }
        self.row += 1;
        true
    }
}

/// Returns whether these are values as a column of this type has them in a block.
fn fits(column: &Column, values: &Values) -> bool {
    match (column.column_type, values) {
        (Type::Boolean, Values::Booleans(_)) | (Type::Real, Values::Reals(_)) => true,
        (Type::Text, Values::Bytes(_)) => true,
        (Type::Uuid, Values::Bytes(values)) => values.iter().all(|value| value.len() == 16),
        (
            Type::Integer | Type::Int32 | Type::Int16 | Type::Date | Type::Instant | Type::Decimal,
            Values::Integers(_),
        ) => true,
        _ => false,
    }
}

/// Returns a value of a block as the column has it in a row. `fits` was true for these.
fn value_at(column: &Column, values: &Values, at: usize) -> Value {
    match values {
        Values::Booleans(values) => Value::Boolean(values[at]),
        Values::Reals(values) => Value::Real(values[at]),
        Values::Integers(values) => from_integer(column, values[at]),
        Values::Bytes(values) => match column.column_type {
            Type::Uuid => Value::Uuid(Uuid(values[at][..].try_into().unwrap_or_default())),
            _ => Value::Text(String::from_utf8_lossy(&values[at]).into_owned()),
        },
    }
}

/// Returns the value that a number of a block is in a row of this column.
pub fn from_integer(column: &Column, number: i64) -> Value {
    match (column.column_type, column.size) {
        (Type::Decimal, Size::Digits { scale, .. }) => Value::Decimal(Decimal::new(number, scale)),
        (Type::Instant, _) => Value::Instant(Timestamp::stored(number)),
        (Type::Date, _) => Value::Date(Date::stored(number)),
        _ => Value::Integer(number),
    }
}

/// Returns a value as it is in the entry of a seal: an integer, a text or bytes.
fn stored(value: &Value) -> Result<Value> {
    Ok(match value {
        Value::Integer(_) | Value::Text(_) => value.clone(),
        Value::Instant(time) => Value::Integer(time.micros()),
        Value::Uuid(uuid) => Value::Blob(uuid.0.to_vec()),
        _ => return Err(DAMAGED),
    })
}

/// The opposite of `stored`.
fn read(column: &Column, value: Value) -> Result<Value> {
    Ok(match (column.column_type, value) {
        (Type::Integer | Type::Int32 | Type::Int16, Value::Integer(number)) => {
            Value::Integer(number)
        }
        (Type::Instant, Value::Integer(micros)) => Value::Instant(Timestamp::stored(micros)),
        (Type::Text, Value::Text(text)) => Value::Text(text),
        (Type::Uuid, Value::Blob(bytes)) => {
            Value::Uuid(Uuid(bytes.try_into().map_err(|_| DAMAGED)?))
        }
        _ => return Err(DAMAGED),
    })
}

/// Collects the values of one column for a block.
struct Builder {
    values: Values,
    nulls: Vec<bool>,
    has_null: bool,
}

impl Builder {
    fn new(column: &Column, rows: usize) -> Result<Self> {
        let values = match column.column_type {
            Type::Boolean => Values::Booleans(Vec::with_capacity(rows)),
            Type::Real => Values::Reals(Vec::with_capacity(rows)),
            Type::Text | Type::Uuid => Values::Bytes(Vec::with_capacity(rows)),
            Type::Integer | Type::Int32 | Type::Int16 | Type::Date | Type::Instant => {
                Values::Integers(Vec::with_capacity(rows))
            }
            Type::Decimal if matches!(column.size, Size::Digits { .. }) => {
                Values::Integers(Vec::with_capacity(rows))
            }
            _ => return Err(CANNOT_SEAL),
        };
        Ok(Self {
            values,
            nulls: Vec::with_capacity(rows),
            has_null: false,
        })
    }

    fn add(&mut self, column: &Column, value: &Value) -> Result<()> {
        self.nulls.push(*value == Value::Null);
        match (&mut self.values, value) {
            (_, Value::Null) => self.has_null = true,
            (Values::Booleans(values), Value::Boolean(value)) => values.push(*value),
            (Values::Reals(values), Value::Real(value)) => values.push(*value),
            (Values::Bytes(values), Value::Text(text)) => values.push(text.as_bytes().to_vec()),
            (Values::Bytes(values), Value::Uuid(uuid)) => values.push(uuid.0.to_vec()),
            (Values::Integers(values), Value::Integer(number)) => values.push(*number),
            (Values::Integers(values), Value::Instant(time)) => values.push(time.micros()),
            (Values::Integers(values), Value::Date(date)) => values.push(date.days()),
            (Values::Integers(values), Value::Decimal(number)) => {
                let is_as_stored =
                    matches!(column.size, Size::Digits { scale, .. } if scale == number.scale());
                let digits = i64::try_from(number.digits()).ok().filter(|_| is_as_stored);
                values.push(digits.ok_or(CANNOT_SEAL)?);
            }
            _ => return Err(CANNOT_SEAL),
        }
        Ok(())
    }

    fn finish(self) -> series::Column {
        series::Column {
            values: self.values,
            nulls: match self.has_null {
                true => self.nulls,
                false => Vec::new(),
            },
        }
    }
}

/// A row has a value that a block cannot keep. The table should have refused it.
const CANNOT_SEAL: Error = Error::CorruptRow("a row of a time series cannot be put into a block");

/// Compares two values of the column that says what a row belongs to. They are never NULL.
fn compare(a: &Value, b: &Value) -> Ordering {
    a.compare(b).unwrap_or(Ordering::Equal)
}

/// Moves the oldest recent rows of a time series into blocks: up to `seal_rows` of them, in
/// blocks of `block_rows`. Returns how many rows it moved.
///
/// What a query returns is the same before and after. The transaction must do nothing else,
/// and if it fails, it must not be committed.
pub async fn seal<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    seal_rows: usize,
    block_rows: usize,
) -> Result<usize> {
    let blocks_id = blocks_id(table)?;
    let (time, series) = (time_column(table)?, series_column(table));
    let visible = table.visible_columns().len();

    // The rows are read here, in the transaction that deletes them. Read before, others
    // could have been sealed since, and their numbers given to new rows. And only up to a
    // last one: rows that come meanwhile are after it, and are no conflict.
    let mut keys = Vec::new();
    let mut found = Vec::new();
    let mut cursor = txn.scan(prefix_range(encode_key(table.id, &[]))).await?;
    while keys.len() < seal_rows
        && let Some(entry) = cursor.next().await?
    {
        found.push(rows::decode(table, entry.key(), &entry.value().await?)?);
        keys.push(entry.key().to_vec());
    }
    drop(cursor);
    if found.is_empty() {
        return Ok(0);
    }

    // By series and time. Rows that are the same in both stay in the order of arrival.
    let micros = |row: &[Value]| match &row[time] {
        Value::Instant(time) => Ok(time.micros()),
        _ => Err(CANNOT_SEAL),
    };
    let times = found.iter().map(|row| micros(row));
    let times = times.collect::<Result<Vec<_>>>()?;
    let mut order: Vec<usize> = (0..found.len()).collect();
    order.sort_by(|a, b| {
        let by_series = series.map_or(Ordering::Equal, |series| {
            compare(&found[*a][series], &found[*b][series])
        });
        by_series.then(times[*a].cmp(&times[*b])).then(a.cmp(b))
    });

    let number = next_seal(txn, blocks_id).await?;
    let mut seal = Seal {
        number,
        columns: visible,
        blocks: Vec::new(),
    };
    let mut written = Vec::new();
    for (block, order) in order.chunks(block_rows.max(1)).enumerate() {
        let is_start = |at: usize| {
            let Some(series) = series else {
                return at == 0;
            };
            at == 0 || compare(&found[order[at]][series], &found[order[at - 1]][series]).is_ne()
        };
        let starts: Vec<usize> = (0..order.len()).filter(|at| is_start(*at)).collect();
        for column in 0..visible {
            let definition = &table.columns[column];
            let mut builder = Builder::new(definition, order.len())?;
            for row in order {
                builder.add(definition, &found[*row][column])?;
            }
            let values = builder.finish();
            // Of values that are NULL there is nothing to compare, so they do not count.
            let starts = match values.nulls.is_empty() {
                true => starts.clone(),
                false => present_starts(&starts, &values.nulls),
            };
            let bytes = series::encode(&values, &starts);
            let key = column_key(blocks_id, number, block, column);
            written.push((key, bytes));
        }
        let least = order
            .iter()
            .map(|row| times[*row])
            .min()
            .unwrap_or_default();
        let greatest = order
            .iter()
            .map(|row| times[*row])
            .max()
            .unwrap_or_default();
        let (first, last) = (order[0], order[order.len() - 1]);
        seal.blocks.push(Block {
            rows: order.len(),
            time: (
                Value::Instant(Timestamp::stored(least)),
                Value::Instant(Timestamp::stored(greatest)),
            ),
            series: series
                .map(|series| (found[first][series].clone(), found[last][series].clone())),
        });
    }

    // The seal deletes the only other copy of these rows. So it reads what it wrote as a
    // query will, and compares every value.
    for (key, bytes) in &written {
        txn.put(key, bytes).await?;
    }
    txn.put(&seal_key(blocks_id, number), &seal.encode(table)?)
        .await?;
    let again = Seal::decode(number, &seal.encode(table)?, table)?;
    if again != seal {
        return Err(NOT_THE_SAME);
    }
    let all = vec![true; table.columns.len()];
    let mut row = vec![Value::Null; table.columns.len()];
    let mut position = 0;
    for block in 0..seal.blocks.len() {
        let mut rows = read_block(&*txn, table, &seal, block, &all).await?;
        while rows.next(&all, &mut row) {
            let original = &found[*order.get(position).ok_or(NOT_THE_SAME)?];
            if encode_row(&row[..visible]) != encode_row(&original[..visible]) {
                return Err(NOT_THE_SAME);
            }
            position += 1;
        }
    }
    if position != found.len() {
        return Err(NOT_THE_SAME);
    }

    // Each key that was read, and no range: a row can still come with a number in between,
    // from a transaction that took the number early. It was not read, so it must stay.
    for key in &keys {
        if !txn.delete_scanned(key).await? {
            return Err(NOT_THE_SAME);
        }
    }
    Ok(found.len())
}

/// What the seal wrote is not what it read. Nothing is lost, as the seal is not committed.
const NOT_THE_SAME: Error =
    Error::CorruptRow("a seal of a time series did not get back the rows that it wrote");

/// Returns where the series begin when rows that are NULL are not counted.
fn present_starts(starts: &[usize], nulls: &[bool]) -> Vec<usize> {
    let mut before = Vec::with_capacity(nulls.len() + 1);
    let mut count = 0;
    for is_null in nulls {
        before.push(count);
        count += usize::from(!is_null);
    }
    before.push(count);
    let mut present: Vec<usize> = starts.iter().map(|start| before[*start]).collect();
    present.dedup();
    present.retain(|start| *start < count);
    present
}

/// The most seals that one transaction deletes. A seal is up to 256 keys, and a transaction
/// that writes too many keys is a conflict for every other one.
pub const MAX_SEALS_DELETED: usize = 32;

/// Deletes seals of which every row is from before `cutoff`, and returns how many. Call it
/// again if that is `MAX_SEALS_DELETED`.
///
/// A seal is deleted whole, or not at all. Rows that are too old in a seal that stays are
/// left out by who reads them.
pub async fn delete_old<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    cutoff: Timestamp,
) -> Result<usize> {
    let blocks_id = blocks_id(table)?;
    let is_old = |block: &Block| matches!(&block.time.1, Value::Instant(time) if *time < cutoff);
    let mut deleted = 0;
    for seal in seals(&*txn, table).await? {
        if deleted == MAX_SEALS_DELETED {
            break;
        }
        if !seal.blocks.iter().all(is_old) {
            continue;
        }
        for block in 0..seal.blocks.len() {
            for column in 0..seal.columns {
                txn.delete(&column_key(blocks_id, seal.number, block, column))
                    .await?;
            }
        }
        txn.delete(&seal_key(blocks_id, seal.number)).await?;
        deleted += 1;
    }
    Ok(deleted)
}

/// Returns the number for a new seal. This reads the last one, so that of two seals at the
/// same time, one gets a conflict.
async fn next_seal<S: PageStore>(txn: &WriteTxn<'_, S>, blocks: u32) -> Result<i64> {
    let range = prefix_range(seals_prefix(blocks));
    let mut cursor = txn.scan_back(range).await?;
    let last = match cursor.next().await? {
        Some(entry) => seal_number(entry.key())?,
        None => 0,
    };
    last.checked_add(1).ok_or(DAMAGED)
}

/// Adds what is wrong with the blocks of a time series: an entry that belongs to no seal, a
/// column that is missing, or one that cannot be read.
pub async fn check(reader: &impl Reader, table: &Table, problems: &mut Vec<String>) -> Result<()> {
    let name = &table.name;
    let blocks = blocks_id(table)?;
    let seals = seals(reader, table).await?;
    let all = vec![true; table.columns.len()];
    for seal in &seals {
        for block in 0..seal.blocks.len() {
            if let Err(error) = read_block(reader, table, seal, block, &all).await {
                let number = seal.number;
                problems.push(format!(
                    "table {name:?}: block {block} of seal {number}: {error}"
                ));
            }
        }
    }
    let range = prefix_range(encode_key(blocks, &[]));
    let mut cursor = reader.scan(range, Order::Ascending).await?;
    let mut columns = 0;
    while let Some(entry) = cursor.next().await? {
        let belongs = match &super::decode_key(entry.key())?.1[..] {
            [Value::Integer(SEALS), Value::Integer(_)] => true,
            [
                Value::Integer(COLUMNS),
                Value::Integer(number),
                Value::Integer(block),
                Value::Integer(column),
            ] => {
                columns += 1;
                let seal = seals.iter().find(|seal| seal.number == *number);
                seal.is_some_and(|seal| {
                    (*block as usize) < seal.blocks.len() && (*column as usize) < seal.columns
                })
            }
            _ => false,
        };
        if !belongs {
            problems.push(format!(
                "table {name:?}: its blocks have a key that belongs to no seal"
            ));
        }
    }
    let expected: usize = seals
        .iter()
        .map(|seal| seal.blocks.len() * seal.columns)
        .sum();
    if columns != expected {
        problems.push(format!(
            "table {name:?}: its blocks have {columns} columns, and its seals say {expected}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::present_starts;

    /// The encoder begins its differences again where a series begins. It gets only the
    /// values that are not NULL, so the places are counted without the others. A mistake here
    /// changes no value, only the size.
    #[test]
    fn series_begin_where_their_first_value_is() {
        let (yes, no) = (true, false);
        // Rows 0 to 2 are one series, 3 to 5 the next.
        assert_eq!(present_starts(&[0, 3], &[no, no, no, no, no, no]), [0, 3]);
        assert_eq!(present_starts(&[0, 3], &[yes, no, no, no, no, no]), [0, 2]);
        assert_eq!(present_starts(&[0, 3], &[no, no, no, yes, yes, no]), [0, 3]);
        // A series with no value begins nowhere, and none begins after the last value.
        assert_eq!(present_starts(&[0, 3], &[yes, yes, yes, no, no, no]), [0]);
        assert_eq!(present_starts(&[0, 3], &[no, no, no, yes, yes, yes]), [0]);
        assert_eq!(present_starts(&[0, 3], &[yes; 6]), [0usize; 0]);
    }
}
