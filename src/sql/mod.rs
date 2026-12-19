//! Running SQL statements.
//!
//! ```text
//! SQL text -> parse -> syntax tree -> bind -> plan -> execute -> rows
//! ```

mod bind;
mod execute;
mod expression;
mod parse;
mod plan;
mod syntax;

use crate::{Database, Error, Result, relational::Value, store::PageStore};
use syntax::Statement;

/// What a statement returned.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryResult {
    /// Names of the columns. Empty for statements that return no rows.
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    /// Number of rows that were inserted, updated or deleted.
    pub changes: u64,
}

impl<S: PageStore> Database<S> {
    /// Runs one SQL statement on a branch, in its own transaction.
    ///
    /// `parameters` are the values for each `?`, or for `?1`, `?2` and so on. Use
    /// them for everything that comes from a user, instead of putting it into the
    /// text, where it could change the meaning of the statement.
    pub async fn execute(
        &self,
        branch: &str,
        sql: &str,
        parameters: &[Value],
    ) -> Result<QueryResult> {
        let (statement, expected) = parse::parse(sql)?;
        if parameters.len() != expected {
            return Err(Error::WrongParameterCount {
                expected,
                found: parameters.len(),
            });
        }
        match statement {
            Statement::Select(select) => {
                let snapshot = self.read(branch).await?;
                execute::select(&snapshot, select, parameters).await
            }
            Statement::Explain(statement) => {
                let snapshot = self.read(branch).await?;
                execute::explain(&snapshot, *statement, parameters).await
            }
            Statement::Insert(insert) => {
                self.transaction(branch, async |txn| {
                    execute::insert(txn, &insert, parameters).await
                })
                .await
            }
            Statement::Update(update) => {
                self.transaction(branch, async |txn| {
                    execute::update(txn, &update, parameters).await
                })
                .await
            }
            Statement::Delete(delete) => {
                self.transaction(branch, async |txn| {
                    execute::delete(txn, &delete, parameters).await
                })
                .await
            }
            Statement::CreateTable(create) => {
                self.transaction(branch, async |txn| {
                    execute::create_table(txn, &create, parameters).await
                })
                .await
            }
            Statement::CreateIndex(create) => {
                // This can take long, and change a lot.
                let mut txn = self.write_exclusive(branch).await?;
                let result = execute::create_index(&mut txn, &create).await?;
                txn.commit().await?;
                Ok(result)
            }
        }
    }
}

#[cfg(test)]
mod tests;
