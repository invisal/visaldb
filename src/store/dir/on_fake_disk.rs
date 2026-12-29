//! The objects in a directory on a disk that fails, and that loses what was not synced when the
//! power fails.
//!
//! Random puts and deletes, like a store does them. An operation of the disk fails, or the program
//! ends there. Then it starts again, or the power has failed before. Each time, this must be true:
//!
//! - An object that was confirmed is there, with every byte, until a delete of it is confirmed.
//! - One whose put failed is there completely or not at all.
//! - One that a program can see after it has started is there for good: a store builds on what
//!   it finds, as it would in S3.

use std::collections::BTreeMap;

use super::*;
use crate::{
    store::s3::disk::fake::{self, DiskFailure, FakeDisk},
    test_util::{Random, TemporaryDirectory, for_long, run, with_seed},
};

const KEYS: [&str; 9] = [
    "top",
    "a/1",
    "a/2",
    "a/3",
    "b/1",
    "db/1/segment/1",
    "db/1/segment/2",
    "db/1/log/1",
    "db/2/segment/1",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Known {
    There,
    /// A put or a delete failed, so nobody knows.
    Maybe,
}

/// What the directory must have. A key that is missing here has no object.
struct Model {
    /// A key always gets the same bytes, as in a store.
    bytes: BTreeMap<&'static str, Vec<u8>>,
    objects: BTreeMap<&'static str, Known>,
    /// Whether the power has failed since the directory was last opened.
    has_lost_power: bool,
}

#[derive(Debug, Default)]
struct Counts {
    created: usize,
    existed: usize,
    from_files: usize,
    failed: usize,
    deleted: usize,
    killed: usize,
    power_failures: usize,
    /// Objects of a put that failed, which were there afterwards, or were not.
    arrived: usize,
    lost: usize,
}

impl Model {
    fn new(random: &mut Random) -> Self {
        let mut bytes = BTreeMap::new();
        for key in KEYS {
            // Also none, and more than one block.
            let length = [0, 10, 600, 5_000][random.below(4)];
            let content = (0..length).map(|_| random.below(256) as u8).collect();
            bytes.insert(key, content);
        }
        Self {
            bytes,
            objects: BTreeMap::new(),
            has_lost_power: false,
        }
    }

    /// Compares every object with what may be there. If the directory was just opened, what was
    /// found is there for good, and after a power failure, what was not found is gone.
    fn check(&mut self, objects: &DirObjects, is_start: bool, counts: &mut Counts) {
        let mut found = Vec::new();
        for key in KEYS {
            let object = run(objects.get(key)).unwrap();
            let known = self.objects.get(key).copied();
            match &object {
                Some(bytes) => {
                    assert!(
                        known.is_some(),
                        "{key} is there, but was deleted or never put"
                    );
                    assert!(*bytes == self.bytes[key], "{key} has other bytes");
                    found.push(key.to_owned());
                }
                None => assert!(known != Some(Known::There), "{key} is lost"),
            }
            if known != Some(Known::Maybe) {
                continue;
            }
            if is_start && object.is_some() {
                self.objects.insert(key, Known::There);
                counts.arrived += 1;
            } else if is_start && self.has_lost_power {
                self.objects.remove(key);
                counts.lost += 1;
            }
        }
        self.has_lost_power &= !is_start;
        found.sort_unstable();
        assert_eq!(run(objects.list("", None)).unwrap(), found);
    }
}

fn simulate(seed: u64, counts: &mut Counts) {
    let mut random = Random::from_seed(seed);
    let directory = TemporaryDirectory::new("dir-fake-disk");
    let fake = FakeDisk::new(directory.path());
    let mut model = Model::new(&mut random);
    for _ in 0..12 {
        if random.below(4) > 0 {
            let failure = [DiskFailure::Error, DiskFailure::Kill][random.below(2)];
            fake.plan(fake.operations().len() + random.below(60), failure);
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
            model.has_lost_power = true;
        } else {
            fake.restart();
        }
    }
    let result = session(&fake, directory.path(), &mut model, &mut random, counts);
    result.expect("nothing fails any more");
}

/// Opens the directory and works with it, until the end or a failure that ends the program. An
/// error of the disk does not end it: a store goes on, and tries again.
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
    let objects = DirObjects::open_on(disk.clone(), directory.join("objects"))?;
    model.check(&objects, true, counts);

    for step in 0..random.below(30) {
        if fake.is_dead() {
            return Ok(());
        }
        let key = KEYS[random.below(KEYS.len())];
        let bytes = model.bytes[key].clone();
        match random.below(10) {
            0..5 => {
                let result = run(objects.put_new(key, bytes));
                put(model, key, result, counts);
            }
            5 | 6 => {
                // A file that has more than the object should, and that was synced, as a log.
                let files = directory.join("files");
                let path = files.join(format!("{}-{step}", fake.operations().len()));
                let write = || {
                    disk.create_directory(&files)?;
                    disk.sync_directory(directory)?;
                    let file = disk.create(&path)?;
                    file.write_all_at(&bytes, 0)?;
                    file.write_all_at(&[7; 700], bytes.len() as u64)?;
                    file.sync_all()?;
                    disk.sync_directory(&files)
                };
                if write().is_ok() {
                    let result = objects.put_file_now(key, &path, bytes.len() as u64);
                    counts.from_files += usize::from(result.is_ok());
                    put(model, key, result, counts);
                }
                if random.below(2) == 0 {
                    let _ = disk.remove(&path);
                }
            }
            _ => {
                // Several at once, also some that are not there.
                let count = 1 + random.below(3);
                let keys: Vec<_> = (0..count).map(|_| KEYS[random.below(KEYS.len())]).collect();
                let owned: Vec<_> = keys.iter().map(|key| (*key).to_owned()).collect();
                // One that cannot be seen is not deleted, and can still arrive.
                let is_there = |key: &&str| run(objects.get(key)).unwrap().is_some();
                let seen: Vec<_> = keys.iter().copied().filter(is_there).collect();
                match run(objects.delete(&owned)) {
                    Ok(()) => {
                        for key in seen {
                            model.objects.remove(key);
                            counts.deleted += 1;
                        }
                    }
                    Err(_) => {
                        for key in seen {
                            model.objects.insert(key, Known::Maybe);
                        }
                    }
                }
            }
        }
        if !fake.is_dead() {
            model.check(&objects, false, counts);
        }
    }
    Ok(())
}

fn put(model: &mut Model, key: &'static str, result: Result<Put>, counts: &mut Counts) {
    let known = model.objects.get(key).copied();
    match result {
        Ok(Put::Created) => {
            assert!(known != Some(Known::There), "{key} was created twice");
            model.objects.insert(key, Known::There);
            counts.created += 1;
        }
        // It says that the object is there, and a store counts on that.
        Ok(Put::Exists) => {
            assert!(
                known.is_some(),
                "{key} exists, but was deleted or never put"
            );
            model.objects.insert(key, Known::There);
            counts.existed += 1;
        }
        Err(Error::Io(error)) if fake::is_simulated(&error) => {
            model.objects.entry(key).or_insert(Known::Maybe);
            counts.failed += 1;
        }
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn an_object_that_was_confirmed_survives_any_failure() {
    let mut counts = Counts::default();
    for seed in 0..300 {
        with_seed(seed, || simulate(seed, &mut counts));
    }
    eprintln!("{counts:?}");
    // So that the test does not pass by doing nothing.
    assert!(
        counts.created > 10_000 && counts.existed > 10_000,
        "{counts:?}"
    );
    assert!(
        counts.from_files > 5_000 && counts.deleted > 10_000,
        "{counts:?}"
    );
    assert!(counts.failed > 500 && counts.killed > 800, "{counts:?}");
    assert!(counts.power_failures > 1_500, "{counts:?}");
    assert!(counts.arrived > 100 && counts.lost > 200, "{counts:?}");
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn an_object_that_was_confirmed_survives_any_failure_with_new_seeds() {
    for_long(|seed| simulate(seed, &mut Counts::default()));
}

/// The directory, and the objects of a disk in it.
fn open(fake: &FakeDisk, directory: &TemporaryDirectory) -> Result<DirObjects> {
    let disk = Disk {
        fake: Some(fake.clone()),
    };
    DirObjects::open_on(disk, directory.path().join("objects"))
}

/// The number of the first operation with this name.
fn first(fake: &FakeDisk, name: &str) -> usize {
    let operations = fake.operations();
    operations
        .iter()
        .position(|operation| *operation == name)
        .unwrap()
}

/// The random test rarely gets here: nothing else may sync the directory above before the power
/// fails.
#[test]
fn a_new_directory_whose_sync_failed_is_not_trusted() {
    for seed in 0..20 {
        let directory = TemporaryDirectory::new("dir-failed-name");
        let fake = FakeDisk::new(directory.path());
        let objects = open(&fake, &directory).unwrap();
        // The sync of the name of `a`, which comes after it is created.
        let before = fake.operations().len();
        run(objects.put_new("other/1", vec![1])).unwrap();
        let operations = fake.operations()[before..].to_vec();
        assert_eq!(operations[..2], ["create directory", "sync directory"]);
        fake.plan(fake.operations().len() + 1, DiskFailure::Error);
        assert!(run(objects.put_new("a/1", vec![2])).is_err());
        assert!(fake.has_failed());

        assert_eq!(run(objects.put_new("a/1", vec![2])).unwrap(), Put::Created);
        drop(objects);
        fake.lose_power(&mut Random::from_seed(seed));
        let objects = open(&fake, &directory).unwrap();
        assert_eq!(run(objects.get("a/1")).unwrap(), Some(vec![2]), "{seed}");
    }
}

/// The program ends while the directory is created, before its name is synced.
#[test]
fn a_directory_that_a_crash_left_is_not_trusted() {
    for seed in 0..20 {
        let directory = TemporaryDirectory::new("dir-crash-at-first");
        let fake = FakeDisk::new(directory.path());
        fake.plan(1, DiskFailure::Kill);
        assert!(open(&fake, &directory).is_err());
        assert_eq!(first(&fake, "sync directory"), 1);
        fake.restart();

        let objects = open(&fake, &directory).unwrap();
        assert_eq!(run(objects.put_new("1", vec![3])).unwrap(), Put::Created);
        drop(objects);
        fake.lose_power(&mut Random::from_seed(seed));
        let objects = open(&fake, &directory).unwrap();
        assert_eq!(run(objects.get("1")).unwrap(), Some(vec![3]), "{seed}");
    }
}
