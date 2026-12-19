use super::node::Node;
use crate::store::{Error, PageStore, Result, Root};

/// A read-only view of a branch at one version. Later commits do not affect it.
pub struct Snapshot<'a, S> {
    store: &'a S,
    root: Root,
}

impl<'a, S: PageStore> Snapshot<'a, S> {
    /// Opens the latest version of `branch`.
    pub async fn open(store: &'a S, branch: &str) -> Result<Self> {
        let root = store.root(branch).await?;
        Ok(Self { store, root })
    }

    pub async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(mut id) = self.root.page else {
            return Ok(None);
        };
        // Each step must go down exactly one level. This also guarantees that
        // a damaged tree cannot send us around in circles.
        let mut expected_level = None;
        loop {
            let page = self
                .store
                .read(&[id])
                .await?
                .pop()
                .ok_or(Error::PageNotFound(id))?;
            let node = Node::open(page)?;
            if expected_level.is_some_and(|level| level != node.level()) {
                return Err(Error::CorruptPage("child is at the wrong level"));
            }
            match node {
                Node::Leaf(leaf) => {
                    let found = leaf.search(key).ok();
                    return Ok(found.map(|index| leaf.get(index).1.to_vec()));
                }
                Node::Internal(node) => {
                    expected_level = Some(node.level() - 1);
                    id = node.get(node.search(key)).1.page;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        btree::node::{Child, InternalBuilder, LeafBuilder, Summary},
        store::{Commit, MAIN_BRANCH, MemoryStore, Page, PageId},
        test_util::run,
    };

    fn leaf(records: &[(&str, &str)]) -> Page {
        let mut builder = LeafBuilder::new();
        for (key, value) in records {
            assert!(builder.push(key.as_bytes(), value.as_bytes()));
        }
        builder.finish()
    }

    fn internal(level: u8, children: &[(&str, u64)]) -> Page {
        let mut builder = InternalBuilder::new(level);
        for (key, page) in children {
            // `get` does not look at the summary.
            let child = Child {
                page: PageId(*page),
                summary: Summary {
                    count: 0,
                    no_overflow: true,
                },
            };
            assert!(builder.push(key.as_bytes(), child));
        }
        builder.finish()
    }

    /// Commits `pages` to main. A page's ID is its index, counting every page
    /// committed so far, and the last one becomes the root.
    fn commit(store: &MemoryStore, pages: Vec<Page>) {
        let first = run(store.allocate(pages.len() as u64)).unwrap().0;
        let pages: Vec<_> = (first..).map(PageId).zip(pages).collect();
        let commit = Commit {
            base: run(store.root(MAIN_BRANCH)).unwrap().version,
            root: pages.last().map(|(id, _)| *id),
            pages,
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
                leaf(&[("ant", "0"), ("apple", "1")]),
                leaf(&[("banana", "2"), ("cherry", "3")]),
                leaf(&[("mango", "4")]),
                internal(1, &[("", 0), ("b", 1)]),
                internal(1, &[("", 2)]),
                internal(2, &[("", 3), ("m", 4)]),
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
        commit(&store, vec![leaf(&[("a", "old")])]);
        let before = open(&store);
        commit(&store, vec![leaf(&[("a", "new")])]);

        assert_eq!(get(&before, "a").as_deref(), Some("old"));
        assert_eq!(get(&open(&store), "a").as_deref(), Some("new"));
    }

    #[test]
    fn child_at_wrong_level_is_an_error() {
        let store = MemoryStore::new();
        // The root points to itself.
        commit(&store, vec![internal(1, &[("", 0)])]);
        assert!(matches!(
            run(open(&store).get(b"a")),
            Err(Error::CorruptPage(_))
        ));
    }
}
