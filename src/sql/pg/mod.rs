//! What tools for PostgreSQL ask the database about itself: the tables of `pg_catalog`, and
//! the functions that read them, such as `format_type` and `pg_get_constraintdef`.
//!
//! A statement that uses one of them reads the definitions of everything before it runs,
//! into a [`catalog::Snapshot`], as the size functions do. Its tables and functions are made
//! from that.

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
}

impl Default for Session {
    fn default() -> Self {
        Self {
            database: "visaldb".to_owned(),
            user: "visaldb".to_owned(),
        }
    }
}
