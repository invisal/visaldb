//! A disk in memory that can fail and lose power, and a test that runs a store on it.
//!
//! Everything is decided by one seed, so each failure can be repeated exactly. `cargo test`
//! uses a few fixed seeds. To look for new failures, for as long as you like:
//!
//! ```text
//! VISALDB_SIM_MINUTES=60 cargo test --release simulate_store_for_long -- --ignored --nocapture
//! ```
//!
//! That prints the seed of a failure. To repeat it, set `VISALDB_SIM_SEED` instead.

use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use super::{
    Error, FileStore, MAIN_BRANCH, PAGE_SIZE, PageStore,
    file::{Disk, SECTOR_SIZE},
};
use crate::{
    btree::{Snapshot, WriteTxn, collect_garbage},
    test_util::{Random, read_all, run},
};

/// All clones are the same disk.
#[derive(Clone, Default)]
pub struct SimDisk(Arc<Mutex<Sim>>);

#[derive(Default)]
pub struct Sim {
    /// What can be read now. Not all of it has to be safe on the disk yet.
    pub bytes: Vec<u8>,
    /// Everything that was done, to know what is left after a power failure.
    pub operations: Vec<Operation>,
    faults: Faults,
}

pub enum Operation {
    Write(u64, Vec<u8>),
    Sync,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Read,
    Write,
    Sync,
}

#[derive(Default)]
struct Faults {
    random: Random,
    /// Counts reads, writes and syncs, but not while `paused`.
    count: usize,
    /// The number of the operation that fails.
    fail_at: Option<usize>,
    /// The next operation of this kind fails.
    fail_next: Option<Kind>,
    paused: bool,
    /// Something failed since this was last asked.
    happened: bool,
    /// Some faults turn the power off.
    with_power_failures: bool,
    /// The power is off, so that everything fails.
    is_off: bool,
}

fn error() -> io::Error {
    io::Error::other("simulated")
}

pub fn is_simulated(error: &io::Error) -> bool {
    error.to_string() == "simulated"
}

impl SimDisk {
    pub fn lock(&self) -> MutexGuard<'_, Sim> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn fail_next_write(&self) {
        self.lock().faults.fail_next = Some(Kind::Write);
    }

    pub fn fail_next_sync(&self) {
        self.lock().faults.fail_next = Some(Kind::Sync);
    }

    pub fn with_random_faults(seed: u64) -> Self {
        let disk = Self::default();
        {
            let faults = &mut disk.lock().faults;
            faults.random = Random::from_seed(seed);
            faults.with_power_failures = true;
        }
        disk
    }

    /// Lets one of the next operations fail: number 0 is the very next one.
    pub fn fail_soon(&self, operation: usize) {
        let faults = &mut self.lock().faults;
        faults.fail_at = Some(faults.count + operation);
    }

    pub fn without_faults<T>(&self, action: impl FnOnce() -> T) -> T {
        let was_paused = std::mem::replace(&mut self.lock().faults.paused, true);
        let result = action();
        self.lock().faults.paused = was_paused;
        result
    }

    /// Returns whether a store that uses this should let others continue first.
    pub fn should_pause(&self) -> bool {
        let faults = &mut self.lock().faults;
        !faults.paused && faults.random.below(3) == 0
    }

    pub fn operation_count(&self) -> usize {
        self.lock().faults.count
    }

    pub fn is_off(&self) -> bool {
        self.lock().faults.is_off
    }

    /// The program ends and the computer starts again. What was not synced may be lost.
    pub fn lose_power(&self) {
        let sim = &mut *self.lock();
        sim.bytes = after_power_failure(&sim.operations, &mut sim.faults.random);
        sim.operations = vec![Operation::Write(0, sim.bytes.clone()), Operation::Sync];
        sim.faults.is_off = false;
    }
}

impl Faults {
    /// Returns whether the next operation fails.
    fn next_fails(&mut self, kind: Kind) -> bool {
        if self.paused {
            return false;
        }
        let fails = self.fail_at == Some(self.count) || self.fail_next == Some(kind);
        self.count += 1;
        if fails {
            self.fail_next = None;
            self.is_off |= self.with_power_failures && self.random.below(3) == 0;
        }
        self.happened |= fails || self.is_off;
        fails || self.is_off
    }
}

impl Disk for SimDisk {
    fn size(&self) -> io::Result<u64> {
        Ok(self.lock().bytes.len() as u64)
    }

    fn read_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<()> {
        let mut sim = self.lock();
        if sim.faults.next_fails(Kind::Read) {
            return Err(error());
        }
        let start = offset as usize;
        let stored = sim.bytes.get(start..start + bytes.len());
        bytes.copy_from_slice(stored.ok_or(io::ErrorKind::UnexpectedEof)?);
        Ok(())
    }

    fn write_at(&self, bytes: &[u8], offset: u64) -> io::Result<()> {
        let mut sim = self.lock();
        let mut length = bytes.len();
        let fails = sim.faults.next_fails(Kind::Write);
        if fails {
            // The first part may still arrive, as when the disk is full, or even everything.
            length = match sim.faults.random.below(3) {
                0 => length,
                _ => sim.faults.random.below(length + 1),
            };
        }
        if length > 0 {
            write(&mut sim.bytes, offset as usize, &bytes[..length]);
            let operation = Operation::Write(offset, bytes[..length].to_vec());
            sim.operations.push(operation);
        }
        if fails { Err(error()) } else { Ok(()) }
    }

    fn sync(&self) -> io::Result<()> {
        let mut sim = self.lock();
        if !sim.faults.next_fails(Kind::Sync) {
            sim.operations.push(Operation::Sync);
            return Ok(());
        }
        if !sim.faults.is_off {
            sim.forget_unsynced_writes();
        }
        Err(error())
    }
}

impl Sim {
    /// Linux does this if a sync fails: it no longer tries to write what it could not write,
    /// so the next sync succeeds although that is not on the disk. One can still read it,
    /// until the system needs the memory for something else.
    fn forget_unsynced_writes(&mut self) {
        let mut synced = self.operations.iter();
        let synced = synced.rposition(|operation| matches!(operation, Operation::Sync));
        let unsynced = self
            .operations
            .split_off(synced.map_or(0, |index| index + 1));
        let random = &mut self.faults.random;
        let lost_percent = random_percent(random);
        for (offset, sector) in sectors(&unsynced) {
            if random.below(100) >= lost_percent {
                let operation = Operation::Write(offset as u64, sector.to_vec());
                self.operations.push(operation);
            }
        }
        if random.below(2) == 0 {
            let size = self.bytes.len();
            self.bytes.clear();
            for (offset, sector) in sectors(&self.operations) {
                write(&mut self.bytes, offset, sector);
            }
            self.bytes.resize(size, 0);
        }
    }
}

fn sectors(operations: &[Operation]) -> impl Iterator<Item = (usize, &[u8])> {
    operations.iter().flat_map(|operation| {
        let (offset, bytes) = match operation {
            Operation::Write(offset, bytes) => (*offset as usize, &bytes[..]),
            Operation::Sync => (0, &[][..]),
        };
        let chunks = bytes.chunks(SECTOR_SIZE).enumerate();
        chunks.map(move |(index, chunk)| (offset + index * SECTOR_SIZE, chunk))
    })
}

fn write(disk: &mut Vec<u8>, start: usize, bytes: &[u8]) {
    disk.resize(disk.len().max(start + bytes.len()), 0);
    disk[start..start + bytes.len()].copy_from_slice(bytes);
}

/// Lose nothing, everything, or a random part.
fn random_percent(random: &mut Random) -> usize {
    [0, 100, 10, 50, 90][random.below(5)]
}

/// Returns what is on the disk after these operations and a power failure. Synced writes are
/// complete. Of the others, each sector may be lost.
fn after_power_failure(operations: &[Operation], random: &mut Random) -> Vec<u8> {
    let synced = operations
        .iter()
        .rposition(|operation| matches!(operation, Operation::Sync))
        .unwrap_or(0);
    let lost_percent = random_percent(random);
    let mut bytes = Vec::new();
    for (offset, sector) in sectors(&operations[..synced]) {
        write(&mut bytes, offset, sector);
    }
    for (offset, sector) in sectors(&operations[synced..]) {
        if random.below(100) >= lost_percent {
            write(&mut bytes, offset, sector);
        }
    }
    bytes
}

/// Returns a new disk with what is left after these operations and a power failure.
pub fn crash(operations: &[Operation], random: &mut Random) -> SimDisk {
    let disk = SimDisk::default();
    disk.lock().bytes = after_power_failure(operations, random);
    disk
}

type Records = BTreeMap<Vec<u8>, Vec<u8>>;
type Branches = BTreeMap<String, Records>;

fn read_branches(store: &FileStore<SimDisk>) -> Branches {
    let names = store.branch_names().into_iter();
    names
        .map(|name| {
            let snapshot = run(Snapshot::open(store, &name)).unwrap();
            let records = run(read_all(&snapshot)).unwrap();
            drop(snapshot);
            (name, records)
        })
        .collect()
}

enum Plan {
    /// Faults at random moments.
    Random,
    /// Only the operation with this number fails.
    FailAt(usize),
}

/// Does random changes on a store, with faults, and checks after each of them that nothing is
/// lost or damaged. Returns the number of disk operations.
fn simulate(seed: u64, plan: &Plan) -> usize {
    let mut random = Random::from_seed(seed);
    let disk = SimDisk::with_random_faults(!seed);
    if let Plan::FailAt(operation) = plan {
        disk.lock().faults.fail_at = Some(*operation);
    }

    let mut store = None;
    // What was reported as done. Only this, or one of the changes that failed since then, may
    // be found when the store is opened again.
    let mut done = Branches::from([(MAIN_BRANCH.to_owned(), Records::new())]);
    let mut failed: Vec<Branches> = Vec::new();

    for step in 0..80_u32 {
        if matches!(plan, Plan::Random) && random.below(4) == 0 {
            disk.fail_soon(random.below(12));
        }
        disk.lock().faults.happened = false;
        let Some(open) = &store else {
            match FileStore::open_on(disk.clone()) {
                Ok(new) => {
                    let found = disk.without_faults(|| read_branches(&new));
                    let is_valid = found == done || failed.contains(&found);
                    assert!(is_valid, "wrong content after opening in step {step}");
                    done = found;
                    failed.clear();
                    store = Some(new);
                }
                Err(error) => {
                    let happened = disk.lock().faults.happened;
                    assert!(happened, "cannot open in step {step}: {error}");
                }
            }
            if disk.lock().faults.is_off {
                store = None;
                disk.lose_power();
            }
            continue;
        };

        let mut next = done.clone();
        let names: Vec<_> = done.keys().cloned().collect();
        let name = &names[random.below(names.len())];
        // `None` if this changes nothing, or failed before it wrote anything.
        let result = match random.below(12) {
            0 => {
                store = None;
                continue;
            }
            1 => {
                store = None;
                disk.lose_power();
                continue;
            }
            2 => {
                let result = run(collect_garbage(open));
                Some(result.map(|_| ())).filter(Result::is_err)
            }
            3 if names.len() < 4 => {
                let new = format!("branch{step}");
                next.insert(new.clone(), done[name].clone());
                Some(run(open.create_branch(&new, name)).map(|_| ()))
            }
            4 if name != MAIN_BRANCH => {
                next.remove(name);
                Some(run(open.delete_branch(name)))
            }
            _ => {
                let records = next.get_mut(name).unwrap();
                let change = change(open, name, records, step, &mut random);
                Some(change)
            }
        };
        let (happened, is_off) = {
            let faults = &disk.lock().faults;
            (faults.happened, faults.is_off)
        };
        match result {
            Some(Ok(())) => {
                done = next;
                failed.clear();
            }
            Some(Err(Error::Io(_))) if happened => failed.push(next),
            Some(Err(error)) => panic!("unexpected error in step {step}: {error}"),
            None => {}
        }
        if is_off {
            store = None;
            disk.lose_power();
        } else if happened || random.below(4) == 0 {
            let found = disk.without_faults(|| read_branches(open));
            assert!(found == done, "wrong content in step {step}");
        }
    }
    disk.lock().faults.count
}

fn change(
    store: &FileStore<SimDisk>,
    branch: &str,
    records: &mut Records,
    step: u32,
    random: &mut Random,
) -> Result<(), Error> {
    let mut txn = run(WriteTxn::begin(store, branch))?;
    for _ in 0..random.below(8) {
        let (key, value) = (random.bytes(5), random.bytes(3_000));
        run(txn.put(&key, &value))?;
        records.insert(key, value);
    }
    if let Some(key) = records.keys().nth(random.below(20)).cloned() {
        run(txn.delete(&key))?;
        records.remove(&key);
    }
    if random.below(6) == 0 {
        // Too many pages to list in the slot.
        let value = vec![step as u8; 150 * PAGE_SIZE];
        run(txn.put(b"large", &value))?;
        records.insert(b"large".to_vec(), value);
    }
    // So that each change really is one.
    let value = step.to_be_bytes();
    run(txn.put(b"step", &value))?;
    records.insert(b"step".to_vec(), value.to_vec());
    run(txn.commit()).map(|_| ())
}

/// Prints the seed if the test fails.
struct Seed(u64);

impl Drop for Seed {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("failed with VISALDB_SIM_SEED={}", self.0);
        }
    }
}

/// Runs a simulation, and prints its seed if it fails.
pub fn with_seed<T>(seed: u64, simulate: impl FnOnce() -> T) -> T {
    let _seed = Seed(seed);
    simulate()
}

#[test]
fn simulate_random_faults() {
    for seed in 0..300 {
        with_seed(seed, || simulate(seed, &Plan::Random));
    }
}

#[test]
fn simulate_each_operation_failing() {
    let count = simulate(1, &Plan::FailAt(usize::MAX));
    assert!(count > 100, "{count}");
    for operation in 0..count {
        simulate(1, &Plan::FailAt(operation));
    }
}

/// The slot may be on the disk although writing it failed, so its pages must stay.
#[test]
fn pages_of_a_failed_slot_are_not_used_again() {
    let disk = SimDisk::default();
    let store = FileStore::open_on(disk.clone()).unwrap();
    let mut records = Records::new();
    let mut put = |step: u32| {
        let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        run(txn.put(b"key", &step.to_be_bytes())).unwrap();
        records.insert(b"key".to_vec(), step.to_be_bytes().to_vec());
        run(txn.commit())
    };
    put(0).unwrap();
    let before = disk.lock().faults.count;
    put(1).unwrap();
    {
        // The last operations are writing the slot, and the sync.
        let faults = &mut disk.lock().faults;
        faults.fail_at = Some(faults.count + (faults.count - before) - 2);
    }
    let used = run(store.used_pages()).unwrap();
    assert!(matches!(put(2), Err(Error::Io(_))));
    assert_eq!(run(store.used_pages()).unwrap(), used + 1);
    put(3).unwrap();
    assert_eq!(read_branches(&store)[MAIN_BRANCH], records);
}

/// A commit that was not there after opening the store must not come back later, when another
/// one writes the page that was missing.
#[test]
fn a_rejected_commit_stays_away() {
    // The next commit can complete a slot too, if they are almost the same.
    for lost in ["page", "end of the slot"] {
        let disk = SimDisk::default();
        let store = FileStore::open_on(disk.clone()).unwrap();
        let put = |store: &FileStore<SimDisk>, value: &[u8]| {
            let mut txn = run(WriteTxn::begin(store, MAIN_BRANCH)).unwrap();
            run(txn.put(b"key", value)).unwrap();
            run(txn.commit()).unwrap();
        };
        put(&store, b"old");
        let before = disk.lock().bytes.clone();
        put(&store, b"new");
        drop(store);
        let complete = disk.lock().bytes.clone();
        let end = match lost {
            // The second commit is in slot 0.
            "end of the slot" => PAGE_SIZE - SECTOR_SIZE..PAGE_SIZE,
            _ => complete.len() - PAGE_SIZE..complete.len(),
        };
        let mut damaged = complete.clone();
        for position in end.clone() {
            damaged[position] = before.get(position).copied().unwrap_or(0);
        }
        disk.lock().bytes = damaged;

        let expected = Records::from([(b"key".to_vec(), b"old".to_vec())]);
        let store = FileStore::open_on(disk.clone()).unwrap();
        assert_eq!(read_branches(&store)[MAIN_BRANCH], expected, "{lost}");
        drop(store);
        disk.lock().bytes[end.clone()].copy_from_slice(&complete[end]);
        let store = FileStore::open_on(disk).unwrap();
        assert_eq!(read_branches(&store)[MAIN_BRANCH], expected, "{lost}");
    }
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn simulate_store_for_long() {
    for_long(|seed| {
        simulate(seed, &Plan::Random);
    });
}

/// Runs a simulation with new seeds, for as long as `VISALDB_SIM_MINUTES` says. Or only with
/// `VISALDB_SIM_SEED`, if that is set.
pub fn for_long(simulate: fn(u64)) {
    use std::{
        sync::atomic::{AtomicBool, AtomicU64, Ordering},
        thread,
        time::{Duration, Instant, SystemTime},
    };
    let number = |name| -> Option<u64> { std::env::var(name).ok()?.parse().ok() };
    if let Some(seed) = number("VISALDB_SIM_SEED") {
        return with_seed(seed, || simulate(seed));
    }
    let minutes = number("VISALDB_SIM_MINUTES").unwrap_or(1);
    let end = Instant::now() + Duration::from_secs(60 * minutes);
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let next = AtomicU64::new(now.unwrap().as_nanos() as u64);
    let (count, has_failed) = (AtomicU64::new(0), AtomicBool::new(false));
    thread::scope(|scope| {
        for _ in 0..thread::available_parallelism().map_or(1, usize::from) {
            scope.spawn(|| {
                while Instant::now() < end && !has_failed.load(Ordering::Relaxed) {
                    let seed = next.fetch_add(1, Ordering::Relaxed);
                    let run = std::panic::catch_unwind(|| with_seed(seed, || simulate(seed)));
                    has_failed.fetch_or(run.is_err(), Ordering::Relaxed);
                    count.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });
    println!("{} simulations", count.into_inner());
    assert!(!has_failed.into_inner());
}
