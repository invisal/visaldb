//! A copy-on-write B-tree of byte keys and values, stored in a `PageStore`.

mod cursor;
mod gc;
mod node;
mod reader;
mod snapshot;
mod write;

pub use cursor::{Cursor, Entry};
pub use gc::collect_garbage;
pub use node::MAX_KEY_SIZE;
pub use reader::{KeyRange, Reader};
pub use snapshot::Snapshot;
pub use write::WriteTxn;

use crate::store::{Error, PageId, PageStore, Result};
use node::{Node, OVERFLOW_CAPACITY, Overflow, Value, ValueRef, open_overflow};

/// Reads a node. `level` is the level its parent expects, or `None` for a root.
///
/// Checking that each step goes down exactly one level also guarantees that a
/// damaged tree cannot send us around in circles.
async fn load<S: PageStore>(store: &S, id: PageId, level: Option<u8>) -> Result<Node> {
    let mut pages = store.read(&[id]).await?;
    let node = Node::open(id, pages.pop().ok_or(Error::PageNotFound(id))?)?;
    if level.is_some_and(|level| level != node.level()) {
        return Err(Error::CorruptPage("child is at the wrong level"));
    }
    Ok(node)
}

/// Most overflow pages to ask the store for at once (about 1 MB).
const OVERFLOW_BATCH: u64 = 256;

/// Finds `key` in the stored subtree under `id`. `level` is as for `load`. Does
/// not read overflow pages.
async fn find<S: PageStore>(
    store: &S,
    mut id: PageId,
    mut level: Option<u8>,
    key: &[u8],
) -> Result<Option<Value>> {
    loop {
        match load(store, id, level).await? {
            Node::Leaf(leaf) => {
                let found = leaf.search(key).ok();
                return Ok(found.map(|index| leaf.get(index).1.into()));
            }
            Node::Internal(node) => {
                level = Some(node.level() - 1);
                id = node.get(node.search(key)).1.page;
            }
        }
    }
}

/// Returns the bytes of a value, reading its overflow pages if it has any.
async fn load_value<S: PageStore>(store: &S, value: ValueRef<'_>) -> Result<Vec<u8>> {
    match value {
        ValueRef::Inline(bytes) => Ok(bytes.to_vec()),
        ValueRef::Overflow(overflow) => load_overflow(store, overflow).await,
    }
}

async fn load_overflow<S: PageStore>(store: &S, overflow: Overflow) -> Result<Vec<u8>> {
    let mut value = Vec::new();
    let end = overflow.first.0 + overflow.page_count();
    let mut next = overflow.first.0;
    while next < end {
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

/// Like `load_value`, for a value that is already separate from its page.
async fn into_bytes<S: PageStore>(store: &S, value: Value) -> Result<Vec<u8>> {
    match value {
        Value::Bytes(bytes) => Ok(bytes),
        Value::Overflow(overflow) => load_overflow(store, overflow).await,
    }
}
