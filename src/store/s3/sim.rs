//! Objects that fail like a network does, and a test that runs a store on them.
//!
//! A request can fail before it arrives, or arrive and lose its answer. Another server can
//! open the database. Everything is decided by one seed:
//!
//! ```text
//! VISALDB_SIM_MINUTES=60 cargo test --release simulate_s3_for_long -- --ignored --nocapture
//! ```

use std::{
    collections::BTreeMap,
    future::poll_fn,
    io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::Poll,
};

use std::time::Duration;

use super::{
    Durability, LocalLog, S3Options, S3Store,
    disk_cache::{DiskCache, PIECE},
};
use crate::{
    btree::{Snapshot, WriteTxn, collect_garbage},
    store::{
        Error, MAIN_BRANCH, MemoryObjects, ObjectStore, PAGE_SIZE, PageStore, Put, Restore,
        RestoreTo, Result,
    },
    test_util::{Random, TemporaryDirectory, for_long, read_all, run, with_seed},
};

/// All clones are the same objects.
#[derive(Clone, Default)]
pub struct SimObjects {
    pub objects: MemoryObjects,
    faults: Arc<Mutex<Faults>>,
}

#[derive(Default)]
struct Faults {
    random: Random,
    /// One in this many requests fails, or none if 0.
    one_in: usize,
    paused: bool,
    /// Something failed since this was last asked.
    happened: bool,
    /// The next PUT waits once, before or after it arrives, so that a test can drop it.
    hold_next_put: Option<Hold>,
    /// The next PUT fails, after it arrived or not.
    fail_next_put: Option<Hold>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    BeforeArriving,
    AfterArriving,
}

#[derive(PartialEq, Eq)]
enum Fault {
    None,
    /// It fails without arriving.
    Before,
    /// It arrives, but its answer is lost.
    After,
}

const SIMULATED: &str = "simulated network failure";

fn error() -> Error {
    Error::Io(io::Error::other(SIMULATED))
}

/// Whether the error is one of those that these objects make up.
pub fn is_simulated(error: &Error) -> bool {
    matches!(error, Error::Io(error) if error.to_string() == SIMULATED)
}

impl SimObjects {
    pub fn with_faults(seed: u64, one_in: usize) -> Self {
        let objects = Self::default();
        {
            let mut faults = objects.lock();
            faults.random = Random::from_seed(seed);
            faults.one_in = one_in;
        }
        objects
    }

    fn lock(&self) -> MutexGuard<'_, Faults> {
        self.faults.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn hold_next_put(&self, hold: Hold) {
        self.lock().hold_next_put = Some(hold);
    }

    pub fn fail_next_put(&self, when: Hold) {
        self.lock().fail_next_put = Some(when);
    }

    /// Runs `work` without faults.
    pub fn without_faults<T>(&self, work: impl FnOnce() -> T) -> T {
        self.lock().paused = true;
        let result = work();
        self.lock().paused = false;
        result
    }

    /// Returns whether something failed since the last time this was asked.
    pub fn take_happened(&self) -> bool {
        std::mem::take(&mut self.lock().happened)
    }

    fn fault(&self, can_arrive: bool) -> Fault {
        let mut faults = self.lock();
        let one_in = faults.one_in;
        if faults.paused || one_in == 0 || faults.random.below(one_in) != 0 {
            return Fault::None;
        }
        faults.happened = true;
        if can_arrive && faults.random.below(2) == 0 {
            Fault::After
        } else {
            Fault::Before
        }
    }
}

/// Returns `Pending` once, as if waiting for the network.
async fn wait() {
    let mut waited = false;
    poll_fn(|context| {
        if std::mem::replace(&mut waited, true) {
            return Poll::Ready(());
        }
        context.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

impl ObjectStore for SimObjects {
    async fn put_new(&self, key: &str, bytes: Vec<u8>) -> Result<Put> {
        let hold = self.lock().hold_next_put.take();
        if hold == Some(Hold::BeforeArriving) {
            wait().await;
        }
        // A variable, because in the `match` the lock would be held during `self.fault`.
        let fail_next = self.lock().fail_next_put.take();
        let fault = match fail_next {
            Some(Hold::BeforeArriving) => Fault::Before,
            Some(Hold::AfterArriving) => Fault::After,
            None => self.fault(true),
        };
        if fault == Fault::Before {
            return Err(error());
        }
        let put = self.objects.put_new(key, bytes).await;
        if hold == Some(Hold::AfterArriving) {
            wait().await;
        }
        if fault == Fault::After {
            return Err(error());
        }
        put
    }

    async fn get_range(&self, key: &str, start: u64, length: u64) -> Result<Option<Vec<u8>>> {
        if self.fault(false) == Fault::Before {
            return Err(error());
        }
        self.objects.get_range(key, start, length).await
    }

    async fn list(&self, prefix: &str, after: Option<&str>) -> Result<Vec<String>> {
        if self.fault(false) == Fault::Before {
            return Err(error());
        }
        self.objects.list(prefix, after).await
    }

    async fn delete(&self, keys: &[String]) -> Result<()> {
        let fault = self.fault(true);
        if fault == Fault::Before {
            return Err(error());
        }
        self.objects.delete(keys).await?;
        if fault == Fault::After {
            return Err(error());
        }
        Ok(())
    }
}

type Records = BTreeMap<Vec<u8>, Vec<u8>>;
type Branches = BTreeMap<String, Records>;

pub fn read_branches<O: ObjectStore>(store: &S3Store<O>) -> Branches {
    let names: Vec<_> = store.state().current().keys().cloned().collect();
    let read = |name: &String| {
        let snapshot = run(Snapshot::open(store, name)).unwrap();
        (name.clone(), run(read_all(&snapshot)).unwrap())
    };
    names.iter().map(read).collect()
}

/// What the store must have, as far as the test knows.
struct Model {
    done: Branches,
    /// A change that failed, with its segment. The store may or may not save it later.
    unsure: Option<(u64, Branches)>,
    /// When the unsure change was made.
    unsure_time: u64,
    /// The branch that the unsure change restores. It has a new version even if its content is
    /// the same.
    unsure_restore: Option<String>,
    history: History,
}

/// What the objects had at any time.
struct History {
    /// What the store had, and since when.
    states: Vec<(u64, Branches)>,
    /// When a segment got a state for certain, with its index. Without a local log, each state
    /// is in a segment at once. With one, a flush that seemed to fail can have arrived, so any
    /// state after the last certain one can be there too.
    certain: Vec<(u64, usize)>,
}

impl History {
    /// Which states a restore to `time` can find.
    fn at(&self, time: u64) -> &[(u64, Branches)] {
        let certain = self.certain.iter().rev().find(|(at, _)| *at <= time);
        let first = certain.expect("a time after the start").1;
        let end = self.states.partition_point(|(at, _)| *at <= time);
        &self.states[first..end]
    }

    fn add(&mut self, time: u64, state: &Branches, is_certain: bool) {
        self.states.push((time, state.clone()));
        if is_certain {
            self.flushed(time);
        }
    }

    fn flushed(&mut self, time: u64) {
        self.certain.push((time, self.states.len() - 1));
    }
}

impl Model {
    /// After opening: an unsure change is either there or not, and nothing else changed.
    fn settle_to(&mut self, found: Branches, step: usize) {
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

/// How often each thing happened, so that a test can check that it really tried them.
#[derive(Default, Debug)]
struct Counts {
    changes: usize,
    /// Changes that failed, and were saved by the change after them.
    settled: usize,
    /// Commits that conflicted, as an unsure change before them was saved.
    conflicts: usize,
    reopened: usize,
    taken_over: usize,
    /// Pages that compaction moved into another segment.
    moved: usize,
    /// Segments and checkpoints that reclaim deleted.
    reclaimed: usize,
    /// Segments that a replaced store created where reclaim had deleted one.
    stale: usize,
    /// Reads from the disk cache.
    cached: u64,
    /// Flushes of a local log.
    flushed: usize,
    /// Times that a store with a local log opened again on the same machine, and found
    /// changes in it that no segment had.
    recovered: usize,
    /// Times that another machine took over, and changes in the old log were lost.
    lost: usize,
    /// Restores to an earlier time.
    restored: usize,
    /// Those to a state that was not the newest.
    went_back: usize,
}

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

/// Runs random changes, failures and takeovers on a store, and checks after each step that
/// it has what it should.
fn simulate(seed: u64) -> Counts {
    let mut random = Random::from_seed(seed);
    let objects = SimObjects::with_faults(seed, 5 + random.below(20));
    let empty = Branches::from([(MAIN_BRANCH.to_owned(), Records::new())]);
    // In half of the runs, reclaim deletes at once. In the others, a restore can go back.
    let retention = if seed % 4 < 2 { 0 } else { 20 * STEP };
    let start = 1_800_000_000_000;
    let mut model = Model {
        done: empty.clone(),
        unsure: None,
        unsure_time: 0,
        unsure_restore: None,
        history: History {
            states: vec![(start, empty)],
            certain: vec![(start, 0)],
        },
    };
    // When the database certainly existed.
    let mut created = None;
    let mut store: Option<S3Store<SimObjects>> = None;
    // A store that is replaced once the next one has opened.
    let mut replacing: Option<S3Store<SimObjects>> = None;
    // A store that another one took over. It must never change anything again.
    let mut replaced: Option<S3Store<SimObjects>> = None;
    let mut counts = Counts::default();
    // Shared by all stores, like by the databases of a server.
    let directory = TemporaryDirectory::new("sim-cache");
    let cache = DiskCache::open(directory.path(), 3 * PIECE).unwrap();
    // With a local log, there are two machines, each with a log of its own. Another server
    // that takes over is on the other machine.
    let local = seed % 2 == 1;
    let machines = [
        TemporaryDirectory::new("sim-log-a"),
        TemporaryDirectory::new("sim-log-b"),
    ];
    let mut machine = 0;
    let log = |machine: usize| local.then(|| &machines[machine]);
    // With a local log, what the objects may have: the content since the last flush that
    // certainly worked. Another machine that takes over finds one of these.
    let mut flushable = vec![model.done.clone()];
    for step in 0..150 {
        let clock = start + step as u64 * STEP;
        super::CLOCK.set(Some(clock));
        let Some(open) = &store else {
            let taking_over = replacing.is_some();
            match run(S3Store::open_with(
                objects.clone(),
                options(&cache, log(machine), retention),
            )) {
                Ok(opened) => {
                    opened.check();
                    created.get_or_insert(clock);
                    let found = objects.without_faults(|| read_branches(&opened));
                    if !local {
                        // What failed before may have arrived or not.
                        model.settle_to(found, step);
                    } else if taking_over {
                        assert!(
                            flushable.contains(&found),
                            "a state that was never flushed in step {step}"
                        );
                        if found != model.done {
                            counts.lost += 1;
                        }
                        let states = &mut model.history.states;
                        let kept = states.iter().rposition(|(_, state)| *state == found);
                        states.truncate(kept.expect("a state that it had") + 1);
                        model.history.flushed(clock);
                        model.done = found;
                        flushable = vec![model.done.clone()];
                    } else {
                        // The same machine: the log has everything.
                        assert!(
                            found == model.done,
                            "a change of the log is lost in step {step}"
                        );
                        if flushable.len() > 1 {
                            counts.recovered += 1;
                        }
                    }
                    store = Some(opened);
                    counts.reopened += 1;
                    if let Some(old) = replacing.take() {
                        replaced = Some(old);
                        counts.taken_over += 1;
                    }
                }
                Err(Error::Io(_)) => assert!(objects.take_happened(), "step {step}"),
                Err(error) => panic!("cannot open in step {step}: {error}"),
            }
            continue;
        };
        // Now and then, so that the new store can go on, and reclaim where the old one writes.
        let old = replaced.as_ref().filter(|_| random.below(8) == 0);
        if let Some(old) = old
            && random.below(4) == 0
        {
            let result = objects.without_faults(|| run(old.check_newest(Duration::ZERO)));
            assert!(
                matches!(result, Err(Error::TakenOver)),
                "step {step}: {result:?}"
            );
        }
        if let Some(old) = old.filter(|_| local) {
            // It does not know yet that it was replaced, so it still logs. But what it logs
            // never gets into the objects.
            let result = objects.without_faults(|| put(old, MAIN_BRANCH, b"old", b"writer", step));
            assert!(
                matches!(result, Ok(()) | Err(Error::TakenOver)),
                "step {step}: {result:?}"
            );
            let flushed = objects.without_faults(|| run(old.flush()));
            assert!(
                !matches!(flushed, Ok(true)),
                "step {step}: the old store flushed"
            );
            if matches!(flushed, Err(Error::CommitUnknown)) {
                counts.stale += 1;
            }
        } else if let Some(old) = old {
            // Its own unsure change can be in a segment that the new store read, and then it
            // is saved, and the commit that read the content before it conflicts.
            let was_unsure = old.unsure_sequence().is_some();
            let result = objects.without_faults(|| put(old, MAIN_BRANCH, b"old", b"writer", step));
            // Its segment can go where reclaim deleted one, and that must not count.
            if matches!(result, Err(Error::CommitUnknown)) {
                counts.stale += 1;
            }
            let expected = matches!(result, Err(Error::TakenOver | Error::CommitUnknown))
                || was_unsure && matches!(result, Err(Error::Conflict { .. }));
            assert!(expected, "step {step}: {result:?}");
        }
        objects.take_happened();
        // With a local log, a flush that failed leaves an unsure segment that the model does
        // not know, as it changes no content.
        let unsure_before = open.unsure_sequence();
        let names: Vec<_> = model.done.keys().cloned().collect();
        let name = names[random.below(names.len())].clone();
        let (step_does, result) = match random.below(18) {
            0 => {
                // A crash: what is not saved is lost.
                store = None;
                continue;
            }
            1 => {
                // Another server opens it.
                replacing = store.take();
                if local {
                    machine = 1 - machine;
                    // The machine of the store that was replaced before restarts.
                    replaced = None;
                }
                continue;
            }
            2 => {
                let moved = open.moved();
                let result = run(collect_garbage(open)).map(|_| ());
                counts.moved += open.moved() - moved;
                (Step::Gc, result)
            }
            13 if local => {
                let result = run(open.flush());
                if result.is_ok() {
                    counts.flushed += 1;
                    flushable = vec![model.done.clone()];
                    model.history.flushed(clock);
                }
                (Step::Gc, result.map(|_| ()))
            }
            14 => {
                let result = run(open.reclaim());
                counts.reclaimed += *result.as_ref().unwrap_or(&0);
                (Step::Gc, result.map(|_| ()))
            }
            // This one is the newest, so it must never say otherwise.
            15 => (Step::Gc, run(open.check_newest(Duration::ZERO))),
            16 | 17 if names.len() < 4 => {
                let oldest = created.unwrap().max(clock.saturating_sub(retention));
                let time = clock - random.below((clock - oldest) as usize + 1) as u64;
                let new = format!("branch{step}");
                let is_new = random.below(2) == 0;
                let keeping = (random.below(2) == 0).then_some(new.as_str());
                let restore = Restore {
                    from: &name,
                    time,
                    to: match is_new {
                        true => RestoreTo::New(&new),
                        false => RestoreTo::Same { keeping },
                    },
                };
                let result = run(open.restore(restore)).map(|changed| {
                    assert!(changed <= time, "a change after the time in step {step}");
                });
                if local && result.is_ok() {
                    model.history.flushed(clock);
                    flushable = vec![model.done.clone()];
                }
                let keeping = keeping.filter(|_| !is_new).map(str::to_owned);
                let target = if is_new { new.clone() } else { name.clone() };
                (Step::Restore(time, target, keeping), result)
            }
            3 if names.len() < 4 => {
                let new = format!("branch{step}");
                let result = run(open.create_branch(&new, &name)).map(|_| ());
                (Step::Create(new), result)
            }
            4 if name != MAIN_BRANCH => (Step::Delete, run(open.delete_branch(&name))),
            _ => {
                let mut records = model.done[&name].clone();
                let result = change(open, &name, &mut records, step, &mut random);
                (Step::Commit(records), result)
            }
        };
        // An unsure change is always saved before the next one. With a local log, segments
        // never change what the store has.
        let before = model.done.clone();
        let mut touched = false;
        if let Some((sequence, _)) = model.unsure
            && open.sequence() >= sequence
            && !local
        {
            model.done = model.unsure.take().unwrap().1;
            model.history.add(model.unsure_time, &model.done, true);
            counts.settled += 1;
            // Whether the settled change did something to the branch of this step.
            touched = model.done.get(&name) != before.get(&name)
                || model.unsure_restore.as_ref() == Some(&name);
        }
        // The step happens after the settled change, so a copy has what it saved.
        let mut next = model.done.clone();
        let is_commit = matches!(step_does, Step::Commit(_));
        let step_does_kind = match step_does {
            Step::Gc | Step::Restore(..) => StepKind::Segments,
            _ => StepKind::Content,
        };
        let mut restores = None;
        match step_does {
            Step::Gc => {}
            Step::Restore(time, target, keeping) => {
                let possible = model.history.at(time).iter();
                let mut possible = possible.map(|(_, state)| state.get(&name));
                // Into the same branch, which the settled change deleted. The store refuses
                // that before it sends anything, so it fails, and nothing is restored.
                let is_gone = target == name && !model.done.contains_key(&name);
                let found = match &result {
                    Ok(()) => {
                        assert!(!is_gone, "a deleted branch was restored in step {step}");
                        let found = objects.without_faults(|| read_branches(open));
                        let found = found[&target].clone();
                        assert!(
                            possible.any(|state| state == Some(&found)),
                            "a state that never was at that time, in step {step}"
                        );
                        counts.restored += 1;
                        if model.done.get(&name) != Some(&found) {
                            counts.went_back += 1;
                        }
                        Some(found)
                    }
                    Err(Error::BranchNotFound(_)) => {
                        assert!(
                            possible.any(|state| state.is_none())
                                || !model.done.contains_key(&name),
                            "a branch was not found in step {step}"
                        );
                        continue;
                    }
                    Err(_) if is_gone => None,
                    Err(_) => possible.next_back().unwrap().cloned(),
                };
                restores = Some(target.clone());
                if let Some(found) = found {
                    if let Some(keeping) = keeping {
                        next.insert(keeping, model.done[&name].clone());
                    }
                    next.insert(target, found);
                }
            }
            Step::Create(new) => {
                if let Some(records) = model.done.get(&name) {
                    next.insert(new, records.clone());
                }
            }
            Step::Delete => {
                next.remove(&name);
            }
            Step::Commit(records) => {
                next.insert(name.clone(), records);
            }
        }
        match result {
            Ok(()) => {
                assert!(
                    !(touched && is_commit),
                    "a commit on old content in step {step}"
                );
                if next != model.done {
                    model.history.add(clock, &next, !local);
                }
                model.done = next;
                counts.changes += 1;
                if local {
                    if flushable.last() != Some(&model.done) {
                        flushable.push(model.done.clone());
                    }
                } else if let Some(sequence) = open.unsure_sequence()
                    && Some(sequence) != model.unsure.as_ref().map(|(sequence, _)| *sequence)
                {
                    // Compaction after GC fails quietly, and may leave an unsure change behind.
                    assert!(model.unsure.is_none(), "two unsure changes in step {step}");
                    assert!(objects.take_happened(), "step {step}");
                    model.unsure = Some((sequence, model.done.clone()));
                    model.unsure_time = clock;
                    model.unsure_restore = None;
                }
            }
            // A segment of compaction, reclaim or a flush failed. That changes nothing here.
            Err(_) if local && matches!(step_does_kind, StepKind::Segments) => {
                assert!(objects.take_happened(), "step {step}");
            }
            // It read the content from before the settled change.
            Err(Error::Conflict { .. }) if touched && is_commit => counts.conflicts += 1,
            Err(Error::BranchNotFound(_)) if touched && !model.done.contains_key(&name) => {}
            // It was sent, but may not have arrived.
            Err(Error::CommitUnknown) => {
                assert!(objects.take_happened(), "step {step}");
                assert!(model.unsure.is_none(), "two unsure changes in step {step}");
                let sequence = open.unsure_sequence().expect("an unsure change");
                model.unsure = Some((sequence, next));
                model.unsure_time = clock;
                model.unsure_restore = restores;
            }
            // It was not sent, because reading or settling an unsure change failed.
            Err(Error::Io(_)) => {
                assert!(objects.take_happened(), "step {step}");
                // The segment with what a restore brings back, which changes no branch.
                if matches!(step_does_kind, StepKind::Segments)
                    && model.unsure.is_none()
                    && let Some(sequence) = open.unsure_sequence()
                {
                    model.unsure = Some((sequence, model.done.clone()));
                    model.unsure_time = clock;
                    model.unsure_restore = None;
                }
                let known = match local {
                    // A change of content only goes to the log, so it failed to read, which
                    // changes nothing.
                    true => unsure_before,
                    false => model.unsure.as_ref().map(|(sequence, _)| *sequence),
                };
                assert_eq!(open.unsure_sequence(), known, "step {step}");
            }
            Err(error) => panic!("unexpected error in step {step}: {error}"),
        }
        // A change that failed is not visible until it is settled.
        let found = objects.without_faults(|| read_branches(open));
        assert!(found == model.done, "wrong content in step {step}");
        open.check();
    }
    counts.cached = cache.hits();
    counts
}

/// Whether a step writes segments only, or changes the content.
enum StepKind {
    Segments,
    Content,
}

/// What a step does to the content, if it works.
enum Step {
    Gc,
    /// A branch with this name, as a copy of the branch of the step.
    Create(String),
    Delete,
    /// The branch of the step goes back to a time, into the branch with the first name. What
    /// it was goes into the second.
    Restore(u64, String, Option<String>),
    /// The records that the branch of the step has after it.
    Commit(Records),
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

fn change<O: ObjectStore>(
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

#[test]
fn simulate_s3_with_random_faults() {
    let mut total = Counts::default();
    for seed in 0..100 {
        let counts = with_seed(seed, || simulate(seed));
        total.changes += counts.changes;
        total.settled += counts.settled;
        total.conflicts += counts.conflicts;
        total.reopened += counts.reopened;
        total.taken_over += counts.taken_over;
        total.moved += counts.moved;
        total.reclaimed += counts.reclaimed;
        total.stale += counts.stale;
        total.cached += counts.cached;
        total.flushed += counts.flushed;
        total.recovered += counts.recovered;
        total.lost += counts.lost;
        total.restored += counts.restored;
        total.went_back += counts.went_back;
    }
    eprintln!("{total:?}");
    // So that the test does not pass by doing nothing.
    assert!(total.changes > 3_000, "{total:?}");
    assert!(total.settled > 100, "{total:?}");
    assert!(total.conflicts > 10, "{total:?}");
    assert!(total.reopened > 500, "{total:?}");
    assert!(total.taken_over > 50, "{total:?}");
    assert!(total.moved > 1_000, "{total:?}");
    assert!(total.reclaimed > 1_000, "{total:?}");
    assert!(total.stale > 10, "{total:?}");
    assert!(total.cached > 10_000, "{total:?}");
    assert!(total.flushed > 100, "{total:?}");
    assert!(total.recovered > 50, "{total:?}");
    assert!(total.lost > 20, "{total:?}");
    assert!(total.restored > 300, "{total:?}");
    assert!(total.went_back > 100, "{total:?}");
}

/// Seeds with which `simulate_s3_for_long` failed, so that what they found stays fixed.
const SEEDS_THAT_FAILED: &[u64] = &[
    // A restore into a branch that the delete just before deleted, after all.
    1797895366999416510,
    // With a local log: a flush failed, and then a commit failed to read.
    1797939547076445441,
];

#[test]
fn simulate_s3_with_seeds_that_failed() {
    for &seed in SEEDS_THAT_FAILED {
        with_seed(seed, || simulate(seed));
    }
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn simulate_s3_for_long() {
    for_long(|seed| {
        simulate(seed);
    });
}
