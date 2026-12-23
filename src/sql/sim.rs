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
//! - `bank`: what the clients do, and what must always be true.
//! - `client`: how a client makes a change, and what it knows after a failure.
//! - `model`: what the database must have.
//! - `scheduler`: who continues next.
//! - `store`: the store that fails, and lets others continue.

mod bank;
mod client;
mod model;
mod scheduler;
mod store;

use std::cell::RefCell;

use bank::{SCHEMA, check_balances, read_items};
use model::{Counts, Model};
use scheduler::Clients;
use store::{Db, Pausing, Sim};

use crate::{
    Database, Result,
    relational::check_integrity,
    store::{Cache, MAIN_BRANCH, PAGE_SIZE, PageStore, S3Store, s3::sim::is_simulated},
    test_util::{Random, for_long, run, with_seed},
};

fn simulate(seed: u64) -> Counts {
    let mut random = Random::from_seed(seed);
    let sim = Sim::new(!seed);
    let model = RefCell::new(Model::default());
    for _ in 0..5 {
        let steps = random.below(2_500);
        // When it ends, everything that is not in the objects is gone, as after a crash.
        match session(&sim, &model, &mut random, steps) {
            Err(error) if !is_simulated(&error) => panic!("cannot open: {error}"),
            _ => {}
        }
    }
    sim.without_faults(|| session(&sim, &model, &mut random, 0))
        .unwrap();
    Counts {
        operations: sim.request_count(),
        ..model.into_inner().counts
    }
}

/// Opens the database, and lets the clients work until it ends.
fn session(sim: &Sim, model: &RefCell<Model>, random: &mut Random, steps: usize) -> Result<()> {
    let db = open(sim)?;
    if model.borrow().next == 0 {
        create_tables(&db, sim);
    }
    check(&db, sim, model, true);
    let first_version = version(&db, sim);

    let mut clients = Clients::start(&db, model, random);
    for _ in 0..steps {
        clients.continue_one(random);
        if random.below(150) == 0 {
            clients.break_connection(random);
        }
        if random.below(60) == 0 {
            check(&db, sim, model, false);
        }
    }
    if steps > 0 {
        clients.check_nobody_waits_forever(random);
    }
    check(&db, sim, model, false);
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

/// Unless a session before has created them, and then ended before any client did something.
fn create_tables(db: &Db, sim: &Sim) {
    sim.without_faults(|| {
        let has_tables = run(db.execute(MAIN_BRANCH, "SELECT 1 FROM accounts", &[])).is_ok();
        for sql in SCHEMA.iter().filter(|_| !has_tables) {
            run(db.execute(MAIN_BRANCH, sql, &[])).unwrap();
        }
    });
}

/// Compares the database with what the clients know. `is_new` if it was just opened.
fn check(db: &Db, sim: &Sim, model: &RefCell<Model>, is_new: bool) {
    sim.without_faults(|| {
        let snapshot = run(db.read(MAIN_BRANCH)).unwrap();
        assert_eq!(run(check_integrity(&snapshot)).unwrap(), [""; 0]);
        drop(snapshot);
        run(check_balances(db)).unwrap();
        let items = run(read_items(db)).unwrap();
        model.borrow_mut().check(&items, is_new);
    });
}

/// How many commits there were, where those that were saved together count as one.
fn version(db: &Db, sim: &Sim) -> u64 {
    sim.without_faults(|| run(db.store().root(MAIN_BRANCH)).unwrap().version.0)
}

#[test]
fn a_seed_always_gives_the_same_run() {
    for seed in 0..5 {
        assert_eq!(simulate(seed), simulate(seed));
    }
}

#[test]
fn simulate_sql() {
    let mut all = Counts::default();
    for seed in 0..80 {
        let counts = with_seed(seed, || simulate(seed));
        all.commits += counts.commits;
        all.conflicts += counts.conflicts;
        all.failures += counts.failures;
        all.versions += counts.versions;
    }
    // Enough must happen, and many must be saved together.
    assert!(all.commits > 5_000 && all.conflicts > 500, "{all:?}");
    assert!(all.failures > 200, "{all:?}");
    assert!(all.versions * 4 < all.commits as u64 * 3, "{all:?}");
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn simulate_sql_for_long() {
    for_long(|seed| {
        simulate(seed);
    });
}
