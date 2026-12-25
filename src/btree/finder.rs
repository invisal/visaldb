use super::{
    find, load, load_value,
    node::{Internal, Leaf, Node},
};
use crate::store::{PageId, PageStore, Result};

/// Remembers where the last key was found. The next one is often close to it, as with the rows
/// that an index finds, and then there is no need to begin at the top of the tree again.
///
/// It is for one tree: a finder that comes from another one begins at the top. As a stored page
/// never changes while its tree is in use, what is remembered cannot be out of date.
#[derive(Default)]
pub struct Finder {
    root: Option<PageId>,
    /// The node above the last leaf, for keys from `start` to before `end`.
    parent: Option<Internal>,
    start: Vec<u8>,
    end: Option<Vec<u8>>,
    leaf: Option<(PageId, Leaf)>,
}

impl Finder {
    /// Finds `key` in the stored tree under `root`, and passes its value to `decode`.
    pub(super) async fn read<T, S: PageStore>(
        &mut self,
        store: &S,
        root: PageId,
        key: &[u8],
        decode: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        let is_near = self.root == Some(root)
            && self.start.as_slice() <= key
            && self.end.as_ref().is_none_or(|end| key < end.as_slice());
        if !is_near {
            self.root = None; // In case this fails.
            self.go_down(store, root, key).await?;
            self.root = Some(root);
        }
        let Some(parent) = &self.parent else {
            // The whole tree is one leaf.
            return match find(store, root, None, key).await? {
                Some(found) => decode(&load_value(store, found.value()).await?).map(Some),
                None => Ok(None),
            };
        };
        let page = parent.view().page(parent.view().search(key));
        if self.leaf.as_ref().is_none_or(|(last, _)| *last != page)
            && let Node::Leaf(leaf) = load(store, page, Some(0)).await?
        {
            self.leaf = Some((page, leaf));
        }
        let Some((_, leaf)) = &self.leaf else {
            return Ok(None); // `load` made sure that it is a leaf.
        };
        let Ok(index) = leaf.view().search(key) else {
            return Ok(None);
        };
        let value = load_value(store, leaf.view().get(index).1).await?;
        decode(&value).map(Some)
    }

    /// Goes from the top to the node above the leaf that can have `key`.
    async fn go_down<S: PageStore>(&mut self, store: &S, root: PageId, key: &[u8]) -> Result<()> {
        (self.parent, self.leaf, self.end) = (None, None, None);
        self.start.clear();
        let (mut id, mut level) = (root, None);
        while let Node::Internal(node) = load(store, id, level).await? {
            let children = node.view();
            if children.level() == 1 {
                self.parent = Some(node);
                break;
            }
            let index = children.search(key);
            // The first child can have smaller keys than the node says.
            if index > 0 {
                self.start.clear();
                self.start.extend_from_slice(children.get(index).0);
            }
            if index + 1 < children.len() {
                self.end = Some(children.get(index + 1).0.to_vec());
            }
            (id, level) = (children.page(index), Some(children.level() - 1));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        btree::{Snapshot, WriteTxn},
        store::{MAIN_BRANCH, MemoryStore},
        test_util::{Random, run},
    };

    #[test]
    fn finds_the_same_as_from_the_top() {
        let store = MemoryStore::new();
        let mut random = Random(3);
        let key = |number: usize| [&(number as u32).to_be_bytes()[..], &[7; 40]].concat();
        for count in [0, 1, 20, 3_000, 40_000] {
            let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
            for number in (0..count).filter(|number| number % 3 > 0) {
                // Some are too long for a leaf.
                let length = if number % 50 == 1 { 5_000 } else { 30 };
                run(txn.put(&key(number), &vec![number as u8; length])).unwrap();
            }
            run(txn.commit()).unwrap();
            let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
            let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
            let mut finders = [Finder::default(), Finder::default()];
            let mut near = 0;
            for step in 0..4_000 {
                if step == 2_000 {
                    // From now on, the transaction has a tree of its own.
                    run(txn.put(&key(near), b"new")).unwrap();
                    run(txn.delete(&key(near + 1))).unwrap();
                }
                near = match random.below(4) {
                    0 => random.below(count + 5),
                    _ => (near + random.below(40)).saturating_sub(15),
                };
                let key = key(near);
                let copy = |value: &[u8]| Ok(value.to_vec());
                let [first, second] = &mut finders;
                let found = run(snapshot.read_near(first, &key, copy)).unwrap();
                assert_eq!(found, run(snapshot.get(&key)).unwrap());
                let found = run(txn.read_near(second, &key, copy)).unwrap();
                assert_eq!(found, run(txn.get(&key)).unwrap());
            }
        }
    }
}
