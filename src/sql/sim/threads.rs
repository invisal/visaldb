//! The bank with real threads, for what the simulation cannot reach: there, others only continue
//! where the code waits, and here at any moment, also between two locks.
//!
//! The system decides who runs when, so a failure cannot be repeated with a seed. Nothing fails
//! or crashes here, so every client knows exactly what it has saved.

use std::{
    collections::{BTreeMap, HashSet},
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
    time::{Duration, Instant},
};

use super::{
    bank::{ACCOUNTS, Bank, transfer, undo_transfer},
    client::integer,
    model::{Attempt, Failure, Key},
    open,
    store::{Db, Sim},
    workload::Workload,
};
use crate::{
    Error,
    btree::collect_garbage,
    relational::check_integrity,
    store::MAIN_BRANCH,
    test_util::{Random, run},
};

const WRITERS: u32 = 8;

/// Longer than the retention, so that reclaim deletes while others read.
const TIME: Duration = Duration::from_secs(4);

/// Nothing here takes nearly as long, so whoever waits longer was forgotten.
const LONGEST_WAIT: Duration = Duration::from_secs(30);

struct Signal {
    thread: Thread,
    is_woken: AtomicBool,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.is_woken.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

/// Like `block_on`, but panics if nobody wakes it, so that the test does not hang.
fn wait_for<T>(future: impl Future<Output = T>) -> T {
    let signal = Arc::new(Signal {
        thread: thread::current(),
        is_woken: AtomicBool::new(false),
    });
    let waker = Waker::from(signal.clone());
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
            return value;
        }
        let start = Instant::now();
        while !signal.is_woken.swap(false, Ordering::Acquire) {
            assert!(start.elapsed() < LONGEST_WAIT, "waits forever");
            thread::park_timeout(LONGEST_WAIT);
        }
    }
}

/// What a writer did, as it was told.
#[derive(Default)]
struct Done {
    /// The transfers that must exist.
    transfers: Vec<Key>,
    /// The numbers of all entries that it ever added.
    numbers: Vec<i64>,
    commits: usize,
    conflicts: usize,
}

impl Done {
    /// Tries a change until it has no conflict.
    fn change<T>(&mut self, mut attempt: impl AsyncFnMut() -> Attempt<T>) -> T {
        loop {
            match wait_for(attempt()) {
                Ok(value) => {
                    self.commits += 1;
                    return value;
                }
                Err(Failure::Inside(error) | Failure::AtCommit(error)) => match error {
                    Error::Conflict { .. } => self.conflicts += 1,
                    error => panic!("{error}"),
                },
                Err(Failure::NothingToDo) => unreachable!("there is always something to do"),
            }
        }
    }
}

/// Moves money, and moves a third of it back.
fn write(db: &Db, client: u32, end: Instant) -> Done {
    let mut random = Random::from_seed(client.into());
    let mut done = Done::default();
    let mut seq = 0;
    while Instant::now() < end {
        if !done.transfers.is_empty() && random.below(3) == 0 {
            let index = random.below(done.transfers.len());
            let key = done.transfers.swap_remove(index);
            let own = [integer(key.1), integer(key.2)];
            done.change(async || undo_transfer(db, &own).await);
            continue;
        }
        seq += 1;
        let mut account = || 1 + random.below(ACCOUNTS as usize) as i64;
        let (from, to) = (account(), account());
        let amount = 1 + random.below(5_000) as i64;
        let own = [integer(client), integer(seq)];
        let numbers = done.change(async || transfer(db, &own, from, to, amount).await);
        done.numbers.extend(numbers);
        done.transfers.push(("transfer", client, seq));
    }
    done
}

/// Others are in the middle of their changes, but nobody may see that.
fn read(db: &Db, end: Instant) -> usize {
    let mut checks = 0;
    while Instant::now() < end {
        wait_for(Bank::check_rules(db, MAIN_BRANCH)).unwrap();
        let snapshot = wait_for(db.read(MAIN_BRANCH)).unwrap();
        assert_eq!(wait_for(check_integrity(&snapshot)).unwrap(), [""; 0]);
        checks += 1;
    }
    checks
}

/// What the server does next to its clients, but much more often. Returns how many flushes
/// wrote something, and how many objects were deleted.
fn care(db: &Db, end: Instant) -> (usize, usize) {
    let store = &db.store().store().store;
    let (mut flushed, mut reclaimed) = (0, 0);
    while Instant::now() < end {
        flushed += usize::from(wait_for(store.flush()).unwrap());
        reclaimed += wait_for(store.reclaim()).unwrap();
        match wait_for(collect_garbage(db.store())) {
            Ok(_) | Err(Error::GcRunning) => {}
            Err(error) => panic!("{error}"),
        }
        thread::sleep(Duration::from_millis(2));
    }
    (flushed, reclaimed)
}

fn move_money(has_log: bool) {
    let sim = Sim::for_threads(has_log);
    let db = open(&sim).unwrap();
    super::create_tables::<Bank>(&db, &sim);
    let end = Instant::now() + TIME;
    let checks = AtomicUsize::new(0);
    let (done, (flushed, reclaimed)) = thread::scope(|scope| {
        let db = &db;
        let writers = (0..WRITERS).map(|client| scope.spawn(move || write(db, client, end)));
        let writers: Vec<_> = writers.collect();
        scope.spawn(|| checks.store(read(db, end), Ordering::Relaxed));
        let care = scope.spawn(move || care(db, end));
        let done = writers.into_iter().map(|writer| writer.join().unwrap());
        (done.collect::<Vec<_>>(), care.join().unwrap())
    });

    // As it is now, and as another program finds it.
    check(&db, &done);
    let store = &db.store().store().store;
    let (waits, moved) = (store.waits(), store.moved());
    drop(db);
    check(&open(&sim).unwrap(), &done);

    let commits: usize = done.iter().map(|done| done.commits).sum();
    let conflicts: usize = done.iter().map(|done| done.conflicts).sum();
    let checks = checks.into_inner();
    let counts = format!(
        "{commits} commits, {conflicts} conflicts, {checks} checks, {waits} waits, \
         {moved} moved, {flushed} flushed, {reclaimed} reclaimed"
    );
    eprintln!("{counts}");
    assert!(commits > 200 && conflicts > 50 && checks > 5, "{counts}");
    assert!(moved > 100 && reclaimed > 10, "{counts}");
    assert!(!has_log || flushed > 10, "{counts}");
}

/// Compares the database with what all writers were told.
fn check(db: &Db, done: &[Done]) {
    run(Bank::check_rules(db, MAIN_BRANCH)).unwrap();
    let snapshot = run(db.read(MAIN_BRANCH)).unwrap();
    assert_eq!(run(check_integrity(&snapshot)).unwrap(), [""; 0]);
    db.store().store().store.check();
    let saved = done.iter().flat_map(|done| &done.transfers);
    let saved: BTreeMap<Key, u32> = saved.map(|key| (*key, 1)).collect();
    assert!(run(Bank::read_items(db, MAIN_BRANCH)).unwrap() == saved);
    let mut numbers = HashSet::new();
    for number in done.iter().flat_map(|done| &done.numbers) {
        assert!(
            numbers.insert(number),
            "number {number} was given out twice"
        );
    }
}

#[test]
fn threads_move_money() {
    move_money(false);
}

#[test]
fn threads_move_money_with_a_local_log() {
    move_money(true);
}
