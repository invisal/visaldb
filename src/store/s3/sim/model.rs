//! What the store must have, as far as the test knows.

use std::collections::BTreeMap;

use super::super::S3Store;
use crate::{
    btree::Snapshot,
    store::{MAIN_BRANCH, ObjectStore},
    test_util::{read_all, run},
};

pub type Records = BTreeMap<Vec<u8>, Vec<u8>>;
pub type Branches = BTreeMap<String, Records>;

pub fn read_branches<O: ObjectStore>(store: &S3Store<O>) -> Branches {
    let names: Vec<_> = store.state().current().keys().cloned().collect();
    let read = |name: &String| {
        let snapshot = run(Snapshot::open(store, name)).unwrap();
        (name.clone(), run(read_all(&snapshot)).unwrap())
    };
    names.iter().map(read).collect()
}

/// What the store must have, as far as the test knows.
pub struct Model {
    pub done: Branches,
    /// A change that failed, with its segment. The store may or may not save it later.
    pub unsure: Option<(u64, Branches)>,
    /// When the unsure change was made.
    pub unsure_time: u64,
    /// The branch that the unsure change restores. It has a new version even if its content is
    /// the same.
    pub unsure_restore: Option<String>,
    pub history: History,
}

/// What the objects had at any time.
pub struct History {
    /// What the store had, and since when.
    pub states: Vec<(u64, Branches)>,
    /// When a segment got a state for certain, with its index. Without a local log, each state
    /// is in a segment at once. With one, a flush that seemed to fail can have arrived, so any
    /// state after the last certain one can be there too.
    certain: Vec<(u64, usize)>,
}

impl History {
    /// Which states a restore to `time` can find.
    pub fn at(&self, time: u64) -> &[(u64, Branches)] {
        let certain = self.certain.iter().rev().find(|(at, _)| *at <= time);
        let first = certain.expect("a time after the start").1;
        let end = self.states.partition_point(|(at, _)| *at <= time);
        &self.states[first..end]
    }

    pub fn add(&mut self, time: u64, state: &Branches, is_certain: bool) {
        self.states.push((time, state.clone()));
        if is_certain {
            self.flushed(time);
        }
    }

    pub fn flushed(&mut self, time: u64) {
        self.certain.push((time, self.states.len() - 1));
    }
}

impl Model {
    /// A new database at this time, with nothing in it.
    pub fn new(start: u64) -> Self {
        let empty = Branches::from([(MAIN_BRANCH.to_owned(), Records::new())]);
        Self {
            done: empty.clone(),
            unsure: None,
            unsure_time: 0,
            unsure_restore: None,
            history: History {
                states: vec![(start, empty)],
                certain: vec![(start, 0)],
            },
        }
    }

    /// A change is in this segment, which may or may not have arrived.
    pub fn set_unsure(
        &mut self,
        sequence: u64,
        time: u64,
        content: Branches,
        restores: Option<String>,
    ) {
        self.unsure = Some((sequence, content));
        self.unsure_time = time;
        self.unsure_restore = restores;
    }

    /// The segment with the unsure change, if there is one.
    pub fn unsure_sequence(&self) -> Option<u64> {
        self.unsure.as_ref().map(|(sequence, _)| *sequence)
    }

    /// Another machine took over with this state, and everything after it is lost.
    pub fn go_back_to(&mut self, found: Branches, time: u64) {
        let states = &mut self.history.states;
        let kept = states.iter().rposition(|(_, state)| *state == found);
        states.truncate(kept.expect("a state that it had") + 1);
        self.history.flushed(time);
        self.done = found;
    }

    /// After opening: an unsure change is either there or not, and nothing else changed.
    pub fn settle_to(&mut self, found: Branches, step: usize) {
        let unsure = self.unsure.take().map(|(_, branches)| branches);
        assert!(
            found == self.done || Some(&found) == unsure.as_ref(),
            "wrong content after opening in step {step}"
        );
        if found != self.done {
            self.history.add(self.unsure_time, &found, true);
        }
        self.done = found;
    }
}
