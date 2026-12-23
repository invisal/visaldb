//! Running SQL statements.
//!
//! ```text
//! SQL text -> parse -> syntax tree -> bind -> plan -> execute -> rows
//! ```

mod bind;
mod branch;
mod check;
mod connection;
mod copy;
mod execute;
mod expression;
mod group;
mod like;
mod parse;
pub mod pg;
mod plan;
// Only tests call functions, until the statements that change rows run triggers.
#[cfg_attr(not(test), allow(dead_code))]
mod plpgsql;
mod prepared;
mod rename;
mod sequence;
mod size;
mod split;
mod syntax;
mod text;
mod trigger;
mod upsert;
mod view;
mod words;

use crate::{
    Database, Result,
    relational::{Type, Value},
    store::PageStore,
};
pub(crate) use check::{read_computed, read_condition};
pub use connection::Connection;
use execute::Given;
pub(crate) use expression::Expression;
pub use prepared::{Description, Prepared};
pub(crate) use rename::{Renamed, rename};
pub use split::statement_end;
use syntax::Statement;
pub(crate) use trigger::trigger_uses;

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
        self.run_as(branch, prepared, parameters, &pg::Session::default())
            .await
    }

    /// Like [`Database::run`], for someone who is connected, as the catalog shows.
    pub(crate) async fn run_as(
        &self,
        branch: &str,
        prepared: &Prepared,
        parameters: &[Value],
        session: &pg::Session,
    ) -> Result<QueryResult> {
        prepared.check(parameters)?;
        let given = Given {
            parameters,
            variables: None,
            session,
        };
        match &prepared.parsed.statement {
            Statement::Branch(statement) => branch::run(self, branch, statement).await,
            Statement::Select(_) | Statement::Explain(_) => {
                let snapshot = self.read(branch).await?;
                execute::run_read_only(&snapshot, prepared, given).await
            }
            statement if statement.is_long() => {
                // These can take long, and change a lot.
                let mut txn = self.write_exclusive(branch).await?;
                let result = execute::run(&mut txn, prepared, given).await?;
                txn.commit().await?;
                Ok(result)
            }
            _ => {
                let mut attempt = 0;
                loop {
                    let mut txn = self.begin_attempt(branch, attempt).await?;
                    let result = execute::run(&mut txn, prepared, given).await?;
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
mod sim;
#[cfg(test)]
mod tests;
