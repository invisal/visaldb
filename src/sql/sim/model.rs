//! What the clients were told about their changes, and so what the database must have.

use std::collections::{BTreeMap, HashSet};

use crate::{Error, test_util::Random};

/// What kind of thing it is, the client and its own number. Only that client changes it.
pub type Key = (&'static str, u32, u32);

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
    pub has_tables: bool,
    next: u32,
    /// All that an `AUTOINCREMENT` column ever gave out.
    numbers: HashSet<i64>,
    pub counts: Counts,
}

/// How often each thing happened, so that a test can check that it really tried them.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub commits: usize,
    pub conflicts: usize,
    /// Changes that were certainly not saved, as a request failed.
    pub failures: usize,
    /// Commits that nobody knows whether they were saved.
    pub unknown: usize,
    /// Commits, where those that were saved together count as one.
    pub versions: u64,
    /// Requests to the objects.
    pub operations: usize,
    /// How often a segment had to wait until another one was written.
    pub waits: usize,
    /// Segments that the care of the database wrote from the local log.
    pub flushed: usize,
    /// Pages that compaction moved.
    pub moved: usize,
    /// Objects that the care of the database deleted.
    pub reclaimed: usize,
}

impl Counts {
    pub fn add(&mut self, counts: &Counts) {
        self.commits += counts.commits;
        self.conflicts += counts.conflicts;
        self.failures += counts.failures;
        self.unknown += counts.unknown;
        self.versions += counts.versions;
        self.operations += counts.operations;
        self.waits += counts.waits;
        self.flushed += counts.flushed;
        self.moved += counts.moved;
        self.reclaimed += counts.reclaimed;
    }
}

impl Model {
    pub fn new_key(&mut self, kind: &'static str, client: u32) -> Key {
        self.next += 1;
        (kind, client, self.next)
    }

    /// Returns something of this client that certainly exists.
    pub fn pick(
        &self,
        kind: &'static str,
        client: u32,
        random: &mut Random,
    ) -> Option<(Key, State)> {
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

    /// Remembers a number that a saved row got, which no other row may get.
    pub fn add_number(&mut self, number: i64) {
        let is_new = self.numbers.insert(number);
        assert!(is_new, "number {number} was given out twice");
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

/// Why a change was not saved.
pub enum Failure {
    /// A statement inside a transaction failed, so it is certainly not saved.
    Inside(Error),
    /// The commit failed, or a statement that is its own transaction.
    AtCommit(Error),
    /// There was nothing to change, such as no job in a queue.
    NothingToDo,
}

pub type Attempt<T> = std::result::Result<T, Failure>;

/// An error of a statement inside a transaction, which is certainly not saved then.
pub fn inside(error: Error) -> Failure {
    Failure::Inside(error)
}

/// An error of a commit, or of a statement that is its own transaction.
pub fn at_commit(error: Error) -> Failure {
    Failure::AtCommit(error)
}
