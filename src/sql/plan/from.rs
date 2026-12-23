//! The tables of a query: those of the database, and queries in FROM.
//!
//! A query in FROM that only chooses rows and calculates values becomes a part of the query
//! around it. So `SELECT * FROM (SELECT a + 1 AS b FROM t WHERE a > 5) WHERE b < 9` is
//! planned like `SELECT a + 1 FROM t WHERE a > 5 AND a + 1 < 9`, and can use an index.
//! Others, for example with groups, run before, and are read from memory like a table.

use std::{ops::Deref, pin::Pin, sync::Arc};

use super::{all_of, name};
use crate::{
    Error, Result,
    btree::Reader,
    relational::{Table, Value},
    sql::{
        bind::{FoundResult, Inputs, Output, Scope, ScopeColumns, ScopeTable, find_column},
        bind::{ResultColumn, SubqueryInfo},
        expression::Expression,
        pg::catalog,
        prepared::Known,
        syntax::{self, Comparison, FromTable, Select},
    },
};

/// A table to read.
#[derive(Clone)]
pub struct Relation {
    pub table: Arc<Table>,
    /// All rows, if this is the result of a query. They do not have the hidden column.
    pub rows: Option<Arc<Vec<Vec<Value>>>>,
}

impl Deref for Relation {
    type Target = Table;

    fn deref(&self) -> &Table {
        &self.table
    }
}

/// What a query can refer to.
pub struct Tables<'a> {
    named: Vec<Named<'a>>,
    /// What to read for this, with the parts of queries in FROM.
    pub joined: Vec<Joined>,
    /// The number of columns of all of these.
    width: usize,
}

pub struct Joined {
    pub relation: Relation,
    pub is_left: bool,
}

struct Named<'a> {
    name: &'a str,
    /// Where its columns start, and how many there are.
    start: usize,
    width: usize,
    /// The positions of the first and the last table in `joined`.
    joined: (usize, usize),
    is_left: bool,
    content: Content<'a>,
    /// The columns of JOIN ... USING.
    using: &'a [String],
}

enum Content<'a> {
    Table(Arc<Table>),
    Rows(&'a [ResultColumn]),
    Inline {
        select: &'a Select,
        tables: Tables<'a>,
        columns: &'a [ResultColumn],
        is_view: bool,
        /// A function in FROM, which can use the tables before it.
        is_lateral: bool,
    },
}

/// Reads the definitions of all tables. There is `None` for each query.
pub async fn read_tables(
    reader: &impl Reader,
    known: &Known,
    from: &[FromTable],
) -> Result<Vec<Option<Arc<Table>>>> {
    let mut tables = Vec::new();
    for (position, each) in from.iter().enumerate() {
        let name = name(each);
        let is_same = |other: &FromTable| super::name(other).eq_ignore_ascii_case(name);
        // Queries need no name.
        if !name.is_empty() && from[..position].iter().any(is_same) {
            let reason =
                format!("{name} is in FROM twice, and needs another name, such as {name} AS b");
            return Err(Error::InvalidQuery(reason));
        }
        tables.push(match each.query {
            Some(_) => None,
            None => Some(match catalog::definition(&each.table.name) {
                Some(table) => table,
                None => known.table(reader, &each.table.name).await?,
            }),
        });
    }
    Ok(tables)
}

/// Returns the tables before anything has run, which is enough to find out types.
pub fn described<'a>(
    from: &'a [FromTable],
    tables: &[Option<Arc<Table>>],
    infos: &'a [SubqueryInfo],
) -> Tables<'a> {
    let mut all = Tables::new();
    for (from, table) in from.iter().zip(tables) {
        match (table, from.query) {
            (Some(table), _) => {
                let width = table.columns.len();
                all.add(from, width, Content::Table(table.clone()), Vec::new());
            }
            (None, Some(query)) => {
                let columns = &infos[query].columns;
                all.add(from, columns.len(), Content::Rows(columns), Vec::new());
            }
            (None, None) => {}
        }
    }
    all
}

/// Returns the tables with all that is needed to read them. This is boxed because queries
/// in FROM can have others inside of them.
pub fn find_tables<'a, R: Reader>(
    reader: &'a R,
    known: &'a Known,
    from: &'a [FromTable],
    inputs: Inputs<'a>,
) -> Pin<Box<dyn Future<Output = Result<Tables<'a>>> + Send + 'a>> {
    Box::pin(async move {
        let mut all = Tables::new();
        let tables = read_tables(reader, known, from).await?;
        for (from, table) in from.iter().zip(tables) {
            let joined = |relation| {
                vec![Joined {
                    relation,
                    is_left: from.is_left,
                }]
            };
            if let Some(table) = table {
                let rows = match catalog::table_name(&from.table.name) {
                    // The name of some says more than which table it is, such as a series.
                    Some(_) => {
                        let name = &from.table.name;
                        let context = inputs.context.and_then(|context| {
                            context.catalog.map(|catalog| (catalog, context.session))
                        });
                        let Some((catalog, session)) = context else {
                            return Err(Error::Unsupported("the catalog here".into()));
                        };
                        Some(Arc::new(catalog.rows(name, session)))
                    }
                    None => None,
                };
                let relation = Relation {
                    table: table.clone(),
                    rows,
                };
                let width = table.columns.len();
                all.add(from, width, Content::Table(table), joined(relation));
                continue;
            }
            let (Some(query), Some(context)) = (from.query, inputs.context) else {
                return Err(Error::Unsupported("a query in FROM of this".into()));
            };
            let columns = &context.infos[query].columns;
            match &inputs.subqueries[query].result {
                FoundResult::Rows(relation) => {
                    let (width, joined) = (relation.columns.len(), joined(relation.clone()));
                    all.add(from, width, Content::Rows(columns), joined);
                }
                FoundResult::Inline => {
                    let select = &context.subqueries[query].select;
                    let mut tables = find_tables(reader, known, &select.from, inputs).await?;
                    let mut joined = std::mem::take(&mut tables.joined);
                    if let (true, [only]) = (from.is_left, &mut joined[..]) {
                        only.is_left = true;
                    }
                    let width = tables.width;
                    let content = Content::Inline {
                        select,
                        tables,
                        columns,
                        is_view: context.subqueries[query].is_view,
                        is_lateral: context.subqueries[query].is_lateral,
                    };
                    all.add(from, width, content, joined);
                }
                _ => {
                    let reason = "a query in FROM that depends on a row";
                    return Err(Error::Unsupported(reason.into()));
                }
            }
        }
        Ok(all)
    })
}

impl<'a> Tables<'a> {
    fn new() -> Self {
        Self {
            named: Vec::new(),
            joined: Vec::new(),
            width: 0,
        }
    }

    fn add(
        &mut self,
        from: &'a FromTable,
        width: usize,
        content: Content<'a>,
        joined: Vec<Joined>,
    ) {
        let first = self.joined.len();
        self.joined.extend(joined);
        self.named.push(Named {
            name: name(from),
            start: self.width,
            width,
            joined: (first, self.joined.len().max(first + 1) - 1),
            is_left: from.is_left,
            content,
            using: &from.using,
        });
        self.width += width;
    }

    /// Returns them for a query that has no others in FROM that are a part of it.
    pub fn scope(&self) -> Vec<ScopeTable<'_>> {
        let named = self.named.iter();
        let tables = named.map(|named| named.scope(0, &[]));
        tables.collect()
    }
}

impl Named<'_> {
    /// `outputs` are for a query that is a part of the one around it.
    fn scope<'s>(&'s self, start: usize, outputs: &'s [Output]) -> ScopeTable<'s> {
        ScopeTable {
            name: self.name,
            start: start + self.start,
            width: self.width,
            columns: match &self.content {
                Content::Table(table) => ScopeColumns::Table(table),
                Content::Rows(columns) => ScopeColumns::Rows(columns),
                Content::Inline { .. } => ScopeColumns::Inline(outputs),
            },
            merged: self.using,
        }
    }
}

/// The conditions of a query, and of those that are a part of it.
pub struct Conditions {
    /// What must be true for a row of all tables.
    pub filters: Vec<Expression>,
    /// The condition after ON, for each table in `joined`.
    pub on: Vec<Option<Expression>>,
}

/// Where the tables of a query are in all that are joined.
#[derive(Clone, Copy, Default)]
struct Place {
    start: usize,
    joined: usize,
}

/// Binds everything in FROM, and then what `bind` does with the tables. `scope` has all but
/// the tables.
pub fn bind_from<T>(
    from: &[FromTable],
    tables: &Tables<'_>,
    scope: &Scope<'_>,
    conditions: &mut Conditions,
    bind: impl FnOnce(&Scope<'_>) -> Result<T>,
) -> Result<T> {
    conditions.on.resize_with(tables.joined.len(), || None);
    bind_at(from, tables, scope, conditions, Place::default(), bind)
}

fn bind_at<T>(
    from: &[FromTable],
    tables: &Tables<'_>,
    scope: &Scope<'_>,
    conditions: &mut Conditions,
    place: Place,
    bind: impl FnOnce(&Scope<'_>) -> Result<T>,
) -> Result<T> {
    bind_after(from, tables, &[], scope, conditions, place, bind)
}

/// Like `bind_at`, where the expressions can also use `before`, the tables before a function
/// in FROM.
fn bind_after<T>(
    from: &[FromTable],
    tables: &Tables<'_>,
    before: &[ScopeTable<'_>],
    scope: &Scope<'_>,
    conditions: &mut Conditions,
    place: Place,
    bind: impl FnOnce(&Scope<'_>) -> Result<T>,
) -> Result<T> {
    let mut outputs: Vec<Vec<Output>> = Vec::new();
    for named in &tables.named {
        outputs.push(match &named.content {
            Content::Inline {
                select,
                tables: own,
                columns,
                is_view,
                is_lateral,
            } => {
                // A function in FROM can use the tables before it, and those before the
                // LATERAL query that it is in.
                let here = tables.named.iter().zip(&outputs);
                let before: Vec<_> = match is_lateral {
                    true => here
                        .map(|(named, outputs)| named.scope(place.start, outputs))
                        .chain(before.iter().cloned())
                        .collect(),
                    false => Vec::new(),
                };
                let place = Place {
                    start: place.start + named.start,
                    joined: place.joined + named.joined.0,
                };
                let inline = Inline {
                    select,
                    tables: own,
                    columns,
                    is_view: *is_view,
                    before: &before,
                };
                bind_inline(inline, scope, conditions, place, named)?
            }
            _ => Vec::new(),
        });
    }
    let all = tables.named.iter().zip(&outputs);
    let all: Vec<_> = all
        .map(|(named, outputs)| named.scope(place.start, outputs))
        .collect();
    let with = |tables| Scope { tables, ..*scope };
    for (position, (from, named)) in from.iter().zip(&tables.named).enumerate() {
        if !from.using.is_empty() {
            let on = using(&all[..=position], &from.using)?;
            let on = with(&all[..=position]).condition(&on)?;
            conditions.add_on(on, place.joined + named.joined.1, named);
        }
        let Some(on) = &from.on else {
            continue;
        };
        // This can only use the tables so far.
        let on = with(&all[..=position]).condition(on)?;
        conditions.add_on(on, place.joined + named.joined.1, named);
    }
    if before.is_empty() {
        return bind(&with(&all));
    }
    // Its own tables first, so that a name finds those.
    let mut together = all.clone();
    together.extend(before.iter().cloned());
    bind(&Scope {
        tables: &together,
        ..*scope
    })
}

/// The condition of `JOIN ... USING`, for the last of `tables`: each column is equal to the one
/// of the same name before it.
fn using(tables: &[ScopeTable<'_>], names: &[String]) -> Result<syntax::Expression> {
    let (last, before) = tables.split_last().expect("has the joined table");
    let mut all = Vec::with_capacity(names.len());
    for name in names {
        let missing = |side: &str| {
            let reason = format!("column {name} in USING is not in the {side} table");
            Err(Error::InvalidQuery(reason))
        };
        if last.find(name)?.is_none() {
            return missing("joined");
        }
        let Some((table, _)) = find_column(before, None, name)? else {
            return missing("first");
        };
        let column = |table: &ScopeTable<'_>| syntax::Expression::Column {
            table: Some(table.name.to_owned()),
            name: name.clone(),
        };
        all.push(syntax::Expression::Compare(
            Comparison::Equal,
            Box::new(column(&before[table])),
            Box::new(column(last)),
        ));
    }
    Ok(match all.len() {
        1 => all.remove(0),
        _ => syntax::Expression::And(all),
    })
}

/// A query in FROM that is a part of the one around it.
struct Inline<'a, 'b> {
    select: &'a Select,
    tables: &'a Tables<'a>,
    columns: &'a [ResultColumn],
    is_view: bool,
    /// The tables before it, if it is a function in FROM.
    before: &'b [ScopeTable<'b>],
}

/// Binds a query that is a part of the one around it, and returns its columns.
fn bind_inline(
    inline: Inline<'_, '_>,
    scope: &Scope<'_>,
    conditions: &mut Conditions,
    place: Place,
    named: &Named<'_>,
) -> Result<Vec<Output>> {
    let Inline {
        select,
        tables,
        columns,
        is_view,
        before,
    } = inline;
    let inner = Scope {
        aggregates: None,
        applied: None,
        parameters: match is_view {
            true => scope.parameters.without_variables(),
            false => scope.parameters,
        },
        ..*scope
    };
    let first = conditions.filters.len();
    let bind = |scope: &Scope<'_>| {
        let filter = select.filter.as_ref();
        let filter = filter.map(|filter| scope.condition(filter)).transpose()?;
        Ok((filter, scope.outputs(&select.items)?))
    };
    let (filter, mut outputs) = bind_after(
        &select.from,
        tables,
        before,
        &inner,
        conditions,
        place,
        bind,
    )?;
    conditions.filters.extend(filter);
    if named.is_left {
        // These only decide which rows match, so they belong to ON.
        for condition in conditions.filters.split_off(first) {
            conditions.add_on(condition, place.joined, named);
        }
    }
    for (output, column) in outputs.iter_mut().zip(columns) {
        output.name.clone_from(&column.name);
    }
    Ok(outputs)
}

impl Conditions {
    pub fn new() -> Self {
        Self {
            filters: Vec::new(),
            on: Vec::new(),
        }
    }

    fn add_on(&mut self, condition: Expression, joined: usize, named: &Named<'_>) {
        let is_one = named.joined.0 == named.joined.1;
        match self.on.get_mut(joined) {
            Some(on) if is_one => {
                *on = all_of(on.take().into_iter().chain([condition]).collect());
            }
            // The last table can have a LEFT JOIN of its own, whose ON says something else.
            // For an inner join, this can be checked at any time.
            _ => self.filters.push(condition),
        }
    }
}
