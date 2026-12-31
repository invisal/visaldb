//! The log on a disk that fails, and that loses what was not synced when the power fails.
//!
//! Random changes, new files and deletes, like a store does them. An operation of the disk fails,
//! or the program ends there. Then it starts again, or the power has failed before. Each time,
//! what was confirmed must be there, and what was not is there completely or not at all. Of
//! several changes that were written before one sync, any number of the first ones can be there,
//! and never one without those before it.

use std::collections::{BTreeMap, HashMap};

use super::*;
use crate::{
    store::{
        Version,
        s3::disk::fake::{self, DiskFailure, FakeDisk},
    },
    test_util::{Random, TemporaryDirectory, for_long, with_seed},
};

const DATABASE: DatabaseId = DatabaseId([5; 16]);

/// The branches after the change with this number.
fn branches(change: u64) -> BTreeMap<String, Root> {
    let root = Root {
        version: Version(change),
        page: Some(PageId(change)),
    };
    BTreeMap::from([("main".to_owned(), root)])
}

fn change_of(branches: &BTreeMap<String, Root>) -> u64 {
    branches["main"].version.0
}

/// What the log must have. Changes are numbers, and each is in the file with the second one.
#[derive(Default)]
struct Model {
    confirmed: Vec<(u64, u64)>,
    /// Those that failed, or were not synced, in the order they were written. Nobody knows how
    /// many of the first ones are there, until the log begins a new file.
    unknown: Vec<u64>,
    /// Those that a segment has. Their files are deleted, but can come back.
    deleted: Vec<u64>,
    pages: HashMap<u64, Vec<(PageId, Page)>>,
    /// The newest state.
    now: u64,
    next: u64,
}

impl Model {
    /// Returns how many of the unknown changes are there.
    fn check(&self, recovered: Recovered) -> usize {
        let Some(last) = recovered.states.last() else {
            assert!(self.confirmed.is_empty(), "everything is lost");
            return 0;
        };
        let last = change_of(&last.branches);
        let kept = self.unknown.iter().position(|unknown| *unknown == last);
        let kept = kept.map_or(0, |index| index + 1);
        assert!(
            kept > 0 || last == self.now,
            "the newest state is {last}, and not {} or {:?}",
            self.now,
            self.unknown
        );
        let mut found = Vec::new();
        for state in recovered.states {
            let change = change_of(&state.branches);
            if let Some(logged) = state.change {
                let pages = logged.pages.into_iter();
                let pages: Vec<_> = pages.map(|(id, page)| (id, page.read().unwrap())).collect();
                assert!(pages == self.pages[&change], "wrong pages in {change}");
                found.push(change);
            }
        }
        let mut expected: Vec<_> = self.confirmed.iter().map(|(change, _)| *change).collect();
        expected.extend(&self.unknown[..kept]);
        let old = found.len().saturating_sub(expected.len());
        assert_eq!(found[old..], expected, "after {:?}", &found[..old]);
        let is_deleted = |change| self.deleted.contains(change);
        assert!(found[..old].iter().all(is_deleted), "{:?}", &found[..old]);
        kept
    }
}

#[derive(Debug, Default)]
struct Counts {
    confirmed: usize,
    /// Syncs that saved more than one change.
    together: usize,
    recovered: usize,
    /// Starts that found some of the changes of one sync, and not all.
    some_of_several: usize,
    failed: usize,
    killed: usize,
    power_failures: usize,
}

fn random_pages(random: &mut Random, change: u64) -> Vec<(PageId, Page)> {
    // More than one block, and sometimes many.
    let count = [0, 1, 1, 2, 20][random.below(5)];
    let mut page = |index| {
        let bytes = std::array::from_fn(|_| random.below(256) as u8);
        (PageId(change * 100 + index), Page::new(&bytes))
    };
    (0..count).map(&mut page).collect()
}

fn simulate(seed: u64, counts: &mut Counts) {
    let mut random = Random::from_seed(seed);
    let directory = TemporaryDirectory::new("log-fake-disk");
    let fake = FakeDisk::new(directory.path());
    let mut model = Model {
        next: 1,
        ..Model::default()
    };
    for _ in 0..12 {
        if random.below(3) > 0 {
            let failure = [DiskFailure::Error, DiskFailure::Kill][random.below(2)];
            fake.plan(fake.operations().len() + random.below(40), failure);
        }
        let result = session(&fake, directory.path(), &mut model, &mut random, counts);
        match result {
            Err(Error::Io(error)) if fake::is_simulated(&error) => {}
            Err(error) => panic!("{error}"),
            Ok(()) => {}
        }
        counts.killed += usize::from(fake.is_dead());
        if random.below(2) == 0 {
            fake.lose_power(&mut random);
            counts.power_failures += 1;
        } else {
            fake.restart();
        }
    }
    let result = session(&fake, directory.path(), &mut model, &mut random, counts);
    result.expect("nothing fails any more");
}

/// Opens the log and works with it, until the end or a failure that ends the program.
fn session(
    fake: &FakeDisk,
    directory: &Path,
    model: &mut Model,
    random: &mut Random,
    counts: &mut Counts,
) -> Result<()> {
    let disk = Disk {
        fake: Some(fake.clone()),
    };
    let (mut log, recovered) = Log::open(&disk, &directory.join("log"), DATABASE)?;
    let kept = model.check(recovered);
    let now = match kept {
        0 => model.now,
        kept => model.unknown[kept - 1],
    };
    // Only when this has worked, the store is open, and others see what was found.
    let mut file = log.begin(&branches(now), DATABASE, 1)?;
    model.now = now;
    counts.some_of_several += usize::from(kept > 0 && kept < model.unknown.len());
    for unknown in model.unknown.drain(..).take(kept) {
        model.confirmed.push((unknown, file - 1));
        counts.recovered += 1;
    }

    let mut has_failed = false;
    for _ in 0..random.below(25) {
        if fake.is_dead() {
            return Ok(());
        }
        match random.below(10) {
            // Several changes are written, and then one sync saves them all.
            0..3 if !has_failed => {
                let mut is_written = true;
                let count = 1 + random.below(3);
                for _ in 0..count {
                    let change = model.next;
                    model.next += 1;
                    let pages = random_pages(random, change);
                    let entry = Entry {
                        time: 1,
                        branches: &branches(change),
                        next_page_id: 1,
                        pages: &pages,
                        made_from: &HashMap::new(),
                        replaced: None,
                    };
                    is_written = log.write(&entry).is_ok();
                    model.pages.insert(change, pages);
                    model.unknown.push(change);
                    if !is_written {
                        break;
                    }
                }
                let (unsynced, end) = log.unsynced();
                if is_written && unsynced.sync_data().is_ok() {
                    log.synced_to(end);
                    for change in model.unknown.drain(..) {
                        model.confirmed.push((change, file));
                        model.now = change;
                        counts.confirmed += 1;
                    }
                    counts.together += usize::from(count > 1);
                } else {
                    log.lose_unsynced();
                    has_failed = true;
                    counts.failed += 1;
                }
            }
            3..7 if !has_failed => {
                let change = model.next;
                model.next += 1;
                let pages = random_pages(random, change);
                let entry = Entry {
                    time: 1,
                    branches: &branches(change),
                    next_page_id: 1,
                    pages: &pages,
                    made_from: &HashMap::new(),
                    replaced: None,
                };
                let result = log.append(&entry);
                model.pages.insert(change, pages);
                if result.is_ok() {
                    model.confirmed.push((change, file));
                    model.now = change;
                    counts.confirmed += 1;
                } else {
                    // The store changes nothing any more, but it can still flush.
                    model.unknown.push(change);
                    has_failed = true;
                    counts.failed += 1;
                }
            }
            7 | 8 => {
                if let Ok(new) = log.begin(&branches(model.now), DATABASE, 1) {
                    file = new;
                    model.unknown.clear();
                }
            }
            9 => {
                // The flush has arrived.
                let old = model.confirmed.iter().take_while(|(_, at)| *at < file);
                let old = old.count();
                let old = model.confirmed.drain(..old).map(|(change, _)| change);
                model.deleted.extend(old);
                let _ = log.delete_before(file);
            }
            _ => {}
        }
    }
    Ok(())
}

#[test]
fn what_the_log_confirmed_survives_any_failure() {
    let mut counts = Counts::default();
    for seed in 0..300 {
        with_seed(seed, || simulate(seed, &mut counts));
    }
    eprintln!("{counts:?}");
    assert!(
        counts.confirmed > 5_000 && counts.recovered > 20,
        "{counts:?}"
    );
    assert!(counts.failed > 200 && counts.killed > 200, "{counts:?}");
    assert!(
        counts.together > 500 && counts.some_of_several > 10,
        "{counts:?}"
    );
    assert!(counts.power_failures > 1_000, "{counts:?}");
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn what_the_log_confirmed_survives_any_failure_with_new_seeds() {
    for_long(|seed| simulate(seed, &mut Counts::default()));
}

/// The program ends in the middle of a change. Then opening fails at each of its operations, once,
/// and works the next time, and only after that, the power fails. What the failed try has written
/// can be read, but that does not mean that it is on the disk (docs/lessons/037).
#[test]
fn opening_that_failed_leaves_nothing_that_only_looks_clean() {
    let mut failed = 0;
    for operation in 0.. {
        let mut has_failed = false;
        for seed in 0..20 {
            has_failed |= with_seed(seed, || fail_to_open(seed, operation));
        }
        if !has_failed {
            break;
        }
        failed += 1;
    }
    assert!(failed > 5, "only {failed} operations");
}

/// Returns whether there was an operation with this number.
fn fail_to_open(seed: u64, operation: usize) -> bool {
    let mut random = Random::from_seed(seed);
    let directory = TemporaryDirectory::new("log-open-fails");
    let fake = FakeDisk::new(directory.path());
    let disk = Disk {
        fake: Some(fake.clone()),
    };
    let open = || -> Result<(Log, Recovered)> {
        let (mut log, recovered) = Log::open(&disk, &directory.path().join("log"), DATABASE)?;
        let last = recovered.states.last();
        let now = last.map_or(0, |state| change_of(&state.branches));
        log.begin(&branches(now), DATABASE, 1)?;
        Ok((log, recovered))
    };
    let pages = [1, 2].map(|change| {
        let bytes = std::array::from_fn(|_| random.below(256) as u8);
        [(PageId(change), Page::new(&bytes))]
    });
    let append = |log: &mut Log, change: u64| {
        log.append(&Entry {
            time: 1,
            branches: &branches(change),
            next_page_id: 1,
            pages: &pages[change as usize - 1],
            made_from: &HashMap::new(),
            replaced: None,
        })
        .map(|_| ())
    };
    let (mut log, _) = open().unwrap();
    append(&mut log, 1).unwrap();
    fake.plan(fake.operations().len(), DiskFailure::Kill);
    assert!(append(&mut log, 2).is_err());
    drop(log);
    fake.lose_power(&mut random);

    fake.plan(fake.operations().len() + operation, DiskFailure::Error);
    let has_failed = open().is_err();
    fake.restart();
    drop(open().unwrap());
    fake.lose_power(&mut random);

    let (_, recovered) = open().unwrap();
    let last = recovered.states.last().unwrap();
    assert_eq!(change_of(&last.branches), 1);
    has_failed
}
