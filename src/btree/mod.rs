//! A copy-on-write B-tree of byte keys and values, stored in a `PageStore`.

mod node;
mod snapshot;
mod write;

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
