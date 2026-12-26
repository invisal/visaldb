//! A client that changes something, and remembers what it was told about it. Workloads use
//! this for everything they do.

use std::cell::RefCell;

use super::{
    super::Connection,
    model::{Attempt, Failure, Key, Known, Model, State, at_commit, inside},
    store::{Db, Store, let_others_continue},
    workload::Workload,
};
use crate::{
    Error,
    btree::collect_garbage,
    relational::Value,
    store::{MAIN_BRANCH, s3::sim::is_simulated},
    test_util::Random,
};

pub struct Client<'a> {
    pub db: &'a Db,
    pub id: u32,
    pub model: &'a RefCell<Model>,
    pub random: Random,
}

impl Client<'_> {
    /// A key for something new of this client, which nobody has used.
    pub fn new_key(&self, kind: &'static str) -> Key {
        self.model.borrow_mut().new_key(kind, self.id)
    }

    /// Returns something that this client has added and that certainly exists, and its version.
    pub fn pick(&mut self, kind: &'static str) -> Option<(Key, State)> {
        self.model.borrow().pick(kind, self.id, &mut self.random)
    }

    /// Tries a change until it has no conflict, and remembers what came out. The version goes
    /// from `before` to `after`, where `None` means that it does not exist. Returns whether it
    /// was certainly saved.
    ///
    /// `attempt` can run several times, and must make the whole change in one transaction.
    pub async fn change(
        &self,
        key: Key,
        before: State,
        after: State,
        mut attempt: impl AsyncFnMut() -> Attempt<()>,
    ) -> bool {
        let remember = |known| self.model.borrow_mut().remember(key, known);
        remember(Known::Unanswered { before, after });
        for _ in 0..4 {
            let failure = match attempt().await {
                Ok(()) => {
                    remember(Known::Is(after));
                    self.model.borrow_mut().counts.commits += 1;
                    return true;
                }
                Err(failure) => failure,
            };
            let (error, is_commit) = match failure {
                Failure::Inside(error) => (error, false),
                Failure::AtCommit(error) => (error, true),
                Failure::NothingToDo => break,
            };
            match error {
                Error::Conflict { .. } => {
                    self.model.borrow_mut().counts.conflicts += 1;
                    let_others_continue().await;
                }
                // Another server is there now, and this change is certainly not saved.
                Error::TakenOver if self.model.borrow().is_replaced => break,
                error if is_simulated(&error) => {
                    self.model.borrow_mut().counts.failures += 1;
                    remember(match is_commit {
                        true => Known::Failed { before, after },
                        false => Known::Is(before),
                    });
                    return false;
                }
                // It is still not certain while the database is open.
                Error::CommitUnknown if is_commit => {
                    self.model.borrow_mut().counts.unknown += 1;
                    return false;
                }
                error => panic!("{key:?}: {error}"),
            }
        }
        remember(Known::Is(before));
        false
    }

    /// The database does this by itself too, but only when there is more to collect.
    pub async fn collect_garbage(&mut self) {
        match collect_garbage(self.db.store()).await {
            Ok(_) | Err(Error::GcRunning) => {}
            Err(error) if self.can_happen(&error) => {}
            Err(error) => panic!("{error}"),
        }
    }

    /// Whether an error is no mistake of the database.
    pub fn can_happen(&self, error: &Error) -> bool {
        self.model.borrow().can_happen(error)
    }

    /// Others are in the middle of their changes, but nobody may see that.
    pub async fn check_rules<W: Workload>(&mut self) {
        match W::check_rules(self.db, MAIN_BRANCH).await {
            Err(error) if !self.can_happen(&error) => panic!("{error}"),
            _ => {}
        }
    }
}

/// Runs a statement inside a transaction, and returns its rows.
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

pub fn integer(value: u32) -> Value {
    Value::Integer(value.into())
}

pub fn to_integer(value: &Value) -> i64 {
    match value {
        Value::Integer(value) => *value,
        other => panic!("{other:?} is not a number"),
    }
}

/// Reads the key of a row that begins with the client and its number.
pub fn to_key(kind: &'static str, row: &[Value]) -> Key {
    let number = |value| u32::try_from(to_integer(value)).unwrap();
    (kind, number(&row[0]), number(&row[1]))
}

/// A text that belongs to this version, so that a wrong one is noticed. Some need no extra
/// page, some one, and some several.
pub fn body(key: Key, version: u32) -> Value {
    let size = [0, 200, 1_500, 9_000][version as usize % 4];
    Value::Text(format!(
        "{version}/{}/{}/{}",
        key.1,
        key.2,
        "x".repeat(size)
    ))
}
