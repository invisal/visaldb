use std::{
    collections::HashMap,
    ops::{Bound, RangeBounds},
    time::{Instant, SystemTime},
    vec,
};

use super::{
    Cursor, Finder, KeyRange, Located, Order, count, find, load, load_value,
    node::{
        CAPACITY, Child, InternalRef, MAX_KEY_SIZE, NodeBuf, OFFSET_SIZE, Overflow, Summary,
        ValueRef, internal_record, leaf_record, needs_overflow, overflow_pages, record_key,
    },
    sample, size,
    track::{Keys, Tracked, Tracker},
};
use crate::{
    held::Holding,
    interrupt,
    numbers::Numbers,
    store::{Commit, Error, PAGE_SIZE, Page, PageId, PageStore, PinnedRoot, Result, Root, Written},
};

/// A node smaller than this is merged with a neighbor if both fit in one page.
const MERGE_BELOW: usize = CAPACITY / 4;

/// Collects changes to a branch in memory. Nothing is visible to anyone else
/// until `commit`, and dropping the transaction discards the changes.
pub struct WriteTxn<'a, S> {
    store: &'a S,
    branch: String,
    /// Also keeps GC from freeing the pages this transaction builds on.
    base: PinnedRoot,
    /// Top of the tree with the changes, which can be a changed node.
    root: Option<PageId>,
    changes: Changes,
    /// The internal nodes from the root to the leaf that `load_path` went to,
    /// each with the index of the child it took.
    path: Vec<(usize, usize)>,
    /// The leaf at the end of `path`, unless the tree has changed above it since.
    /// The next key is often in the same leaf, which then needs no search.
    last_leaf: Option<usize>,
    /// Something was deleted, so `commit` has to look for nodes to merge.
    deleted: bool,
    tracker: Option<Tracker>,
    /// Keys changed by `put_highest`.
    highest: Vec<Vec<u8>>,
    /// Row numbers that others have taken, if there can be others.
    shared_numbers: Option<&'a Numbers>,
    /// The highest row number that this transaction knows of, by table.
    own_numbers: HashMap<u32, i64>,
    /// The names of the time series that got rows, see `added_to_series`.
    series: Vec<String>,
    /// The messages of queues that this transaction took, if there can be others.
    holding: Option<Holding<'a>>,
    /// How many messages this transaction added to each queue, by the ID of the table.
    messages: Vec<(u32, usize)>,
    started: SystemTime,
}

/// What a transaction did to one key.
pub(crate) struct KeyChange {
    key: Vec<u8>,
    /// `None` if it was deleted.
    value: Option<Vec<u8>>,
    /// Changed by `put_highest`.
    is_highest: bool,
}

impl KeyChange {
    pub fn size(&self) -> usize {
        self.key.len() + self.value.as_ref().map_or(0, Vec::len)
    }
}

/// Everything a transaction has changed but not stored yet.
///
/// Changed nodes and large values have no page ID yet. Where a stored one would
/// have its ID, there is an index into these lists, marked with `CHANGED`.
#[derive(Clone, Default)]
pub(super) struct Changes {
    /// Also has nodes that are no longer part of the tree after a merge.
    nodes: Vec<NodeBuf>,
    /// Values that are too large for a leaf. Empty if no longer used.
    large_values: Vec<Vec<u8>>,
    /// The stored page that a node was made from, by its index in `nodes`.
    made_from: HashMap<usize, PageId>,
    /// The stored pages of large values that were replaced or deleted.
    old_values: Vec<PageId>,
}

const CHANGED: u64 = 1 << 63;

/// Returns the index in `Changes`, or `None` if this is the ID of a stored page.
fn changed_index(id: PageId) -> Option<usize> {
    (id.0 & CHANGED != 0).then_some((id.0 & !CHANGED) as usize)
}

impl Changes {
    /// Returns the node if it was changed, or `None` if it is stored.
    pub(super) fn node(&self, id: PageId) -> Option<&NodeBuf> {
        Some(&self.nodes[changed_index(id)?])
    }

    /// Returns a value in a changed leaf, where large ones may not be stored.
    pub(super) fn value<'v>(&'v self, value: ValueRef<'v>) -> ValueRef<'v> {
        match value {
            ValueRef::Overflow(overflow) => match changed_index(overflow.first) {
                Some(index) => ValueRef::Inline(&self.large_values[index]),
                None => value,
            },
            ValueRef::Inline(_) => value,
        }
    }

    fn add_node(&mut self, node: NodeBuf) -> PageId {
        self.nodes.push(node);
        PageId(CHANGED | (self.nodes.len() - 1) as u64)
    }

    /// Adds a copy of the stored node `id`.
    fn add_copy(&mut self, copy: NodeBuf, id: PageId) -> PageId {
        self.made_from.insert(self.nodes.len(), id);
        self.add_node(copy)
    }

    /// The value at `index` is replaced or deleted right after this. If it is a large one,
    /// this frees its memory, or remembers its pages if it is stored: only this record of the
    /// tree pointed to them.
    fn forget_value(&mut self, leaf: usize, index: usize) {
        let Some(overflow) = self.nodes[leaf].leaf().overflow(index) else {
            return;
        };
        match changed_index(overflow.first) {
            Some(value) => self.large_values[value] = Vec::new(),
            None => {
                let first = overflow.first.0;
                let pages = first..first + overflow.page_count();
                self.old_values.extend(pages.map(PageId));
            }
        }
    }
}

impl<'a, S: PageStore> WriteTxn<'a, S> {
    /// Starts from the latest version of `branch`.
    pub async fn begin(store: &'a S, branch: &str) -> Result<Self> {
        let base = store.root(branch).await?;
        Ok(Self::begin_at(store, branch.to_owned(), base))
    }

    /// Begins after the newest commit, also if it is not safe yet, as a commit does that is
    /// written after others.
    #[cfg(test)]
    pub(crate) async fn begin_at_newest(store: &'a S, branch: &str) -> Result<Self> {
        let base = store.newest_root(branch).await?;
        Ok(Self::begin_at(store, branch.to_owned(), base))
    }

    fn begin_at(store: &'a S, branch: String, base: PinnedRoot) -> Self {
        Self {
            store,
            branch,
            root: base.page,
            base,
            changes: Changes::default(),
            path: Vec::new(),
            last_leaf: None,
            deleted: false,
            tracker: None,
            highest: Vec::new(),
            shared_numbers: None,
            own_numbers: HashMap::new(),
            series: Vec::new(),
            holding: None,
            messages: Vec::new(),
            started: crate::store::s3::time_now(),
        }
    }

    /// Returns when this transaction began.
    pub fn started(&self) -> SystemTime {
        self.started
    }

    pub(crate) fn share_numbers(&mut self, numbers: &'a Numbers) {
        self.shared_numbers = Some(numbers);
    }

    /// Like `begin`, but the transaction remembers what it reads and writes, and
    /// everything fails with [`Error::TransactionExpired`] from `deadline` on.
    pub(crate) async fn begin_tracked(
        store: &'a S,
        branch: &str,
        deadline: Instant,
    ) -> Result<Self> {
        let mut txn = Self::begin(store, branch).await?;
        txn.tracker = Some(Tracker::new(deadline));
        Ok(txn)
    }

    /// The version this transaction started from.
    pub(crate) fn base(&self) -> Root {
        *self.base
    }

    pub(crate) fn is_changed(&self) -> bool {
        self.root != self.base.page
    }

    /// Ends the tracking, and returns what was read and written, or `None` for a
    /// transaction that is not tracked.
    pub(crate) fn finish_tracking(&mut self) -> Result<Option<Tracked>> {
        self.check_time()?;
        Ok(self.tracker.take().map(Tracker::finish))
    }

    /// Makes the same changes again in a later version of the branch. `writes` are
    /// the keys that this transaction changed.
    pub(crate) async fn rebase(self, latest: PinnedRoot, writes: &Keys) -> Result<Self> {
        let mut txn = Self::begin_at(self.store, self.branch.clone(), latest);
        for key in writes.sorted() {
            txn.apply(&self.change_of(key).await?).await?;
        }
        Ok(txn)
    }

    /// Returns all changes, for a transaction that only changed these keys. Returns `None`
    /// if they have more bytes than this.
    pub(crate) async fn changes(
        &self,
        writes: &Keys,
        max_bytes: usize,
    ) -> Result<Option<Vec<KeyChange>>> {
        let mut changes = Vec::new();
        let mut bytes = 0;
        for key in writes.sorted() {
            let change = self.change_of(key).await?;
            bytes += change.size();
            if bytes > max_bytes {
                return Ok(None);
            }
            changes.push(change);
        }
        Ok(Some(changes))
    }

    async fn change_of(&self, key: &[u8]) -> Result<KeyChange> {
        let value = match self.find(key).await? {
            Some(found) => Some(load_value(self.store, found.value()).await?.into_owned()),
            None => None,
        };
        Ok(KeyChange {
            key: key.to_vec(),
            value,
            is_highest: self.highest.iter().any(|highest| highest == key),
        })
    }

    /// Makes a change of another transaction in this one.
    pub(crate) async fn apply(&mut self, change: &KeyChange) -> Result<()> {
        let Some(value) = &change.value else {
            return self.delete(&change.key).await.map(|_| ());
        };
        if change.is_highest {
            let latest = self.get(&change.key).await?;
            if latest.is_some_and(|latest| latest >= *value) {
                return Ok(());
            }
        }
        self.put(&change.key, value).await
    }

    /// Returns about how much memory the changed nodes need, without large values.
    pub(crate) fn changed_bytes(&self) -> usize {
        self.changes.nodes.len() * PAGE_SIZE
    }

    /// Fails if the transaction must not go on.
    fn check_time(&self) -> Result<()> {
        interrupt::check()?;
        self.tracker.as_ref().map_or(Ok(()), Tracker::check_time)
    }

    /// Returns the value of `key`, including changes made by this transaction.
    pub async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.read(key, |value| Ok(value.to_vec())).await
    }

    /// Like `get`, but passes the value to `decode` instead of copying it.
    pub async fn read<T>(
        &self,
        key: &[u8],
        decode: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        match self.find(key).await? {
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
        match self.root {
            // Only a tree without changes is as it was when the finder was there.
            Some(root) if self.changes.node(root).is_none() => {
                self.check_time()?;
                if let Some(tracker) = &self.tracker {
                    tracker.read(key);
                }
                finder.read(self.store, root, key, decode).await
            }
            _ => self.read(key, decode).await,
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
        self.open_cursor(range, Order::Ascending).await
    }

    /// Like `scan`, but starts with the last record and goes backwards.
    pub async fn scan_back(&self, range: impl RangeBounds<Vec<u8>>) -> Result<Cursor<'_, S>> {
        self.open_cursor(range, Order::Descending).await
    }

    pub(super) async fn open_cursor(
        &self,
        range: impl RangeBounds<Vec<u8>>,
        order: Order,
    ) -> Result<Cursor<'_, S>> {
        self.check_time()?;
        let (changes, tracker) = (Some(&self.changes), self.tracker.as_ref());
        let root = self.base.clone();
        Cursor::open(self.store, root, self.root, changes, tracker, range, order).await
    }

    /// Returns the number of records that were in `range` before this transaction
    /// changed anything. Does not count as reading them.
    pub async fn estimate(&self, range: &KeyRange) -> Result<u64> {
        count(self.store, self.base.page, range).await
    }

    /// Like `Snapshot::size`, before this transaction changed anything. Does not count as
    /// reading.
    pub async fn size(&self, range: &KeyRange) -> Result<u64> {
        size(self.store, self.base.page, range).await
    }

    /// Returns a key from about this part of the range, before this transaction changed
    /// anything. Can return `None` at the edges. Does not count as reading it.
    pub async fn sample(&self, range: &KeyRange, part: f64) -> Result<Option<Vec<u8>>> {
        sample(self.store, self.base.page, range, part).await
    }

    async fn find(&self, key: &[u8]) -> Result<Option<Located<'_>>> {
        self.check_time()?;
        if let Some(tracker) = &self.tracker {
            tracker.read(key);
        }
        if let Some(leaf) = self.same_leaf(key) {
            let leaf = self.changes.nodes[leaf].leaf();
            let found = leaf.search(key).ok();
            return Ok(found.map(|index| Located::Changed(self.changes.value(leaf.get(index).1))));
        }
        let Some(mut id) = self.root else {
            return Ok(None);
        };
        let mut level = None;
        while let Some(node) = self.changes.node(id) {
            if node.level() == 0 {
                let leaf = node.leaf();
                let found = leaf.search(key).ok();
                return Ok(
                    found.map(|index| Located::Changed(self.changes.value(leaf.get(index).1)))
                );
            }
            let node = node.internal();
            id = node.page(node.search(key));
            level = Some(node.level() - 1);
        }
        find(self.store, id, level, key).await
    }

    /// Inserts `key`, or replaces its value if it already exists.
    pub async fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let (leaf, found) = self.prepare(key).await?;
        self.write(leaf, found, key, value);
        Ok(())
    }

    /// Like `put`, unless the key already has a value that is higher, comparing bytes.
    /// This does not count as reading the key. If others do the same, the highest value
    /// of all stays, and none of them gets a conflict.
    pub(crate) async fn put_highest(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let (leaf, found) = self.prepare(key).await?;
        if let Ok(index) = found {
            let stored = self
                .changes
                .value(self.changes.nodes[leaf].leaf().get(index).1);
            if *load_value(self.store, stored).await? >= *value {
                return Ok(());
            }
        }
        self.write(leaf, found, key, value);
        if !self.highest.iter().any(|highest| highest == key) {
            self.highest.push(key.to_vec());
        }
        Ok(())
    }

    /// Like `get`, but does not count as reading the key.
    pub(crate) async fn get_untracked(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let range = (Bound::Included(key.to_vec()), Bound::Included(key.to_vec()));
        let mut cursor = self.open_untracked(range).await?;
        match cursor.next().await? {
            Some(entry) => Ok(Some(entry.value().await?.into_owned())),
            None => Ok(None),
        }
    }

    /// Returns the last key in the range. This does not count as reading it.
    pub(crate) async fn last_key(&self, range: KeyRange) -> Result<Option<Vec<u8>>> {
        let mut cursor = self.open_untracked(range).await?;
        Ok(cursor.next().await?.map(|entry| entry.key().to_vec()))
    }

    /// Starts with the last record.
    async fn open_untracked(&self, range: KeyRange) -> Result<Cursor<'_, S>> {
        self.untracked(range, Order::Descending).await
    }

    /// Like `scan`, but does not count as reading the range. Only for who makes sure in
    /// another way that what it does with these records is still right when it commits, as
    /// `TAKE` does: see `crate::relational::queue`.
    pub(crate) async fn scan_untracked(&self, range: KeyRange) -> Result<Cursor<'_, S>> {
        self.untracked(range, Order::Ascending).await
    }

    async fn untracked(&self, range: KeyRange, order: Order) -> Result<Cursor<'_, S>> {
        self.check_time()?;
        let (root, changes) = (self.base.clone(), Some(&self.changes));
        Cursor::open(self.store, root, self.root, changes, None, range, order).await
    }

    /// Lets this transaction say which messages of queues it takes, so that others that are
    /// open leave them.
    pub(crate) fn share_held(&mut self, holding: Holding<'a>) {
        self.holding = Some(holding);
    }

    /// Returns false if another open transaction has taken the message with this key.
    /// Otherwise no other one takes it until this transaction ends.
    pub(crate) fn hold(&mut self, table: u32, key: &[u8]) -> bool {
        self.holding
            .as_mut()
            .is_none_or(|holding| holding.hold(table, key))
    }

    /// Gives back a message that `hold` returned true for.
    pub(crate) fn let_go(&mut self, key: &[u8]) {
        if let Some(holding) = &mut self.holding {
            holding.let_go(key);
        }
    }

    /// Returns which of the keys were changed by commits since this transaction began, or
    /// `None` if that is not known. See `Holding::changed_by_others`.
    pub(crate) fn changed_by_others(&self, keys: &[Vec<u8>]) -> Option<Vec<bool>> {
        let holding = self.holding.as_ref()?;
        holding.changed_by_others(self.base(), keys)
    }

    /// Returns what this transaction holds, for who commits it, to keep until that is over.
    pub(crate) fn take_holding(&mut self) -> Option<Holding<'a>> {
        self.holding.take()
    }

    /// Remembers that messages were added to a queue, or can be taken earlier than before.
    /// Who commits wakes that many of those that wait for one. More than there are, such as
    /// after going back to a savepoint, only wakes someone for nothing.
    pub(crate) fn added_messages(&mut self, table: u32, count: usize) {
        match self.messages.iter_mut().find(|(id, _)| *id == table) {
            Some((_, known)) => *known = known.saturating_add(count),
            None => self.messages.push((table, count)),
        }
    }

    /// Returns what `added_messages` was told.
    pub(crate) fn take_added_messages(&mut self) -> Vec<(u32, usize)> {
        std::mem::take(&mut self.messages)
    }

    /// Remembers that rows were added to a time series with this name. Who commits looks
    /// whether it has enough rows to move them into blocks.
    pub(crate) fn added_to_series(&mut self, table: &str) {
        if !self.series.iter().any(|name| name == table) {
            self.series.push(table.to_owned());
        }
    }

    /// Returns the names from `added_to_series`.
    pub(crate) fn take_series(&mut self) -> Vec<String> {
        std::mem::take(&mut self.series)
    }

    /// Returns whether `take_number` can be called, as `skip_number` was called with the
    /// highest number that is stored.
    pub(crate) fn knows_numbers(&self, table: u32) -> bool {
        self.own_numbers.contains_key(&table)
    }

    /// Returns a row number that is higher than all others, or `None` if there is none.
    pub(crate) fn take_number(&mut self, table: u32) -> Option<i64> {
        let own = self.own_numbers.entry(table).or_default();
        *own = match self.shared_numbers {
            Some(numbers) => numbers.take(&self.branch, table, *own)?,
            None => own.checked_add(1)?,
        };
        Some(*own)
    }

    /// Like `take_number`, for a table where no stored row says which numbers were used, as
    /// the messages of a queue go away. What is stored is `saved`: a number that is not below
    /// any that a row ever had, and less than `step` above the last one that was taken when
    /// it was stored.
    ///
    /// So as long as the program runs, the highest number that it knows is close to `saved`,
    /// and the next one follows it. After a restart it knows none, and the next one is after
    /// `saved`.
    pub(crate) fn take_number_above(&mut self, table: u32, saved: i64, step: i64) -> Option<i64> {
        let shared = self.shared_numbers;
        let known = shared.and_then(|numbers| numbers.highest(&self.branch, table));
        let own = self.own_numbers.entry(table).or_default();
        if (*own).max(known.unwrap_or(0)) <= saved.saturating_sub(step) {
            *own = saved;
        }
        *own = match shared {
            Some(numbers) => numbers.take(&self.branch, table, *own)?,
            None => own.checked_add(1)?,
        };
        Some(*own)
    }

    /// Makes sure that `number` is not given out. Only with `is_highest_stored` this
    /// transaction then knows enough to take numbers.
    pub(crate) fn skip_number(&mut self, table: u32, number: i64, is_highest_stored: bool) {
        if let Some(numbers) = self.shared_numbers {
            numbers.skip(&self.branch, table, number);
        }
        match self.own_numbers.get_mut(&table) {
            Some(own) => *own = number.max(*own),
            None if is_highest_stored => {
                self.own_numbers.insert(table, number.max(0));
            }
            None => {}
        }
    }

    /// Numbers of this new table start at 1. Its ID can be one that a transaction used
    /// which was then discarded.
    pub(crate) fn reset_numbers(&mut self, table: u32) {
        self.own_numbers.remove(&table);
        if let Some(numbers) = self.shared_numbers {
            numbers.reset(&self.branch, table);
        }
    }

    /// Inserts `key`. Returns false, changing nothing, if it already exists.
    pub async fn insert(&mut self, key: &[u8], value: &[u8]) -> Result<bool> {
        let (leaf, found) = self.prepare(key).await?;
        if let Some(tracker) = &self.tracker {
            // The result tells the caller whether the key exists.
            tracker.read(key);
        }
        if found.is_err() {
            self.write(leaf, found, key, value);
        }
        Ok(found.is_err())
    }

    /// Removes `key`. Returns false, changing nothing, if it does not exist.
    pub async fn delete(&mut self, key: &[u8]) -> Result<bool> {
        self.remove(key, true).await
    }

    /// Like `delete`, for a key that a scan of this transaction has returned. The scan
    /// counts as reading it, so this does not. Otherwise deleting many keys of a table would
    /// count as reading the whole table, as only so many reads are remembered.
    ///
    /// For any other key, a change of it by someone else would go unnoticed.
    pub(crate) async fn delete_scanned(&mut self, key: &[u8]) -> Result<bool> {
        self.remove(key, false).await
    }

    async fn remove(&mut self, key: &[u8], is_read: bool) -> Result<bool> {
        // Look first, because `load_path` marks the whole path as changed. This is not
        // needed if it changed already, or if a scan has shown that the key is there.
        if is_read && self.same_leaf(key).is_none() && !self.contains(key).await? {
            return Ok(false);
        }
        let (leaf, found) = self.prepare(key).await?;
        if let Some(tracker) = &self.tracker
            && is_read
        {
            tracker.read(key);
        }
        let Ok(index) = found else {
            return Ok(false);
        };
        if let Some(tracker) = &mut self.tracker {
            tracker.wrote(key);
        }
        self.changes.forget_value(leaf, index);
        self.changes.nodes[leaf].remove(index);
        self.deleted = true;
        Ok(true)
    }

    /// Writes the changes and moves the branch to them in one atomic step.
    ///
    /// Fails with [`Error::Conflict`] if someone else committed to the branch
    /// since `begin`. The whole transaction must then be run again. If the branch
    /// was deleted, this fails with [`Error::BranchNotFound`].
    pub async fn commit(self) -> Result<Root> {
        let store = self.store;
        let (root, written) = self.commit_unsynced().await?;
        store.sync_commit(written).await?;
        Ok(root)
    }

    /// Like [`commit`](Self::commit), but returns once the store has written the changes,
    /// before they are safe. See [`PageStore::write_commit`].
    pub(crate) async fn commit_unsynced(mut self) -> Result<(Root, Written)> {
        self.check_time()?;
        if !self.is_changed() {
            return Ok((*self.base, Written::SAVED));
        }
        if self.deleted {
            self.last_leaf = None;
            let root = self.root.and_then(changed_index);
            self.merge_small_nodes(root.expect("root was changed"))
                .await?;
            self.shrink();
        }

        let mut pages = Vec::new();
        let mut made_from = HashMap::new();
        let mut root = self.root;
        if let Some(node) = root.and_then(changed_index) {
            let mut runs = Vec::new();
            self.changes.page_runs(node, &mut runs);
            let mut ids = self.store.allocate(&runs).await?.into_iter();
            let stored = self
                .changes
                .store(node, &mut ids, &mut pages, &mut made_from);
            root = Some(stored.page);
        }
        // The only place in the tree where each of these was has its copy now, or nothing.
        let nodes = self.changes.made_from.values().copied();
        let replaced = nodes
            .chain(self.changes.old_values.iter().copied())
            .collect();
        let commit = Commit {
            base: *self.base,
            root,
            pages,
            made_from,
            replaced,
        };
        self.store.write_commit(&self.branch, commit).await
    }

    /// Finds the leaf for `key` and the place in it, as `LeafRef::search` does.
    ///
    /// This is the part of a change that can fail. What follows cannot, so an
    /// error never leaves a half-finished change.
    async fn prepare(&mut self, key: &[u8]) -> Result<(usize, std::result::Result<usize, usize>)> {
        self.check_time()?;
        if key.len() > MAX_KEY_SIZE {
            return Err(Error::KeyTooLarge(key.len()));
        }
        let leaf = self.load_path(key).await?;
        Ok((leaf, self.changes.nodes[leaf].leaf().search(key)))
    }

    /// Returns the leaf that the last change went to, if `key` belongs there too.
    fn same_leaf(&self, key: &[u8]) -> Option<usize> {
        let leaf = self.last_leaf?;
        // The closest separators on both sides are the limits of the leaf.
        let path = || self.path.iter().rev();
        let mut lower = path().filter(|(_, index)| *index > 0);
        if let Some((node, index)) = lower.next()
            && self
                .changes
                .internal(*node)
                .get(*index)
                .0
                .compare(key)
                .is_gt()
        {
            return None;
        }
        let mut upper = path().filter(|(node, index)| index + 1 < self.changes.nodes[*node].len());
        if let Some((node, index)) = upper.next()
            && self
                .changes
                .internal(*node)
                .get(index + 1)
                .0
                .compare(key)
                .is_le()
        {
            return None;
        }
        Some(leaf)
    }

    /// Copies every stored node from the root to the leaf for `key` into memory.
    /// Remembers the path, and returns the leaf.
    async fn load_path(&mut self, key: &[u8]) -> Result<usize> {
        if let Some(leaf) = self.same_leaf(key) {
            return Ok(leaf);
        }
        self.last_leaf = None;
        self.path.clear();
        let mut id = match self.root {
            Some(id) => id,
            None => {
                let id = self.changes.add_node(NodeBuf::new(0));
                self.root = Some(id);
                id
            }
        };
        let mut level = None;
        loop {
            let node = match changed_index(id) {
                Some(node) => node,
                None => {
                    let node = NodeBuf::copy_of(&load(self.store, id, level).await?);
                    let id = self.changes.add_copy(node, id);
                    match self.path.last() {
                        Some((parent, index)) => self.changes.set_page(*parent, *index, id),
                        None => self.root = Some(id),
                    }
                    self.changes.nodes.len() - 1
                }
            };
            if self.changes.nodes[node].level() == 0 {
                self.last_leaf = Some(node);
                return Ok(node);
            }
            let internal = self.changes.nodes[node].internal();
            let index = internal.search(key);
            id = internal.page(index);
            level = Some(internal.level() - 1);
            self.path.push((node, index));
        }
    }

    /// Changes the leaf that `prepare` found.
    fn write(
        &mut self,
        leaf: usize,
        found: std::result::Result<usize, usize>,
        key: &[u8],
        value: &[u8],
    ) {
        if let Some(tracker) = &mut self.tracker {
            tracker.wrote(key);
        }
        if let Ok(index) = found {
            self.changes.forget_value(leaf, index);
        }
        let value = if needs_overflow(key, value) {
            let values = &mut self.changes.large_values;
            values.push(value.to_vec());
            ValueRef::Overflow(Overflow {
                first: PageId(CHANGED | (values.len() - 1) as u64),
                length: value.len() as u64,
            })
        } else {
            ValueRef::Inline(value)
        };

        let node = &mut self.changes.nodes[leaf];
        let index = match found {
            Ok(index) if node.replace_value(index, value) => return,
            Ok(index) => {
                node.remove(index);
                index
            }
            Err(index) => index,
        };
        if !node.insert_value(index, key, value) {
            self.split(leaf, index, leaf_record(key, value));
        }
    }

    /// Inserts a record that does not fit in the last node of the path, by
    /// splitting that node, and those above it as far as needed.
    fn split(&mut self, mut node: usize, mut index: usize, mut record: Vec<u8>) {
        self.last_leaf = None;
        loop {
            let (separator, right) = self.changes.split_node(node, index, &record);
            let right = match self.changes.made_from.get(&node) {
                Some(id) => self.changes.add_copy(right, *id),
                None => self.changes.add_node(right),
            };
            let right = Child {
                page: right,
                summary: Summary::EMPTY, // Set when it is stored.
            };
            let Some((parent, child_index)) = self.path.pop() else {
                let mut root = NodeBuf::new(self.changes.nodes[node].level() + 1);
                let left = Child {
                    page: PageId(CHANGED | node as u64),
                    summary: Summary::EMPTY,
                };
                let fits = root.insert_child(0, &[], left);
                assert!(fits && root.insert_child(1, &separator, right));
                self.root = Some(self.changes.add_node(root));
                return;
            };
            index = child_index + 1;
            if self.changes.nodes[parent].insert_child(index, &separator, right) {
                return;
            }
            record = internal_record(&separator, right);
            node = parent;
        }
    }

    /// Removes empty nodes below `node`, and merges small changed ones with a
    /// neighbor where both fit in one page. `node` itself may end up small or
    /// empty.
    async fn merge_small_nodes(&mut self, node: usize) -> Result<()> {
        if self.changes.nodes[node].level() == 0 {
            return Ok(());
        }
        let mut index = 0;
        while index < self.changes.nodes[node].len() {
            if let Some(child) = changed_index(self.changes.internal(node).page(index)) {
                Box::pin(self.merge_small_nodes(child)).await?;
                if self.changes.nodes[child].len() == 0 {
                    self.changes.nodes[node].remove(index);
                    continue;
                }
            }
            index += 1;
        }
        if self.changes.nodes[node].len() > 0 {
            // The first child now also covers any removed before it.
            self.changes.nodes[node].clear_first_key();
        }

        let mut index = 0;
        while index < self.changes.nodes[node].len() {
            let child = self.changes.internal(node).page(index);
            let child = self.changes.node(child);
            let small = child.is_some_and(|child| child.size() < MERGE_BELOW);
            if small && index > 0 && self.try_merge(node, index - 1).await? {
                index -= 1; // The merged node may still be small, so look again.
            } else if !small
                || index + 1 == self.changes.nodes[node].len()
                || !self.try_merge(node, index).await?
            {
                index += 1;
            }
        }
        Ok(())
    }

    /// Merges the children of `node` at `left` and `left + 1`, at least one of
    /// which is changed. Returns false, changing nothing, if they do not fit in
    /// one page.
    async fn try_merge(&mut self, node: usize, left: usize) -> Result<bool> {
        let parent = self.changes.internal(node);
        let level = parent.level() - 1;
        let separator = parent.get(left + 1).0.to_vec();
        let mut ids = [parent.page(left), parent.page(left + 1)];
        // No node with all the records takes less than this, as its keys share no more
        // than those of each child do.
        let mut least = 0;
        let mut loaded = None;
        for (position, id) in ids.into_iter().enumerate() {
            least += match self.changes.node(id) {
                Some(child) => child.least_size(),
                None => {
                    let child = NodeBuf::copy_of(&load(self.store, id, Some(level)).await?);
                    let least = child.least_size();
                    loaded = Some((position, child));
                    least
                }
            };
        }
        if least > CAPACITY {
            return Ok(false);
        }

        // What they take together depends on what all the keys share, so the way to know
        // is to try.
        let merged = {
            let child = |position: usize| match &loaded {
                Some((at, child)) if *at == position => child,
                _ => self.changes.node(ids[position]).expect("it is in memory"),
            };
            merge(child(0), child(1), level, &separator)
        };
        let Some(merged) = merged else {
            return Ok(false);
        };

        // As before the merge was tried: a stored child becomes a copy that is changed.
        if let Some((position, child)) = loaded {
            ids[position] = self.changes.add_copy(child, ids[position]);
            self.changes.set_page(node, left + position, ids[position]);
        }
        let to = changed_index(ids[0]).expect("the left node is in memory");
        self.changes.nodes[to] = merged;
        self.changes.nodes[node].remove(left + 1);
        Ok(true)
    }

    /// Removes levels at the top that have only one child.
    fn shrink(&mut self) {
        while let Some(node) = self.root.and_then(|root| self.changes.node(root)) {
            if node.len() == 0 {
                self.root = None;
            } else if node.level() > 0 && node.len() == 1 {
                self.root = Some(node.internal().page(0));
            } else {
                return;
            }
        }
    }
}

impl Changes {
    fn internal(&self, node: usize) -> InternalRef<'_> {
        self.nodes[node].internal()
    }

    /// Changes only where a child is, as its summary is set when it is stored.
    fn set_page(&mut self, node: usize, index: usize, page: PageId) {
        let summary = Summary::EMPTY;
        self.nodes[node].set_child(index, Child { page, summary });
    }

    /// Splits a node to make space for a new record at `index`. Keeps the left
    /// part, and returns the right one with its key for the parent.
    ///
    /// If keys arrive in order, everything up to the new record stays together,
    /// which leaves a full page behind. Otherwise the split is at the middle,
    /// measured in bytes.
    fn split_node(&mut self, node: usize, index: usize, record: &[u8]) -> (Vec<u8>, NodeBuf) {
        let old = &self.nodes[node];
        let level = old.level();
        let count = old.len() + 1;
        let mut records: Vec<Vec<u8>> = (0..old.len()).map(|i| old.record(i)).collect();
        records.insert(index, record.to_vec());
        let in_order = index > 0 && old.is_last_insert(index - 1);

        // The sizes are those with the start that all keys of the old node share stored
        // once, which is close to what the parts take.
        let first = usize::from(level > 0);
        let shared = match old.len() > first {
            true => common(&old.key(first), &old.key(old.len() - 1)),
            false => 0,
        };
        let sizes = records.iter().enumerate().map(|(i, record)| {
            let saved = if i == index { 0 } else { shared };
            OFFSET_SIZE + record.len() - saved.min(record_key(level, record).len())
        });
        let sizes: Vec<usize> = sizes.collect();
        let preferred = split_index(sizes.iter().copied(), in_order.then_some(index));

        // Returns a part, or `None` if it does not fit in a page.
        let build = |range: std::ops::Range<usize>| {
            let mut part = NodeBuf::new(level);
            // The first record of an internal node has to come first, as its key is dropped.
            let new_is_first = level > 0 && index == range.start;
            let others = range.clone().filter(|i| *i != index || new_is_first);
            for (position, i) in others.enumerate() {
                if !part.insert(position, &records[i]) {
                    return None;
                }
            }
            // Last, so that the next split can see where it was inserted.
            if range.contains(&index) && !new_is_first {
                part.insert(index - range.start, record).then_some(())?;
            }
            Some(part)
        };
        // Nothing to do on the left if only the new record moves.
        let keeps_left = |at: usize| at == count - 1 && index == at;
        let try_at = |at: usize| {
            let right = build(at..count)?;
            let left = match keeps_left(at) {
                true => None,
                false => Some(build(0..at)?),
            };
            Some((left, right))
        };
        // How much a part takes depends on what its keys share, so the sizes above can be
        // wrong, most of all for a new key that shares less than the others. Putting the
        // new record at the edge of a part always works when it is the first or the last,
        // as the other part is then the old node.
        let others = [index, index + 1].into_iter().chain(1..count);
        let places = std::iter::once(preferred).chain(others);
        let mut places = places.filter(|at| (1..count).contains(at));
        let (at, (left, right)) = places
            .find_map(|at| Some((at, try_at(at)?)))
            .expect("a node with one more record splits into two pages");
        if let Some(left) = left {
            self.nodes[node] = left;
        }

        let separator = if level == 0 {
            separator(
                record_key(level, &records[at - 1]),
                record_key(level, &records[at]),
            )
        } else {
            // The first key moves up to the parent. The part has no key for it.
            record_key(level, &records[at]).to_vec()
        };
        (separator, right)
    }

    /// Collects the runs of page IDs that storing this subtree takes, in the
    /// order `store` uses them.
    fn page_runs(&self, node: usize, runs: &mut Vec<u64>) {
        let node = &self.nodes[node];
        if node.level() == 0 {
            let leaf = node.leaf();
            for overflow in (0..leaf.len()).filter_map(|i| leaf.overflow(i)) {
                if changed_index(overflow.first).is_some() {
                    runs.push(overflow.page_count());
                }
            }
        } else {
            let node = node.internal();
            for child in (0..node.len()).filter_map(|i| changed_index(node.page(i))) {
                self.page_runs(child, runs);
            }
        }
        runs.push(1);
    }

    /// Turns a changed subtree into pages, children before parents.
    fn store(
        &mut self,
        node: usize,
        ids: &mut vec::IntoIter<PageId>,
        pages: &mut Vec<(PageId, Page)>,
        made_from: &mut HashMap<PageId, PageId>,
    ) -> Child {
        const COUNTED: &str = "page_runs counted every page";
        let mut summary = Summary::EMPTY;
        if self.nodes[node].level() == 0 {
            summary.count = self.nodes[node].len() as u64;
            for index in 0..self.nodes[node].len() {
                let Some(mut overflow) = self.nodes[node].leaf().overflow(index) else {
                    continue;
                };
                summary.no_overflow = false;
                summary.pages += overflow.page_count();
                if let Some(value) = changed_index(overflow.first) {
                    overflow.first = ids.next().expect(COUNTED);
                    pages.extend(overflow_pages(overflow.first, &self.large_values[value]));
                    let value = ValueRef::Overflow(overflow);
                    assert!(self.nodes[node].replace_value(index, value));
                }
            }
        } else {
            for index in 0..self.nodes[node].len() {
                let mut child = self.internal(node).get(index).1;
                if let Some(changed) = changed_index(child.page) {
                    child = self.store(changed, ids, pages, made_from);
                    self.nodes[node].set_child(index, child);
                }
                summary.count += child.summary.count;
                summary.pages += child.summary.pages;
                summary.no_overflow &= child.summary.no_overflow;
            }
        }
        summary.pages += 1; // This node.
        let page = ids.next().expect(COUNTED);
        pages.push((page, self.nodes[node].finish(page)));
        if let Some(old) = self.made_from.get(&node) {
            made_from.insert(page, *old);
        }
        Child { page, summary }
    }
}

/// Returns where to split a node that is too large, given the size of each
/// record. `in_order` is the position of the new record, if keys are arriving in
/// order.
///
/// The records fitted before one was added or replaced, and one takes at most
/// about a quarter of a page. So both sides fit, and neither is empty.
fn split_index(
    sizes: impl ExactSizeIterator<Item = usize> + Clone,
    in_order: Option<usize>,
) -> usize {
    let count = sizes.len();
    if in_order == Some(count - 1) {
        return count - 1;
    }
    let total: usize = sizes.clone().sum();
    let mut left = 0;
    for (index, size) in sizes.enumerate() {
        left += size;
        match in_order {
            Some(new) if index == new => return if left > CAPACITY { new } else { new + 1 },
            None if left >= total / 2 => return index + 1,
            _ => {}
        }
    }
    unreachable!("the total is the sum of the sizes")
}

/// Returns a node with the records of two neighbors at a level, or `None` if they do not
/// fit in one page. `separator` is the key of `from` in their parent.
fn merge(to: &NodeBuf, from: &NodeBuf, level: u8, separator: &[u8]) -> Option<NodeBuf> {
    let mut merged = to.clone();
    for index in 0..from.len() {
        let end = merged.len();
        let fits = if level > 0 && index == 0 {
            // This key is empty only in the first child of a node. The separator moves
            // down to be the key.
            merged.insert_child(end, separator, from.internal().get(0).1)
        } else {
            merged.insert(end, &from.record(index))
        };
        fits.then_some(())?;
    }
    Some(merged)
}

/// Returns how many bytes two keys start with that are the same.
fn common(left: &[u8], right: &[u8]) -> usize {
    left.iter().zip(right).take_while(|(l, r)| l == r).count()
}

/// Returns the shortest key that is greater than `left` and at most `right`.
fn separator(left: &[u8], right: &[u8]) -> Vec<u8> {
    let common = common(left, right);
    right[..common + 1].to_vec()
}

#[cfg(test)]
impl<S> WriteTxn<'_, S> {
    pub(crate) fn tracker(&self) -> &Tracker {
        self.tracker.as_ref().expect("transaction is tracked")
    }
}

impl<S> WriteTxn<'_, S> {
    /// Returns a copy of the changes so far, for `go_back`. This copies every changed
    /// node, so it costs as much as the changes are large.
    pub fn savepoint(&self) -> Saved {
        Saved {
            root: self.root,
            changes: self.changes.clone(),
            deleted: self.deleted,
            highest: self.highest.clone(),
        }
    }

    /// Undoes all changes since `saved`. What was read since still counts for conflicts,
    /// and the row numbers taken since are not given back.
    pub fn go_back(&mut self, saved: Saved) {
        self.root = saved.root;
        self.changes = saved.changes;
        self.deleted = saved.deleted;
        self.highest = saved.highest;
        self.path.clear();
        self.last_leaf = None;
    }
}

/// The changes of a transaction at one point, for SAVEPOINT.
#[derive(Clone)]
pub struct Saved {
    root: Option<PageId>,
    changes: Changes,
    deleted: bool,
    highest: Vec<Vec<u8>>,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        btree::{
            Snapshot, collect_garbage,
            node::{MAX_INLINE_SIZE, Node, OVERFLOW_CAPACITY},
        },
        store::{MAIN_BRANCH, MemoryStore, Version},
        test_util::{Random, for_long, run},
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
        /// Every page, also the overflow pages.
        pages: u64,
    }

    /// Reads the whole tree, checking every rule it must follow.
    fn check(store: &MemoryStore, root: Root) -> Tree {
        let mut tree = Tree::default();
        if let Some(id) = root.page {
            tree.height = run(load(store, id, None)).unwrap().level() + 1;
            let summary = check_node(store, id, None, &[], None, &mut tree);
            assert_eq!(summary.pages, tree.pages, "pages of the whole tree");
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
            pages: 1,
            no_overflow: true,
        };
        tree.pages += 1;
        match run(load(store, id, level)).unwrap() {
            Node::Leaf(leaf) => {
                let leaf = leaf.view();
                assert!(leaf.len() > 0, "empty leaves must not be stored");
                for i in 0..leaf.len() {
                    let (key, value) = leaf.get(i);
                    assert_eq!(leaf.search(&key.to_vec()), Ok(i));
                    let key = key.to_vec();
                    let key = key.as_slice();
                    assert!(key >= low && high.is_none_or(|high| key < high));
                    if let Some((previous, _)) = tree.records.last_key_value() {
                        assert!(previous.as_slice() < key, "keys out of order");
                    }
                    summary.no_overflow &= matches!(value, ValueRef::Inline(_));
                    if let ValueRef::Overflow(overflow) = value {
                        summary.pages += overflow.page_count();
                        tree.pages += overflow.page_count();
                    }
                    let value = run(load_value(store, value)).unwrap().into_owned();
                    tree.records.insert(key.to_vec(), value);
                }
                tree.leaves += 1;
                summary.count = leaf.len() as u64;
            }
            Node::Internal(node) => {
                let node = node.view();
                assert_eq!(node.get(0).0.len(), 0);
                for i in 0..node.len() {
                    let (key, child) = node.get(i);
                    let (key, next) = (key.to_vec(), node.get((i + 1).min(node.len() - 1)).0);
                    let next = next.to_vec();
                    let low = if i == 0 { low } else { key.as_slice() };
                    let high = if i + 1 < node.len() {
                        Some(next.as_slice())
                    } else {
                        high
                    };
                    assert!(high.is_none_or(|high| low < high));
                    let level = Some(node.level() - 1);
                    let actual = check_node(store, child.page, level, low, high, tree);
                    assert_eq!(child.summary, actual);
                    summary.count += actual.count;
                    summary.pages += actual.pages;
                    summary.no_overflow &= actual.no_overflow;
                }
            }
        }
        summary
    }

    /// Small records give wide nodes, and large ones give deep trees. Values in the last two
    /// cases are a mix of inline and overflow.
    const SIZES: [(usize, usize); 6] = [
        (8, 8),
        (12, 200),
        (500, 524),
        (MAX_KEY_SIZE, 0),
        (MAX_KEY_SIZE, 1_000),
        (12, 9_000),
    ];

    /// Like `SIZES`, for keys that start the same. The nodes of these store that start once,
    /// and how much a record takes depends on the others in its node.
    const SHARED_SIZES: [(usize, usize); 3] = [(16, 8), (90, 3), (90, 300)];

    /// Returns a random key. One that is `shared` starts like many others, and the starts
    /// differ in length, so that a new key often shares less than all keys of its leaf.
    fn random_key(random: &mut Random, max_key: usize, shared: bool) -> Vec<u8> {
        if !shared {
            return random.bytes(max_key);
        }
        let mut key = vec![b'k'; [0, 6, 40, 80][random.below(4)].min(max_key / 2)];
        key.push(random.below(3) as u8);
        let tail = random.bytes(3);
        key.extend_from_slice(&tail);
        key
    }

    /// Compares the tree with a map after random changes. Returns how high the tree was.
    fn compare_with_btreemap(
        mut random: Random,
        (max_key, max_value): (usize, usize),
        shared: bool,
    ) -> u8 {
        let store = MemoryStore::new();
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
                    let key = random_key(&mut random, max_key, shared);
                    let value = random.bytes(max_value);
                    run(txn.put(&key, &value)).unwrap();
                    assert_eq!(run(txn.get(&key)).unwrap().as_ref(), Some(&value));
                    model.insert(key, value);
                }
                let key = random_key(&mut random, max_key, shared);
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
        for (key, value) in &model {
            assert_eq!(get(&store, key).as_ref(), Some(value));
        }
        // Only the newest version is kept, and its root knows how many pages it has.
        run(collect_garbage(&store)).unwrap();
        let pages = check(&store, versions.last().unwrap().0).pages;
        assert_eq!(store.page_count() as u64, pages);

        let mut txn = begin(&store);
        for key in model.keys() {
            assert!(run(txn.delete(key)).unwrap());
        }
        assert_eq!(run(txn.commit()).unwrap().page, None);
        height
    }

    #[test]
    fn random_writes_match_btreemap() {
        for (seed, sizes) in (1..).zip(SIZES) {
            assert!(compare_with_btreemap(Random(seed), sizes, false) >= 2);
        }
    }

    #[test]
    fn random_writes_of_keys_that_start_the_same_match_btreemap() {
        for seed in 1..=12 {
            let sizes = SHARED_SIZES[seed as usize % 3];
            assert!(compare_with_btreemap(Random(seed), sizes, true) >= 2);
        }
    }

    #[test]
    #[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
    fn random_writes_match_btreemap_with_new_seeds() {
        for_long(|seed| {
            match (seed % 9) as usize {
                kind @ 0..6 => compare_with_btreemap(Random::from_seed(seed), SIZES[kind], false),
                kind => {
                    compare_with_btreemap(Random::from_seed(seed), SHARED_SIZES[kind - 6], true)
                }
            };
        });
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
        // The keys of the internal nodes share their start too, so one node has all leaves.
        assert_eq!(tree.height, 2);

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
        // A record takes 2 + 5 + 8 + 100 = 115 bytes, so 35 fit in a leaf. The 7 bytes that
        // its keys share are too little for a prefix.
        assert_eq!(tree.leaves, 50_000usize.div_ceil(35));
        assert_eq!(tree.height, 3);
    }

    #[test]
    fn sequences_in_the_middle_of_the_tree_fill_leaves() {
        for rows_per_commit in [1, 7, 5_000] {
            let store = MemoryStore::new();
            let mut txn = begin(&store);
            // Other records after both sequences, as from another table.
            for i in 0..100u64 {
                run(txn.put(&[&[9], &i.to_be_bytes()[..]].concat(), &[7; 99])).unwrap();
            }
            run(txn.commit()).unwrap();
            for start in (0..5_000u64).step_by(rows_per_commit) {
                let mut txn = begin(&store);
                for i in start..start + rows_per_commit as u64 {
                    for table in [1, 2] {
                        let key = [&[table], &i.to_be_bytes()[..]].concat();
                        run(txn.put(&key, &[7; 99])).unwrap();
                    }
                }
                run(txn.commit()).unwrap();
            }
            let tree = check(&store, *run(store.root(MAIN_BRANCH)).unwrap());
            // 35 records fit in a leaf.
            let full = tree.records.len().div_ceil(35);
            assert!(tree.leaves < full + 10, "{} of {full}", tree.leaves);
        }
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
