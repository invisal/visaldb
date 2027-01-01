use std::{borrow::Cow, fmt};

use super::{
    Computed, Condition, Search, Trigger, UnknownFields, Value,
    fields::{DAMAGED, Fields, Writer, blob},
    queue::{self, Queue},
    series,
};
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

    /// Returns the value for every new row, or NULL if a row gets its own.
    fn constant(&self) -> Value {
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
    /// What a row from before there was this column has for it. Such a row is not written
    /// again. `ADD COLUMN` sets this once, from the default of that moment, and nothing
    /// changes it later: another default is only for new rows.
    pub missing: Value,
    /// Only the first column of the primary key can have numbers.
    pub numbering: Numbering,
    /// What a newer version has stored about it, see `fields`.
    pub unknown: UnknownFields,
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
    /// The full-text indexes. They are not in `indexes`, as a row has many entries in them,
    /// and nothing that an index is used for works with that.
    pub searches: Vec<Search>,
    /// What the indexes have besides columns.
    pub computed: Vec<Computed>,
    pub foreign_keys: Vec<ForeignKey>,
    /// Names of the tables with a foreign key to this one, each only once.
    pub referenced_by: Vec<String>,
    /// Sorted by name, as PostgreSQL checks them in this order.
    pub checks: Vec<Check>,
    /// Sorted by name, as PostgreSQL runs them in this order.
    pub triggers: Vec<Trigger>,
    /// What makes it a time series, see [`Series`].
    pub series: Option<Series>,
    /// What makes it a queue, see [`Queue`].
    pub queue: Option<Queue>,
    /// What a newer version has stored about it, see `fields`.
    pub unknown: UnknownFields,
}

/// What a table has that is a time series: rows are only added, and old ones are stored in
/// blocks. Its primary key is the hidden column, so recent rows are in the order of arrival.
#[derive(Clone, Debug, PartialEq)]
pub struct Series {
    /// The keys of all blocks start with this, as those of the recent rows with the ID of the
    /// table.
    pub blocks: u32,
    /// The column that says which series a row belongs to. Without one, the table is one
    /// series. It is a list, so that there can be several of them one day.
    pub columns: Vec<usize>,
    /// The column with the time of a row.
    pub time: usize,
    /// How long rows are kept. Without it, forever.
    pub keep: Option<series::Keep>,
    /// Rows from before this time are not there, however long rows are kept. It is set
    /// when `keep` changes, see `Series::set_keep`.
    pub floor: Option<Timestamp>,
    pub unknown: UnknownFields,
}

impl Series {
    fn encode(&self) -> Value {
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, Value::Integer(self.blocks.into()));
        fields.add(1, Value::Integer(self.time as i64));
        fields.add_numbers(2, self.columns.iter().copied());
        if let Some(keep) = self.keep {
            let (count, unit) = keep.stored();
            fields.add(3, Value::Integer(count));
            fields.add(4, Value::Integer(unit));
        }
        if let Some(floor) = self.floor {
            fields.add(5, Value::Integer(floor.micros()));
        }
        Value::Blob(fields.finish())
    }

    fn decode(bytes: &[u8], column_count: usize, table: &str) -> Result<Self> {
        let mut fields = Fields::open(bytes)?;
        let blocks = fields.integer(0)?.ok_or(DAMAGED)?;
        let time = fields.integer(1)?.ok_or(DAMAGED)?;
        let columns = fields.numbers(2, column_count)?;
        let keep = match (fields.integer(3)?, fields.integer(4)?) {
            (None, None) => None,
            (Some(count), Some(unit)) => {
                Some(series::Keep::from_stored(count, unit).ok_or(DAMAGED)?)
            }
            _ => return Err(DAMAGED),
        };
        let floor = match fields.integer(5)? {
            Some(micros) => Some(Timestamp::new(micros).ok_or(DAMAGED)?),
            None => None,
        };
        let unknown = fields.finish(table)?;
        let time = usize::try_from(time).map_err(|_| DAMAGED)?;
        if time >= column_count || columns.contains(&time) {
            return Err(DAMAGED);
        }
        Ok(Self {
            blocks: u32::try_from(blocks).map_err(|_| DAMAGED)?,
            columns,
            time,
            keep,
            floor,
            unknown,
        })
    }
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
    /// What a newer version has stored about it, see `fields`.
    pub unknown: UnknownFields,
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
    /// What a newer version has stored about it, see `fields`.
    pub unknown: UnknownFields,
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

#[derive(Clone, Debug, Default, PartialEq)]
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
    /// What a newer version has stored about it, see `fields`.
    pub unknown: UnknownFields,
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

/// Definitions are stored as numbered fields, see `fields`. "If" says when a field is there.
/// A new field gets the next number, or one from 1000 on if older versions can ignore it.
/// `table/tests.rs` then gets a saved definition that has it.
///
/// ```text
/// Table:    0 ID | 1 name | 2 list of columns | 3 list of primary key column numbers
///           | 4 list of indexes | 5 list of foreign keys | 6 list of referencing tables
///           | 7 list of checks | 8 list of triggers, each if there are any
///           | 9 what makes it a time series, if it is one
///           | 10 list of full-text indexes, if any, see `Search::encode`
///           | 11 what makes it a queue, if it is one, see `Queue::encode`
/// Column:   0 name | 1 type | 2 true if not null | 3 default if it is a constant but not NULL
///           | 4 size, see `Size::code`, if limited | 5 numbering, if it has numbers
///           | 6 kind of default if it is not a constant: 1 time, 2 random UUID
///           | 7 what rows from before the column have for it, if not NULL
/// Index:    0 ID | 1 name | 2 list of column numbers | 3 true if unique
///           | 4 true if automatic
///           | 5 list of the positions in the first list that are descending, if any
///           | 6 list of the texts of expressions, if any | 7 true if a constraint
///           | 8 condition, if partial
/// Foreign:  0 name | 1 list of column numbers | 2 parent | 3 list of its column numbers
///           | 4 on delete | 5 on update, each if there is an action
/// Check:    0 name | 1 condition
/// Trigger:  0 name | 1 function | 2 timing: 1 if before | 3 true if for each row
///           | 4 events: 1 insert + 2 update + 4 delete
///           | 5 list of the column numbers of UPDATE OF, if any | 6 condition, if any
///           | 7 list of arguments, if any | 8 true if disabled
/// ```
impl Table {
    /// Fails if this is a time series, which cannot do `what`, such as "have an index".
    pub fn refuse_series(&self, what: &str) -> Result<()> {
        match self.series {
            Some(_) => Err(Error::InvalidTable(format!(
                "{} is a time series, which cannot {what}",
                self.name
            ))),
            None => Ok(()),
        }
    }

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
        for position in 0..self.searches.len() {
            self.searches[position] = self.searches[position].rebound(self)?;
        }
        Ok(())
    }

    /// Returns the IDs of everything that has entries for the rows: the indexes of both
    /// kinds.
    pub(super) fn entry_ids(&self) -> impl Iterator<Item = u32> {
        let indexes = self.indexes.iter().map(|index| index.id);
        indexes.chain(self.searches.iter().map(|search| search.index.id))
    }

    /// Returns the positions of the columns and computed values of all indexes, of both
    /// kinds, to change them when the columns of the table move.
    pub(super) fn index_columns_mut(&mut self) -> impl Iterator<Item = &mut usize> {
        let indexes = self.indexes.iter_mut();
        let searches = self.searches.iter_mut().map(|search| &mut search.index);
        indexes.chain(searches).flat_map(|index| &mut index.columns)
    }

    /// Returns the name of each index, of both kinds.
    pub(super) fn index_names(&self) -> impl Iterator<Item = &str> {
        let indexes = self.indexes.iter().map(|index| index.name.as_str());
        indexes.chain(
            self.searches
                .iter()
                .map(|search| search.index.name.as_str()),
        )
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
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, Value::Integer(self.id.into()));
        fields.add(1, Value::Text(self.name.clone()));
        fields.add_list(2, self.columns.iter().map(Column::encode));
        fields.add_numbers(3, self.primary_key.iter().copied());
        fields.add_list(4, self.indexes.iter().map(|index| index.encode(self)));
        fields.add_list(5, self.foreign_keys.iter().map(ForeignKey::encode));
        fields.add_list(6, self.referenced_by.iter().cloned().map(Value::Text));
        fields.add_list(7, self.checks.iter().map(Check::encode));
        fields.add_list(8, self.triggers.iter().map(Trigger::encode));
        if let Some(series) = &self.series {
            fields.add(9, series.encode());
        }
        // An older version cannot keep these indexes right, so it must not know the table.
        fields.add_list(10, self.searches.iter().map(|search| search.encode(self)));
        if let Some(queue) = &self.queue {
            fields.add(11, queue.encode());
        }
        fields.finish()
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut fields = Fields::open(bytes)?;
        let id = fields.integer(0)?.ok_or(DAMAGED)?;
        let name = fields.text(1)?.ok_or(DAMAGED)?;
        let columns = fields.list(2)?;
        let primary_key = fields.numbers(3, columns.len())?;
        let (index_list, foreign_keys) = (fields.list(4)?, fields.list(5)?);
        let (referenced_by, checks) = (fields.texts(6)?, fields.list(7)?);
        let triggers = fields.list(8)?;
        let series = fields.take(9);
        let search_list = fields.list(10)?;
        let queue = fields.take(11);
        // Before the parts, as they can have what only makes sense with an unknown field.
        let unknown = fields.finish(&name)?;
        if primary_key.is_empty() {
            return Err(DAMAGED);
        }

        let columns = columns.into_iter();
        let columns = columns.map(|column| Column::decode(&blob(column)?, &name));
        let columns: Vec<_> = columns.collect::<Result<_>>()?;
        let (mut indexes, mut texts) = (Vec::new(), Vec::new());
        for index in index_list {
            let (index, own_texts) = Index::decode(&blob(index)?, columns.len(), &name)?;
            indexes.push(index);
            texts.push(own_texts);
        }
        let foreign_keys = foreign_keys.into_iter();
        let foreign_keys =
            foreign_keys.map(|key| ForeignKey::decode(&blob(key)?, columns.len(), &name));
        let foreign_keys = foreign_keys.collect::<Result<_>>()?;
        let checks = checks.into_iter();
        let checks = checks.map(|check| Check::decode(&blob(check)?, &name));
        let checks = checks.collect::<Result<_>>()?;
        let triggers = triggers.into_iter();
        let triggers =
            triggers.map(|trigger| Trigger::decode(&blob(trigger)?, columns.len(), &name));
        let triggers = triggers.collect::<Result<_>>()?;
        let series = series.map(|series| Series::decode(&blob(series)?, columns.len(), &name));
        let series = series.transpose()?;
        // The rows of a time series are found by their number, and by nothing else.
        if series.is_some() && !(primary_key.len() == 1 && columns[primary_key[0]].is_hidden()) {
            return Err(DAMAGED);
        }
        let queue = queue.map(|queue| Queue::decode(&blob(queue)?, &name));
        let queue = queue.transpose()?;
        // The messages of a queue are found by these columns, at these places.
        if queue.is_some() && !queue::is_valid(&columns, &primary_key) {
            return Err(DAMAGED);
        }
        let mut table = Self {
            id: u32::try_from(id).map_err(|_| DAMAGED)?,
            name,
            columns,
            primary_key,
            indexes,
            searches: Vec::new(),
            computed: Vec::new(),
            foreign_keys,
            referenced_by,
            checks,
            triggers,
            series,
            queue,
            unknown,
        };
        for (position, texts) in texts.into_iter().enumerate() {
            let mut index = std::mem::take(&mut table.indexes[position]);
            table.bind_index(&mut index, texts)?;
            table.indexes[position] = index;
        }
        for search in search_list {
            let (mut index, texts, rules, unknown) =
                Search::decode(&blob(search)?, table.columns.len(), &table.name)?;
            table.bind_index(&mut index, texts)?;
            let search = Search::new(index, &table, rules, unknown)?;
            table.searches.push(search);
        }
        Ok(table)
    }

    /// Gives an index that was just read its computed values and its condition.
    fn bind_index(&mut self, index: &mut Index, texts: IndexTexts) -> Result<()> {
        let first = self.columns.len();
        let computed = texts.computed.into_iter();
        let computed = computed.map(|text| self.add_computed(text));
        let computed = computed.collect::<Result<Vec<_>>>()?;
        for column in &mut index.columns {
            if *column >= first {
                *column = computed[*column - first];
            }
        }
        if let Some(text) = texts.condition {
            index.condition = Some(Condition::new(text, self)?);
        }
        Ok(())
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
            missing: Value::Null,
            numbering: Numbering::Always,
            unknown: UnknownFields::default(),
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
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, Value::Text(self.name.clone()));
        fields.add(1, Value::Integer(self.column_type.code()));
        fields.add_flag(2, self.not_null);
        match &self.default {
            DefaultValue::Constant(Value::Null) => {}
            DefaultValue::Constant(value) => fields.add(3, value.clone()),
            DefaultValue::Now => fields.add(6, Value::Integer(1)),
            DefaultValue::RandomUuid => fields.add(6, Value::Integer(2)),
        }
        if let Some(size) = self.size.code() {
            fields.add(4, Value::Integer(size));
        }
        let numbering = match self.numbering {
            Numbering::None => None,
            Numbering::IfMissing => Some(1),
            Numbering::Always => Some(2),
            Numbering::Serial => Some(3),
        };
        if let Some(numbering) = numbering {
            fields.add(5, Value::Integer(numbering));
        }
        if self.missing != Value::Null {
            fields.add(7, self.missing.clone());
        }
        Value::Blob(fields.finish())
    }

    fn decode(bytes: &[u8], table: &str) -> Result<Self> {
        let mut fields = Fields::open(bytes)?;
        let name = fields.text(0)?.ok_or(DAMAGED)?;
        let code = fields.integer(1)?.ok_or(DAMAGED)?;
        let not_null = fields.flag(2)?;
        let constant = fields.take(3);
        let (size, numbering) = (fields.integer(4)?, fields.integer(5)?);
        let default = fields.integer(6)?;
        let missing = fields.take(7);
        let unknown = fields.finish(table)?;
        let column_type = Type::from_code(code).ok_or(DAMAGED)?;
        let mut column = Self {
            name,
            column_type,
            size: match size {
                None => Size::Any,
                Some(size) => Size::from_code(size, column_type).ok_or(DAMAGED)?,
            },
            not_null,
            default: DefaultValue::default(),
            missing: Value::Null,
            numbering: match numbering {
                None => Numbering::None,
                Some(1) => Numbering::IfMissing,
                Some(2) => Numbering::Always,
                Some(3) => Numbering::Serial,
                Some(_) => return Err(DAMAGED),
            },
            unknown,
        };
        column.default = match (default, constant) {
            (None, constant) => column.read(constant.unwrap_or(Value::Null)).into(),
            (Some(1), None) => DefaultValue::Now,
            (Some(2), None) => DefaultValue::RandomUuid,
            _ => return Err(DAMAGED),
        };
        column.missing = column.read(missing.unwrap_or(Value::Null));
        Ok(column)
    }
}

impl Size {
    /// The most characters, or precision * 256 + scale, or the digits of a second.
    fn code(self) -> Option<i64> {
        match self {
            Size::Any => None,
            Size::Characters(max) => Some(max.into()),
            Size::Digits { precision, scale } => Some(i64::from(precision) << 8 | i64::from(scale)),
            Size::Fraction(digits) => Some(digits.into()),
        }
    }

    fn from_code(code: i64, column_type: Type) -> Option<Self> {
        match (column_type, code) {
            (Type::Decimal, 0..0x10000) => {
                let (precision, scale) = ((code >> 8) as u8, code as u8);
                let is_valid = precision <= MAX_DIGITS && scale <= precision;
                is_valid.then_some(Size::Digits { precision, scale })
            }
            (Type::Text | Type::Character, _) => u32::try_from(code).ok().map(Size::Characters),
            (Type::Timestamp | Type::Instant, 0..=5) => Some(Size::Fraction(code as u8)),
            _ => None,
        }
    }
}

impl Check {
    fn encode(&self) -> Value {
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, Value::Text(self.name.clone()));
        fields.add(1, Value::Text(self.condition.clone()));
        Value::Blob(fields.finish())
    }

    fn decode(bytes: &[u8], table: &str) -> Result<Self> {
        let mut fields = Fields::open(bytes)?;
        Ok(Self {
            name: fields.text(0)?.ok_or(DAMAGED)?,
            condition: fields.text(1)?.ok_or(DAMAGED)?,
            unknown: fields.finish(table)?,
        })
    }
}

/// The parts of an index that are SQL.
pub(super) struct IndexTexts {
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

    pub(super) fn encode(&self, table: &Table) -> Value {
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
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, Value::Integer(self.id.into()));
        fields.add(1, Value::Text(self.name.clone()));
        fields.add_numbers(2, columns);
        fields.add_flag(3, self.unique);
        fields.add_flag(4, self.is_automatic);
        fields.add_numbers(5, descending.map(|(position, _)| position));
        fields.add_list(6, texts);
        fields.add_flag(7, self.is_constraint);
        if let Some(condition) = &self.condition {
            fields.add(8, Value::Text(condition.text().to_owned()));
        }
        Value::Blob(fields.finish())
    }

    /// Also returns its texts, which are only read when the table is known. Until then, its
    /// columns count its own expressions.
    pub(super) fn decode(
        bytes: &[u8],
        column_count: usize,
        table: &str,
    ) -> Result<(Self, IndexTexts)> {
        let mut fields = Fields::open(bytes)?;
        let id = fields.integer(0)?.ok_or(DAMAGED)?;
        let computed = fields.texts(6)?;
        let columns = fields.numbers(2, column_count + computed.len())?;
        if columns.is_empty() {
            return Err(DAMAGED);
        }
        let mut orders = vec![Order::Ascending; columns.len()];
        for position in fields.numbers(5, columns.len())? {
            orders[position] = Order::Descending;
        }
        let texts = IndexTexts {
            condition: fields.text(8)?,
            computed,
        };
        let index = Self {
            id: u32::try_from(id).map_err(|_| DAMAGED)?,
            name: fields.text(1)?.ok_or(DAMAGED)?,
            columns,
            orders,
            unique: fields.flag(3)?,
            is_automatic: fields.flag(4)?,
            is_constraint: fields.flag(7)?,
            condition: None,
            unknown: fields.finish(table)?,
        };
        Ok((index, texts))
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
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, Value::Text(self.name.clone()));
        fields.add_numbers(1, self.columns.iter().copied());
        fields.add(2, Value::Text(self.parent.clone()));
        fields.add_numbers(3, self.parent_columns.iter().copied());
        for (number, action) in [(4, self.on_delete), (5, self.on_update)] {
            if action != OnDelete::NoAction {
                fields.add(number, Value::Integer(action.code()));
            }
        }
        Value::Blob(fields.finish())
    }

    fn decode(bytes: &[u8], column_count: usize, table: &str) -> Result<Self> {
        let mut fields = Fields::open(bytes)?;
        let mut action = |number| match fields.integer(number)? {
            None => Ok(OnDelete::NoAction),
            Some(code) => OnDelete::from_code(code).ok_or(DAMAGED),
        };
        let (on_delete, on_update) = (action(4)?, action(5)?);
        let key = Self {
            name: fields.text(0)?.ok_or(DAMAGED)?,
            columns: fields.numbers(1, column_count)?,
            parent: fields.text(2)?.ok_or(DAMAGED)?,
            // Who uses it checks it against the parent.
            parent_columns: fields.numbers(3, usize::from(u16::MAX))?,
            on_delete,
            on_update,
            unknown: fields.finish(table)?,
        };
        match key.columns.is_empty() || key.columns.len() != key.parent_columns.len() {
            true => Err(DAMAGED),
            false => Ok(key),
        }
    }
}

#[cfg(test)]
mod tests;
