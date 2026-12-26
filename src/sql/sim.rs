//! A simulation of a whole database with several clients, whose network fails and which crashes.
//!
//! # What it proves
//!
//! - A confirmed change is never lost.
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
//! segments are deleted, as the server does. A model remembers what each client was told, and the database must have that. One
//! seed decides everything, so a failure can be repeated.
//!
//! What the clients do is a workload. `docs/guide/simulation.md` says how to write one.
//!
//! # What it does not test
//!
//! - Several threads. `threads` does, but only for transfers, and without failures.
//! - Opening while others work, and the disk cache.
//! - Other branches and restore. `store::s3::sim` does that.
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
//! - `workload`: what a workload must say. `bank` and `queue` are workloads.
//! - `client`: how a client makes a change, and what it knows after a failure.
//! - `model`: what the database must have.
//! - `scheduler`: who continues next.
//! - `store`: the store that fails, and lets others continue.
//! - `threads`: the same bank with real threads. That is no simulation: no seed repeats it.

mod bank;
mod client;
mod model;
mod queue;
mod scheduler;
mod store;
mod threads;
mod workload;

use std::cell::RefCell;

use bank::Bank;
use model::{Counts, Model};
use queue::Queue;
use scheduler::Clients;
use store::{Db, Pausing, Sim};
use workload::Workload;

use crate::{
    Database, Result,
    relational::check_integrity,
    store::{Cache, MAIN_BRANCH, PAGE_SIZE, PageStore, S3Store, s3::sim::is_simulated},
    test_util::{Random, for_long, run, with_seed},
};

/// Runs a workload with a few crashes, and checks after each that nothing is lost.
fn simulate<W: Workload>(seed: u64) -> Counts {
    let mut random = Random::from_seed(seed);
    let sim = Sim::new(!seed, seed % 2 == 1);
    let model = RefCell::new(Model::default());
    for _ in 0..5 {
        let steps = random.below(2_500);
        // When it ends, everything that is not in the objects is gone, as after a crash.
        match session::<W>(&sim, &model, &mut random, steps) {
            Err(error) if !is_simulated(&error) => panic!("cannot open: {error}"),
            _ => {}
        }
    }
    sim.without_faults(|| session::<W>(&sim, &model, &mut random, 0))
        .unwrap();
    Counts {
        operations: sim.request_count(),
        ..model.into_inner().counts
    }
}

/// Opens the database, and lets the clients work until it ends.
fn session<W: Workload>(
    sim: &Sim,
    model: &RefCell<Model>,
    random: &mut Random,
    steps: usize,
) -> Result<()> {
    let db = open(sim)?;
    if !std::mem::replace(&mut model.borrow_mut().has_tables, true) {
        create_tables::<W>(&db, sim);
    }
    check::<W>(&db, sim, model, true);
    let first_version = version(&db, sim);

    let mut clients = Clients::<W>::start(&db, model, random);
    sim.pause_requests(true);
    for _ in 0..steps {
        clients.continue_one(random);
        if random.below(150) == 0 {
            clients.break_connection(random);
        }
        if random.below(60) == 0 {
            check::<W>(&db, sim, model, false);
        }
    }
    if steps > 0 {
        clients.check_nobody_waits_forever(random);
    }
    check::<W>(&db, sim, model, false);
    // The clients are dropped below, wherever they are.
    sim.pause_requests(false);
    let store = &db.store().store().store;
    let counts = &mut model.borrow_mut().counts;
    counts.versions += version(&db, sim) - first_version;
    counts.waits += store.waits();
    counts.moved += store.moved();
    Ok(())
}

fn open(sim: &Sim) -> Result<Db> {
    let store = run(S3Store::open_with(sim.objects.clone(), sim.options()))?;
    let pausing = Pausing {
        store,
        sim: sim.clone(),
    };
    Ok(Database::new(Cache::new(pausing, 64 * PAGE_SIZE)))
}

fn create_tables<W: Workload>(db: &Db, sim: &Sim) {
    sim.without_faults(|| {
        for sql in W::SCHEMA {
            run(db.execute(MAIN_BRANCH, sql, &[])).unwrap();
        }
    });
}

/// Compares the database with what the clients know. `is_new` if it was just opened.
fn check<W: Workload>(db: &Db, sim: &Sim, model: &RefCell<Model>, is_new: bool) {
    sim.without_faults(|| {
        let snapshot = run(db.read(MAIN_BRANCH)).unwrap();
        assert_eq!(run(check_integrity(&snapshot)).unwrap(), [""; 0]);
        db.store().store().store.check();
        drop(snapshot);
        run(W::check_rules(db)).unwrap();
        let items = run(W::read_items(db)).unwrap();
        model.borrow_mut().check(&items, is_new);
    });
}

/// How many commits there were, where those that were saved together count as one.
fn version(db: &Db, sim: &Sim) -> u64 {
    sim.without_faults(|| run(db.store().root(MAIN_BRANCH)).unwrap().version.0)
}

/// Runs a workload with many seeds, and returns how much happened in total.
fn simulate_seeds<W: Workload>(seeds: std::ops::Range<u64>) -> Counts {
    let mut all = Counts::default();
    for seed in seeds {
        all.add(&with_seed(seed, || simulate::<W>(seed)));
    }
    eprintln!("{all:?}");
    all
}

/// Clients must have met inside the store, and next to compaction, flushes and reclaim.
fn assert_store_was_busy(all: &Counts) {
    assert!(all.waits > 80 && all.moved > 5_000, "{all:?}");
    assert!(all.flushed > 1_000 && all.reclaimed > 1_000, "{all:?}");
}

#[test]
fn a_seed_always_gives_the_same_run() {
    for seed in 0..5 {
        assert_eq!(simulate::<Bank>(seed), simulate::<Bank>(seed));
        assert_eq!(simulate::<Queue>(seed), simulate::<Queue>(seed));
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
    let all = simulate_seeds::<Queue>(0..40);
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
