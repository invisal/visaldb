use std::ops::Bound;

use super::{
    load, load_value,
    node::{Internal, Leaf, Node, ValueRef},
};
use crate::store::{PageId, PageStore, Result};

/// Reads the records in a key range one at a time, in key order.
///
/// Only the path to the current leaf is in memory, and a page is read only when
/// the cursor reaches it.
pub struct Cursor<'a, S> {
    store: &'a S,
    end: Bound<Vec<u8>>,
    /// Internal nodes above the current leaf, from the root down, each with the
    /// index of the child to visit next.
    path: Vec<(Internal, usize)>,
    /// The current leaf, with the index of the record to return next.
    leaf: Option<(Leaf, usize)>,
}

/// A record the cursor has reached.
pub struct Entry<'c, S> {
    store: &'c S,
    key: &'c [u8],
    value: ValueRef<'c>,
}

impl<S: PageStore> Entry<'_, S> {
    pub fn key(&self) -> &[u8] {
        self.key
    }

    /// Returns the value. A large value is in overflow pages, which are read only
    /// when this is called.
    pub async fn value(&self) -> Result<Vec<u8>> {
        load_value(self.store, self.value).await
    }
}

impl<'a, S: PageStore> Cursor<'a, S> {
    /// Goes down to the first record in the range.
    pub(super) async fn open(
        store: &'a S,
        root: Option<PageId>,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
    ) -> Result<Self> {
        let mut cursor = Self {
            store,
            end,
            path: Vec::new(),
            leaf: None,
        };
        let Some(mut id) = root else {
            return Ok(cursor);
        };
        let (key, skip_equal) = match &start {
            Bound::Included(key) => (key.as_slice(), false),
            Bound::Excluded(key) => (key.as_slice(), true),
            Bound::Unbounded => (&[][..], false),
        };
        let mut level = None;
        loop {
            match load(store, id, level).await? {
                Node::Internal(node) => {
                    let index = node.search(key);
                    id = node.get(index).1.page;
                    level = Some(node.level() - 1);
                    cursor.path.push((node, index + 1));
                }
                Node::Leaf(leaf) => {
                    let index = match leaf.search(key) {
                        Ok(index) => index + usize::from(skip_equal),
                        Err(index) => index,
                    };
                    cursor.leaf = Some((leaf, index));
                    return Ok(cursor);
                }
            }
        }
    }

    /// Returns the next record, or `None` at the end of the range.
    pub async fn next(&mut self) -> Result<Option<Entry<'_, S>>> {
        self.find_leaf().await?;
        let Some((leaf, index)) = &mut self.leaf else {
            return Ok(None);
        };
        let (key, value) = leaf.get(*index);
        if is_past(&self.end, key) {
            // Stay here, so that calling `next` again also returns `None`.
            return Ok(None);
        }
        *index += 1;
        Ok(Some(Entry {
            store: self.store,
            key,
            value,
        }))
    }

    /// Moves to the next leaf if the current one has no records left. After the
    /// last leaf in the range, `self.leaf` is `None`.
    async fn find_leaf(&mut self) -> Result<()> {
        loop {
            if let Some((leaf, index)) = &self.leaf
                && *index < leaf.len()
            {
                return Ok(());
            }
            self.leaf = None;

            let Some((node, index)) = self.path.last_mut() else {
                return Ok(());
            };
            if *index == node.len() {
                self.path.pop();
                continue;
            }
            let (lower_bound, child) = node.get(*index);
            if is_past(&self.end, lower_bound) {
                // Nothing from here on can be in the range.
                self.path.clear();
                return Ok(());
            }
            let loaded = load(self.store, child.page, Some(node.level() - 1)).await?;
            // Only move on once the page is loaded, so an error skips nothing.
            *index += 1;
            match loaded {
                Node::Internal(node) => self.path.push((node, 0)),
                Node::Leaf(leaf) => self.leaf = Some((leaf, 0)),
            }
        }
    }
}

/// Returns whether `key` comes after the end of the range.
fn is_past(end: &Bound<Vec<u8>>, key: &[u8]) -> bool {
    match end {
        Bound::Included(end) => key > end.as_slice(),
        Bound::Excluded(end) => key >= end.as_slice(),
        Bound::Unbounded => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        ops::RangeBounds,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::{
        btree::{Snapshot, WriteTxn},
        store::{Commit, MAIN_BRANCH, MemoryStore, Page, Root},
        test_util::{Random, run},
    };

    type Records = Vec<(Vec<u8>, Vec<u8>)>;

    /// Counts the pages read from a `MemoryStore`.
    #[derive(Default)]
    struct CountingStore {
        inner: MemoryStore,
        reads: AtomicUsize,
    }

    impl PageStore for CountingStore {
        async fn root(&self, branch: &str) -> Result<Root> {
            self.inner.root(branch).await
        }
        async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
            self.inner.create_branch(name, from).await
        }
        async fn allocate(&self, count: u64) -> Result<PageId> {
            self.inner.allocate(count).await
        }
        async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
            self.reads.fetch_add(ids.len(), Ordering::Relaxed);
            self.inner.read(ids).await
        }
        async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
            self.inner.commit(branch, commit).await
        }
    }

    async fn collect<S: PageStore>(store: &S, range: impl RangeBounds<Vec<u8>>) -> Result<Records> {
        let snapshot = Snapshot::open(store, MAIN_BRANCH).await?;
        let mut cursor = snapshot.scan(range).await?;
        let mut records = vec![];
        while let Some(entry) = cursor.next().await? {
            records.push((entry.key().to_vec(), entry.value().await?));
        }
        assert!(cursor.next().await?.is_none(), "the end must be final");
        Ok(records)
    }

    /// Keys 0..10,000 with 100-byte values: 35 per leaf, in a 3-level tree.
    fn numbers() -> CountingStore {
        let store = CountingStore::default();
        let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        for i in 0..10_000 {
            run(txn.put(&key(i), &[7; 100])).unwrap();
        }
        run(txn.commit()).unwrap();
        store
    }

    fn key(i: u64) -> Vec<u8> {
        i.to_be_bytes().to_vec()
    }

    #[test]
    fn empty_tree_has_no_records() {
        assert_eq!(run(collect(&MemoryStore::new(), ..)).unwrap(), []);
    }

    #[test]
    fn random_ranges_match_btreemap() {
        for (seed, max_key, max_value) in [(1, 8, 8), (2, 12, 200), (3, 500, 524)] {
            let store = MemoryStore::new();
            let mut random = Random(seed);
            let mut model = BTreeMap::new();
            let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
            for _ in 0..2_000 {
                let (key, value) = (random.bytes(max_key), random.bytes(max_value));
                run(txn.put(&key, &value)).unwrap();
                model.insert(key, value);
            }
            run(txn.commit()).unwrap();

            for _ in 0..500 {
                // Half of the bounds are existing keys, to test exact matches.
                let mut bound = || {
                    let key = if random.below(2) == 0 {
                        model.keys().nth(random.below(model.len())).unwrap().clone()
                    } else {
                        random.bytes(max_key)
                    };
                    match random.below(5) {
                        0 => Bound::Unbounded,
                        1 | 2 => Bound::Included(key),
                        _ => Bound::Excluded(key),
                    }
                };
                let range = (bound(), bound());
                // `BTreeMap::range` panics on backwards ranges, so filter.
                let expected: Records = model
                    .iter()
                    .filter(|(key, _)| range.contains(*key))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                assert_eq!(run(collect(&store, range)).unwrap(), expected);
            }
        }
    }

    #[test]
    fn scan_reads_only_the_pages_it_needs() {
        let store = numbers();
        let count_reads = |range: (Bound<Vec<u8>>, Bound<Vec<u8>>), expected: usize| {
            store.reads.store(0, Ordering::Relaxed);
            let records = run(collect(&store, range)).unwrap();
            assert_eq!(records.len(), expected);
            store.reads.load(Ordering::Relaxed)
        };
        let range = |from, to| (Bound::Included(key(from)), Bound::Excluded(key(to)));

        // One path of 3 pages, even when the range ends exactly with the leaf.
        assert_eq!(count_reads(range(5, 10), 5), 3);
        assert_eq!(count_reads(range(0, 35), 35), 3);
        // One more record needs one more leaf.
        assert_eq!(count_reads(range(0, 36), 36), 4);
    }

    #[test]
    fn stopping_early_reads_no_further() {
        let store = numbers();
        store.reads.store(0, Ordering::Relaxed);
        let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
        let mut cursor = run(snapshot.scan(..)).unwrap();
        for i in 0..10 {
            assert_eq!(run(cursor.next()).unwrap().unwrap().key(), key(i));
        }
        assert_eq!(store.reads.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn large_values_are_read_only_on_request() {
        let store = CountingStore::default();
        let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        run(txn.put(b"a", &[1; 10_000])).unwrap();
        run(txn.put(b"b", &[2; 10_000])).unwrap();
        run(txn.commit()).unwrap();

        let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
        let mut cursor = run(snapshot.scan(..)).unwrap();
        assert_eq!(run(cursor.next()).unwrap().unwrap().key(), b"a");
        let entry = run(cursor.next()).unwrap().unwrap();
        assert_eq!(store.reads.load(Ordering::Relaxed), 1);
        assert_eq!(run(entry.value()).unwrap(), [2; 10_000]);
        assert_eq!(store.reads.load(Ordering::Relaxed), 1 + 3);
    }

    /// Multi-threaded async runtimes can only run futures that are `Send`.
    #[test]
    fn futures_are_send() {
        fn assert_send(_: impl Send) {}
        let store = MemoryStore::new();
        assert_send(collect(&store, ..));
    }
}
