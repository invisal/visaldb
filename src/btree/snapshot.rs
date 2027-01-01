use std::{ops::RangeBounds, time::SystemTime};

use super::{Cursor, Finder, KeyRange, Order, count, find, load_value, sample, size};
use crate::store::{PageStore, PinnedRoot, Result};

/// A read-only view of a branch at one version. Later commits do not affect it.
pub struct Snapshot<'a, S> {
    store: &'a S,
    root: PinnedRoot,
    started: SystemTime,
}

impl<'a, S: PageStore> Snapshot<'a, S> {
    /// Opens the latest version of `branch`.
    pub async fn open(store: &'a S, branch: &str) -> Result<Self> {
        let root = store.root(branch).await?;
        Ok(Self {
            store,
            root,
            started: crate::store::s3::time_now(),
        })
    }

    /// Returns when this was opened.
    pub fn started(&self) -> SystemTime {
        self.started
    }

    pub async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.read(key, |value| Ok(value.to_vec())).await
    }

    /// Like `get`, but passes the value to `decode` instead of copying it.
    pub async fn read<T>(
        &self,
        key: &[u8],
        decode: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        let Some(id) = self.root.page else {
            return Ok(None);
        };
        match find(self.store, id, None, key).await? {
            Some(found) => Ok(Some(decode(&load_value(self.store, found.value()).await?)?)),
            None => Ok(None),
        }
    }

    /// Like `read`, but faster if the key is close to the one before it.
    pub async fn read_near<T>(
        &self,
        finder: &mut Finder,
        key: &[u8],
        decode: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        match self.root.page {
            Some(root) => finder.read(self.store, root, key, decode).await,
            None => Ok(None),
        }
    }

    /// Returns the number of records in `range`, without reading them all.
    pub async fn estimate(&self, range: &KeyRange) -> Result<u64> {
        count(self.store, self.root.page, range).await
    }

    /// Returns about how many bytes of pages the records in `range` take, without reading
    /// them all. For everything, this is the size of the whole tree.
    pub async fn size(&self, range: &KeyRange) -> Result<u64> {
        size(self.store, self.root.page, range).await
    }

    /// Starts reading the records whose keys are in `range`, in key order. Use
    /// `..` for all of them.
    pub async fn scan(&self, range: impl RangeBounds<Vec<u8>>) -> Result<Cursor<'a, S>> {
        self.open_cursor(range, Order::Ascending).await
    }

    /// Like `scan`, but starts with the last record and goes backwards.
    pub async fn scan_back(&self, range: impl RangeBounds<Vec<u8>>) -> Result<Cursor<'a, S>> {
        self.open_cursor(range, Order::Descending).await
    }

    /// Returns a key from about this part of the range: 0.5 is the middle. Can return
    /// `None` at the edges.
    pub async fn sample(&self, range: &KeyRange, part: f64) -> Result<Option<Vec<u8>>> {
        sample(self.store, self.root.page, range, part).await
    }

    pub(super) async fn open_cursor(
        &self,
        range: impl RangeBounds<Vec<u8>>,
        order: Order,
    ) -> Result<Cursor<'a, S>> {
        let (root, top) = (self.root.clone(), self.root.page);
        Cursor::open(self.store, root, top, None, None, range, order).await
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Bound;

    use super::*;
    use crate::{
        btree::{
            WriteTxn,
            node::{Child, NodeBuf, Summary, ValueRef},
        },
        store::{Commit, Error, MAIN_BRANCH, MemoryStore, PAGE_SIZE, Page, PageId},
        test_util::{Random, read_all, run},
    };

    fn leaf(id: u64, records: &[(&str, &str)]) -> Page {
        let mut node = NodeBuf::new(0);
        for (key, value) in records {
            assert!(node.insert_value(
                node.len(),
                key.as_bytes(),
                ValueRef::Inline(value.as_bytes())
            ));
        }
        node.finish(PageId(id))
    }

    fn internal(id: u64, level: u8, children: &[(&str, u64)]) -> Page {
        let mut node = NodeBuf::new(level);
        for (key, page) in children {
            // `get` does not look at the summary.
            let child = Child {
                page: PageId(*page),
                summary: Summary::EMPTY,
            };
            assert!(node.insert_child(node.len(), key.as_bytes(), child));
        }
        node.finish(PageId(id))
    }

    /// Commits `pages` to main. Each page must be built with the ID it gets
    /// here, counting up from 0, and the last one becomes the root.
    fn commit(store: &MemoryStore, pages: Vec<Page>) {
        let first = run(store.allocate(&[pages.len() as u64])).unwrap()[0].0;
        let pages: Vec<_> = (first..).map(PageId).zip(pages).collect();
        let commit = Commit {
            base: *run(store.root(MAIN_BRANCH)).unwrap(),
            root: pages.last().map(|(id, _)| *id),
            pages,
            made_from: Default::default(),
            replaced: Vec::new(),
        };
        run(store.commit(MAIN_BRANCH, commit)).unwrap();
    }

    fn open(store: &MemoryStore) -> Snapshot<'_, MemoryStore> {
        run(Snapshot::open(store, MAIN_BRANCH)).unwrap()
    }

    fn get(snapshot: &Snapshot<MemoryStore>, key: &str) -> Option<String> {
        let value = run(snapshot.get(key.as_bytes())).unwrap();
        value.map(|value| String::from_utf8(value).unwrap())
    }

    #[test]
    fn empty_tree_has_no_keys() {
        assert_eq!(get(&open(&MemoryStore::new()), "a"), None);
    }

    #[test]
    fn get_walks_down_to_the_right_leaf() {
        let store = MemoryStore::new();
        commit(
            &store,
            vec![
                leaf(0, &[("ant", "0"), ("apple", "1")]),
                leaf(1, &[("banana", "2"), ("cherry", "3")]),
                leaf(2, &[("mango", "4")]),
                internal(3, 1, &[("", 0), ("b", 1)]),
                internal(4, 1, &[("", 2)]),
                internal(5, 2, &[("", 3), ("m", 4)]),
            ],
        );
        let snapshot = open(&store);
        for (i, key) in ["ant", "apple", "banana", "cherry", "mango"]
            .iter()
            .enumerate()
        {
            assert_eq!(get(&snapshot, key), Some(i.to_string()));
        }
        // "b" and "m" are separators in internal nodes, not real keys.
        for key in ["", "a", "b", "blue", "m", "zebra"] {
            assert_eq!(get(&snapshot, key), None);
        }
    }

    #[test]
    fn snapshot_ignores_later_commits() {
        let store = MemoryStore::new();
        commit(&store, vec![leaf(0, &[("a", "old")])]);
        let before = open(&store);
        commit(&store, vec![leaf(1, &[("a", "new")])]);

        assert_eq!(get(&before, "a").as_deref(), Some("old"));
        assert_eq!(get(&open(&store), "a").as_deref(), Some("new"));
    }

    #[test]
    fn child_at_wrong_level_is_an_error() {
        let store = MemoryStore::new();
        // The root points to itself.
        commit(&store, vec![internal(0, 1, &[("", 0)])]);
        assert!(matches!(
            run(open(&store).get(b"a")),
            Err(Error::CorruptPage(_))
        ));
    }

    #[test]
    fn estimate_counts_the_records_in_a_range() {
        let store = MemoryStore::new();
        let mut random = Random(7);
        let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        for _ in 0..5_000 {
            run(txn.put(&random.bytes(12), &[0; 100])).unwrap();
        }
        run(txn.commit()).unwrap();
        let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
        let records = run(read_all(&snapshot)).unwrap();
        let mut bound = || match random.below(5) {
            0 => Bound::Unbounded,
            1 | 2 => Bound::Included(random.bytes(12)),
            _ => Bound::Excluded(random.bytes(12)),
        };
        for _ in 0..2_000 {
            let range = (bound(), bound());
            let expected = records.keys().filter(|key| range.contains(*key)).count();
            let found = run(snapshot.estimate(&range)).unwrap();
            assert_eq!(found, expected as u64, "{range:?}");
        }
    }

    #[test]
    fn size_counts_the_pages_of_a_range() {
        let store = MemoryStore::new();
        let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        // Small records under "a", and under "b" values of 3 overflow pages each.
        for i in 0..2_000u32 {
            run(txn.put(&[b"a", &i.to_be_bytes()[..]].concat(), &[1; 100])).unwrap();
        }
        for i in 0..50u32 {
            run(txn.put(&[b"b", &i.to_be_bytes()[..]].concat(), &[2; 10_000])).unwrap();
        }
        run(txn.commit()).unwrap();
        let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
        let pages = |range: (Bound<&[u8]>, Bound<&[u8]>)| {
            let range = (range.0.map(<[u8]>::to_vec), range.1.map(<[u8]>::to_vec));
            run(snapshot.size(&range)).unwrap() as f64 / PAGE_SIZE as f64
        };

        // Everything is exact: only this one version was written.
        let all = pages((Bound::Unbounded, Bound::Unbounded));
        assert_eq!(all, store.page_count() as f64);
        let a = pages((Bound::Unbounded, Bound::Excluded(b"b")));
        let b = pages((Bound::Included(b"b"), Bound::Unbounded));
        // Each leaf has about 36 of the small records.
        assert!((55.0..=60.0).contains(&a), "{a}");
        // The overflow pages, and the leaves that point to them.
        assert!((150.0..=160.0).contains(&b), "{b}");
        // Only the internal nodes of the paths down are not counted.
        assert!(a + b <= all && a + b >= all - 3.0, "{a} + {b} of {all}");
        assert_eq!(pages((Bound::Included(b"c"), Bound::Unbounded)), 0.0);
    }
}
