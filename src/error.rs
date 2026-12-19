use std::{fmt, io};

use crate::store::{PageId, Version};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    PageNotFound(PageId),
    BranchNotFound(String),
    BranchExists(String),
    /// The main branch cannot be deleted.
    DeleteMainBranch,
    /// There is no space to store another branch.
    BranchTableFull,
    Conflict {
        expected: Version,
        actual: Version,
    },
    /// The transaction was open for longer than its time limit.
    TransactionExpired,
    InvalidCommit(&'static str),
    CorruptPage(&'static str),
    CorruptRow(&'static str),
    CorruptKey(&'static str),
    /// The key has this many bytes, more than the B-tree allows.
    KeyTooLarge(usize),
    /// Only one GC can run at a time.
    GcRunning,
    /// A row with this primary key is already in the table with this name.
    DuplicateKey(String),
    /// Another row has the same values in the unique index with this name.
    DuplicateValue(String),
    ColumnNotFound(String),
    /// The value does not fit the type of the column with this name.
    WrongType(String),
    /// The column with this name cannot be NULL.
    NullNotAllowed(String),
    WrongValueCount {
        expected: usize,
        found: usize,
    },
    TableNotFound(String),
    TableExists(String),
    IndexNotFound(String),
    IndexExists(String),
    /// A table or index definition that is not allowed, with the reason.
    InvalidTable(String),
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
            Error::CorruptRow(reason) => write!(f, "corrupt row: {reason}"),
            Error::CorruptKey(reason) => write!(f, "corrupt key: {reason}"),
            Error::KeyTooLarge(size) => write!(f, "key of {size} bytes is too large"),
            Error::DeleteMainBranch => f.write_str("the main branch cannot be deleted"),
            Error::DuplicateKey(table) => {
                write!(f, "table {table:?} already has a row with this primary key")
            }
            Error::DuplicateValue(index) => {
                write!(
                    f,
                    "another row has the same value in unique index {index:?}"
                )
            }
            Error::ColumnNotFound(name) => write!(f, "column {name:?} not found"),
            Error::WrongType(column) => write!(f, "wrong type for column {column:?}"),
            Error::NullNotAllowed(column) => write!(f, "column {column:?} cannot be NULL"),
            Error::WrongValueCount { expected, found } => {
                write!(f, "expected {expected} values, found {found}")
            }
            Error::TableNotFound(name) => write!(f, "table {name:?} not found"),
            Error::TableExists(name) => write!(f, "table {name:?} already exists"),
            Error::IndexNotFound(name) => write!(f, "index {name:?} not found"),
            Error::IndexExists(name) => write!(f, "index {name:?} already exists"),
            Error::InvalidTable(reason) => write!(f, "invalid table: {reason}"),
            Error::TransactionExpired => f.write_str("the transaction was open for too long"),
            Error::GcRunning => f.write_str("GC is already running"),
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
