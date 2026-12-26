use std::{
    collections::{BTreeMap, HashSet},
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
};

use crate::{
    btree::Snapshot,
    store::{Commit, Gc, MemoryStore, Page, PageId, PageStore, PinnedRoot, Restore, Result, Root},
};

/// Runs a future that uses a local store. Those never return `Pending`, so the
/// future finishes on the first poll.
pub fn run<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("local stores should never wait"),
    }
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs a future that may have to wait for another thread.
pub fn block_on<T>(future: impl Future<Output = T>) -> T {
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(value) => return value,
            Poll::Pending => thread::park(),
        }
    }
}

/// A small random number generator (xorshift), so failures can be repeated.
#[derive(Default)]
pub struct Random(pub u64);

impl Random {
    /// Unlike with the number itself, seeds that are close give very different results.
    pub fn from_seed(seed: u64) -> Self {
        let mixed = (seed ^ (seed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        Self((mixed ^ (mixed >> 31)) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }

    /// Few distinct bytes, so that keys often share prefixes.
    pub fn bytes(&mut self, max_len: usize) -> Vec<u8> {
        let len = self.below(max_len + 1);
        (0..len).map(|_| b"\x00ab\xff"[self.below(4)]).collect()
    }
}

pub async fn read_all<S: PageStore>(
    snapshot: &Snapshot<'_, S>,
) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
    let mut cursor = snapshot.scan(..).await?;
    let mut records = BTreeMap::new();
    while let Some(entry) = cursor.next().await? {
        records.insert(entry.key().to_vec(), entry.value().await?.into_owned());
    }
    Ok(records)
}

/// Counts the pages read from a `MemoryStore`, and can fail a commit.
#[derive(Default)]
pub struct CountingStore {
    pub inner: MemoryStore,
    reads: AtomicUsize,
    fail_next_commit: AtomicBool,
}

impl CountingStore {
    /// The next commit fails with an I/O error, and changes nothing.
    pub fn fail_next_commit(&self) {
        self.fail_next_commit.store(true, Ordering::Relaxed);
    }

    /// Returns the number of pages read since the last call.
    pub fn take_reads(&self) -> usize {
        self.reads.swap(0, Ordering::Relaxed)
    }
}

impl PageStore for CountingStore {
    async fn branches(&self) -> Result<Vec<String>> {
        self.inner.branches().await
    }

    async fn restore(&self, restore: Restore<'_>) -> Result<u64> {
        self.inner.restore(restore).await
    }

    async fn root(&self, branch: &str) -> Result<PinnedRoot> {
        self.inner.root(branch).await
    }
    async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
        self.inner.create_branch(name, from).await
    }
    async fn delete_branch(&self, name: &str) -> Result<()> {
        self.inner.delete_branch(name).await
    }
    async fn allocate(&self, runs: &[u64]) -> Result<Vec<PageId>> {
        self.inner.allocate(runs).await
    }
    async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        self.reads.fetch_add(ids.len(), Ordering::Relaxed);
        self.inner.read(ids).await
    }
    async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
        if self.fail_next_commit.swap(false, Ordering::Relaxed) {
            return Err(std::io::Error::other("simulated").into());
        }
        self.inner.commit(branch, commit).await
    }
    async fn used_pages(&self) -> Result<u64> {
        self.inner.used_pages().await
    }

    async fn begin_gc(&self) -> Result<Gc> {
        self.inner.begin_gc().await
    }
    async fn finish_gc(&self, gc: Gc, live: &HashSet<PageId>) -> Result<u64> {
        self.inner.finish_gc(gc, live).await
    }
}

/// A directory that is deleted after the test.
pub struct TemporaryDirectory(pub std::path::PathBuf);

impl TemporaryDirectory {
    pub fn new(name: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("visaldb-{}-{name}-{number}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&path);
        Self(path)
    }

    pub fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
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

/// Runs a simulation or a property test with new seeds, for as long as `VISALDB_SIM_MINUTES` says. Or only with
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
