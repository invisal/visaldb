use std::cmp::Ordering;

use super::{Date, Decimal, Json, Jsonb, Timestamp, Type, Uuid};

/// The value of one column in one row.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Boolean(bool),
    Integer(i64),
    Real(f64),
    Decimal(Decimal),
    Timestamp(Timestamp),
    /// A moment, which is the same everywhere. The time is in UTC.
    Instant(Timestamp),
    Date(Date),
    Uuid(Uuid),
    Text(String),
    Blob(Vec<u8>),
    Json(Json),
    Jsonb(Jsonb),
}

impl Value {
    /// Returns the type, or `None` for NULL.
    pub fn value_type(&self) -> Option<Type> {
        Some(match self {
            Value::Null => return None,
            Value::Boolean(_) => Type::Boolean,
            Value::Integer(_) => Type::Integer,
            Value::Real(_) => Type::Real,
            Value::Decimal(_) => Type::Decimal,
            Value::Timestamp(_) => Type::Timestamp,
            Value::Instant(_) => Type::Instant,
            Value::Date(_) => Type::Date,
            Value::Uuid(_) => Type::Uuid,
            Value::Json(_) => Type::Json,
            Value::Jsonb(_) => Type::Jsonb,
            Value::Text(_) => Type::Text,
            Value::Blob(_) => Type::Blob,
        })
    }

    /// Compares two values like SQL does. This is the same order as in a key, but
    /// different kinds of numbers can be compared too. A date is the time at which it starts,
    /// and times without a time zone are in UTC.
    ///
    /// Returns `None` if one is NULL, or if the types cannot be compared.
    #[inline]
    pub fn compare(&self, other: &Self) -> Option<Ordering> {
        Some(match (self, other) {
            (Value::Boolean(a), Value::Boolean(b)) => a.cmp(b),
            (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
            (Value::Real(a), Value::Real(b)) => compare_reals(*a, *b),
            (Value::Integer(a), Value::Real(b)) => compare_mixed(*a, *b),
            (Value::Real(a), Value::Integer(b)) => compare_mixed(*b, *a).reverse(),
            (Value::Decimal(a), Value::Decimal(b)) => a.compare(*b),
            (Value::Decimal(a), Value::Integer(b)) => a.compare(Decimal::new(*b, 0)),
            (Value::Integer(a), Value::Decimal(b)) => Decimal::new(*a, 0).compare(*b),
            (Value::Decimal(a), Value::Real(b)) => a.compare_real(*b),
            (Value::Real(a), Value::Decimal(b)) => b.compare_real(*a).reverse(),
            (Value::Timestamp(a) | Value::Instant(a), Value::Timestamp(b) | Value::Instant(b)) => {
                a.cmp(b)
            }
            (Value::Date(a), Value::Date(b)) => a.cmp(b),
            (Value::Date(a), Value::Timestamp(b) | Value::Instant(b)) => a.start().cmp(b),
            (Value::Timestamp(a) | Value::Instant(a), Value::Date(b)) => a.cmp(&b.start()),
            (Value::Uuid(a), Value::Uuid(b)) => a.cmp(b),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            (Value::Blob(a), Value::Blob(b)) => a.cmp(b),
            _ => return None,
        })
    }
}

/// NaN equals itself and is larger than everything else, as in a key.
fn compare_reals(a: f64, b: f64) -> Ordering {
    let with_nan = || a.is_nan().cmp(&b.is_nan());
    a.partial_cmp(&b).unwrap_or_else(with_nan)
}

/// Compares exactly, although a real cannot hold every integer.
fn compare_mixed(a: i64, b: f64) -> Ordering {
    // Rounding `a` never moves it past `b`, but can make them equal.
    compare_reals(a as f64, b).then_with(|| i128::from(a).cmp(&(b as i128)))
}

/// Returns the text for a real, like PostgreSQL: the shortest one that gives the same value,
/// with an exponent if it is very large or small.
pub fn show_real(value: f64) -> String {
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    let with_exponent = format!("{value:e}");
    let parts = with_exponent.split_once('e');
    let parts = parts.and_then(|(digits, exponent)| Some((digits, exponent.parse::<i32>().ok()?)));
    match parts {
        Some((digits, exponent)) if !(-4..15).contains(&exponent) => {
            let sign = if exponent < 0 { '-' } else { '+' };
            format!("{digits}e{sign}{:02}", exponent.abs())
        }
        _ => value.to_string(),
    }
}

/// Reads a blob as PostgreSQL writes it: `\x00ff`, or the older form with `\\` and `\377`.
pub fn read_blob(text: &str) -> Option<Vec<u8>> {
    if let Some(digits) = text.strip_prefix("\\x") {
        let digit = |digit: u8| Some(char::from(digit).to_digit(16)? as u8);
        let pairs = digits.as_bytes().chunks(2);
        let bytes = pairs.map(|pair| match pair {
            [high, low] => Some(digit(*high)? << 4 | digit(*low)?),
            _ => None,
        });
        return bytes.collect();
    }
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((first, after)) = rest.split_first() {
        rest = after;
        if *first != b'\\' {
            bytes.push(*first);
        } else if let Some(after) = rest.strip_prefix(b"\\") {
            bytes.push(b'\\');
            rest = after;
        } else {
            let (digits, after) = rest.split_at_checked(3)?;
            if !digits.iter().all(|digit| matches!(digit, b'0'..=b'7')) {
                return None;
            }
            bytes.push(u8::from_str_radix(std::str::from_utf8(digits).ok()?, 8).ok()?);
            rest = after;
        }
    }
    Some(bytes)
}

/// Returns the text that `read_blob` reads, such as `\x00ff`.
pub(crate) fn show_blob(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut text = String::with_capacity(2 + 2 * bytes.len());
    text.push_str("\\x");
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// Removes the characters that are too many.
pub fn cut_text(text: &mut String, max_length: u32) {
    if let Some((end, _)) = text.char_indices().nth(max_length as usize) {
        text.truncate(end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relational::encode_key;

    #[test]
    fn reals_look_like_in_postgres() {
        for (value, expected) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (1.0, "1"),
            (-2.5, "-2.5"),
            (0.1 + 0.2, "0.30000000000000004"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (123_456_789_012_345.0, "123456789012345"),
            (1e15, "1e+15"),
            (-1.5e300, "-1.5e+300"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
            (f64::NAN, "NaN"),
        ] {
            assert_eq!(show_real(value), expected);
        }
    }

    #[test]
    fn same_order_as_in_a_key() {
        let reals = [
            f64::NEG_INFINITY,
            -1.5,
            -0.0,
            0.0,
            1e-300,
            2.0,
            f64::INFINITY,
        ];
        let mut values: Vec<_> = reals.into_iter().map(Value::Real).collect();
        values.extend([f64::NAN, -f64::NAN].map(Value::Real));
        values.extend([i64::MIN, -1, 0, 1, i64::MAX].map(Value::Integer));
        values.extend([false, true].map(Value::Boolean));
        values.extend(["", "a", "a\0", "ab", "b"].map(|text| Value::Text(text.into())));
        values.extend([&b""[..], b"\0", b"\xff"].map(|bytes| Value::Blob(bytes.into())));
        for a in &values {
            for b in &values {
                let keys = encode_key(0, [a]).cmp(&encode_key(0, [b]));
                if a.value_type() == b.value_type() {
                    assert_eq!(a.compare(b), Some(keys), "{a:?} {b:?}");
                } else {
                    let a_is_number = matches!(a, Value::Integer(_) | Value::Real(_));
                    let b_is_number = matches!(b, Value::Integer(_) | Value::Real(_));
                    assert_eq!(a.compare(b).is_some(), a_is_number && b_is_number);
                }
                assert_eq!(Value::Null.compare(b), None);
            }
        }
    }

    #[test]
    fn integers_and_reals_are_compared_exactly() {
        let large = 1i64 << 53;
        for (a, b, expected) in [
            (1, 1.0, Ordering::Equal),
            (1, 1.5, Ordering::Less),
            (-1, -1.5, Ordering::Greater),
            // As a real, this would be rounded to the other one.
            (large + 1, large as f64, Ordering::Greater),
            (-large - 1, -large as f64, Ordering::Less),
            (i64::MAX, 9_223_372_036_854_775_808.0, Ordering::Less),
            (i64::MIN, -9_223_372_036_854_775_808.0, Ordering::Equal),
            (i64::MAX, f64::NAN, Ordering::Less),
            (i64::MIN, f64::NEG_INFINITY, Ordering::Greater),
        ] {
            assert_eq!(Value::Integer(a).compare(&Value::Real(b)), Some(expected));
            let reverse = Value::Real(b).compare(&Value::Integer(a));
            assert_eq!(reverse, Some(expected.reverse()));
        }
    }
}
