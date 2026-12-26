//! What a workload must say. How to write one is in `docs/guide/simulation.md`.

use std::collections::BTreeMap;

use super::{client::Client, model::Key, store::Db};
use crate::Result;

/// What clients do with the database, and what must be true whatever happens. The rest is the
/// same for all workloads: faults, crashes, broken connections, and who continues next.
pub trait Workload: 'static {
    /// Creates the tables, and the rows that are there from the beginning.
    const SCHEMA: &[&str];

    /// Does one random thing. All choices must come from `client.random`, so that a seed
    /// always does the same.
    async fn step(client: &mut Client<'_>);

    /// Checks what must be true at any moment, also while others are in the middle of their
    /// changes, and in a branch that was restored. Panics if it is not. The error is only for failed requests.
    async fn check_rules(db: &Db, branch: &str) -> Result<()>;

    /// Returns everything that the clients have added with `Client::change`, with its version.
    /// It is compared with what each client was told.
    async fn read_items(db: &Db, branch: &str) -> Result<BTreeMap<Key, u32>>;
}
