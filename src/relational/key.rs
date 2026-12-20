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
//! ```
//!
//! No encoded value is the start of another one. So the keys that start with
//! the encoding of some values are exactly those whose first values are equal.

use std::ops::Bound;

use super::Value;
use crate::{Error, Result, btree::KeyRange};

const NULL: u8 = 0;
const BOOLEAN: u8 = 1;
const INTEGER: u8 = 2;
const REAL: u8 = 3;
const TEXT: u8 = 4;
const BLOB: u8 = 5;

const SIGN: u64 = 1 << 63;

pub fn encode_key<'v>(id: u32, values: impl IntoIterator<Item = &'v Value>) -> Vec<u8> {
    let mut key = Vec::with_capacity(32);
    key.extend_from_slice(&id.to_be_bytes());
    for value in values {
        encode_value(&mut key, value);
    }
    key
}

/// Adds a value to the end of a key.
pub(crate) fn encode_value(key: &mut Vec<u8>, value: &Value) {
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
        _ => return Err(Error::CorruptKey("unknown value type")),
    })
}

/// Removes the first of some encoded values without decoding it.
pub(super) fn skip_value(values: &mut &[u8]) -> Result<()> {
    let [kind] = take(values)?;
    match kind {
        NULL => {}
        BOOLEAN => {
            take::<1>(values)?;
        }
        INTEGER | REAL => {
            take::<8>(values)?;
        }
        TEXT | BLOB => loop {
            let zero = values.iter().position(|byte| *byte == 0);
            *values = &values[zero.unwrap_or(values.len())..];
            if take(values)? == [0, 0] {
                break;
            }
        },
        _ => return Err(Error::CorruptKey("unknown value type")),
    }
    Ok(())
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

    /// A random value of one type, or sometimes NULL.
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
            let kinds = [random.below(5), random.below(5)];
            let mut row = || kinds.map(|kind| random_value(&mut random, kind));
            let (a, b) = (row(), row());
            let (key_a, key_b) = (encode_key(7, &a), encode_key(7, &b));
            assert_eq!(decode_key(&key_a).unwrap(), (7, a.to_vec()));

            let expected = compare(&a[0], &b[0]).then_with(|| compare(&a[1], &b[1]));
            assert_eq!(key_a.cmp(&key_b), expected, "{a:?} {b:?}");

            // A prefix finds exactly the rows with the same first value.
            let range = prefix_range(encode_key(7, &b[..1]));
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
                .map(|_| [0, 1, 2, 3, 4, 5, 6, 128, 255][random.below(9)])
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
