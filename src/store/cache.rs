use std::{
    collections::{HashMap, HashSet},
    hash::{BuildHasherDefault, Hasher},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use super::{
    Commit, Gc, PAGE_SIZE, Page, PageId, PageStore, PinnedRoot, Restore, Result, Root, Written,
};

/// Must be a power of two.
const SHARDS: usize = 16;

/// Keeps recently used pages of another store in memory.
///
/// Stored pages never change, so there is nothing to write back and readers do
/// not block each other. A store may use an ID again after GC freed its page.
/// Then the commit that does so also replaces the page here, and until then
/// nothing refers to that ID.
pub struct Cache<S> {
    store: S,
    pool: Arc<Pool>,
    /// The number of this store in the pool.
    number: u64,
}

/// The memory of one or more caches. A store that is used more gets more of it.
pub struct Pool {
    /// Each page belongs to one shard, so that threads rarely wait for each other.
    shards: Vec<Mutex<Shard>>,
    stores: AtomicU64,
}

/// How a cache is used. The counts are since it was opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheUsage {
    pub bytes: u64,
    /// The most that it keeps.
    pub capacity: u64,
    pub hits: u64,
    pub misses: u64,
}

/// Page IDs are only unique in a store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    store: u64,
    id: PageId,
}

/// Evicts with the CLOCK algorithm: a hand goes around the slots, and takes the
/// first page that was not used since the hand last passed it.
struct Shard {
    slots: Vec<Slot>,
    positions: HashMap<Key, usize, BuildHasherDefault<IdHasher>>,
    hand: usize,
    capacity: usize,
    /// Under the lock of the shard anyway, so counting costs next to nothing.
    hits: u64,
    misses: u64,
}

struct Slot {
    key: Key,
    page: Page,
    used: bool,
}

impl Pool {
    /// Keeps up to about `bytes` of pages in memory.
    pub fn new(bytes: usize) -> Self {
        let capacity = capacity_of_shard(bytes);
        let shard = || Shard {
            slots: Vec::new(),
            positions: HashMap::default(),
            hand: 0,
            capacity,
            hits: 0,
            misses: 0,
        };
        Self {
            shards: (0..SHARDS).map(|_| Mutex::new(shard())).collect(),
            stores: AtomicU64::new(0),
        }
    }

    /// Keeps up to about `bytes` from now on. Pages that no longer fit are forgotten, which is
    /// all that it takes: the store has them, and whoever reads one now keeps it.
    pub fn resize(&self, bytes: usize) {
        let capacity = capacity_of_shard(bytes);
        for shard in &self.shards {
            let mut shard = shard.lock().unwrap_or_else(PoisonError::into_inner);
            let dropped = shard.resize(capacity);
            // Freed without the lock, so that readers of this shard do not wait for it.
            drop(shard);
            drop(dropped);
        }
    }

    /// How full it is, and how often it had what was looked for.
    pub fn usage(&self) -> CacheUsage {
        let mut usage = CacheUsage::default();
        for shard in &self.shards {
            let shard = shard.lock().unwrap_or_else(PoisonError::into_inner);
            usage.bytes += (shard.slots.len() * PAGE_SIZE) as u64;
            usage.capacity += (shard.capacity * PAGE_SIZE) as u64;
            usage.hits += shard.hits;
            usage.misses += shard.misses;
        }
        usage
    }
}

/// How many pages each shard keeps. Never none: the hand goes around this many slots.
fn capacity_of_shard(bytes: usize) -> usize {
    (bytes / PAGE_SIZE / SHARDS).max(1)
}

impl<S> Cache<S> {
    /// Keeps up to about `bytes` of pages in memory.
    pub fn new(store: S, bytes: usize) -> Self {
        Self::with_pool(store, &Arc::new(Pool::new(bytes)))
    }

    /// Keeps pages in memory that other stores also use.
    pub fn with_pool(store: S, pool: &Arc<Pool>) -> Self {
        Self {
            store,
            pool: pool.clone(),
            number: pool.stores.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    fn key(&self, id: PageId) -> Key {
        let store = self.number;
        Key { store, id }
    }

    fn shard(&self, id: PageId) -> MutexGuard<'_, Shard> {
        let shard = &self.pool.shards[id.0 as usize % SHARDS];
        shard.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Shard {
    fn get(&mut self, key: Key) -> Option<Page> {
        let Some(position) = self.positions.get(&key) else {
            self.misses += 1;
            return None;
        };
        self.hits += 1;
        let slot = &mut self.slots[*position];
        slot.used = true;
        Some(slot.page.clone())
    }

    fn insert(&mut self, key: Key, page: Page) {
        let used = false;
        let slot = Slot { key, page, used };
        if let Some(position) = self.positions.get(&key) {
            self.slots[*position] = slot;
        } else if self.slots.len() < self.capacity {
            self.positions.insert(key, self.slots.len());
            self.slots.push(slot);
        } else {
            while std::mem::take(&mut self.slots[self.hand].used) {
                self.hand = (self.hand + 1) % self.capacity;
            }
            self.positions.remove(&self.slots[self.hand].key);
            self.positions.insert(key, self.hand);
            self.slots[self.hand] = slot;
            self.hand = (self.hand + 1) % self.capacity;
        }
    }

    /// Returns the pages that no longer fit. Which ones stay is not chosen by use: the hand
    /// sorts that out again as pages are read.
    fn resize(&mut self, capacity: usize) -> Vec<Slot> {
        self.capacity = capacity;
        if self.slots.len() <= capacity {
            return Vec::new();
        }
        let dropped = self.slots.split_off(capacity);
        for slot in &dropped {
            self.positions.remove(&slot.key);
        }
        self.slots.shrink_to_fit();
        self.positions.shrink_to_fit();
        if self.hand >= capacity {
            self.hand = 0;
        }
        dropped
    }
}

/// Page IDs are mostly consecutive, so a multiplication spreads them well, and
/// it is much faster than the default, which defends against chosen keys.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn write(&mut self, _: &[u8]) {
        unreachable!("page IDs are hashed as u64")
    }

    /// Called with the number of the store, and then with the ID.
    fn write_u64(&mut self, value: u64) {
        let value = self.0.rotate_left(7) ^ value;
        self.0 = value.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(32);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

impl<S: PageStore> PageStore for Cache<S> {
    async fn branches(&self) -> Result<Vec<String>> {
        self.store.branches().await
    }

    async fn restore(&self, restore: Restore<'_>) -> Result<u64> {
        self.store.restore(restore).await
    }

    async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        let found: Vec<_> = ids
            .iter()
            .map(|id| self.shard(*id).get(self.key(*id)))
            .collect();
        let missing = ids.iter().zip(&found);
        let missing: Vec<_> = missing
            .filter(|(_, page)| page.is_none())
            .map(|(id, _)| *id)
            .collect();
        let mut loaded = Vec::new();
        if !missing.is_empty() {
            loaded = self.store.read(&missing).await?;
            for (id, page) in missing.iter().zip(&loaded) {
                self.shard(*id).insert(self.key(*id), page.clone());
            }
        }
        let mut loaded = loaded.into_iter();
        Ok(found
            .into_iter()
            .filter_map(|page| page.or_else(|| loaded.next()))
            .collect())
    }

    async fn read_one(&self, id: PageId) -> Result<Page> {
        // A variable, because a `match` would keep the shard locked.
        let found = self.shard(id).get(self.key(id));
        if let Some(page) = found {
            return Ok(page);
        }
        let page = self.store.read_one(id).await?;
        self.shard(id).insert(self.key(id), page.clone());
        Ok(page)
    }

    async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
        // This must be before the commit: after it, others could already look
        // for the new pages, and find old ones that had the same ID.
        for (id, page) in &commit.pages {
            self.shard(*id).insert(self.key(*id), page.clone());
        }
        self.store.commit(branch, commit).await
    }

    async fn write_commit(&self, branch: &str, commit: Commit) -> Result<(Root, Written)> {
        // Before it, as in `commit`.
        for (id, page) in &commit.pages {
            self.shard(*id).insert(self.key(*id), page.clone());
        }
        self.store.write_commit(branch, commit).await
    }

    async fn sync_commit(&self, written: Written) -> Result<()> {
        self.store.sync_commit(written).await
    }

    async fn newest_root(&self, branch: &str) -> Result<PinnedRoot> {
        self.store.newest_root(branch).await
    }

    async fn root(&self, branch: &str) -> Result<PinnedRoot> {
        self.store.root(branch).await
    }

    async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
        self.store.create_branch(name, from).await
    }

    async fn delete_branch(&self, name: &str) -> Result<()> {
        self.store.delete_branch(name).await
    }

    async fn allocate(&self, runs: &[u64]) -> Result<Vec<PageId>> {
        self.store.allocate(runs).await
    }

    async fn used_pages(&self) -> Result<u64> {
        self.store.used_pages().await
    }

    async fn begin_gc(&self) -> Result<Gc> {
        self.store.begin_gc().await
    }

    async fn finish_gc(&self, gc: Gc, live: &HashSet<PageId>) -> Result<u64> {
        self.store.finish_gc(gc, live).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        btree::{Snapshot, WriteTxn, collect_garbage},
        store::MAIN_BRANCH,
        test_util::{CountingStore, Random, read_all, run},
    };

    fn page(fill: u8) -> Page {
        Page::new(&[fill; PAGE_SIZE])
    }

    #[test]
    fn shard_keeps_used_pages_and_its_size() {
        let cache = Cache::new((), 4 * SHARDS * PAGE_SIZE);
        let mut shard = cache.shard(PageId(0));
        for i in 0..4 {
            shard.insert(cache.key(PageId(i)), page(i as u8));
        }
        assert_eq!(shard.get(cache.key(PageId(1))), Some(page(1)));
        // Evicts 0, 2 and 3, as 1 was used.
        for i in 4..7 {
            shard.insert(cache.key(PageId(i)), page(i as u8));
        }
        for i in [1, 4, 5, 6] {
            assert_eq!(shard.get(cache.key(PageId(i))), Some(page(i as u8)));
        }
        for i in [0, 2, 3] {
            assert_eq!(shard.get(cache.key(PageId(i))), None);
        }
        shard.insert(cache.key(PageId(1)), page(9));
        assert_eq!(shard.get(cache.key(PageId(1))), Some(page(9)));
        assert_eq!((shard.slots.len(), shard.positions.len()), (4, 4));
    }

    #[test]
    fn a_shard_that_is_resized_keeps_what_fits_and_goes_on() {
        let cache = Cache::new((), 4 * SHARDS * PAGE_SIZE);
        let key = |i| cache.key(PageId(i));
        let fill = |from: u64, to: u64| {
            let mut shard = cache.shard(PageId(0));
            for i in from..to {
                shard.insert(key(i), page(i as u8));
            }
        };
        let sizes = || {
            let shard = cache.shard(PageId(0));
            (shard.slots.len(), shard.positions.len(), shard.capacity)
        };
        // Full, and the hand is at the last slot, which the smaller one does not have.
        fill(0, 7);
        assert_eq!(cache.shard(PageId(0)).hand, 3);

        cache.pool.resize(2 * SHARDS * PAGE_SIZE);
        assert_eq!(sizes(), (2, 2, 2));
        assert_eq!(cache.pool.usage().capacity, (2 * SHARDS * PAGE_SIZE) as u64);
        fill(7, 20);
        assert_eq!(sizes(), (2, 2, 2));
        for i in [18, 19] {
            assert_eq!(cache.shard(PageId(0)).get(key(i)), Some(page(i as u8)));
        }

        // A larger one keeps all that it has, and fills up.
        cache.pool.resize(8 * SHARDS * PAGE_SIZE);
        fill(20, 26);
        assert_eq!(sizes(), (8, 8, 8));
        for i in 18..26 {
            assert_eq!(cache.shard(PageId(0)).get(key(i)), Some(page(i as u8)));
        }
        fill(26, 40);
        assert_eq!(sizes(), (8, 8, 8));

        // Never none, as the hand goes around the slots.
        cache.pool.resize(0);
        fill(40, 44);
        assert_eq!(sizes(), (1, 1, 1));
        assert_eq!(cache.shard(PageId(0)).get(key(43)), Some(page(43)));
    }

    #[test]
    fn a_pool_is_resized_while_it_is_read_and_written() {
        let store = Cache::new(crate::store::MemoryStore::new(), 64 * PAGE_SIZE);
        let pool = store.pool.clone();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut random = Random(5);
                while !done.load(Ordering::Relaxed) {
                    pool.resize(random.below(200) * PAGE_SIZE);
                }
            });
            // Pages are freed and their IDs used again, as in the test below.
            let mut random = Random(6);
            let mut model = BTreeMap::new();
            for _ in 0..300 {
                let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
                for _ in 0..10 {
                    let (key, value) = (random.bytes(5), random.bytes(3_000));
                    run(txn.put(&key, &value)).unwrap();
                    model.insert(key, value);
                }
                run(txn.commit()).unwrap();
                run(collect_garbage(&store)).unwrap();
                let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
                assert!(run(read_all(&snapshot)).unwrap() == model);
            }
            done.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn stores_that_share_a_pool_never_see_pages_of_each_other() {
        let pool = Arc::new(Pool::new(1 << 20));
        let stores = [0u8, 1].map(|_| Cache::with_pool(crate::store::MemoryStore::new(), &pool));
        // Both give out the same page IDs.
        for (fill, store) in (1..).zip(&stores) {
            let mut txn = run(WriteTxn::begin(store, MAIN_BRANCH)).unwrap();
            run(txn.put(b"key", &[fill])).unwrap();
            run(txn.commit()).unwrap();
        }
        for (fill, store) in (1..).zip(&stores) {
            let snapshot = run(Snapshot::open(store, MAIN_BRANCH)).unwrap();
            assert_eq!(run(snapshot.get(b"key")).unwrap(), Some(vec![fill]));
        }
    }

    #[test]
    fn cached_pages_are_not_read_again() {
        let store = Cache::new(CountingStore::default(), 1 << 20);
        let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        run(txn.put(b"small", b"1")).unwrap();
        run(txn.put(b"large", &[7; 20_000])).unwrap();
        run(txn.commit()).unwrap();

        // A cache without the pages of the commit.
        let store = Cache::new(store.store, 1 << 20);
        for expected_reads in [1 + 5, 0] {
            let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
            assert_eq!(run(snapshot.get(b"small")).unwrap().unwrap(), b"1");
            assert_eq!(run(snapshot.get(b"large")).unwrap().unwrap(), [7; 20_000]);
            assert_eq!(store.store.take_reads(), expected_reads);
        }
    }

    #[test]
    fn reused_ids_never_return_old_pages() {
        // Small enough to evict, and large enough to often keep old pages.
        for pages in [16, 64, 1_000] {
            let store = Cache::new(crate::store::MemoryStore::new(), pages * PAGE_SIZE);
            let mut random = Random(1);
            let mut model = BTreeMap::new();
            let mut freed = 0;
            for _ in 0..300 {
                let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
                for _ in 0..10 {
                    let (key, value) = (random.bytes(5), random.bytes(3_000));
                    run(txn.put(&key, &value)).unwrap();
                    model.insert(key, value);
                }
                run(txn.commit()).unwrap();
                freed += run(collect_garbage(&store)).unwrap();
                let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
                assert!(run(read_all(&snapshot)).unwrap() == model);
            }
            assert!(freed > 1_000);
        }
    }
}
