//! A simulation of a whole database with several clients, whose network fails and which crashes.
//!
//! # What it proves
//!
//! - A confirmed change is never lost, except with the disk that has the local log. Then the
//!   database is as it was at some version, not older than the last flush.
//! - A server that was replaced confirms nothing that the new one does not have, except in its own
//!   log.
//! - A restore gives exactly what was there, also while others work.
//! - A failed change is saved completely or not at all.
//! - Clients that work at the same time do not break the rules of the workload, such as that no
//!   job is done twice.
//! - Indexes always fit their tables, and no client waits forever.
//!
//! # How it works
//!
//! The database is real, but S3 is the fake one of `store::s3::sim`. Clients take turns in one
//! thread, and can stop at any request to let others continue, also in the middle of a commit or
//! a compaction. A crash can come there too. Next to them, the local log is flushed and old
//! segments are deleted, as the server does, and someone restores main into another branch. A session
//! ends with a crash, the loss of the disk, or another server that takes over while the clients
//! go on. A model remembers what each client was told, and the database must have that. One
//! seed decides everything, so a failure can be repeated.
//!
//! What the clients do is a workload. `docs/guide/simulation.md` says how to write one.
//!
//! # What it does not test
//!
//! - Several threads. `threads` does, but only for transfers, and without failures.
//! - The disk cache.
//! - A restore of main itself, and changes to other branches. `store::s3::sim` does that.
//! - Damaged bytes.
//!
//! # How to run it
//!
//! ```text
//! VISALDB_SIM_MINUTES=60 cargo test --release simulate_sql_for_long -- --ignored --nocapture
//! ```
//!
//! `VISALDB_SIM_SEED=7` instead of the minutes repeats one seed. `simulate_queue_for_long` runs
//! the other workload.
//!
//! # Where the details are
//!
//! - `workload`: what a workload must say. `bank`, `queue`, `meter` and `inbox` are
//!   workloads. `inbox` is a queue table, and `queue` a normal table that is used as one.
//! - `client`: how a client makes a change, and what it knows after a failure.
//! - `model`: what the database must have.
//! - `scheduler`: who continues next.
//! - `restorer`: restores, and compares with what was there.
//! - `store`: the store that fails, and lets others continue.
//! - `threads`: the same bank with real threads. That is no simulation: no seed repeats it.

mod bank;
mod client;
mod inbox;
mod meter;
mod model;
mod queue;
mod restorer;
mod scheduler;
mod store;
mod threads;
mod workload;

use std::{
    cell::RefCell,
    task::{Context, Poll, Waker},
};

use bank::Bank;
use inbox::Inbox;
use meter::Meter;
use model::{Counts, Model};
use queue::Queue;
use scheduler::Clients;
use store::{Db, Pausing, Sim, version};
use workload::Workload;

use crate::{
    Database, Error, Result,
    relational::check_integrity,
    store::{Cache, MAIN_BRANCH, PAGE_SIZE, S3Store, s3::sim::is_simulated},
    test_util::{Random, for_long, run, with_seed},
};

/// Runs a workload with a few crashes, and checks after each what is there.
fn simulate<W: Workload>(seed: u64) -> Counts {
    let mut random = Random::from_seed(seed);
    let mut sim = Sim::new(!seed, seed % 2 == 1);
    let mut model = Model::default();
    let mut sessions = 5;
    while sessions > 0 {
        // Opening can fail too, and then nothing has changed.
        match run(open_later(&sim)) {
            Err(error) if !is_simulated(&error) => panic!("cannot open: {error}"),
            Err(_) => sessions -= 1,
            Ok(db) => {
                let cell = RefCell::new(model);
                begin::<W>(&db, &sim, &cell);
                let end = session::<W>(&sim, &db, &cell, None, &mut random, &mut sessions);
                // Without one, this was the last server.
                (sim, model) = end.unwrap_or_else(|| (sim.clone(), cell.into_inner()));
            }
        }
    }
    let model = RefCell::new(model);
    sim.without_faults(|| {
        let db = open(&sim).unwrap();
        begin::<W>(&db, &sim, &model);
        check::<W>(&db, &sim, &model, false);
    });
    Counts {
        operations: sim.request_count(),
        ..model.into_inner().counts
    }
}

/// Checks a database that was just opened, and creates the tables if it is the first time.
fn begin<W: Workload>(db: &Db, sim: &Sim, model: &RefCell<Model>) {
    model.borrow_mut().now = sim.now();
    if !std::mem::replace(&mut model.borrow_mut().has_tables, true) {
        create_tables::<W>(db, sim);
        let mut model = model.borrow_mut();
        model.is_disk_lost = false;
        model.see(version(db));
        model.flushed = version(db);
    }
    check::<W>(db, sim, model, true);
}

/// Lets the clients work until the server ends: it crashes, its disk is lost, or another one
/// takes over. `old` are the clients of the server before, if this one took over from it. They
/// do not know that yet.
///
/// Returns the machine for the next session, and what must be there. `None` for the same machine
/// and the same model.
fn session<W: Workload>(
    sim: &Sim,
    db: &Db,
    model: &RefCell<Model>,
    mut old: Option<&mut Clients<'_, W>>,
    random: &mut Random,
    sessions: &mut usize,
) -> Option<(Sim, Model)> {
    *sessions -= 1;
    let first_version = version(db);
    let mut clients = Clients::<W>::start(db, model, random);
    sim.pause_requests(true);
    for _ in 0..random.below(2_500) {
        if let Some(old) = &mut old
            && random.below(4) == 0
        {
            old.continue_one(random);
        }
        clients.continue_one(random);
        if random.below(150) == 0 {
            clients.break_connection(random);
        }
        if random.below(60) == 0 {
            check::<W>(db, sim, model, false);
        }
    }
    clients.check_nobody_waits_forever(random);
    check::<W>(db, sim, model, false);
    {
        let store = &db.store().store().store;
        let counts = &mut model.borrow_mut().counts;
        counts.versions += version(db) - first_version;
        counts.waits += store.waits();
        counts.moved += store.moved();
    }
    let end = match random.below(3) {
        0 if *sessions > 0 => Some(take_over(sim, model, &mut clients, random, sessions)),
        1 if sim.has_log() => {
            let mut model = model.borrow().clone();
            model.is_disk_lost = true;
            Some((sim.on_another_machine(), model))
        }
        _ => None,
    };
    // The clients are dropped now, wherever they are.
    sim.pause_requests(false);
    end
}

/// Another server opens the database, while the clients of this one go on. Then it has a session
/// of its own.
fn take_over<W: Workload>(
    sim: &Sim,
    model: &RefCell<Model>,
    clients: &mut Clients<'_, W>,
    random: &mut Random,
    sessions: &mut usize,
) -> (Sim, Model) {
    model.borrow_mut().is_replaced = true;
    let new_sim = sim.on_another_machine();
    let opened = {
        let mut opening = std::pin::pin!(open_later(&new_sim));
        loop {
            let mut context = Context::from_waker(Waker::noop());
            if let Poll::Ready(opened) = opening.as_mut().poll(&mut context) {
                break opened;
            }
            for _ in 0..random.below(6) {
                clients.continue_one(random);
            }
        }
    };
    let mut new_model = model.borrow().clone();
    new_model.is_replaced = false;
    // It does not have the log of the first.
    new_model.is_disk_lost = sim.has_log();
    match opened {
        // The old one can be faster each time.
        Err(Error::TakenOver) => (new_sim, new_model),
        Err(error) if is_simulated(&error) => (new_sim, new_model),
        Err(error) => panic!("cannot take over: {error}"),
        Ok(db) => {
            new_model.counts.taken_over += 1;
            let before = model.borrow().counts.commits;
            let new_model = RefCell::new(new_model);
            begin::<W>(&db, &new_sim, &new_model);
            let found = new_model.borrow().items.clone();
            let end = session(&new_sim, &db, &new_model, Some(clients), random, sessions);
            let late = model.borrow().counts.commits - before;
            if !sim.has_log() {
                // Its answers can come late, but the new server must have what they say.
                model.borrow().check_late_answers(&found);
            }
            let (sim, mut model) = end.unwrap_or_else(|| (new_sim.clone(), new_model.into_inner()));
            model.counts.confirmed_late += late;
            (sim, model)
        }
    }
}

fn open(sim: &Sim) -> Result<Db> {
    run(open_later(sim))
}

async fn open_later(sim: &Sim) -> Result<Db> {
    let store = S3Store::open_with(sim.objects.clone(), sim.options()).await?;
    let pausing = Pausing {
        store,
        sim: sim.clone(),
    };
    // Seals after a few rows, so that a time series is sealed all the time.
    Ok(Database::new(Cache::new(pausing, 64 * PAGE_SIZE)).with_seal_size(30, 8))
}

fn create_tables<W: Workload>(db: &Db, sim: &Sim) {
    sim.without_faults(|| {
        for sql in W::SCHEMA {
            run(db.execute(MAIN_BRANCH, sql, &[])).unwrap();
        }
        // So that they are there if the disk is lost.
        run(db.store().store().store.flush()).unwrap();
    });
}

/// Compares the database with what the clients know. `is_new` if it was just opened.
fn check<W: Workload>(db: &Db, sim: &Sim, model: &RefCell<Model>, is_new: bool) {
    sim.without_faults(|| {
        let snapshot = run(db.read(MAIN_BRANCH)).unwrap();
        assert_eq!(run(check_integrity(&snapshot)).unwrap(), [""; 0]);
        db.store().store().store.check();
        drop(snapshot);
        run(W::check_rules(db, MAIN_BRANCH)).unwrap();
        let items = run(W::read_items(db, MAIN_BRANCH)).unwrap();
        let mut model = model.borrow_mut();
        if model.is_disk_lost {
            model.go_back(&items, version(db));
        }
        model.check(&items, version(db), is_new);
    });
}

/// Runs a workload with many seeds, and returns how much happened in total.
fn simulate_seeds<W: Workload>(seeds: std::ops::Range<u64>) -> Counts {
    const THREADS: usize = 4;
    let mut all = Counts::default();
    // Each simulation is in one thread, and shares nothing with the others.
    let run = |first| {
        let mut counts = Counts::default();
        for seed in seeds.clone().skip(first).step_by(THREADS) {
            counts.add(&with_seed(seed, || simulate::<W>(seed)));
        }
        counts
    };
    let run = &run;
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS)
            .map(|first| scope.spawn(move || run(first)))
            .collect();
        for thread in threads {
            all.add(&thread.join().expect("a simulation failed"));
        }
    });
    eprintln!("{all:?}");
    all
}

/// Clients must have met inside the store, and next to compaction, flushes and reclaim.
fn assert_store_was_busy(all: &Counts) {
    assert!(all.waits > 80 && all.moved > 5_000, "{all:?}");
    assert!(all.flushed > 1_000 && all.reclaimed > 1_000, "{all:?}");
    assert!(all.lost > 20 && all.taken_over > 25, "{all:?}");
    assert!(all.confirmed_late > 3, "{all:?}");
    assert!(all.restored > 600 && all.went_back > 600, "{all:?}");
}

#[test]
fn a_seed_always_gives_the_same_run() {
    for seed in 0..5 {
        assert_eq!(simulate::<Bank>(seed), simulate::<Bank>(seed));
        assert_eq!(simulate::<Queue>(seed), simulate::<Queue>(seed));
        assert_eq!(simulate::<Meter>(seed), simulate::<Meter>(seed));
        assert_eq!(simulate::<Inbox>(seed), simulate::<Inbox>(seed));
    }
}

#[test]
fn simulate_sql() {
    let all = simulate_seeds::<Bank>(0..80);
    // Enough must happen, and many must be saved together.
    assert!(all.commits > 5_000 && all.conflicts > 500, "{all:?}");
    assert!(all.failures > 200, "{all:?}");
    assert!(all.versions * 4 < all.commits as u64 * 3, "{all:?}");
    assert_store_was_busy(&all);
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn simulate_sql_for_long() {
    for_long(|seed| {
        simulate::<Bank>(seed);
    });
}

#[test]
fn simulate_queue() {
    // Enough seeds for more than 20 failures: fewer pages are written since the keys of a
    // page store their start once, and each write is one chance to fail.
    let all = simulate_seeds::<Queue>(0..55);
    assert!(all.commits > 5_000 && all.conflicts > 500, "{all:?}");
    assert!(all.unknown > 100 && all.failures > 20, "{all:?}");
    assert_store_was_busy(&all);
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn simulate_queue_for_long() {
    for_long(|seed| {
        simulate::<Queue>(seed);
    });
}

#[test]
fn simulate_inbox() {
    let all = simulate_seeds::<Inbox>(0..40);
    assert!(all.commits > 5_000 && all.unknown > 100, "{all:?}");
    // The same clients on a normal table have more conflicts than commits, see
    // `simulate_queue`. Here only a changed message and a server that took over are one.
    assert!(all.conflicts * 20 < all.commits, "{all:?}");
    assert_store_was_busy(&all);
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn simulate_inbox_for_long() {
    for_long(|seed| {
        simulate::<Inbox>(seed);
    });
}

#[test]
fn simulate_meter() {
    let all = simulate_seeds::<Meter>(0..40);
    // Nothing conflicts: clients only add rows, and one seal runs at a time.
    assert!(all.commits > 10_000 && all.unknown > 100, "{all:?}");
    assert!(all.lost > 20 && all.taken_over > 25, "{all:?}");
    assert!(all.restored > 600 && all.went_back > 600, "{all:?}");
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn simulate_meter_for_long() {
    for_long(|seed| {
        simulate::<Meter>(seed);
    });
}
