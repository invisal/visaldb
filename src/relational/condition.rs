use std::sync::Arc;

use super::{Column, DefaultValue, Numbering, Size, Table, Value};
use crate::{Error, Result, sql};

/// Says which rows of a table are in an index. The result for a row never changes, so it does
/// not depend on the time, for example.
#[derive(Clone, Debug, PartialEq)]
pub struct Condition {
    /// As in SQL, without parentheses around it.
    text: String,
    expression: Arc<sql::Expression>,
    /// The columns that it uses.
    columns: Vec<usize>,
}

impl Condition {
    /// The table must have its columns, but its indexes are not used.
    pub(crate) fn new(text: String, table: &Table) -> Result<Self> {
        let expression = sql::read_condition(table, &text)?;
        let mut used = vec![false; table.columns.len()];
        expression.find_columns(&mut used);
        let columns = (0..used.len()).filter(|column| used[*column]);
        Ok(Self {
            text,
            columns: columns.collect(),
            expression: Arc::new(expression),
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn columns(&self) -> &[usize] {
        &self.columns
    }

    pub(crate) fn expression(&self) -> &sql::Expression {
        &self.expression
    }

    /// The row must be as the table stores it.
    pub(super) fn is_met(&self, row: &[Value]) -> Result<bool> {
        Ok(self.expression.is_true(row)? == Some(true))
    }
}

/// A value that is calculated from a row, for example `lower(name)`. It is not stored in the
/// row, but indexes can have it like a column. As for a condition, the result for a row never
/// changes.
#[derive(Clone, Debug, PartialEq)]
pub struct Computed {
    expression: Arc<sql::Expression>,
    /// The columns that it uses.
    columns: Vec<usize>,
    /// What it would be as a column. Its name is the text of the expression, as in SQL and
    /// without parentheses around it.
    column: Column,
}

impl Computed {
    /// The table must have its columns, but its indexes are not used.
    pub(crate) fn new(text: String, table: &Table) -> Result<Self> {
        let (expression, column_type) = sql::read_computed(table, &text)?;
        if !column_type.is_comparable() {
            let reason = format!("{text} in an index, as it is {column_type}");
            return Err(Error::Unsupported(reason));
        }
        let mut used = vec![false; table.columns.len()];
        expression.find_columns(&mut used);
        let columns = (0..used.len()).filter(|column| used[*column]);
        Ok(Self {
            columns: columns.collect(),
            expression: Arc::new(expression),
            column: Column {
                name: text,
                column_type,
                size: Size::Any,
                not_null: false,
                default: DefaultValue::default(),
                missing: Value::Null,
                numbering: Numbering::None,
                unknown: super::UnknownFields::default(),
            },
        })
    }

    pub fn text(&self) -> &str {
        &self.column.name
    }

    pub(crate) fn expression(&self) -> &sql::Expression {
        &self.expression
    }

    pub(super) fn columns(&self) -> &[usize] {
        &self.columns
    }

    pub(super) fn column(&self) -> &Column {
        &self.column
    }

    /// The row must be as the table stores it.
    pub(super) fn value(&self, row: &[Value]) -> Result<Value> {
        let value = self.expression.evaluate(row)?.into_owned();
        self.column.stored(value)
    }
}
