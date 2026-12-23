//! What the clients were told about their changes, and so what the database must have.

use std::collections::{BTreeMap, HashSet};

use crate::{Error, test_util::Random};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Transfer,
    Note,
}

/// The kind, the client and its own number. Only that client changes it.
pub type Key = (Kind, u32, u32);

/// Which version there is, or `None` if there is none.
pub type State = Option<u32>;

#[derive(Clone, Copy, Debug)]
pub enum Known {
    Is(State),
    /// The client has no answer yet, or never got one.
    Unanswered {
        before: State,
        after: State,
    },
    /// Storage failed. Nobody can see the change, but it may appear after opening the
    /// database again.
    Failed {
        before: State,
        after: State,
    },
}

#[derive(Default)]
pub struct Model {
    pub items: BTreeMap<Key, Known>,
    pub next: u32,
    /// All that `entries` ever gave out.
    pub numbers: HashSet<i64>,
    pub counts: Counts,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub commits: usize,
    pub conflicts: usize,
    pub failures: usize,
    pub versions: u64,
    pub operations: usize,
}

impl Model {
    pub fn new_key(&mut self, kind: Kind, client: u32) -> Key {
        self.next += 1;
        (kind, client, self.next)
    }

    /// Returns something of this client that certainly exists.
    pub fn pick(&self, kind: Kind, client: u32, random: &mut Random) -> Option<(Key, State)> {
        let items = self
            .items
            .range((kind, client, 0)..=(kind, client, u32::MAX));
        let mut items: Vec<_> = items
            .filter_map(|(key, known)| match known {
                Known::Is(state @ Some(_)) => Some((*key, *state)),
                _ => None,
            })
            .collect();
        match items.len() {
            0 => None,
            count => Some(items.swap_remove(random.below(count))),
        }
    }

    /// Compares with what is stored. After opening the database again, everything is certain.
    pub fn check(&mut self, stored: &BTreeMap<Key, u32>, is_new: bool) {
        for key in stored.keys() {
            assert!(self.items.contains_key(key), "{key:?} was never added");
        }
        for (key, known) in &mut self.items {
            let found = stored.get(key).copied();
            let is_valid = match *known {
                Known::Is(state) => found == state,
                Known::Failed { before, .. } if !is_new => found == before,
                Known::Failed { before, after } | Known::Unanswered { before, after } => {
                    found == before || found == after
                }
            };
            assert!(is_valid, "{key:?}: found {found:?}, expected {known:?}");
            if is_new {
                *known = Known::Is(found);
            }
        }
    }
}

/// Why a change failed, and whether it was the commit that failed.
pub struct Failure(pub Error, pub bool);

pub type Attempt<T> = std::result::Result<T, Failure>;

/// An error of a statement inside a transaction, which is certainly not saved then.
pub fn inside(error: Error) -> Failure {
    Failure(error, false)
}

/// An error of a commit, or of a statement that is its own transaction.
pub fn at_commit(error: Error) -> Failure {
    Failure(error, true)
}
