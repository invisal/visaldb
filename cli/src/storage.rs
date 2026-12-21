//! Where a database is: in a file, or in S3.

use std::collections::HashSet;

use visaldb::{
    Result,
    store::{Commit, FileStore, Gc, Page, PageId, PageStore, PinnedRoot, Restore, Root, S3Store},
};
use visaldb_s3::S3Objects;

pub enum Storage {
    File(FileStore),
    S3(Box<S3Store<S3Objects>>),
}

impl Storage {
    pub fn s3(&self) -> Option<&S3Store<S3Objects>> {
        match self {
            Self::File(_) => None,
            Self::S3(store) => Some(store),
        }
    }

    /// Whether another server has the database now, so that this one must not use it.
    pub fn is_taken_over(&self) -> bool {
        self.s3().is_some_and(S3Store::is_taken_over)
    }
}

/// Calls the same function of the store that it is.
macro_rules! forward {
    ($self:ident.$function:ident($($argument:expr),*)) => {
        match $self {
            Self::File(store) => store.$function($($argument),*).await,
            Self::S3(store) => store.$function($($argument),*).await,
        }
    };
}

impl PageStore for Storage {
    async fn branches(&self) -> Result<Vec<String>> {
        forward!(self.branches())
    }

    async fn restore(&self, restore: Restore<'_>) -> Result<u64> {
        forward!(self.restore(restore))
    }

    async fn root(&self, branch: &str) -> Result<PinnedRoot> {
        forward!(self.root(branch))
    }

    async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
        forward!(self.create_branch(name, from))
    }

    async fn delete_branch(&self, name: &str) -> Result<()> {
        forward!(self.delete_branch(name))
    }

    async fn allocate(&self, runs: &[u64]) -> Result<Vec<PageId>> {
        forward!(self.allocate(runs))
    }

    async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        forward!(self.read(ids))
    }

    async fn read_one(&self, id: PageId) -> Result<Page> {
        forward!(self.read_one(id))
    }

    async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
        forward!(self.commit(branch, commit))
    }

    async fn used_pages(&self) -> Result<u64> {
        forward!(self.used_pages())
    }

    async fn begin_gc(&self) -> Result<Gc> {
        forward!(self.begin_gc())
    }

    async fn finish_gc(&self, gc: Gc, live: &HashSet<PageId>) -> Result<u64> {
        forward!(self.finish_gc(gc, live))
    }
}
