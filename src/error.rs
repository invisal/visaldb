use crate::{interrupt::Cause, relational::Type};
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
    /// COPY changed more in one transaction than should be in memory.
    TransactionTooLarge,
    /// A statement kept more rows in memory than this many bytes, see `crate::memory`.
    StatementMemory(u64),
    /// An earlier statement of the transaction failed, so it can only be rolled back.
    TransactionFailed,
    /// BEGIN inside a transaction.
    TransactionOpen,
    /// COMMIT or ROLLBACK without a transaction.
    NoTransaction,
    InvalidCommit(&'static str),
    CorruptPage(&'static str),
    CorruptRow(&'static str),
    CorruptKey(&'static str),
    /// A newer version of this program has stored something in the branch that this one does
    /// not know. If it can still be read, only changing it fails.
    NewerFormat {
        can_read: bool,
    },
    /// A newer version has stored something in the definition of the table, view or sequence
    /// with this name that must be known to use it.
    NewerDefinition(String),
    /// An object in S3 is damaged, from another database, or made by a newer version.
    CorruptObject(&'static str),
    /// The key has this many bytes, more than the B-tree allows.
    KeyTooLarge(usize),
    /// Only one GC can run at a time.
    GcRunning,
    /// A subquery that stands for one value returned more than one row.
    TooManyRows,
    /// ON CONFLICT DO UPDATE found a row that the same statement added or changed.
    ChangedTwice,
    /// The table with this name has no unique index as ON CONFLICT says.
    NoUniqueIndex(String),
    /// A text that should be converted is not a value of the type.
    InvalidText {
        text: String,
        expected: Type,
    },
    /// The rows that start at this line of the data of COPY have a mistake.
    InCopy {
        line: u64,
        error: Box<Error>,
    },
    /// The column with this name had the highest possible number.
    NoNumbersLeft(String),
    /// A row with this primary key is already in the table with this name.
    DuplicateKey(String),
    /// Another row has the same values in the unique index with this name.
    DuplicateValue(String),
    /// A row needs a parent that does not exist.
    MissingParent {
        foreign_key: String,
        parent: String,
    },
    /// A condition of the table is false for a row.
    CheckFailed {
        check: String,
        table: String,
    },
    /// Rows of the other table need a row that was deleted or changed.
    StillReferenced {
        foreign_key: String,
        child: String,
    },
    /// A table or index cannot be dropped, as this foreign key needs it.
    StillNeeded {
        name: String,
        foreign_key: String,
    },
    /// A function cannot be dropped, or a column not be dropped or get another type, as this
    /// trigger needs it.
    NeededByTrigger {
        name: String,
        trigger: String,
        table: String,
    },
    ColumnNotFound(String),
    /// The value does not fit the type of the column with this name.
    WrongType(String),
    /// The text has more characters than the column allows.
    TextTooLong {
        column: String,
        max: u32,
    },
    /// The number has too many digits before the point.
    NumberTooLarge {
        column: String,
        /// The type of the column.
        allowed: String,
    },
    /// The column with this name cannot be NULL.
    /// A new row of a time series has a time that the table does not keep any more. This
    /// is the whole message.
    RowTooOld(String),
    NullNotAllowed(String),
    WrongValueCount {
        expected: usize,
        found: usize,
    },
    TableNotFound(String),
    ViewNotFound(String),
    SequenceNotFound(String),
    SequenceExists(String),
    TableExists(String),
    ColumnExists(String),
    IndexNotFound(String),
    IndexExists(String),
    ConstraintNotFound(String),
    FunctionNotFound(String),
    FunctionExists(String),
    TriggerNotFound {
        trigger: String,
        table: String,
    },
    TriggerExists {
        trigger: String,
        table: String,
    },
    /// A table or index definition that is not allowed, with the reason.
    InvalidTable(String),
    /// The text is not valid SQL.
    Syntax(String),
    /// Valid SQL, but this part of it does not work here.
    Unsupported(String),
    /// The statement makes no sense, for example because types do not match.
    InvalidQuery(String),
    /// RAISE EXCEPTION in the function of a trigger.
    Raised(Box<Raised>),
    /// The trigger with this name ran inside of too many others.
    TooManyTriggers(String),
    /// A trigger has changed a row of the table with this name that the statement was about to
    /// change.
    ChangedByTrigger(String),
    /// A calculation in a statement has no result.
    Calculation(&'static str),
    WrongParameterCount {
        expected: usize,
        found: usize,
    },
    Io(io::Error),
    /// Whoever saved this change together with others was interrupted. It may be saved or not.
    CommitUnknown,
    /// The statement was stopped before its end, so it changed nothing.
    Canceled(Cause),
    /// Another server has opened the database since, and only it can change it now.
    TakenOver,
    /// The level of the user does not let them do this, such as change something as a reader.
    NotAllowed(String),
    /// A setting that the store cannot work with.
    InvalidSetting(String),
    /// So many bytes of changes are only in the local log, which is the most that
    /// `flush_limit` allows, and the storage did not take them, for this reason. Nothing was
    /// saved.
    FlushLimit {
        waiting: u64,
        reason: String,
    },
}

/// What RAISE says in a function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raised {
    pub severity: Severity,
    /// The SQLSTATE, which has 5 characters.
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
    pub hint: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Debug,
    Log,
    Info,
    Notice,
    Warning,
    Error,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Severity::Debug => "DEBUG",
            Severity::Log => "LOG",
            Severity::Info => "INFO",
            Severity::Notice => "NOTICE",
            Severity::Warning => "WARNING",
            Severity::Error => "ERROR",
        })
    }
}

impl Raised {
    pub(crate) fn new(code: &str, message: &str) -> Self {
        Self {
            severity: Severity::Error,
            code: code.to_owned(),
            message: message.to_owned(),
            detail: None,
            hint: None,
        }
    }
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
            Error::TransactionFailed => {
                f.write_str("the transaction has failed and can only be rolled back")
            }
            Error::TransactionOpen => f.write_str("there is already an open transaction"),
            Error::NoTransaction => f.write_str("there is no open transaction"),
            Error::InvalidCommit(reason) => write!(f, "invalid commit: {reason}"),
            Error::CorruptPage(reason) => write!(f, "corrupt page: {reason}"),
            Error::CorruptRow(reason) => write!(f, "corrupt row: {reason}"),
            Error::CorruptKey(reason) => write!(f, "corrupt key: {reason}"),
            Error::NewerDefinition(name) => write!(
                f,
                "{name:?} uses a feature of a newer version of visaldb, which is needed to open it"
            ),
            Error::NewerFormat { can_read: false } => f.write_str(
                "the branch was changed by a newer version of visaldb, which is needed to read it",
            ),
            Error::NewerFormat { can_read: true } => f.write_str(
                "the branch was changed by a newer version of visaldb, so this one can only \
                 read it",
            ),
            Error::CorruptObject(reason) => write!(f, "corrupt object: {reason}"),
            Error::KeyTooLarge(size) => write!(f, "key of {size} bytes is too large"),
            Error::ChangedTwice => {
                f.write_str("ON CONFLICT DO UPDATE cannot change the same row twice")
            }
            Error::NoUniqueIndex(table) => write!(
                f,
                "table {table:?} has no unique index or primary key as ON CONFLICT says"
            ),
            Error::TooManyRows => {
                f.write_str("a subquery that is used as a value returned more than one row")
            }
            Error::InvalidText { text, expected } => {
                // It can be a large JSON.
                match text.char_indices().nth(100) {
                    Some((end, _)) => write!(f, "{:?}...", &text[..end])?,
                    None => write!(f, "{text:?}")?,
                }
                write!(f, " is not a valid {expected}")
            }
            Error::InCopy { line, error } => write!(f, "line {line}: {error}"),
            Error::NoNumbersLeft(column) => write!(f, "no numbers left for column {column:?}"),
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
            Error::MissingParent {
                foreign_key,
                parent,
            } => write!(
                f,
                "foreign key {foreign_key:?}: table {parent:?} has no row with these values"
            ),
            Error::CheckFailed { check, table } => {
                write!(f, "a row of table {table:?} breaks its check {check:?}")
            }
            Error::StillReferenced { foreign_key, child } => write!(
                f,
                "foreign key {foreign_key:?}: rows of table {child:?} still need this row"
            ),
            Error::StillNeeded { name, foreign_key } => {
                write!(f, "{name:?} is still needed by foreign key {foreign_key:?}")
            }
            Error::ColumnNotFound(name) => write!(f, "column {name:?} not found"),
            Error::WrongType(column) => write!(f, "wrong type for column {column:?}"),
            Error::TextTooLong { column, max } => {
                write!(
                    f,
                    "text for column {column:?} has more than {max} characters"
                )
            }
            Error::RowTooOld(reason) => write!(f, "{reason}"),
            Error::NumberTooLarge { column, allowed } => {
                write!(
                    f,
                    "a number does not fit into column {column:?} of type {allowed}"
                )
            }
            Error::NullNotAllowed(column) => write!(f, "column {column:?} cannot be NULL"),
            Error::WrongValueCount { expected, found } => {
                write!(f, "expected {expected} values, found {found}")
            }
            Error::SequenceNotFound(name) => write!(f, "sequence {name:?} not found"),
            Error::SequenceExists(name) => write!(f, "sequence {name:?} already exists"),
            Error::ViewNotFound(name) => write!(f, "view {name:?} not found"),
            Error::TableNotFound(name) => write!(f, "table {name:?} not found"),
            Error::TableExists(name) => write!(f, "table {name:?} already exists"),
            Error::ColumnExists(name) => write!(f, "column {name:?} already exists"),
            Error::IndexNotFound(name) => write!(f, "index {name:?} not found"),
            Error::IndexExists(name) => write!(f, "index {name:?} already exists"),
            Error::ConstraintNotFound(name) => write!(f, "constraint {name:?} not found"),
            Error::NeededByTrigger {
                name,
                trigger,
                table,
            } => write!(
                f,
                "{name:?} is still needed by trigger {trigger:?} of table {table:?}"
            ),
            Error::FunctionNotFound(name) => write!(f, "function {name:?} not found"),
            Error::FunctionExists(name) => write!(f, "function {name:?} already exists"),
            Error::TriggerNotFound { trigger, table } => {
                write!(f, "trigger {trigger:?} of table {table:?} not found")
            }
            Error::TriggerExists { trigger, table } => {
                write!(f, "trigger {trigger:?} of table {table:?} already exists")
            }
            Error::InvalidTable(reason) => write!(f, "invalid table: {reason}"),
            Error::TransactionTooLarge => {
                f.write_str("this changes too much for one transaction, so copy fewer rows at once")
            }
            Error::StatementMemory(limit) => write!(
                f,
                "this statement needs more than {} MB of memory for its rows, which is the most \
                 that \"statement_memory\" allows, so ask for fewer rows at once",
                limit >> 20
            ),
            Error::TransactionExpired => f.write_str("the transaction was open for too long"),
            Error::GcRunning => f.write_str("GC is already running"),
            Error::BranchTableFull => f.write_str("no space for another branch"),
            Error::Syntax(reason) => write!(f, "invalid SQL: {reason}"),
            Error::Unsupported(what) => write!(f, "not supported: {what}"),
            Error::InvalidQuery(reason) => write!(f, "invalid query: {reason}"),
            Error::Raised(raised) => f.write_str(&raised.message),
            Error::TooManyTriggers(name) => write!(
                f,
                "too many triggers run inside of each other, up to {name:?}, which may be the \
                 cause of itself"
            ),
            Error::ChangedByTrigger(table) => write!(
                f,
                "a trigger has already changed or deleted a row of table {table:?} that the \
                 statement was about to change"
            ),
            Error::Calculation(reason) => f.write_str(reason),
            Error::WrongParameterCount { expected, found } => {
                write!(f, "expected {expected} parameters, found {found}")
            }
            Error::Io(error) => write!(f, "I/O error: {error}"),
            Error::Canceled(Cause::Request) => {
                f.write_str("canceling statement due to user request")
            }
            Error::Canceled(Cause::Timeout) => {
                f.write_str("canceling statement due to statement timeout")
            }
            Error::TakenOver => {
                f.write_str("another server has taken over this database, so it cannot change here")
            }
            Error::CommitUnknown => {
                f.write_str("saving was interrupted, so the change may be saved or not")
            }
            Error::NotAllowed(reason) => f.write_str(reason),
            Error::InvalidSetting(reason) => write!(f, "invalid setting: {reason}"),
            Error::FlushLimit { waiting, reason } => write!(
                f,
                "{} MB of changes wait for the storage, which is the most that \"flush_limit\" \
                 allows, and it does not take them: {reason}",
                waiting >> 20
            ),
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
