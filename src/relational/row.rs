//! How the columns of a row are stored in a B-tree value.
//!
//! ```text
//! column count | one tag per column | data of each column
//! ```
//!
//! The count and the tags are variable-length integers, which take one byte up
//! to 127. A tag gives the type and the length of the data:
//!
//! ```text
//! 0            NULL, no data
//! 1, 2         false and true, no data
//! 3 to 10      integer in 1 to 8 bytes, little-endian. Also the digits of a decimal number,
//!              whose scale is in the definition of the column, and the
//!              microseconds of a time, or the days of a date.
//! 11           real, 8 bytes, little-endian
//! 12 to 19     reserved for new types
//! 20, 22, ...  blob of (tag - 20) / 2 bytes. Also a decimal number of a column with more
//!              than 18 digits or no limit, as in `Decimal::to_stored_bytes`.
//! 21, 23, ...  text of (tag - 21) / 2 bytes
//! ```

use std::ops::Range;

use super::Value;
use crate::{Error, Result};

const NULL: u64 = 0;
const FALSE: u64 = 1;
const TRUE: u64 = 2;
/// Tag of an integer in one byte. Each additional byte adds one.
const INTEGER: u64 = 3;
const REAL: u64 = 11;
const BLOB: u64 = 20;
const TEXT: u64 = 21;

pub fn encode_row<'v>(values: impl IntoIterator<Item = &'v Value, IntoIter: Clone>) -> Vec<u8> {
    let values = values.into_iter();
    let mut row = Vec::with_capacity(64);
    write_varint(&mut row, values.clone().count() as u64);
    for value in values.clone() {
        let tag = match value {
            Value::Null => NULL,
            Value::Boolean(false) => FALSE,
            Value::Boolean(true) => TRUE,
            Value::Integer(value) => INTEGER + integer_size(*value) as u64 - 1,
            Value::Decimal(value) => match value.small_digits() {
                Some(digits) => INTEGER + integer_size(digits) as u64 - 1,
                None => BLOB + 2 * value.to_stored_bytes().1 as u64,
            },
            Value::Timestamp(value) | Value::Instant(value) => {
                INTEGER + integer_size(value.micros()) as u64 - 1
            }
            Value::Date(value) => INTEGER + integer_size(value.days()) as u64 - 1,
            Value::Real(_) => REAL,
            Value::Blob(bytes) => BLOB + 2 * bytes.len() as u64,
            Value::Uuid(value) => BLOB + 2 * value.0.len() as u64,
            Value::Text(text) => TEXT + 2 * text.len() as u64,
            Value::Json(value) => TEXT + 2 * value.as_str().len() as u64,
            Value::Jsonb(value) => TEXT + 2 * value.as_str().len() as u64,
        };
        write_varint(&mut row, tag);
    }
    for value in values {
        match value {
            Value::Null | Value::Boolean(_) => {}
            Value::Integer(value) => {
                row.extend_from_slice(&value.to_le_bytes()[..integer_size(*value)]);
            }
            Value::Decimal(value) => match value.small_digits() {
                Some(digits) => {
                    row.extend_from_slice(&digits.to_le_bytes()[..integer_size(digits)]);
                }
                None => {
                    let (bytes, size) = value.to_stored_bytes();
                    row.extend_from_slice(&bytes[..size]);
                }
            },
            Value::Timestamp(value) | Value::Instant(value) => {
                let micros = value.micros();
                row.extend_from_slice(&micros.to_le_bytes()[..integer_size(micros)]);
            }
            Value::Date(value) => {
                let days = value.days();
                row.extend_from_slice(&days.to_le_bytes()[..integer_size(days)]);
            }
            Value::Real(value) => row.extend_from_slice(&value.to_le_bytes()),
            Value::Blob(bytes) => row.extend_from_slice(bytes),
            Value::Uuid(value) => row.extend_from_slice(&value.0),
            Value::Text(text) => row.extend_from_slice(text.as_bytes()),
            Value::Json(value) => row.extend_from_slice(value.as_str().as_bytes()),
            Value::Jsonb(value) => row.extend_from_slice(value.as_str().as_bytes()),
        }
    }
    row
}

/// Decodes all columns of a row and passes them to `add` in order.
///
/// This does the same as `Row`, but in one loop that keeps everything in
/// registers. Reading a whole table spends most of its time here.
#[inline]
pub fn decode_row(mut bytes: &[u8], mut add: impl FnMut(Value)) -> Result<()> {
    let count = read_varint(&mut bytes)?;
    let mut tags = bytes;
    for _ in 0..count {
        read_varint(&mut bytes)?;
    }
    let mut data = bytes;
    for _ in 0..count {
        let tag = read_varint(&mut tags)?;
        let size = data_size(tag)?;
        if size > data.len() as u64 {
            return Err(Error::CorruptRow("row ends too early"));
        }
        let (column, rest) = data.split_at(size as usize);
        data = rest;
        add(decode_value(tag, column)?);
    }
    if !data.is_empty() {
        return Err(Error::CorruptRow("length does not match the columns"));
    }
    Ok(())
}

/// Decodes some columns of a row. `targets` has the position in `values` for each
/// column, or `None` to skip it. It can be shorter than the row.
///
/// Returns the number of columns that the row has, which can be less than asked for.
#[inline]
pub(super) fn decode_some(
    mut bytes: &[u8],
    targets: &[Option<usize>],
    values: &mut [Value],
) -> Result<usize> {
    let count = read_varint(&mut bytes)?;
    let mut tags = bytes;
    for _ in 0..count {
        read_varint(&mut bytes)?;
    }
    let mut data = bytes;
    let count = count as usize;
    for target in targets.iter().take(count) {
        let tag = read_varint(&mut tags)?;
        let size = data_size(tag)?;
        if size > data.len() as u64 {
            return Err(Error::CorruptRow("row ends too early"));
        }
        let (column, rest) = data.split_at(size as usize);
        data = rest;
        if let Some(target) = target {
            decode_into(tag, column, &mut values[*target])?;
        }
    }
    Ok(count)
}

/// Like `decode_value`, but a text uses the memory of the one from the row before, unless
/// that is much more than it needs: a result can keep the text, with all of its memory.
#[inline]
fn decode_into(tag: u64, bytes: &[u8], value: &mut Value) -> Result<()> {
    if let (TEXT.., 1, Value::Text(text)) = (tag, tag % 2, &mut *value)
        && text.capacity() <= 2 * bytes.len() + 64
    {
        text.clear();
        text.push_str(read_text(bytes)?);
        return Ok(());
    }
    *value = decode_value(tag, bytes)?;
    Ok(())
}

/// An encoded row. Only the columns that are asked for are decoded.
pub struct Row<'a> {
    data: &'a [u8],
    /// The tag of each column, and where its data is.
    columns: Vec<(u64, Range<usize>)>,
}

impl<'a> Row<'a> {
    pub fn open(mut bytes: &'a [u8]) -> Result<Self> {
        let mut columns = Vec::new();
        let mut end: usize = 0;
        for _ in 0..read_varint(&mut bytes)? {
            let tag = read_varint(&mut bytes)?;
            let start = end;
            end = usize::try_from(data_size(tag)?)
                .ok()
                .and_then(|size| start.checked_add(size))
                .ok_or(Error::CorruptRow("column is too long"))?;
            columns.push((tag, start..end));
        }
        // With this, every range in `columns` is inside `data`.
        if end != bytes.len() {
            return Err(Error::CorruptRow("length does not match the columns"));
        }
        Ok(Self {
            data: bytes,
            columns,
        })
    }

    /// Returns the number of columns in the row.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.columns.len()
    }

    /// Returns a column, or `None` if the row does not have that many, because
    /// it was written before the column was added to the table.
    pub fn get(&self, index: usize) -> Result<Option<Value>> {
        let Some((tag, range)) = self.columns.get(index) else {
            return Ok(None);
        };
        decode_value(*tag, &self.data[range.clone()]).map(Some)
    }
}

/// Decodes the data of a column, which must have the size for this tag.
#[inline]
fn decode_value(tag: u64, data: &[u8]) -> Result<Value> {
    Ok(match tag {
        NULL => Value::Null,
        FALSE => Value::Boolean(false),
        TRUE => Value::Boolean(true),
        INTEGER..REAL => Value::Integer(read_integer(data)),
        REAL => Value::Real(f64::from_le_bytes(
            data.try_into().expect("a real has 8 bytes"),
        )),
        tag if tag % 2 == BLOB % 2 => Value::Blob(data.to_vec()),
        _ => Value::Text(read_text(data)?.to_owned()),
    })
}

#[inline]
fn read_text(data: &[u8]) -> Result<&str> {
    std::str::from_utf8(data).map_err(|_| Error::CorruptRow("text is not valid UTF-8"))
}

/// Returns how many bytes of data a column with this tag has.
#[inline]
fn data_size(tag: u64) -> Result<u64> {
    match tag {
        NULL | FALSE | TRUE => Ok(0),
        INTEGER..REAL => Ok(tag - INTEGER + 1),
        REAL => Ok(8),
        BLOB.. => Ok((tag - BLOB) / 2),
        _ => Err(Error::CorruptRow("unknown column type")),
    }
}

/// Returns the smallest number of bytes that can hold `value` with its sign.
fn integer_size(value: i64) -> usize {
    // Bits that only repeat the sign are not needed, except for one of them.
    let repeated = if value < 0 {
        value.leading_ones()
    } else {
        value.leading_zeros()
    };
    (64 - repeated as usize + 1).div_ceil(8)
}

/// Reads an integer of 1 to 8 bytes.
#[inline]
fn read_integer(data: &[u8]) -> i64 {
    let size = data.len();
    let value = match (data.first_chunk::<4>(), data.last_chunk::<4>()) {
        // Two reads that can overlap, as copying a variable number of bytes is slow.
        (Some(low), Some(high)) => {
            let high = u64::from(u32::from_le_bytes(*high)) << (8 * (size - 4));
            high | u64::from(u32::from_le_bytes(*low))
        }
        _ => {
            let bytes = data.iter().rev();
            bytes.fold(0, |value, byte| value << 8 | u64::from(*byte))
        }
    };
    // Put the bytes at the top, then shift down, which repeats the sign.
    let unused = 64 - 8 * size;
    (value << unused) as i64 >> unused
}

/// Writes 7 bits per byte, lowest first. The top bit says that more follow.
fn write_varint(bytes: &mut Vec<u8>, mut value: u64) {
    while value > 0x7f {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
}

#[inline]
fn read_varint(bytes: &mut &[u8]) -> Result<u64> {
    match bytes {
        // Almost all of them are this short.
        [byte @ 0..0x80, rest @ ..] => {
            let value = u64::from(*byte);
            *bytes = rest;
            Ok(value)
        }
        _ => read_long_varint(bytes),
    }
}

fn read_long_varint(bytes: &mut &[u8]) -> Result<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        // Not `ok_or`, which makes the error for every byte, and drops it again.
        let Some((byte, rest)) = bytes.split_first() else {
            return Err(Error::CorruptRow("row ends too early"));
        };
        *bytes = rest;
        let bits = u64::from(byte & 0x7f);
        if bits << shift >> shift != bits {
            break;
        }
        value |= bits << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(Error::CorruptRow("number is too large"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::Random;

    /// Decodes in both ways, which must agree.
    fn decode(bytes: &[u8]) -> Result<Vec<Value>> {
        let with_row = Row::open(bytes).and_then(|row| {
            let columns = (0..row.len()).map(|i| Ok(row.get(i)?.expect("column exists")));
            columns.collect::<Result<Vec<_>>>()
        });
        let mut values = Vec::new();
        let at_once = decode_row(bytes, |value| values.push(value)).map(|()| values);
        match (&with_row, &at_once) {
            // Compared as text, because NaN does not equal itself.
            (Ok(a), Ok(b)) => assert_eq!(format!("{a:?}"), format!("{b:?}")),
            (a, b) => assert!(a.is_err() && b.is_err()),
        }
        with_row
    }

    fn text(length: usize) -> Value {
        Value::Text("x".repeat(length))
    }

    #[test]
    fn row_has_the_documented_layout() {
        let row = encode_row(&[
            Value::Text("Alice".into()),
            Value::Integer(30),
            Value::Boolean(true),
            Value::Null,
        ]);
        assert_eq!(row, b"\x04\x1f\x03\x02\x00Alice\x1e");
    }

    #[test]
    fn every_type_round_trips() {
        let values = vec![
            Value::Null,
            Value::Boolean(false),
            Value::Boolean(true),
            Value::Integer(-5),
            Value::Real(-0.1),
            Value::Real(f64::INFINITY),
            Value::Text(String::new()),
            Value::Text("ភាសាខ្មែរ".into()),
            text(100_000),
            Value::Blob(vec![]),
            Value::Blob(vec![0, 255, 128]),
        ];
        assert_eq!(decode(&encode_row(&values)).unwrap(), values);
        assert_eq!(decode(&encode_row(&[])).unwrap(), []);
    }

    #[test]
    fn integers_use_as_few_bytes_as_possible() {
        for size in 1..=8 {
            let max = i64::MAX >> (64 - 8 * size);
            for value in [max, -max - 1, max / 2 + 1, -max / 2 - 2] {
                let row = encode_row(&[Value::Integer(value)]);
                assert_eq!(row.len(), 2 + size, "{value}");
                assert_eq!(decode(&row).unwrap(), [Value::Integer(value)]);
            }
        }
        for value in [0, 1, -1] {
            let row = encode_row(&[Value::Integer(value)]);
            assert_eq!(row.len(), 3);
            assert_eq!(decode(&row).unwrap(), [Value::Integer(value)]);
        }
    }

    #[test]
    fn text_tag_takes_one_byte_up_to_53_bytes() {
        assert_eq!(encode_row(&[text(53)]).len(), 1 + 1 + 53);
        assert_eq!(encode_row(&[text(54)]).len(), 1 + 2 + 54);
    }

    #[test]
    fn column_added_later_is_missing() {
        let bytes = encode_row(&[Value::Integer(1)]);
        let row = Row::open(&bytes).unwrap();
        assert_eq!(row.get(0).unwrap(), Some(Value::Integer(1)));
        assert_eq!(row.get(1).unwrap(), None);
    }

    #[test]
    fn reserved_tags_are_rejected() {
        for tag in 12..20 {
            assert!(matches!(
                Row::open(&[1, tag, 0, 0, 0, 0, 0, 0, 0, 0]),
                Err(Error::CorruptRow(_))
            ));
        }
    }

    #[test]
    fn damaged_rows_never_panic() {
        let row = encode_row(&[text(60), Value::Integer(1 << 40), Value::Real(1.5)]);
        for length in 0..row.len() {
            assert!(decode(&row[..length]).is_err());
        }
        let mut random = Random(1);
        for _ in 0..100_000 {
            // Random bytes, or a row with a few bytes changed.
            let mut bytes = if random.below(2) == 0 {
                vec![0; random.below(20)]
            } else {
                row.clone()
            };
            for _ in 0..1 + random.below(20) {
                if !bytes.is_empty() {
                    let index = random.below(bytes.len().min(20));
                    bytes[index] = random.below(256) as u8;
                }
            }
            let _ = decode(&bytes);
        }
    }
}
