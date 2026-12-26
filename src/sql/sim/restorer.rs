//! Restores the database to earlier times while others change it, and compares.

use std::cell::RefCell;

use super::{
    model::Model,
    scheduler::{Task, check, task},
    store::{Db, RETENTION, let_others_continue},
    workload::Workload,
};
use crate::{
    Error, Result,
    relational::check_integrity,
    store::{MAIN_BRANCH, PageStore, Restore, RestoreTo},
    test_util::{Random, run},
};

const BRANCH: &str = "restored";

/// Restores main to a random time into a new branch, and compares that with what main was then.
/// Then someone changes the branch, or not, and deletes it. All of this again and again.
pub fn start_restorer<'a, W: Workload>(
    db: &'a Db,
    model: &'a RefCell<Model>,
    random: &mut Random,
) -> Task<'a> {
    let mut random = Random::from_seed(random.next());
    task(async move {
        loop {
            for _ in 0..random.below(40) {
                let_others_continue().await;
            }
            let _ = check(model, restore::<W>(db, model, &mut random).await);
            let_others_continue().await;
        }
    })
}

async fn restore<W: Workload>(db: &Db, model: &RefCell<Model>, random: &mut Random) -> Result<()> {
    // From before, if deleting it failed, or a restore that seemed to fail has arrived.
    if db
        .store()
        .branches()
        .await?
        .iter()
        .any(|name| name == BRANCH)
    {
        return delete(db).await;
    }
    let (time, first, newest) = {
        let model = model.borrow();
        // Reclaim can run while the restore waits for its turn, so not the whole retention.
        let oldest = model.first_seen().max(model.now - RETENTION / 2);
        let time = oldest + random.below((model.now - oldest) as usize + 1) as u64;
        // A change has the time when its segment was made, but is seen once that arrived.
        let newest = model.version_at(time) + u64::from(!db.store().store().sim.has_log());
        (time, model.version_at(time.saturating_sub(1)), newest)
    };
    let to = RestoreTo::New(BRANCH);
    let restore = Restore {
        from: MAIN_BRANCH,
        time,
        to,
    };
    match db.store().restore(restore).await {
        // Now it may be there or not. Or the one before was not, and has arrived since.
        Err(Error::CommitUnknown | Error::BranchExists(_)) => return Ok(()),
        result => result?,
    };
    // Main is not what this server thinks any more.
    if !model.borrow().is_replaced {
        let sim = &db.store().store().sim;
        sim.without_faults(|| {
            let snapshot = run(db.read(BRANCH)).unwrap();
            let version = run(db.store().root(BRANCH)).unwrap().version.0;
            assert!(
                (first..=newest).contains(&version),
                "restored version {version}, expected {first} to {newest}"
            );
            assert_eq!(run(check_integrity(&snapshot)).unwrap(), [""; 0]);
            run(W::check_rules(db, BRANCH)).unwrap();
            let items = run(W::read_items(db, BRANCH)).unwrap();
            let mut model = model.borrow_mut();
            model.check_version(&items, version);
            model.counts.restored += 1;
            model.counts.went_back += usize::from(version < model.newest_version());
        });
    }
    if random.below(2) == 0 {
        match db
            .execute(BRANCH, "CREATE TABLE changed (a INT)", &[])
            .await
        {
            Ok(_) | Err(Error::CommitUnknown) => {}
            Err(error) => return Err(error),
        }
        for _ in 0..random.below(60) {
            let_others_continue().await;
        }
    }
    delete(db).await
}

async fn delete(db: &Db) -> Result<()> {
    match db.store().delete_branch(BRANCH).await {
        // An unsure delete before can have arrived after all.
        Err(Error::CommitUnknown | Error::BranchNotFound(_)) => Ok(()),
        result => result,
    }
}
