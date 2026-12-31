//! The boundary between compute (B-tree, SQL) and storage (memory, or segments in a directory
//! or in S3).

mod cache;
mod dir;
mod memory;
mod object;
mod page;
pub(crate) mod s3;
mod space;

pub use cache::{Cache, CacheUsage, Pool};
pub use dir::DirObjects;
pub use memory::MemoryStore;
pub use object::{MemoryObjects, ObjectStore, Put, Requests};
pub use page::{PAGE_SIZE, Page, PageId};
pub use s3::{
    DiskCache, Durability, LocalLog, MIN_RETENTION, Moment, PIECE, S3Options, S3Store, Status,
};
pub use space::{Gc, PinnedRoot};

use std::{
    collections::{HashMap, HashSet},
    future::Future,
};

pub use crate::error::{Error, Result};

/// The branch that exists in every new store.
pub const MAIN_BRANCH: &str = "main";

/// Increases by one with every commit to a branch. Versions on different
/// branches are unrelated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version(pub u64);

/// The state of a branch at one version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Root {
    pub version: Version,
    /// Top page of the tree, or `None` when the tree is empty.
    pub page: Option<PageId>,
}

/// Everything one write transaction changes, applied all or nothing.
#[derive(Debug)]
pub struct Commit {
    /// The branch root this transaction started from. The version alone is not
    /// enough, as a deleted branch can be created again with the same name.
    pub base: Root,
    /// Top page of the new tree, or `None` when the tree is now empty.
    pub root: Option<PageId>,
    /// New pages. Their IDs must come from [`PageStore::allocate`].
    /// The new tree must use all of them, as GC frees any others.
    pub pages: Vec<(PageId, Page)>,
    /// The page that a new one was made from, if any. Only a hint: a store can save the
    /// difference to it. The new page is on the left.
    pub made_from: HashMap<PageId, PageId>,
    /// Pages of the tree of `base` that the new tree does not have. This is not a hint: a store
    /// may stop saving them. Some can be left out.
    pub replaced: Vec<PageId>,
}

/// A commit that [`PageStore::write_commit`] wrote, for [`PageStore::sync_commit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Written(pub(crate) u64);

impl Written {
    /// It was safe when it was written.
    pub const SAVED: Self = Self(0);
    /// All that are written. Waiting for this never fails because of one of them: after it,
    /// each of them is safe or lost.
    pub const ALL: Self = Self(u64::MAX);
}

/// Goes back to an earlier state of a branch.
#[derive(Clone, Copy, Debug)]
pub struct Restore<'a> {
    /// The branch whose state it is. For a new branch, this one may be deleted by now.
    pub from: &'a str,
    /// In milliseconds since 1970, in UTC.
    pub time: u64,
    pub to: RestoreTo<'a>,
}

/// Where the state goes.
#[derive(Clone, Copy, Debug)]
pub enum RestoreTo<'a> {
    /// Into a new branch with this name.
    New(&'a str),
    /// Into the same branch, whose state of now goes into a new branch with this name, if there
    /// is one. Both happen in one step.
    Same { keeping: Option<&'a str> },
}

pub trait PageStore: Send + Sync {
    /// Returns the names of all branches, sorted.
    fn branches(&self) -> impl Future<Output = Result<Vec<String>>> + Send;

    /// Brings back the state that a branch had at a time, and returns the time of the newest
    /// change that this state has, which can be a little earlier. Copies no pages.
    ///
    /// Open transactions of a branch that this changes can no longer commit.
    fn restore(&self, restore: Restore<'_>) -> impl Future<Output = Result<u64>> + Send;

    /// Returns the latest committed root of `branch`. GC keeps its pages until
    /// the returned value is dropped.
    fn root(&self, branch: &str) -> impl Future<Output = Result<PinnedRoot>> + Send;

    /// Creates branch `name` at the latest root of `from`. Copies no pages.
    fn create_branch(&self, name: &str, from: &str) -> impl Future<Output = Result<Root>> + Send;

    /// Deletes a branch other than main. Its pages stay until GC frees them, so
    /// open snapshots still work. Open transactions can no longer commit.
    fn delete_branch(&self, name: &str) -> impl Future<Output = Result<()>> + Send;

    /// Reserves page IDs. Each number in `runs` asks for that many consecutive
    /// IDs, and the result has the first ID of each run.
    ///
    /// IDs are unique across all branches. An ID is handed out again only after
    /// GC has freed its page, or if the commit it was reserved for failed.
    fn allocate(&self, runs: &[u64]) -> impl Future<Output = Result<Vec<PageId>>> + Send;

    /// Returns the pages in the same order as `ids`.
    fn read(&self, ids: &[PageId]) -> impl Future<Output = Result<Vec<Page>>> + Send;

    /// Like `read`, for a single page.
    fn read_one(&self, id: PageId) -> impl Future<Output = Result<Page>> + Send {
        async move {
            let mut pages = self.read(&[id]).await?;
            pages.pop().ok_or(Error::PageNotFound(id))
        }
    }

    /// Stores the pages and moves `branch` to the new root in one atomic step.
    /// Returns the new root, whose version is one higher than `commit.base`.
    ///
    /// Fails with [`Error::Conflict`], changing nothing, if the latest root
    /// of `branch` is no longer `commit.base`.
    fn commit(&self, branch: &str, commit: Commit) -> impl Future<Output = Result<Root>> + Send;

    /// The first step of [`commit`](Self::commit): it returns once the commit is written, which
    /// can be before it is safe. Until [`sync_commit`](Self::sync_commit) has returned for it,
    /// the commit does not count: [`root`](Self::root) does not return it, and a crash can lose
    /// it. Only [`newest_root`](Self::newest_root) returns it, so that the next commit can be
    /// written after it while this one waits for the disk.
    ///
    /// A store that has no faster way saves the commit here.
    fn write_commit(
        &self,
        branch: &str,
        commit: Commit,
    ) -> impl Future<Output = Result<(Root, Written)>> + Send {
        async move { Ok((self.commit(branch, commit).await?, Written::SAVED)) }
    }

    /// The second step: waits until the commit is safe, and all that were written before it.
    /// If it fails, the commit may be saved or not, as with [`Error::CommitUnknown`].
    fn sync_commit(&self, _written: Written) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Like [`root`](Self::root), but with the commits that are written and not safe yet. Only
    /// for what is written after them, and so is never safe before them.
    fn newest_root(&self, branch: &str) -> impl Future<Output = Result<PinnedRoot>> + Send {
        self.root(branch)
    }

    /// Returns how many pages are not free. This includes garbage, which is only
    /// free after a GC.
    fn used_pages(&self) -> impl Future<Output = Result<u64>> + Send;

    /// Begins a GC, and returns the roots of all trees that must be kept. The
    /// store does not know what is in a page, so the caller has to find every
    /// page reachable from them. Other operations can continue meanwhile.
    fn begin_gc(&self) -> impl Future<Output = Result<Gc>> + Send;

    /// Frees all pages that are not in `live`, except those written since the
    /// GC began. Returns the number of pages freed.
    fn finish_gc(&self, gc: Gc, live: &HashSet<PageId>)
    -> impl Future<Output = Result<u64>> + Send;
}
