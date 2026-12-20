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
mod prepared;
mod split;
mod syntax;

use crate::{
    Database, Result,
    relational::{Type, Value},
    store::PageStore,
};
pub use connection::Connection;
pub use prepared::{Description, Prepared};
pub use split::statement_end;
use syntax::Statement;

/// What a statement returned.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryResult {
    /// Names of the columns. Empty for statements that return no rows.
    pub columns: Vec<String>,
    /// The type of each column. `None` if it is always NULL.
    pub types: Vec<Option<Type>>,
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
        self.run(branch, &Prepared::new(sql)?, parameters).await
    }

    /// Like [`Database::execute`], for a statement from [`Database::prepare`].
    pub async fn run(
        &self,
        branch: &str,
        prepared: &Prepared,
        parameters: &[Value],
    ) -> Result<QueryResult> {
        prepared.check(parameters)?;
        let Prepared {
            statement, known, ..
        } = prepared;
        match statement {
            Statement::Select(select) => {
                let snapshot = self.read(branch).await?;
                execute::select(&snapshot, select, parameters, known).await
            }
            Statement::Explain(statement) => {
                let snapshot = self.read(branch).await?;
                execute::explain(&snapshot, statement, parameters, known).await
            }
            Statement::CreateIndex(_) | Statement::DropTable(_) | Statement::DropIndex(_) => {
                // These can take long, and change a lot.
                let mut txn = self.write_exclusive(branch).await?;
                let result = execute::run(&mut txn, statement, parameters, known).await?;
                txn.commit().await?;
                Ok(result)
            }
            _ => {
                let mut attempt = 0;
                loop {
                    let mut txn = self.begin_attempt(branch, attempt).await?;
                    let result = execute::run(&mut txn, statement, parameters, known).await?;
                    match txn.commit().await {
                        Ok(_) => return Ok(result),
                        Err(error) => self.check_retry(error, &mut attempt)?,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
