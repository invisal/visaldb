//! Turns values into what is sent to a client, and back.

use std::fmt::Write;

use bytes::BytesMut;
use pgwire::types::{ToSqlText, format::FormatOptions};
use pgwire::{
    api::{
        Type as PgType,
        portal::Format,
        results::{DataRowEncoder, FieldFormat},
    },
    error::PgWireResult,
};
use postgres_types::{IsNull, Kind, ToSql, to_sql_checked};
use visaldb::relational::{
    Date, Decimal, Json, Jsonb, Timestamp, Type, Uuid, Value, read_blob, show_real,
};

use super::failure;

/// Returns the type that a client is told. Without one, it can be anything, and
/// text is what all clients can send and show.
pub fn pg_type(value_type: Option<Type>) -> PgType {
    match value_type {
        Some(Type::Boolean) => PgType::BOOL,
        Some(Type::Integer) => PgType::INT8,
        Some(Type::Int32) => PgType::INT4,
        Some(Type::Int16) => PgType::INT2,
        Some(Type::Real) => PgType::FLOAT8,
        Some(Type::Decimal) => PgType::NUMERIC,
        Some(Type::Blob) => PgType::BYTEA,
        Some(Type::Timestamp) => PgType::TIMESTAMP,
        Some(Type::Date) => PgType::DATE,
        Some(Type::Uuid) => PgType::UUID,
        Some(Type::Json) => PgType::JSON,
        Some(Type::Jsonb) => PgType::JSONB,
        Some(Type::Instant) => PgType::TIMESTAMPTZ,
        Some(Type::Character) => PgType::BPCHAR,
        Some(Type::Text) | None => PgType::TEXT,
    }
}

/// Returns the type of an array of values of this type.
pub fn array_type(element: &PgType) -> PgType {
    match *element {
        PgType::BOOL => PgType::BOOL_ARRAY,
        PgType::INT8 => PgType::INT8_ARRAY,
        PgType::INT4 => PgType::INT4_ARRAY,
        PgType::INT2 => PgType::INT2_ARRAY,
        PgType::FLOAT8 => PgType::FLOAT8_ARRAY,
        PgType::NUMERIC => PgType::NUMERIC_ARRAY,
        PgType::BYTEA => PgType::BYTEA_ARRAY,
        PgType::TIMESTAMP => PgType::TIMESTAMP_ARRAY,
        PgType::TIMESTAMPTZ => PgType::TIMESTAMPTZ_ARRAY,
        PgType::DATE => PgType::DATE_ARRAY,
        PgType::UUID => PgType::UUID_ARRAY,
        PgType::JSON => PgType::JSON_ARRAY,
        PgType::JSONB => PgType::JSONB_ARRAY,
        PgType::BPCHAR => PgType::BPCHAR_ARRAY,
        _ => PgType::TEXT_ARRAY,
    }
}

/// Returns the type of a parameter for which the client has chosen one. An array is a text,
/// as PostgreSQL writes it, such as `{1,2}`.
pub fn chosen_type(chosen: &PgType) -> Option<Type> {
    if let Kind::Array(element) = chosen.kind() {
        return chosen_type(element).map(|_| Type::Text);
    }
    Some(match *chosen {
        PgType::BOOL => Type::Boolean,
        PgType::INT2 => Type::Int16,
        PgType::INT4 => Type::Int32,
        PgType::INT8 | PgType::OID => Type::Integer,
        PgType::FLOAT4 | PgType::FLOAT8 => Type::Real,
        PgType::NUMERIC => Type::Decimal,
        PgType::TEXT | PgType::VARCHAR | PgType::BPCHAR | PgType::NAME | PgType::CHAR => Type::Text,
        PgType::BYTEA => Type::Blob,
        PgType::TIMESTAMP => Type::Timestamp,
        PgType::TIMESTAMPTZ => Type::Instant,
        PgType::DATE => Type::Date,
        PgType::UUID => Type::Uuid,
        PgType::JSON => Type::Json,
        PgType::JSONB => Type::Jsonb,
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
    let value = match (format, pg_type.kind()) {
        (FieldFormat::Binary, Kind::Array(element)) => decode_array(bytes, element),
        (FieldFormat::Text, _) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| decode_text(text, value_type)),
        (FieldFormat::Binary, _) => decode_binary(bytes, pg_type, value_type),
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
        Type::Integer | Type::Int32 | Type::Int16 => {
            let number = text.trim().parse().ok();
            Value::Integer(number.filter(|number| value_type.fits(*number))?)
        }
        // This also reads Infinity and NaN.
        Type::Real => Value::Real(text.trim().parse().ok()?),
        Type::Decimal => decimal(text.trim())?,
        Type::Text | Type::Character => Value::Text(text.to_owned()),
        Type::Blob => Value::Blob(read_blob(text)?),
        Type::Timestamp => Value::Timestamp(Timestamp::parse(text)?),
        Type::Date => Value::Date(Date::parse(text)?),
        Type::Uuid => Value::Uuid(Uuid::parse(text)?),
        Type::Json => Value::Json(Json::parse(text)?),
        Type::Jsonb => Value::Jsonb(Jsonb::parse(text)?),
        Type::Instant => Value::Instant(Timestamp::parse_with_zone(text)?),
    })
}

/// Returns a real if the number is larger than any decimal number, or not finite. No column
/// can have that, but it can be compared. `None` if only some of its digits could be kept.
fn decimal(text: &str) -> Option<Value> {
    match Decimal::parse_exact(text) {
        Some(value) => Some(Value::Decimal(value)),
        None => {
            let value: f64 = text.parse().ok()?;
            (!value.is_finite() || value.abs() >= 1e36).then_some(Value::Real(value))
        }
    }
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

fn decode_binary(bytes: &[u8], pg_type: &PgType, value_type: Type) -> Option<Value> {
    Some(match (value_type, bytes.len()) {
        (Type::Boolean, 1) => Value::Boolean(bytes[0] != 0),
        (Type::Int16, 2) => Value::Integer(i16::from_be_bytes(bytes.try_into().ok()?).into()),
        (Type::Integer, 4) if *pg_type == PgType::OID => {
            Value::Integer(u32::from_be_bytes(bytes.try_into().ok()?).into())
        }
        (Type::Int32, 4) => Value::Integer(i32::from_be_bytes(bytes.try_into().ok()?).into()),
        (Type::Integer, 8) => Value::Integer(i64::from_be_bytes(bytes.try_into().ok()?)),
        (Type::Decimal, _) => decode_numeric(bytes)?,
        (Type::Real, 4) => Value::Real(f32::from_be_bytes(bytes.try_into().ok()?).into()),
        (Type::Real, 8) => Value::Real(f64::from_be_bytes(bytes.try_into().ok()?)),
        (Type::Text | Type::Character, _) => {
            Value::Text(std::str::from_utf8(bytes).ok()?.to_owned())
        }
        (Type::Blob, _) => Value::Blob(bytes.to_vec()),
        (Type::Timestamp | Type::Instant, 8) => {
            let micros = i64::from_be_bytes(bytes.try_into().ok()?);
            let time = Timestamp::new(micros.checked_add(START_OF_2000)?)?;
            match value_type {
                Type::Instant => Value::Instant(time),
                _ => Value::Timestamp(time),
            }
        }
        (Type::Json, _) => Value::Json(Json::parse(std::str::from_utf8(bytes).ok()?)?),
        // The first byte is the version of the format.
        (Type::Jsonb, 1..) if bytes[0] == 1 => {
            Value::Jsonb(Jsonb::parse(std::str::from_utf8(&bytes[1..]).ok()?)?)
        }
        (Type::Uuid, 16) => Value::Uuid(Uuid(bytes.try_into().ok()?)),
        (Type::Date, 4) => {
            let days = i32::from_be_bytes(bytes.try_into().ok()?);
            Value::Date(Date::new(i64::from(days) + DAYS_TO_2000)?)
        }
        _ => return None,
    })
}

/// Reads an array in one dimension, and returns it as a text, such as `{1,2}`: the number of
/// dimensions, whether there is NULL, the type of the elements, then for each dimension its
/// length and where it starts, and then each element with its length first.
fn decode_array(bytes: &[u8], element: &PgType) -> Option<Value> {
    let element_type = chosen_type(element)?;
    fn next(rest: &mut &[u8]) -> Option<i32> {
        let (number, after) = rest.split_first_chunk::<4>()?;
        *rest = after;
        Some(i32::from_be_bytes(*number))
    }
    let mut rest = bytes;
    let (dimensions, _has_null, _oid) = (next(&mut rest)?, next(&mut rest)?, next(&mut rest)?);
    let length = match dimensions {
        0 => 0,
        1 => {
            let (length, _start) = (next(&mut rest)?, next(&mut rest)?);
            usize::try_from(length).ok()?
        }
        _ => return None,
    };
    let mut values = Vec::with_capacity(length.min(rest.len()));
    for _ in 0..length {
        let size = next(&mut rest)?;
        let Ok(size) = usize::try_from(size) else {
            values.push(Value::Null); // -1
            continue;
        };
        let (value, after) = rest.split_at_checked(size)?;
        values.push(decode_binary(value, element, element_type)?);
        rest = after;
    }
    if !rest.is_empty() {
        return None;
    }
    Some(Value::Text(visaldb::sql::pg::functions::array_text(
        &values,
    )))
}

/// Reads a decimal number: how many digits it has, the place of the first one, the sign,
/// how many decimals to show, and then the digits. Each digit is from 0 to 9999.
fn decode_numeric(bytes: &[u8]) -> Option<Value> {
    let mut parts = bytes
        .chunks(2)
        .map(|part| Some(u16::from_be_bytes(part.try_into().ok()?)));
    let mut next = || parts.next().flatten();
    let (count, weight, sign, scale) = (next()?, next()? as i16, next()?, next()?);
    let sign = match sign {
        0x0000 => "",
        0x4000 => "-",
        0xC000 => return Some(Value::Real(f64::NAN)),
        0xD000 => return Some(Value::Real(f64::INFINITY)),
        0xF000 => return Some(Value::Real(f64::NEG_INFINITY)),
        _ => return None,
    };
    let mut text = format!("{sign}0");
    for _ in 0..count {
        text += &format!("{:04}", next().filter(|digit| *digit < 10_000)?);
    }
    let exponent = 4 * (i32::from(weight) + 1 - i32::from(count));
    let value = decimal(&format!("{text}e{exponent}"))?;
    // The last digit is a group of four, so there can be some more zeros than in the original.
    Some(match value {
        Value::Decimal(value) => {
            let scale = u8::try_from(scale).ok().filter(|scale| *scale <= 36);
            let original = scale.and_then(|scale| value.with_scale(scale));
            Value::Decimal(original.unwrap_or(value))
        }
        value => value,
    })
}

/// PostgreSQL counts the microseconds from here.
const START_OF_2000: i64 = 946_684_800_000_000;
/// And the days.
const DAYS_TO_2000: i64 = 10_957;

/// A time as it is sent.
#[derive(Debug)]
struct Time(Timestamp);

impl ToSqlText for Time {
    fn to_sql_text(
        &self,
        pg_type: &PgType,
        out: &mut BytesMut,
        _: &FormatOptions,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        write!(out, "{}", self.0)?;
        if *pg_type == PgType::TIMESTAMPTZ {
            out.extend_from_slice(b"+00");
        }
        Ok(IsNull::No)
    }
}

impl ToSql for Time {
    fn to_sql(
        &self,
        _: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        let micros = self.0.micros() - START_OF_2000;
        out.extend_from_slice(&micros.to_be_bytes());
        Ok(IsNull::No)
    }

    fn accepts(pg_type: &PgType) -> bool {
        matches!(*pg_type, PgType::TIMESTAMP | PgType::TIMESTAMPTZ)
    }

    to_sql_checked!();
}

/// JSON as it is sent.
#[derive(Debug)]
struct JsonText<'t>(&'t str);

impl ToSqlText for JsonText<'_> {
    fn to_sql_text(
        &self,
        _: &PgType,
        out: &mut BytesMut,
        _: &FormatOptions,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.extend_from_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }
}

impl ToSql for JsonText<'_> {
    fn to_sql(
        &self,
        pg_type: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        if *pg_type == PgType::JSONB {
            // The version of the format.
            out.extend_from_slice(&[1]);
        }
        out.extend_from_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(pg_type: &PgType) -> bool {
        matches!(*pg_type, PgType::JSON | PgType::JSONB)
    }

    to_sql_checked!();
}

/// An integer as it is sent, without a `String` for each of them. It fits in the type.
#[derive(Debug)]
struct Int(i64);

impl ToSqlText for Int {
    fn to_sql_text(
        &self,
        _: &PgType,
        out: &mut BytesMut,
        _: &FormatOptions,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        write!(out, "{}", self.0)?;
        Ok(IsNull::No)
    }
}

impl ToSql for Int {
    fn to_sql(
        &self,
        pg_type: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match *pg_type {
            PgType::INT2 => out.extend_from_slice(&(self.0 as i16).to_be_bytes()),
            PgType::INT4 => out.extend_from_slice(&(self.0 as i32).to_be_bytes()),
            _ => out.extend_from_slice(&self.0.to_be_bytes()),
        }
        Ok(IsNull::No)
    }

    fn accepts(pg_type: &PgType) -> bool {
        matches!(*pg_type, PgType::INT2 | PgType::INT4 | PgType::INT8)
    }

    to_sql_checked!();
}

/// A UUID as it is sent.
#[derive(Debug)]
struct Id(Uuid);

impl ToSqlText for Id {
    fn to_sql_text(
        &self,
        _: &PgType,
        out: &mut BytesMut,
        _: &FormatOptions,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        write!(out, "{}", self.0)?;
        Ok(IsNull::No)
    }
}

impl ToSql for Id {
    fn to_sql(
        &self,
        _: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.extend_from_slice(&self.0.0);
        Ok(IsNull::No)
    }

    fn accepts(pg_type: &PgType) -> bool {
        *pg_type == PgType::UUID
    }

    to_sql_checked!();
}

/// A date as it is sent.
#[derive(Debug)]
struct Day(Date);

impl ToSqlText for Day {
    fn to_sql_text(
        &self,
        _: &PgType,
        out: &mut BytesMut,
        _: &FormatOptions,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        write!(out, "{}", self.0)?;
        Ok(IsNull::No)
    }
}

impl ToSql for Day {
    fn to_sql(
        &self,
        _: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        // The years from 1 to 9999 always fit.
        let days = (self.0.days() - DAYS_TO_2000) as i32;
        out.extend_from_slice(&days.to_be_bytes());
        Ok(IsNull::No)
    }

    fn accepts(pg_type: &PgType) -> bool {
        *pg_type == PgType::DATE
    }

    to_sql_checked!();
}

/// A decimal number as it is sent. `decode_numeric` tells how it looks in binary.
#[derive(Debug)]
struct Numeric(Decimal);

impl ToSqlText for Numeric {
    fn to_sql_text(
        &self,
        _: &PgType,
        out: &mut BytesMut,
        _: &FormatOptions,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        write!(out, "{}", self.0)?;
        Ok(IsNull::No)
    }
}

impl ToSql for Numeric {
    fn to_sql(
        &self,
        _: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        let scale = u16::from(self.0.scale());
        // With this many digits after the point, they are a number of whole groups.
        let padding = scale.next_multiple_of(4) - scale;
        let mut rest = self.0.digits().unsigned_abs() * 10_u128.pow(padding.into());
        let mut groups = Vec::new();
        while rest > 0 {
            groups.push((rest % 10_000) as u16);
            rest /= 10_000;
        }
        let weight = groups.len() as i16 - 1 - ((scale + padding) / 4) as i16;
        let sign = if self.0.digits() < 0 { 0x4000 } else { 0 };
        let weight = if groups.is_empty() { 0 } else { weight };
        for part in [groups.len() as u16, weight as u16, sign, scale] {
            out.extend_from_slice(&part.to_be_bytes());
        }
        for group in groups.iter().rev() {
            out.extend_from_slice(&group.to_be_bytes());
        }
        Ok(IsNull::No)
    }

    fn accepts(pg_type: &PgType) -> bool {
        *pg_type == PgType::NUMERIC
    }

    to_sql_checked!();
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
        (Value::Integer(value), Some(Type::Integer)) => encoder.encode_field(&Int(*value)),
        (Value::Integer(value), Some(small @ (Type::Int32 | Type::Int16)))
            if small.fits(*value) =>
        {
            encoder.encode_field(&Int(*value))
        }
        (Value::Real(value), Some(Type::Real)) => match format {
            FieldFormat::Text => encoder.encode_field(&show_real(*value)),
            FieldFormat::Binary => encoder.encode_field(value),
        },
        (Value::Decimal(value), Some(Type::Decimal)) => encoder.encode_field(&Numeric(*value)),
        (Value::Text(value), Some(Type::Text | Type::Character) | None) => {
            encoder.encode_field(value)
        }
        (Value::Timestamp(value), Some(Type::Timestamp))
        | (Value::Instant(value), Some(Type::Instant)) => encoder.encode_field(&Time(*value)),
        (Value::Json(value), Some(Type::Json)) => encoder.encode_field(&JsonText(value.as_str())),
        (Value::Jsonb(value), Some(Type::Jsonb)) => encoder.encode_field(&JsonText(value.as_str())),
        (Value::Uuid(value), Some(Type::Uuid)) => encoder.encode_field(&Id(*value)),
        (Value::Date(value), Some(Type::Date)) => encoder.encode_field(&Day(*value)),
        (Value::Blob(value), Some(Type::Blob)) => encoder.encode_field(value),
        // The client would read it wrongly.
        _ => Err(failure("0A000", "the types of the result have changed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_sent_like_in_postgres() {
        for (text, days) in [
            ("2000-01-01", 0),
            ("1999-12-31", -1),
            ("2024-02-29", 8825),
            ("0001-01-01", -730_119),
            ("9999-12-31", 2_921_939),
        ] {
            let bytes = i32::to_be_bytes(days);
            let date = Date::parse(text).unwrap();
            let mut sent = BytesMut::new();
            Day(date).to_sql(&PgType::DATE, &mut sent).unwrap();
            assert_eq!(sent[..], bytes, "{text}");
            for (bytes, format) in [
                (&bytes[..], FieldFormat::Binary),
                (text.as_bytes(), FieldFormat::Text),
            ] {
                let found = decode(bytes, format, &PgType::DATE, 1).unwrap();
                assert_eq!(found, Value::Date(date), "{text}");
            }
        }
        for days in [-730_120, 2_921_940, i32::MIN, i32::MAX] {
            let bytes = days.to_be_bytes();
            assert!(decode(&bytes, FieldFormat::Binary, &PgType::DATE, 1).is_err());
        }
    }

    #[test]
    fn arrays_are_read_as_texts() {
        // int4[] of 1, NULL and -2, as PostgreSQL sends it.
        let mut bytes = Vec::new();
        for number in [1i32, 1, 23, 3, 1] {
            bytes.extend(number.to_be_bytes());
        }
        for element in [Some(1i32), None, Some(-2)] {
            match element {
                Some(number) => {
                    bytes.extend(4i32.to_be_bytes());
                    bytes.extend(number.to_be_bytes());
                }
                None => bytes.extend((-1i32).to_be_bytes()),
            }
        }
        let found = decode(&bytes, FieldFormat::Binary, &PgType::INT4_ARRAY, 1).unwrap();
        assert_eq!(found, Value::Text("{1,NULL,-2}".into()));
        // Texts get quotes where they need them.
        let mut bytes = Vec::new();
        for number in [1i32, 0, 25, 2, 1] {
            bytes.extend(number.to_be_bytes());
        }
        for text in ["a b", "c"] {
            bytes.extend((text.len() as i32).to_be_bytes());
            bytes.extend(text.as_bytes());
        }
        let found = decode(&bytes, FieldFormat::Binary, &PgType::TEXT_ARRAY, 1).unwrap();
        assert_eq!(found, Value::Text("{\"a b\",c}".into()));
        // Empty, and as text.
        let empty = [0i32, 0, 23].map(i32::to_be_bytes).concat();
        let found = decode(&empty, FieldFormat::Binary, &PgType::INT4_ARRAY, 1).unwrap();
        assert_eq!(found, Value::Text("{}".into()));
        let found = decode(b"{1,2}", FieldFormat::Text, &PgType::INT8_ARRAY, 1).unwrap();
        assert_eq!(found, Value::Text("{1,2}".into()));
        // Too short, and more than one dimension.
        assert!(
            decode(
                &bytes[..bytes.len() - 1],
                FieldFormat::Binary,
                &PgType::TEXT_ARRAY,
                1
            )
            .is_err()
        );
        let two = [2i32, 0, 23, 1, 1, 1, 1].map(i32::to_be_bytes).concat();
        assert!(decode(&two, FieldFormat::Binary, &PgType::INT4_ARRAY, 1).is_err());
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
    fn decimal_numbers_are_read_and_sent() {
        let decimal = |text| Decimal::parse_exact(text).map(Value::Decimal);
        let bytes = |parts: &[u16]| {
            parts
                .iter()
                .flat_map(|part| part.to_be_bytes())
                .collect::<Vec<_>>()
        };
        for (parts, expected) in [
            (&[0, 0, 0, 0][..], decimal("0")),
            // 12345.678 is 1 | 2345 . 6780
            (&[3, 1, 0, 3, 1, 2345, 6780], decimal("12345.678")),
            (&[1, 0xFFFF, 0x4000, 1, 1000], decimal("-0.1")),
            (&[1, 2, 0, 0, 5], decimal("500000000")),
            (&[0, 0, 0xD000, 0], Some(Value::Real(f64::INFINITY))),
            (&[2, 0, 0, 0, 1], None),
            (&[1, 0, 0, 0, 10_000], None),
            (&[1, 0], None),
        ] {
            assert_eq!(decode_numeric(&bytes(parts)), expected, "{parts:?}");
        }
        for text in [
            "0.00",
            "1.50",
            "-0.0001",
            "10000",
            "99999999999999.9999",
            "-12345.6",
            "123456789012345678901234567890.123456",
            "-0.000000000000000000000000000000000001",
        ] {
            let Some(Value::Decimal(value)) = decimal(text) else {
                panic!("{text}");
            };
            let mut sent = BytesMut::new();
            Numeric(value).to_sql(&PgType::NUMERIC, &mut sent).unwrap();
            assert_eq!(decode_numeric(&sent), decimal(text), "{text}");
        }
    }
}
