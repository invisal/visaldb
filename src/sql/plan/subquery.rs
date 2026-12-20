//! Plans subqueries that use columns of the queries around them.
//!
//! Such a subquery adds a column with its result to each row of the query around it, after
//! all joins. From there on, that is a column like any other.

use std::{cell::RefCell, sync::Arc};

use super::{SelectPlan, Shape, bind, find_tables, infer_types, plan_bound, scope_tables, shape};
use crate::{
    Error, Result,
    btree::Reader,
    relational::{Table, Type},
    sql::{
        bind::{Inputs, OuterColumn, Output, Outside, Parameters, Scope, SubqueryInfo},
        expression::Expression,
        prepared::Known,
        syntax::{Comparison, FromTable, Subquery, Wanted},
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
) -> Result<Vec<SubqueryInfo>> {
    if subqueries.is_empty() {
        return Ok(Vec::new());
    }
    let root: Vec<Arc<Table>> = find_tables(reader, known, from).await?;
    let mut tables = Vec::new();
    for subquery in subqueries {
        tables.push(find_tables(reader, known, &subquery.select.from).await?);
    }

    let mut infos: Vec<SubqueryInfo> = Vec::new();
    for (position, subquery) in subqueries.iter().enumerate() {
        let mut around = Vec::new();
        let mut parent = subquery.parent;
        while let Some(position) = parent {
            around.push(scope_tables(
                &subqueries[position].select.from,
                &tables[position],
            ));
            parent = subqueries[position].parent;
        }
        around.push(scope_tables(from, &root));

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
        let outer = RefCell::new(outer);
        let outside = Outside {
            around: &around,
            used: &outer,
        };
        let select = &subquery.select;
        let outputs = infer_types(
            &select.from,
            &tables[position],
            select.filter.as_ref(),
            types,
            &infos,
            Some(outside),
            |scope| shape(select, scope),
        )?;
        let columns: Vec<_> = outputs.iter().map(|output| output.value_type).collect();
        infos.push(SubqueryInfo {
            value_type: result_type(subquery.wanted, &columns)?,
            outer: outer.into_inner(),
        });
    }
    Ok(infos)
}

/// Returns the type of what a subquery finds. `columns` are the types of its result.
fn result_type(wanted: Wanted, columns: &[Option<Type>]) -> Result<Option<Type>> {
    match (wanted, columns) {
        (Wanted::Exists, _) => Ok(Some(Type::Boolean)),
        (_, [column]) => Ok(*column),
        _ => {
            let reason = "a query inside an expression must have one column";
            Err(Error::InvalidQuery(reason.to_owned()))
        }
    }
}

/// Plans a subquery for certain values of its outer columns.
pub async fn plan_subquery(
    reader: &impl Reader,
    known: &Known,
    subquery: &Subquery,
    inputs: Inputs<'_>,
) -> Result<SelectPlan> {
    let select = &subquery.select;
    let outputs = |scope: &Scope<'_>| {
        let mut shape = shape(select, scope)?;
        // Reads no more rows than needed.
        shape.limit.count = shape.limit.count.or(match subquery.wanted {
            Wanted::Exists => Some(1),
            Wanted::Value => Some(2),
            Wanted::List => None,
        });
        Ok(shape)
    };
    let filter = select.filter.as_ref();
    super::plan(reader, known, &select.from, filter, inputs, outputs).await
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
    if select.limit.is_some() || select.offset.is_some() || select.having.is_some() {
        return Ok(None);
    }
    let inputs = Inputs {
        values: None,
        ..inputs
    };
    let tables = find_tables(reader, known, &select.from).await?;
    let applied = RefCell::new(Vec::new());
    let parameters = Parameters::Values(inputs);
    let outputs = |scope: &Scope<'_>| shape(select, scope);
    let filter = select.filter.as_ref();
    let bound = bind(&select.from, &tables, filter, parameters, &applied, outputs)?;
    let (mut shape, filter, mut on) = bound;
    if !applied.borrow().is_empty() {
        return Ok(None);
    }

    let mut conditions = Vec::new();
    filter
        .into_iter()
        .for_each(|filter| split_and(filter, &mut conditions));
    for (on, from) in on.iter_mut().zip(&select.from) {
        if !from.is_left {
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
            let mut arguments = group.aggregates.iter().flat_map(|each| &each.argument);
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
    let from = &select.from;
    let filter = all_of(others);
    let plan = plan_bound(reader, known, from, tables, (shape, filter, on), Vec::new()).await?;
    Ok(Some(AllAtOnce {
        plan,
        keys,
        is_aggregate,
    }))
}

/// Adds each part of `a AND b` to the list.
fn split_and(expression: Expression, list: &mut Vec<Expression>) {
    match expression {
        Expression::And(all) => all.into_iter().for_each(|part| split_and(part, list)),
        expression => list.push(expression),
    }
}

fn all_of(mut conditions: Vec<Expression>) -> Option<Expression> {
    match conditions.len() {
        0 | 1 => conditions.pop(),
        _ => Some(Expression::And(conditions)),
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
                let arguments = arguments.flat_map(|each| &mut each.argument);
                group.keys.iter_mut().chain(arguments).for_each(place);
            }
            None => {
                let outputs = self.outputs.iter_mut();
                outputs.for_each(|output| place(&mut output.expression));
            }
        }
    }

    /// Returns about how many rows this reads.
    pub fn rows_read(&self) -> u64 {
        let of_source = |source: &super::Source| -> u64 {
            let parts = source.parts.iter();
            parts.map(|part| part.access.rows).sum()
        };
        let mut rows = self.source.as_ref().map_or(0, of_source);
        for join in &self.joins {
            rows += match &join.method {
                super::Method::Hash { .. } => of_source(&join.source),
                super::Method::Lookup(_) => rows,
            };
        }
        match self.limit.needed() {
            // Then it can stop early.
            Some(needed) if self.is_direct() && self.has_exact_ranges() => rows.min(needed as u64),
            _ => rows,
        }
    }
}
