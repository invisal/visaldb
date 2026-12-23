//! How the definitions of tables, views and so on are stored: as a row with the number of each
//! field in front of its value.
//!
//! ```text
//! number | value | number | value ...
//! ```
//!
//! The numbers go up. A field that has its default is left out, so a definition only names
//! what it uses. A list is a blob that is a row, and a definition in a list is a blob too.
//!
//! The number says what a version does that does not know the field:
//!
//! - Below [`OPTIONAL`], it refuses the definition.
//! - From there on, it ignores the field, but keeps it when it stores the definition again.
//!
//! So a number never gets another meaning, also after its field is not used any more.

use super::{Row, Value, encode_row};
use crate::{Error, Result};

/// The first number of the fields that do no harm if a version does not know them. They must
/// also stay harmless when that version changes the rest of the definition.
const OPTIONAL: i64 = 1000;

/// What a newer version has stored in a definition, and this one can ignore. It must get into
/// the new definition when one is changed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UnknownFields(Vec<(i64, Value)>);

impl UnknownFields {
    #[cfg(test)]
    pub(super) fn one(number: i64) -> Self {
        Self(vec![(number, Value::Text("new".into()))])
    }
}

/// Writes a definition.
pub(super) struct Writer(Vec<(i64, Value)>);

impl Writer {
    pub fn new(unknown: &UnknownFields) -> Self {
        Self(unknown.0.clone())
    }

    pub fn add(&mut self, number: i64, value: Value) {
        self.0.push((number, value));
    }

    /// Adds a field that is false if it is missing.
    pub fn add_flag(&mut self, number: i64, flag: bool) {
        if flag {
            self.add(number, Value::Boolean(true));
        }
    }

    /// Adds a field that is an empty list if it is missing.
    pub fn add_list(&mut self, number: i64, list: impl IntoIterator<Item = Value>) {
        let list: Vec<_> = list.into_iter().collect();
        if !list.is_empty() {
            self.add(number, Value::Blob(encode_row(&list)));
        }
    }

    pub fn add_numbers(&mut self, number: i64, list: impl IntoIterator<Item = usize>) {
        self.add_list(number, list.into_iter().map(|n| Value::Integer(n as i64)));
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.0.sort_by_key(|(number, _)| *number);
        let values = self.0.into_iter();
        let values = values.flat_map(|(number, value)| [Value::Integer(number), value]);
        encode_row(&values.collect::<Vec<_>>())
    }
}

/// Reads a definition. Every field that is known must be taken out, and those that are left
/// at the end are unknown.
pub(super) struct Fields(Vec<(i64, Value)>);

impl Fields {
    pub fn open(bytes: &[u8]) -> Result<Self> {
        let row = Row::open(bytes)?;
        let mut fields = Vec::with_capacity(row.len() / 2);
        let mut last = -1;
        for position in (0..row.len()).step_by(2) {
            match (row.get(position)?, row.get(position + 1)?) {
                (Some(Value::Integer(number)), Some(value)) if number > last => {
                    fields.push((number, value));
                    last = number;
                }
                // Before the first release, definitions had no numbers.
                _ => {
                    return Err(Error::CorruptRow(
                        "a definition is damaged, or from a version before the first release, \
                         whose databases must be created again",
                    ));
                }
            }
        }
        Ok(Self(fields))
    }

    pub fn take(&mut self, number: i64) -> Option<Value> {
        let position = self.0.iter().position(|(each, _)| *each == number)?;
        Some(self.0.remove(position).1)
    }

    pub fn integer(&mut self, number: i64) -> Result<Option<i64>> {
        match self.take(number) {
            None => Ok(None),
            Some(Value::Integer(value)) => Ok(Some(value)),
            Some(_) => Err(DAMAGED),
        }
    }

    pub fn text(&mut self, number: i64) -> Result<Option<String>> {
        self.take(number).map(text).transpose()
    }

    pub fn flag(&mut self, number: i64) -> Result<bool> {
        match self.take(number) {
            None => Ok(false),
            Some(Value::Boolean(flag)) => Ok(flag),
            Some(_) => Err(DAMAGED),
        }
    }

    pub fn list(&mut self, number: i64) -> Result<Vec<Value>> {
        let Some(list) = self.take(number) else {
            return Ok(Vec::new());
        };
        let list = blob(list)?;
        let list = Row::open(&list)?;
        let values = (0..list.len()).map(|index| list.get(index)?.ok_or(DAMAGED));
        values.collect()
    }

    pub fn texts(&mut self, number: i64) -> Result<Vec<String>> {
        self.list(number)?.into_iter().map(text).collect()
    }

    /// Fails if a number is not below `limit`.
    pub fn numbers(&mut self, number: i64, limit: usize) -> Result<Vec<usize>> {
        let list = self.list(number)?.into_iter();
        let numbers = list.map(|value| match value {
            Value::Integer(number) if (0..limit as i64).contains(&number) => Ok(number as usize),
            _ => Err(DAMAGED),
        });
        numbers.collect()
    }

    /// Fails if one of the fields that are left must be known. `name` is what the user knows
    /// the definition by, such as the table of a column.
    pub fn finish(self, name: &str) -> Result<UnknownFields> {
        match self.0.first() {
            Some((..OPTIONAL, _)) => Err(Error::NewerDefinition(name.to_owned())),
            _ => Ok(UnknownFields(self.0)),
        }
    }
}

pub(super) const DAMAGED: Error = Error::CorruptRow("damaged definition");

fn text(value: Value) -> Result<String> {
    match value {
        Value::Text(text) => Ok(text),
        _ => Err(DAMAGED),
    }
}

pub(super) fn blob(value: Value) -> Result<Vec<u8>> {
    match value {
        Value::Blob(bytes) => Ok(bytes),
        _ => Err(DAMAGED),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_go_up_and_have_values() {
        let open = |values: &[Value]| Fields::open(&encode_row(values));
        let number = Value::Integer;
        assert!(open(&[]).is_ok());
        assert!(open(&[number(0), Value::Null, number(3), Value::Null]).is_ok());
        let wrong: [&[Value]; 5] = [
            &[number(0)],
            &[number(-1), Value::Null],
            &[number(1), Value::Null, number(1), Value::Null],
            &[number(1), Value::Null, number(0), Value::Null],
            &[Value::Text("name".into()), number(1)],
        ];
        for values in wrong {
            assert!(open(values).is_err(), "{values:?}");
        }
    }

    #[test]
    fn unknown_fields_are_refused_or_kept() {
        let read = |number| {
            let bytes = Writer::new(&UnknownFields::one(number)).finish();
            Fields::open(&bytes)?.finish("users")
        };
        for number in [0, OPTIONAL - 1] {
            assert!(matches!(read(number), Err(Error::NewerDefinition(name)) if name == "users"));
        }
        assert_eq!(read(OPTIONAL).unwrap(), UnknownFields::one(OPTIONAL));
    }
}
