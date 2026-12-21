use std::{
    collections::{BTreeMap, HashSet},
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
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

/// Counts the pages read from a `MemoryStore`.
#[derive(Default)]
pub struct CountingStore {
    pub inner: MemoryStore,
    reads: AtomicUsize,
}

impl CountingStore {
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
