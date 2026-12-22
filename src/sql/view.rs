//! Puts the queries of views into the statements that use them.

use std::sync::Arc;

use super::{
    parse::parse,
    syntax::{FromTable, Parsed, Select, Statement, Subquery, Wanted},
};
use crate::{
    Error, Result,
    btree::Reader,
    relational::{View, find_view},
};

/// Most queries in one statement, with those of views. A few views that each use another
/// one several times would be enough to never finish.
const MAX_QUERIES: usize = 1_000;

/// A statement in which no view is left.
pub struct Expanded {
    pub parsed: Parsed,
    /// The views that it used, as they were then.
    pub views: Vec<View>,
}

impl Expanded {
    /// Returns whether all views are still the same.
    pub async fn is_valid(&self, reader: &impl Reader) -> Result<bool> {
        for view in &self.views {
            if find_view(reader, &view.name).await?.as_ref() != Some(view) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Replaces all views in FROM. Returns `None` if there are none.
pub async fn expand(reader: &impl Reader, parsed: &Parsed) -> Result<Option<Arc<Expanded>>> {
    if let Some(table) = parsed.statement.changed_table()
        && let Some(view) = find_view(reader, table).await?
    {
        let reason = format!("changing the rows of {:?}, which is a view", view.name);
        return Err(Error::Unsupported(reason));
    }
    let mut parsed = parsed.clone();
    let mut views: Vec<View> = Vec::new();
    // The statement itself, and then each query, also those that are added.
    let mut position: Option<usize> = None;
    loop {
        let select = match position {
            None => parsed.statement.select_mut(),
            Some(position) => Some(&mut parsed.subqueries[position].select),
        };
        let mut from = select.map_or(Vec::new(), |select| std::mem::take(&mut select.from));
        for each in from.iter_mut().filter(|each| each.query.is_none()) {
            let known = views.iter().find(|view| view.is_called(&each.table.name));
            let view = match known {
                Some(view) => view.clone(),
                None => match find_view(reader, &each.table.name).await? {
                    Some(view) => view,
                    None => continue,
                },
            };
            each.query = Some(add(&mut parsed.subqueries, each, &view, position)?);
            if !views.contains(&view) {
                views.push(view);
            }
        }
        let select = match position {
            None => parsed.statement.select_mut(),
            Some(position) => Some(&mut parsed.subqueries[position].select),
        };
        if let Some(select) = select {
            select.from = from;
        }
        position = Some(position.map_or(0, |position| position + 1));
        if position == Some(parsed.subqueries.len()) {
            break;
        }
    }
    if views.is_empty() {
        return Ok(None);
    }
    parsed.arrange();
    Ok(Some(Arc::new(Expanded { parsed, views })))
}

/// Adds the query of a view to the list, and returns its position.
fn add(
    subqueries: &mut Vec<Subquery>,
    from: &FromTable,
    view: &View,
    parent: Option<usize>,
) -> Result<usize> {
    let mut parsed = parse(&view.query)?;
    let Some(mut select) = parsed.statement.select_mut().map(std::mem::take) else {
        return Err(Error::CorruptRow("damaged view"));
    };
    let first = subqueries.len();
    let position = first + parsed.subqueries.len();
    if position >= MAX_QUERIES {
        let reason = format!("more than {MAX_QUERIES} queries in a statement, with its views");
        return Err(Error::Unsupported(reason));
    }
    let shift = &mut |query: &mut usize| *query += first;
    select.for_each_query(shift);
    for mut subquery in parsed.subqueries {
        subquery.for_each_query(shift);
        subquery.parent = Some(subquery.parent.map_or(position, |parent| parent + first));
        subqueries.push(subquery);
    }
    subqueries.push(Subquery {
        select,
        combined: Vec::new(),
        wanted: Wanted::Rows,
        parent,
        name: from.table.alias.as_ref().unwrap_or(&view.name).clone(),
        columns: view.columns.clone(),
        is_view: true,
        is_lateral: false,
    });
    Ok(position)
}

impl Statement {
    /// Returns the query of a statement that has one.
    fn select_mut(&mut self) -> Option<&mut Select> {
        use super::syntax::InsertSource;

        match self {
            Statement::Select(select) => Some(select),
            Statement::Explain(statement) => statement.select_mut(),
            Statement::Insert(insert) => match &mut insert.source {
                InsertSource::Query(select) => Some(select),
                InsertSource::Values(_) => None,
            },
            _ => None,
        }
    }

    fn changed_table(&self) -> Option<&str> {
        match self {
            Statement::Explain(statement) => statement.changed_table(),
            Statement::Insert(insert) => Some(&insert.table),
            Statement::Update(update) => Some(&update.table.name),
            Statement::Delete(delete) => Some(&delete.table.name),
            _ => None,
        }
    }
}
