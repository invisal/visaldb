//! The messages of queue tables that open transactions have taken.
//!
//! `TAKE` does not count as reading the start of the queue, or every two of them at the same
//! time would be a conflict. So two transactions must not pick the same message, and this is
//! where each one says which it picked.

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, MutexGuard, PoisonError},
};

use crate::{branches::Branches, store::Root, waiting::Waiting};

/// The keys of the messages that transactions have taken and not committed, for each branch.
///
/// This is only a hint that prevents conflicts, as `Numbers` is. A transaction also counts as
/// having read the key of each message that it takes, so one that is taken twice is a
/// conflict for the second.
#[derive(Default)]
pub struct Held(Mutex<HashMap<String, HashSet<Vec<u8>>>>);

impl Held {
    /// Returns false if another transaction holds the key. Otherwise it is held from now on.
    fn hold(&self, branch: &str, key: &[u8]) -> bool {
        let mut branches = self.lock();
        // `entry` would need a new string every time.
        if !branches.contains_key(branch) {
            branches.insert(branch.to_owned(), HashSet::new());
        }
        let keys = branches.get_mut(branch).expect("was just added");
        keys.insert(key.to_vec())
    }

    fn release<'k>(&self, branch: &str, keys: impl Iterator<Item = &'k Vec<u8>>) {
        let mut branches = self.lock();
        let Some(held) = branches.get_mut(branch) else {
            return;
        };
        for key in keys {
            held.remove(key);
        }
        if held.is_empty() {
            branches.remove(branch);
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, HashSet<Vec<u8>>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns whether an open transaction holds the key.
    pub fn is_held(&self, branch: &str, key: &[u8]) -> bool {
        let branches = self.lock();
        branches.get(branch).is_some_and(|keys| keys.contains(key))
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

/// What one transaction holds. Dropping it lets go of all, and wakes as many of those that
/// wait for a message.
///
/// Who commits must keep this until the commit is over. From the moment it is written, the
/// commit is among the changes that `changed_by_others` knows, so there is no moment when a
/// message is in neither.
pub struct Holding<'a> {
    held: &'a Held,
    branches: &'a Branches,
    waiting: &'a Waiting,
    branch: String,
    /// With the ID of the table of each.
    keys: Vec<(u32, Vec<u8>)>,
}

impl<'a> Holding<'a> {
    pub fn new(held: &'a Held, branches: &'a Branches, waiting: &'a Waiting, branch: &str) -> Self {
        Self {
            held,
            branches,
            waiting,
            branch: branch.to_owned(),
            keys: Vec::new(),
        }
    }

    /// Returns false if another transaction holds the key, which is of this table.
    pub fn hold(&mut self, table: u32, key: &[u8]) -> bool {
        let is_new = self.held.hold(&self.branch, key);
        if is_new {
            self.keys.push((table, key.to_vec()));
        }
        is_new
    }

    /// Lets go of a key that `hold` returned true for.
    pub fn let_go(&mut self, key: &[u8]) {
        if let Some(position) = self.keys.iter().position(|(_, held)| held == key) {
            let (_, key) = self.keys.swap_remove(position);
            self.held.release(&self.branch, [&key].into_iter());
        }
    }

    /// Returns which of the keys were changed by commits since `base`, the root that the
    /// transaction began with. Call this after `hold`: who held a key before has then either
    /// given up, or its commit is among these.
    ///
    /// Returns `None` if these commits are not known. The transaction then has a conflict
    /// when it commits anyway.
    pub fn changed_by_others(&self, base: Root, keys: &[Vec<u8>]) -> Option<Vec<bool>> {
        let commits = self.branches.changes_since(&self.branch, base)?;
        let wanted: HashSet<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let changed = commits.iter().flat_map(|commit| commit.iter());
        let changed: HashSet<&[u8]> = changed.filter(|key| wanted.contains(key)).collect();
        Some(keys.iter().map(|key| changed.contains(&key[..])).collect())
    }
}

impl Drop for Holding<'_> {
    fn drop(&mut self) {
        self.held
            .release(&self.branch, self.keys.iter().map(|(_, key)| key));
        // Whoever waits for a message has left these out. After a rollback they are there
        // again. After a commit they come back when their lease is over, and who waits has
        // to know from when that is.
        for (table, _) in &self.keys {
            self.waiting.wake(&self.branch, *table, 1);
        }
    }
}
