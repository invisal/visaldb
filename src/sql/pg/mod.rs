//! What tools for PostgreSQL ask the database about itself: the tables of `pg_catalog`, and
//! the functions that read them, such as `format_type` and `pg_get_constraintdef`.
//!
//! A statement that uses one of them reads the definitions of everything before it runs,
//! into a [`catalog::Snapshot`], as the size functions do. Its tables and functions are made
//! from that.

use std::{fmt::Debug, net::SocketAddr, time::SystemTime};

pub mod catalog;
pub mod functions;
pub mod types;

pub use catalog::{function_definition, trigger_definition};

/// The version of PostgreSQL that this is like, which clients choose their queries by. The
/// columns of the catalog are those of this version, in `columns.txt`: `psql` asks a 16 for
/// `daticulocale`, which 17 calls `datlocale`.
pub const SERVER_VERSION: &str = "17.6";
pub const SERVER_VERSION_NUMBER: &str = "170006";

/// Who is connected to which database, for `current_database()`, `session_user` and the
/// catalog.
#[derive(Clone, Debug)]
pub struct Session {
    pub database: String,
    pub user: String,
    /// What `pg_backend_pid()` returns.
    pub pid: i32,
    /// Everyone who is connected, for `pg_stat_activity`. Without it, that has no rows.
    pub activities: Option<&'static dyn Activities>,
}

/// Who is connected to a server.
pub trait Activities: Debug + Send + Sync {
    fn list(&self) -> Vec<Activity>;

    /// Stops the statement that a client runs, and with `ends` also ends the client. Returns
    /// false if there is no such client. It can take a moment after this returns.
    fn stop(&self, pid: i32, ends: bool) -> bool;
}

/// What one client of a server does.
#[derive(Clone, Debug)]
pub struct Activity {
    pub pid: i32,
    pub database: String,
    pub user: String,
    pub application: String,
    pub address: SocketAddr,
    pub state: ActivityState,
    /// The one that runs, or the last one.
    pub statement: String,
    pub connected: SystemTime,
    /// When the open transaction began.
    pub transaction: Option<SystemTime>,
    /// When the statement began.
    pub began: Option<SystemTime>,
    /// Since when it is in this state.
    pub changed: SystemTime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityState {
    /// A statement runs.
    Active,
    Idle,
    /// A transaction is open, and no statement runs.
    InTransaction,
    /// The same, but it has failed.
    InFailedTransaction,
}

impl ActivityState {
    /// As PostgreSQL calls it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Idle => "idle",
            Self::InTransaction => "idle in transaction",
            Self::InFailedTransaction => "idle in transaction (aborted)",
        }
    }
}

impl Default for Session {
    fn default() -> Self {
        Self {
            database: "visaldb".to_owned(),
            user: "visaldb".to_owned(),
            pid: 1,
            activities: None,
        }
    }
}
