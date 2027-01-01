pub mod change;
pub mod columns;
mod combine;
pub mod foreign;
mod hops;
mod join;
mod last;
mod subquery;
pub mod triggers;

use std::{cmp::Ordering, collections::HashSet, pin::Pin};

use super::{
    QueryResult,
    bind::{self, Context, Inputs, OuterColumn, Parameters, SubqueryInfo, evaluate},
    check::{self, Checks},
    expression::Expression,
    group::{Array, ArrayShape, Grouping, Groups},
    pg::{Session, catalog::Snapshot},
    plan::{
        Part, RowNumber, SelectPlan, SortKey, Source, analyze, assigned_columns, check_inserted,
        from_of, insert_positions, plan_all_at_once, plan_delete, plan_select, plan_subquery,
        plan_update, returning, taken_outputs,
    },
    plpgsql::Variables,
    prepared::{Known, Prepared},
    sequence,
    size::Sizes,
    syntax::{
        self, AlterTable, ColumnDefinition, Constraint, CreateIndex, CreateTable, CreateView,
        Delete, Direction, ForeignKeyDefinition, Insert, InsertSource, Parsed, Select, Statement,
        TableChange, Take, Unique, Update,
    },
    trigger,
    upsert::{Progress, Upsert},
};
use join::read_joined;
use subquery::run_subqueries;
use triggers::{Firing, Messages};

use crate::{
    Error, Result,
    btree::{Order, Reader, WriteTxn},
    interrupt,
    memory::{Kept, size_of_row},
    relational::{
        self, Column, DefaultValue, Defaults, Event, KeyPart, NewForeignKey, Queue, Timestamp,
        Type, Value, blocks, encode_equal, queue,
        rows::{self, Change, Columns},
    },
    store::PageStore,
};

/// For statements that run without a connection.
static DEFAULT_SESSION: std::sync::LazyLock<Session> = std::sync::LazyLock::new(Session::default);

/// What a statement gets from the one who runs it.
#[derive(Clone, Copy)]
pub struct Given<'a> {
    pub parameters: &'a [Value],
    /// If a function runs it.
    pub variables: Option<&'a Variables<'a>>,
    pub session: &'a Session,
    /// Gets what RAISE says.
    pub messages: &'a Messages,
    /// How many triggers this is inside of.
    pub depth: usize,
}

/// Runs a statement of a function. This is boxed, as the statement can run triggers with other
/// functions.
pub fn run_nested<'a, S: PageStore>(
    txn: &'a mut WriteTxn<'_, S>,
    prepared: &'a Prepared,
    given: Given<'a>,
) -> Pin<Box<dyn Future<Output = Result<QueryResult>> + Send + 'a>> {
    Box::pin(run(txn, prepared, given))
}

/// Runs a statement in a transaction. If this fails, it may have changed some rows
/// already, so the transaction must not be committed.
pub async fn run<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    prepared: &Prepared,
    given: Given<'_>,
) -> Result<QueryResult> {
    let views = prepared.views(txn).await?;
    let parsed = views.as_ref().map_or(&prepared.parsed, |with| &with.parsed);
    let result = run_parsed(txn, parsed, &prepared.known, given).await;
    // A statement finds all its tables before it changes anything.
    if let (None, Err(Error::TableNotFound(_))) = (&views, &result)
        && let Some(expanded) = prepared.expand(txn).await?
    {
        return run_parsed(txn, &expanded.parsed, &prepared.known, given).await;
    }
    result
}

async fn run_parsed<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    parsed: &Parsed,
    known: &Known,
    given: Given<'_>,
) -> Result<QueryResult> {
    // These are all read before the statement changes anything.
    let infos = analyze_subqueries(txn, parsed, known, given).await?;
    let sizes = measure(txn, parsed).await?;
    let catalog = read_catalog(txn, parsed, given.session).await?;
    let context = Context {
        catalog: catalog.as_ref(),
        session: given.session,
        ..context(parsed, known, &infos, sizes.as_ref())
    };
    let subqueries = run_subqueries(txn, &context, given).await?;
    let inputs = Inputs {
        parameters: given.parameters,
        variables: given.variables,
        subqueries: &subqueries,
        context: Some(&context),
        now: txn.started().into(),
        ..Inputs::default()
    };
    match &parsed.statement {
        Statement::Select(_) | Statement::Explain(_) => {
            read_statement(txn, parsed, known, inputs).await
        }
        Statement::CreateView(create) => create_view(txn, create).await,
        Statement::Insert(statement) => {
            let mut firing = Firing::new(known, given);
            let result = insert(txn, statement, inputs, &mut firing).await?;
            firing.finish(txn).await?;
            Ok(result)
        }
        Statement::Update(statement) => {
            let mut firing = Firing::new(known, given);
            let result = update(txn, statement, inputs, &mut firing).await?;
            firing.finish(txn).await?;
            Ok(result)
        }
        Statement::Delete(statement) => {
            let mut firing = Firing::new(known, given);
            let result = delete(txn, statement, inputs, &mut firing).await?;
            firing.finish(txn).await?;
            Ok(result)
        }
        Statement::Take(statement) => take(txn, statement).await,
        Statement::Sequence(statement) => sequence::run(txn, statement).await,
        Statement::Trigger(statement) => trigger::run(txn, statement).await,
        Statement::Comment => Ok(QueryResult::default()),
        Statement::Copy(_) => Err(Error::Unsupported("COPY without its data".into())),
        Statement::CreateTable(statement) => create_table(txn, statement, inputs).await,
        Statement::AlterTable(statement) => alter_table(txn, statement, inputs).await,
        Statement::CreateIndex(statement) => create_index(txn, statement).await,
        Statement::DropTable(drop) => {
            let mut tables = Vec::new();
            for name in names(&drop.names) {
                match relational::find_table(txn, name).await {
                    Err(Error::TableNotFound(_)) if drop.if_exists => {}
                    result => {
                        result?;
                        tables.push(name);
                    }
                }
            }
            relational::drop_tables(txn, &tables, drop.cascade).await?;
            Ok(QueryResult::default())
        }
        Statement::DropView(drop) => {
            for name in &drop.names {
                match relational::drop_view(txn, name).await {
                    Err(Error::ViewNotFound(_)) if drop.if_exists => {}
                    result => result?,
                }
            }
            Ok(QueryResult::default())
        }
        Statement::DropIndex(drop) => {
            for name in &drop.names {
                match relational::drop_index(txn, name).await {
                    Err(Error::IndexNotFound(_)) if drop.if_exists => {}
                    result => result?,
                }
            }
            Ok(QueryResult::default())
        }
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_)
        | Statement::Release(_)
        | Statement::RollbackTo(_)
        | Statement::Branch(_) => Err(Error::Unsupported(
            "BEGIN, COMMIT and SAVEPOINT without a connection".into(),
        )),
    }
}

/// Runs a statement that only reads: SELECT or EXPLAIN.
pub async fn run_read_only(
    reader: &impl Reader,
    prepared: &Prepared,
    given: Given<'_>,
) -> Result<QueryResult> {
    let views = prepared.views(reader).await?;
    let parsed = views.as_ref().map_or(&prepared.parsed, |with| &with.parsed);
    let result = read_parsed(reader, parsed, &prepared.known, given).await;
    if let (None, Err(Error::TableNotFound(_))) = (&views, &result)
        && let Some(expanded) = prepared.expand(reader).await?
    {
        return read_parsed(reader, &expanded.parsed, &prepared.known, given).await;
    }
    result
}

async fn read_parsed(
    reader: &impl Reader,
    parsed: &Parsed,
    known: &Known,
    given: Given<'_>,
) -> Result<QueryResult> {
    let infos = analyze_subqueries(reader, parsed, known, given).await?;
    let sizes = measure(reader, parsed).await?;
    let catalog = read_catalog(reader, parsed, given.session).await?;
    let context = Context {
        catalog: catalog.as_ref(),
        session: given.session,
        ..context(parsed, known, &infos, sizes.as_ref())
    };
    let subqueries = run_subqueries(reader, &context, given).await?;
    let inputs = Inputs {
        parameters: given.parameters,
        variables: given.variables,
        subqueries: &subqueries,
        context: Some(&context),
        now: reader.started().into(),
        ..Inputs::default()
    };
    read_statement(reader, parsed, known, inputs).await
}

async fn analyze_subqueries(
    reader: &impl Reader,
    parsed: &Parsed,
    known: &Known,
    given: Given<'_>,
) -> Result<Vec<SubqueryInfo>> {
    let from = from_of(&parsed.statement);
    let mut types: Vec<_> = given.parameters.iter().map(Value::value_type).collect();
    analyze(
        reader,
        known,
        &from,
        &parsed.subqueries,
        &mut types,
        given.variables,
    )
    .await
}

/// Finds the sizes of everything, if the statement has a function for them.
async fn measure(reader: &impl Reader, parsed: &Parsed) -> Result<Option<Sizes>> {
    match parsed.uses_sizes {
        true => Ok(Some(Sizes::measure(reader).await?)),
        false => Ok(None),
    }
}

/// Reads the definitions of everything, if the statement reads the catalog.
async fn read_catalog(
    reader: &impl Reader,
    parsed: &Parsed,
    session: &Session,
) -> Result<Option<std::sync::Arc<Snapshot>>> {
    match parsed.uses_catalog {
        true => Ok(Some(std::sync::Arc::new(
            Snapshot::read(reader, session).await?,
        ))),
        false => Ok(None),
    }
}

fn context<'a>(
    parsed: &'a Parsed,
    known: &'a Known,
    infos: &'a [SubqueryInfo],
    sizes: Option<&'a Sizes>,
) -> Context<'a> {
    Context {
        known,
        sizes,
        subqueries: &parsed.subqueries,
        infos,
        catalog: None,
        session: &DEFAULT_SESSION,
    }
}

async fn read_statement(
    reader: &impl Reader,
    parsed: &Parsed,
    known: &Known,
    inputs: Inputs<'_>,
) -> Result<QueryResult> {
    match &parsed.statement {
        Statement::Select(query) => select(reader, query, inputs, known).await,
        Statement::Explain(statement) => explain(reader, statement, known, inputs).await,
        _ => Err(Error::Unsupported("this statement without changes".into())),
    }
}

async fn select(
    reader: &impl Reader,
    select: &Select,
    inputs: Inputs<'_>,
    known: &Known,
) -> Result<QueryResult> {
    let plan = plan_select(reader, known, select, inputs).await?;
    run_select(reader, &plan, inputs).await
}

/// Describes how the rows for a statement would be found, without running it. Only the
/// subqueries have run, as this can depend on what they found.
async fn explain(
    reader: &impl Reader,
    statement: &Statement,
    known: &Known,
    inputs: Inputs<'_>,
) -> Result<QueryResult> {
    let mut lines = Vec::new();
    for position in 0..inputs.subqueries.len() {
        lines.extend(explain_subquery(reader, position, inputs).await?);
    }
    let plan = match statement {
        Statement::Select(select) => plan_select(reader, known, select, inputs).await?,
        Statement::Update(update) => plan_update(reader, known, update, inputs).await?,
        Statement::Delete(delete) => plan_delete(reader, known, delete, inputs).await?,
        _ => return Err(Error::Unsupported("EXPLAIN for this statement".into())),
    };
    lines.extend(plan.describe());
    Ok(QueryResult {
        columns: vec!["plan".to_owned()],
        types: vec![Some(Type::Text)],
        rows: (lines.into_iter())
            .map(|line| vec![Value::Text(line)])
            .collect(),
        changes: 0,
    })
}

async fn explain_subquery(
    reader: &impl Reader,
    position: usize,
    inputs: Inputs<'_>,
) -> Result<Vec<String>> {
    let Some(context) = inputs.context else {
        return Ok(Vec::new());
    };
    if context.infos[position].is_inline {
        return Ok(Vec::new()); // The plan of the query around it has this.
    }
    let subquery = &context.subqueries[position];
    let outer = &context.infos[position].outer;
    let number = position + 1;
    if let [first, others @ ..] = &subquery.combined[..] {
        let mut line = format!("subquery {number}: rows of subquery {}", first.query + 1);
        for part in others {
            let all = if part.is_all { " ALL" } else { "" };
            let name = part.operation.name();
            line += &format!(" {name}{all} subquery {}", part.query + 1);
        }
        return Ok(vec![line]);
    }
    // Any values will do, as the numbers of rows are not shown then.
    let values: Vec<_> = outer.iter().map(OuterColumn::example).collect();
    let inputs = Inputs {
        outer,
        values: Some(&values),
        ..inputs
    };
    let plan = plan_subquery(reader, context.known, subquery, inputs, None).await?;
    let plan = plan.describe().into_iter();
    if outer.is_empty() {
        let lines = plan.map(|line| format!("subquery {number}: {line}"));
        return Ok(lines.collect());
    }
    let without_rows = |line: String| match line.split_once(", about ") {
        Some((line, _)) => line.to_owned(),
        None => line,
    };
    let lines = plan.map(|line| format!("subquery {number}, for one row: {}", without_rows(line)));
    let mut lines: Vec<_> = lines.collect();
    let all = plan_all_at_once(reader, context.known, subquery, inputs).await;
    if let Ok(Some(all)) = all {
        let all = all.plan.describe().into_iter();
        lines.extend(all.map(|line| format!("subquery {number}, or for all rows: {line}")));
    }
    Ok(lines)
}

pub async fn run_select(
    reader: &impl Reader,
    plan: &SelectPlan,
    inputs: Inputs<'_>,
) -> Result<QueryResult> {
    let mut output = Output::new(plan);
    if output.is_done() {
        // LIMIT 0.
    } else if let Some(group) = &plan.group {
        let mut groups = Groups::new(group);
        for part in &plan.apart {
            let mut found = Groups::new(&part.grouping);
            read_source(reader, &part.source, plan.filter.as_ref(), 0, &mut found).await?;
            groups.take(&part.positions, found);
        }
        if plan.apart.is_empty() {
            read(reader, plan, inputs, &mut groups).await?;
        }
        for row in groups.finish() {
            interrupt::check()?;
            let mut row = row?;
            let having = group.having.as_ref();
            if having.map_or(Ok(Some(true)), |having| having.is_true(&row))? == Some(true) {
                output.add(&mut row)?;
            }
            if output.is_done() {
                break;
            }
        }
    } else {
        read(reader, plan, inputs, &mut output).await?;
    }
    // Sorting is not interrupted, so at least it does not begin.
    interrupt::check()?;
    let columns = &plan.outputs[..plan.width];
    Ok(QueryResult {
        columns: columns.iter().map(|output| output.name.clone()).collect(),
        types: columns.iter().map(|output| output.value_type).collect(),
        rows: output.finish(),
        changes: 0,
    })
}

/// What to do with the rows that match the condition.
pub trait Target {
    /// May take values out of the row.
    fn add(&mut self, row: &mut [Value]) -> Result<()>;

    /// Returns whether no more rows are needed.
    fn is_done(&self) -> bool;

    /// Returns whether `flush` has to be called before more rows are added.
    fn is_full(&self) -> bool {
        self.is_done()
    }

    /// Does what is left to do with the rows so far.
    fn flush(&mut self) -> impl Future<Output = Result<()>> + Send {
        std::future::ready(Ok(()))
    }

    /// Adds a group of rows that are the same for this, but for the values of `extremes`, as for
    /// `Groups::add_same`.
    fn add_same(
        &mut self,
        row: &mut [Value],
        _count: usize,
        _extremes: &[Option<Value>],
    ) -> Result<()> {
        self.add(row)
    }

    /// Adds rows of which only the number matters, if that is enough.
    fn counter(&mut self) -> Option<impl FnOnce(usize)> {
        None::<fn(usize)>
    }

    /// Adds rows of which only the number is known, and the least and the greatest value of
    /// a column, as for `Groups::add_range`. Returns whether that was enough.
    fn add_range(
        &mut self,
        _row: &mut [Value],
        _column: usize,
        _range: (&Value, &Value),
        _count: usize,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Returns how the rows of a block of this time series can be added as columns, with
    /// `add_arrays`, if they can. Only then the three after it are called.
    fn array_shape(&self, _table: &relational::Table) -> Option<ArrayShape> {
        None
    }

    /// Returns the keys of the group of a row, encoded.
    fn keys_of(&self, _row: &[Value]) -> Result<Vec<u8>> {
        Ok(Vec::new())
    }

    /// As `Groups::next_edge`.
    fn next_edge(&self, _micros: i64) -> Option<i64> {
        None
    }

    /// As `Groups::group_of`.
    fn group_of(&mut self, _row: &[Value]) -> Result<usize> {
        Ok(0)
    }

    /// As `Groups::add_arrays`.
    fn add_arrays(&mut self, _of_rows: &[u32], _numbers: &[usize], _arrays: &[Option<Array<'_>>]) {}

    /// Returns whether, of the rows of each series of this time series, only those with the
    /// greatest time are needed, as for `SelectPlan::wants_last`.
    fn wants_last(&self, _table: &relational::Table) -> bool {
        false
    }
}

impl Target for Groups<'_> {
    fn add(&mut self, row: &mut [Value]) -> Result<()> {
        self.add(row)
    }

    fn add_same(
        &mut self,
        row: &mut [Value],
        count: usize,
        extremes: &[Option<Value>],
    ) -> Result<()> {
        self.add_same(row, count, extremes)
    }

    fn is_done(&self) -> bool {
        self.is_done()
    }

    fn counter(&mut self) -> Option<impl FnOnce(usize)> {
        let only_counts = self.only_counts();
        only_counts.then_some(|count| self.add_rows(count))
    }

    fn add_range(
        &mut self,
        row: &mut [Value],
        column: usize,
        range: (&Value, &Value),
        count: usize,
    ) -> Result<bool> {
        self.add_range(row, column, range, count)
    }

    fn array_shape(&self, table: &relational::Table) -> Option<ArrayShape> {
        self.grouping().array_shape(table)
    }

    fn keys_of(&self, row: &[Value]) -> Result<Vec<u8>> {
        self.keys_of(row)
    }

    fn next_edge(&self, micros: i64) -> Option<i64> {
        self.next_edge(micros)
    }

    fn group_of(&mut self, row: &[Value]) -> Result<usize> {
        self.group_of(row)
    }

    fn add_arrays(&mut self, of_rows: &[u32], numbers: &[usize], arrays: &[Option<Array<'_>>]) {
        self.add_arrays(of_rows, numbers, arrays);
    }
}

impl Target for Output<'_> {
    fn add(&mut self, row: &mut [Value]) -> Result<()> {
        self.add(row)
    }

    fn is_done(&self) -> bool {
        self.is_done()
    }

    fn wants_last(&self, table: &relational::Table) -> bool {
        self.plan.wants_last(table)
    }
}

/// Passes all matching rows to `output`, until it has enough.
async fn read(
    reader: &impl Reader,
    plan: &SelectPlan,
    inputs: Inputs<'_>,
    output: &mut (impl Target + Send),
) -> Result<()> {
    if !plan.joins.is_empty() || !plan.applies.is_empty() {
        return read_joined(reader, plan, inputs, output).await;
    }
    let skip = match plan.is_direct() {
        true => plan.limit.offset,
        false => 0,
    };
    let filter = plan.filter.as_ref();
    match &plan.source {
        Some(source) if let Some(hops) = &plan.hops => {
            hops::read_groups(reader, source, hops, filter, output).await
        }
        Some(source) => read_source(reader, source, filter, skip, output).await,
        None if skip == 0 && matches(filter, &[])? => output.add(&mut []),
        None => Ok(()),
    }
}

/// Returns whether a time is not before the one from which a time series has rows.
fn is_kept_time(kept: Option<(usize, Timestamp)>, time: &Value) -> bool {
    kept.is_none_or(|(_, cutoff)| relational::series::is_kept(cutoff, time))
}

/// Returns a filter without one of the conditions that all have to be true, or `None` if it
/// is only that one. If it is not found there, the filter stays as it is.
fn without(filter: &Expression, condition: &Expression) -> Option<Expression> {
    match filter {
        found if found == condition => None,
        Expression::And(all) if all.contains(condition) => {
            let mut rest: Vec<_> = all
                .iter()
                .filter(|each| *each != condition)
                .cloned()
                .collect();
            match rest.len() {
                0 => None,
                1 => rest.pop(),
                _ => Some(Expression::And(rest)),
            }
        }
        other => Some(other.clone()),
    }
}

/// Passes the matching rows of a table to `output`, without the first `skip` ones.
async fn read_source(
    reader: &impl Reader,
    Source { table, parts }: &Source,
    filter: Option<&Expression>,
    mut skip: usize,
    output: &mut (impl Target + Send),
) -> Result<()> {
    // Then all rows in the ranges match.
    let is_exact = matches!(&parts[..], [part] if part.is_exact());
    let mut row = vec![Value::Null; table.columns.len()];
    // A time series can have rows that are too old, and not deleted yet. They are not there
    // for anyone, wherever they are stored.
    let kept = table.series.as_ref().and_then(|series| {
        let cutoff = series.cutoff(reader.started().into())?;
        Some((series.time, cutoff))
    });
    let is_kept = |row: &[Value]| {
        kept.is_none_or(|(time, cutoff)| relational::series::is_kept(cutoff, &row[time]))
    };
    let filter_all = matches;
    let matches = |filter: Option<&Expression>, row: &[Value]| -> Result<bool> {
        Ok(is_kept(row) && filter_all(filter, row)?)
    };
    // Recent rows cannot be counted or skipped without their time then, and the time is
    // read before anything is asked of a row.
    let is_exact_in_tree = is_exact && kept.is_none();
    let with_time = |columns: &Columns| match kept {
        Some((time, _)) => {
            let mut wanted = columns.wanted(table.columns.len());
            wanted[time] = true;
            Columns::new(table, &wanted, &wanted)
        }
        None => columns.clone(),
    };
    if let Some(rows) = &table.rows {
        // Without ranges, the condition is never true.
        let is_possible = parts.iter().any(|part| !part.access.ranges.is_empty());
        for found in rows.iter().filter(|_| is_possible) {
            interrupt::check()?;
            if !matches(filter, found)? {
                continue;
            }
            if skip > 0 {
                skip -= 1;
                continue;
            }
            row[..found.len()].clone_from_slice(found);
            output.add(&mut row)?;
            if output.is_full() {
                output.flush().await?;
                if output.is_done() {
                    return Ok(());
                }
            }
        }
        return Ok(());
    }
    for (position, part) in parts.iter().enumerate() {
        // Each row is returned by the first part that it belongs to. The ranges of a part
        // can have rows that belong only to other parts.
        let is_only = parts.len() == 1 && part.condition.is_none();
        let access = &part.access;
        let matches_filter = &matches;
        let matches = |row: &[Value]| {
            if is_only {
                return matches(filter, row);
            }
            Ok(matches(filter, row)?
                && !is_in_any(&parts[..position], row)?
                && is_in_any(std::slice::from_ref(part), row)?)
        };
        let read_columns = with_time(&access.columns);
        // A full-text index says which rows to read, from all terms of the query.
        if let (Some(search), Some(asked)) = (access.search, &access.query) {
            let found = table.searches[search].find(reader, &asked.query).await?;
            let Some(keys) = found else {
                let reason = "a full-text index for a query that most rows match";
                return Err(Error::Unsupported(reason.into()));
            };
            // Without a phrase, these are exactly the rows that match it. So the texts of
            // the rows are not made into terms again, only the rest of the filter is checked.
            let knows = is_only && !asked.query.has_phrase();
            let rest = match (knows, filter) {
                (true, Some(filter)) => without(filter, &asked.condition),
                _ => filter.cloned(),
            };
            let mut keys = keys.into_iter();
            if knows && rest.is_none() {
                let skipped = skip.min(keys.len());
                keys.by_ref().take(skipped).for_each(drop);
                skip -= skipped;
                if let Some(add_rows) = output.counter() {
                    add_rows(keys.len());
                    continue;
                }
            }
            let mut finder = crate::btree::Finder::default();
            for key in keys {
                interrupt::check()?;
                let check = |row: &[Value]| match knows {
                    true => matches_filter(rest.as_ref(), row),
                    false => matches(row),
                };
                let columns = &read_columns;
                let found =
                    rows::find_match_at(reader, &mut finder, table, &key, columns, &mut row, check);
                if !found.await? {
                    continue;
                }
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                output.add(&mut row)?;
                if output.is_full() {
                    output.flush().await?;
                    if output.is_done() {
                        return Ok(());
                    }
                }
            }
            continue;
        }
        let index = access.index(table);
        let count = access.ranges.len();
        for position in 0..count {
            let range = match access.order {
                Order::Ascending => &access.ranges[position],
                Order::Descending => &access.ranges[count - 1 - position],
            };
            let (start, end) = (range.start(), range.end());
            let cursor = rows::scan(reader, table, index, start, end, access.order);
            let mut cursor = cursor.await?;
            if is_exact_in_tree {
                skip -= cursor.skip(skip).await?;
                if let Some(add_rows) = output.counter() {
                    add_rows(cursor.skip(usize::MAX).await?);
                    continue;
                }
            }
            if skip > 0 {
                let count_down = |_: &mut [Value]| {
                    skip -= 1;
                    Ok(skip > 0)
                };
                let columns = &with_time(&access.skip_columns);
                let skipping = cursor.for_each_match(columns, &mut row, matches, count_down);
                skipping.await?;
            }
            if skip > 0 {
                continue;
            }
            loop {
                let mut is_full = false;
                let add = |row: &mut [Value]| {
                    output.add(row)?;
                    is_full = output.is_full();
                    Ok(!is_full)
                };
                let reading = cursor.for_each_match(&read_columns, &mut row, matches, add);
                reading.await?;
                if !is_full {
                    break;
                }
                output.flush().await?;
                if output.is_done() {
                    return Ok(());
                }
            }
        }
        // The rows above are the recent ones of a time series. The others are in blocks.
        let (Some(limits), false) = (&access.blocks, access.ranges.is_empty()) else {
            continue;
        };
        let wanted = read_columns.wanted(table.columns.len());
        let Some(series) = &table.series else {
            continue;
        };
        // Only if the condition says which series it wants.
        let series_column = series
            .columns
            .first()
            .copied()
            .filter(|_| limits.has_series());
        // For some queries, the rows of a block are added as columns.
        let shape = output.array_shape(table).filter(|_| is_only);
        // Conditions on other columns are asked of each value. That is for numbers.
        let others = limits.others().filter(|others| {
            let is_number = |(column, _): &(usize, _)| {
                !matches!(table.columns[*column].column_type, Type::Text | Type::Uuid)
            };
            others.iter().all(is_number)
        });
        let columnar = shape.as_ref().zip(limits.time_range()).zip(others);
        let columnar = columnar.map(|((shape, (least, greatest)), others)| columns::Columnar {
            shape,
            limits,
            others,
            times: (
                kept.map_or(least, |(_, cutoff)| least.max(cutoff.micros())),
                greatest,
            ),
        });
        let seals = blocks::seals(reader, table).await?;
        // For the last row of each series, the rows that can be it are found first, and
        // the others are not read. They are added in the order that all rows are read in.
        let is_last = skip == 0 && is_only && output.wants_last(table);
        let places = match (is_last, limits.time_range(), limits.others()) {
            (true, Some((least, greatest)), Some([])) => {
                let least = kept.map_or(least, |(_, cutoff)| least.max(cutoff.micros()));
                last::find(reader, table, &seals, limits, (least, greatest)).await?
            }
            _ => None,
        };
        if let Some(places) = places {
            for ((seal, number), positions) in places {
                interrupt::check()?;
                let rows = blocks::read_block(reader, table, &seals[seal], number, &wanted);
                let mut rows = rows.await?;
                let mut at = 0;
                for position in positions {
                    while at < position {
                        rows.skip();
                        at += 1;
                    }
                    if !rows.next(&wanted, &mut row) {
                        break;
                    }
                    at += 1;
                    if !matches(&row)? {
                        continue;
                    }
                    output.add(&mut row)?;
                    if output.is_full() {
                        output.flush().await?;
                        if output.is_done() {
                            return Ok(());
                        }
                    }
                }
            }
            continue;
        }
        for seal in seals {
            for (number, block) in seal.blocks.iter().enumerate() {
                interrupt::check()?;
                if !limits.can_have(block) {
                    continue;
                }
                // Whether all of its rows are kept, or none of them.
                let is_old = |time: &Value| !is_kept_time(kept, time);
                if is_old(&block.time.1) {
                    continue;
                }
                // All of its rows match, so what the seal says about it can be enough.
                let is_whole =
                    (is_exact || is_only && limits.has_all(block)) && !is_old(&block.time.0);
                if is_whole && skip >= block.rows {
                    skip -= block.rows;
                    continue;
                }
                if is_whole && skip == 0 {
                    if let Some(add_rows) = output.counter() {
                        add_rows(block.rows);
                        continue;
                    }
                    let range = (&block.time.0, &block.time.1);
                    if output.add_range(&mut row, series.time, range, block.rows)? {
                        continue;
                    }
                }
                if skip == 0
                    && let Some(columnar) = &columnar
                    && columns::add_block(
                        reader,
                        table,
                        (&seal, number),
                        columnar,
                        &mut row,
                        output,
                    )
                    .await?
                {
                    continue;
                }
                let mut rows = blocks::read_block(reader, table, &seal, number, &wanted).await?;
                loop {
                    // Most rows of a block are of other series. This says so from one value,
                    // and the condition is still checked for the others.
                    if let Some(column) = series_column
                        && let Some(series) = rows.peek(column)
                        && !limits.is_series(&series)
                    {
                        rows.skip();
                        continue;
                    }
                    if !rows.next(&wanted, &mut row) {
                        break;
                    }
                    if !matches(&row)? {
                        continue;
                    }
                    if skip > 0 {
                        skip -= 1;
                        continue;
                    }
                    output.add(&mut row)?;
                    if output.is_full() {
                        output.flush().await?;
                        if output.is_done() {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn matches(filter: Option<&Expression>, row: &[Value]) -> Result<bool> {
    match filter {
        Some(filter) => Ok(filter.is_true(row)? == Some(true)),
        None => Ok(true),
    }
}

fn is_in_any(parts: &[Part], row: &[Value]) -> Result<bool> {
    for part in parts {
        let is_in = match &part.condition {
            Some(condition) => condition.is_true(row)? == Some(true),
            None => true,
        };
        if is_in {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Collects the rows of the result.
struct Output<'p> {
    plan: &'p SelectPlan,
    /// For each column of the result, the column of the table if its value can be
    /// moved instead of copied, because nothing after it needs it.
    moved: Vec<Option<usize>>,
    rows: Vec<Vec<Value>>,
    /// What `rows` and `seen` take.
    kept: Kept,
    /// How many rows are needed, with those that are skipped here and not before.
    needed: Option<usize>,
    /// What it is sorted by can be calculated twice, with the same result.
    is_repeatable: bool,
    /// When sorting, rows from here on are not needed.
    last: Option<Vec<Value>>,
    /// With DISTINCT, the rows so far, encoded.
    seen: HashSet<Vec<u8>>,
    /// With DISTINCT, the current row, encoded. Kept from row to row, so that one that was
    /// seen before needs no memory.
    encoded: Vec<u8>,
}

impl<'p> Output<'p> {
    fn new(plan: &'p SelectPlan) -> Self {
        let width = plan.group.as_ref().map_or(plan.row_width, Grouping::width);
        let mut used = vec![false; width];
        if let (None, true, Some(last)) = (&plan.group, plan.applies.is_empty(), plan.joins.last())
        {
            // The rows of the other tables can have more matches.
            used.fill(true);
            used[last.start..][..last.source.table.columns.len()].fill(false);
        }
        let from_last = plan.outputs.iter().rev().map(|output| {
            let moved = match output.expression {
                Expression::Column(column) if !used[column] => Some(column),
                _ => None,
            };
            output.expression.find_columns(&mut used);
            moved
        });
        let mut moved: Vec<_> = from_last.collect();
        moved.reverse();
        Self {
            plan,
            moved,
            rows: Vec::new(),
            kept: Kept::default(),
            needed: match plan.is_direct() {
                true => plan.limit.count,
                // Which rows are left is only known after sorting all of them.
                false if !plan.distinct_on.is_empty() || !plan.row_numbers.is_empty() => None,
                false => plan.limit.needed(),
            },
            is_repeatable: !(plan.sort.iter())
                .any(|key| plan.outputs[key.output].expression.is_random()),
            last: None,
            seen: HashSet::new(),
            encoded: Vec::new(),
        }
    }

    fn add(&mut self, row: &mut [Value]) -> Result<()> {
        if self.is_after_last(row)? {
            return Ok(()); // There are enough rows before this one.
        }
        // Most rows of DISTINCT were seen before, so this is asked before anything is made.
        let is_encoded = self.plan.distinct && self.encode_plain(row);
        if is_encoded && self.seen.contains(&self.encoded) {
            return Ok(());
        }
        let mut values = Vec::with_capacity(self.moved.len());
        for (output, moved) in self.plan.outputs.iter().zip(&self.moved) {
            values.push(match moved {
                Some(column) => std::mem::replace(&mut row[*column], Value::Null),
                None => output.expression.evaluate(row)?.into_owned(),
            });
        }
        if self.plan.distinct {
            if !is_encoded {
                self.encoded.clear();
                for value in &values {
                    encode_equal(&mut self.encoded, value);
                }
            }
            if !self.seen.insert(self.encoded.clone()) {
                return Ok(());
            }
            self.kept.add(self.encoded.len())?;
        }
        self.kept.add_row(&values)?;
        self.rows.push(values);
        if let Some(needed) = self.needed
            && !self.plan.sort.is_empty()
            && self.rows.len() >= needed.max(MIN_SORT).saturating_mul(2)
        {
            self.sort();
            let dropped = self.rows[needed..].iter().map(|row| size_of_row(row));
            self.kept.give_back(dropped.sum());
            self.rows.truncate(needed);
            self.last = self.rows.last().cloned();
        }
        Ok(())
    }

    /// Encodes the result of a row, if it only has columns and constants. Anything else is
    /// calculated once, as it can give another value the second time. Returns whether it did.
    fn encode_plain(&mut self, row: &[Value]) -> bool {
        self.encoded.clear();
        for output in &self.plan.outputs {
            match output.expression.plain(row) {
                Some(value) => encode_equal(&mut self.encoded, value),
                None => return false,
            }
        }
        true
    }

    /// Returns whether a row comes after all that are needed. Only calculates what it is sorted
    /// by, as this is true for most rows of a large table.
    fn is_after_last(&self, row: &[Value]) -> Result<bool> {
        let Some(last) = self.last.as_ref().filter(|_| self.is_repeatable) else {
            return Ok(false);
        };
        for key in &self.plan.sort {
            let value = self.plan.outputs[key.output].expression.evaluate(row)?;
            match compare_keys(key.direction, &value, &last[key.output]) {
                Ordering::Less => return Ok(false),
                Ordering::Equal => {}
                Ordering::Greater => return Ok(true),
            }
        }
        Ok(true)
    }

    /// Returns whether no more rows are needed.
    fn is_done(&self) -> bool {
        let limit = match self.plan.sort.is_empty() {
            true => self.needed,
            false => self.needed.filter(|needed| *needed == 0),
        };
        limit.is_some_and(|needed| self.rows.len() >= needed)
    }

    fn sort(&mut self) {
        // Keeps the order of equal rows, so that earlier ones stay first.
        self.rows
            .sort_by(|left, right| compare_rows(&self.plan.sort, left, right));
    }

    fn finish(mut self) -> Vec<Vec<Value>> {
        let plan = self.plan;
        for number in &plan.row_numbers {
            number.count(&mut self.rows);
        }
        if !plan.sort.is_empty() {
            self.sort();
        }
        let mut needed = match plan.row_numbers.is_empty() {
            true => self.needed,
            false => plan.limit.needed(),
        };
        if !plan.distinct_on.is_empty() {
            let key = |row: &[Value]| {
                let mut encoded = Vec::new();
                (plan.distinct_on.iter()).for_each(|key| encode_equal(&mut encoded, &row[*key]));
                encoded
            };
            self.rows.dedup_by(|row, before| key(row) == key(before));
            needed = plan.limit.needed();
        }
        if !plan.is_direct() {
            self.rows.truncate(needed.unwrap_or(usize::MAX));
            self.rows.drain(..plan.limit.offset.min(self.rows.len()));
        }
        if plan.width < plan.outputs.len() {
            self.rows
                .iter_mut()
                .for_each(|row| row.truncate(plan.width));
        }
        self.rows
    }
}

impl RowNumber {
    /// Numbers all rows, and leaves them where they are.
    fn count(&self, rows: &mut [Vec<Value>]) {
        let mut sorted: Vec<_> = (0..rows.len()).collect();
        sorted.sort_by(|left, right| {
            let (left, right) = (&rows[*left], &rows[*right]);
            compare_rows(&self.partition, left, right)
                .then_with(|| compare_rows(&self.order, left, right))
        });
        let mut number = 0;
        let mut before = None;
        for position in sorted {
            let is_same = before.is_some_and(|before: usize| {
                compare_rows(&self.partition, &rows[before], &rows[position]).is_eq()
            });
            number = if is_same { number + 1 } else { 1 };
            rows[position][self.output] = Value::Integer(number);
            before = Some(position);
        }
    }
}

/// With a limit, rows that are too many are removed only when there are at least twice
/// as many as this, so that sorting does not happen all the time.
const MIN_SORT: usize = 500;

fn compare_rows(keys: &[SortKey], left: &[Value], right: &[Value]) -> Ordering {
    let compare =
        |key: &SortKey| compare_keys(key.direction, &left[key.output], &right[key.output]);
    let mut orders = keys.iter().map(compare);
    orders
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

fn compare_keys(direction: Direction, left: &Value, right: &Value) -> Ordering {
    let Direction {
        descending,
        nulls_first,
    } = direction;
    match (left == &Value::Null, right == &Value::Null) {
        (true, true) => Ordering::Equal,
        (true, false) if nulls_first => Ordering::Less,
        (true, false) => Ordering::Greater,
        (false, true) if nulls_first => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            let order = left.compare(right).unwrap_or(Ordering::Equal);
            if descending { order.reverse() } else { order }
        }
    }
}

async fn insert<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    insert: &Insert,
    inputs: Inputs<'_>,
    firing: &mut Firing<'_>,
) -> Result<QueryResult> {
    let known = firing.known;
    let table = known.table(txn, &insert.table).await?;
    let positions = insert_positions(&table, insert)?;
    let defaults = Defaults::new(&table, inputs.now);
    let outputs = returning(&table, &insert.returning, inputs)?;
    let checks = Checks::new(txn, &table, known)?;
    let on_conflict = insert.on_conflict.as_ref();
    if on_conflict.is_some() {
        table.refuse_queue("have ON CONFLICT: every message is a new one")?;
    }
    if table.series.is_some() && on_conflict.is_some() {
        return Err(Error::InvalidTable(
            relational::series::NO_DUPLICATES.into(),
        ));
    }
    let upsert =
        on_conflict.map(|conflict| Upsert::new(&table, conflict, Parameters::Values(inputs)));
    let upsert = upsert.transpose()?;
    let mut progress = Progress::default();
    let mut inserted = Vec::new();
    // All rows are read before the first one is added, as they can be from the same table.
    let new_rows: Vec<Vec<Value>> = match &insert.source {
        InsertSource::Values(rows) => {
            let values = |row: &Vec<_>| {
                let values = row
                    .iter()
                    .zip(&positions)
                    .map(|(value, position)| match value {
                        Some(value) => {
                            evaluate(value, table.columns[*position].column_type, inputs)
                        }
                        None => defaults.value(*position),
                    });
                values.collect()
            };
            rows.iter().map(values).collect::<Result<_>>()?
        }
        InsertSource::Query(query) => {
            let result = select(txn, query, inputs, known).await?;
            check_inserted(&table, &positions, &result.types)?;
            result.rows
        }
    };
    let triggers = firing.begin(txn, &table, Event::Insert, &[]).await?;
    // As in PostgreSQL, ON CONFLICT DO UPDATE is both for the triggers of the statement.
    let for_update = match upsert.as_ref().and_then(Upsert::updated_columns) {
        Some(columns) => Some(firing.begin(txn, &table, Event::Update, columns).await?),
        None => None,
    };
    let mut count = 0;
    for values in new_rows {
        let mut row = defaults.row(&positions)?;
        for (position, value) in positions.iter().zip(values) {
            row[*position] = value;
        }
        let Some(row) = change::before_insert(txn, firing, &triggers, row).await? else {
            continue;
        };
        let row = match &upsert {
            None => {
                let row = rows::insert(txn, &table, row).await?;
                checks.row(&row)?;
                firing.changed(&triggers, None, Some(&row))?;
                row
            }
            Some(upsert) => {
                let triggers = (&triggers, for_update.as_ref());
                let applied = upsert.apply(txn, firing, triggers, &checks, row, &mut progress);
                let Some(row) = applied.await? else { continue };
                row
            }
        };
        count += 1;
        if !table.foreign_keys.is_empty() || !outputs.is_empty() {
            inserted.push(row);
        }
    }
    // After all rows, as they can refer to each other.
    foreign::check_parents(txn, known, &table, None, &inserted).await?;
    // Before other tables change, whose triggers AFTER that come later.
    for_update.into_iter().for_each(|each| firing.end(each));
    firing.end(triggers);
    progress.finish(txn, firing).await?;
    Ok(QueryResult {
        columns: outputs.iter().map(|output| output.name.clone()).collect(),
        types: outputs.iter().map(|output| output.value_type).collect(),
        rows: returned(&outputs, &inserted)?,
        changes: count,
    })
}

async fn update<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    update: &Update,
    inputs: Inputs<'_>,
    firing: &mut Firing<'_>,
) -> Result<QueryResult> {
    let known = firing.known;
    let plan = plan_update(txn, known, update, inputs).await?;
    // All rows are found before the first one changes. Otherwise a row that moves in
    // an index could be found again.
    let found = run_select(txn, &plan, inputs).await?.rows;
    let Some(Source { table, .. }) = &plan.source else {
        return Ok(QueryResult::default());
    };
    let changes = found.into_iter().map(|mut old| {
        let new = old.split_off(old.len() - table.columns.len());
        Change { old, new }
    });
    let changes: Vec<_> = changes.collect();
    let assigned = assigned_columns(table, &update.assignments)?;
    let checks = Checks::new(txn, table, known)?;
    let outputs = returning(table, &update.returning, inputs)?;
    let triggers = firing
        .begin(txn, &table.table, Event::Update, &assigned)
        .await?;
    // The rows are only copied if something looks at them afterwards. A trigger can change any
    // column.
    let mut keys = table.foreign_keys.iter();
    let has_new_parents = keys.any(|key| {
        triggers.has_before_row() || key.columns.iter().any(|column| assigned.contains(column))
    });
    let keep = has_new_parents || !outputs.is_empty();
    let update = change::update(txn, firing, &triggers, &checks, &assigned, changes, keep);
    let changed = update.await?;
    foreign::check_parents(txn, known, table, Some(&changed.columns), &changed.rows).await?;
    firing.end(triggers);
    foreign::after_update(txn, firing, changed.updated).await?;
    if table.queue.is_some() {
        // They may be there to take earlier than before.
        let count = usize::try_from(changed.count).unwrap_or(usize::MAX);
        txn.added_messages(table.id, count);
    }
    Ok(QueryResult {
        columns: outputs.iter().map(|output| output.name.clone()).collect(),
        types: outputs.iter().map(|output| output.value_type).collect(),
        rows: returned(&outputs, &changed.rows)?,
        changes: changed.count,
    })
}

/// Returns what RETURNING says about each of these rows.
fn returned(outputs: &[bind::Output], rows: &[Vec<Value>]) -> Result<Vec<Vec<Value>>> {
    if outputs.is_empty() {
        return Ok(Vec::new());
    }
    let returned = rows.iter().map(|row| {
        let values = outputs.iter().map(|output| output.expression.evaluate(row));
        values.map(|value| Ok(value?.into_owned())).collect()
    });
    returned.collect()
}

async fn delete<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    delete: &Delete,
    inputs: Inputs<'_>,
    firing: &mut Firing<'_>,
) -> Result<QueryResult> {
    let known = firing.known;
    let plan = plan_delete(txn, known, delete, inputs).await?;
    let found = run_select(txn, &plan, inputs).await?.rows;
    let Some(Source { table, .. }) = &plan.source else {
        return Ok(QueryResult::default());
    };
    let outputs = returning(table, &delete.returning, inputs)?;
    let triggers = firing.begin(txn, &table.table, Event::Delete, &[]).await?;
    let deleted = change::delete(txn, firing, &triggers, found).await?;
    let result = QueryResult {
        columns: outputs.iter().map(|output| output.name.clone()).collect(),
        types: outputs.iter().map(|output| output.value_type).collect(),
        rows: returned(&outputs, &deleted)?,
        // Without those that were deleted since they needed one of these.
        changes: deleted.len() as u64,
    };
    firing.end(triggers);
    foreign::after_delete(txn, firing, &table.table, deleted).await?;
    Ok(result)
}

const WAIT_ALONE: &str = "TAKE ... WAIT is only for a statement of its own on a connection. Not \
                          in a transaction or a function: they see the queue as it was when \
                          they began, so no message would ever come. Take without WAIT there";

/// Takes messages from a queue. Returns them with all their columns, and the receipt that
/// finds each one again.
async fn take<S: PageStore>(txn: &mut WriteTxn<'_, S>, take: &Take) -> Result<QueryResult> {
    if take.wait.is_some() {
        return Err(Error::InvalidQuery(WAIT_ALONE.into()));
    }
    let table = relational::find_table(txn, &take.table).await?;
    let count = usize::try_from(take.count).unwrap_or(usize::MAX);
    let mut rows = relational::queue::take(txn, &table, count, take.lease).await?;
    for row in &mut rows {
        let receipt = queue::receipt(&row[queue::VISIBLE_AT], &row[queue::ID]);
        row.push(receipt);
    }
    let outputs = taken_outputs(&table);
    Ok(QueryResult {
        columns: outputs.iter().map(|each| each.name.clone()).collect(),
        types: outputs.iter().map(|each| each.value_type).collect(),
        changes: rows.len() as u64,
        rows,
    })
}

async fn create_view<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    create: &CreateView,
) -> Result<QueryResult> {
    let view = relational::View {
        name: create.name.clone(),
        query: create.query.clone(),
        columns: create.columns.clone(),
        unknown: relational::UnknownFields::default(),
    };
    if create.if_not_exists && relational::find_view(txn, &view.name).await?.is_some() {
        return Ok(QueryResult::default());
    }
    // Finds mistakes now, and not only when someone uses it.
    let prepared = Prepared::new(&view.query)?;
    let invalid = |reason| {
        Err(Error::InvalidTable(format!(
            "view {:?} {reason}",
            view.name
        )))
    };
    let mut names = prepared.describe(txn, &[]).await?.columns;
    if view.columns.len() > names.len() {
        return invalid("has more names than columns");
    }
    for (name, new) in names.iter_mut().zip(&view.columns) {
        name.clone_from(new);
    }
    let mut seen = HashSet::new();
    if !names
        .iter()
        .all(|name| seen.insert(name.to_ascii_lowercase()))
    {
        return invalid("has two columns with the same name");
    }
    if let Some(expanded) = prepared.expand(txn).await?
        && expanded.views.iter().any(|used| used.is_called(&view.name))
    {
        return invalid("uses itself");
    }
    relational::create_view(txn, &view, create.or_replace).await?;
    Ok(QueryResult::default())
}

async fn create_table<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    create: &CreateTable,
    inputs: Inputs<'_>,
) -> Result<QueryResult> {
    let columns = create.columns.iter();
    let columns = columns.map(|column| new_column(column, inputs));
    let columns = columns.collect::<Result<_>>()?;
    let created = match (&create.series, &create.queue) {
        (_, Some(definition)) => {
            let queue = Queue::new(definition.lease, definition.retry.flatten());
            relational::create_queue_table(txn, &create.name, columns, queue).await
        }
        (Some(series), _) => {
            let (name, time) = (&create.name, &series.time);
            let series_columns = names(&series.columns);
            let created = relational::create_series_table(
                txn,
                name,
                columns,
                &series_columns,
                time,
                series.keep,
            );
            created.await
        }
        (None, None) => {
            relational::create_table(txn, &create.name, columns, &names(&create.primary_key)).await
        }
    };
    match created {
        Err(Error::TableExists(_)) if create.if_not_exists => return Ok(QueryResult::default()),
        result => result?,
    };
    for unique in &create.unique {
        add_unique(txn, &create.name, unique).await?;
    }
    for foreign_key in &create.foreign_keys {
        add_foreign_key(txn, &create.name, foreign_key).await?;
    }
    for each in &create.checks {
        check::add(txn, &create.name, each).await?;
    }
    Ok(QueryResult::default())
}

async fn add_unique<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &str,
    unique: &Unique,
) -> Result<()> {
    let default_name = || format!("{table}_{}_key", unique.columns.join("_"));
    let name = unique.name.clone().unwrap_or_else(default_name);
    let columns = names(&unique.columns).into_iter();
    let columns: Vec<_> = columns.map(|name| (name, Order::Ascending)).collect();
    relational::create_unique_constraint(txn, &name, table, &columns).await?;
    Ok(())
}

async fn add_foreign_key<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &str,
    foreign_key: &ForeignKeyDefinition,
) -> Result<()> {
    let default_name = || format!("{table}_{}_fkey", foreign_key.columns.join("_"));
    let new = NewForeignKey {
        name: &foreign_key.name.clone().unwrap_or_else(default_name),
        columns: &names(&foreign_key.columns),
        parent: &foreign_key.parent,
        parent_columns: &names(&foreign_key.parent_columns),
        on_delete: foreign_key.on_delete,
        on_update: foreign_key.on_update,
    };
    relational::add_foreign_key(txn, table, new).await?;
    Ok(())
}

fn new_column(column: &ColumnDefinition, inputs: Inputs<'_>) -> Result<Column> {
    let default = match &column.default {
        Some(syntax::Expression::Now) => DefaultValue::Now,
        Some(syntax::Expression::RandomUuid) => DefaultValue::RandomUuid,
        Some(default) => evaluate(default, column.column_type, inputs)?.into(),
        None => DefaultValue::default(),
    };
    Ok(Column {
        name: column.name.clone(),
        column_type: column.column_type,
        size: column.size,
        not_null: column.not_null,
        default,
        missing: Value::Null,
        numbering: column.numbering,
        unknown: relational::UnknownFields::default(),
    })
}

async fn alter_table<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    alter: &AlterTable,
    inputs: Inputs<'_>,
) -> Result<QueryResult> {
    match relational::find_table(txn, &alter.name).await {
        Err(Error::TableNotFound(_)) if alter.if_exists => return Ok(QueryResult::default()),
        // OWNER TO, which changes nothing, can also be for a view.
        Err(Error::TableNotFound(_))
            if alter.changes.is_empty()
                && relational::find_view(txn, &alter.name).await?.is_some() => {}
        result => {
            let table = result?;
            for change in &alter.changes {
                check_series_change(&table, change)?;
                check_queue_change(&table, change)?;
            }
        }
    }
    let views = working_views(txn, &alter.name).await?;
    // RENAME TO changes it for the changes after it.
    let mut name = alter.name.clone();
    for change in &alter.changes {
        let name = &mut name;
        match change {
            TableChange::AddColumn {
                column,
                if_not_exists,
                checks,
            } => {
                let column = new_column(column, inputs)?;
                match relational::add_column(txn, name, column).await {
                    Err(Error::ColumnExists(_)) if *if_not_exists => continue,
                    result => result?,
                };
                for each in checks {
                    check::add(txn, name, each).await?;
                }
            }
            TableChange::AddConstraint(Constraint::PrimaryKey(columns)) => {
                relational::add_primary_key(txn, name, &names(columns)).await?;
            }
            TableChange::AddConstraint(Constraint::Unique(unique)) => {
                add_unique(txn, name, unique).await?;
            }
            TableChange::AddConstraint(Constraint::Check(new)) => {
                check::add(txn, name, new).await?;
            }
            TableChange::AddConstraint(Constraint::ForeignKey(foreign_key)) => {
                add_foreign_key(txn, name, foreign_key).await?;
            }
            TableChange::DropColumn {
                name: column,
                if_exists,
                cascade,
            } => match relational::drop_column(txn, name, column, *cascade).await {
                Err(Error::ColumnNotFound(_)) if *if_exists => {}
                result => {
                    result?;
                }
            },
            TableChange::RenameColumn { old, new } => {
                relational::rename_column(txn, name, old, new).await?;
            }
            TableChange::Keep(keep) => relational::set_keep(txn, name, *keep).await?,
            TableChange::Lease(lease) => {
                relational::set_queue(txn, name, Some(*lease), None).await?;
            }
            TableChange::Retry(retry) => {
                relational::set_queue(txn, name, None, Some(*retry)).await?;
            }
            TableChange::RenameTable(new) => {
                relational::rename_table(txn, name, new).await?;
                name.clone_from(new);
            }
            TableChange::SetNotNull { column, not_null } => {
                relational::set_not_null(txn, name, column, *not_null).await?;
            }
            TableChange::SetDefault { column, default } => {
                let table = relational::find_table(txn, name).await?;
                let position = table.positions(&[column])?[0];
                let column_type = table.columns[position].column_type;
                let default = match default {
                    None => None,
                    Some(syntax::Expression::Now) => Some(DefaultValue::Now),
                    Some(syntax::Expression::RandomUuid) => Some(DefaultValue::RandomUuid),
                    Some(default) => Some(evaluate(default, column_type, inputs)?.into()),
                };
                relational::set_default(txn, name, column, default).await?;
            }
            TableChange::SetType {
                column,
                column_type,
                size,
                using,
            } => {
                let table = relational::find_table(txn, name).await?;
                set_type(txn, &table, column, (*column_type, *size), using.as_ref()).await?;
            }
            TableChange::DropConstraint {
                name: constraint,
                if_exists,
            } => match relational::drop_constraint(txn, name, constraint).await {
                Err(Error::ConstraintNotFound(_)) if *if_exists => {}
                result => {
                    result?;
                }
            },
            TableChange::RenameConstraint { old, new } => {
                relational::rename_constraint(txn, name, old, new).await?;
            }
        }
    }
    for (view, query) in views {
        if let Err(error) = query.describe(txn, &[]).await {
            let reason =
                format!("view {view:?} would not work any more ({error}), so drop it first");
            return Err(Error::InvalidTable(reason));
        }
    }
    Ok(QueryResult::default())
}

/// Fails for a change that a time series cannot have. Most of them would have to read or to
/// write all rows, and the old ones are in blocks.
fn check_series_change(table: &relational::Table, change: &TableChange) -> Result<()> {
    if table.series.is_none() {
        return Ok(());
    }
    let later = "get a check after it was created";
    match change {
        TableChange::AddColumn { checks, .. } if checks.is_empty() => Ok(()),
        TableChange::AddColumn { .. } => table.refuse_series(later),
        TableChange::RenameColumn { .. }
        | TableChange::Keep(_)
        | TableChange::Lease(_)
        | TableChange::Retry(_)
        | TableChange::RenameTable(_)
        | TableChange::SetDefault { .. }
        | TableChange::DropConstraint { .. }
        | TableChange::RenameConstraint { .. } => Ok(()),
        TableChange::AddConstraint(Constraint::Check(_)) => table.refuse_series(later),
        TableChange::AddConstraint(Constraint::ForeignKey(_)) => {
            table.refuse_series("have a foreign key")
        }
        TableChange::AddConstraint(Constraint::PrimaryKey(_) | Constraint::Unique(_)) => Err(
            Error::InvalidTable(relational::series::NO_DUPLICATES.into()),
        ),
        TableChange::DropColumn { .. } => table.refuse_series("drop a column"),
        TableChange::SetNotNull { .. } => {
            table.refuse_series("change whether a column can be NULL")
        }
        TableChange::SetType { .. } => table.refuse_series("change the type of a column"),
    }
}

/// Fails for a change that a queue cannot have. What it needs to find its messages stays
/// as it is: its own columns and its key. See `relational::queue` for what is checked below.
fn check_queue_change(table: &relational::Table, change: &TableChange) -> Result<()> {
    match change {
        TableChange::AddConstraint(Constraint::Unique(_)) => {
            table.refuse_queue("have anything unique")
        }
        _ => Ok(()),
    }
}

/// Returns the views that may use a table, and work now. Their queries are only texts, so a
/// change of the table could make them fail.
async fn working_views<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    table: &str,
) -> Result<Vec<(String, Prepared)>> {
    let mut found = Vec::new();
    let table = table.to_ascii_lowercase();
    for view in relational::list_views(txn).await? {
        if !view.query.to_ascii_lowercase().contains(&table) {
            continue;
        }
        let Ok(query) = Prepared::new(&view.query) else {
            continue;
        };
        if query.describe(txn, &[]).await.is_ok() {
            found.push((view.name, query));
        }
    }
    Ok(found)
}

/// Gives a column another type. Each row gets the old value, or what `using` calculates from
/// the old row, as the new type.
async fn set_type<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &relational::Table,
    column: &str,
    (column_type, size): (Type, relational::Size),
    using: Option<&syntax::Expression>,
) -> Result<()> {
    let position = table.positions(&[column])?[0];
    let old = &table.columns[position];
    // A text that is too long is an error when it is stored, and not cut off as by a cast.
    let cast_size = match column_type {
        Type::Decimal => size,
        _ => relational::Size::Any,
    };
    let cast = |value: syntax::Expression| {
        syntax::Expression::Cast(Box::new(value), column_type, cast_size)
    };
    let old_value = syntax::Expression::Column {
        table: None,
        name: old.name.clone(),
    };
    let now = txn.started().into();
    let convert = check::read_value(now, table, &cast(using.cloned().unwrap_or(old_value)))?;
    let default = match &old.default {
        DefaultValue::Constant(value) => {
            let value = cast(syntax::Expression::Constant(value.clone()));
            DefaultValue::Constant(
                check::read_value(now, table, &value)?
                    .evaluate(&[])?
                    .into_owned(),
            )
        }
        other => other.clone(),
    };
    let new = Column {
        name: old.name.clone(),
        column_type,
        size,
        not_null: old.not_null,
        default,
        missing: Value::Null,
        numbering: old.numbering,
        unknown: relational::UnknownFields::default(),
    };
    let convert = |row: &[Value]| convert.evaluate(row).map(std::borrow::Cow::into_owned);
    let table = relational::change_column(txn, &table.name, column, new, convert).await?;
    check::check_all(txn, &table).await
}

async fn create_index<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    create: &CreateIndex,
) -> Result<QueryResult> {
    let default_name = default_index_name(create);
    let name = create.name.as_ref().unwrap_or(&default_name);
    let mut number = 0;
    loop {
        let name = match number {
            0 => name.clone(),
            number => format!("{name}{number}"),
        };
        let result = match (create.is_full_text, &create.columns[..]) {
            (true, [(KeyPart::Column(text) | KeyPart::Expression(text), _)]) => {
                relational::create_search_index(txn, &name, &create.table, text).await
            }
            _ => {
                let result = relational::create_partial_index(
                    txn,
                    &name,
                    &create.table,
                    &create.columns,
                    create.unique,
                    create.condition.as_deref(),
                );
                result.await
            }
        };
        match result {
            // This fails before it changes anything.
            Err(Error::IndexExists(_) | Error::TableExists(_) | Error::SequenceExists(_))
                if create.name.is_none() =>
            {
                number += 1
            }
            Err(Error::IndexExists(_)) if create.if_not_exists => break,
            result => {
                result?;
                break;
            }
        }
    }
    Ok(QueryResult::default())
}

/// Returns the name that PostgreSQL would choose if it is free, such as `users_lower_idx`.
fn default_index_name(create: &CreateIndex) -> String {
    let mut names: Vec<String> = Vec::new();
    for (part, _) in &create.columns {
        let name = match part {
            KeyPart::Column(name) => name.clone(),
            KeyPart::Expression(text) => {
                let is_part = |character: char| character.is_alphanumeric() || character == '_';
                let end = text.find(|character| !is_part(character));
                let (word, rest) = text.split_at(end.unwrap_or(0));
                match !word.is_empty() && rest.trim_start().starts_with('(') {
                    true => word.to_lowercase(),
                    false => "expr".to_owned(),
                }
            }
        };
        let numbers = std::iter::once(String::new()).chain((1..).map(|number| number.to_string()));
        let mut free = numbers.map(|number| format!("{name}{number}"));
        names.extend(free.find(|name| !names.contains(name)));
    }
    format!("{}_{}_idx", create.table, names.join("_"))
}

fn names(names: &[String]) -> Vec<&str> {
    names.iter().map(String::as_str).collect()
}
