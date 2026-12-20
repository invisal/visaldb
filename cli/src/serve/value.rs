//! Turns values into what is sent to a client, and back.

use pgwire::{
    api::{
        Type as PgType,
        portal::Format,
        results::{DataRowEncoder, FieldFormat},
    },
    error::PgWireResult,
};
use visaldb::relational::{Type, Value};

use super::failure;

/// Returns the type that a client is told. Without one, it can be anything, and
/// text is what all clients can send and show.
pub fn pg_type(value_type: Option<Type>) -> PgType {
    match value_type {
        Some(Type::Boolean) => PgType::BOOL,
        Some(Type::Integer) => PgType::INT8,
        Some(Type::Real) => PgType::FLOAT8,
        Some(Type::Blob) => PgType::BYTEA,
        Some(Type::Text) | None => PgType::TEXT,
    }
}

/// Returns the type of a parameter for which the client has chosen one.
pub fn chosen_type(chosen: &PgType) -> Option<Type> {
    Some(match *chosen {
        PgType::BOOL => Type::Boolean,
        PgType::INT2 | PgType::INT4 | PgType::INT8 | PgType::OID => Type::Integer,
        PgType::FLOAT4 | PgType::FLOAT8 | PgType::NUMERIC => Type::Real,
        PgType::TEXT | PgType::VARCHAR | PgType::BPCHAR | PgType::NAME | PgType::CHAR => Type::Text,
        PgType::BYTEA => Type::Blob,
        _ => return None,
    })
}

/// Returns whether each of `count` values is binary.
pub fn formats(format: &Format, count: usize) -> PgWireResult<Vec<FieldFormat>> {
    match format {
        Format::Individual(formats) if formats.len() != count => Err(failure(
            "08P01",
            format!("expected {count} formats, found {}", formats.len()),
        )),
        _ => Ok((0..count).map(|index| format.format_for(index)).collect()),
    }
}

/// Reads parameter `number`, counted from 1.
pub fn decode(
    bytes: &[u8],
    format: FieldFormat,
    pg_type: &PgType,
    number: usize,
) -> PgWireResult<Value> {
    let Some(value_type) = chosen_type(pg_type) else {
        let name = pg_type.name();
        let reason = format!("not supported: type {name} for parameter ${number}");
        return Err(failure("0A000", reason));
    };
    let value = match format {
        FieldFormat::Text => std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| decode_text(text, value_type)),
        FieldFormat::Binary => decode_binary(bytes, pg_type, value_type),
    };
    value.ok_or_else(|| {
        let code = match format {
            FieldFormat::Text => "22P02",
            FieldFormat::Binary => "22P03",
        };
        let name = pg_type.name();
        failure(code, format!("parameter ${number} is not a valid {name}"))
    })
}

fn decode_text(text: &str, value_type: Type) -> Option<Value> {
    Some(match value_type {
        Type::Boolean => Value::Boolean(decode_boolean(text.trim())?),
        Type::Integer => Value::Integer(text.trim().parse().ok()?),
        // This also reads Infinity and NaN.
        Type::Real => Value::Real(text.trim().parse().ok()?),
        Type::Text => Value::Text(text.to_owned()),
        Type::Blob => Value::Blob(decode_blob(text)?),
    })
}

/// As in PostgreSQL, the start of a word is enough.
fn decode_boolean(text: &str) -> Option<bool> {
    let text = text.to_ascii_lowercase();
    let is_start = |word: &str, least| text.len() >= least && word.starts_with(&text);
    if is_start("true", 1) || is_start("yes", 1) || text == "on" || text == "1" {
        Some(true)
    } else if is_start("false", 1) || is_start("no", 1) || is_start("off", 2) || text == "0" {
        Some(false)
    } else {
        None
    }
}

/// Reads `\x00ff`, or the older form with `\\` and `\377`.
fn decode_blob(text: &str) -> Option<Vec<u8>> {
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

fn decode_binary(bytes: &[u8], pg_type: &PgType, value_type: Type) -> Option<Value> {
    Some(match (value_type, bytes.len()) {
        (Type::Boolean, 1) => Value::Boolean(bytes[0] != 0),
        (Type::Integer, 2) => Value::Integer(i16::from_be_bytes(bytes.try_into().ok()?).into()),
        (Type::Integer, 4) if *pg_type == PgType::OID => {
            Value::Integer(u32::from_be_bytes(bytes.try_into().ok()?).into())
        }
        (Type::Integer, 4) => Value::Integer(i32::from_be_bytes(bytes.try_into().ok()?).into()),
        (Type::Integer, 8) => Value::Integer(i64::from_be_bytes(bytes.try_into().ok()?)),
        (Type::Real, _) if *pg_type == PgType::NUMERIC => Value::Real(decode_numeric(bytes)?),
        (Type::Real, 4) => Value::Real(f32::from_be_bytes(bytes.try_into().ok()?).into()),
        (Type::Real, 8) => Value::Real(f64::from_be_bytes(bytes.try_into().ok()?)),
        (Type::Text, _) => Value::Text(std::str::from_utf8(bytes).ok()?.to_owned()),
        (Type::Blob, _) => Value::Blob(bytes.to_vec()),
        _ => return None,
    })
}

/// Reads a decimal number: how many digits it has, the place of the first one, the sign,
/// how many decimals to show, and then the digits. Each digit is from 0 to 9999.
fn decode_numeric(bytes: &[u8]) -> Option<f64> {
    let mut parts = bytes
        .chunks(2)
        .map(|part| Some(u16::from_be_bytes(part.try_into().ok()?)));
    let mut next = || parts.next().flatten();
    let (count, weight, sign, _) = (next()?, next()? as i16, next()?, next()?);
    let sign = match sign {
        0x0000 => "",
        0x4000 => "-",
        0xC000 => return Some(f64::NAN),
        0xD000 => return Some(f64::INFINITY),
        0xF000 => return Some(f64::NEG_INFINITY),
        _ => return None,
    };
    // Reading it as text finds the nearest number, which calculating would not.
    let mut text = format!("{sign}0");
    for _ in 0..count {
        text += &format!("{:04}", next().filter(|digit| *digit < 10_000)?);
    }
    let exponent = 4 * (i32::from(weight) + 1 - i32::from(count));
    format!("{text}e{exponent}").parse().ok()
}

/// Adds a value to a row. The encoder knows the format.
pub fn encode(
    encoder: &mut DataRowEncoder,
    value: &Value,
    value_type: Option<Type>,
    format: FieldFormat,
) -> PgWireResult<()> {
    match (value, value_type) {
        (Value::Null, _) => encoder.encode_field(&None::<i64>),
        (Value::Boolean(value), Some(Type::Boolean)) => encoder.encode_field(value),
        (Value::Integer(value), Some(Type::Integer)) => encoder.encode_field(value),
        (Value::Real(value), Some(Type::Real)) => match format {
            FieldFormat::Text => encoder.encode_field(&show_real(*value)),
            FieldFormat::Binary => encoder.encode_field(value),
        },
        (Value::Text(value), Some(Type::Text) | None) => encoder.encode_field(value),
        (Value::Blob(value), Some(Type::Blob)) => encoder.encode_field(value),
        // The client would read it wrongly.
        _ => Err(failure("0A000", "the types of the result have changed")),
    }
}

/// Writes a number like PostgreSQL: with as few digits as it takes to read the same number
/// again, and with an exponent if it is very large or small.
fn show_real(value: f64) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn texts_are_read_like_in_postgres() {
        let blob = |bytes: &[u8]| Some(Value::Blob(bytes.to_vec()));
        for (text, value_type, expected) in [
            ("t", Type::Boolean, Some(Value::Boolean(true))),
            ("TRUE", Type::Boolean, Some(Value::Boolean(true))),
            ("of", Type::Boolean, Some(Value::Boolean(false))),
            ("o", Type::Boolean, None),
            ("", Type::Boolean, None),
            (" -5 ", Type::Integer, Some(Value::Integer(-5))),
            ("1.5", Type::Integer, None),
            ("9223372036854775808", Type::Integer, None),
            ("1e3", Type::Real, Some(Value::Real(1000.0))),
            (
                "-Infinity",
                Type::Real,
                Some(Value::Real(f64::NEG_INFINITY)),
            ),
            (
                r"it's '\\x' ",
                Type::Text,
                Some(Value::Text(r"it's '\\x' ".into())),
            ),
            (r"\x00fF", Type::Blob, blob(&[0, 255])),
            (r"\x0", Type::Blob, None),
            (r"\x+1", Type::Blob, None),
            (r"a\\\377", Type::Blob, blob(&[b'a', b'\\', 255])),
            (r"\400", Type::Blob, None),
            (r"\1", Type::Blob, None),
        ] {
            assert_eq!(decode_text(text, value_type), expected, "{text}");
        }
    }

    #[test]
    fn decimal_numbers_are_read() {
        let bytes = |parts: &[u16]| {
            parts
                .iter()
                .flat_map(|part| part.to_be_bytes())
                .collect::<Vec<_>>()
        };
        for (parts, expected) in [
            (&[0, 0, 0, 0][..], Some(0.0)),
            // 12345.678 is 1 | 2345 . 6780
            (&[3, 1, 0, 3, 1, 2345, 6780], Some(12345.678)),
            (&[1, 0xFFFF, 0x4000, 1, 1000], Some(-0.1)),
            (&[1, 2, 0, 0, 5], Some(500_000_000.0)),
            (&[0, 0, 0xD000, 0], Some(f64::INFINITY)),
            (&[2, 0, 0, 0, 1], None),
            (&[1, 0, 0, 0, 10_000], None),
            (&[1, 0], None),
        ] {
            assert_eq!(decode_numeric(&bytes(parts)), expected, "{parts:?}");
        }
    }
}
