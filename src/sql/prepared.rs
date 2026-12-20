use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use super::{
    parse, plan,
    syntax::{Parsed, Statement},
};
use crate::{
    Database, Error, Result,
    btree::Reader,
    relational::{Table, Type, Value, catalog::Definition, rows},
    store::PageStore,
};

/// A statement that can run many times, each time with other parameters. This saves
/// parsing it again. Any number of connections and threads can use it at the same time.
///
/// It stays valid if its tables change, as each run looks up what they are like now. How
/// to find the rows is also chosen for each run, as that can depend on the parameters.
pub struct Prepared {
    pub(super) parsed: Parsed,
    pub(super) known: Known,
}

impl<S: PageStore> Database<S> {
    /// Prepares one SQL statement, for [`Database::run`] or
    /// [`Connection::run`](super::Connection::run). This only looks at the text, so
    /// a table that does not exist is not an error yet.
    pub fn prepare(&self, sql: &str) -> Result<Prepared> {
        Prepared::new(sql)
    }
}

impl Prepared {
    pub(super) fn new(sql: &str) -> Result<Self> {
        Ok(Self {
            parsed: parse::parse(sql)?,
            known: Known::default(),
        })
    }

    /// Returns what kind of statement it is, such as `SELECT` or `CREATE TABLE`.
    pub fn command(&self) -> &'static str {
        match self.parsed.statement {
            Statement::Select(_) => "SELECT",
            Statement::Explain(_) => "EXPLAIN",
            Statement::Insert(_) => "INSERT",
            Statement::Update(_) => "UPDATE",
            Statement::Delete(_) => "DELETE",
            Statement::CreateTable(_) => "CREATE TABLE",
            Statement::CreateIndex(_) => "CREATE INDEX",
            Statement::DropTable(_) => "DROP TABLE",
            Statement::DropIndex(_) => "DROP INDEX",
            Statement::Begin => "BEGIN",
            Statement::Commit => "COMMIT",
            Statement::Rollback => "ROLLBACK",
        }
    }

    /// Describes the statement. `types` has those that are known already, and can be
    /// shorter than the number of parameters.
    pub(super) async fn describe(
        &self,
        reader: &impl Reader,
        types: &[Option<Type>],
    ) -> Result<Description> {
        if types.len() > self.parsed.parameters {
            return Err(Error::WrongParameterCount {
                expected: self.parsed.parameters,
                found: types.len(),
            });
        }
        let mut parameters = types.to_vec();
        parameters.resize(self.parsed.parameters, None);
        let (statement, is_explain) = match &self.parsed.statement {
            Statement::Explain(statement) => (&**statement, true),
            statement => (statement, false),
        };
        let subqueries = &self.parsed.subqueries;
        let described = plan::describe(reader, &self.known, statement, subqueries, &mut parameters);
        let outputs = described.await?;
        let (columns, types) = match is_explain {
            true => (vec!["plan".to_owned()], vec![Some(Type::Text)]),
            false => outputs
                .into_iter()
                .map(|each| (each.name, each.value_type))
                .unzip(),
        };
        Ok(Description {
            parameters,
            columns,
            types,
        })
    }

    /// Checks that there is a value for each parameter.
    pub(super) fn check(&self, parameters: &[Value]) -> Result<()> {
        if parameters.len() != self.parsed.parameters {
            return Err(Error::WrongParameterCount {
                expected: self.parsed.parameters,
                found: parameters.len(),
            });
        }
        Ok(())
    }
}

/// What is known about a statement before it runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Description {
    /// The type of each parameter. `None` if any type is possible.
    pub parameters: Vec<Option<Type>>,
    /// As in the result.
    pub columns: Vec<String>,
    /// The type of each column. `None` if it is always NULL, or if it depends on a
    /// parameter without a type.
    pub types: Vec<Option<Type>>,
}

/// What earlier runs of a statement found out. The result never depends on this.
#[derive(Default)]
pub struct Known {
    /// With the names as they are in the statement.
    tables: Mutex<Vec<(String, Definition)>>,
    /// By the ID of the table or index, and the number of its first columns.
    rows_per_key: Mutex<HashMap<(u32, usize), RowsPerKey>>,
}

#[derive(Clone, Copy)]
struct RowsPerKey {
    rows: f64,
    /// How many rows the table had.
    total: f64,
    uses: u32,
}

/// After so many uses, look again how many rows have the same key.
const MAX_USES: u32 = 1_000;

impl Known {
    /// Returns the table as it is now. Always reads it, so that a transaction notices if
    /// someone else changes it, but decodes it only if it is not the same as before.
    pub async fn table(&self, reader: &impl Reader, name: &str) -> Result<Arc<Table>> {
        let find = |tables: &[(String, Definition)]| tables.iter().position(|(of, _)| of == name);
        let known = {
            let tables = lock(&self.tables);
            find(&tables).map(|position| tables[position].1.clone())
        };
        let changed = match &known {
            Some(known) => known.changed(reader, name).await?,
            None => Some(Definition::find(reader, name).await?),
        };
        let Some(new) = changed.or(known) else {
            return Err(Error::TableNotFound(name.to_owned()));
        };
        let table = new.table.clone();
        let mut tables = lock(&self.tables);
        match find(&tables) {
            Some(position) => tables[position].1 = new,
            None => tables.push((name.to_owned(), new)),
        }
        Ok(table)
    }

    /// Returns about how many rows have the same values in the first `count` columns of
    /// the primary key or an index. `total` is about how many rows the table has.
    pub async fn rows_per_key(
        &self,
        reader: &impl Reader,
        table: &Table,
        index: Option<usize>,
        count: usize,
        total: f64,
    ) -> Result<f64> {
        let index = index.map(|index| &table.indexes[index]);
        let key = (index.map_or(table.id, |index| index.id), count);
        if let Some(known) = lock(&self.rows_per_key).get_mut(&key)
            && known.uses < MAX_USES
            && (known.total / 2.0..=known.total * 2.0).contains(&total)
        {
            known.uses += 1;
            return Ok(known.rows);
        }
        let rows = rows::rows_per_key(reader, table, index, count).await?;
        let known = RowsPerKey {
            rows,
            total,
            uses: 0,
        };
        lock(&self.rows_per_key).insert(key, known);
        Ok(rows)
    }
}

/// Nothing can go wrong while it is locked, so the content is always complete.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
