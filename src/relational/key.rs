//! How values are stored in a B-tree key, so that comparing the bytes of two
//! keys gives the same order as comparing their values.
//!
//! ```text
//! table or index ID, 4 bytes, big-endian | values
//!
//! NULL     0
//! Boolean  1 | 0 or 1
//! Integer  2 | 8 bytes, big-endian, with the sign bit flipped
//! Real     3 | 8 bytes, big-endian, with bits flipped as in `encode_real`
//! Text     4 | bytes, with 00 written as 00 FF | 00 00
//! Blob     5 | like text
//! Time     6 | microseconds since 1970, like an integer
//! Date     7 | days since 1970, like an integer
//! Instant  8 | like a time
//! UUID     9 | 16 bytes
//! Number  10 | 16 bytes, as in `Decimal::to_sorted_bytes`
//! Decimal  32 + scale | its digits, like an integer
//! ```
//!
//! All decimal numbers of a DECIMAL column have the same scale, so their digits are enough to
//! sort them. If the column has more digits or no limit, they are of the other kind, called
//! a number above. That one has no zeros at the end of a number.
//!
//! All bytes of a value in a descending column of an index are flipped. This reverses the
//! order, and also the type is another one then, so that keys can be read without knowing
//! the index.
//!
//! No encoded value is the start of another one. So the keys that start with
//! the encoding of some values are exactly those whose first values are equal.

use std::ops::Bound;

use super::{Date, Decimal, MAX_SMALL_DIGITS, Timestamp, Uuid, Value};
use crate::{
    Error, Result,
    btree::{KeyRange, Order},
};

const NULL: u8 = 0;
const BOOLEAN: u8 = 1;
const INTEGER: u8 = 2;
const REAL: u8 = 3;
const TEXT: u8 = 4;
const BLOB: u8 = 5;
const TIMESTAMP: u8 = 6;
const DATE: u8 = 7;
const INSTANT: u8 = 8;
const UUID: u8 = 9;
const FREE_DECIMAL: u8 = 10;
/// With scale 0. Those with other scales come after it.
const DECIMAL: u8 = 32;
const LAST_DECIMAL: u8 = DECIMAL + MAX_SMALL_DIGITS;

const FLIPPED_NULL: u8 = !NULL;
const FLIPPED_INTEGER: u8 = !INTEGER;
const FLIPPED_REAL: u8 = !REAL;
const FLIPPED_BOOLEAN: u8 = !BOOLEAN;
const FLIPPED_TEXT: u8 = !TEXT;
const FLIPPED_BLOB: u8 = !BLOB;
const FLIPPED_TIMESTAMP: u8 = !TIMESTAMP;
const FLIPPED_DATE: u8 = !DATE;
const FLIPPED_INSTANT: u8 = !INSTANT;
const FLIPPED_UUID: u8 = !UUID;
const FLIPPED_FREE_DECIMAL: u8 = !FREE_DECIMAL;
const FLIPPED_DECIMAL: u8 = !DECIMAL;
const FLIPPED_LAST_DECIMAL: u8 = !LAST_DECIMAL;

const SIGN: u64 = 1 << 63;

pub fn encode_key<'v>(id: u32, values: impl IntoIterator<Item = &'v Value>) -> Vec<u8> {
    let mut key = Vec::with_capacity(32);
    key.extend_from_slice(&id.to_be_bytes());
    for value in values {
        encode_value(&mut key, value);
    }
    key
}

/// Encodes a value so that it has the same bytes as those that are equal to it, if these are
/// all decimal numbers, all times, or all have one other type. A decimal number also has the bytes of
/// the integer that it is equal to, and a date those of the time at which it starts. The bytes
/// do not have the right order.
pub(crate) fn encode_equal(encoded: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Decimal(value) => {
            let value = value.shortest();
            encode_value(
                encoded,
                &match value.small_digits() {
                    Some(digits) if value.scale() == 0 => Value::Integer(digits),
                    _ => Value::Decimal(value),
                },
            );
        }
        Value::Date(date) => encode_value(encoded, &Value::Timestamp(date.start())),
        Value::Instant(time) => encode_value(encoded, &Value::Timestamp(*time)),
        value => encode_value(encoded, value),
    }
}

/// Adds a value to the end of a key.
pub(super) fn encode_value(key: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => key.push(NULL),
        Value::Boolean(value) => key.extend_from_slice(&[BOOLEAN, u8::from(*value)]),
        Value::Integer(value) => {
            key.push(INTEGER);
            key.extend_from_slice(&(*value as u64 ^ SIGN).to_be_bytes());
        }
        Value::Real(value) => {
            key.push(REAL);
            key.extend_from_slice(&encode_real(*value).to_be_bytes());
        }
        Value::Decimal(value) => match value.small_digits() {
            Some(digits) => {
                key.push(DECIMAL + value.scale());
                key.extend_from_slice(&(digits as u64 ^ SIGN).to_be_bytes());
            }
            None => {
                key.push(FREE_DECIMAL);
                key.extend_from_slice(&value.to_sorted_bytes());
            }
        },
        Value::Timestamp(value) => {
            key.push(TIMESTAMP);
            key.extend_from_slice(&(value.micros() as u64 ^ SIGN).to_be_bytes());
        }
        Value::Instant(value) => {
            key.push(INSTANT);
            key.extend_from_slice(&(value.micros() as u64 ^ SIGN).to_be_bytes());
        }
        Value::Date(value) => {
            key.push(DATE);
            key.extend_from_slice(&(value.days() as u64 ^ SIGN).to_be_bytes());
        }
        Value::Uuid(value) => {
            key.push(UUID);
            key.extend_from_slice(&value.0);
        }
        // Tables have no keys with these, but they need some bytes that are always the same.
        Value::Json(value) => encode_value(key, &Value::Text(value.as_str().to_owned())),
        Value::Jsonb(value) => encode_value(key, &Value::Text(value.as_str().to_owned())),
        Value::Text(text) => {
            key.push(TEXT);
            encode_bytes(key, text.as_bytes());
        }
        Value::Blob(bytes) => {
            key.push(BLOB);
            encode_bytes(key, bytes);
        }
    }
}

/// Like `encode_value`, for a column that has this order in an index.
pub(super) fn encode_ordered(key: &mut Vec<u8>, value: &Value, order: Order) {
    let start = key.len();
    encode_value(key, value);
    if order == Order::Descending {
        key[start..].iter_mut().for_each(|byte| *byte = !*byte);
    }
}

/// Returns the table or index ID and the values.
pub fn decode_key(key: &[u8]) -> Result<(u32, Vec<Value>)> {
    let (id, mut rest) = split_key(key)?;
    let mut values = Vec::new();
    while !rest.is_empty() {
        values.push(decode_value(&mut rest)?);
    }
    Ok((id, values))
}

/// Returns the table or index ID and the encoded values.
pub(super) fn split_key(mut key: &[u8]) -> Result<(u32, &[u8])> {
    let id = u32::from_be_bytes(take(&mut key)?);
    Ok((id, key))
}

/// Decodes the first of some encoded values, and removes it from them.
pub(super) fn decode_value(values: &mut &[u8]) -> Result<Value> {
    let [kind] = take(values)?;
    Ok(match kind {
        NULL => Value::Null,
        BOOLEAN => match take(values)? {
            [0] => Value::Boolean(false),
            [1] => Value::Boolean(true),
            _ => return Err(Error::CorruptKey("boolean is not 0 or 1")),
        },
        INTEGER => Value::Integer((u64::from_be_bytes(take(values)?) ^ SIGN) as i64),
        REAL => Value::Real(decode_real(u64::from_be_bytes(take(values)?))),
        TEXT => {
            let text = String::from_utf8(decode_bytes(values)?)
                .map_err(|_| Error::CorruptKey("text is not valid UTF-8"))?;
            Value::Text(text)
        }
        BLOB => Value::Blob(decode_bytes(values)?),
        TIMESTAMP => {
            let micros = u64::from_be_bytes(take(values)?) ^ SIGN;
            Value::Timestamp(Timestamp::stored(micros as i64))
        }
        FLIPPED_TIMESTAMP => {
            let micros = !u64::from_be_bytes(take(values)?) ^ SIGN;
            Value::Timestamp(Timestamp::stored(micros as i64))
        }
        INSTANT => {
            let micros = u64::from_be_bytes(take(values)?) ^ SIGN;
            Value::Instant(Timestamp::stored(micros as i64))
        }
        FLIPPED_INSTANT => {
            let micros = !u64::from_be_bytes(take(values)?) ^ SIGN;
            Value::Instant(Timestamp::stored(micros as i64))
        }
        UUID => Value::Uuid(Uuid(take(values)?)),
        FLIPPED_UUID => Value::Uuid(Uuid(take(values)?.map(|byte: u8| !byte))),
        FREE_DECIMAL => free_decimal(take(values)?)?,
        FLIPPED_FREE_DECIMAL => free_decimal(take(values)?.map(|byte: u8| !byte))?,
        DATE => {
            let days = u64::from_be_bytes(take(values)?) ^ SIGN;
            Value::Date(Date::stored(days as i64))
        }
        FLIPPED_DATE => {
            let days = !u64::from_be_bytes(take(values)?) ^ SIGN;
            Value::Date(Date::stored(days as i64))
        }
        DECIMAL..=LAST_DECIMAL => {
            let digits = u64::from_be_bytes(take(values)?) ^ SIGN;
            Value::Decimal(Decimal::new(digits as i64, kind - DECIMAL))
        }
        FLIPPED_LAST_DECIMAL..=FLIPPED_DECIMAL => {
            let digits = !u64::from_be_bytes(take(values)?) ^ SIGN;
            Value::Decimal(Decimal::new(digits as i64, !kind - DECIMAL))
        }
        FLIPPED_NULL => Value::Null,
        FLIPPED_INTEGER => Value::Integer((!u64::from_be_bytes(take(values)?) ^ SIGN) as i64),
        FLIPPED_REAL => Value::Real(decode_real(!u64::from_be_bytes(take(values)?))),
        FLIPPED_BOOLEAN | FLIPPED_TEXT | FLIPPED_BLOB => {
            let all = *values;
            skip_rest(kind, values)?;
            let mut value = vec![!kind];
            let bytes = &all[..all.len() - values.len()];
            value.extend(bytes.iter().map(|byte| !byte));
            decode_value(&mut &value[..])?
        }
        _ => return Err(Error::CorruptKey("unknown value type")),
    })
}

fn free_decimal(bytes: [u8; 16]) -> Result<Value> {
    let value = Decimal::from_sorted_bytes(bytes).map(Value::Decimal);
    value.ok_or(Error::CorruptKey("invalid number"))
}

/// Removes the first of some encoded values without decoding it.
pub(super) fn skip_value(values: &mut &[u8]) -> Result<()> {
    let [kind] = take(values)?;
    skip_rest(kind, values)
}

/// Removes what comes after the first byte of a value.
fn skip_rest(kind: u8, values: &mut &[u8]) -> Result<()> {
    match kind {
        NULL | FLIPPED_NULL => {}
        BOOLEAN | FLIPPED_BOOLEAN => {
            take::<1>(values)?;
        }
        INTEGER
        | REAL
        | TIMESTAMP
        | FLIPPED_TIMESTAMP
        | DATE
        | FLIPPED_DATE
        | INSTANT
        | FLIPPED_INSTANT
        | DECIMAL..=LAST_DECIMAL
        | FLIPPED_INTEGER
        | FLIPPED_REAL
        | FLIPPED_LAST_DECIMAL..=FLIPPED_DECIMAL => {
            take::<8>(values)?;
        }
        UUID | FLIPPED_UUID | FREE_DECIMAL | FLIPPED_FREE_DECIMAL => {
            take::<16>(values)?;
        }
        TEXT | BLOB => skip_bytes(values, 0)?,
        FLIPPED_TEXT | FLIPPED_BLOB => skip_bytes(values, !0)?,
        _ => return Err(Error::CorruptKey("unknown value type")),
    }
    Ok(())
}

/// Removes everything up to two bytes that are `zero`.
fn skip_bytes(values: &mut &[u8], zero: u8) -> Result<()> {
    loop {
        let found = values.iter().position(|byte| *byte == zero);
        *values = &values[found.unwrap_or(values.len())..];
        if take(values)? == [zero, zero] {
            return Ok(());
        }
    }
}

/// Returns the range of all keys that start with `prefix`. With a key from
/// `encode_key`, these are all the keys whose first values are the same.
pub fn prefix_range(prefix: Vec<u8>) -> KeyRange {
    // The end is the next key of at most this length: 01 02 FF gives 01 03.
    let mut end = prefix.clone();
    while end.pop_if(|byte| *byte == 0xff).is_some() {}
    let end = match end.last_mut() {
        Some(byte) => {
            *byte += 1;
            Bound::Excluded(end)
        }
        None => Bound::Unbounded,
    };
    (Bound::Included(prefix), end)
}

/// Positive numbers already sort correctly by their bits, and only have to come
/// after the negative ones. Those sort backwards, so all their bits are flipped.
fn encode_real(value: f64) -> u64 {
    let bits = if value.is_nan() {
        f64::NAN.to_bits() & !SIGN // All NaNs are equal, and sort last.
    } else if value == 0.0 {
        0 // -0.0 equals 0.0, but has other bits.
    } else {
        value.to_bits()
    };
    if bits & SIGN == 0 { bits | SIGN } else { !bits }
}

fn decode_real(bits: u64) -> f64 {
    f64::from_bits(if bits & SIGN == 0 { !bits } else { bits ^ SIGN })
}

fn encode_bytes(key: &mut Vec<u8>, bytes: &[u8]) {
    for (index, part) in bytes.split(|byte| *byte == 0).enumerate() {
        if index > 0 {
            key.extend_from_slice(&[0, 0xff]);
        }
        key.extend_from_slice(part);
    }
    key.extend_from_slice(&[0, 0]);
}

fn decode_bytes(key: &mut &[u8]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let zero = key.iter().position(|byte| *byte == 0);
        let (part, rest) = key.split_at(zero.unwrap_or(key.len()));
        bytes.extend_from_slice(part);
        *key = rest;
        match take(key)? {
            [0, 0] => return Ok(bytes),
            [0, 0xff] => bytes.push(0),
            _ => return Err(Error::CorruptKey("wrong byte after a zero")),
        }
    }
}

fn take<const N: usize>(key: &mut &[u8]) -> Result<[u8; N]> {
    let (taken, rest) = key
        .split_first_chunk()
        .ok_or(Error::CorruptKey("key ends too early"))?;
    *key = rest;
    Ok(*taken)
}

#[cfg(test)]
mod tests {
    use std::{cmp::Ordering, ops::RangeBounds};

    use super::*;
    use crate::test_util::Random;

    const REALS: [f64; 11] = [
        f64::NEG_INFINITY,
        f64::MIN,
        -1.5,
        -1.0,
        -f64::MIN_POSITIVE,
        0.0,
        5e-324,
        0.1,
        1.0,
        f64::MAX,
        f64::INFINITY,
    ];

    /// A random value of one type and scale, or sometimes NULL.
    fn random_value(random: &mut Random, kind: usize) -> Value {
        if random.below(8) == 0 {
            return Value::Null;
        }
        match kind {
            0 => Value::Boolean(random.below(2) == 0),
            1 => {
                let value = random.below(usize::MAX) as i64;
                // Also small numbers, which are otherwise very unlikely.
                Value::Integer(value >> random.below(64))
            }
            2 => Value::Real(REALS[random.below(REALS.len())]),
            3 => {
                let length = random.below(4);
                let chars = (0..length).map(|_| ['\0', '\u{1}', 'a', 'é'][random.below(4)]);
                Value::Text(chars.collect())
            }
            4 => Value::Decimal(Decimal::new(
                random.below(usize::MAX) as i64 >> random.below(64),
                2,
            )),
            5 => Value::Timestamp(Timestamp::stored(
                random.below(usize::MAX) as i64 >> random.below(64),
            )),
            6 => Value::Date(Date::stored(
                random.below(usize::MAX) as i64 >> random.below(64),
            )),
            7 => Value::Instant(Timestamp::stored(
                random.below(usize::MAX) as i64 >> random.below(64),
            )),
            8 => {
                let bytes = [random.below(3) as u8; 16];
                Value::Uuid(Uuid(bytes))
            }
            9 => {
                let (digits, scale) = (random.below(300) as i128, random.below(3) as u8);
                Value::Decimal(Decimal::new(digits - 150, scale).shortest().as_free())
            }
            _ => Value::Blob(random.bytes(4)),
        }
    }

    /// The order that encoded keys must have.
    fn compare(a: &Value, b: &Value) -> Ordering {
        match (a, b) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => Ordering::Less,
            (_, Value::Null) => Ordering::Greater,
            (Value::Boolean(a), Value::Boolean(b)) => a.cmp(b),
            (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
            (Value::Real(a), Value::Real(b)) => a.partial_cmp(b).unwrap(),
            (Value::Decimal(a), Value::Decimal(b)) => a.compare(*b),
            (Value::Timestamp(a), Value::Timestamp(b)) => a.cmp(b),
            (Value::Date(a), Value::Date(b)) => a.cmp(b),
            (Value::Instant(a), Value::Instant(b)) => a.cmp(b),
            (Value::Uuid(a), Value::Uuid(b)) => a.cmp(b),
            (Value::Text(a), Value::Text(b)) => a.as_bytes().cmp(b.as_bytes()),
            (Value::Blob(a), Value::Blob(b)) => a.cmp(b),
            _ => panic!("values of one column have the same type"),
        }
    }

    #[test]
    fn keys_have_the_documented_layout() {
        let key = encode_key(100, &[Value::Integer(5), Value::Text("a\0".into())]);
        assert_eq!(
            key,
            b"\x00\x00\x00\x64\x02\x80\x00\x00\x00\x00\x00\x00\x05\x04a\x00\xff\x00\x00"
        );
    }

    #[test]
    fn keys_round_trip_and_sort_like_their_values() {
        let mut random = Random(1);
        for _ in 0..200_000 {
            let kinds = [random.below(11), random.below(11)];
            let orders = [(); 2].map(|()| match random.below(2) {
                0 => Order::Ascending,
                _ => Order::Descending,
            });
            let encode = |values: &[Value]| {
                let mut key = encode_key(7, &[]);
                for (value, order) in values.iter().zip(orders) {
                    encode_ordered(&mut key, value, order);
                }
                key
            };
            let mut row = || kinds.map(|kind| random_value(&mut random, kind));
            let (a, b) = (row(), row());
            let (key_a, key_b) = (encode(&a), encode(&b));
            assert_eq!(decode_key(&key_a).unwrap(), (7, a.to_vec()));

            let (_, mut second) = split_key(&key_a).unwrap();
            skip_value(&mut second).unwrap();
            assert_eq!(decode_value(&mut second).unwrap(), a[1]);
            assert!(second.is_empty());

            let compare_at = |position: usize| match orders[position] {
                Order::Ascending => compare(&a[position], &b[position]),
                Order::Descending => compare(&b[position], &a[position]),
            };
            let expected = compare_at(0).then_with(|| compare_at(1));
            assert_eq!(key_a.cmp(&key_b), expected, "{a:?} {b:?}");

            // A prefix finds exactly the rows with the same first value.
            let range = prefix_range(encode(&b[..1]));
            assert_eq!(range.contains(&key_a), compare(&a[0], &b[0]).is_eq());
        }
    }

    #[test]
    fn tables_do_not_mix() {
        for id in [0, 1, 255, 256, u32::MAX - 1, u32::MAX] {
            let range = prefix_range(encode_key(id, &[]));
            for other in [0, 1, 2, 254, 255, 256, 257, u32::MAX - 1, u32::MAX] {
                for value in [Value::Null, Value::Blob(vec![255; 10])] {
                    let key = encode_key(other, &[value]);
                    assert_eq!(range.contains(&key), id == other);
                }
            }
        }
    }

    #[test]
    fn equal_reals_have_equal_keys() {
        let key = |value| encode_key(1, &[Value::Real(value)]);
        assert_eq!(key(-0.0), key(0.0));
        assert_eq!(key(-f64::NAN), key(f64::NAN));
        assert!(key(f64::NAN) > key(f64::INFINITY));
    }

    #[test]
    fn damaged_keys_never_panic() {
        let mut random = Random(1);
        for _ in 0..100_000 {
            let key: Vec<u8> = (0..random.below(20))
                .map(|_| {
                    [
                        0, 1, 2, 3, 4, 5, 6, 7, 32, 50, 51, 128, 204, 205, 223, 248, 250, 251, 252,
                        253, 254, 255,
                    ][random.below(22)]
                })
                .collect();
            let _ = decode_key(&key);
        }
        let key = encode_key(1, &[Value::Text("abc".into())]);
        for length in 5..key.len() {
            assert!(matches!(
                decode_key(&key[..length]),
                Err(Error::CorruptKey(_))
            ));
        }
    }
}
