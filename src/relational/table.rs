use std::{borrow::Cow, fmt};

use super::{Computed, Condition, Row, Value, encode_row};
use crate::{Error, Result, btree::Order, sql::Expression};

use super::{Date, Decimal, Json, Jsonb, MAX_DIGITS, MAX_SMALL_DIGITS, Rounding, Timestamp, Uuid};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Type {
    Boolean,
    /// BIGINT, with 64 bits. This is also the type of what is calculated with integers.
    Integer,
    /// INTEGER. Its values are the same as for `Integer`, but fit into 32 bits.
    Int32,
    /// SMALLINT, which fits into 16 bits.
    Int16,
    Real,
    Decimal,
    Text,
    /// A text without spaces at its end. Its values are the same as for `Text`.
    Character,
    Blob,
    Uuid,
    /// The text as it was written.
    Json,
    /// In the form that is the same for the same content.
    Jsonb,
    Timestamp,
    Date,
    /// TIMESTAMP WITH TIME ZONE. As in PostgreSQL, the zone is only used to find out the time
    /// in UTC, and then forgotten.
    Instant,
}

/// Whether the database gives a column its values: 1, 2, 3 and so on. Some can be left
/// out, but none is ever used again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Numbering {
    #[default]
    None,
    /// For rows that have no value for the column.
    IfMissing,
    /// For all rows. They cannot have another value.
    Always,
    /// The same as `IfMissing`, from a sequence as SERIAL or `DEFAULT nextval(...)` has it.
    /// The catalog shows a default then, and not an identity column.
    Serial,
}

/// What a new row gets if it has no value for a column.
#[derive(Clone, Debug, PartialEq)]
pub enum DefaultValue {
    Constant(Value),
    /// The time when the transaction started, or for a date its day.
    Now,
    /// Another one for each row.
    RandomUuid,
}

impl Default for DefaultValue {
    fn default() -> Self {
        Self::Constant(Value::Null)
    }
}

impl From<Value> for DefaultValue {
    fn from(value: Value) -> Self {
        Self::Constant(value)
    }
}

impl DefaultValue {
    /// Returns the value for a new row.
    pub fn value(&self, now: Timestamp) -> Result<Value> {
        Ok(match self {
            Self::Constant(value) => value.clone(),
            Self::Now => Value::Timestamp(now),
            Self::RandomUuid => Value::Uuid(Uuid::random()?),
        })
    }

    /// Returns the value for a row from before there was this column. It is not known when
    /// that was.
    pub(super) fn constant(&self) -> Value {
        match self {
            Self::Constant(value) => value.clone(),
            Self::Now | Self::RandomUuid => Value::Null,
        }
    }
}

/// Gives the columns of new rows their defaults.
pub struct Defaults {
    /// For each column, but NULL if it is another one for each row.
    values: Vec<Value>,
    /// The columns for which it is another one.
    random: Vec<usize>,
}

impl Defaults {
    pub fn new(table: &Table, now: Timestamp) -> Self {
        let columns = table.columns.iter().enumerate();
        let is_random = |column: &Column| column.default == DefaultValue::RandomUuid;
        let random = columns.filter(|(_, column)| is_random(column));
        let values = table.columns.iter().map(|column| match &column.default {
            DefaultValue::Now => Value::Timestamp(now),
            other => other.constant(),
        });
        Self {
            values: values.collect(),
            random: random.map(|(position, _)| position).collect(),
        }
    }

    /// Returns the value of one column for a new row.
    pub fn value(&self, position: usize) -> Result<Value> {
        match self.random.contains(&position) {
            true => Ok(Value::Uuid(Uuid::random()?)),
            false => Ok(self.values[position].clone()),
        }
    }

    /// Returns a new row. The columns in `given` get their values later.
    pub fn row(&self, given: &[usize]) -> Result<Vec<Value>> {
        let mut row = self.values.clone();
        for position in &self.random {
            if !given.contains(position) {
                row[*position] = self.value(*position)?;
            }
        }
        Ok(row)
    }
}

/// Which values of its type a column can have.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Size {
    #[default]
    Any,
    /// The most characters that a text can have.
    Characters(u32),
    /// How many digits a decimal number can have, and how many of them are after the point.
    /// Without this, each number of a column can have another scale.
    Digits { precision: u8, scale: u8 },
    /// How many digits after the second a time keeps, fewer than the 6 that it has without
    /// this, such as 3 for `TIMESTAMP(3)`.
    Fraction(u8),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    /// Empty for the hidden key of a table without a primary key. This is always the last
    /// column.
    pub name: String,
    pub column_type: Type,
    pub size: Size,
    pub not_null: bool,
    pub default: DefaultValue,
    /// Only the first column of the primary key can have numbers.
    pub numbering: Numbering,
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
    /// What the indexes have besides columns.
    pub computed: Vec<Computed>,
    pub foreign_keys: Vec<ForeignKey>,
    /// Names of the tables with a foreign key to this one, each only once.
    pub referenced_by: Vec<String>,
    /// Sorted by name, as PostgreSQL checks them in this order.
    pub checks: Vec<Check>,
}

/// What a new index has.
#[derive(Clone, Debug, PartialEq)]
pub enum KeyPart {
    /// The name of a column.
    Column(String),
    /// An expression as in SQL, without parentheses around it.
    Expression(String),
}

/// A condition that is not false for any row. Only the SQL layer can calculate it, so the
/// functions of `rows` do not check it.
#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub name: String,
    /// As in SQL, without parentheses around it.
    pub condition: String,
}

/// Says that there must be a row in another table, the parent, with the same values.
/// Rows with a NULL in one of the columns do not need a parent.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignKey {
    pub name: String,
    /// Indexes into the columns of the table.
    pub columns: Vec<usize>,
    /// Name of the other table, which can be the same one.
    pub parent: String,
    /// The column of the parent for each column. They are its primary key or have a
    /// unique index, maybe in another order.
    pub parent_columns: Vec<usize>,
    pub on_delete: OnDelete,
    /// What to do with the rows that need a row whose key changes: the same as for one that
    /// is deleted, where cascading changes their columns to its new key.
    pub on_update: OnDelete,
}

/// What to do with the rows that need a deleted row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OnDelete {
    /// It is an error if there still are some at the end of the statement.
    #[default]
    NoAction,
    /// Delete them too.
    Cascade,
    /// Set the columns of the foreign key to NULL.
    SetNull,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    /// The keys of all entries start with this.
    pub id: u32,
    pub name: String,
    /// Indexes into the columns of the table. From the number of its columns on, they are
    /// for its computed values. `Table::key_column` finds both.
    pub columns: Vec<usize>,
    /// How each of those columns is sorted.
    pub orders: Vec<Order>,
    /// No two rows can have the same values, unless one of them is NULL.
    pub unique: bool,
    /// Created for a foreign key, as no other index could find its rows.
    pub is_automatic: bool,
    /// Created by UNIQUE in a table, as a constraint. Only the catalog shows the difference
    /// to CREATE UNIQUE INDEX.
    pub is_constraint: bool,
    /// A partial index only has the rows for which this is true.
    pub condition: Option<Condition>,
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Type::Boolean => "BOOLEAN",
            Type::Integer => "BIGINT",
            Type::Int32 => "INTEGER",
            Type::Int16 => "SMALLINT",
            Type::Real => "REAL",
            Type::Decimal => "DECIMAL",
            Type::Text => "TEXT",
            Type::Character => "CHAR",
            Type::Blob => "BLOB",
            Type::Timestamp => "TIMESTAMP",
            Type::Date => "DATE",
            Type::Uuid => "UUID",
            Type::Json => "JSON",
            Type::Jsonb => "JSONB",
            Type::Instant => "TIMESTAMPTZ",
        })
    }
}

impl Type {
    pub fn is_integer(self) -> bool {
        matches!(self, Type::Integer | Type::Int32 | Type::Int16)
    }

    /// Returns whether an integer is not too large for this type of integers.
    pub fn fits(self, value: i64) -> bool {
        match self {
            Type::Int32 => i32::try_from(value).is_ok(),
            Type::Int16 => i16::try_from(value).is_ok(),
            _ => true,
        }
    }

    /// Returns the value as it is stored in a column of this type, or `None` if
    /// it has the wrong type. NULL fits every type.
    pub fn accept(self, value: Cow<'_, Value>) -> Option<Cow<'_, Value>> {
        match (self, &*value) {
            // Integers above 2^53 are rounded to the nearest real.
            (Type::Real, Value::Integer(value)) => Some(Cow::Owned(Value::Real(*value as f64))),
            (Type::Real, Value::Decimal(value)) => Some(Cow::Owned(Value::Real(value.to_real()))),
            // The column rounds these to its own scale.
            (Type::Decimal, Value::Integer(value)) => {
                Some(Cow::Owned(Value::Decimal(Decimal::new(*value, 0))))
            }
            (Type::Decimal, Value::Real(value)) => {
                Decimal::from_real(*value).map(|value| Cow::Owned(Value::Decimal(value)))
            }
            (Type::Timestamp, Value::Date(date)) => {
                Some(Cow::Owned(Value::Timestamp(date.start())))
            }
            (Type::Timestamp, Value::Instant(time)) => Some(Cow::Owned(Value::Timestamp(*time))),
            (Type::Instant, Value::Timestamp(time)) => Some(Cow::Owned(Value::Instant(*time))),
            (Type::Instant, Value::Date(date)) => Some(Cow::Owned(Value::Instant(date.start()))),
            // As in PostgreSQL, the time is lost.
            (Type::Date, Value::Timestamp(time) | Value::Instant(time)) => {
                Some(Cow::Owned(Value::Date(Date::from(*time))))
            }
            (Type::Boolean, Value::Boolean(_))
            | (Type::Integer | Type::Int32 | Type::Int16, Value::Integer(_))
            | (Type::Real, Value::Real(_))
            | (Type::Decimal, Value::Decimal(_))
            | (Type::Text | Type::Character, Value::Text(_))
            | (Type::Blob, Value::Blob(_))
            | (Type::Timestamp, Value::Timestamp(_))
            | (Type::Date, Value::Date(_))
            | (Type::Uuid, Value::Uuid(_))
            | (Type::Json, Value::Json(_))
            | (Type::Jsonb, Value::Jsonb(_))
            | (Type::Instant, Value::Instant(_))
            | (_, Value::Null) => Some(value),
            _ => None,
        }
    }

    /// Returns whether values can be compared, and so also be sorted and in a key.
    pub fn is_comparable(self) -> bool {
        !matches!(self, Type::Json | Type::Jsonb)
    }

    /// These numbers are stored, so they must never change.
    fn code(self) -> i64 {
        match self {
            Type::Boolean => 1,
            Type::Integer => 2,
            Type::Real => 3,
            Type::Text => 4,
            Type::Blob => 5,
            Type::Decimal => 6,
            Type::Character => 7,
            Type::Timestamp => 8,
            Type::Date => 9,
            Type::Instant => 10,
            Type::Int32 => 11,
            Type::Int16 => 12,
            Type::Uuid => 13,
            Type::Json => 14,
            Type::Jsonb => 15,
        }
    }

    fn from_code(code: i64) -> Option<Self> {
        let all = [
            Type::Boolean,
            Type::Integer,
            Type::Real,
            Type::Text,
            Type::Blob,
            Type::Decimal,
            Type::Character,
            Type::Timestamp,
            Type::Date,
            Type::Instant,
            Type::Int32,
            Type::Int16,
            Type::Uuid,
            Type::Json,
            Type::Jsonb,
        ];
        all.into_iter().find(|each| each.code() == code)
    }
}

/// Table definitions are stored with the same encoding as rows. Lists are rows
/// inside a blob. More fields can be added at the end of each later.
///
/// ```text
/// Table:    ID | name | list of columns | list of primary key column numbers
///           | list of indexes | list of foreign keys | list of referencing tables
///           | list with the name and then the condition of each check, if there are any
/// Column:   name | type | not null | default | most characters, or NULL | numbering
///           | default is the current time
/// Index:    ID | name | list of column numbers | unique | automatic
///           | list of the positions in the first list that are descending
///           A partial index has its condition in the place of "automatic". Older versions
///           refuse this, and would give wrong results if they did not know about it.
/// Foreign:  name | list of column numbers | parent | list of its column numbers
///           | on delete
/// ```
impl Table {
    /// Returns the positions of columns by name. Each can be used only once.
    pub fn positions<N: AsRef<str>>(&self, names: &[N]) -> Result<Vec<usize>> {
        let names: Vec<_> = names.iter().map(AsRef::as_ref).collect();
        super::catalog::find_columns(&self.columns, &names)
    }

    /// Returns the columns that users can see.
    pub fn visible_columns(&self) -> &[Column] {
        match self.columns.split_last() {
            Some((last, others)) if last.is_hidden() => others,
            _ => &self.columns,
        }
    }

    /// Returns whether a foreign key or a check has this name.
    pub fn has_constraint(&self, name: &str) -> bool {
        let foreign_keys = self.foreign_keys.iter().map(|each| &each.name);
        let mut names = foreign_keys.chain(self.checks.iter().map(|each| &each.name));
        names.any(|each| each.eq_ignore_ascii_case(name))
    }

    /// Returns the table as it is read from its stored form, which binds the expressions and
    /// conditions of indexes to its columns again. Needed after columns changed.
    pub(super) fn rebind(&self) -> Result<Table> {
        Table::decode(&self.encode())
    }

    /// Changes the SQL texts of checks, and of the expressions and conditions of indexes.
    pub(super) fn change_texts(&mut self, change: impl Fn(&str) -> Result<String>) -> Result<()> {
        for check in &mut self.checks {
            check.condition = change(&check.condition)?;
        }
        let texts = self.computed.iter().map(|each| change(each.text()));
        let texts: Vec<_> = texts.collect::<Result<_>>()?;
        let computed = texts.into_iter().map(|text| Computed::new(text, self));
        self.computed = computed.collect::<Result<_>>()?;
        for position in 0..self.indexes.len() {
            if let Some(condition) = &self.indexes[position].condition {
                let condition = Condition::new(change(condition.text())?, self)?;
                self.indexes[position].condition = Some(condition);
            }
        }
        Ok(())
    }

    /// Returns the column at a position in an index, or what a computed value would be as a
    /// column.
    #[inline]
    pub fn key_column(&self, position: usize) -> &Column {
        match self.columns.get(position) {
            Some(column) => column,
            None => self.computed[position - self.columns.len()].column(),
        }
    }

    /// Returns the name of a column or expression on one line, to show it.
    pub(crate) fn key_name(&self, position: usize) -> String {
        let words = self.key_column(position).name.split('\n').map(str::trim);
        words.collect::<Vec<_>>().join(" ")
    }

    /// Returns the position that an expression has in indexes, if it is a column or one of
    /// them could have it.
    pub(crate) fn position_of(&self, expression: &Expression) -> Option<usize> {
        if let Expression::Column(column) = expression {
            return Some(*column);
        }
        let mut computed = self.computed.iter();
        let found = computed.position(|each| each.expression() == expression);
        found.map(|position| self.columns.len() + position)
    }

    /// Returns the position for an index of the expression with this text.
    pub(super) fn add_computed(&mut self, text: String) -> Result<usize> {
        let new = Computed::new(text, self)?;
        if let Some(position) = self.position_of(new.expression()) {
            return Ok(position);
        }
        self.computed.push(new);
        Ok(self.columns.len() + self.computed.len() - 1)
    }

    /// Returns the column that gets numbers from the database, if there is one.
    pub fn numbered_column(&self) -> Option<&Column> {
        let first = &self.columns[*self.primary_key.first()?];
        (first.numbering != Numbering::None).then_some(first)
    }

    /// Returns how to find rows by the values of these columns, in any order: the primary
    /// key (`None`) or an index that starts with them.
    pub fn access_by(&self, columns: &[usize]) -> Option<Option<&Index>> {
        let is_start = |key: &[usize]| {
            let start = key.get(..columns.len());
            start.is_some_and(|start| columns.iter().all(|column| start.contains(column)))
        };
        if is_start(&self.primary_key) {
            return Some(None);
        }
        let mut indexes = self.whole_indexes();
        indexes.find(|index| is_start(&index.columns)).map(Some)
    }

    /// Returns the indexes that have all rows.
    pub(super) fn whole_indexes(&self) -> impl Iterator<Item = &Index> {
        let indexes = self.indexes.iter();
        indexes.filter(|index| index.condition.is_none())
    }

    /// Returns whether no two rows can have the same values in these columns.
    pub fn is_unique(&self, columns: &[usize]) -> bool {
        let is_same = |key: &[usize]| {
            key.len() == columns.len() && columns.iter().all(|column| key.contains(column))
        };
        let mut indexes = self.whole_indexes();
        is_same(&self.primary_key) || indexes.any(|index| index.unique && is_same(&index.columns))
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let columns: Vec<_> = self.columns.iter().map(Column::encode).collect();
        let indexes = self.indexes.iter().map(|index| index.encode(self));
        let indexes: Vec<_> = indexes.collect();
        let foreign_keys = self.foreign_keys.iter().map(ForeignKey::encode);
        let foreign_keys: Vec<_> = foreign_keys.collect();
        let referenced_by = self.referenced_by.iter().cloned().map(Value::Text);
        let referenced_by: Vec<_> = referenced_by.collect();
        let mut fields = vec![
            Value::Integer(self.id.into()),
            Value::Text(self.name.clone()),
            Value::Blob(encode_row(&columns)),
            encode_numbers(&self.primary_key),
            Value::Blob(encode_row(&indexes)),
            Value::Blob(encode_row(&foreign_keys)),
            Value::Blob(encode_row(&referenced_by)),
        ];
        if !self.checks.is_empty() {
            let checks = self.checks.iter();
            let texts = checks.flat_map(|check| [&check.name, &check.condition]);
            let texts: Vec<_> = texts.cloned().map(Value::Text).collect();
            fields.push(Value::Blob(encode_row(&texts)));
        }
        encode_row(&fields)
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
        let (mut indexes, mut texts) = (Vec::new(), Vec::new());
        let list = Row::open(&index_list)?;
        for index in 0..list.len() {
            let Some(Value::Blob(index)) = list.get(index)? else {
                return Ok(None);
            };
            let Some((index, own_texts)) = Index::try_decode(&index, columns.len())? else {
                return Ok(None);
            };
            indexes.push(index);
            texts.push(own_texts);
        }

        // Tables from before there were foreign keys do not have these fields.
        let (mut foreign_keys, mut referenced_by) = (Vec::new(), Vec::new());
        if let Some(list) = row.get(5)? {
            let Value::Blob(list) = list else {
                return Ok(None);
            };
            let list = Row::open(&list)?;
            for index in 0..list.len() {
                let Some(Value::Blob(foreign_key)) = list.get(index)? else {
                    return Ok(None);
                };
                let Some(foreign_key) = ForeignKey::try_decode(&foreign_key, columns.len())? else {
                    return Ok(None);
                };
                foreign_keys.push(foreign_key);
            }
        }
        if let Some(list) = row.get(6)? {
            let Value::Blob(list) = list else {
                return Ok(None);
            };
            let list = Row::open(&list)?;
            for index in 0..list.len() {
                let Some(Value::Text(name)) = list.get(index)? else {
                    return Ok(None);
                };
                referenced_by.push(name);
            }
        }
        let mut checks = Vec::new();
        if let Some(list) = row.get(7)? {
            let Value::Blob(list) = list else {
                return Ok(None);
            };
            let list = Row::open(&list)?;
            for index in (0..list.len()).step_by(2) {
                let (Some(Value::Text(name)), Some(Value::Text(condition))) =
                    (list.get(index)?, list.get(index + 1)?)
                else {
                    return Ok(None);
                };
                checks.push(Check { name, condition });
            }
        }
        let mut table = Self {
            id,
            name,
            columns,
            primary_key,
            indexes,
            computed: Vec::new(),
            foreign_keys,
            referenced_by,
            checks,
        };
        for (
            position,
            IndexTexts {
                condition,
                computed,
            },
        ) in texts.into_iter().enumerate()
        {
            let first = table.columns.len();
            let computed = computed.into_iter().map(|text| table.add_computed(text));
            let computed = computed.collect::<Result<Vec<_>>>()?;
            for column in &mut table.indexes[position].columns {
                if *column >= first {
                    *column = computed[*column - first];
                }
            }
            if let Some(text) = condition {
                table.indexes[position].condition = Some(Condition::new(text, &table)?);
            }
        }
        Ok(Some(table))
    }
}

/// Removes the spaces at the end, which mean nothing in a CHAR.
pub(crate) fn remove_spaces(text: &mut String) {
    text.truncate(text.trim_end_matches(' ').len());
}

impl Column {
    /// The key of a table without a primary key.
    pub(crate) fn hidden_key() -> Self {
        Self {
            name: String::new(),
            column_type: Type::Integer,
            size: Size::Any,
            not_null: true,
            default: DefaultValue::default(),
            numbering: Numbering::Always,
        }
    }

    pub fn is_hidden(&self) -> bool {
        self.name.is_empty()
    }

    /// Returns whether users mean this column by `name`.
    pub fn is_called(&self, name: &str) -> bool {
        !self.is_hidden() && self.name.eq_ignore_ascii_case(name)
    }

    /// Returns the type as in CREATE TABLE.
    pub fn type_name(&self) -> String {
        match self.size {
            Size::Any => self.column_type.to_string(),
            Size::Characters(max) if self.column_type == Type::Character => {
                format!("CHAR({max})")
            }
            Size::Characters(max) => format!("VARCHAR({max})"),
            Size::Digits { precision, scale } => format!("DECIMAL({precision}, {scale})"),
            Size::Fraction(digits) if self.column_type == Type::Instant => {
                format!("TIMESTAMPTZ({digits})")
            }
            Size::Fraction(digits) => format!("TIMESTAMP({digits})"),
        }
    }

    /// Returns the value as the column stores it.
    pub(crate) fn stored(&self, value: Value) -> Result<Value> {
        let mut value = self.accept(Cow::Owned(value))?.into_owned();
        self.fit(&mut value)?;
        Ok(value)
    }

    /// Returns the value with the type of the column.
    pub(super) fn accept<'v>(&self, value: Cow<'v, Value>) -> Result<Cow<'v, Value>> {
        let is_real = matches!(*value, Value::Real(_));
        let accepted = self.column_type.accept(value);
        accepted.ok_or_else(|| match is_real && self.column_type == Type::Decimal {
            true => self.too_large(),
            false => Error::WrongType(self.name.clone()),
        })
    }

    /// Returns the value as it is in a key. Fails if it is not a value that the column can
    /// have, as rounding it would find other rows. For the same reason, spaces at the end
    /// stay, also for CHAR.
    pub(super) fn accept_key<'v>(&self, value: Cow<'v, Value>) -> Result<Cow<'v, Value>> {
        if let (Type::Date, Value::Timestamp(time) | Value::Instant(time)) =
            (self.column_type, &*value)
            && Date::from(*time).start() != *time
        {
            return Err(Error::WrongType(self.name.clone()));
        }
        let value = self.accept(value)?;
        if let Value::Decimal(number) = &*value {
            let number = match self.size {
                Size::Digits { scale, .. } => number.with_scale(scale),
                _ => Some(*number),
            };
            let mut number = number.ok_or_else(|| Error::WrongType(self.name.clone()))?;
            if self.is_free() {
                number = number.as_free();
            } else if number.small_digits().is_none() {
                // Its key would be of another kind, which has another order.
                return Err(Error::WrongType(self.name.clone()));
            }
            return Ok(Cow::Owned(Value::Decimal(number)));
        }
        Ok(value)
    }

    fn too_large(&self) -> Error {
        Error::NumberTooLarge {
            column: self.name.clone(),
            allowed: self.type_name(),
        }
    }

    /// Returns the value for what is in a row, which has only integers for some types.
    pub(super) fn read(&self, value: Value) -> Value {
        match (self.size, value) {
            (Size::Digits { scale, .. }, Value::Integer(digits)) => {
                Value::Decimal(Decimal::new(digits, scale))
            }
            (_, Value::Blob(bytes)) if self.column_type == Type::Decimal => {
                Value::Decimal(Decimal::from_stored_bytes(&bytes).unwrap_or(Decimal::new(0, 0)))
            }
            (_, Value::Integer(micros)) if self.column_type == Type::Timestamp => {
                Value::Timestamp(Timestamp::stored(micros))
            }
            (_, Value::Integer(micros)) if self.column_type == Type::Instant => {
                Value::Instant(Timestamp::stored(micros))
            }
            (_, Value::Integer(days)) if self.column_type == Type::Date => {
                Value::Date(Date::stored(days))
            }
            (_, Value::Blob(bytes)) if self.column_type == Type::Uuid => {
                // It was checked when the row was written.
                Value::Uuid(Uuid(bytes.try_into().unwrap_or_default()))
            }
            (_, Value::Text(text)) if self.column_type == Type::Json => {
                Value::Json(Json::stored(text))
            }
            (_, Value::Text(text)) if self.column_type == Type::Jsonb => {
                Value::Jsonb(Jsonb::stored(text))
            }
            (_, value) => value,
        }
    }

    /// Returns the value for what is in a key.
    #[inline]
    pub(super) fn read_key(&self, value: Value) -> Value {
        match (self.size, value) {
            // The key has no zeros at the end.
            (Size::Digits { scale, .. }, Value::Decimal(number)) if number.is_free() => {
                Value::Decimal(number.with_scale(scale).unwrap_or(number).as_free())
            }
            (_, value) => value,
        }
    }

    /// Returns whether this has numbers with more digits than an integer, or with different
    /// scales.
    pub(super) fn is_free(&self) -> bool {
        match self.size {
            Size::Digits { precision, .. } => precision > MAX_SMALL_DIGITS,
            _ => self.column_type == Type::Decimal,
        }
    }

    /// Checks the length of a text. As the SQL standard says, spaces at the end that are
    /// too many are removed, and for CHAR all of them. Decimal numbers are rounded.
    pub(super) fn fit(&self, value: &mut Value) -> Result<()> {
        if let (Type::Character, Value::Text(text)) = (self.column_type, &mut *value) {
            remove_spaces(text);
        }
        if let Value::Integer(number) = value
            && !self.column_type.fits(*number)
        {
            return Err(self.too_large());
        }
        let (max, text) = match (self.size, value) {
            (Size::Characters(max), Value::Text(text)) => (max, text),
            (Size::Digits { precision, scale }, Value::Decimal(number)) => {
                let digits = number.at_scale(scale, Rounding::Nearest);
                if digits.unsigned_abs() >= 10_u128.pow(precision.into()) {
                    return Err(self.too_large());
                }
                *number = Decimal::new(digits, scale);
                if precision > MAX_SMALL_DIGITS {
                    *number = number.as_free();
                }
                return Ok(());
            }
            (Size::Any, Value::Decimal(number)) => {
                *number = number.as_free();
                return Ok(());
            }
            // Rounded as in PostgreSQL, a half away from zero.
            (Size::Fraction(digits), Value::Timestamp(time) | Value::Instant(time)) => {
                let rounded = time.rounded(digits);
                *time = rounded.ok_or_else(|| Error::WrongType(self.name.clone()))?;
                return Ok(());
            }
            _ => return Ok(()),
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
            self.default.constant(),
            match self.size {
                Size::Any => Value::Null,
                Size::Characters(max) => Value::Integer(max.into()),
                Size::Digits { precision, scale } => {
                    Value::Integer(i64::from(precision) << 8 | i64::from(scale))
                }
                Size::Fraction(digits) => Value::Integer(digits.into()),
            },
            Value::Integer(match self.numbering {
                Numbering::None => 0,
                Numbering::IfMissing => 1,
                Numbering::Always => 2,
                Numbering::Serial => 3,
            }),
            match self.default {
                DefaultValue::Constant(_) => Value::Boolean(false),
                DefaultValue::Now => Value::Boolean(true),
                DefaultValue::RandomUuid => Value::Integer(1),
            },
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
        let Some(column_type) = Type::from_code(code) else {
            return Ok(None);
        };
        let size = match (column_type, row.get(4)?) {
            (Type::Decimal, Some(Value::Integer(size @ 0..0x10000))) => Size::Digits {
                precision: (size >> 8) as u8,
                scale: size as u8,
            },
            // Tables from before there was a limit do not have this field.
            (Type::Text | Type::Character, Some(Value::Integer(max))) => match u32::try_from(max) {
                Ok(max) => Size::Characters(max),
                Err(_) => return Ok(None),
            },
            (Type::Timestamp | Type::Instant, Some(Value::Integer(digits @ 0..=5))) => {
                Size::Fraction(digits as u8)
            }
            (_, None | Some(Value::Null)) => Size::Any,
            _ => return Ok(None),
        };
        if let Size::Digits { precision, scale } = size
            && (precision > MAX_DIGITS || scale > precision)
        {
            return Ok(None);
        }
        let numbering = match row.get(5)? {
            None | Some(Value::Integer(0)) => Numbering::None,
            Some(Value::Integer(1)) => Numbering::IfMissing,
            Some(Value::Integer(2)) => Numbering::Always,
            Some(Value::Integer(3)) => Numbering::Serial,
            Some(_) => return Ok(None),
        };
        let mut column = Self {
            name,
            column_type,
            size,
            not_null,
            default: DefaultValue::Now,
            numbering,
        };
        // Tables from before there was this default do not have this field.
        column.default = match row.get(6)? {
            Some(Value::Boolean(true)) => DefaultValue::Now,
            Some(Value::Integer(1)) => DefaultValue::RandomUuid,
            None | Some(Value::Boolean(false)) => column.read(default).into(),
            Some(_) => return Ok(None),
        };
        Ok(Some(column))
    }
}

/// The parts of an index that are SQL.
struct IndexTexts {
    condition: Option<String>,
    computed: Vec<String>,
}

impl Index {
    /// Returns all columns that an entry depends on, besides the primary key.
    pub(super) fn used_columns<'t>(&'t self, table: &'t Table) -> impl Iterator<Item = &'t usize> {
        let condition = self.condition.iter();
        let columns = self.columns.iter();
        let columns = columns.flat_map(|column| match column.checked_sub(table.columns.len()) {
            Some(computed) => table.computed[computed].columns(),
            None => std::slice::from_ref(column),
        });
        columns.chain(condition.flat_map(|condition| condition.columns()))
    }

    /// Returns the computed values of its entry for a row, in the order of its columns.
    pub(super) fn computed_values(&self, table: &Table, row: &[Value]) -> Result<Vec<Value>> {
        let computed = self.columns.iter();
        let computed = computed.filter_map(|column| column.checked_sub(table.columns.len()));
        computed
            .map(|position| table.computed[position].value(row))
            .collect()
    }

    /// Returns the values of its entry for a row, where `computed` is from `computed_values`.
    #[inline]
    pub(super) fn values_of<'v>(
        &'v self,
        row: &'v [Value],
        computed: &'v [Value],
    ) -> impl Iterator<Item = &'v Value> + Clone {
        let mut computed = computed.iter();
        self.columns
            .iter()
            .filter_map(move |column| match row.get(*column) {
                Some(value) => Some(value),
                None => computed.next(),
            })
    }

    fn encode(&self, table: &Table) -> Value {
        // Each index has its own list of expressions, so they are counted anew.
        let first = table.columns.len();
        let mut texts = Vec::new();
        let columns = self
            .columns
            .iter()
            .map(|column| match column.checked_sub(first) {
                Some(computed) => {
                    texts.push(Value::Text(table.computed[computed].text().to_owned()));
                    first + texts.len() - 1
                }
                None => *column,
            });
        let columns: Vec<_> = columns.collect();
        let orders = self.orders.iter().enumerate();
        let descending = orders.filter(|(_, order)| **order == Order::Descending);
        let descending = descending.map(|(position, _)| position);
        let mut fields = vec![
            Value::Integer(self.id.into()),
            Value::Text(self.name.clone()),
            encode_numbers(&columns),
            Value::Boolean(self.unique),
            match &self.condition {
                Some(condition) => Value::Text(condition.text().to_owned()),
                None => Value::Boolean(self.is_automatic),
            },
            encode_numbers(&descending.collect::<Vec<_>>()),
        ];
        match texts.is_empty() {
            false => fields.push(Value::Blob(encode_row(&texts))),
            true if self.is_constraint => fields.push(Value::Null),
            true => {}
        }
        // Indexes from before there were constraints do not have this.
        if self.is_constraint {
            fields.push(Value::Boolean(true));
        }
        Value::Blob(encode_row(&fields))
    }

    /// Also returns its texts, which are only read when the table is known. Until then, its
    /// columns count its own expressions.
    fn try_decode(bytes: &[u8], column_count: usize) -> Result<Option<(Self, IndexTexts)>> {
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
        let mut computed = Vec::new();
        if let Some(list) = row.get(6)?.filter(|list| *list != Value::Null) {
            let Value::Blob(list) = list else {
                return Ok(None);
            };
            let list = Row::open(&list)?;
            for index in 0..list.len() {
                let Some(Value::Text(text)) = list.get(index)? else {
                    return Ok(None);
                };
                computed.push(text);
            }
        }
        let columns = decode_numbers(&columns, column_count + computed.len())?;
        let (Ok(id), Some(columns)) = (u32::try_from(id), columns) else {
            return Ok(None);
        };
        let (is_automatic, condition) = match row.get(4)? {
            None => (false, None),
            Some(Value::Boolean(is_automatic)) => (is_automatic, None),
            Some(Value::Text(condition)) => (false, Some(condition)),
            Some(_) => return Ok(None),
        };
        let mut orders = vec![Order::Ascending; columns.len()];
        // Indexes from before there were descending ones do not have this.
        match row.get(5)? {
            None => {}
            Some(Value::Blob(descending)) => {
                let Some(descending) = decode_numbers(&descending, columns.len())? else {
                    return Ok(None);
                };
                for position in descending {
                    orders[position] = Order::Descending;
                }
            }
            Some(_) => return Ok(None),
        }
        let is_constraint = match row.get(7)? {
            None => false,
            Some(Value::Boolean(is_constraint)) => is_constraint,
            Some(_) => return Ok(None),
        };
        let index = Self {
            id,
            name,
            columns,
            orders,
            unique,
            is_automatic,
            is_constraint,
            condition: None,
        };
        Ok(Some((
            index,
            IndexTexts {
                condition,
                computed,
            },
        )))
    }
}

impl OnDelete {
    fn code(self) -> i64 {
        match self {
            OnDelete::NoAction => 0,
            OnDelete::Cascade => 1,
            OnDelete::SetNull => 2,
        }
    }

    fn from_code(code: i64) -> Option<Self> {
        Some(match code {
            0 => OnDelete::NoAction,
            1 => OnDelete::Cascade,
            2 => OnDelete::SetNull,
            _ => return None,
        })
    }
}

impl ForeignKey {
    /// Returns whether this is a foreign key to the table.
    pub fn is_to(&self, table: &Table) -> bool {
        self.parent.eq_ignore_ascii_case(&table.name)
    }

    fn encode(&self) -> Value {
        Value::Blob(encode_row(&[
            Value::Text(self.name.clone()),
            encode_numbers(&self.columns),
            Value::Text(self.parent.clone()),
            encode_numbers(&self.parent_columns),
            Value::Integer(self.on_delete.code()),
            Value::Integer(self.on_update.code()),
        ]))
    }

    fn try_decode(bytes: &[u8], column_count: usize) -> Result<Option<Self>> {
        let row = Row::open(bytes)?;
        let (
            Some(Value::Text(name)),
            Some(Value::Blob(columns)),
            Some(Value::Text(parent)),
            Some(Value::Blob(parent_columns)),
            Some(Value::Integer(on_delete)),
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
        // Who uses it checks it against the parent.
        let parent_columns = decode_numbers(&parent_columns, usize::from(u16::MAX))?;
        let (Some(columns), Some(parent_columns)) =
            (decode_numbers(&columns, column_count)?, parent_columns)
        else {
            return Ok(None);
        };
        let Some(on_delete) = OnDelete::from_code(on_delete) else {
            return Ok(None);
        };
        // Tables from before ON UPDATE do not have this field.
        let on_update = match row.get(5)? {
            None => Some(OnDelete::NoAction),
            Some(Value::Integer(code)) => OnDelete::from_code(code),
            Some(_) => None,
        };
        let Some(on_update) = on_update else {
            return Ok(None);
        };
        Ok(Some(Self {
            name,
            columns,
            parent,
            parent_columns,
            on_delete,
            on_update,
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
        assert_eq!((&*column.name, column.size), ("name", Size::Any));
        column.size = Size::Characters(64);
        let Value::Blob(new) = column.encode() else {
            panic!("not a blob");
        };
        assert_eq!(Column::try_decode(&new).unwrap(), Some(column));
    }
}
