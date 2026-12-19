use std::ops::RangeBounds;

use super::{
    Cursor,
    cursor::NodeRef,
    find, into_bytes, load,
    node::{
        CAPACITY, Child, InternalBuilder, LeafBuilder, MAX_KEY_SIZE, Node, OVERFLOW_CAPACITY,
        Overflow, Summary, Value, ValueRef, internal_record_size, leaf_record_size, needs_overflow,
        overflow_pages,
    },
};
use crate::store::{Commit, Error, Page, PageId, PageStore, PinnedRoot, Result, Root};

/// A node smaller than this is merged with a neighbor if both fit in one page.
const MERGE_BELOW: usize = CAPACITY / 4;

/// Collects changes to a branch in memory. Nothing is visible to anyone else
/// until `commit`, and dropping the transaction discards the changes.
pub struct WriteTxn<'a, S> {
    store: &'a S,
    branch: String,
    /// Also keeps GC from freeing the pages this transaction builds on.
    base: PinnedRoot,
    /// Root of the changed tree, or `None` while nothing has changed.
    changed: Option<MemNode>,
    /// Something was deleted, so `commit` has to look for nodes to merge.
    deleted: bool,
}

/// A node changed by this transaction. It may be larger than a page only
/// during `insert`, which splits it before returning. It may be nearly or
/// completely empty until `commit` merges it.
pub(super) enum MemNode {
    Leaf(Vec<(Vec<u8>, Value)>),
    Internal {
        level: u8,
        children: Vec<(Vec<u8>, Link)>,
    },
}

pub(super) enum Link {
    Stored(Child),
    Changed(MemNode),
}

/// The new right half of a node that was split.
struct Split {
    separator: Vec<u8>,
    right: MemNode,
    /// The split was caused by adding a key at the very end of the tree.
    appended: bool,
}

impl<'a, S: PageStore> WriteTxn<'a, S> {
    /// Starts from the latest version of `branch`.
    pub async fn begin(store: &'a S, branch: &str) -> Result<Self> {
        Ok(Self {
            store,
            branch: branch.to_owned(),
            base: store.root(branch).await?,
            changed: None,
            deleted: false,
        })
    }

    /// Returns the value of `key`, including changes made by this transaction.
    pub async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.find(key).await? {
            Some(value) => Ok(Some(into_bytes(self.store, value).await?)),
            None => Ok(None),
        }
    }

    /// Returns whether `key` exists. Unlike `get`, this never reads its value.
    pub async fn contains(&self, key: &[u8]) -> Result<bool> {
        Ok(self.find(key).await?.is_some())
    }

    /// Starts reading the records whose keys are in `range`, in key order,
    /// including changes made by this transaction. The transaction cannot be
    /// changed until the cursor is dropped.
    pub async fn scan(&self, range: impl RangeBounds<Vec<u8>>) -> Result<Cursor<'_, S>> {
        let node = match &self.changed {
            Some(root) => Some(NodeRef::Changed(root)),
            None => self.base.page.map(NodeRef::Stored),
        };
        Cursor::open(self.store, self.base.clone(), node, range).await
    }

    /// Like `get`, but does not read overflow pages.
    async fn find(&self, key: &[u8]) -> Result<Option<Value>> {
        let Some(mut node) = self.changed.as_ref() else {
            return match self.base.page {
                Some(id) => find(self.store, id, None, key).await,
                None => Ok(None),
            };
        };
        loop {
            match node {
                MemNode::Leaf(records) => {
                    let found = search(records, key).ok();
                    return Ok(found.map(|index| records[index].1.clone()));
                }
                MemNode::Internal { level, children } => {
                    match &children[child_index(children, key)].1 {
                        Link::Changed(child) => node = child,
                        Link::Stored(child) => {
                            return find(self.store, child.page, Some(*level - 1), key).await;
                        }
                    }
                }
            }
        }
    }

    /// Inserts `key`, or replaces its value if it already exists.
    pub async fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if key.len() > MAX_KEY_SIZE {
            return Err(Error::KeyTooLarge(key.len()));
        }

        // First load every node on the path, which can fail. Then insert,
        // which cannot, so an error never leaves a half-finished change.
        let root = self.load_path(key).await?;
        if let Some(split) = root.insert(key, value, true) {
            let level = root.level() + 1;
            let left = std::mem::replace(root, MemNode::Leaf(Vec::new()));
            *root = MemNode::Internal {
                level,
                children: vec![
                    (Vec::new(), Link::Changed(left)),
                    (split.separator, Link::Changed(split.right)),
                ],
            };
        }
        Ok(())
    }

    /// Removes `key`. Returns false, changing nothing, if it does not exist.
    pub async fn delete(&mut self, key: &[u8]) -> Result<bool> {
        // Look first, because `load_path` marks the whole path as changed.
        if !self.contains(key).await? {
            return Ok(false);
        }
        self.load_path(key).await?.remove(key);
        self.deleted = true;
        Ok(true)
    }

    /// Writes the changes and moves the branch to them in one atomic step.
    ///
    /// Fails with [`Error::Conflict`] if someone else committed to the branch
    /// since `begin`. The whole transaction must then be run again. If the branch
    /// was deleted, this fails with [`Error::BranchNotFound`].
    pub async fn commit(self) -> Result<Root> {
        let Some(mut root) = self.changed else {
            return Ok(*self.base);
        };
        if self.deleted {
            merge_small_nodes(self.store, &mut root).await?;
        }

        let mut pages = Vec::new();
        let root = match shrink(root) {
            None => None,
            Some(Link::Stored(child)) => Some(child.page),
            Some(Link::Changed(node)) => {
                let mut runs = Vec::new();
                node.page_runs(&mut runs);
                let mut writer = PageWriter {
                    ids: self.store.allocate(&runs).await?.into_iter(),
                    pages,
                };
                let child = writer.write(&node);
                pages = writer.pages;
                Some(child.page)
            }
        };
        let commit = Commit {
            base: *self.base,
            root,
            pages,
        };
        self.store.commit(&self.branch, commit).await
    }

    /// Brings every node from the root to the leaf for `key` into memory, and
    /// returns the root.
    async fn load_path(&mut self, key: &[u8]) -> Result<&mut MemNode> {
        if self.changed.is_none() {
            self.changed = Some(match self.base.page {
                Some(id) => load(self.store, id, None).await?.into(),
                None => MemNode::Leaf(Vec::new()),
            });
        }
        let root = self.changed.as_mut().expect("root was just loaded");

        let mut node = &mut *root;
        while let MemNode::Internal { level, children } = node {
            let index = child_index(children, key);
            let link = &mut children[index].1;
            if let Link::Stored(child) = link {
                let loaded = load(self.store, child.page, Some(*level - 1)).await?;
                *link = Link::Changed(loaded.into());
            }
            node = link.changed_mut();
        }
        Ok(root)
    }
}

impl From<Node> for MemNode {
    fn from(node: Node) -> Self {
        match node {
            Node::Leaf(leaf) => MemNode::Leaf(
                (0..leaf.len())
                    .map(|i| leaf.get(i))
                    .map(|(key, value)| (key.to_vec(), value.into()))
                    .collect(),
            ),
            Node::Internal(node) => MemNode::Internal {
                level: node.level(),
                children: (0..node.len())
                    .map(|i| node.get(i))
                    .map(|(key, child)| (key.to_vec(), Link::Stored(child)))
                    .collect(),
            },
        }
    }
}

impl Link {
    fn changed_mut(&mut self) -> &mut MemNode {
        match self {
            Link::Changed(node) => node,
            Link::Stored(_) => unreachable!("load_path loads the whole path"),
        }
    }
}

impl MemNode {
    fn level(&self) -> u8 {
        match self {
            MemNode::Leaf(_) => 0,
            MemNode::Internal { level, .. } => *level,
        }
    }

    /// Inserts into the subtree, whose path for `key` must be loaded. Returns
    /// the right half if this node had to split. `last` says whether this is
    /// the last node on its level.
    fn insert(&mut self, key: &[u8], value: &[u8], last: bool) -> Option<Split> {
        match self {
            MemNode::Leaf(records) => {
                let mut appended = false;
                match search(records, key) {
                    Ok(index) => records[index].1 = Value::Bytes(value.to_vec()),
                    Err(index) => {
                        appended = last && index == records.len();
                        records.insert(index, (key.to_vec(), Value::Bytes(value.to_vec())));
                    }
                }
                let at = split_index(records, appended, |(k, v)| leaf_record_size(k, v))?;
                let right = records.split_off(at);
                Some(Split {
                    separator: separator(&records[at - 1].0, &right[0].0),
                    right: MemNode::Leaf(right),
                    appended,
                })
            }
            MemNode::Internal { level, children } => {
                let index = child_index(children, key);
                let last = last && index == children.len() - 1;
                let split = children[index].1.changed_mut().insert(key, value, last)?;
                let appended = split.appended;
                children.insert(index + 1, (split.separator, Link::Changed(split.right)));

                let at = split_index(children, appended, |(k, _)| internal_record_size(k))?;
                let mut right = children.split_off(at);
                // The first key moves up to the parent, leaving an empty one.
                let separator = std::mem::take(&mut right[0].0);
                Some(Split {
                    separator,
                    right: MemNode::Internal {
                        level: *level,
                        children: right,
                    },
                    appended,
                })
            }
        }
    }

    /// Removes an existing key, whose path must be loaded.
    fn remove(&mut self, key: &[u8]) {
        match self {
            MemNode::Leaf(records) => {
                let index = search(records, key).expect("key exists");
                records.remove(index);
            }
            MemNode::Internal { children, .. } => {
                let index = child_index(children, key);
                children[index].1.changed_mut().remove(key);
            }
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            MemNode::Leaf(records) => records.is_empty(),
            MemNode::Internal { children, .. } => children.is_empty(),
        }
    }

    /// Space the records take in a page.
    fn size(&self) -> usize {
        match self {
            MemNode::Leaf(records) => records.iter().map(|(k, v)| leaf_record_size(k, v)).sum(),
            MemNode::Internal { children, .. } => {
                children.iter().map(|(k, _)| internal_record_size(k)).sum()
            }
        }
    }

    /// Moves everything from `right`, the next node on the same level, to the
    /// end of this one. `separator` is the key of `right` in their parent.
    fn append(&mut self, separator: Vec<u8>, right: MemNode) {
        match (self, right) {
            (MemNode::Leaf(left), MemNode::Leaf(right)) => left.extend(right),
            (
                MemNode::Internal { children: left, .. },
                MemNode::Internal {
                    children: mut right,
                    ..
                },
            ) => {
                // This key is empty only in the first child of a node.
                right[0].0 = separator;
                left.extend(right);
            }
            _ => unreachable!("neighbors are on the same level"),
        }
    }

    /// Collects the runs of page IDs that writing this subtree takes, in the
    /// order `PageWriter` uses them.
    fn page_runs(&self, runs: &mut Vec<u64>) {
        match self {
            MemNode::Leaf(records) => {
                for (key, value) in records {
                    if let Value::Bytes(bytes) = value
                        && needs_overflow(key, bytes)
                    {
                        runs.push(bytes.len().div_ceil(OVERFLOW_CAPACITY) as u64);
                    }
                }
            }
            MemNode::Internal { children, .. } => {
                for (_, link) in children {
                    if let Link::Changed(node) = link {
                        node.page_runs(runs);
                    }
                }
            }
        }
        runs.push(1);
    }
}

/// Removes empty nodes below `node`, and merges small changed ones with a
/// neighbor where both fit in one page. `node` itself may end up small or empty.
async fn merge_small_nodes<S: PageStore>(store: &S, node: &mut MemNode) -> Result<()> {
    let MemNode::Internal { level, children } = node else {
        return Ok(());
    };
    for (_, link) in children.iter_mut() {
        if let Link::Changed(child) = link {
            Box::pin(merge_small_nodes(store, child)).await?;
        }
    }

    children.retain(|(_, link)| !matches!(link, Link::Changed(child) if child.is_empty()));
    if let Some((key, _)) = children.first_mut() {
        key.clear(); // The first child now also covers any removed before it.
    }

    let child_level = *level - 1;
    let mut index = 0;
    while index < children.len() {
        let small =
            matches!(&children[index].1, Link::Changed(child) if child.size() < MERGE_BELOW);
        if small && index > 0 && try_merge(store, child_level, children, index - 1).await? {
            index -= 1; // The merged node may still be small, so look again.
        } else if !small
            || index + 1 == children.len()
            || !try_merge(store, child_level, children, index).await?
        {
            index += 1;
        }
    }
    Ok(())
}

/// Merges the children at `left` and `left + 1`, at least one of which is
/// changed. Returns false, changing nothing, if they do not fit in one page.
async fn try_merge<S: PageStore>(
    store: &S,
    level: u8,
    children: &mut Vec<(Vec<u8>, Link)>,
    left: usize,
) -> Result<bool> {
    let mut size = 0;
    let mut loaded = None;
    for (index, (_, link)) in children.iter().enumerate().skip(left).take(2) {
        size += match link {
            Link::Changed(node) => node.size(),
            Link::Stored(child) => {
                let node = MemNode::from(load(store, child.page, Some(level)).await?);
                let size = node.size();
                loaded = Some((index, node));
                size
            }
        };
    }
    if level > 0 {
        // The separator moves down into the merged node.
        size += children[left + 1].0.len();
    }
    if size > CAPACITY {
        return Ok(false);
    }

    if let Some((index, node)) = loaded {
        children[index].1 = Link::Changed(node);
    }
    let (separator, right) = children.remove(left + 1);
    let Link::Changed(right) = right else {
        unreachable!("both nodes are loaded");
    };
    children[left].1.changed_mut().append(separator, right);
    Ok(true)
}

/// Removes levels at the top that have only one child. Returns `None` if the
/// tree is empty.
fn shrink(mut root: MemNode) -> Option<Link> {
    if root.is_empty() {
        return None;
    }
    while let MemNode::Internal { children, .. } = &mut root
        && children.len() == 1
    {
        match children.remove(0).1 {
            Link::Changed(child) => root = child,
            stored => return Some(stored),
        }
    }
    Some(Link::Changed(root))
}

/// Turns changed nodes into pages, children before parents.
struct PageWriter {
    /// The first ID of each run from `MemNode::page_runs`.
    ids: std::vec::IntoIter<PageId>,
    pages: Vec<(PageId, Page)>,
}

impl PageWriter {
    fn write(&mut self, node: &MemNode) -> Child {
        let (id, page, summary) = match node {
            MemNode::Leaf(records) => {
                let mut builder = LeafBuilder::new();
                let mut no_overflow = true;
                for (key, value) in records {
                    let value = match value {
                        Value::Bytes(bytes) if needs_overflow(key, bytes) => {
                            ValueRef::Overflow(self.write_overflow(bytes))
                        }
                        Value::Bytes(bytes) => ValueRef::Inline(bytes),
                        Value::Overflow(overflow) => ValueRef::Overflow(*overflow),
                    };
                    no_overflow &= matches!(value, ValueRef::Inline(_));
                    assert!(builder.push(key, value), "leaf must fit in a page");
                }
                let summary = Summary {
                    count: records.len() as u64,
                    no_overflow,
                };
                let id = self.next_id();
                (id, builder.finish(id), summary)
            }
            MemNode::Internal { level, children } => {
                let mut builder = InternalBuilder::new(*level);
                let mut summary = Summary {
                    count: 0,
                    no_overflow: true,
                };
                for (key, link) in children {
                    let child = match link {
                        Link::Stored(child) => *child,
                        Link::Changed(node) => self.write(node),
                    };
                    summary.count += child.summary.count;
                    summary.no_overflow &= child.summary.no_overflow;
                    assert!(builder.push(key, child), "node must fit in a page");
                }
                let id = self.next_id();
                (id, builder.finish(id), summary)
            }
        };
        self.pages.push((id, page));
        Child { page: id, summary }
    }

    fn write_overflow(&mut self, value: &[u8]) -> Overflow {
        let overflow = Overflow {
            first: self.next_id(),
            length: value.len() as u64,
        };
        self.pages.extend(overflow_pages(overflow.first, value));
        overflow
    }

    fn next_id(&mut self) -> PageId {
        self.ids.next().expect("page_runs counted every page")
    }
}

/// Returns `Ok` with the index of `key`, or `Err` with the index where it would
/// be inserted.
pub(super) fn search(
    records: &[(Vec<u8>, Value)],
    key: &[u8],
) -> std::result::Result<usize, usize> {
    records.binary_search_by(|(k, _)| k.as_slice().cmp(key))
}

/// Returns the index of the only child that can contain `key`.
pub(super) fn child_index(children: &[(Vec<u8>, Link)], key: &[u8]) -> usize {
    // The first key is empty, so at least one key is always <= `key`.
    children.partition_point(|(k, _)| k.as_slice() <= key) - 1
}

/// Returns where to split `records`, or `None` if they fit in a page.
///
/// After an append, only the new record moves, which leaves a full page behind.
/// Otherwise the split is at the middle, measured in bytes.
fn split_index<T>(records: &[T], appended: bool, size: impl Fn(&T) -> usize) -> Option<usize> {
    let total: usize = records.iter().map(&size).sum();
    if total <= CAPACITY {
        return None;
    }
    if appended {
        return Some(records.len() - 1);
    }
    // The records fitted before one was added or replaced, and one takes at
    // most about a quarter of a page. So both sides fit and neither is empty.
    let mut left = 0;
    records
        .iter()
        .position(|record| {
            left += size(record);
            left >= total / 2
        })
        .map(|index| index + 1)
}

/// Returns the shortest key that is greater than `left` and at most `right`.
fn separator(left: &[u8], right: &[u8]) -> Vec<u8> {
    let common = left.iter().zip(right).take_while(|(l, r)| l == r).count();
    right[..common + 1].to_vec()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        btree::{Snapshot, load_value, node::MAX_INLINE_SIZE},
        store::{MAIN_BRANCH, MemoryStore, Version},
        test_util::{Random, run},
    };

    type Model = BTreeMap<Vec<u8>, Vec<u8>>;

    fn begin(store: &MemoryStore) -> WriteTxn<'_, MemoryStore> {
        run(WriteTxn::begin(store, MAIN_BRANCH)).unwrap()
    }

    fn get(store: &MemoryStore, key: &[u8]) -> Option<Vec<u8>> {
        let snapshot = run(Snapshot::open(store, MAIN_BRANCH)).unwrap();
        run(snapshot.get(key)).unwrap()
    }

    /// What `check` found in a tree.
    #[derive(Default)]
    struct Tree {
        records: Model,
        leaves: usize,
        height: u8,
    }

    /// Reads the whole tree, checking every rule it must follow.
    fn check(store: &MemoryStore, root: Root) -> Tree {
        let mut tree = Tree::default();
        if let Some(id) = root.page {
            tree.height = run(load(store, id, None)).unwrap().level() + 1;
            check_node(store, id, None, &[], None, &mut tree);
        }
        tree
    }

    /// Checks that every key is in `low..high`, and returns the real summary.
    fn check_node(
        store: &MemoryStore,
        id: PageId,
        level: Option<u8>,
        low: &[u8],
        high: Option<&[u8]>,
        tree: &mut Tree,
    ) -> Summary {
        let mut summary = Summary {
            count: 0,
            no_overflow: true,
        };
        match run(load(store, id, level)).unwrap() {
            Node::Leaf(leaf) => {
                assert!(leaf.len() > 0, "empty leaves must not be stored");
                for i in 0..leaf.len() {
                    let (key, value) = leaf.get(i);
                    assert!(key >= low && high.is_none_or(|high| key < high));
                    if let Some((previous, _)) = tree.records.last_key_value() {
                        assert!(previous.as_slice() < key, "keys out of order");
                    }
                    summary.no_overflow &= matches!(value, ValueRef::Inline(_));
                    let value = run(load_value(store, value)).unwrap();
                    tree.records.insert(key.to_vec(), value);
                }
                tree.leaves += 1;
                summary.count = leaf.len() as u64;
            }
            Node::Internal(node) => {
                assert!(node.get(0).0.is_empty());
                for i in 0..node.len() {
                    let (key, child) = node.get(i);
                    let low = if i == 0 { low } else { key };
                    let high = if i + 1 < node.len() {
                        Some(node.get(i + 1).0)
                    } else {
                        high
                    };
                    assert!(high.is_none_or(|high| low < high));
                    let level = Some(node.level() - 1);
                    let actual = check_node(store, child.page, level, low, high, tree);
                    assert_eq!(child.summary, actual);
                    summary.count += actual.count;
                    summary.no_overflow &= actual.no_overflow;
                }
            }
        }
        summary
    }

    #[test]
    fn random_writes_match_btreemap() {
        // Small records give wide nodes, and large ones give deep trees. Values
        // in the last two cases are a mix of inline and overflow.
        for (seed, max_key, max_value) in [
            (1, 8, 8),
            (2, 12, 200),
            (3, 500, 524),
            (4, MAX_KEY_SIZE, 0),
            (5, MAX_KEY_SIZE, 1_000),
            (6, 12, 9_000),
        ] {
            let store = MemoryStore::new();
            let mut random = Random(seed);
            let mut model = Model::new();
            let mut versions = vec![];
            for round in 0..40 {
                // Mostly puts at first, then mostly deletes.
                let delete_percent = if round < 20 { 20 } else { 80 };
                let mut txn = begin(&store);
                for _ in 0..random.below(200) {
                    if random.below(100) < delete_percent && !model.is_empty() {
                        let index = random.below(model.len());
                        let key = model.keys().nth(index).unwrap().clone();
                        assert!(run(txn.delete(&key)).unwrap());
                        assert_eq!(run(txn.get(&key)).unwrap(), None);
                        model.remove(&key);
                    } else {
                        let (key, value) = (random.bytes(max_key), random.bytes(max_value));
                        run(txn.put(&key, &value)).unwrap();
                        assert_eq!(run(txn.get(&key)).unwrap().as_ref(), Some(&value));
                        model.insert(key, value);
                    }
                    let key = random.bytes(max_key);
                    assert_eq!(run(txn.get(&key)).unwrap().as_ref(), model.get(&key));
                }
                versions.push((run(txn.commit()).unwrap(), model.clone()));
            }
            // Check at the end, so this also proves old versions never change.
            let mut height = 0;
            for (root, model) in &versions {
                let tree = check(&store, *root);
                assert_eq!(tree.records, *model);
                height = height.max(tree.height);
            }
            assert!(height >= 2);
            for (key, value) in &model {
                assert_eq!(get(&store, key).as_ref(), Some(value));
            }

            let mut txn = begin(&store);
            for key in model.keys() {
                assert!(run(txn.delete(key)).unwrap());
            }
            assert_eq!(run(txn.commit()).unwrap().page, None);
        }
    }

    #[test]
    fn scattered_deletes_free_space() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        for i in 0..50_000u64 {
            run(txn.put(&i.to_be_bytes(), &[7; 100])).unwrap();
        }
        run(txn.commit()).unwrap();

        // Keep every tenth record, spread over all leaves.
        let mut txn = begin(&store);
        for i in (0..50_000u64).filter(|i| i % 10 != 0) {
            assert!(run(txn.delete(&i.to_be_bytes())).unwrap());
        }
        let tree = check(&store, run(txn.commit()).unwrap());
        assert_eq!(tree.records.len(), 5_000);
        // Full leaves would need 143. Without merging there would be 1429.
        assert!(tree.leaves < 200, "{} leaves", tree.leaves);
        assert_eq!(tree.height, 3);

        // Keep only the first ten, which fit in one leaf.
        let mut txn = begin(&store);
        for i in (100..50_000u64).step_by(10) {
            assert!(run(txn.delete(&i.to_be_bytes())).unwrap());
        }
        let tree = check(&store, run(txn.commit()).unwrap());
        assert_eq!((tree.records.len(), tree.height), (10, 1));
    }

    #[test]
    fn deleting_a_missing_key_changes_nothing() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        run(txn.put(b"a", b"1")).unwrap();
        let root = run(txn.commit()).unwrap();

        let mut txn = begin(&store);
        assert!(!run(txn.delete(b"b")).unwrap());
        assert_eq!(run(txn.commit()).unwrap(), root);
    }

    /// Multi-threaded async runtimes can only run futures that are `Send`.
    #[test]
    fn futures_are_send() {
        fn assert_send(_: impl Send) {}
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        assert_send(txn.get(b"a"));
        assert_send(txn.put(b"a", b"1"));
        assert_send(txn.delete(b"a"));
        assert_send(txn.commit());
    }

    #[test]
    fn sequential_puts_fill_leaves() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        for i in 0..50_000u64 {
            run(txn.put(&i.to_be_bytes(), &[7; 100])).unwrap();
        }
        let tree = check(&store, run(txn.commit()).unwrap());
        assert_eq!(tree.records.len(), 50_000);
        // A record takes 2 + 5 + 8 + 100 = 115 bytes, so 35 fit in a leaf.
        assert_eq!(tree.leaves, 50_000usize.div_ceil(35));
        assert_eq!(tree.height, 3);
    }

    #[test]
    fn small_commit_writes_only_one_path() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        for i in 0..50_000u64 {
            run(txn.put(&i.to_be_bytes(), &[7; 100])).unwrap();
        }
        run(txn.commit()).unwrap();

        let before = store.page_count();
        let mut txn = begin(&store);
        run(txn.put(&123u64.to_be_bytes(), &[8; 100])).unwrap();
        run(txn.commit()).unwrap();
        assert_eq!(store.page_count() - before, 3);

        let mut txn = begin(&store);
        run(txn.delete(&123u64.to_be_bytes())).unwrap();
        run(txn.commit()).unwrap();
        assert_eq!(store.page_count() - before, 6);
    }

    #[test]
    fn changes_are_invisible_until_commit() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        run(txn.put(b"a", b"1")).unwrap();
        assert_eq!(get(&store, b"a"), None);
        drop(txn);
        assert_eq!(get(&store, b"a"), None);
    }

    #[test]
    fn second_writer_gets_a_conflict() {
        let store = MemoryStore::new();
        let (mut first, mut second) = (begin(&store), begin(&store));
        run(first.put(b"a", b"1")).unwrap();
        run(second.put(b"a", b"2")).unwrap();
        run(first.commit()).unwrap();
        assert!(matches!(run(second.commit()), Err(Error::Conflict { .. })));
        assert_eq!(get(&store, b"a").as_deref(), Some(&b"1"[..]));
    }

    #[test]
    fn transaction_cannot_commit_to_a_recreated_branch() {
        let store = MemoryStore::new();
        let put = |branch: &str, value: &[u8]| {
            let mut txn = run(WriteTxn::begin(&store, branch)).unwrap();
            run(txn.put(b"a", value)).unwrap();
            run(txn.commit()).unwrap()
        };
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
        let old = put("dev", b"old");
        let mut txn = run(WriteTxn::begin(&store, "dev")).unwrap();
        run(txn.put(b"b", b"1")).unwrap();

        // The new branch has the same name and version as the old one.
        run(store.delete_branch("dev")).unwrap();
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
        let new = put("dev", b"new");
        assert_eq!(old.version, new.version);

        assert!(matches!(run(txn.commit()), Err(Error::Conflict { .. })));
        assert_eq!(*run(store.root("dev")).unwrap(), new);
    }

    #[test]
    fn empty_transaction_does_not_create_a_version() {
        let store = MemoryStore::new();
        assert_eq!(run(begin(&store).commit()).unwrap().version, Version(0));
    }

    #[test]
    fn too_large_key_is_rejected() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        run(txn.put(&[0; MAX_KEY_SIZE], &[1; 5_000])).unwrap();
        assert!(matches!(
            run(txn.put(&[0; MAX_KEY_SIZE + 1], b"")),
            Err(Error::KeyTooLarge(_))
        ));
    }

    #[test]
    fn values_of_every_size_round_trip() {
        // Sizes around each limit, and one that needs more than one batch. Each
        // comes with the number of overflow pages it should take.
        for (size, pages) in [
            (0, 0),
            (MAX_INLINE_SIZE - 1, 0),
            (MAX_INLINE_SIZE, 1),
            (OVERFLOW_CAPACITY, 1),
            (OVERFLOW_CAPACITY + 1, 2),
            (5_000_000, 1_225),
        ] {
            let store = MemoryStore::new();
            let value: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let mut txn = begin(&store);
            run(txn.put(b"k", &value)).unwrap();
            assert!(run(txn.get(b"k")).unwrap().as_ref() == Some(&value));
            run(txn.commit()).unwrap();

            assert!(get(&store, b"k") == Some(value), "size {size}");
            assert_eq!(store.page_count(), 1 + pages);
        }
    }

    #[test]
    fn changing_a_neighbor_does_not_rewrite_a_large_value() {
        let store = MemoryStore::new();
        let mut txn = begin(&store);
        run(txn.put(b"large", &[7; 1_000_000])).unwrap();
        run(txn.commit()).unwrap();

        let before = store.page_count();
        let mut txn = begin(&store);
        run(txn.put(b"small", b"1")).unwrap();
        run(txn.commit()).unwrap();
        assert_eq!(store.page_count() - before, 1);
        assert!(get(&store, b"large") == Some(vec![7; 1_000_000]));
    }

    #[test]
    fn separator_is_as_short_as_possible() {
        assert_eq!(separator(b"apple", b"banana"), b"b");
        assert_eq!(separator(b"user:1999", b"user:2000"), b"user:2");
        assert_eq!(separator(b"a", b"ab"), b"ab");
        assert_eq!(separator(b"", b"xyz"), b"x");
    }
}
