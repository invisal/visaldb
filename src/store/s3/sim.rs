//! A simulation of a store whose network fails and whose server crashes.
//!
//! # What it proves
//!
//! - A confirmed change is never lost, except that another server does not have the local log.
//! - A failed change is saved completely or not at all.
//! - A store that was replaced cannot change the database anymore.
//! - A restore brings back what the branch had at that time.
//!
//! # How it works
//!
//! The store is real, but S3 is a fake in memory, whose requests fail before they arrive or after.
//! A model, which is a simple map of records, gets the same changes. After each random operation,
//! the store must have what the model has. One seed decides everything, so a failure can be
//! repeated.
//!
//! # What it does not test
//!
//! - A crash in the middle of an operation. It only comes between two. `every_step` does that,
//!   for one fixed story.
//! - Several changes at once. `sql::sim` does that.
//! - Failures of the local disk, and damaged bytes.
//!
//! # How to run it
//!
//! ```text
//! VISALDB_SIM_MINUTES=60 cargo test --release simulate_s3_for_long -- --ignored --nocapture
//! ```
//!
//! `VISALDB_SIM_SEED=7` instead of the minutes repeats one seed.
//!
//! # Where the details are
//!
//! - `objects`: the objects that fail.
//! - `model`: what the store must have.
//! - `simulation`: how each operation runs, and what is checked after it.
//! - `counts`: what a simulation really did.
//! - `every_step`: a test of its own, without a seed: every request of a story fails once.

mod counts;
mod every_step;
mod model;
mod objects;
mod simulation;

use counts::Counts;
use simulation::{Operation, Simulation};

pub use model::read_branches;
pub use objects::{Failure, Hold, SimObjects, When, is_simulated};

use crate::{
    store::MAIN_BRANCH,
    test_util::{for_long, with_seed},
};

/// Sets what time the stores on this thread think it is, in milliseconds since 1970.
pub fn set_clock(time: u64) {
    super::CLOCK.set(Some(time));
}

/// Stores on this thread use the real time again.
pub fn use_real_clock() {
    super::CLOCK.set(None);
}

/// Runs random changes, failures and takeovers on a store, and checks after each step that
/// it has what it should.
fn simulate(seed: u64) -> Counts {
    let mut simulation = Simulation::new(seed);
    for step in 0..150 {
        simulation.begin_step(step);
        if !simulation.is_open() {
            simulation.open_and_check();
            continue;
        }
        simulation.check_replaced_store();
        let Some(operation) = run_random_operation(&mut simulation) else {
            // The store is closed. The next step opens it again.
            continue;
        };
        simulation.settle_unsure_change(&operation);
        // `None` if there was nothing to restore, which is checked there.
        if let Some(expected) = simulation.expect_content(&operation) {
            simulation.check_result(operation, expected);
            simulation.check_content();
        }
    }
    simulation.finish()
}

/// Returns what it did, or `None` if the store is closed now.
fn run_random_operation(simulation: &mut Simulation) -> Option<Operation> {
    let branch = simulation.pick_branch();
    let can_add_branch = simulation.branch_count() < 4;
    let is_local = simulation.is_local();
    let operation = match simulation.random_below(18) {
        0 => {
            simulation.crash();
            return None;
        }
        1 => {
            simulation.let_another_server_take_over();
            return None;
        }
        2 => simulation.collect_garbage(branch),
        3 if can_add_branch => simulation.create_branch(branch),
        4 if branch != MAIN_BRANCH => simulation.delete_branch(branch),
        13 if is_local => simulation.flush(branch),
        14 => simulation.reclaim(branch),
        15 => simulation.check_newest(branch),
        16 | 17 if can_add_branch => simulation.restore(branch),
        _ => simulation.commit(branch),
    };
    Some(operation)
}

#[test]
fn simulate_s3_with_random_faults() {
    let mut total = Counts::default();
    for seed in 0..100 {
        total.add(&with_seed(seed, || simulate(seed)));
    }
    eprintln!("{total:?}");
    total.assert_enough_happened();
}

/// Seeds with which `simulate_s3_for_long` failed, so that what they found stays fixed.
const SEEDS_THAT_FAILED: &[u64] = &[
    // A restore into a branch that the delete just before deleted, after all.
    1797895366999416510,
    // With a local log: a flush failed, and then a commit failed to read.
    1797939547076445441,
    // GC forgot pages of a branch that a restore had made, before a segment had the branch.
    // A restore to a time in between then lacked them.
    1798107022496844191,
    // After a crash, a page that a restore had written again was in a segment and in the log.
    1798107406587660323,
    // After a crash, new pages got the IDs of pages of a branch that was deleted just before,
    // which a restore then brought back.
    1798154677694047423,
    // The disk was lost before the log was uploaded, and a restore to that time says so. The model
    // did not know that.
    1798281652910904811,
    // With a local log: a flush with a new branch may have arrived, and then the branch was
    // deleted. The log was the same as the sure segments again, and the model took that as flushed.
    1798415310809337377,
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
