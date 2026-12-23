//! A client that changes something, and remembers what it was told about it.

use std::cell::RefCell;

use super::{
    super::Connection,
    model::{Attempt, Failure, Key, Known, Model, State, at_commit, inside},
    store::{Db, Store, let_others_continue},
};
use crate::{Error, relational::Value, store::s3::sim::is_simulated, test_util::Random};

pub struct Client<'a> {
    pub db: &'a Db,
    pub id: u32,
    pub model: &'a RefCell<Model>,
    pub random: Random,
}

impl Client<'_> {
    /// Tries a change until it has no conflict, and remembers what came out.
    pub async fn change(
        &self,
        key: Key,
        before: State,
        after: State,
        mut attempt: impl AsyncFnMut() -> Attempt<()>,
    ) -> bool {
        let remember = |known| self.model.borrow_mut().items.insert(key, known);
        remember(Known::Unanswered { before, after });
        for _ in 0..4 {
            let error = match attempt().await {
                Ok(()) => {
                    remember(Known::Is(after));
                    self.model.borrow_mut().counts.commits += 1;
                    return true;
                }
                Err(error) => error,
            };
            match error {
                Failure(Error::Conflict { .. }, _) => {
                    self.model.borrow_mut().counts.conflicts += 1;
                    let_others_continue().await;
                }
                Failure(error, is_commit) if is_simulated(&error) => {
                    self.model.borrow_mut().counts.failures += 1;
                    remember(match is_commit {
                        true => Known::Failed { before, after },
                        false => Known::Is(before),
                    });
                    return false;
                }
                // It is still not certain while the database is open.
                Failure(Error::CommitUnknown, true) => return false,
                Failure(error, _) => panic!("{key:?}: {error}"),
            }
        }
        remember(Known::Is(before));
        false
    }
}

pub async fn execute(
    connection: &mut Connection<'_, Store>,
    sql: &str,
    values: &[Value],
) -> Attempt<Vec<Vec<Value>>> {
    let result = connection.execute(sql, values).await;
    Ok(result.map_err(inside)?.rows)
}

pub async fn commit(connection: &mut Connection<'_, Store>) -> Attempt<()> {
    let result = connection.execute("COMMIT", &[]).await;
    result.map(|_| ()).map_err(at_commit)
}
