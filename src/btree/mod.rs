//! A copy-on-write B-tree of byte keys and values, stored in a `PageStore`.

mod cursor;
mod finder;
mod gc;
mod node;
mod reader;
mod snapshot;
mod track;
mod write;

pub use cursor::{Cursor, Entry, Order};
pub use finder::Finder;
pub(crate) use gc::collect_and_count_live;
pub use gc::collect_garbage;
pub use node::MAX_KEY_SIZE;
pub use reader::{KeyRange, Reader};
pub use snapshot::Snapshot;
pub(crate) use track::{Keys, Tracked};
pub(crate) use write::KeyChange;
pub use write::{Saved, WriteTxn};

use std::{borrow::Cow, ops::Bound};

use crate::{
    interrupt,
    store::{Error, PAGE_SIZE, PageId, PageStore, Result},
};
use node::{Leaf, Node, OVERFLOW_CAPACITY, Overflow, ValueRef, open_overflow};

/// Reads a node. `level` is the level its parent expects, or `None` for a root.
///
/// Checking that each step goes down exactly one level also guarantees that a
/// damaged tree cannot send us around in circles.
async fn load<S: PageStore>(store: &S, id: PageId, level: Option<u8>) -> Result<Node> {
    // Whatever reads a lot comes by here.
    interrupt::check()?;
    let node = Node::open(id, store.read_one(id).await?)?;
    if level.is_some_and(|level| level != node.level()) {
        return Err(Error::CorruptPage("child is at the wrong level"));
    }
    Ok(node)
}

/// Most overflow pages to ask the store for at once (about 1 MB).
const OVERFLOW_BATCH: u64 = 256;

/// A record that was found.
enum Located<'a> {
    Stored(Leaf, usize),
    /// The value of a record in a changed leaf.
    Changed(ValueRef<'a>),
}

impl Located<'_> {
    fn value(&self) -> ValueRef<'_> {
        match self {
            Located::Stored(leaf, index) => leaf.view().get(*index).1,
            Located::Changed(value) => *value,
        }
    }
}

/// Finds `key` in the stored subtree under `id`. `level` is as for `load`.
async fn find<'a, S: PageStore>(
    store: &S,
    mut id: PageId,
    mut level: Option<u8>,
    key: &[u8],
) -> Result<Option<Located<'a>>> {
    loop {
        match load(store, id, level).await? {
            Node::Leaf(leaf) => {
                let found = leaf.view().search(key).ok();
                return Ok(found.map(|index| Located::Stored(leaf, index)));
            }
            Node::Internal(node) => {
                let node = node.view();
                level = Some(node.level() - 1);
                id = node.page(node.search(key));
            }
        }
    }
}

/// Returns the number of stored records in `range`. This needs only two paths down
/// the tree, as each node knows how many records are under its children.
async fn count<S: PageStore>(store: &S, root: Option<PageId>, range: &KeyRange) -> Result<u64> {
    let Some(root) = root else {
        return Ok(0);
    };
    let start = match &range.0 {
        Bound::Unbounded => 0,
        Bound::Included(key) => count_before(store, root, key, false).await?,
        Bound::Excluded(key) => count_before(store, root, key, true).await?,
    };
    let end = match &range.1 {
        // Greater than every key.
        Bound::Unbounded => count_before(store, root, &[0xff; MAX_KEY_SIZE + 1], false).await?,
        Bound::Included(key) => count_before(store, root, key, true).await?,
        Bound::Excluded(key) => count_before(store, root, key, false).await?,
    };
    Ok(end.saturating_sub(start))
}

/// Returns about how many bytes of pages the records in `range` take, overflow pages
/// included. Like `count`, this needs only two paths down the tree. A leaf counts in part,
/// for the part of its records that is in the range, so a range that shares leaves with
/// others gets a part of them. The internal nodes of the two paths are not counted, except
/// for the root when the range is everything, which then gives the size of the whole tree.
async fn size<S: PageStore>(store: &S, root: Option<PageId>, range: &KeyRange) -> Result<u64> {
    let Some(root) = root else {
        return Ok(0);
    };
    if range == &(Bound::Unbounded, Bound::Unbounded) {
        return Ok(total_pages(store, root).await? * PAGE_SIZE as u64);
    }
    let start = match &range.0 {
        Bound::Unbounded => 0.0,
        Bound::Included(key) => pages_before(store, root, key, false).await?,
        Bound::Excluded(key) => pages_before(store, root, key, true).await?,
    };
    let end = match &range.1 {
        Bound::Unbounded => pages_before(store, root, &[0xff; MAX_KEY_SIZE + 1], false).await?,
        Bound::Included(key) => pages_before(store, root, key, true).await?,
        Bound::Excluded(key) => pages_before(store, root, key, false).await?,
    };
    Ok(((end - start).max(0.0) * PAGE_SIZE as f64).round() as u64)
}

/// Returns how many pages the tree has, from its root alone.
async fn total_pages<S: PageStore>(store: &S, root: PageId) -> Result<u64> {
    Ok(match load(store, root, None).await? {
        Node::Leaf(leaf) => {
            let leaf = leaf.view();
            let overflow = (0..leaf.len()).filter_map(|index| leaf.overflow(index));
            1 + overflow.map(Overflow::page_count).sum::<u64>()
        }
        Node::Internal(node) => {
            let node = node.view();
            1 + (0..node.len())
                .map(|index| node.get(index).1.summary.pages)
                .sum::<u64>()
        }
    })
}

/// Returns the pages of the records before `key`, and also of `key` itself if `with_key`.
/// The leaf that has `key` counts for the part of its records before it.
async fn pages_before<S: PageStore>(
    store: &S,
    mut id: PageId,
    key: &[u8],
    with_key: bool,
) -> Result<f64> {
    let mut pages = 0;
    let mut level = None;
    loop {
        match load(store, id, level).await? {
            Node::Leaf(leaf) => {
                let leaf = leaf.view();
                let index = match leaf.search(key) {
                    Ok(index) => index + usize::from(with_key),
                    Err(index) => index,
                };
                let overflow = (0..index).filter_map(|index| leaf.overflow(index));
                pages += overflow.map(Overflow::page_count).sum::<u64>();
                let part = index as f64 / leaf.len().max(1) as f64;
                return Ok(pages as f64 + part);
            }
            Node::Internal(node) => {
                let node = node.view();
                let index = node.search(key);
                let before = (0..index).map(|index| node.get(index).1.summary.pages);
                pages += before.sum::<u64>();
                level = Some(node.level() - 1);
                id = node.page(index);
            }
        }
    }
}

/// Returns a key from about this part of the range: 0.5 is the middle. This takes every
/// child of a node to be equally large, so it only has to go down the tree once. Can
/// return `None` at the edges of the range, even if there are keys.
async fn sample<S: PageStore>(
    store: &S,
    root: Option<PageId>,
    range: &KeyRange,
    mut part: f64,
) -> Result<Option<Vec<u8>>> {
    let key = |bound| match bound {
        Bound::Included(key) | Bound::Excluded(key) => Some(key),
        Bound::Unbounded => None,
    };
    // The bounds, as long as they can be inside of the node.
    let (mut start, mut end) = (key(range.0.as_ref()), key(range.1.as_ref()));
    let Some(mut id) = root else {
        return Ok(None);
    };
    let mut level = None;
    loop {
        match load(store, id, level).await? {
            Node::Leaf(leaf) => {
                let leaf = leaf.view();
                let find = |key: &Vec<u8>| leaf.search(key).unwrap_or_else(|index| index);
                let first = start.map_or(0, find);
                let count = end.map_or(leaf.len(), find).saturating_sub(first);
                let index = first + (count as f64 * part) as usize;
                return Ok((count > 0).then(|| leaf.get(index).0.to_vec()));
            }
            Node::Internal(node) => {
                let node = node.view();
                let first = start.map_or(0, |key| node.search(key));
                let last = end.map_or(node.len() - 1, |key| node.search(key));
                let position = (last - first + 1) as f64 * part;
                let index = first + position as usize;
                part = position.fract();
                start = start.filter(|_| index == first);
                end = end.filter(|_| index == last);
                level = Some(node.level() - 1);
                id = node.page(index);
            }
        }
    }
}

/// Returns the number of records before `key`, and also `key` itself if `with_key`.
async fn count_before<S: PageStore>(
    store: &S,
    mut id: PageId,
    key: &[u8],
    with_key: bool,
) -> Result<u64> {
    let mut count = 0;
    let mut level = None;
    loop {
        match load(store, id, level).await? {
            Node::Leaf(leaf) => {
                let index = match leaf.view().search(key) {
                    Ok(index) => index + usize::from(with_key),
                    Err(index) => index,
                };
                return Ok(count + index as u64);
            }
            Node::Internal(node) => {
                let node = node.view();
                let index = node.search(key);
                let before = (0..index).map(|index| node.get(index).1.summary.count);
                count += before.sum::<u64>();
                level = Some(node.level() - 1);
                id = node.page(index);
            }
        }
    }
}

/// Returns the bytes of a value, reading its overflow pages if it has any.
async fn load_value<'p, S: PageStore>(store: &S, value: ValueRef<'p>) -> Result<Cow<'p, [u8]>> {
    match value {
        ValueRef::Inline(bytes) => Ok(Cow::Borrowed(bytes)),
        ValueRef::Overflow(overflow) => Ok(Cow::Owned(load_overflow(store, overflow).await?)),
    }
}

async fn load_overflow<S: PageStore>(store: &S, overflow: Overflow) -> Result<Vec<u8>> {
    let mut value = Vec::new();
    let end = overflow.first.0 + overflow.page_count();
    let mut next = overflow.first.0;
    while next < end {
        interrupt::check()?;
        let batch_end = end.min(next + OVERFLOW_BATCH);
        let ids: Vec<_> = (next..batch_end).map(PageId).collect();
        for (id, page) in ids.iter().zip(store.read(&ids).await?) {
            let missing = overflow.length - value.len() as u64;
            let length = missing.min(OVERFLOW_CAPACITY as u64) as usize;
            value.extend_from_slice(&open_overflow(*id, &page)?[..length]);
        }
        next = batch_end;
    }
    Ok(value)
}
