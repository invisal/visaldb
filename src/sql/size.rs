//! The functions for sizes, as in PostgreSQL: `pg_database_size`, `pg_table_size`,
//! `pg_indexes_size`, `pg_relation_size` and `pg_total_relation_size`.
//!
//! Each node of the tree knows how many pages are under each of its children, so a size
//! takes only a few pages to find, and never reads the rows. A statement that uses one finds
//! the sizes of all tables and indexes before it runs, as the arguments are names that are
//! only known when binding, which cannot read. A table or index is a range of keys of the one
//! tree, so its size is about right: it gets a part of the leaves that it shares with others,
//! and the internal nodes above it are not counted. The database is the whole tree, which
//! is exact.
//!
//! In a transaction, the sizes are those before its own changes.

use super::syntax::SizeFunction;
use crate::{
    Error, Result,
    btree::Reader,
    relational::{Table, encode_key, list_tables, prefix_range},
};

/// The sizes of everything, in bytes.
pub struct Sizes {
    database: u64,
    tables: Vec<TableSize>,
}

struct TableSize {
    name: String,
    /// Without its indexes, as `pg_table_size`.
    rows: u64,
    /// Each index, with its name.
    indexes: Vec<(String, u64)>,
}

impl Sizes {
    pub async fn measure(reader: &impl Reader) -> Result<Self> {
        let all = (std::ops::Bound::Unbounded, std::ops::Bound::Unbounded);
        let database = reader.size(&all).await?;
        let mut tables = Vec::new();
        for table in list_tables(reader).await? {
            tables.push(measure_table(reader, &table).await?);
        }
        Ok(Self { database, tables })
    }

    /// Returns the size of what `name` is, which is ignored for the database: a branch
    /// is one database.
    pub fn get(&self, function: SizeFunction, name: &str) -> Result<u64> {
        if function == SizeFunction::Database {
            return Ok(self.database);
        }
        // As PostgreSQL shows them, and as `pg_dump` writes them.
        let name = name.strip_prefix("public.").unwrap_or(name);
        let name = name.trim_matches('"');
        // Names ignore upper and lower case, as for `find_table`.
        let is = |other: &str| other.eq_ignore_ascii_case(name);
        let table = self.tables.iter().find(|table| is(&table.name));
        let index = || {
            let indexes = self.tables.iter().flat_map(|table| &table.indexes);
            indexes.clone().find(|(index, _)| is(index))
        };
        let indexes = |table: &TableSize| table.indexes.iter().map(|(_, size)| size).sum::<u64>();
        match (function, table) {
            (SizeFunction::Table, Some(table)) => Ok(table.rows),
            (SizeFunction::Indexes, Some(table)) => Ok(indexes(table)),
            (SizeFunction::TotalRelation, Some(table)) => Ok(table.rows + indexes(table)),
            (SizeFunction::Relation, Some(table)) => Ok(table.rows),
            // These are also for an index, which has no indexes of its own.
            (SizeFunction::Table | SizeFunction::TotalRelation | SizeFunction::Relation, None) => {
                match index() {
                    Some((_, size)) => Ok(*size),
                    None => Err(Error::TableNotFound(name.to_owned())),
                }
            }
            (SizeFunction::Indexes, None) if index().is_some() => Ok(0),
            _ => Err(Error::TableNotFound(name.to_owned())),
        }
    }
}

async fn measure_table(reader: &impl Reader, table: &Table) -> Result<TableSize> {
    let rows = size_of(reader, table.id).await?;
    let mut indexes = Vec::new();
    for index in &table.indexes {
        indexes.push((index.name.clone(), size_of(reader, index.id).await?));
    }
    for search in &table.searches {
        let index = &search.index;
        indexes.push((index.name.clone(), size_of(reader, index.id).await?));
    }
    Ok(TableSize {
        name: table.name.clone(),
        rows,
        indexes,
    })
}

/// Returns the size of the keys of a table or an index.
async fn size_of(reader: &impl Reader, id: u32) -> Result<u64> {
    reader.size(&prefix_range(encode_key(id, &[]))).await
}
