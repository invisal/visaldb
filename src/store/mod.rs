//! The boundary between compute (B-tree, SQL) and storage (memory, file, S3).

mod file;
mod memory;
mod page;

pub use file::FileStore;
pub use memory::MemoryStore;
pub use page::{PAGE_SIZE, Page, PageId};

use std::{fmt, future::Future, io};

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
    /// The branch version this transaction started from.
    pub base: Version,
    /// Top page of the new tree, or `None` when the tree is now empty.
    pub root: Option<PageId>,
    /// New pages. Their IDs must come from [`PageStore::allocate`].
    pub pages: Vec<(PageId, Page)>,
}

pub trait PageStore: Send + Sync {
    /// Returns the latest committed root of `branch`.
    fn root(&self, branch: &str) -> impl Future<Output = Result<Root>> + Send;

    /// Creates branch `name` at the latest root of `from`. Copies no pages.
    fn create_branch(&self, name: &str, from: &str) -> impl Future<Output = Result<Root>> + Send;

    /// Reserves `count` consecutive page IDs and returns the first.
    ///
    /// IDs are unique across all branches and never handed out twice. IDs
    /// reserved by a transaction that fails are simply wasted.
    fn allocate(&self, count: u64) -> impl Future<Output = Result<PageId>> + Send;

    /// Returns the pages in the same order as `ids`.
    fn read(&self, ids: &[PageId]) -> impl Future<Output = Result<Vec<Page>>> + Send;

    /// Stores the pages and moves `branch` to the new root in one atomic step.
    /// Returns the new root, whose version is `commit.base + 1`.
    ///
    /// Fails with [`Error::Conflict`], changing nothing, if the latest version
    /// of `branch` is no longer `commit.base`.
    fn commit(&self, branch: &str, commit: Commit) -> impl Future<Output = Result<Root>> + Send;
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    PageNotFound(PageId),
    BranchNotFound(String),
    BranchExists(String),
    /// There is no space to store another branch.
    BranchTableFull,
    Conflict {
        expected: Version,
        actual: Version,
    },
    InvalidCommit(&'static str),
    CorruptPage(&'static str),
    /// The key has this many bytes, more than the B-tree allows.
    KeyTooLarge(usize),
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::PageNotFound(id) => write!(f, "page {} not found", id.0),
            Error::BranchNotFound(name) => write!(f, "branch {name:?} not found"),
            Error::BranchExists(name) => write!(f, "branch {name:?} already exists"),
            Error::Conflict { expected, actual } => write!(
                f,
                "commit conflict: expected version {}, found {}",
                expected.0, actual.0
            ),
            Error::InvalidCommit(reason) => write!(f, "invalid commit: {reason}"),
            Error::CorruptPage(reason) => write!(f, "corrupt page: {reason}"),
            Error::KeyTooLarge(size) => write!(f, "key of {size} bytes is too large"),
            Error::BranchTableFull => f.write_str("no space for another branch"),
            Error::Io(error) => write!(f, "I/O error: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Error::Io(error)
    }
}
