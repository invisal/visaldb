use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use super::{
    bind::Output,
    parse::{self, parse_condition},
    plan,
    plpgsql::{self, Body},
    syntax::{Expression, Parsed, Statement},
    view::{Expanded, expand},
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
    /// The statement with the queries of all views that it uses, from an earlier run.
    expanded: Mutex<Option<Arc<Expanded>>>,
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
            expanded: Mutex::default(),
        })
    }

    /// The statement, and its shape: see [`shape`](super::shape()).
    pub(super) fn with_shape(sql: &str) -> Result<(Self, String)> {
        let (parsed, shape) = parse::parse_with_shape(sql)?;
        let prepared = Self {
            parsed,
            known: Known::default(),
            expanded: Mutex::default(),
        };
        Ok((prepared, shape))
    }

    /// Returns whether it is a `TAKE ... WAIT`, which can take as long as it says without
    /// doing anything.
    pub fn waits(&self) -> bool {
        matches!(&self.parsed.statement, Statement::Take(take) if take.wait.is_some())
    }

    /// For `TAKE ... WAIT`: the same statement without the wait, the name of the queue, and
    /// for how long to wait.
    pub(super) fn waiting(&self) -> Option<(Self, &str, Duration)> {
        let Statement::Take(take) = &self.parsed.statement else {
            return None;
        };
        let wait = Duration::from_micros(u64::try_from(take.wait?).ok()?);
        let mut parsed = self.parsed.clone();
        if let Statement::Take(take) = &mut parsed.statement {
            take.wait = None;
        }
        let once = Self {
            parsed,
            known: Known::default(),
            expanded: Mutex::default(),
        };
        Some((once, &take.table, wait))
    }

    /// Returns the statement with the views of an earlier run, if they are still the same.
    pub(super) async fn views(&self, reader: &impl Reader) -> Result<Option<Arc<Expanded>>> {
        let expanded = lock(&self.expanded).clone();
        match expanded {
            Some(expanded) if expanded.is_valid(reader).await? => Ok(Some(expanded)),
            _ => Ok(None),
        }
    }

    /// Looks for views in the statement. Only needed if a table was not found.
    pub(super) async fn expand(&self, reader: &impl Reader) -> Result<Option<Arc<Expanded>>> {
        let expanded = expand(reader, &self.parsed).await?;
        lock(&self.expanded).clone_from(&expanded);
        Ok(expanded)
    }

    /// Returns the names of all tables and views after FROM and JOIN, also those in queries
    /// inside of the statement. The same name can be there more than once.
    pub fn tables_read(&self) -> Vec<String> {
        let from = plan::from_of(&self.parsed.statement);
        let inner = self.parsed.subqueries.iter();
        let inner = inner.flat_map(|subquery| &subquery.select.from);
        let tables = from.iter().chain(inner).filter(|each| each.query.is_none());
        tables.map(|each| each.table.name.clone()).collect()
    }

    /// Returns what kind of statement it is, such as `SELECT` or `CREATE TABLE`.
    pub fn command(&self) -> &'static str {
        match &self.parsed.statement {
            Statement::Select(_) => "SELECT",
            Statement::Explain(_) => "EXPLAIN",
            Statement::Insert(_) => "INSERT",
            Statement::Copy(_) => "COPY",
            Statement::Update(_) => "UPDATE",
            Statement::Delete(_) => "DELETE",
            Statement::Take(_) => "TAKE",
            Statement::CreateTable(_) => "CREATE TABLE",
            Statement::AlterTable(_) => "ALTER TABLE",
            Statement::CreateIndex(_) => "CREATE INDEX",
            Statement::DropTable(_) => "DROP TABLE",
            Statement::DropIndex(_) => "DROP INDEX",
            Statement::CreateView(_) => "CREATE VIEW",
            Statement::DropView(_) => "DROP VIEW",
            Statement::Begin => "BEGIN",
            Statement::Commit => "COMMIT",
            Statement::Rollback => "ROLLBACK",
            // Its tag in PostgreSQL is ROLLBACK.
            Statement::RollbackTo(_) => "ROLLBACK TO",
            Statement::Savepoint(_) => "SAVEPOINT",
            Statement::Release(_) => "RELEASE",
            Statement::Branch(statement) => statement.command(),
            Statement::Sequence(statement) => statement.command(),
            Statement::Trigger(statement) => statement.command(),
            Statement::Comment => "COMMENT",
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
        let views = self.views(reader).await?;
        let parsed = views.as_ref().map_or(&self.parsed, |with| &with.parsed);
        let mut types = parameters.clone();
        let mut outputs = describe(reader, parsed, &self.known, &mut types).await;
        if let (None, Err(Error::TableNotFound(_))) = (&views, &outputs)
            && let Some(expanded) = self.expand(reader).await?
        {
            types.clone_from(&parameters);
            outputs = describe(reader, &expanded.parsed, &self.known, &mut types).await;
        }
        let (mut parameters, outputs) = (types, outputs?);
        let mut arrays = vec![false; parameters.len()];
        for (position, element) in &parsed.arrays {
            arrays[*position] = true;
            if element.is_some() {
                parameters[*position] = *element;
            }
        }
        let (columns, types) = match matches!(parsed.statement, Statement::Explain(_)) {
            true => (vec!["plan".to_owned()], vec![Some(Type::Text)]),
            false => outputs
                .into_iter()
                .map(|each| (each.name, each.value_type))
                .unzip(),
        };
        Ok(Description {
            parameters,
            arrays,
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

async fn describe(
    reader: &impl Reader,
    parsed: &Parsed,
    known: &Known,
    types: &mut Vec<Option<Type>>,
) -> Result<Vec<Output>> {
    let statement = match &parsed.statement {
        Statement::Explain(statement) => statement,
        statement => statement,
    };
    plan::describe(reader, known, statement, &parsed.subqueries, types).await
}

/// What is known about a statement before it runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Description {
    /// The type of each parameter. `None` if any type is possible.
    pub parameters: Vec<Option<Type>>,
    /// Which parameters are arrays of values of that type. They are texts, as PostgreSQL
    /// writes them, such as `{1,2}`. Can be shorter than `parameters`.
    pub arrays: Vec<bool>,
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
    /// The conditions of checks, by their text.
    conditions: Mutex<HashMap<String, Arc<Expression>>>,
    /// The functions of triggers, by their text.
    functions: Mutex<HashMap<String, Arc<Body>>>,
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
    /// Returns the condition of a check from its text.
    pub fn condition(&self, text: &str) -> Result<Arc<Expression>> {
        if let Some(known) = lock(&self.conditions).get(text) {
            return Ok(known.clone());
        }
        let condition = Arc::new(parse_condition(text)?);
        lock(&self.conditions).insert(text.to_owned(), condition.clone());
        Ok(condition)
    }

    /// Returns a function from its text.
    pub fn function(&self, text: &str) -> Result<Arc<Body>> {
        if let Some(known) = lock(&self.functions).get(text) {
            return Ok(known.clone());
        }
        let body = Arc::new(plpgsql::parse(text)?);
        lock(&self.functions).insert(text.to_owned(), body.clone());
        Ok(body)
    }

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
