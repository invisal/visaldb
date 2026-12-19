use std::{
    borrow::Cow,
    ops::{Bound, RangeBounds},
};

use super::{
    load, load_value,
    node::{Internal, InternalRef, Leaf, LeafRef, Node, ValueRef},
    track::{Tracker, next_key, normalize},
    write::Changes,
};
use crate::store::{PageId, PageStore, PinnedRoot, Result};

/// Reads the records in a key range one at a time, in key order.
///
/// Only the path to the current leaf is in memory, and a page is read only when
/// the cursor reaches it.
pub struct Cursor<'a, S> {
    store: &'a S,
    /// Keeps GC from freeing the pages, even if the snapshot is gone.
    _root: PinnedRoot,
    /// What the transaction that this cursor belongs to has changed.
    changes: Option<&'a Changes>,
    end: Bound<Vec<u8>>,
    /// Internal nodes above the current leaf, from the root down, each with the
    /// index of the child to visit next.
    path: Vec<(Children<'a>, usize)>,
    leaf: Option<Position<'a>>,
    /// Where to report what was read.
    scan: Option<Scan<'a>>,
}

struct Scan<'a> {
    tracker: &'a Tracker,
    /// The range, as `normalize` returns it.
    start: Vec<u8>,
    end: Option<Vec<u8>>,
}

/// The current leaf.
struct Position<'a> {
    records: Records<'a>,
    /// The record to return next.
    index: usize,
    /// Where the range ends in this leaf, or the number of records.
    end: usize,
}

impl<'a> Position<'a> {
    fn new(records: Records<'a>, index: usize, end: &Bound<Vec<u8>>) -> Self {
        let leaf = records.view();
        let end = match end {
            Bound::Included(key) => leaf.search(key).map_or_else(|i| i, |i| i + 1),
            Bound::Excluded(key) => leaf.search(key).unwrap_or_else(|i| i),
            Bound::Unbounded => leaf.len(),
        };
        Self {
            records,
            index,
            end,
        }
    }
}

/// An internal node, either stored or changed by a transaction.
enum Children<'a> {
    Stored(Internal),
    Changed(InternalRef<'a>),
}

/// A leaf, either stored or changed by a transaction.
enum Records<'a> {
    Stored(Leaf),
    Changed(LeafRef<'a>),
}

impl Children<'_> {
    fn view(&self) -> InternalRef<'_> {
        match self {
            Children::Stored(node) => node.view(),
            Children::Changed(node) => *node,
        }
    }
}

impl Records<'_> {
    fn view(&self) -> LeafRef<'_> {
        match self {
            Records::Stored(leaf) => leaf.view(),
            Records::Changed(leaf) => *leaf,
        }
    }
}

enum Opened<'a> {
    Internal(Children<'a>),
    Leaf(Records<'a>),
}

/// Opens a node. `level` is as for `load`.
async fn open_node<'a, S: PageStore>(
    store: &S,
    changes: Option<&'a Changes>,
    id: PageId,
    level: Option<u8>,
) -> Result<Opened<'a>> {
    if let Some(node) = changes.and_then(|changes| changes.node(id)) {
        return Ok(match node.level() {
            0 => Opened::Leaf(Records::Changed(node.leaf())),
            _ => Opened::Internal(Children::Changed(node.internal())),
        });
    }
    Ok(match load(store, id, level).await? {
        Node::Internal(node) => Opened::Internal(Children::Stored(node)),
        Node::Leaf(leaf) => Opened::Leaf(Records::Stored(leaf)),
    })
}

/// A record the cursor has reached.
pub struct Entry<'c, S> {
    store: &'c S,
    key: &'c [u8],
    value: ValueRef<'c>,
}

impl<'c, S: PageStore> Entry<'c, S> {
    pub fn key(&self) -> &'c [u8] {
        self.key
    }

    /// Returns the value. A large value is in overflow pages, which are read only
    /// when this is called.
    pub async fn value(&self) -> Result<Cow<'c, [u8]>> {
        load_value(self.store, self.value).await
    }
}

impl<'a, S: PageStore> Cursor<'a, S> {
    /// Goes down to the first record in the range. `top` is the top of the tree,
    /// or `None` if it is empty, and `root` keeps its stored pages alive.
    pub(super) async fn open(
        store: &'a S,
        root: PinnedRoot,
        top: Option<PageId>,
        changes: Option<&'a Changes>,
        tracker: Option<&'a Tracker>,
        range: impl RangeBounds<Vec<u8>>,
    ) -> Result<Self> {
        let mut cursor = Self {
            store,
            _root: root,
            changes,
            end: range.end_bound().cloned(),
            path: Vec::new(),
            leaf: None,
            scan: tracker.map(|tracker| {
                tracker.begin_scan();
                let (start, end) = normalize(&range);
                Scan {
                    tracker,
                    start,
                    end,
                }
            }),
        };
        let Some(mut id) = top else {
            return Ok(cursor);
        };
        let (key, skip_equal) = match range.start_bound() {
            Bound::Included(key) => (key.as_slice(), false),
            Bound::Excluded(key) => (key.as_slice(), true),
            Bound::Unbounded => (&[][..], false),
        };
        let mut level = None;
        loop {
            match open_node(store, changes, id, level).await? {
                Opened::Internal(children) => {
                    let node = children.view();
                    let index = node.search(key);
                    id = node.page(index);
                    level = Some(node.level() - 1);
                    cursor.path.push((children, index + 1));
                }
                Opened::Leaf(leaf) => {
                    let index = match leaf.view().search(key) {
                        Ok(index) => index + usize::from(skip_equal),
                        Err(index) => index,
                    };
                    cursor.leaf = Some(Position::new(leaf, index, &cursor.end));
                    return Ok(cursor);
                }
            }
        }
    }

    /// Returns the next record, or `None` at the end of the range.
    pub async fn next(&mut self) -> Result<Option<Entry<'_, S>>> {
        // Most calls stay in the same leaf.
        if !self.leaf.as_ref().is_some_and(|leaf| leaf.index < leaf.end) {
            self.find_leaf().await?;
        }
        let Some(leaf) = &mut self.leaf else {
            return Ok(None);
        };
        let (key, mut value) = leaf.records.view().get(leaf.index);
        if let Some(changes) = self.changes {
            value = changes.value(value);
        }
        leaf.index += 1;
        Ok(Some(Entry {
            store: self.store,
            key,
            value,
        }))
    }

    /// Moves to the next leaf if the current one has no records left. After the
    /// last leaf in the range, `self.leaf` is `None`.
    async fn find_leaf(&mut self) -> Result<()> {
        if let Some(scan) = &self.scan {
            scan.tracker.check_time()?;
        }
        loop {
            if let Some(leaf) = &self.leaf {
                if leaf.index < leaf.end {
                    return Ok(());
                }
                if leaf.end < leaf.records.view().len() {
                    // The range ends in this leaf.
                    self.path.clear();
                }
                self.leaf = None;
            }

            let Some((node, index)) = self.path.last_mut() else {
                return Ok(());
            };
            let children = node.view();
            if *index == children.len() {
                self.path.pop();
                continue;
            }
            let (lower_bound, child) = children.get(*index);
            if is_past(&self.end, lower_bound) {
                // Nothing from here on can be in the range.
                self.path.clear();
                return Ok(());
            }
            let level = Some(children.level() - 1);
            let opened = open_node(self.store, self.changes, child.page, level).await?;
            // Only move on once the page is loaded, so an error skips nothing.
            *index += 1;
            match opened {
                Opened::Internal(children) => self.path.push((children, 0)),
                Opened::Leaf(leaf) => self.leaf = Some(Position::new(leaf, 0, &self.end)),
            }
        }
    }
}

impl<S> Drop for Cursor<'_, S> {
    fn drop(&mut self) {
        let Some(scan) = self.scan.take() else {
            return;
        };
        // If the cursor stopped early, what comes after it was not read.
        let end = match &self.leaf {
            Some(leaf) if leaf.index > 0 => {
                Some(next_key(leaf.records.view().get(leaf.index - 1).0))
            }
            _ => scan.end,
        };
        scan.tracker.scanned(scan.start, end);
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
    use std::{collections::BTreeMap, ops::RangeBounds};

    use super::*;
    use crate::{
        btree::{Snapshot, WriteTxn},
        store::{MAIN_BRANCH, MemoryStore},
        test_util::{CountingStore, Random, run},
    };

    type Records = Vec<(Vec<u8>, Vec<u8>)>;

    async fn collect<S: PageStore>(store: &S, range: impl RangeBounds<Vec<u8>>) -> Result<Records> {
        let snapshot = Snapshot::open(store, MAIN_BRANCH).await?;
        read_to_end(snapshot.scan(range).await?).await
    }

    async fn read_to_end<S: PageStore>(mut cursor: Cursor<'_, S>) -> Result<Records> {
        let mut records = vec![];
        while let Some(entry) = cursor.next().await? {
            records.push((entry.key().to_vec(), entry.value().await?.into_owned()));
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
        for (seed, max_key, max_value) in [(1, 8, 8), (2, 12, 200), (3, 500, 524), (4, 12, 3_000)] {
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

            // Make changes that are not committed, to scan a mix of stored and
            // changed nodes. Deleting neighbors leaves some leaves empty.
            let committed = model.clone();
            let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
            for _ in 0..10 {
                let (key, value) = (random.bytes(max_key), random.bytes(max_value));
                run(txn.put(&key, &value)).unwrap();
                model.insert(key, value);
            }
            let start = random.below(model.len() / 2);
            let neighbors: Vec<_> = model.keys().skip(start).take(300).cloned().collect();
            for key in neighbors {
                assert!(run(txn.delete(&key)).unwrap());
                model.remove(&key);
            }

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
                let expected = |model: &BTreeMap<Vec<u8>, Vec<u8>>| -> Records {
                    let in_range = model.iter().filter(|(key, _)| range.contains(*key));
                    in_range.map(|(k, v)| (k.clone(), v.clone())).collect()
                };
                let cursor = run(txn.scan(range.clone())).unwrap();
                assert!(run(read_to_end(cursor)).unwrap() == expected(&model));
                // Snapshots must not see the uncommitted changes.
                assert!(run(collect(&store, range.clone())).unwrap() == expected(&committed));
            }
        }
    }

    #[test]
    fn scan_in_a_transaction_without_changes() {
        let store = MemoryStore::new();
        let txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        assert_eq!(run(read_to_end(run(txn.scan(..)).unwrap())).unwrap(), []);

        let store = numbers();
        let txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        let records = run(read_to_end(run(txn.scan(..)).unwrap())).unwrap();
        assert_eq!(records.len(), 10_000);
    }

    #[test]
    fn scan_reads_only_the_pages_it_needs() {
        let store = numbers();
        let count_reads = |range: (Bound<Vec<u8>>, Bound<Vec<u8>>), expected: usize| {
            store.take_reads();
            let records = run(collect(&store, range)).unwrap();
            assert_eq!(records.len(), expected);
            store.take_reads()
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
        store.take_reads();
        let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
        let mut cursor = run(snapshot.scan(..)).unwrap();
        for i in 0..10 {
            assert_eq!(run(cursor.next()).unwrap().unwrap().key(), key(i));
        }
        assert_eq!(store.take_reads(), 3);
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
        assert_eq!(store.take_reads(), 1);
        assert_eq!(*run(entry.value()).unwrap(), [2; 10_000]);
        assert_eq!(store.take_reads(), 3);
    }

    /// Multi-threaded async runtimes can only run futures that are `Send`.
    #[test]
    fn futures_are_send() {
        fn assert_send(_: impl Send) {}
        let store = MemoryStore::new();
        assert_send(collect(&store, ..));
        let txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        assert_send(txn.scan(..));
    }
}
