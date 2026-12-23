//! Runs a whole database on objects that fail like a network does, with several clients at once,
//! and opens it again from time to time, as after a crash.
//!
//! See `store::s3::sim` for the objects. Here too, everything is decided by one seed. All clients
//! run in one thread, and the seed decides who continues next. To look for new failures:
//!
//! ```text
//! VISALDB_SIM_MINUTES=60 cargo test --release simulate_sql_for_long -- --ignored --nocapture
//! ```
//!
//! Each client remembers what it was told about its own changes. From time to time, and after
//! each crash, the content of the database is compared with that.
//!
//! This file says what happens, in which order. The details are in:
//!
//! - `workload`: what a workload must say. `bank` and `queue` are workloads.
//! - `client`: how a client makes a change, and what it knows after a failure.
//! - `model`: what the database must have.
//! - `scheduler`: who continues next.
//! - `store`: the store that fails, and lets others continue.

mod bank;
mod client;
mod model;
mod queue;
mod scheduler;
mod store;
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
    let sim = Sim::new(!seed);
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
    model.borrow_mut().counts.versions += version(&db, sim) - first_version;
    Ok(())
}

fn open(sim: &Sim) -> Result<Db> {
    let store = run(S3Store::open(sim.objects.clone()))?;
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
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn simulate_queue_for_long() {
    for_long(|seed| {
        simulate::<Queue>(seed);
    });
}
