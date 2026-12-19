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
}

impl Type {
    /// Returns the value as it is stored in a column of this type, or `None` if
    /// it has the wrong type. NULL fits every type.
    pub fn accept(self, value: Value) -> Option<Value> {
        match (self, value) {
            // Integers above 2^53 are rounded to the nearest real.
            (Type::Real, Value::Integer(value)) => Some(Value::Real(value as f64)),
            (Type::Boolean, value @ Value::Boolean(_))
            | (Type::Integer, value @ Value::Integer(_))
            | (Type::Real, value @ Value::Real(_))
            | (Type::Text, value @ Value::Text(_))
            | (Type::Blob, value @ Value::Blob(_))
            | (_, value @ Value::Null) => Some(value),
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
/// Table:    ID | name | list of columns | list of primary key column indexes
/// Column:   name | type | not null | default
/// ```
impl Table {
    pub(super) fn encode(&self) -> Vec<u8> {
        let columns: Vec<_> = self.columns.iter().map(Column::encode).collect();
        let key = self.primary_key.iter();
        let key: Vec<_> = key.map(|index| Value::Integer(*index as i64)).collect();
        encode_row(&[
            Value::Integer(self.id.into()),
            Value::Text(self.name.clone()),
            Value::Blob(encode_row(&columns)),
            Value::Blob(encode_row(&key)),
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
        ) = (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)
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

        let mut primary_key = Vec::new();
        let list = Row::open(&key_list)?;
        for index in 0..list.len() {
            match list.get(index)? {
                Some(Value::Integer(column)) if (0..columns.len() as i64).contains(&column) => {
                    primary_key.push(column as usize);
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(Self {
            id,
            name,
            columns,
            primary_key,
        }))
    }
}

impl Column {
    fn encode(&self) -> Value {
        Value::Blob(encode_row(&[
            Value::Text(self.name.clone()),
            Value::Integer(self.column_type.code()),
            Value::Boolean(self.not_null),
            self.default.clone(),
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
        Ok(Type::from_code(code).map(|column_type| Self {
            name,
            column_type,
            not_null,
            default,
        }))
    }
}
