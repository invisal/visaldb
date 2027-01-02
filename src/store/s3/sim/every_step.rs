//! Every request of a story goes wrong once, in every way.
//!
//! The simulation picks failures at random, so it can miss a certain moment. This does not: it
//! runs a fixed story, and counts its requests. Then it runs the story again for each of them, and
//! that request fails, or the server crashes there: before it arrives, after, or halfway through a
//! delete of several objects.
//!
//! After an error, the story goes on, as a server would. At the end, or after the crash, the
//! database is opened on the same machine, and in another run on another one, which does not have
//! the local log. Then this must be true:
//!
//! - On the same machine, every confirmed change is there.
//! - On another machine, there is a state that is not older than the last flush.
//! - A change that failed is there completely or not at all.
//! - A restore gives what was there at any time within the retention.
//! - The server that was replaced cannot change the database any more, nor can its old log.
//! - The database still works: it can be changed, cleaned, and opened again.
//!
//! With a local log, the same happens at every operation of the disk: it fails, or the program ends
//! there. And after any of these, the power can fail too, so that what was not synced is lost.
//!
//! The same stories also run with the objects in a directory, as a database on one computer has
//! them. Then the log and the objects are on the same disk, there is no other machine, and no
//! request: every operation of the disk fails once, for the log and for the objects.
//!
//! What it does not test: two failures in one run, except for the power, and operations that
//! overlap.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::Duration,
};

use super::{
    super::{
        CLOCK, Durability, LocalLog, S3Options, S3Store,
        disk::{
            Disk,
            fake::{self, DiskFailure, FakeDisk},
        },
    },
    is_simulated,
    model::{Branches, Records, read_branches},
    objects::{Failure, Request, SimObjects, When},
};
use crate::{
    btree::{WriteTxn, collect_garbage},
    store::{
        DirObjects, Error, MAIN_BRANCH, ObjectStore, PAGE_SIZE, PageStore, Restore, RestoreTo,
        Result,
    },
    test_util::{Random, TemporaryDirectory, run},
};

type Store<P> = S3Store<<P as Place>::Objects>;

/// Where the objects are: in a simulated S3, or in a directory on the disk of the first machine.
trait Place: Sync {
    type Objects: ObjectStore + 'static;
    /// Whether another machine can open the database too.
    const IS_SHARED: bool;

    fn new(disk: &FakeDisk, machine: &Path) -> Self;

    /// The objects, as a server that starts finds them.
    fn open(&self) -> Result<Self::Objects>;

    fn log(machine: &Path) -> PathBuf {
        machine.join("log")
    }

    /// Plans what goes wrong at the request with this number.
    fn plan(&self, _request: usize, _failure: Failure) {}

    fn requests(&self) -> Vec<Request> {
        Vec::new()
    }

    fn has_crashed(&self) -> bool {
        false
    }

    fn has_planned_failure_passed(&self) -> bool {
        false
    }

    fn restart(&self) {}

    fn without_faults<T>(&self, work: impl FnOnce() -> T) -> T {
        work()
    }
}

impl Place for SimObjects {
    type Objects = Self;
    const IS_SHARED: bool = true;

    fn new(_: &FakeDisk, _: &Path) -> Self {
        Self::default()
    }

    fn open(&self) -> Result<Self> {
        Ok(self.clone())
    }

    fn plan(&self, request: usize, failure: Failure) {
        self.plan(request, failure);
    }

    fn requests(&self) -> Vec<Request> {
        self.requests()
    }

    fn has_crashed(&self) -> bool {
        self.has_crashed()
    }

    fn has_planned_failure_passed(&self) -> bool {
        self.has_planned_failure_passed()
    }

    fn restart(&self) {
        self.restart();
    }

    fn without_faults<T>(&self, work: impl FnOnce() -> T) -> T {
        self.without_faults(work)
    }
}

/// A directory with the log in it, as `visaldb serve` and `visaldb query` have it.
struct Directory {
    disk: FakeDisk,
    path: PathBuf,
}

impl Place for Directory {
    type Objects = DirObjects;
    const IS_SHARED: bool = false;

    fn new(disk: &FakeDisk, machine: &Path) -> Self {
        Self {
            disk: disk.clone(),
            path: machine.join("database"),
        }
    }

    /// Each time anew, as a program that starts does: it makes safe what it finds.
    fn open(&self) -> Result<DirObjects> {
        let disk = Disk {
            fake: Some(self.disk.clone()),
        };
        DirObjects::open_on(disk, &self.path)
    }

    fn log(machine: &Path) -> PathBuf {
        machine.join("database/.log")
    }
}

/// When the story starts. Each of its steps is a second.
const START: u64 = 1_800_000_000_000;
const STEP: u64 = 1_000;
/// How many steps a restore can go back.
const RETENTION: usize = 9;

#[derive(Clone, Copy, Debug)]
enum Step {
    /// Puts a value of so many pages, which says when it was, and a small one.
    Commit(&'static str, &'static str, usize),
    /// A new branch, as a copy of main.
    Create(&'static str),
    Delete(&'static str),
    /// Brings a branch back as it was after a step, as a new one.
    RestoreNew(&'static str, usize, &'static str),
    /// Main goes back to what it was after a step, and what it was before is kept.
    RestoreMain(usize, &'static str),
    Flush,
    Gc,
    Reclaim,
    /// The server restarts. What only the local log has is recovered.
    Reopen,
}

use Step::*;

struct Story {
    /// After step 0, which creates the database.
    steps: &'static [Step],
    /// See [`S3Options::checkpoint_every`].
    checkpoint_every: u64,
}

const STORIES: [Story; 3] = [
    Story {
        steps: EVERYTHING,
        checkpoint_every: 3,
    },
    Story {
        steps: GC_AFTER_A_RESTORE,
        checkpoint_every: 1_000,
    },
    Story {
        steps: GC_BETWEEN_FLUSHES,
        checkpoint_every: 1_000,
    },
];

/// `k` and `m` never change, so compaction has something to move.
const EVERYTHING: &[Step] = &[
    Commit(MAIN_BRANCH, "k", 3),  // 1
    Commit(MAIN_BRANCH, "a", 6),  // 2
    Create("dev"),                // 3
    Commit("dev", "b", 4),        // 4
    Flush,                        // 5
    Commit(MAIN_BRANCH, "a", 6),  // 6
    Commit(MAIN_BRANCH, "m", 2),  // 7
    Delete("dev"),                // 8
    Gc,                           // 9
    RestoreNew("dev", 7, "old"),  // 10
    Commit("old", "b", 3),        // 11
    Gc,                           // 12
    Commit(MAIN_BRANCH, "c", 2),  // 13
    Reopen,                       // 14
    Commit(MAIN_BRANCH, "a", 12), // 15
    Flush,                        // 16
    Reclaim,                      // 17
    Commit(MAIN_BRANCH, "c", 1),  // 18
    RestoreMain(15, "kept"),      // 19
    Delete("old"),                // 20
    Commit(MAIN_BRANCH, "d", 1),  // 21
    Gc,                           // 22
    Commit("kept", "a", 2),       // 23
    Flush,                        // 24
    Commit(MAIN_BRANCH, "d", 0),  // 25
    Reclaim,                      // 26
    Commit(MAIN_BRANCH, "e", 1),  // 27
    Delete("kept"),               // 28
];

/// GC runs after a branch that a restore made has changed, and only then is there a checkpoint. A
/// restore to the time in between needs what the branch had (docs/lessons/030).
const GC_AFTER_A_RESTORE: &[Step] = &[
    Commit(MAIN_BRANCH, "k", 1), // 1
    Commit(MAIN_BRANCH, "a", 6), // 2
    Flush,                       // 3
    Commit(MAIN_BRANCH, "a", 6), // 4
    Flush,                       // 5
    Gc,                          // 6
    Create("dev"),               // 7
    Commit("dev", "b", 3),       // 8
    Flush,                       // 9
    Delete("dev"),               // 10
    Commit(MAIN_BRANCH, "a", 5), // 11
    Gc,                          // 12
    Commit(MAIN_BRANCH, "a", 4), // 13
    RestoreNew("dev", 9, "old"), // 14
    Commit("old", "b", 2),       // 15
    Gc,                          // 16
    Reclaim,                     // 17
    Commit(MAIN_BRANCH, "a", 3), // 18
];

/// GC runs while the newest state is only in the log, and then there is a checkpoint. If the disk
/// is lost, the older state of the last flush is needed (docs/lessons/010).
const GC_BETWEEN_FLUSHES: &[Step] = &[
    Commit(MAIN_BRANCH, "k", 1), // 1
    Commit(MAIN_BRANCH, "a", 6), // 2
    Flush,                       // 3
    Commit(MAIN_BRANCH, "a", 6), // 4
    Flush,                       // 5
    Gc,                          // 6
    Commit(MAIN_BRANCH, "m", 1), // 7
    Commit(MAIN_BRANCH, "m", 2), // 8
    Commit(MAIN_BRANCH, "m", 1), // 9
    Commit(MAIN_BRANCH, "m", 2), // 10
    Commit(MAIN_BRANCH, "m", 1), // 11
    Commit(MAIN_BRANCH, "m", 2), // 12
    Commit(MAIN_BRANCH, "m", 1), // 13
    Commit(MAIN_BRANCH, "m", 2), // 14
    Commit(MAIN_BRANCH, "a", 5), // 15
    Flush,                       // 16
    Commit(MAIN_BRANCH, "a", 4), // 17
    Gc,                          // 18
    Reclaim,                     // 19
    Commit(MAIN_BRANCH, "m", 1), // 20
];

/// What the database may have, as far as whoever uses it knows.
struct Model {
    /// More than one if nobody knows whether a change was saved.
    now: Vec<Branches>,
    /// The same after each step.
    history: Vec<Vec<Branches>>,
    /// The step after which the segments certainly had everything. If the disk is lost, the
    /// database is as it was then, or newer.
    flushed: usize,
    /// The step after which the objects certainly had everything, also the uploaded logs. If
    /// the disk is lost, a restore to a time before is still exact.
    uploaded: usize,
    /// The step of the newest segment at that time that changed something. If a later log is
    /// lost, the objects do not say when after this segment something changed. Those that
    /// opening and compaction write do not help, as the log can have had more.
    changed: usize,
}

impl Model {
    fn new() -> Self {
        let empty = vec![Branches::from([(MAIN_BRANCH.to_owned(), Records::new())])];
        Self {
            now: empty.clone(),
            history: vec![empty],
            flushed: 0,
            uploaded: 0,
            changed: 0,
        }
    }

    /// What each possible state becomes, or `None` where the step is not possible.
    fn after(&self, step: Step, number: usize) -> Vec<Option<Branches>> {
        let mut results = Vec::new();
        for state in &self.now {
            let mut change = |change: &dyn Fn(&mut Branches) -> Option<()>| {
                let mut state = state.clone();
                results.push(change(&mut state).map(|()| state));
            };
            match step {
                Commit(branch, key, pages) => change(&|state| {
                    state.get_mut(branch)?.extend(records(key, pages, number));
                    Some(())
                }),
                Create(name) => change(&|state| {
                    state.insert(name.to_owned(), state[MAIN_BRANCH].clone());
                    Some(())
                }),
                Delete(name) => change(&|state| state.remove(name).map(|_| ())),
                RestoreNew(from, then, to) => {
                    for old in &self.history[then] {
                        change(&|state| {
                            state.insert(to.to_owned(), old.get(from)?.clone());
                            Some(())
                        });
                    }
                }
                RestoreMain(then, keeping) => {
                    for old in &self.history[then] {
                        change(&|state| {
                            let main = old[MAIN_BRANCH].clone();
                            let before = state.insert(MAIN_BRANCH.to_owned(), main)?;
                            state.insert(keeping.to_owned(), before);
                            Some(())
                        });
                    }
                }
                Flush | Gc | Reclaim | Reopen => change(&|_| Some(())),
            }
        }
        results
    }

    /// What a restore to the time of a step can find.
    fn then(&self, step: usize, has_log: bool) -> impl Iterator<Item = &Branches> {
        let first = match has_log {
            true => step,
            false => step.min(self.uploaded),
        };
        self.history[first..=step].iter().flatten()
    }
}

fn records(key: &str, pages: usize, number: usize) -> Records {
    let large = vec![number as u8; pages * PAGE_SIZE + 10];
    Records::from([
        (key.as_bytes().to_vec(), large),
        (b"step".to_vec(), vec![number as u8]),
    ])
}

/// The objects, two machines, and what is on the first one.
struct World<P: Place> {
    story: &'static Story,
    objects: P,
    machines: [TemporaryDirectory; 2],
    /// The one of each machine.
    disks: [FakeDisk; 2],
    has_log: bool,
    model: Model,
    /// The step of the story.
    step: usize,
    store: Option<Store<P>>,
    /// How many pages compaction moved.
    moved: usize,
}

impl<P: Place> World<P> {
    fn new(story: &'static Story, has_log: bool) -> Self {
        let machines = ["every-step-a", "every-step-b"].map(TemporaryDirectory::new);
        let disks = [0, 1].map(|index: usize| FakeDisk::new(machines[index].path()));
        Self {
            story,
            objects: P::new(&disks[0], machines[0].path()),
            disks,
            machines,
            has_log,
            model: Model::new(),
            step: 0,
            store: None,
            moved: 0,
        }
    }

    fn set_step(&mut self, step: usize) {
        self.step = step;
        CLOCK.set(Some(time_of(step)));
    }

    /// So that checkpoints, compaction and reclaim happen in a short story.
    fn options(&self, machine: usize, retention: usize) -> S3Options {
        S3Options {
            small_segment_bytes: 4 * PAGE_SIZE,
            small_segment_age: Duration::ZERO,
            compaction_bytes: 64 * PAGE_SIZE,
            retention: Duration::from_millis(retention as u64 * STEP),
            checkpoint_every: self.story.checkpoint_every,
            disk_cache: None,
            durability: match self.has_log {
                true => Durability::Local(LocalLog {
                    fake_disk: Some(self.disks[machine].clone()),
                    ..LocalLog::new(P::log(self.machines[machine].path()))
                }),
                false => Durability::S3,
            },
        }
    }

    async fn open(&self, machine: usize) -> Result<Store<P>> {
        let options = self.options(machine, RETENTION);
        S3Store::open_with(self.objects.open()?, options).await
    }

    /// Opens the store on the first machine. Only one thing goes wrong, so the second try works.
    async fn start(&mut self) {
        self.store = match self.open(0).await {
            Err(error) if is_simulated(&error) || is_of_disk(&error) => {
                self.end_if_killed().await;
                self.open(0).await
            }
            result => result,
        }
        .map(Some)
        .unwrap();
        self.look();
    }

    async fn tell_story(&mut self) {
        self.set_step(0);
        self.start().await;
        for (index, step) in self.story.steps.iter().enumerate() {
            self.set_step(index + 1);
            self.take_step(*step).await;
        }
    }

    /// Never returns if the program has ended.
    async fn end_if_killed(&self) {
        if self.disks[0].is_dead() {
            std::future::pending::<()>().await;
        }
    }

    async fn take_step(&mut self, step: Step) {
        let before = self.model.now.clone();
        let results = self.model.after(step, self.step);
        let is_always_possible = results.iter().all(Option::is_some);
        let after: Vec<_> = results.into_iter().flatten().collect();
        // It may crash from here on, and then either can be there.
        self.model.now = [before.clone(), after.clone()].concat();
        self.model.history.push(self.model.now.clone());

        if let Reopen = step {
            self.store = None;
            self.start().await;
            return;
        }
        let store = self.store.as_ref().unwrap();
        let moved = store.moved();
        let mut result = perform(store, step, self.step).await;
        if let Err(Error::Conflict { .. }) = result {
            // A change that seemed to fail was saved after all, so the client tries again.
            result = perform(store, step, self.step).await;
        }
        self.moved += store.moved() - moved;
        self.end_if_killed().await;
        if result.is_err() && self.disks[0].has_failed() {
            // Whoever runs the server starts it again. Then it is certain what was saved.
            self.store = None;
            self.start().await;
            return;
        }
        let has_failed = self.has_failed();
        match result {
            Ok(()) => self.model.now = after,
            Err(Error::CommitUnknown) if has_failed => {}
            // It says that nothing was saved.
            Err(error) if is_simulated(&error) && has_failed => self.model.now = before,
            Err(Error::BranchNotFound(_)) if !is_always_possible => self.model.now = before,
            Err(error) => panic!("{step:?} in step {}: {error}", self.step),
        }
        self.look();
    }

    /// Whether the request that should go wrong was made.
    fn has_failed(&self) -> bool {
        self.objects.has_planned_failure_passed()
    }

    /// Compares what can be read now with what may be there, and learns from it.
    fn look(&mut self) {
        let store = self.store.as_ref().unwrap();
        store.check();
        let found = self.objects.without_faults(|| read_branches(store));
        assert!(
            self.model.now.contains(&found),
            "wrong content after step {}",
            self.step
        );
        let is_certain = store.unsure_sequence().is_none();
        // With a log, an unsure segment changes nothing.
        if is_certain || self.has_log {
            self.model.now = vec![found];
        }
        let now = self.model.now.clone();
        *self.model.history.last_mut().unwrap() = now;
        if is_certain && (!self.has_log || store.is_flushed()) {
            self.model.flushed = self.step;
            if !self.has_log || !store.log().has_history() {
                self.model.uploaded = self.step;
                if self.model.now != self.model.history[self.model.changed] {
                    self.model.changed = self.step;
                }
            }
        }
    }

    /// Opens the database after the story, and checks everything.
    fn check_after(mut self, end: End) {
        let machine = usize::from(end == End::OnAnotherMachine);
        self.objects.restart();
        let old = self.store.take();
        // On the same machine, the old server is gone. Another one takes over from it.
        let old = old.filter(|_| machine == 1);
        match end {
            End::AfterPowerFailure(seed) => {
                self.disks[0].lose_power(&mut Random::from_seed(seed));
            }
            _ => self.disks[0].restart(),
        }
        let last = self.step;
        self.set_step(last + 1);
        let mut store = run(self.open(machine)).unwrap();
        store.check();
        let content = read_branches(&store);
        let has_everything = machine == 0 || !self.has_log;
        let is_expected = match has_everything {
            true => self.model.now.contains(&content),
            false => {
                let since = &self.model.history[self.model.flushed..];
                since.iter().flatten().any(|state| *state == content)
            }
        };
        assert!(is_expected, "wrong content after opening");

        if let Some(old) = old {
            self.check_replaced(&old);
            drop(old);
            assert!(
                read_branches(&store) == content,
                "the old server changed it"
            );
        }

        // A crash while it was created: nobody was told that there is a database.
        let first = if last == 0 { 1 } else { 0 };
        let oldest = (last + 1).saturating_sub(RETENTION).max(first);
        for step in oldest..=last {
            self.check_restore(&store, step, has_everything, false);
        }
        // With a longer retention, what is still there must be right too.
        drop(store);
        let options = self.options(machine, 1_000);
        store = run(S3Store::open_with(self.objects.open().unwrap(), options)).unwrap();
        for step in first..oldest {
            self.check_restore(&store, step, has_everything, true);
        }
        if machine == 1 {
            // The first machine has changes that everybody saw were lost. They stay lost, also
            // if the second one changed nothing.
            drop(store);
            store = run(self.open(0)).unwrap();
            assert!(read_branches(&store) == content, "an old log came back");
        }
        drop(store);
        store = run(self.open(machine)).unwrap();
        assert!(read_branches(&store) == content, "a restore changed others");

        // Some damage only shows later, such as page IDs that are used twice.
        let mut expected = content;
        type Clean<P> = fn(&Store<P>) -> Result<()>;
        let ways: [Clean<P>; 3] = [
            |store| run(store.flush()).map(|_| ()),
            |store| run(collect_garbage(store)).map(|_| ()),
            |store| run(store.reclaim()).map(|_| ()),
        ];
        for (index, clean) in ways.into_iter().enumerate() {
            self.set_step(last + 2 + index * RETENTION);
            let step = Commit(MAIN_BRANCH, "z", 5);
            run(perform(&store, step, self.step)).unwrap();
            let main = expected.get_mut(MAIN_BRANCH).unwrap();
            main.extend(records("z", 5, self.step));
            clean(&store).unwrap();
            store.check();
            assert!(read_branches(&store) == expected, "wrong after {index}");
            drop(store);
            store = run(self.open(machine)).unwrap();
            assert!(read_branches(&store) == expected, "wrong after opening");
        }
        if machine == 1 {
            // The log of the first machine is older than what the second one wrote.
            drop(store);
            let store = run(self.open(0)).unwrap();
            store.check();
            assert!(read_branches(&store) == expected, "an old log came back");
        }
    }

    /// The old server can still log, but nothing of it may get into the objects.
    fn check_replaced(&self, old: &Store<P>) {
        let result = run(perform(old, Commit(MAIN_BRANCH, "old", 1), 99));
        assert!(self.has_log || result.is_err(), "the old server saved");
        let flushed = run(old.flush());
        assert!(!matches!(flushed, Ok(true)), "the old server flushed");
    }

    /// Every branch that there was after a step comes back as it was. Or it says that the history
    /// of that time is deleted, if that can be.
    fn check_restore(
        &self,
        store: &Store<P>,
        step: usize,
        has_everything: bool,
        can_be_deleted: bool,
    ) {
        let states: Vec<_> = self.model.then(step, has_everything).collect();
        // The log of that time, or one after it, was lost with the disk.
        let can_be_lost = !has_everything && step > self.model.changed;
        for from in [MAIN_BRANCH, "dev", "old", "kept"] {
            let restore = Restore {
                from,
                time: time_of(step),
                to: RestoreTo::New("restored"),
            };
            match run(store.restore(restore)) {
                Ok(_) => {
                    let found = read_branches(store).remove("restored");
                    let is_known = states.iter().any(|state| state.get(from) == found.as_ref());
                    assert!(is_known, "a wrong {from} from step {step}");
                    run(store.delete_branch("restored")).unwrap();
                }
                Err(Error::BranchNotFound(_)) => {
                    let can_miss = states.iter().any(|state| !state.contains_key(from));
                    assert!(can_miss, "no {from} from step {step}");
                }
                Err(Error::InvalidQuery(_)) if can_be_deleted || can_be_lost => {}
                Err(error) => panic!("restore of {from} to step {step}: {error}"),
            }
        }
    }
}

/// What happens after the story, before the database is opened again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    OnTheSameMachine,
    /// Also on the same one. The number decides what of the unsynced is lost.
    AfterPowerFailure(u64),
    /// The first server may still run.
    OnAnotherMachine,
}

/// Without a log, there is nothing on the disk.
fn ends<P: Place>(has_log: bool) -> Vec<End> {
    let mut ends = vec![End::OnTheSameMachine];
    if P::IS_SHARED {
        ends.push(End::OnAnotherMachine);
    }
    if has_log {
        ends.extend((0..3).map(End::AfterPowerFailure));
    }
    ends
}

fn is_of_disk(error: &Error) -> bool {
    matches!(error, Error::Io(error) if fake::is_simulated(error))
}

fn time_of(step: usize) -> u64 {
    START + step as u64 * STEP
}

async fn perform<O: ObjectStore>(store: &S3Store<O>, step: Step, number: usize) -> Result<()> {
    match step {
        Commit(branch, key, pages) => {
            let mut txn = WriteTxn::begin(store, branch).await?;
            for (key, value) in records(key, pages, number) {
                txn.put(&key, &value).await?;
            }
            txn.commit().await.map(|_| ())
        }
        Create(name) => store.create_branch(name, MAIN_BRANCH).await.map(|_| ()),
        Delete(name) => store.delete_branch(name).await,
        RestoreNew(from, then, to) => {
            let restore = Restore {
                from,
                time: time_of(then),
                to: RestoreTo::New(to),
            };
            store.restore(restore).await.map(|_| ())
        }
        RestoreMain(then, keeping) => {
            let restore = Restore {
                from: MAIN_BRANCH,
                time: time_of(then),
                to: RestoreTo::Same {
                    keeping: Some(keeping),
                },
            };
            store.restore(restore).await.map(|_| ())
        }
        Flush => store.flush().await.map(|_| ()),
        Gc => collect_garbage(store).await.map(|_| ()),
        Reclaim => store.reclaim().await.map(|_| ()),
        Reopen => unreachable!("the world does that"),
    }
}

/// Runs the story until it ends, or the server crashes.
fn tell<P: Place>(world: &mut World<P>) {
    use std::{pin::pin, task::Context, task::Waker};
    let is_pending = {
        let story = pin!(world.tell_story());
        let poll = story.poll(&mut Context::from_waker(Waker::noop()));
        poll.is_pending()
    };
    let has_ended = world.objects.has_crashed() || world.disks[0].is_dead();
    assert_eq!(is_pending, has_ended);
}

/// Everything that can go wrong at a request.
fn failures(request: &Request) -> Vec<Failure> {
    let changes = matches!(request.name, "PUT" | "DELETE");
    let mut all = Vec::new();
    for is_crash in [false, true] {
        let mut add = |when| all.push(Failure { when, is_crash });
        add(When::Before);
        if request.key_count > 1 {
            add(When::Halfway);
        }
        if changes {
            add(When::After);
        }
    }
    all
}

/// Says what went wrong if the test fails.
struct Case(String);

impl Drop for Case {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("failed with {}", self.0);
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Fault {
    None,
    Request(usize, Failure),
    Disk(usize, DiskFailure),
}

/// What a story does if nothing fails.
struct Told {
    story: &'static Story,
    requests: Vec<Request>,
    operations: Vec<&'static str>,
    moved: usize,
}

impl Told {
    fn new<P: Place>(story: &'static Story, has_log: bool) -> Self {
        let mut world = World::<P>::new(story, has_log);
        tell(&mut world);
        Self {
            story,
            requests: world.objects.requests(),
            operations: world.disks[0].operations(),
            moved: world.moved,
        }
    }

    fn faults(&self) -> Vec<Fault> {
        let mut all = vec![Fault::None];
        for (number, request) in self.requests.iter().enumerate() {
            let failures = failures(request).into_iter();
            all.extend(failures.map(|failure| Fault::Request(number, failure)));
        }
        for number in 0..self.operations.len() {
            let failures = [DiskFailure::Error, DiskFailure::Kill];
            all.extend(failures.map(|failure| Fault::Disk(number, failure)));
        }
        all
    }

    /// Tells the story again, but with a fault, and checks what is there after it.
    fn check<P: Place>(&self, has_log: bool, fault: Fault, end: End) {
        let mut world = World::<P>::new(self.story, has_log);
        match fault {
            Fault::None => {}
            Fault::Request(number, failure) => world.objects.plan(number, failure),
            Fault::Disk(number, failure) => world.disks[0].plan(number, failure),
        }
        tell(&mut world);
        // The story must be the same each time, or some are never tried.
        match fault {
            Fault::None => {}
            Fault::Request(number, failure) => {
                let made = world.objects.requests();
                assert!(made[..=number] == self.requests[..=number], "another story");
                assert_eq!(world.objects.has_crashed(), failure.is_crash);
            }
            Fault::Disk(number, failure) => {
                let made = world.disks[0].operations();
                assert!(
                    made[..=number] == self.operations[..=number],
                    "another story"
                );
                assert_eq!(world.disks[0].is_dead(), failure == DiskFailure::Kill);
            }
        }
        world.check_after(end);
    }
}

const THREADS: usize = 4;

fn fail_at_every_request<P: Place>(has_log: bool) {
    let told: Vec<_> = STORIES.iter().map(|s| Told::new::<P>(s, has_log)).collect();
    let mut cases = Vec::new();
    for (index, story) in told.iter().enumerate() {
        for fault in story.faults() {
            cases.extend(
                ends::<P>(has_log)
                    .into_iter()
                    .map(|end| (index, fault, end)),
            );
        }
    }
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                while let Some((index, fault, end)) = cases.get(next.fetch_add(1, Relaxed)) {
                    let story = &told[*index];
                    let at = match fault {
                        Fault::None => String::new(),
                        Fault::Request(number, _) => format!("{:?}", story.requests[*number]),
                        Fault::Disk(number, _) => story.operations[*number].to_owned(),
                    };
                    let _case = Case(format!(
                        "story {index}, log: {has_log}, {fault:?} {at}, then {end:?}"
                    ));
                    story.check::<P>(has_log, *fault, *end);
                }
            });
        }
    });
    let moved: usize = told.iter().map(|story| story.moved).sum();
    let operation_count: usize = told.iter().map(|story| story.operations.len()).sum();
    let all: Vec<_> = told.iter().flat_map(|story| &story.requests).collect();
    eprintln!(
        "{} requests, {operation_count} operations of the disk, {} runs, {moved} pages moved",
        all.len(),
        cases.len()
    );

    // So that the test does not pass by doing nothing.
    assert!(!has_log || operation_count > 200);
    assert!(moved > 0, "nothing was compacted");
    if !P::IS_SHARED {
        // Objects are files, and a log becomes one with a second name.
        let operations = told.iter().flat_map(|story| &story.operations);
        let mut counts = std::collections::BTreeMap::new();
        for operation in operations {
            *counts.entry(*operation).or_insert(0) += 1;
        }
        for (name, least) in [("link", 30), ("set length", 10), ("remove directory", 3)] {
            assert!(counts.get(name) > Some(&least), "too few of {name}");
        }
        return;
    }
    let mut needed = vec![
        ("PUT", "segment/"),
        ("PUT", "checkpoint/"),
        ("DELETE", "segment/"),
        ("DELETE", "checkpoint/"),
    ];
    if has_log {
        needed.extend([("PUT", "log/"), ("DELETE", "log/")]);
    }
    for (name, prefix) in needed {
        let is_there = |request: &&Request| request.name == name && request.key.starts_with(prefix);
        assert!(all.iter().any(is_there), "no {name} of {prefix}");
    }
    // Both kinds: a full one, and one that is read on top of it.
    for (name, on_a_base) in [("PUT", false), ("PUT", true), ("DELETE", true)] {
        let is_there = all.iter().any(|request| {
            let is_kind =
                request.key.starts_with("checkpoint/") && request.key.contains('-') == on_a_base;
            request.name == name && is_kind
        });
        assert!(
            is_there,
            "no {name} of a checkpoint, on a base: {on_a_base}"
        );
    }
}

#[test]
fn every_request_goes_wrong_once_with_a_local_log() {
    fail_at_every_request::<SimObjects>(true);
}

#[test]
fn every_operation_of_the_disk_goes_wrong_once_in_a_directory() {
    fail_at_every_request::<Directory>(true);
}

#[test]
fn every_request_goes_wrong_once_without_a_log() {
    fail_at_every_request::<SimObjects>(false);
}
