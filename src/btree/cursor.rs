use std::{
    borrow::Cow,
    ops::{Bound, RangeBounds},
};

use super::{
    load, load_value,
    node::{Internal, InternalRef, Key, Leaf, LeafRef, Node, ValueRef},
    track::{Tracker, next_key, normalize},
    write::Changes,
};
use crate::{
    interrupt,
    store::{PageId, PageStore, PinnedRoot, Result},
};

/// The order in which to read records.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Order {
    Ascending,
    Descending,
}

/// Reads the records in a key range one at a time, in key order or backwards.
///
/// Only the path to the current leaf is in memory, and a page is read only when
/// the cursor reaches it.
pub struct Cursor<'a, S> {
    store: &'a S,
    /// Keeps GC from freeing the pages, even if the snapshot is gone.
    _root: PinnedRoot,
    /// What the transaction that this cursor belongs to has changed.
    changes: Option<&'a Changes>,
    start: Bound<Vec<u8>>,
    end: Bound<Vec<u8>>,
    order: Order,
    /// Internal nodes above the current leaf, from the root down, each with how many
    /// children are before the next one to visit. When going backwards, this is the
    /// number of children that are left.
    path: Vec<(Children<'a>, usize)>,
    leaf: Option<Position<'a>>,
    /// The key of the last record, if its page stores what its keys share only once.
    key: Vec<u8>,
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
    /// The records from here to before `end` are in the range, and not returned yet.
    start: usize,
    end: usize,
}

impl<'a> Position<'a> {
    fn new(records: Records<'a>, start: &Bound<Vec<u8>>, end: &Bound<Vec<u8>>) -> Self {
        let leaf = records.view();
        let start = match start {
            Bound::Included(key) => leaf.search(key).unwrap_or_else(|i| i),
            Bound::Excluded(key) => leaf.search(key).map_or_else(|i| i, |i| i + 1),
            Bound::Unbounded => 0,
        };
        let end = match end {
            Bound::Included(key) => leaf.search(key).map_or_else(|i| i, |i| i + 1),
            Bound::Excluded(key) => leaf.search(key).unwrap_or_else(|i| i),
            Bound::Unbounded => leaf.len(),
        };
        Self {
            records,
            start,
            end,
        }
    }

    /// Returns how many records are left.
    fn left(&self) -> usize {
        // A backwards range can end before it starts.
        self.end.saturating_sub(self.start)
    }

    /// Passes some of the records that are left, and returns the last one of them.
    fn advance(&mut self, order: Order, count: usize) -> usize {
        match order {
            Order::Ascending => {
                self.start += count;
                self.start - 1
            }
            Order::Descending => {
                self.end -= count;
                self.end
            }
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
    /// Goes down to the first record to return. `top` is the top of the tree,
    /// or `None` if it is empty, and `root` keeps its stored pages alive.
    pub(super) async fn open(
        store: &'a S,
        root: PinnedRoot,
        top: Option<PageId>,
        changes: Option<&'a Changes>,
        tracker: Option<&'a Tracker>,
        range: impl RangeBounds<Vec<u8>>,
        order: Order,
    ) -> Result<Self> {
        let mut cursor = Self {
            store,
            _root: root,
            changes,
            start: range.start_bound().cloned(),
            end: range.end_bound().cloned(),
            order,
            path: Vec::new(),
            leaf: None,
            key: Vec::new(),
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
        let first = match order {
            Order::Ascending => range.start_bound(),
            Order::Descending => range.end_bound(),
        };
        let mut level = None;
        loop {
            match open_node(store, changes, id, level).await? {
                Opened::Internal(children) => {
                    let node = children.view();
                    let index = match (first, order) {
                        (Bound::Included(key) | Bound::Excluded(key), _) => node.search(key),
                        (Bound::Unbounded, Order::Ascending) => 0,
                        (Bound::Unbounded, Order::Descending) => node.len() - 1,
                    };
                    id = node.page(index);
                    level = Some(node.level() - 1);
                    let next = match order {
                        Order::Ascending => index + 1,
                        Order::Descending => index,
                    };
                    cursor.path.push((children, next));
                }
                Opened::Leaf(leaf) => {
                    cursor.leaf = Some(Position::new(leaf, &cursor.start, &cursor.end));
                    return Ok(cursor);
                }
            }
        }
    }

    /// Returns the next record, or `None` at the end of the range.
    pub async fn next(&mut self) -> Result<Option<Entry<'_, S>>> {
        // Most calls stay in the same leaf.
        if self.leaf.as_ref().is_none_or(|leaf| leaf.left() == 0) {
            self.find_leaf(0).await?;
        }
        let Some(leaf) = &mut self.leaf else {
            return Ok(None);
        };
        let index = leaf.advance(self.order, 1);
        let (key, mut value) = leaf.records.view().get(index);
        if let Some(changes) = self.changes {
            value = changes.value(value);
        }
        Ok(Some(Entry {
            store: self.store,
            key: key.in_one_of_node(&mut self.key),
            value,
        }))
    }

    /// Returns the next record and its value, if that needs no waiting. Otherwise returns
    /// `None`, and `next` has to be used for one record.
    ///
    /// This is much faster for reading many records.
    ///
    /// Without `with_key`, the key that it returns is empty. A page that stores what its
    /// keys start with once has no key in one piece, and making one for a caller that does
    /// not look at it costs about a tenth of the time of a scan.
    #[inline]
    pub(crate) fn next_loaded(&mut self, with_key: bool) -> Option<(&[u8], &[u8])> {
        let leaf = self.leaf.as_mut().filter(|leaf| leaf.left() > 0)?;
        let index = match self.order {
            Order::Ascending => leaf.start,
            Order::Descending => leaf.end - 1,
        };
        let (key, ValueRef::Inline(value)) = leaf.records.view().get(index) else {
            return None;
        };
        match self.order {
            Order::Ascending => leaf.start += 1,
            Order::Descending => leaf.end -= 1,
        }
        let key = match with_key {
            true => key.in_one_of_node(&mut self.key),
            false => &[],
        };
        Some((key, value))
    }

    /// Skips up to `count` records. Returns how many, which is less only at the end of
    /// the range. This is fast, as most pages with only skipped records are not read.
    pub async fn skip(&mut self, count: usize) -> Result<usize> {
        let mut skipped = 0;
        while skipped < count {
            if self.leaf.as_ref().is_none_or(|leaf| leaf.left() == 0) {
                skipped += self.find_leaf(count - skipped).await?;
            }
            let Some(leaf) = &mut self.leaf else {
                break;
            };
            let step = leaf.left().min(count - skipped);
            if step == 0 {
                break; // Whole pages were enough.
            }
            leaf.advance(self.order, step);
            skipped += step;
        }
        Ok(skipped)
    }

    /// Moves to the next leaf if the current one has no records left. After the
    /// last leaf in the range, `self.leaf` is `None`.
    ///
    /// On the way, skips up to `skip` records where this needs no reading, and returns
    /// how many.
    async fn find_leaf(&mut self, skip: usize) -> Result<usize> {
        if let Some(scan) = &self.scan {
            scan.tracker.check_time()?;
        }
        // The next leaf can be one that the transaction has changed, which is not loaded.
        interrupt::check()?;
        let mut skipped = 0;
        loop {
            if let Some(leaf) = &self.leaf {
                if leaf.left() > 0 {
                    return Ok(skipped);
                }
                self.leaf = None;
            }

            let Some((node, index)) = self.path.last_mut() else {
                return Ok(skipped);
            };
            let children = node.view();
            let (next, is_outside) = match self.order {
                Order::Ascending if *index == children.len() => {
                    self.path.pop();
                    continue;
                }
                Order::Ascending => (*index, is_past(&self.end, children.get(*index).0)),
                Order::Descending if *index == 0 => {
                    self.path.pop();
                    continue;
                }
                Order::Descending => {
                    // All keys in the next child are smaller than the first in this one.
                    let is_outside =
                        *index < children.len() && is_before(&self.start, children.get(*index).0);
                    (*index - 1, is_outside)
                }
            };
            if is_outside {
                // Nothing from here on can be in the range.
                self.path.clear();
                return Ok(skipped);
            }
            let page = children.page(next);
            let is_changed = self
                .changes
                .is_some_and(|changes| changes.node(page).is_some());
            if skip > skipped
                && !is_changed
                && has_whole_child(&self.start, &self.end, self.order, children, next)
            {
                let count = children.get(next).1.summary.count;
                if count <= (skip - skipped) as u64 {
                    skipped += count as usize;
                    match self.order {
                        Order::Ascending => *index += 1,
                        Order::Descending => *index -= 1,
                    }
                    continue;
                }
            }
            let level = Some(children.level() - 1);
            let opened = open_node(self.store, self.changes, page, level).await?;
            // Only move on once the page is loaded, so an error skips nothing. The leaf
            // is inside the range on the side from which the cursor comes.
            let everything = Bound::Unbounded;
            let (first, start, end) = match self.order {
                Order::Ascending => {
                    *index += 1;
                    (0, &everything, &self.end)
                }
                Order::Descending => {
                    *index -= 1;
                    (usize::MAX, &self.start, &everything)
                }
            };
            match opened {
                Opened::Internal(children) => {
                    let first = first.min(children.view().len());
                    self.path.push((children, first));
                }
                Opened::Leaf(leaf) => {
                    self.key.clear(); // It has the prefix of the last leaf.
                    self.leaf = Some(Position::new(leaf, start, end));
                }
            }
        }
    }
}

impl<S> Drop for Cursor<'_, S> {
    fn drop(&mut self) {
        let Some(scan) = self.scan.take() else {
            return;
        };
        let (mut start, mut end) = (scan.start, scan.end);
        // If the cursor stopped early, what comes after it was not read.
        if let Some(leaf) = &self.leaf {
            let records = leaf.records.view();
            match self.order {
                Order::Ascending if leaf.start > 0 => {
                    end = Some(next_key(&records.get(leaf.start - 1).0.to_vec()));
                }
                Order::Descending if leaf.end < records.len() => {
                    start = records.get(leaf.end).0.to_vec();
                }
                _ => {}
            }
        }
        scan.tracker.scanned(start, end);
    }
}

/// Returns whether all keys under the child at `index` are in the range, as far as the
/// node can tell. The range must not end before this child.
fn has_whole_child(
    start: &Bound<Vec<u8>>,
    end: &Bound<Vec<u8>>,
    order: Order,
    node: InternalRef<'_>,
    index: usize,
) -> bool {
    match (order, start, end) {
        (Order::Ascending, _, Bound::Unbounded) => true,
        // The keys are smaller than the first one of the next child.
        (Order::Ascending, _, Bound::Included(end) | Bound::Excluded(end)) => {
            index + 1 < node.len() && node.get(index + 1).0.compare(end).is_le()
        }
        (Order::Descending, Bound::Unbounded, _) => true,
        // The first child of a node can have smaller keys than the node says.
        (Order::Descending, Bound::Included(start), _) => {
            index > 0 && node.get(index).0.compare(start).is_ge()
        }
        (Order::Descending, Bound::Excluded(start), _) => {
            index > 0 && node.get(index).0.compare(start).is_gt()
        }
    }
}

/// Returns whether all keys smaller than `key` come before the start of the range.
fn is_before(start: &Bound<Vec<u8>>, key: Key<'_>) -> bool {
    match start {
        Bound::Included(start) | Bound::Excluded(start) => key.compare(start).is_le(),
        Bound::Unbounded => false,
    }
}

/// Returns whether `key` comes after the end of the range.
fn is_past(end: &Bound<Vec<u8>>, key: Key<'_>) -> bool {
    match end {
        Bound::Included(end) => key.compare(end).is_gt(),
        Bound::Excluded(end) => key.compare(end).is_ge(),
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

    /// Keys 0..10,000 with 100-byte values: 35 per leaf, in a 3-level tree. The keys of a
    /// leaf share too little next to its values for a prefix.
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
                let mut backwards = expected(&model);
                backwards.reverse();
                let cursor = run(txn.scan_back(range.clone())).unwrap();
                assert!(run(read_to_end(cursor)).unwrap() == backwards);

                // Skip some, after reading a few.
                let few = random.below(3);
                let count = [random.below(400), random.below(3_000), usize::MAX][random.below(3)];
                for (mut records, is_back) in [(expected(&model), false), (backwards, true)] {
                    let mut cursor = match is_back {
                        false => run(txn.scan(range.clone())).unwrap(),
                        true => run(txn.scan_back(range.clone())).unwrap(),
                    };
                    for record in records.drain(..few.min(records.len())) {
                        assert!(run(cursor.next()).unwrap().unwrap().key() == record.0);
                    }
                    let skipped = count.min(records.len());
                    assert_eq!(run(cursor.skip(count)).unwrap(), skipped);
                    assert!(run(read_to_end(cursor)).unwrap() == records[skipped..]);
                }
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

        let mut cursor = run(snapshot.scan_back(..)).unwrap();
        for i in 0..10 {
            assert_eq!(run(cursor.next()).unwrap().unwrap().key(), key(9_999 - i));
        }
        assert_eq!(store.take_reads(), 3);
        // Stops at the start of the range, also if that is where a leaf starts.
        for (from, expected) in [(36, 3), (35, 3), (34, 4)] {
            let mut cursor = run(snapshot.scan_back(key(from)..key(40))).unwrap();
            assert_eq!(run(cursor.skip(100)).unwrap() as u64, 40 - from);
            assert_eq!(store.take_reads(), expected, "{from}");
        }

        // Skipping many reads only the pages at both ends.
        for (range, expected) in [(key(0)..key(9_990), 7), (key(50)..key(9_000), 7)] {
            let count = u64::from_be_bytes(range.end[..].try_into().unwrap())
                - u64::from_be_bytes(range.start[..].try_into().unwrap());
            for is_back in [false, true] {
                let mut cursor = match is_back {
                    false => run(snapshot.scan(range.clone())).unwrap(),
                    true => run(snapshot.scan_back(range.clone())).unwrap(),
                };
                assert_eq!(run(cursor.skip(usize::MAX)).unwrap() as u64, count);
                let reads = store.take_reads();
                assert!(reads <= expected, "{range:?} {is_back} {reads}");
            }
        }
        let mut cursor = run(snapshot.scan(..)).unwrap();
        assert_eq!(run(cursor.skip(7_777)).unwrap(), 7_777);
        assert_eq!(run(cursor.next()).unwrap().unwrap().key(), key(7_777));
        assert!(store.take_reads() <= 5);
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
