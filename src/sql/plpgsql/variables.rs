//! The variables of a function while it runs.
//!
//! An expression finds them by name, like columns, but they have a value when the statement is
//! planned. So `WHERE id = NEW.id` can use an index, as `WHERE id = 5` can.

use std::{fmt::Write, sync::Arc};

use super::{Rows, Target};
use crate::{
    Error, Result,
    relational::{
        Column, DefaultValue, Event, Json, Jsonb, Numbering, Size, Table, Timing, Trigger, Type,
        UnknownFields, Value,
    },
    sql::{
        bind::expect_type_of,
        expression::{Expression, as_text, can_cast},
        pg::catalog::table_oid,
    },
};

/// Why a function runs. This is what the variables such as `TG_OP` say.
pub struct About<'a> {
    pub trigger: &'a Trigger,
    pub table: &'a Arc<Table>,
    pub event: Event,
}

pub struct Variables<'a> {
    about: &'a About<'a>,
    /// Whether the last statement found or changed a row.
    is_found: bool,
    values: Vec<(Column, Value)>,
    rows: Vec<Record>,
}

/// A variable that is a row, such as NEW.
pub struct Record {
    name: String,
    shape: Shape,
    /// If it is NULL, all its fields are too.
    values: Option<Vec<Value>>,
}

#[derive(Clone)]
enum Shape {
    Table(Arc<Table>),
    /// That of a RECORD, from the last assignment.
    Columns(Vec<(String, Option<Type>)>),
    Unassigned,
}

/// The name, the value and the type of a field of a row.
pub type Field = (String, Value, Option<Type>);

/// The name of the variable for `TG_ARGV[number]`.
pub fn argument_name(number: usize) -> String {
    format!("tg_argv[{number}]")
}

/// The name of the variable for `one IS DISTINCT FROM other`, where both are rows.
pub fn distinct_name(one: &str, other: &str) -> String {
    format!("{one} is distinct from {other}").to_ascii_lowercase()
}

/// The functions that make JSON of a row.
const JSON_FUNCTIONS: [(&str, Type); 3] = [
    ("to_jsonb", Type::Jsonb),
    ("to_json", Type::Json),
    ("row_to_json", Type::Json),
];

/// The name of the variable for a function that makes JSON of a row, such as `to_jsonb(NEW)`.
/// `None` if it is another function.
pub fn json_name(function: &str, row: &str) -> Option<String> {
    let mut functions = JSON_FUNCTIONS.iter();
    let (name, _) = functions.find(|(name, _)| name.eq_ignore_ascii_case(function))?;
    Some(format!("{name}({})", row.to_ascii_lowercase()))
}

impl<'a> Variables<'a> {
    pub fn new(about: &'a About<'a>, rows: Rows) -> Self {
        let record = |name, row| Record::of_table(name, about.table.clone(), row);
        Self {
            about,
            is_found: false,
            values: Vec::new(),
            rows: vec![record("new", rows.new), record("old", rows.old)],
        }
    }

    pub(super) fn add(
        &mut self,
        name: &str,
        value_type: Type,
        size: Size,
        not_null: bool,
        value: Value,
    ) -> Result<()> {
        let column = Column {
            name: name.to_owned(),
            column_type: value_type,
            size,
            missing: Value::Null,
            numbering: Numbering::None,
            not_null,
            default: DefaultValue::default(),
            unknown: UnknownFields::default(),
        };
        let value = checked(&column, value)?;
        self.values.push((column, value));
        Ok(())
    }

    pub(super) fn add_row(&mut self, row: Record) {
        self.rows.push(row);
    }

    /// Returns the value and the type of a variable, or of the field `name` of the row `row`.
    pub fn find(&self, row: Option<&str>, name: &str) -> Result<Option<(Value, Option<Type>)>> {
        let Some(row) = row else {
            let mut values = self.values.iter();
            return Ok(match values.find(|(column, _)| column.is_called(name)) {
                Some((column, value)) => Some((value.clone(), Some(column.column_type))),
                None => match self.find_json(name)? {
                    Some(found) => Some(found),
                    None => self.find_special(name),
                },
            });
        };
        let Some(row) = self.rows.iter().find(|each| each.is_called(row)) else {
            return Ok(None);
        };
        let Some((position, value_type)) = row.field(name)? else {
            return Ok(None);
        };
        Ok(Some((row.value(position), value_type)))
    }

    /// Finds what `json_name` has named.
    fn find_json(&self, name: &str) -> Result<Option<(Value, Option<Type>)>> {
        let parts = name.strip_suffix(')').and_then(|name| name.split_once('('));
        let Some((function, row)) = parts else {
            return Ok(None);
        };
        let function = JSON_FUNCTIONS.iter().find(|(name, _)| *name == function);
        let row = self.rows.iter().find(|each| each.is_called(row));
        let (Some((_, json_type)), Some(row)) = (function, row) else {
            return Ok(None);
        };
        let Some(text) = row.json()? else {
            return Ok(Some((Value::Null, Some(*json_type))));
        };
        let value = match json_type {
            Type::Jsonb => Jsonb::parse(&text).map(Value::Jsonb),
            _ => Json::parse(text).map(Value::Json),
        };
        // Such as a text with \0, or JSON that is nested too deeply with one more level.
        let reason = || Error::InvalidQuery(format!("row {:?} cannot be JSON", row.name));
        Ok(Some((value.ok_or_else(reason)?, Some(*json_type))))
    }

    /// Finds those that each function has.
    fn find_special(&self, name: &str) -> Option<(Value, Option<Type>)> {
        let About {
            trigger,
            table,
            event,
        } = self.about;
        let text = |text: &str| Some((Value::Text(text.to_owned()), Some(Type::Text)));
        let integer = |number| Some((Value::Integer(number), Some(Type::Int32)));
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "found" => Some((Value::Boolean(self.is_found), Some(Type::Boolean))),
            "tg_name" => text(&trigger.name),
            "tg_op" => text(match event {
                Event::Insert => "INSERT",
                Event::Update => "UPDATE",
                Event::Delete => "DELETE",
            }),
            "tg_when" => text(match trigger.timing {
                Timing::Before => "BEFORE",
                Timing::After => "AFTER",
            }),
            "tg_level" => text(match trigger.for_each_row {
                true => "ROW",
                false => "STATEMENT",
            }),
            "tg_table_name" | "tg_relname" => text(&table.name),
            "tg_table_schema" => text("public"),
            "tg_relid" => integer(table_oid(table).into()),
            "tg_nargs" => integer(trigger.arguments.len() as i64),
            _ => {
                if let Some(number) = name.strip_prefix("tg_argv[") {
                    let number: usize = number.strip_suffix(']')?.parse().ok()?;
                    return match trigger.arguments.get(number) {
                        Some(argument) => text(argument),
                        None => Some((Value::Null, Some(Type::Text))),
                    };
                }
                let (one, other) = name.split_once(" is distinct from ")?;
                let row = |name: &str| self.rows.iter().find(|row| row.is_called(name));
                let is_distinct = row(one)?.is_distinct_from(row(other)?);
                Some((Value::Boolean(is_distinct), Some(Type::Boolean)))
            }
        }
    }

    /// Returns the names, values and types for `row.*`, or `None` if there is no such row.
    pub fn fields(&self, row: &str) -> Result<Option<Vec<Field>>> {
        let Some(row) = self.rows.iter().find(|each| each.is_called(row)) else {
            return Ok(None);
        };
        let fields = row.columns()?.into_iter().enumerate();
        let fields =
            fields.map(|(position, (name, found))| (name.to_owned(), row.value(position), found));
        Ok(Some(fields.collect()))
    }

    pub(super) fn type_of(&self, target: &Target) -> Option<Type> {
        match target {
            Target::Variable(name) => {
                let mut values = self.values.iter();
                let found = values.find(|(column, _)| column.is_called(name));
                found.map(|(column, _)| column.column_type)
            }
            Target::Field(row, name) => {
                let row = self.rows.iter().find(|each| each.is_called(row))?;
                row.field(name).ok()??.1
            }
        }
    }

    pub(super) fn assign(&mut self, target: &Target, value: Value) -> Result<()> {
        match target {
            Target::Variable(name) => {
                let mut values = self.values.iter_mut();
                let found = values.find(|(column, _)| column.is_called(name));
                let (column, old) = found.ok_or_else(|| Error::ColumnNotFound(name.clone()))?;
                *old = checked(column, value)?;
                Ok(())
            }
            Target::Field(row, name) => {
                let missing = || Error::ColumnNotFound(format!("{row}.{name}"));
                let mut rows = self.rows.iter_mut();
                let row = rows.find(|each| each.is_called(row)).ok_or_else(missing)?;
                let (position, _) = row.field(name)?.ok_or_else(missing)?;
                row.set(position, value)
            }
        }
    }

    /// Makes the RECORD `to` the same as another row.
    pub(super) fn copy(&mut self, to: &str, from: &str) -> Result<()> {
        let missing = |name: &str| Error::ColumnNotFound(name.to_owned());
        let source = self.rows.iter().find(|each| each.is_called(from));
        let source = source.ok_or_else(|| missing(from))?;
        source.columns()?;
        let (shape, values) = (source.shape.clone(), source.values.clone());
        let target = self.rows.iter_mut().find(|each| each.is_called(to));
        let target = target.ok_or_else(|| missing(to))?;
        (target.shape, target.values) = (shape, values);
        Ok(())
    }

    /// Assigns the row of a result to a variable, or NULL without one.
    pub(super) fn assign_row(
        &mut self,
        name: &str,
        columns: Vec<(String, Option<Type>)>,
        values: Option<Vec<Value>>,
    ) -> Result<()> {
        let found = self.rows.iter_mut().find(|each| each.is_called(name));
        let row = found.ok_or_else(|| Error::ColumnNotFound(name.to_owned()))?;
        let Shape::Table(table) = &row.shape else {
            row.shape = Shape::Columns(columns);
            row.values = values;
            return Ok(());
        };
        // Those that are missing are NULL, and others are left out, as in PostgreSQL.
        let mut values = values.unwrap_or_default().into_iter();
        for position in 0..table.clone().visible_columns().len() {
            row.set(position, values.next().unwrap_or(Value::Null))?;
        }
        Ok(())
    }

    pub(super) fn set_found(&mut self, is_found: bool) {
        self.is_found = is_found;
    }

    pub(super) fn take_row(&mut self, name: &str) -> Option<Vec<Value>> {
        let row = self.rows.iter_mut().find(|each| each.is_called(name));
        row?.values.take()
    }
}

impl Record {
    pub fn of_table(name: &str, table: Arc<Table>, values: Option<Vec<Value>>) -> Self {
        Self {
            name: name.to_owned(),
            shape: Shape::Table(table),
            values,
        }
    }

    pub fn unassigned(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            shape: Shape::Unassigned,
            values: None,
        }
    }

    fn is_called(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    /// Returns the names and types of its fields.
    fn columns(&self) -> Result<Vec<(&str, Option<Type>)>> {
        match &self.shape {
            Shape::Table(table) => {
                let columns = table.visible_columns().iter();
                let columns = columns.map(|each| (each.name.as_str(), Some(each.column_type)));
                Ok(columns.collect())
            }
            Shape::Columns(columns) => {
                let columns = columns.iter().map(|(name, found)| (name.as_str(), *found));
                Ok(columns.collect())
            }
            Shape::Unassigned => {
                let reason = format!("row {:?} has no value yet", self.name);
                Err(Error::InvalidQuery(reason))
            }
        }
    }

    /// Returns the position and the type of a field.
    fn field(&self, name: &str) -> Result<Option<(usize, Option<Type>)>> {
        if let Shape::Table(table) = &self.shape {
            let position = table.columns.iter().position(|each| each.is_called(name));
            return Ok(position.map(|each| (each, Some(table.columns[each].column_type))));
        }
        let columns = self.columns()?;
        let position = columns
            .iter()
            .position(|(each, _)| each.eq_ignore_ascii_case(name));
        Ok(position.map(|each| (each, columns[each].1)))
    }

    fn value(&self, position: usize) -> Value {
        let values = self.values.as_ref();
        values.map_or(Value::Null, |values| values[position].clone())
    }

    fn set(&mut self, position: usize, value: Value) -> Result<()> {
        let (count, value) = match &self.shape {
            Shape::Table(table) => {
                let value = converted(&table.columns[position], value)?;
                (table.columns.len(), value)
            }
            Shape::Columns(columns) => {
                let value = match (value.value_type(), columns[position].1) {
                    (Some(found), Some(wanted)) if found != wanted => {
                        cast(value, found, wanted, &columns[position].0)?
                    }
                    _ => value,
                };
                (columns.len(), value)
            }
            Shape::Unassigned => return self.columns().map(|_| ()),
        };
        let values = self.values.get_or_insert_with(|| vec![Value::Null; count]);
        values[position] = value;
        Ok(())
    }

    /// Returns the row as a JSON object, as `row_to_json` writes it, or `None` if it is NULL.
    fn json(&self) -> Result<Option<String>> {
        let columns = self.columns()?;
        let Some(values) = &self.values else {
            return Ok(None);
        };
        let mut json = String::from("{");
        for ((name, _), value) in columns.iter().zip(values) {
            if json.len() > 1 {
                json.push(',');
            }
            write_json_text(&mut json, name);
            json.push(':');
            write_json(&mut json, value);
        }
        json.push('}');
        Ok(Some(json))
    }

    /// NULL is like any other value here.
    fn is_distinct_from(&self, other: &Self) -> bool {
        match (&self.values, &other.values) {
            (Some(own), Some(others)) => {
                let is_same = |(own, other): (&Value, &Value)| {
                    own == other || own.compare(other).is_some_and(|order| order.is_eq())
                };
                own.len() != others.len() || !own.iter().zip(others).all(is_same)
            }
            (own, others) => own.is_some() || others.is_some(),
        }
    }
}

/// Writes a value as `to_json` of PostgreSQL does.
fn write_json(json: &mut String, value: &Value) {
    let text = as_text(value).unwrap_or_default();
    match value {
        Value::Null => json.push_str("null"),
        Value::Boolean(value) => json.push_str(if *value { "true" } else { "false" }),
        // NaN and infinity are no numbers in JSON.
        Value::Real(value) if !value.is_finite() => write_json_text(json, &text),
        Value::Integer(_) | Value::Real(_) | Value::Decimal(_) => json.push_str(&text),
        Value::Json(_) | Value::Jsonb(_) => json.push_str(&text),
        Value::Timestamp(_) => write_json_text(json, &text.replacen(' ', "T", 1)),
        Value::Instant(_) => write_json_text(json, &(text.replacen(' ', "T", 1) + ":00")),
        Value::Date(_) | Value::Uuid(_) | Value::Text(_) | Value::Blob(_) => {
            write_json_text(json, &text);
        }
    }
}

fn write_json_text(json: &mut String, text: &str) {
    json.push('"');
    for character in text.chars() {
        match character {
            '"' => json.push_str("\\\""),
            '\\' => json.push_str("\\\\"),
            '\n' => json.push_str("\\n"),
            '\r' => json.push_str("\\r"),
            '\t' => json.push_str("\\t"),
            '\u{8}' => json.push_str("\\b"),
            '\u{c}' => json.push_str("\\f"),
            '\0'..' ' => {
                let _ = write!(json, "\\u{:04x}", u32::from(character));
            }
            _ => json.push(character),
        }
    }
    json.push('"');
}

/// Returns the value for a variable, which can be NOT NULL.
fn checked(column: &Column, value: Value) -> Result<Value> {
    match column.not_null && value == Value::Null {
        true => Err(Error::NullNotAllowed(column.name.clone())),
        false => converted(column, value),
    }
}

/// Returns the value as the column stores it. Unlike a value in INSERT, any type is possible
/// that a cast can convert, as in PostgreSQL. NULL is always
/// possible, as a column of NEW can still get another value later.
fn converted(column: &Column, value: Value) -> Result<Value> {
    let Some(found) = value.value_type() else {
        return Ok(value);
    };
    let value = match expect_type_of(column, Some(found)) {
        Ok(()) => value,
        Err(_) => cast(value, found, column.column_type, &column.name)?,
    };
    column.stored(value)
}

fn cast(value: Value, from: Type, to: Type, name: &str) -> Result<Value> {
    if !can_cast(from, to) {
        return Err(Error::WrongType(name.to_owned()));
    }
    let cast = Expression::Cast(Box::new(Expression::Constant(value)), to, Size::Any);
    Ok(cast.evaluate(&[])?.into_owned())
}
