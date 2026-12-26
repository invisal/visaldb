//! What the clients were told about their changes, and so what the database must have.

use std::collections::{BTreeMap, BTreeSet};

use crate::{Error, store::s3::sim::is_simulated, test_util::Random};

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

/// Something that happened to an item.
#[derive(Clone, Copy)]
enum Event {
    /// A client changed it. The answer came at `end`, or there is none, and then nobody knows
    /// whether it was saved.
    Change {
        start: u64,
        end: Option<u64>,
        after: State,
    },
    /// The database was opened again at this version, and then it was certain.
    Settled { version: u64, state: State },
}

#[derive(Clone, Default)]
pub struct Model {
    pub items: BTreeMap<Key, Known>,
    /// What happened to each item, to know what it was at an earlier version.
    events: BTreeMap<Key, Vec<Event>>,
    /// Every version of the main branch that was seen, and when it was first.
    versions: Vec<(u64, u64)>,
    /// The time, in milliseconds since 1970.
    pub now: u64,
    /// A flush has certainly saved this version, so losing the disk cannot lose it.
    pub flushed: u64,
    /// The local log is gone, and the database was not opened since.
    pub is_disk_lost: bool,
    /// Another server opens the database, or has done so.
    pub is_replaced: bool,
    pub has_tables: bool,
    next: u32,
    /// All that an `AUTOINCREMENT` column ever gave out, and when.
    numbers: BTreeMap<i64, u64>,
    pub counts: Counts,
}

/// How often each thing happened, so that a test can check that it really tried them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
    /// Times that confirmed changes were lost with the disk.
    pub lost: usize,
    /// Times that another server took over while clients were working.
    pub taken_over: usize,
    /// Changes that a server confirmed after it was replaced: in its own log, or an answer that
    /// came late.
    pub confirmed_late: usize,
    /// Restores that were compared, while others were working.
    pub restored: usize,
    /// Those to a version that was not the newest any more.
    pub went_back: usize,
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
        self.lost += counts.lost;
        self.taken_over += counts.taken_over;
        self.confirmed_late += counts.confirmed_late;
        self.restored += counts.restored;
        self.went_back += counts.went_back;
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
        let before = self.numbers.insert(number, self.now);
        assert!(before.is_none(), "number {number} was given out twice");
    }

    /// Remembers what a client knows about its change now.
    pub fn remember(&mut self, key: Key, known: Known) {
        self.items.insert(key, known);
        let events = self.events.entry(key).or_default();
        match known {
            Known::Unanswered { after, .. } => events.push(Event::Change {
                start: self.now,
                end: None,
                after,
            }),
            Known::Is(state) => match events.last_mut() {
                Some(Event::Change { end, after, .. }) if *after == state => {
                    *end = Some(self.now);
                }
                // It was not saved.
                _ => drop(events.pop()),
            },
            Known::Failed { .. } => {}
        }
    }

    /// Remembers which version the main branch has now.
    pub fn see(&mut self, version: u64) {
        if self.newest_version() != version {
            self.versions.push((self.now, version));
        }
    }

    pub fn newest_version(&self) -> u64 {
        self.versions.last().map_or(0, |(_, version)| *version)
    }

    /// Since when the versions are known.
    pub fn first_seen(&self) -> u64 {
        self.versions[0].0
    }

    /// The version that was seen last at or before a time.
    pub fn version_at(&self, time: u64) -> u64 {
        let count = self.versions.partition_point(|(seen, _)| *seen <= time);
        self.versions[count.max(1) - 1].1
    }

    /// When a newer version than this one was first seen.
    fn seen_after(&self, version: u64) -> u64 {
        let later = self.versions.iter().find(|(_, seen)| *seen > version);
        later.map_or(u64::MAX, |(time, _)| *time)
    }

    /// What an item can have been at a version of the main branch.
    fn states_at(&self, key: Key, version: u64) -> BTreeSet<State> {
        let later = self.seen_after(version);
        let mut states = BTreeSet::from([None]);
        for event in self.events.get(&key).into_iter().flatten() {
            match *event {
                Event::Settled { version: at, state } => {
                    if at <= version {
                        states = BTreeSet::from([state]);
                    }
                }
                // Its client only began after this version was over.
                Event::Change { start, .. } if start > later => break,
                Event::Change { end, after, .. } => {
                    // Its client had the answer while this version, or one before, was there.
                    if end.is_some_and(|end| end < later) {
                        states.clear();
                    }
                    states.insert(after);
                }
            }
        }
        states
    }

    /// Compares with what an earlier version of the main branch has.
    pub fn check_version(&self, stored: &BTreeMap<Key, u32>, version: u64) {
        for key in stored.keys() {
            assert!(self.items.contains_key(key), "{key:?} was never added");
        }
        for key in self.items.keys() {
            let found = stored.get(key).copied();
            let states = self.states_at(*key, version);
            assert!(
                states.contains(&found),
                "{key:?} in version {version}: found {found:?}, expected one of {states:?}"
            );
        }
    }

    /// The disk was lost, and the database is at this version now. Everything after it is gone.
    pub fn go_back(&mut self, stored: &BTreeMap<Key, u32>, version: u64) {
        let newest = self.newest_version();
        assert!(
            (self.flushed..=newest).contains(&version),
            "version {version} after the disk was lost, of {} to {newest}",
            self.flushed
        );
        self.check_version(stored, version);
        self.counts.lost += usize::from(version < newest);
        let later = self.seen_after(version);
        self.numbers.retain(|_, given| *given < later);
        self.events.clear();
        for (key, known) in &mut self.items {
            let state = stored.get(key).copied();
            *known = Known::Is(state);
            self.events
                .insert(*key, vec![Event::Settled { version, state }]);
        }
        self.versions = vec![(self.now, version)];
        self.flushed = version;
        self.is_disk_lost = false;
    }

    /// This server was replaced. Compares what its clients were told with what the new one found
    /// when it had opened the database.
    pub fn check_late_answers(&self, found: &BTreeMap<Key, Known>) {
        for (key, known) in &self.items {
            let Known::Is(state) = *known else {
                continue;
            };
            let has = match found.get(key) {
                Some(Known::Is(has)) => *has,
                Some(other) => panic!("{key:?} is {other:?} after opening"),
                None => None,
            };
            assert!(
                state == has,
                "{key:?}: a server that was replaced said {state:?}, but there is {has:?}"
            );
        }
    }

    /// Whether an error is no mistake of the database.
    pub fn can_happen(&self, error: &Error) -> bool {
        is_simulated(error) || self.is_replaced && matches!(error, Error::TakenOver)
    }

    /// Compares with what is stored. After opening the database again, everything is certain.
    pub fn check(&mut self, stored: &BTreeMap<Key, u32>, version: u64, is_new: bool) {
        self.see(version);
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
            if is_new && !matches!(known, Known::Is(_)) {
                *known = Known::Is(found);
                let settled = Event::Settled {
                    version,
                    state: found,
                };
                self.events.entry(*key).or_default().push(settled);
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
