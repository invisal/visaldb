//! Columns of a time series, encoded to be small. See `docs/timeseries`.
//!
//! This knows nothing of tables, trees or SQL: it turns the values of one column of some
//! thousand rows into bytes, and back.
//!
//! ```text
//! kind      1 byte: whole numbers, numbers with a point, booleans or bytes
//! rows      varint
//! nulls     1 byte: 0 if no value is NULL. Else 1, and a bit for each row, set for NULL
//! values    of the rows that are not NULL: a byte for the encoding, then what it says
//! checksum  CRC-32 of everything before, 4 bytes, little-endian
//! ```
//!
//! Each kind has several encodings, and [`encode`] takes the smallest. The byte says which
//! one it is, so more can be added.
//!
//! ```text
//! booleans  0: a bit for each       1: one byte, all are the same
//! bytes     0: lengths, then the bytes of all
//!           1: one length and its bytes, all are the same
//!           2: a dictionary: how many entries, those as in 0, and for each value the
//!              number of its entry, in frames
//! ```
//!
//! Those of numbers are in `integers` and `reals`. Lengths are whole numbers, encoded as
//! `integers` does it.
//!
//! Decoding checks the checksum first. After that it still trusts nothing: damage that
//! keeps the checksum right is an error or another column, and never a panic.

mod bits;
mod integers;
mod reals;

use std::collections::HashMap;

use bits::{BitReader, BitWriter, Reader, write_varint};

use crate::{Error, Result};

const INTEGERS: u8 = 1;
const REALS: u8 = 2;
const BOOLEANS: u8 = 3;
const BYTES: u8 = 4;

const PLAIN: u8 = 0;
const CONSTANT: u8 = 1;
const DICTIONARY: u8 = 2;

/// More rows than a block ever has. Without a limit, a damaged count could ask for all
/// memory.
const MAX_ROWS: usize = 1 << 20;

/// More bytes than the texts of a block ever have. A few bytes can say "a million times
/// this long text", and without a limit a damaged column could ask for all memory.
const MAX_BYTES: usize = 64 << 20;

/// The values of one column, without those that are NULL.
#[derive(Clone, Debug)]
pub enum Values {
    Integers(Vec<i64>),
    Reals(Vec<f64>),
    Booleans(Vec<bool>),
    /// Texts, and everything else that is only kept as it is.
    Bytes(Vec<Vec<u8>>),
}

/// One column of some rows.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub values: Values,
    /// Whether each row is NULL. Empty if none is.
    pub nulls: Vec<bool>,
}

/// The values at which a new series begins, counted without those that are NULL, in
/// order. The first value is always one of them.
pub(crate) struct Starts(pub Vec<usize>);

impl Column {
    pub fn rows(&self) -> usize {
        match self.nulls.is_empty() {
            true => self.values.len(),
            false => self.nulls.len(),
        }
    }
}

impl Values {
    pub fn len(&self) -> usize {
        match self {
            Values::Integers(values) => values.len(),
            Values::Reals(values) => values.len(),
            Values::Booleans(values) => values.len(),
            Values::Bytes(values) => values.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Numbers with a point are the same if their bits are, so that what is not a number is
/// the same as itself, and 0 is not -0.
impl PartialEq for Values {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Values::Integers(a), Values::Integers(b)) => a == b,
            (Values::Reals(a), Values::Reals(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.to_bits() == b.to_bits())
            }
            (Values::Booleans(a), Values::Booleans(b)) => a == b,
            (Values::Bytes(a), Values::Bytes(b)) => a == b,
            _ => false,
        }
    }
}

/// Encodes a column. `starts` are the rows at which a new series begins, in order: numbers
/// are not compared with the one before there. Row 0 is always such a row, also if it is
/// not given.
///
/// # Panics
///
/// If `nulls` is not empty and does not fit the values.
pub fn encode(column: &Column, starts: &[usize]) -> Vec<u8> {
    let rows = column.rows();
    let present = column.nulls.iter().filter(|is_null| !**is_null).count();
    assert!(
        column.nulls.is_empty() || present == column.values.len(),
        "there must be a value for each row that is not NULL"
    );
    let mut out = Vec::new();
    out.push(match column.values {
        Values::Integers(_) => INTEGERS,
        Values::Reals(_) => REALS,
        Values::Booleans(_) => BOOLEANS,
        Values::Bytes(_) => BYTES,
    });
    write_varint(&mut out, rows as u64);
    out.push(u8::from(!column.nulls.is_empty()));
    out.extend_from_slice(&bitmap(&column.nulls));
    let starts = Starts::without_nulls(starts, &column.nulls, column.values.len());
    match &column.values {
        Values::Integers(numbers) => integers::encode(numbers, &starts, &mut out),
        Values::Reals(numbers) => reals::encode(numbers, &starts, &mut out),
        Values::Booleans(values) => encode_booleans(values, &mut out),
        Values::Bytes(values) => encode_bytes(values, &mut out),
    }
    out.extend_from_slice(&crc32fast::hash(&out).to_le_bytes());
    out
}

/// Returns the column that [`encode`] was given.
pub fn decode(bytes: &[u8]) -> Result<Column> {
    let content = bytes.len().checked_sub(4).ok_or_else(damaged)?;
    let (content, checksum) = bytes.split_at(content);
    if crc32fast::hash(content).to_le_bytes() != checksum {
        return Err(damaged());
    }
    let mut reader = Reader(content);
    let kind = reader.u8()?;
    let rows = reader.count(MAX_ROWS)?;
    let nulls = match reader.u8()? {
        0 => Vec::new(),
        1 => unbitmap(reader.take(rows.div_ceil(8))?, rows)?,
        _ => return Err(damaged()),
    };
    let count = match nulls.is_empty() {
        true => rows,
        false => nulls.iter().filter(|is_null| !**is_null).count(),
    };
    let values = match kind {
        INTEGERS => Values::Integers(integers::decode(&mut reader, count)?),
        REALS => Values::Reals(reals::decode(&mut reader, count)?),
        BOOLEANS => Values::Booleans(decode_booleans(&mut reader, count)?),
        BYTES => Values::Bytes(decode_bytes(&mut reader, count)?),
        _ => return Err(damaged()),
    };
    if !reader.is_empty() || values.len() != count {
        return Err(damaged());
    }
    Ok(Column { values, nulls })
}

impl Starts {
    /// From rows to values: a start at a row that is NULL moves to the next value.
    fn without_nulls(rows: &[usize], nulls: &[bool], values: usize) -> Self {
        let mut starts = Vec::with_capacity(rows.len() + 1);
        if values > 0 {
            starts.push(0);
        }
        // How many values are before each row.
        let mut before = Vec::new();
        if !nulls.is_empty() {
            before.reserve(nulls.len());
            let mut count = 0;
            for is_null in nulls {
                before.push(count);
                count += usize::from(!is_null);
            }
        }
        for row in rows {
            let start = match nulls.is_empty() {
                true => *row,
                false => before.get(*row).copied().unwrap_or(values),
            };
            if start < values && starts.last().is_some_and(|last| *last < start) {
                starts.push(start);
            }
        }
        Self(starts)
    }
}

fn bitmap(values: &[bool]) -> Vec<u8> {
    let mut bits = BitWriter::default();
    for value in values {
        bits.bits(u64::from(*value), 1);
    }
    bits.finish()
}

/// The bits after the last value must be 0, as [`bitmap`] writes them.
fn unbitmap(bytes: &[u8], count: usize) -> Result<Vec<bool>> {
    let mut bits = BitReader::new(bytes);
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        values.push(bits.bits(1)? == 1);
    }
    let rest = (bytes.len() * 8 - count) as u32;
    if bits.bits(rest)? != 0 {
        return Err(damaged());
    }
    Ok(values)
}

fn encode_booleans(values: &[bool], out: &mut Vec<u8>) {
    match values.first() {
        Some(first) if values.iter().all(|value| value == first) => {
            out.extend_from_slice(&[CONSTANT, u8::from(*first)]);
        }
        _ => {
            out.push(PLAIN);
            out.extend_from_slice(&bitmap(values));
        }
    }
}

fn decode_booleans(reader: &mut Reader, count: usize) -> Result<Vec<bool>> {
    match reader.u8()? {
        PLAIN => unbitmap(reader.take(count.div_ceil(8))?, count),
        CONSTANT => match reader.u8()? {
            value @ (0 | 1) => Ok(vec![value == 1; count]),
            _ => Err(damaged()),
        },
        _ => Err(damaged()),
    }
}

fn encode_bytes(values: &[Vec<u8>], out: &mut Vec<u8>) {
    let mut best = vec![PLAIN];
    write_plain(values.iter().map(Vec::as_slice), &mut best);
    let mut consider = |encoded: Vec<u8>| {
        if encoded.len() < best.len() {
            best = encoded;
        }
    };
    if let Some(first) = values.first() {
        if values.iter().all(|value| value == first) {
            let mut encoded = vec![CONSTANT];
            write_varint(&mut encoded, first.len() as u64);
            encoded.extend_from_slice(first);
            consider(encoded);
        }
        // In the order in which they first appear, so that the same values always give
        // the same bytes.
        let mut entries: Vec<&[u8]> = Vec::new();
        let mut numbers: HashMap<&[u8], u64> = HashMap::new();
        let mut codes = Vec::with_capacity(values.len());
        for value in values {
            let next = entries.len() as u64;
            let number = *numbers.entry(value.as_slice()).or_insert(next);
            if number == next {
                entries.push(value.as_slice());
            }
            codes.push(number);
        }
        let mut encoded = vec![DICTIONARY];
        write_varint(&mut encoded, entries.len() as u64);
        write_plain(entries.into_iter(), &mut encoded);
        integers::pack(&codes, &mut encoded);
        consider(encoded);
    }
    out.extend_from_slice(&best);
}

fn decode_bytes(reader: &mut Reader, count: usize) -> Result<Vec<Vec<u8>>> {
    match reader.u8()? {
        PLAIN => read_plain(reader, count),
        CONSTANT => {
            let length = reader.count(reader.0.len())?;
            let value = reader.take(length)?.to_vec();
            if length.saturating_mul(count) > MAX_BYTES {
                return Err(damaged());
            }
            Ok(vec![value; count])
        }
        DICTIONARY => {
            let entries = reader.count(count)?;
            let entries = read_plain(reader, entries)?;
            let codes = integers::unpack(reader, count)?;
            let mut left = MAX_BYTES;
            let mut values = Vec::with_capacity(count);
            for code in codes {
                let entry = usize::try_from(code)
                    .ok()
                    .and_then(|code| entries.get(code));
                let entry = entry.ok_or_else(damaged)?;
                left = left.checked_sub(entry.len()).ok_or_else(damaged)?;
                values.push(entry.clone());
            }
            Ok(values)
        }
        _ => Err(damaged()),
    }
}

/// The lengths as whole numbers, then all bytes.
fn write_plain<'v>(values: impl Iterator<Item = &'v [u8]> + Clone, out: &mut Vec<u8>) {
    let lengths: Vec<i64> = values.clone().map(|value| value.len() as i64).collect();
    let starts = Starts(Vec::from_iter((!lengths.is_empty()).then_some(0)));
    integers::encode(&lengths, &starts, out);
    for value in values {
        out.extend_from_slice(value);
    }
}

fn read_plain(reader: &mut Reader, count: usize) -> Result<Vec<Vec<u8>>> {
    let lengths = integers::decode(reader, count)?;
    let mut values = Vec::with_capacity(count);
    for length in lengths {
        let length = usize::try_from(length).map_err(|_| damaged())?;
        values.push(reader.take(length)?.to_vec());
    }
    Ok(values)
}

fn damaged() -> Error {
    Error::CorruptRow("a column of a time series is damaged")
}

#[cfg(test)]
mod tests;
