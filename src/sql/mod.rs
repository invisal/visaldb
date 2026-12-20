//! Running SQL statements.
//!
//! ```text
//! SQL text -> parse -> syntax tree -> bind -> plan -> execute -> rows
//! ```

mod bind;
mod connection;
mod execute;
mod expression;
mod group;
mod parse;
mod plan;
mod syntax;

use crate::{Database, Error, Result, relational::Value, store::PageStore};
pub use connection::Connection;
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
    /// Runs one SQL statement on a branch, in its own transaction. For transactions
    /// with several statements, use [`Database::connect`].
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
        let statement = prepare(sql, parameters)?;
        self.run(branch, &statement, parameters).await
    }

    async fn run(
        &self,
        branch: &str,
        statement: &Statement,
        parameters: &[Value],
    ) -> Result<QueryResult> {
        match statement {
            Statement::Select(select) => {
                let snapshot = self.read(branch).await?;
                execute::select(&snapshot, select, parameters).await
            }
            Statement::Explain(statement) => {
                let snapshot = self.read(branch).await?;
                execute::explain(&snapshot, statement, parameters).await
            }
            Statement::CreateIndex(_) => {
                // This can take long, and change a lot.
                let mut txn = self.write_exclusive(branch).await?;
                let result = execute::run(&mut txn, statement, parameters).await?;
                txn.commit().await?;
                Ok(result)
            }
            _ => {
                let mut attempt = 0;
                loop {
                    let mut txn = self.begin_attempt(branch, attempt).await?;
                    let result = execute::run(&mut txn, statement, parameters).await?;
                    match txn.commit().await {
                        Ok(_) => return Ok(result),
                        Err(error) => self.check_retry(error, &mut attempt)?,
                    }
                }
            }
        }
    }
}

/// Parses a statement, and checks that it has all its parameters.
fn prepare(sql: &str, parameters: &[Value]) -> Result<Statement> {
    let (statement, expected) = parse::parse(sql)?;
    if parameters.len() != expected {
        return Err(Error::WrongParameterCount {
            expected,
            found: parameters.len(),
        });
    }
    Ok(statement)
}

#[cfg(test)]
mod tests;
