use std::{
    collections::{HashMap, HashSet},
    sync::{RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use super::{Commit, Error, MAIN_BRANCH, Page, PageId, PageStore, Result, Root, Version};

/// Keeps everything in memory. Pages are never deleted, as there is no GC yet.
pub struct MemoryStore {
    state: RwLock<State>,
}

struct State {
    branches: HashMap<String, Root>,
    pages: HashMap<PageId, Page>,
    next_page_id: u64,
}

impl State {
    fn root(&self, branch: &str) -> Result<Root> {
        self.branches
            .get(branch)
            .copied()
            .ok_or_else(|| Error::BranchNotFound(branch.to_owned()))
    }
}

impl MemoryStore {
    pub fn new() -> Self {
        let empty = Root {
            version: Version(0),
            page: None,
        };
        Self {
            state: RwLock::new(State {
                branches: HashMap::from([(MAIN_BRANCH.to_owned(), empty)]),
                pages: HashMap::new(),
                next_page_id: 0,
            }),
        }
    }

    fn state(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().expect("store lock poisoned")
    }

    fn state_mut(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().expect("store lock poisoned")
    }
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PageStore for MemoryStore {
    async fn root(&self, branch: &str) -> Result<Root> {
        self.state().root(branch)
    }

    async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
        let mut state = self.state_mut();
        let root = state.root(from)?;
        if state.branches.contains_key(name) {
            return Err(Error::BranchExists(name.to_owned()));
        }
        state.branches.insert(name.to_owned(), root);
        Ok(root)
    }

    async fn allocate(&self, count: u64) -> Result<PageId> {
        let mut state = self.state_mut();
        let first = PageId(state.next_page_id);
        state.next_page_id += count;
        Ok(first)
    }

    async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        let state = self.state();
        ids.iter()
            .map(|id| state.pages.get(id).cloned().ok_or(Error::PageNotFound(*id)))
            .collect()
    }

    async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
        let mut state = self.state_mut();

        // Check everything first, so a failed commit changes nothing.
        let current = state.root(branch)?;
        if current.version != commit.base {
            return Err(Error::Conflict {
                expected: commit.base,
                actual: current.version,
            });
        }
        let mut new_ids = HashSet::new();
        for (id, _) in &commit.pages {
            if id.0 >= state.next_page_id {
                return Err(Error::InvalidCommit("page ID was never allocated"));
            }
            if state.pages.contains_key(id) || !new_ids.insert(*id) {
                return Err(Error::InvalidCommit("page ID is already used"));
            }
        }
        if let Some(id) = commit.root
            && !new_ids.contains(&id)
            && !state.pages.contains_key(&id)
        {
            return Err(Error::InvalidCommit("root page does not exist"));
        }

        let root = Root {
            version: Version(commit.base.0 + 1),
            page: commit.root,
        };
        state.pages.extend(commit.pages);
        state.branches.insert(branch.to_owned(), root);
        Ok(root)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        task::{Context, Poll, Waker},
    };

    use super::*;
    use crate::store::PAGE_SIZE;

    /// `MemoryStore` never waits, so its futures finish on the first poll.
    fn run<F: Future>(future: F) -> F::Output {
        match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("MemoryStore should never wait"),
        }
    }

    fn page(fill: u8) -> Page {
        Page::new(Box::new([fill; PAGE_SIZE]))
    }

    /// Commits a single new page as the root of `branch`.
    fn put(store: &MemoryStore, branch: &str, fill: u8) -> Root {
        let id = run(store.allocate(1)).unwrap();
        let base = run(store.root(branch)).unwrap().version;
        let commit = Commit {
            base,
            root: Some(id),
            pages: vec![(id, page(fill))],
        };
        run(store.commit(branch, commit)).unwrap()
    }

    fn read_root(store: &MemoryStore, root: Root) -> Page {
        run(store.read(&[root.page.unwrap()])).unwrap().remove(0)
    }

    #[test]
    fn new_store_has_empty_main() {
        let root = run(MemoryStore::new().root(MAIN_BRANCH)).unwrap();
        assert_eq!(root.version, Version(0));
        assert_eq!(root.page, None);
    }

    #[test]
    fn commit_moves_root_and_old_snapshot_stays_readable() {
        let store = MemoryStore::new();
        let v1 = put(&store, MAIN_BRANCH, 1);
        let v2 = put(&store, MAIN_BRANCH, 2);

        assert_eq!(v2.version, Version(2));
        assert_eq!(run(store.root(MAIN_BRANCH)).unwrap(), v2);
        assert_eq!(read_root(&store, v1), page(1));
        assert_eq!(read_root(&store, v2), page(2));
    }

    #[test]
    fn read_keeps_order_and_reports_missing_page() {
        let store = MemoryStore::new();
        let a = put(&store, MAIN_BRANCH, 1).page.unwrap();
        let b = put(&store, MAIN_BRANCH, 2).page.unwrap();

        assert_eq!(run(store.read(&[b, a])).unwrap(), [page(2), page(1)]);
        assert!(matches!(
            run(store.read(&[a, PageId(99)])),
            Err(Error::PageNotFound(PageId(99)))
        ));
    }

    #[test]
    fn allocated_ranges_do_not_overlap() {
        let store = MemoryStore::new();
        let first = run(store.allocate(10)).unwrap();
        let second = run(store.allocate(1)).unwrap();
        assert_eq!(second.0, first.0 + 10);
    }

    #[test]
    fn branches_share_pages_then_diverge() {
        let store = MemoryStore::new();
        let shared = put(&store, MAIN_BRANCH, 1);
        assert_eq!(
            run(store.create_branch("dev", MAIN_BRANCH)).unwrap(),
            shared
        );

        let dev = put(&store, "dev", 2);
        assert_eq!(run(store.root(MAIN_BRANCH)).unwrap(), shared);

        // Both branches commit from the same version without a conflict.
        let main = put(&store, MAIN_BRANCH, 3);
        assert_eq!(main.version, dev.version);
        assert_eq!(read_root(&store, dev), page(2));
        assert_eq!(read_root(&store, main), page(3));
    }

    #[test]
    fn branch_names_are_checked() {
        let store = MemoryStore::new();
        assert!(matches!(
            run(store.root("nope")),
            Err(Error::BranchNotFound(_))
        ));
        assert!(matches!(
            run(store.create_branch("dev", "nope")),
            Err(Error::BranchNotFound(_))
        ));
        assert!(matches!(
            run(store.create_branch(MAIN_BRANCH, MAIN_BRANCH)),
            Err(Error::BranchExists(_))
        ));
    }

    /// Runs a commit that must fail, and checks that it changed nothing.
    fn assert_rejected(store: &MemoryStore, commit: Commit) -> Error {
        let root = run(store.root(MAIN_BRANCH)).unwrap();
        let pages = store.state().pages.clone();
        let error = run(store.commit(MAIN_BRANCH, commit)).unwrap_err();
        assert_eq!(run(store.root(MAIN_BRANCH)).unwrap(), root);
        assert_eq!(store.state().pages, pages);
        error
    }

    #[test]
    fn stale_commit_conflicts_and_changes_nothing() {
        let store = MemoryStore::new();
        put(&store, MAIN_BRANCH, 1);
        let id = run(store.allocate(1)).unwrap();
        let error = assert_rejected(
            &store,
            Commit {
                base: Version(0),
                root: Some(id),
                pages: vec![(id, page(2))],
            },
        );
        assert!(matches!(
            error,
            Error::Conflict {
                expected: Version(0),
                actual: Version(1)
            }
        ));
    }

    #[test]
    fn invalid_commits_change_nothing() {
        let store = MemoryStore::new();
        let used = put(&store, MAIN_BRANCH, 1).page.unwrap();
        let free = run(store.allocate(1)).unwrap();
        let unallocated = PageId(free.0 + 1);

        // Each case includes a valid page first, to catch partial writes.
        let cases = [
            (free, vec![(free, page(2)), (used, page(2))]),
            (free, vec![(free, page(2)), (free, page(3))]),
            (free, vec![(free, page(2)), (unallocated, page(2))]),
            (unallocated, vec![(free, page(2))]),
        ];
        for (root, pages) in cases {
            let error = assert_rejected(
                &store,
                Commit {
                    base: Version(1),
                    root: Some(root),
                    pages,
                },
            );
            assert!(matches!(error, Error::InvalidCommit(_)));
        }
    }
}
