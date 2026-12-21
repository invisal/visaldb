use std::sync::Arc;

use super::{Table, Value};
use crate::{Result, sql};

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
