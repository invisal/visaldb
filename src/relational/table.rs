use std::{borrow::Cow, fmt};

use super::{Row, Value, encode_row};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Type {
    Boolean,
    Integer,
    Real,
    Text,
    Blob,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub column_type: Type,
    /// The most characters that a text can have, if there is a limit.
    pub max_length: Option<u32>,
    pub not_null: bool,
    /// Used when a row has no value for this column.
    pub default: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    /// The keys of all rows start with this.
    pub id: u32,
    pub name: String,
    pub columns: Vec<Column>,
    /// Indexes into `columns`, in the order they have in the key.
    pub primary_key: Vec<usize>,
    pub indexes: Vec<Index>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    /// The keys of all entries start with this.
    pub id: u32,
    pub name: String,
    /// Indexes into the columns of the table.
    pub columns: Vec<usize>,
    /// No two rows can have the same values, unless one of them is NULL.
    pub unique: bool,
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Type::Boolean => "BOOLEAN",
            Type::Integer => "INTEGER",
            Type::Real => "REAL",
            Type::Text => "TEXT",
            Type::Blob => "BLOB",
        })
    }
}

impl Type {
    /// Returns the value as it is stored in a column of this type, or `None` if
    /// it has the wrong type. NULL fits every type.
    pub fn accept(self, value: Cow<'_, Value>) -> Option<Cow<'_, Value>> {
        match (self, &*value) {
            // Integers above 2^53 are rounded to the nearest real.
            (Type::Real, Value::Integer(value)) => Some(Cow::Owned(Value::Real(*value as f64))),
            (Type::Boolean, Value::Boolean(_))
            | (Type::Integer, Value::Integer(_))
            | (Type::Real, Value::Real(_))
            | (Type::Text, Value::Text(_))
            | (Type::Blob, Value::Blob(_))
            | (_, Value::Null) => Some(value),
            _ => None,
        }
    }

    /// These numbers are stored, so they must never change.
    fn code(self) -> i64 {
        match self {
            Type::Boolean => 1,
            Type::Integer => 2,
            Type::Real => 3,
            Type::Text => 4,
            Type::Blob => 5,
        }
    }

    fn from_code(code: i64) -> Option<Self> {
        let all = [
            Type::Boolean,
            Type::Integer,
            Type::Real,
            Type::Text,
            Type::Blob,
        ];
        all.into_iter().find(|each| each.code() == code)
    }
}

/// Table definitions are stored with the same encoding as rows. Lists are rows
/// inside a blob. More fields can be added at the end of each later.
///
/// ```text
/// Table:    ID | name | list of columns | list of primary key column numbers
///           | list of indexes
/// Column:   name | type | not null | default | most characters, or NULL
/// Index:    ID | name | list of column numbers | unique
/// ```
impl Table {
    /// Returns the positions of columns by name. Each can be used only once.
    pub fn positions<N: AsRef<str>>(&self, names: &[N]) -> Result<Vec<usize>> {
        let names: Vec<_> = names.iter().map(AsRef::as_ref).collect();
        super::catalog::find_columns(&self.columns, &names)
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let columns: Vec<_> = self.columns.iter().map(Column::encode).collect();
        let indexes: Vec<_> = self.indexes.iter().map(Index::encode).collect();
        encode_row(&[
            Value::Integer(self.id.into()),
            Value::Text(self.name.clone()),
            Value::Blob(encode_row(&columns)),
            encode_numbers(&self.primary_key),
            Value::Blob(encode_row(&indexes)),
        ])
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        Self::try_decode(bytes)?.ok_or(Error::CorruptRow("damaged table definition"))
    }

    /// Returns `None` if a field is missing or has an unexpected value.
    fn try_decode(bytes: &[u8]) -> Result<Option<Self>> {
        let row = Row::open(bytes)?;
        let (
            Some(Value::Integer(id)),
            Some(Value::Text(name)),
            Some(Value::Blob(column_list)),
            Some(Value::Blob(key_list)),
            Some(Value::Blob(index_list)),
        ) = (
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
        )
        else {
            return Ok(None);
        };
        let Ok(id) = u32::try_from(id) else {
            return Ok(None);
        };

        let mut columns = Vec::new();
        let list = Row::open(&column_list)?;
        for index in 0..list.len() {
            let Some(Value::Blob(column)) = list.get(index)? else {
                return Ok(None);
            };
            let Some(column) = Column::try_decode(&column)? else {
                return Ok(None);
            };
            columns.push(column);
        }

        let Some(primary_key) = decode_numbers(&key_list, columns.len())? else {
            return Ok(None);
        };
        let mut indexes = Vec::new();
        let list = Row::open(&index_list)?;
        for index in 0..list.len() {
            let Some(Value::Blob(index)) = list.get(index)? else {
                return Ok(None);
            };
            let Some(index) = Index::try_decode(&index, columns.len())? else {
                return Ok(None);
            };
            indexes.push(index);
        }
        Ok(Some(Self {
            id,
            name,
            columns,
            primary_key,
            indexes,
        }))
    }
}

impl Column {
    /// Returns the type as in CREATE TABLE.
    pub fn type_name(&self) -> String {
        match self.max_length {
            Some(max) => format!("VARCHAR({max})"),
            None => self.column_type.to_string(),
        }
    }

    /// Checks the length of a text. As the SQL standard says, spaces at the end that are
    /// too many are removed.
    pub(super) fn limit_length(&self, value: &mut Value) -> Result<()> {
        let (Some(max), Value::Text(text)) = (self.max_length, value) else {
            return Ok(());
        };
        // Each character has at least one byte, so most texts need no counting.
        if text.len() <= max as usize {
            return Ok(());
        }
        if let Some((end, _)) = text.char_indices().nth(max as usize) {
            if text[end..].contains(|c| c != ' ') {
                return Err(Error::TextTooLong {
                    column: self.name.clone(),
                    max,
                });
            }
            text.truncate(end);
        }
        Ok(())
    }

    fn encode(&self) -> Value {
        Value::Blob(encode_row(&[
            Value::Text(self.name.clone()),
            Value::Integer(self.column_type.code()),
            Value::Boolean(self.not_null),
            self.default.clone(),
            self.max_length
                .map_or(Value::Null, |max| Value::Integer(max.into())),
        ]))
    }

    fn try_decode(bytes: &[u8]) -> Result<Option<Self>> {
        let row = Row::open(bytes)?;
        let (
            Some(Value::Text(name)),
            Some(Value::Integer(code)),
            Some(Value::Boolean(not_null)),
            Some(default),
        ) = (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)
        else {
            return Ok(None);
        };
        let max_length = match row.get(4)? {
            // Tables from before there was a limit do not have this field.
            None | Some(Value::Null) => None,
            Some(Value::Integer(max)) => match u32::try_from(max) {
                Ok(max) => Some(max),
                Err(_) => return Ok(None),
            },
            Some(_) => return Ok(None),
        };
        Ok(Type::from_code(code).map(|column_type| Self {
            name,
            column_type,
            max_length,
            not_null,
            default,
        }))
    }
}

impl Index {
    fn encode(&self) -> Value {
        Value::Blob(encode_row(&[
            Value::Integer(self.id.into()),
            Value::Text(self.name.clone()),
            encode_numbers(&self.columns),
            Value::Boolean(self.unique),
        ]))
    }

    fn try_decode(bytes: &[u8], column_count: usize) -> Result<Option<Self>> {
        let row = Row::open(bytes)?;
        let (
            Some(Value::Integer(id)),
            Some(Value::Text(name)),
            Some(Value::Blob(columns)),
            Some(Value::Boolean(unique)),
        ) = (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)
        else {
            return Ok(None);
        };
        let columns = decode_numbers(&columns, column_count)?;
        let (Ok(id), Some(columns)) = (u32::try_from(id), columns) else {
            return Ok(None);
        };
        Ok(Some(Self {
            id,
            name,
            columns,
            unique,
        }))
    }
}

fn encode_numbers(numbers: &[usize]) -> Value {
    let numbers = numbers.iter();
    let values: Vec<_> = numbers.map(|n| Value::Integer(*n as i64)).collect();
    Value::Blob(encode_row(&values))
}

/// Returns `None` if a number is not below `limit`.
fn decode_numbers(bytes: &[u8], limit: usize) -> Result<Option<Vec<usize>>> {
    let list = Row::open(bytes)?;
    let mut numbers = Vec::new();
    for index in 0..list.len() {
        match list.get(index)? {
            Some(Value::Integer(number)) if (0..limit as i64).contains(&number) => {
                numbers.push(number as usize);
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(numbers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_from_before_there_was_a_limit_can_be_read() {
        let old = [
            Value::Text("name".into()),
            Value::Integer(Type::Text.code()),
            Value::Boolean(true),
            Value::Null,
        ];
        let mut column = Column::try_decode(&encode_row(&old)).unwrap().unwrap();
        assert_eq!((&*column.name, column.max_length), ("name", None));
        column.max_length = Some(64);
        let Value::Blob(new) = column.encode() else {
            panic!("not a blob");
        };
        assert_eq!(Column::try_decode(&new).unwrap(), Some(column));
    }
}
