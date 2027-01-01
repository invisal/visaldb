//! Gives out row numbers, so that transactions at the same time get different ones.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
};

/// The highest number so far, for each table of each branch.
///
/// This is only a hint that prevents conflicts. Transactions also look at what is
/// stored, so nothing is lost if this is empty after a restart.
#[derive(Default)]
pub struct Numbers(Mutex<HashMap<String, HashMap<u32, i64>>>);

impl Numbers {
    /// Returns the number after the highest one so far and after `last`, or `None` if
    /// there is none left. Nobody else gets the same.
    pub fn take(&self, branch: &str, table: u32, last: i64) -> Option<i64> {
        self.update(branch, table, |highest| {
            *highest = (*highest).max(last).checked_add(1)?;
            Some(*highest)
        })
    }

    /// Makes sure that `number` is not given out anymore.
    pub fn skip(&self, branch: &str, table: u32, number: i64) {
        self.update(branch, table, |highest| *highest = (*highest).max(number));
    }

    /// Returns the highest number so far, if any was taken or skipped since the program
    /// started.
    pub fn highest(&self, branch: &str, table: u32) -> Option<i64> {
        self.lock().get(branch)?.get(&table).copied()
    }

    /// Forgets the numbers of a branch that is new or gone. One with the same name can be
    /// made from another one later, and its numbers have nothing to do with these.
    pub fn forget(&self, branch: &str) {
        self.lock().remove(branch);
    }

    /// Starts from the beginning, for a new table.
    pub fn reset(&self, branch: &str, table: u32) {
        if let Some(tables) = self.lock().get_mut(branch) {
            tables.remove(&table);
        }
    }

    fn update<T>(&self, branch: &str, table: u32, change: impl FnOnce(&mut i64) -> T) -> T {
        let mut branches = self.lock();
        // `entry` would need a new string every time.
        if !branches.contains_key(branch) {
            branches.insert(branch.to_owned(), HashMap::new());
        }
        let tables = branches.get_mut(branch).expect("was just added");
        change(tables.entry(table).or_default())
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, HashMap<u32, i64>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
