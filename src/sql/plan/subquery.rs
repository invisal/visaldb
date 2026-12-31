//! Plans subqueries that use columns of the queries around them.
//!
//! Such a subquery adds a column with its result to each row of the query around it, after
//! all joins. From there on, that is a column like any other.

use std::cell::{Cell, RefCell};

use super::{
    BoundParts, Joined, LastWay, Relation, SelectPlan, Shape, Tables, all_of, bind, described,
    find_tables, infer_types, plan_bound, read_tables, shape,
};
use crate::{
    Error, Result,
    btree::Reader,
    relational::Type,
    sql::{
        bind::{
            Inputs, OuterColumn, Output, Outside, Parameters, ResultColumn, Scope, SubqueryInfo,
            common_type, expect_sortable,
        },
        expression::Expression,
        plpgsql::Variables,
        prepared::Known,
        syntax::{
            self, Combined, Comparison, FromTable, Operation, Select, SelectItem, Subquery, Wanted,
        },
    },
};

/// Finds the result of a subquery for each row.
pub struct Apply {
    /// The position of the subquery in the statement.
    pub subquery: usize,
    /// The values for its outer columns.
    pub arguments: Vec<Expression>,
    /// For IN, what to look for in the result.
    pub value: Option<Expression>,
    /// Which rows to keep, now that the result is known.
    pub filter: Option<Expression>,
    /// Where the result is in the row.
    pub column: usize,
}

/// What binding found: a subquery that has to run for each row.
pub struct Applied {
    pub subquery: usize,
    pub arguments: Vec<Expression>,
    pub value: Option<Expression>,
}

/// Finds out which outer columns each subquery uses, and the types of their results. `from`
/// is that of the statement.
pub async fn analyze(
    reader: &impl Reader,
    known: &Known,
    from: &[FromTable],
    subqueries: &[Subquery],
    types: &mut Vec<Option<Type>>,
    variables: Option<&Variables<'_>>,
) -> Result<Vec<SubqueryInfo>> {
    if subqueries.is_empty() {
        return Ok(Vec::new());
    }
    let root = read_tables(reader, known, from).await?;
    let mut tables = Vec::new();
    for subquery in subqueries {
        tables.push(read_tables(reader, known, &subquery.select.from).await?);
    }

    let mut infos: Vec<SubqueryInfo> = Vec::new();
    for (position, subquery) in subqueries.iter().enumerate() {
        let mut outer_tables = Vec::new();
        let (mut inner, mut inner_position) = (subquery, position);
        // A view only knows its own tables, wherever it is used.
        while !inner.is_view {
            let parent_from = match inner.parent {
                Some(parent) => (&subqueries[parent].select.from[..], &tables[parent][..]),
                None => (from, &root[..]),
            };
            outer_tables.push(match (inner.wanted, inner.parent) {
                // A function in FROM knows the tables before it.
                (Wanted::Rows, _) if inner.is_lateral => {
                    let me = Some(inner_position);
                    let before = parent_from.0.iter().position(|each| each.query == me);
                    let before = before.unwrap_or(0);
                    described(&parent_from.0[..before], &parent_from.1[..before], &infos)
                }
                // A query in FROM does not know the tables next to it.
                (Wanted::Rows, _) => described(&[], &[], &infos),
                (_, Some(parent)) => {
                    described(&subqueries[parent].select.from, &tables[parent], &infos)
                }
                (_, None) => described(from, &root, &infos),
            });
            match inner.parent {
                Some(parent) => (inner, inner_position) = (&subqueries[parent], parent),
                None => break,
            }
        }
        let around: Vec<_> = outer_tables.iter().map(Tables::scope).collect();

        // What the subqueries inside of this one need from further out.
        let mut outer: Vec<OuterColumn> = Vec::new();
        for (info, inner) in infos.iter().zip(subqueries) {
            if inner.parent != Some(position) {
                continue;
            }
            for column in info.outer.iter().filter(|column| column.level > 0) {
                if !outer.iter().any(|known| known.is_called_like(column)) {
                    let mut column = column.clone();
                    column.level -= 1;
                    outer.push(column);
                }
            }
        }
        if !subquery.combined.is_empty() {
            infos.push(SubqueryInfo {
                value_type: None,
                columns: combined_columns(&subquery.combined, &infos)?,
                outer,
                is_inline: false,
            });
            continue;
        }
        let outer = RefCell::new(outer);
        let outside = Outside {
            around: &around,
            used: &outer,
        };
        let select = &subquery.select;
        let is_group = Cell::new(false);
        let outputs = infer_types(
            &select.from,
            &described(&select.from, &tables[position], &infos),
            select.filter.as_ref(),
            types,
            (
                &infos,
                Some(outside),
                variables.filter(|_| !is_in_view(subqueries, position)),
            ),
            |scope| {
                let shape = shape(select, scope)?;
                is_group.set(shape.group.is_some());
                Ok(shape)
            },
        )?;
        let columns: Vec<_> = outputs.iter().map(|output| output.value_type).collect();
        let outer = outer.into_inner();
        let is_table = subquery.wanted == Wanted::Rows;
        let mut inside = infos.iter().zip(subqueries);
        let is_inline = is_table
            && !is_group.get()
            && !select.distinct
            && select.row_numbers().next().is_none()
            && select.order.is_empty()
            && select.limit.is_none()
            && select.offset.is_none()
            && !select.from.is_empty()
            // A function in FROM can use the tables before it, which are next to it then. In
            // a LATERAL query, also those before that query.
            && outer.iter().all(|column| is_lateral_up_to(subqueries, position, column.level))
            // Then its rows are combined with those of others.
            && subquery.parent.is_none_or(|parent| subqueries[parent].combined.is_empty())
            && inside.all(|(info, each)| each.parent != Some(position) || info.outer.is_empty() || info.is_inline)
            // Without a match, all columns must be NULL, also those that are calculated.
            && (!is_left(from, subqueries, position) || has_only_columns(select));
        infos.push(SubqueryInfo {
            value_type: result_type(subquery.wanted, &columns)?,
            outer,
            columns: match is_table {
                true => result_columns(subquery, outputs)?,
                false => Vec::new(),
            },
            is_inline,
        });
    }
    Ok(infos)
}

/// Returns whether this is the query of a view, or a part of it. It knows no variables of the
/// function that uses the view.
pub fn is_in_view(subqueries: &[Subquery], position: usize) -> bool {
    let first = Some(&subqueries[position]);
    let mut all = std::iter::successors(first, |each| Some(&subqueries[each.parent?]));
    all.any(|each| each.is_view)
}

/// Returns the columns of a UNION, EXCEPT or INTERSECT. The names are those of the first
/// query.
fn combined_columns(combined: &[Combined], infos: &[SubqueryInfo]) -> Result<Vec<ResultColumn>> {
    let mut columns: Vec<ResultColumn> = Vec::new();
    for (position, part) in combined.iter().enumerate() {
        let others = &infos[part.query].columns;
        if position == 0 {
            columns.clone_from(others);
            continue;
        }
        let name = part.operation.name();
        if others.len() != columns.len() {
            return Err(Error::InvalidQuery(format!(
                "{name} needs the same number of columns on both sides, not {} and {}",
                columns.len(),
                others.len()
            )));
        }
        for (column, other) in columns.iter_mut().zip(others) {
            column.value_type = match (column.value_type, other.value_type) {
                (None, one) | (one, None) => one,
                (Some(one), Some(other)) => match common_type(one, other) {
                    None => {
                        let reason = format!("{name} cannot combine {one} with {other}");
                        return Err(Error::InvalidQuery(reason));
                    }
                    common => common,
                },
            };
            if !part.is_all || part.operation != Operation::Union {
                expect_sortable(column.value_type, name)?;
            }
        }
    }
    Ok(columns)
}

/// Returns whether this query in FROM comes after LEFT JOIN.
fn is_left(from: &[FromTable], subqueries: &[Subquery], position: usize) -> bool {
    let from = match subqueries[position].parent {
        Some(parent) => &subqueries[parent].select.from,
        None => from,
    };
    let mut from = from.iter();
    from.any(|each| each.query == Some(position) && each.is_left)
}

/// Returns whether a query returns columns of one table as they are.
fn has_only_columns(select: &Select) -> bool {
    let is_column = |item: &SelectItem| match item {
        SelectItem::All | SelectItem::AllOf(_) => true,
        SelectItem::Expression { expression, .. } => {
            matches!(expression, syntax::Expression::Column { .. })
        }
    };
    matches!(&select.from[..], [only] if only.query.is_none()) && select.items.iter().all(is_column)
}

/// Returns the columns of a query in FROM, with the names that it gives them.
fn result_columns(subquery: &Subquery, outputs: Vec<Output>) -> Result<Vec<ResultColumn>> {
    if subquery.columns.len() > outputs.len() {
        return Err(Error::InvalidQuery(format!(
            "{} has {} columns, but names for {}",
            subquery.name,
            outputs.len(),
            subquery.columns.len()
        )));
    }
    let mut names = subquery.columns.iter().cloned();
    let columns = outputs.into_iter().map(|output| ResultColumn {
        name: names.next().unwrap_or(output.name),
        value_type: output.value_type,
    });
    Ok(columns.collect())
}

/// Returns the type of what a subquery finds. `columns` are the types of its result.
fn result_type(wanted: Wanted, columns: &[Option<Type>]) -> Result<Option<Type>> {
    match (wanted, columns) {
        (Wanted::Exists, _) => Ok(Some(Type::Boolean)),
        (Wanted::Rows, _) => Ok(None),
        (_, [column]) => Ok(*column),
        _ => {
            let reason = "a query inside an expression must have one column";
            Err(Error::InvalidQuery(reason.to_owned()))
        }
    }
}

/// Returns whether a subquery and those around it are functions or LATERAL queries in FROM,
/// up to the one whose tables before it a column of this `level` is in.
fn is_lateral_up_to(subqueries: &[Subquery], position: usize, level: usize) -> bool {
    let mut each = &subqueries[position];
    for _ in 0..level {
        match each.parent {
            Some(parent) if each.is_lateral => each = &subqueries[parent],
            _ => return false,
        }
    }
    each.is_lateral
}

/// Plans a subquery for certain values of its outer columns.
pub async fn plan_subquery(
    reader: &impl Reader,
    known: &Known,
    subquery: &Subquery,
    inputs: Inputs<'_>,
    last: Option<&LastWay>,
) -> Result<SelectPlan> {
    let select = &subquery.select;
    let outputs = |scope: &Scope<'_>| {
        let mut shape = shape(select, scope)?;
        // Reads no more rows than needed.
        shape.limit.count = shape.limit.count.or(match subquery.wanted {
            Wanted::Exists => Some(1),
            Wanted::Value => Some(2),
            Wanted::List | Wanted::Rows => None,
        });
        Ok(shape)
    };
    let filter = select.filter.as_ref();
    super::plan_again(reader, known, &select.from, filter, inputs, outputs, last).await
}

/// How to find the results for all values of the outer columns at once. The plan returns
/// the keys, followed by the column of the subquery, which EXISTS does not have.
pub struct AllAtOnce {
    pub plan: SelectPlan,
    /// What the keys must be equal to. The columns are the arguments.
    pub keys: Vec<Expression>,
    /// There is one row for each key, and also a result for keys without rows.
    pub is_aggregate: bool,
}

/// Plans a subquery for all values of its outer columns. This is only possible if it just
/// compares them with something of its own, as in `WHERE own = outer`.
pub async fn plan_all_at_once(
    reader: &impl Reader,
    known: &Known,
    subquery: &Subquery,
    inputs: Inputs<'_>,
) -> Result<Option<AllAtOnce>> {
    let select = &subquery.select;
    if select.limit.is_some()
        || select.offset.is_some()
        || select.having.is_some()
        || !select.distinct_on.is_empty()
        || select.row_numbers().next().is_some()
    {
        return Ok(None);
    }
    let inputs = Inputs {
        values: None,
        ..inputs
    };
    let tables = find_tables(reader, known, &select.from, inputs).await?;
    let applied = RefCell::new(Vec::new());
    let parameters = Parameters::Values(inputs);
    let outputs = |scope: &Scope<'_>| shape(select, scope);
    let filter = select.filter.as_ref();
    let bound = bind(&select.from, &tables, filter, parameters, &applied, outputs)?;
    let BoundParts {
        mut shape,
        filter,
        mut on,
    } = bound;
    if !applied.borrow().is_empty() {
        return Ok(None);
    }

    let mut conditions = Vec::new();
    filter
        .into_iter()
        .for_each(|filter| split_and(filter, &mut conditions));
    for (on, joined) in on.iter_mut().zip(&tables.joined) {
        if !joined.is_left {
            on.take()
                .into_iter()
                .for_each(|on| split_and(on, &mut conditions));
        }
    }
    let (mut own_keys, mut keys, mut others) = (Vec::new(), Vec::new(), Vec::new());
    for condition in conditions {
        if !condition.has_outer() {
            others.push(condition);
            continue;
        }
        let Expression::Compare(Comparison::Equal, left, right) = condition else {
            return Ok(None);
        };
        let (own, outer) = match left.has_outer() {
            true => (*right, *left),
            false => (*left, *right),
        };
        if own.has_outer() || outer.has_columns() {
            return Ok(None);
        }
        own_keys.push(own);
        keys.push(outer.replace_leaves(&mut |leaf| match leaf {
            Expression::Outer(position) => Expression::Column(position),
            leaf => leaf,
        }));
    }
    if keys.is_empty() || on.iter().flatten().any(Expression::has_outer) {
        return Ok(None);
    }

    shape.outputs.truncate(shape.width);
    shape.sort.clear();
    let is_aggregate = match &mut shape.group {
        None => false,
        Some(group) => {
            let mut arguments = group.aggregates.iter().flat_map(|each| each.parts());
            let is_simple = group.keys.is_empty() && subquery.wanted == Wanted::Value;
            if !is_simple || arguments.any(Expression::has_outer) {
                return Ok(None);
            }
            group.keys = std::mem::take(&mut own_keys);
            let count = group.keys.len();
            for output in &mut shape.outputs {
                let expression = std::mem::replace(&mut output.expression, super::NOTHING);
                // The keys come before the aggregates.
                output.expression = expression.replace_leaves(&mut |leaf| match leaf {
                    Expression::Column(column) => Expression::Column(column + count),
                    leaf => leaf,
                });
            }
            own_keys = (0..count).map(Expression::Column).collect();
            true
        }
    };
    if subquery.wanted == Wanted::Exists {
        shape.outputs.clear();
    }
    let has_outer = |output: &Output| output.expression.has_outer();
    if shape.outputs.iter().any(has_outer) {
        return Ok(None);
    }
    let outputs = own_keys.into_iter().map(|expression| Output {
        name: String::new(),
        is_alias: false,
        expression,
        value_type: None,
    });
    let outputs: Vec<_> = outputs.chain(shape.outputs).collect();
    let shape = Shape {
        width: outputs.len(),
        outputs,
        ..shape
    };
    let bound = BoundParts {
        shape,
        filter: all_of(others),
        on,
    };
    let plan = plan_bound(reader, known, tables, bound, Vec::new(), None).await?;
    Ok(Some(AllAtOnce {
        plan,
        keys,
        is_aggregate,
    }))
}

/// How to find the results for several values of the outer columns.
pub struct Batch {
    /// Returns the number of the values, followed by the column of the subquery, which EXISTS
    /// does not have. A number can be there several times, or not at all.
    pub plan: SelectPlan,
    /// There is one row for each number, and also a result for those without rows.
    pub is_aggregate: bool,
}

/// Plans a subquery for several values of its outer columns. `values` has a row for each, which
/// ends with its number. They are joined with the tables of the subquery like any other table,
/// so the rows for them can be looked up, or found with a hash table.
pub async fn plan_batch(
    reader: &impl Reader,
    known: &Known,
    subquery: &Subquery,
    values: Relation,
    inputs: Inputs<'_>,
) -> Result<Option<Batch>> {
    let select = &subquery.select;
    if select.limit.is_some()
        || select.offset.is_some()
        || select.having.is_some()
        || select.from.is_empty()
        || !select.distinct_on.is_empty()
        || select.row_numbers().next().is_some()
    {
        return Ok(None);
    }
    let inputs = Inputs {
        values: None,
        ..inputs
    };
    let mut tables = find_tables(reader, known, &select.from, inputs).await?;
    let applied = RefCell::new(Vec::new());
    let parameters = Parameters::Values(inputs);
    let outputs = |scope: &Scope<'_>| shape(select, scope);
    let filter = select.filter.as_ref();
    let bound = bind(&select.from, &tables, filter, parameters, &applied, outputs)?;
    let BoundParts {
        mut shape,
        filter,
        mut on,
    } = bound;
    if !applied.borrow().is_empty() {
        return Ok(None);
    }

    // The values come after the columns of all tables.
    let widths = tables.joined.iter().map(|each| each.relation.columns.len());
    let start: usize = widths.sum();
    let number = Expression::Column(start + inputs.outer.len());
    let place = |expression: Expression| {
        expression.replace_leaves(&mut |leaf| match leaf {
            Expression::Outer(position) => Expression::Column(start + position),
            leaf => leaf,
        })
    };
    for (on, joined) in on.iter_mut().zip(&tables.joined) {
        if joined.is_left && on.as_ref().is_some_and(Expression::has_outer) {
            return Ok(None);
        }
        *on = on.take().map(place);
    }

    shape.outputs.truncate(shape.width);
    shape.sort.clear();
    let is_aggregate = match &mut shape.group {
        None => false,
        Some(group) => {
            let mut outputs = shape.outputs.iter();
            let has_outer = outputs.any(|output| output.expression.has_outer());
            if !group.keys.is_empty() || subquery.wanted != Wanted::Value || has_outer {
                return Ok(None);
            }
            group.keys = vec![number.clone()];
            for aggregate in &mut group.aggregates {
                for part in aggregate.parts_mut() {
                    *part = place(std::mem::replace(part, super::NOTHING));
                }
            }
            true
        }
    };
    for output in &mut shape.outputs {
        let expression = std::mem::replace(&mut output.expression, super::NOTHING);
        output.expression = match is_aggregate {
            false => place(expression),
            // The number comes before the aggregates.
            true => expression.replace_leaves(&mut |leaf| match leaf {
                Expression::Column(column) => Expression::Column(column + 1),
                leaf => leaf,
            }),
        };
    }
    if subquery.wanted == Wanted::Exists {
        shape.outputs.clear();
        shape.distinct = true;
        shape.only_exists = tables.joined.len() == 1;
    }
    let first = Output {
        name: String::new(),
        is_alias: false,
        expression: match is_aggregate {
            true => Expression::Column(0),
            false => number,
        },
        value_type: None,
    };
    shape.outputs.insert(0, first);
    shape.width = shape.outputs.len();

    tables.joined.push(Joined {
        relation: values,
        is_left: false,
    });
    on.push(None);
    let bound = BoundParts {
        shape,
        filter: filter.map(place),
        on,
    };
    let plan = plan_bound(reader, known, tables, bound, Vec::new(), None).await?;
    Ok(Some(Batch { plan, is_aggregate }))
}

/// Adds each part of `a AND b` to the list.
fn split_and(expression: Expression, list: &mut Vec<Expression>) {
    match expression {
        Expression::And(all) => all.into_iter().for_each(|part| split_and(part, list)),
        expression => list.push(expression),
    }
}

/// Takes the parts of a condition that need the result of a subquery.
pub fn take_conditions(condition: &mut Option<Expression>, taken: &mut Vec<Expression>) {
    if !condition.as_ref().is_some_and(Expression::has_subquery) {
        return;
    }
    let mut parts = Vec::new();
    condition
        .take()
        .into_iter()
        .for_each(|condition| split_and(condition, &mut parts));
    let (with, without) = parts.into_iter().partition(Expression::has_subquery);
    taken.extend::<Vec<_>>(with);
    *condition = all_of(without);
}

/// Orders the subqueries so that those for conditions come first, each with the conditions
/// that can be checked after it. The others only run for the rows that are left.
pub fn order(applied: Vec<Applied>, conditions: Vec<Expression>) -> Vec<Apply> {
    let mut left: Vec<_> = applied.into_iter().map(Some).collect();
    let mut applies: Vec<Apply> = Vec::new();
    let count = left.len();
    for condition in conditions.into_iter().map(Some).chain([None]) {
        let mut needed = vec![condition.is_none(); count];
        if let Some(condition) = &condition {
            condition.find_subqueries(&mut needed);
        }
        // The value of IN can need others, which are always before it.
        for position in (0..count).rev() {
            if let (true, Some(applied)) = (needed[position], &left[position])
                && let Some(value) = &applied.value
            {
                value.find_subqueries(&mut needed);
            }
        }
        for (position, applied) in left.iter_mut().enumerate() {
            if let Some(applied) = applied.take_if(|_| needed[position]) {
                applies.push(Apply {
                    subquery: applied.subquery,
                    arguments: applied.arguments,
                    value: applied.value,
                    filter: None,
                    column: position,
                });
            }
        }
        if let (Some(condition), Some(last)) = (condition, applies.last_mut()) {
            last.filter = match last.filter.take() {
                None => Some(condition),
                Some(filter) => Some(Expression::And(vec![filter, condition])),
            };
        }
    }
    applies
}

fn rows_of(source: &super::Source) -> u64 {
    source.parts.iter().map(|part| part.access.rows).sum()
}

impl SelectPlan {
    /// Puts the columns with the results of subqueries after those of the tables, which is
    /// where everything else finds them from now on.
    pub(super) fn place_subqueries(&mut self) {
        if self.applies.is_empty() {
            return;
        }
        let start = self.row_width;
        self.row_width += self.applies.len();
        let place = |expression: &mut Expression| {
            let taken = std::mem::replace(expression, super::NOTHING);
            *expression = taken.replace_leaves(&mut |leaf| match leaf {
                Expression::Subquery(position) => Expression::Column(start + position),
                leaf => leaf,
            });
        };
        for apply in &mut self.applies {
            apply.column += start;
            let parts = apply.arguments.iter_mut().chain(&mut apply.value);
            parts.chain(&mut apply.filter).for_each(place);
        }
        match &mut self.group {
            Some(group) => {
                let arguments = group.aggregates.iter_mut();
                let arguments = arguments.flat_map(|each| each.parts_mut());
                group.keys.iter_mut().chain(arguments).for_each(place);
            }
            None => {
                let outputs = self.outputs.iter_mut();
                outputs.for_each(|output| place(&mut output.expression));
            }
        }
    }

    /// Returns about how many rows this reads from the first table.
    pub fn source_rows(&self) -> u64 {
        self.source.as_ref().map_or(0, rows_of)
    }

    /// Returns about how many rows this reads.
    pub fn rows_read(&self) -> u64 {
        let mut rows = match &self.hops {
            Some(hops) => hops.groups,
            None => self.source_rows(),
        };
        for join in &self.joins {
            rows += match &join.method {
                super::Method::Hash { .. } => rows_of(&join.source),
                super::Method::Lookup(lookup) if join.only_first => {
                    (rows as f64 * lookup.rows.min(1.0)).ceil() as u64
                }
                super::Method::Lookup(lookup) => (rows as f64 * lookup.rows).ceil() as u64,
            };
        }
        match self.limit.needed() {
            // Then it can stop early.
            Some(needed) if self.is_direct() && self.has_exact_ranges() => rows.min(needed as u64),
            _ => rows,
        }
    }
}
