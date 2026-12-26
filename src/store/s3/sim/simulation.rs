//! How each operation of the simulation runs, and what is checked after it.

use std::time::Duration;

use super::{
    super::{
        CLOCK, Durability, LocalLog, S3Options, S3Store,
        disk_cache::{DiskCache, PIECE},
    },
    counts::Counts,
    model::{Branches, Model, Records, read_branches},
    objects::SimObjects,
};
use crate::{
    btree::{WriteTxn, collect_garbage},
    store::{Error, MAIN_BRANCH, ObjectStore, PAGE_SIZE, PageStore, Restore, RestoreTo, Result},
    test_util::{Random, TemporaryDirectory, run},
};

/// The time when a simulation starts.
const START: u64 = 1_800_000_000_000;
/// How much later each step is.
const STEP: u64 = 1_000;

/// So that compaction, reclaim and eviction happen often.
fn options(cache: &DiskCache, log: Option<&TemporaryDirectory>, retention: u64) -> S3Options {
    S3Options {
        small_segment_bytes: 8 * PAGE_SIZE,
        small_segment_age: Duration::ZERO,
        compaction_bytes: 64 * PAGE_SIZE,
        retention: Duration::from_millis(retention),
        checkpoint_every: 4,
        disk_cache: Some(cache.clone()),
        durability: match log {
            Some(directory) => Durability::Local(LocalLog::new(directory.path())),
            None => Durability::S3,
        },
    }
}

/// An operation that ran, on a branch, and what came out.
pub struct Operation {
    branch: String,
    change: Change,
    result: Result<()>,
}

/// What an operation does to the content, if it works.
enum Change {
    /// It writes segments only.
    Nothing,
    /// A branch with this name, as a copy of the branch of the operation.
    Create(String),
    Delete,
    /// The branch of the operation goes back to a time, into the branch with the first name.
    /// What it was goes into the second.
    Restore(u64, String, Option<String>),
    /// The records that the branch of the operation has after it.
    Commit(Records),
}

impl Operation {
    fn is_commit(&self) -> bool {
        matches!(self.change, Change::Commit(_))
    }

    /// Whether it writes segments even with a local log, where other changes only go to the
    /// log.
    fn writes_segments(&self) -> bool {
        matches!(self.change, Change::Nothing | Change::Restore(..))
    }
}

/// The content after an operation, if it works.
pub struct Expected {
    content: Branches,
    /// The branch that it restores.
    restores: Option<String>,
}

pub struct Simulation {
    random: Random,
    objects: SimObjects,
    model: Model,
    counts: Counts,
    step: usize,
    clock: u64,

    store: Option<S3Store<SimObjects>>,
    /// A store that is replaced once the next one has opened.
    replacing: Option<S3Store<SimObjects>>,
    /// A store that another one took over. It must never change anything again.
    replaced: Option<S3Store<SimObjects>>,

    /// In half of the runs, reclaim deletes at once. In the others, a restore can go back.
    retention: u64,
    /// When the database certainly existed.
    created: Option<u64>,
    /// Shared by all stores, like by the databases of a server.
    cache: DiskCache,
    _cache_directory: TemporaryDirectory,

    /// With a local log, there are two machines, each with a log of its own. Another server
    /// that takes over is on the other machine.
    is_local: bool,
    machines: [TemporaryDirectory; 2],
    machine: usize,
    /// With a local log, what the objects may have: the content since the last flush that
    /// certainly worked. Another machine that takes over finds one of these.
    flushable: Vec<Branches>,
    /// When another machine last took over. A log from before that may never have been uploaded,
    /// and then a restore to a time before says so.
    log_lost_at: u64,

    /// The unsure segment before the operation. With a local log, a flush that failed leaves
    /// one that the model does not know, as it changes no content.
    unsure_before: Option<u64>,
    /// Whether the change that this step settled did something to the branch of its operation.
    is_touched: bool,
}

impl Simulation {
    pub fn new(seed: u64) -> Self {
        let mut random = Random::from_seed(seed);
        let objects = SimObjects::with_faults(seed, 5 + random.below(20));
        let model = Model::new(START);
        let directory = TemporaryDirectory::new("sim-cache");
        Self {
            random,
            objects,
            counts: Counts::default(),
            step: 0,
            clock: START,
            store: None,
            replacing: None,
            replaced: None,
            retention: if seed % 4 < 2 { 0 } else { 20 * STEP },
            created: None,
            cache: DiskCache::open(directory.path(), 3 * PIECE).unwrap(),
            _cache_directory: directory,
            is_local: seed % 2 == 1,
            machines: [
                TemporaryDirectory::new("sim-log-a"),
                TemporaryDirectory::new("sim-log-b"),
            ],
            machine: 0,
            flushable: vec![model.done.clone()],
            log_lost_at: 0,
            unsure_before: None,
            is_touched: false,
            model,
        }
    }

    pub fn begin_step(&mut self, step: usize) {
        self.step = step;
        self.clock = START + step as u64 * STEP;
        CLOCK.set(Some(self.clock));
    }

    pub fn is_open(&self) -> bool {
        self.store.is_some()
    }

    /// Whether changes are saved in a local log first.
    pub fn is_local(&self) -> bool {
        self.is_local
    }

    pub fn branch_count(&self) -> usize {
        self.model.done.len()
    }

    pub fn random_below(&mut self, limit: usize) -> usize {
        self.random.below(limit)
    }

    pub fn finish(mut self) -> Counts {
        self.counts.cached = self.cache.hits();
        self.counts
    }

    fn open_store(&self) -> &S3Store<SimObjects> {
        self.store.as_ref().expect("an open store")
    }

    /// What the store has now, read without faults.
    fn read_content(&self) -> Branches {
        self.objects
            .without_faults(|| read_branches(self.open_store()))
    }
}

/// Opening, and what must be there then.
impl Simulation {
    /// Tries to open the store, which can fail like everything else.
    pub fn open_and_check(&mut self) {
        let step = self.step;
        let log = self.is_local.then(|| &self.machines[self.machine]);
        let options = options(&self.cache, log, self.retention);
        match run(S3Store::open_with(self.objects.clone(), options)) {
            Ok(opened) => {
                opened.check();
                self.created.get_or_insert(self.clock);
                self.store = Some(opened);
                let found = self.read_content();
                if !self.is_local {
                    // What failed before may have arrived or not.
                    self.model.settle_to(found, step);
                } else if self.replacing.is_some() {
                    self.check_other_machine(found);
                } else {
                    self.check_same_machine(&found);
                }
                self.counts.reopened += 1;
                if let Some(old) = self.replacing.take() {
                    self.replaced = Some(old);
                    self.counts.taken_over += 1;
                }
            }
            Err(Error::Io(_)) => assert!(self.objects.take_happened(), "step {step}"),
            Err(error) => panic!("cannot open in step {step}: {error}"),
        }
    }

    /// Another machine does not have the log, so it finds what was flushed.
    fn check_other_machine(&mut self, found: Branches) {
        let step = self.step;
        assert!(
            self.flushable.contains(&found),
            "a state that was never flushed in step {step}"
        );
        if found != self.model.done {
            self.counts.lost += 1;
        }
        self.model.go_back_to(found, self.clock);
        self.log_lost_at = self.clock;
        self.flushable = vec![self.model.done.clone()];
    }

    /// The same machine: the log has everything.
    fn check_same_machine(&mut self, found: &Branches) {
        let step = self.step;
        assert!(
            *found == self.model.done,
            "a change of the log is lost in step {step}"
        );
        if self.flushable.len() > 1 {
            self.counts.recovered += 1;
        }
    }
}

/// A store that another one took over.
impl Simulation {
    /// Lets it try to write now and then, so that the new store can go on, and reclaim where
    /// the old one writes.
    pub fn check_replaced_store(&mut self) {
        let step = self.step;
        let Some(old) = &self.replaced else {
            return;
        };
        if self.random.below(8) != 0 {
            return;
        }
        if self.random.below(4) == 0 {
            let check = || run(old.check_newest(Duration::ZERO));
            let result = self.objects.without_faults(check);
            assert!(
                matches!(result, Err(Error::TakenOver)),
                "step {step}: {result:?}"
            );
        }
        let is_stale = match self.is_local {
            true => self.write_with_old_log(old),
            false => self.write_with_old_store(old),
        };
        if is_stale {
            self.counts.stale += 1;
        }
    }

    /// Returns whether it created a segment where reclaim deleted one.
    fn write_with_old_log(&self, old: &S3Store<SimObjects>) -> bool {
        let step = self.step;
        // It does not know yet that it was replaced, so it still logs. But what it logs
        // never gets into the objects.
        let write = || put(old, MAIN_BRANCH, b"old", b"writer", step);
        let result = self.objects.without_faults(write);
        assert!(
            matches!(result, Ok(()) | Err(Error::TakenOver)),
            "step {step}: {result:?}"
        );
        let flushed = self.objects.without_faults(|| run(old.flush()));
        assert!(
            !matches!(flushed, Ok(true)),
            "step {step}: the old store flushed"
        );
        matches!(flushed, Err(Error::CommitUnknown))
    }

    /// Returns whether it created a segment where reclaim deleted one.
    fn write_with_old_store(&self, old: &S3Store<SimObjects>) -> bool {
        let step = self.step;
        // Its own unsure change can be in a segment that the new store read, and then it
        // is saved, and the commit that read the content before it conflicts.
        let was_unsure = old.unsure_sequence().is_some();
        let write = || put(old, MAIN_BRANCH, b"old", b"writer", step);
        let result = self.objects.without_faults(write);
        let expected = matches!(result, Err(Error::TakenOver | Error::CommitUnknown))
            || was_unsure && matches!(result, Err(Error::Conflict { .. }));
        assert!(expected, "step {step}: {result:?}");
        // Its segment can go where reclaim deleted one, and that must not count.
        matches!(result, Err(Error::CommitUnknown))
    }
}

/// The operations.
impl Simulation {
    /// Prepares for an operation, and returns the branch for it.
    pub fn pick_branch(&mut self) -> String {
        self.objects.take_happened();
        self.unsure_before = self.open_store().unsure_sequence();
        let names: Vec<_> = self.model.done.keys().cloned().collect();
        names[self.random.below(names.len())].clone()
    }

    /// What is not saved is lost.
    pub fn crash(&mut self) {
        self.store = None;
    }

    /// The next step opens the new one, while the old one still runs.
    pub fn let_another_server_take_over(&mut self) {
        self.replacing = self.store.take();
        if self.is_local {
            self.machine = 1 - self.machine;
            // The machine of the store that was replaced before restarts.
            self.replaced = None;
        }
    }

    pub fn collect_garbage(&mut self, branch: String) -> Operation {
        let open = self.open_store();
        let moved = open.moved();
        let result = run(collect_garbage(open)).map(|_| ());
        let moved = open.moved() - moved;
        // GC flushes if a restore was only in the log.
        let is_flushed = open.is_flushed();
        self.counts.moved += moved;
        if is_flushed {
            self.flushable = vec![self.model.done.clone()];
            self.model.history.flushed(self.clock);
        }
        Operation {
            branch,
            change: Change::Nothing,
            result,
        }
    }

    /// Writes what is only in the local log into a segment.
    pub fn flush(&mut self, branch: String) -> Operation {
        let result = run(self.open_store().flush());
        if result.is_ok() {
            self.counts.flushed += 1;
            self.flushable = vec![self.model.done.clone()];
            self.model.history.flushed(self.clock);
        }
        Operation {
            branch,
            change: Change::Nothing,
            result: result.map(|_| ()),
        }
    }

    pub fn reclaim(&mut self, branch: String) -> Operation {
        let result = run(self.open_store().reclaim());
        self.counts.reclaimed += *result.as_ref().unwrap_or(&0);
        Operation {
            branch,
            change: Change::Nothing,
            result: result.map(|_| ()),
        }
    }

    /// This store is the newest, so it must never say otherwise.
    pub fn check_newest(&mut self, branch: String) -> Operation {
        Operation {
            branch,
            change: Change::Nothing,
            result: run(self.open_store().check_newest(Duration::ZERO)),
        }
    }

    pub fn create_branch(&mut self, branch: String) -> Operation {
        let new = format!("branch{}", self.step);
        let result = run(self.open_store().create_branch(&new, &branch)).map(|_| ());
        Operation {
            branch,
            change: Change::Create(new),
            result,
        }
    }

    pub fn delete_branch(&mut self, branch: String) -> Operation {
        let result = run(self.open_store().delete_branch(&branch));
        Operation {
            branch,
            change: Change::Delete,
            result,
        }
    }

    /// Goes back to a random time, in a new branch or the same one.
    pub fn restore(&mut self, branch: String) -> Operation {
        let (step, clock) = (self.step, self.clock);
        let created = self.created.unwrap();
        let oldest = created.max(clock.saturating_sub(self.retention));
        let time = clock - self.random.below((clock - oldest) as usize + 1) as u64;
        let new = format!("branch{step}");
        let is_new = self.random.below(2) == 0;
        let keeping = (self.random.below(2) == 0).then_some(new.as_str());
        let restore = Restore {
            from: &branch,
            time,
            to: match is_new {
                true => RestoreTo::New(&new),
                false => RestoreTo::Same { keeping },
            },
        };
        let result = run(self.open_store().restore(restore)).map(|changed| {
            assert!(changed <= time, "a change after the time in step {step}");
        });
        if self.is_local && result.is_ok() {
            self.model.history.flushed(clock);
            self.flushable = vec![self.model.done.clone()];
        }
        let keeping = keeping.filter(|_| !is_new).map(str::to_owned);
        let target = if is_new { new.clone() } else { branch.clone() };
        Operation {
            branch,
            change: Change::Restore(time, target, keeping),
            result,
        }
    }

    pub fn commit(&mut self, branch: String) -> Operation {
        let mut records = self.model.done[&branch].clone();
        let store = self.store.as_ref().expect("an open store");
        let result = change_records(store, &branch, &mut records, self.step, &mut self.random);
        Operation {
            branch,
            change: Change::Commit(records),
            result,
        }
    }
}

/// What must come out.
impl Simulation {
    /// An unsure change is always saved before the next one. With a local log, segments
    /// never change what the store has.
    pub fn settle_unsure_change(&mut self, operation: &Operation) {
        self.is_touched = false;
        let sequence = self.open_store().sequence();
        let model = &mut self.model;
        if let Some((_, content)) = model
            .unsure
            .take_if(|(unsure, _)| sequence >= *unsure && !self.is_local)
        {
            let before = std::mem::replace(&mut model.done, content);
            model.history.add(model.unsure_time, &model.done, true);
            self.counts.settled += 1;
            let name = &operation.branch;
            self.is_touched = model.done.get(name) != before.get(name)
                || model.unsure_restore.as_ref() == Some(name);
        }
    }

    /// Returns what the store has after the operation, if it works. Or `None` if there was
    /// nothing to restore, and the store said so.
    pub fn expect_content(&mut self, operation: &Operation) -> Option<Expected> {
        // The operation happens after the settled change, so a copy has what it saved.
        let mut content = self.model.done.clone();
        let mut restores = None;
        let name = &operation.branch;
        match &operation.change {
            Change::Nothing => {}
            Change::Restore(time, target, keeping) => {
                restores = Some(target.clone());
                if let Some(found) = self.expect_restored(operation, *time, target)? {
                    if let Some(keeping) = keeping {
                        content.insert(keeping.clone(), self.model.done[name].clone());
                    }
                    content.insert(target.clone(), found);
                }
            }
            Change::Create(new) => {
                if let Some(records) = self.model.done.get(name) {
                    content.insert(new.clone(), records.clone());
                }
            }
            Change::Delete => {
                content.remove(name);
            }
            Change::Commit(records) => {
                content.insert(name.clone(), records.clone());
            }
        }
        Some(Expected { content, restores })
    }

    /// Returns the records that the restore brings back, or `Some(None)` if it changes
    /// nothing. Or `None` if the branch was not found, as it should be.
    fn expect_restored(
        &mut self,
        operation: &Operation,
        time: u64,
        target: &str,
    ) -> Option<Option<Records>> {
        let step = self.step;
        let name = &operation.branch;
        let done = &self.model.done;
        let possible = self.model.history.at(time).iter();
        let mut possible = possible.map(|(_, state)| state.get(name));
        // Into the same branch, which the settled change deleted. The store refuses
        // that before it sends anything, so it fails, and nothing is restored.
        let is_gone = target == name && !done.contains_key(name);
        match &operation.result {
            Ok(()) => {
                assert!(!is_gone, "a deleted branch was restored in step {step}");
                let found = self.read_content()[target].clone();
                assert!(
                    possible.any(|state| state == Some(&found)),
                    "a state that never was at that time, in step {step}"
                );
                self.counts.restored += 1;
                if done.get(name) != Some(&found) {
                    self.counts.went_back += 1;
                }
                Some(Some(found))
            }
            Err(Error::BranchNotFound(_)) => {
                assert!(
                    possible.any(|state| state.is_none()) || !done.contains_key(name),
                    "a branch was not found in step {step}"
                );
                None
            }
            Err(_) if is_gone => Some(None),
            Err(_) => Some(possible.next_back().unwrap().cloned()),
        }
    }

    /// Checks that the operation could come out like this, and remembers what the store has
    /// now, or may have.
    pub fn check_result(&mut self, operation: Operation, expected: Expected) {
        let step = self.step;
        let is_commit = operation.is_commit();
        let writes_segments = operation.writes_segments();
        let is_touched = self.is_touched;
        let is_gone = !self.model.done.contains_key(&operation.branch);
        let can_be_lost = match operation.change {
            Change::Restore(time, ..) => self.is_local && time < self.log_lost_at,
            _ => false,
        };
        match operation.result {
            Ok(()) => {
                assert!(
                    !(is_touched && is_commit),
                    "a commit on old content in step {step}"
                );
                self.remember_saved(expected.content);
            }
            Err(Error::InvalidQuery(_)) if can_be_lost => {}
            // A segment of compaction, reclaim or a flush failed. That changes nothing here.
            Err(_) if self.is_local && writes_segments => {
                assert!(self.objects.take_happened(), "step {step}");
            }
            // It read the content from before the settled change.
            Err(Error::Conflict { .. }) if is_touched && is_commit => self.counts.conflicts += 1,
            Err(Error::BranchNotFound(_)) if is_touched && is_gone => {}
            Err(Error::CommitUnknown) => self.remember_unsure(expected),
            Err(Error::Io(_)) => self.check_not_sent(writes_segments),
            Err(error) => panic!("unexpected error in step {step}: {error}"),
        }
    }

    fn remember_saved(&mut self, content: Branches) {
        let step = self.step;
        if content != self.model.done {
            self.model.history.add(self.clock, &content, !self.is_local);
        }
        self.model.done = content;
        self.counts.changes += 1;
        if self.is_local {
            if self.flushable.last() != Some(&self.model.done) {
                self.flushable.push(self.model.done.clone());
            }
        } else if let Some(sequence) = self.open_store().unsure_sequence()
            && Some(sequence) != self.model.unsure_sequence()
        {
            // Compaction after GC fails quietly, and may leave an unsure change behind.
            assert!(
                self.model.unsure.is_none(),
                "two unsure changes in step {step}"
            );
            assert!(self.objects.take_happened(), "step {step}");
            let content = self.model.done.clone();
            self.model.set_unsure(sequence, self.clock, content, None);
        }
    }

    /// It was sent, but may not have arrived.
    fn remember_unsure(&mut self, expected: Expected) {
        let step = self.step;
        assert!(self.objects.take_happened(), "step {step}");
        assert!(
            self.model.unsure.is_none(),
            "two unsure changes in step {step}"
        );
        let sequence = self.open_store().unsure_sequence();
        let sequence = sequence.expect("an unsure change");
        let Expected { content, restores } = expected;
        self.model
            .set_unsure(sequence, self.clock, content, restores);
    }

    /// It was not sent, because reading or settling an unsure change failed.
    fn check_not_sent(&mut self, writes_segments: bool) {
        let step = self.step;
        assert!(self.objects.take_happened(), "step {step}");
        let sequence = self.open_store().unsure_sequence();
        // The segment with what a restore brings back, which changes no branch.
        if writes_segments
            && self.model.unsure.is_none()
            && let Some(sequence) = sequence
        {
            let content = self.model.done.clone();
            self.model.set_unsure(sequence, self.clock, content, None);
        }
        let known = match self.is_local {
            // A change of content only goes to the log, so it failed to read, which
            // changes nothing.
            true => self.unsure_before,
            false => self.model.unsure_sequence(),
        };
        assert_eq!(sequence, known, "step {step}");
    }

    /// A change that failed is not visible until it is settled.
    pub fn check_content(&self) {
        let step = self.step;
        let found = self.read_content();
        assert!(found == self.model.done, "wrong content in step {step}");
        self.open_store().check();
    }
}

fn put<O: ObjectStore>(
    store: &S3Store<O>,
    branch: &str,
    key: &[u8],
    value: &[u8],
    step: usize,
) -> Result<()> {
    let mut txn = run(WriteTxn::begin(store, branch))?;
    run(txn.put(key, value))?;
    run(txn.put(b"step", &step.to_be_bytes()))?;
    run(txn.commit()).map(|_| ())
}

/// Changes random records, in the store and in `records`.
fn change_records<O: ObjectStore>(
    store: &S3Store<O>,
    branch: &str,
    records: &mut Records,
    step: usize,
    random: &mut Random,
) -> Result<()> {
    let mut txn = run(WriteTxn::begin(store, branch))?;
    for _ in 0..random.below(8) {
        let (key, value) = (random.bytes(5), random.bytes(3_000));
        run(txn.put(&key, &value))?;
        records.insert(key, value);
    }
    if let Some(key) = records.keys().nth(random.below(20)).cloned() {
        run(txn.delete(&key))?;
        records.remove(&key);
    }
    if random.below(8) == 0 {
        let value = vec![step as u8; 20 * PAGE_SIZE];
        run(txn.put(b"large", &value))?;
        records.insert(b"large".to_vec(), value);
    }
    // So that each change really is one.
    let value = step.to_be_bytes();
    run(txn.put(b"step", &value))?;
    records.insert(b"step".to_vec(), value.to_vec());
    run(txn.commit()).map(|_| ())
}
