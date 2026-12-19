//! A copy-on-write B-tree of byte keys and values, stored in a `PageStore`.

mod cursor;
mod node;
mod snapshot;
mod write;

pub use cursor::{Cursor, Entry};
pub use node::MAX_RECORD_SIZE;
pub use snapshot::Snapshot;
pub use write::WriteTxn;

use crate::store::{Error, PageId, PageStore, Result};
use node::Node;

/// Reads a node. `level` is the level its parent expects, or `None` for a root.
///
/// Checking that each step goes down exactly one level also guarantees that a
/// damaged tree cannot send us around in circles.
async fn load<S: PageStore>(store: &S, id: PageId, level: Option<u8>) -> Result<Node> {
    let mut pages = store.read(&[id]).await?;
    let node = Node::open(pages.pop().ok_or(Error::PageNotFound(id))?)?;
    if level.is_some_and(|level| level != node.level()) {
        return Err(Error::CorruptPage("child is at the wrong level"));
    }
    Ok(node)
}

/// Finds `key` in the stored subtree under `id`. `level` is as for `load`.
async fn lookup<S: PageStore>(
    store: &S,
    mut id: PageId,
    mut level: Option<u8>,
    key: &[u8],
) -> Result<Option<Vec<u8>>> {
    loop {
        match load(store, id, level).await? {
            Node::Leaf(leaf) => {
                let found = leaf.search(key).ok();
                return Ok(found.map(|index| leaf.get(index).1.to_vec()));
            }
            Node::Internal(node) => {
                level = Some(node.level() - 1);
                id = node.get(node.search(key)).1.page;
            }
        }
    }
}
