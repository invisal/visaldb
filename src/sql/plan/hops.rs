//! Plans to read one row of each group, and not all rows.
//!
//! With an index on `status`, all rows with the same status are next to each other, and the tree
//! knows how many there are between two keys. So `SELECT status, count(*) ... GROUP BY status`
//! hops from the first row of one status to the first of the next one. This is also how to find
//! the values for DISTINCT, and `max(created_at)` for each team with an index on both.

use super::{Access, Goal, Limits, Needed, Part, RANGE_COST, Relation, SelectPlan, Source, way};
use crate::{
    Result,
    btree::{Order, Reader},
    relational::{Table, rows},
    sql::{expression::Expression, group::Aggregate, prepared::Known, syntax::Function},
};

/// Cost of finding one key and the row there, where 1 is the cost of the next row of a table.
/// Measured with all pages in memory.
pub(super) const HOP_COST: u64 = 15;

/// Does not look for hops if everything costs less than this, as planning takes time too.
const MIN_COST: u64 = 200;

/// How to go from one group of rows to the next.
#[derive(Debug)]
pub struct Hops {
    /// The rows of a group have the same values in so many of the first columns.
    pub columns: usize,
    /// Whether something needs the number of rows in each group.
    pub counts: bool,
    /// For each aggregate, whether it is the smallest or the largest value of the column after
    /// those of the group. Then it is in the first or the last row there.
    pub extremes: Vec<Option<Function>>,
    /// That column, and its order in the index.
    pub next: Option<(usize, Order)>,
    /// After so many groups, reads the rest row by row. Then there are many more groups than
    /// expected, and it must not take much longer than without hops.
    pub most: u64,
    /// About how many groups there are.
    pub groups: u64,
}

impl SelectPlan {
    /// Returns how to read only one row of each group, if that is possible and costs less than
    /// `cost`. The order of the rows is that of the goal if the last value is true.
    pub(super) async fn find_hops(
        &self,
        reader: &impl Reader,
        known: &Known,
        table: &Relation,
        needed: &Needed,
        goal: &Goal,
        cost: u64,
    ) -> Result<Option<(Access, Hops, bool)>> {
        let is_possible = self.applies.is_empty()
            && self.apart.is_empty()
            && self.distinct_on.is_empty()
            && self.row_numbers.is_empty()
            && table.rows.is_none()
            && !self.filter.as_ref().is_some_and(Expression::is_random);
        let aggregates = match &self.group {
            _ if !is_possible || cost < MIN_COST => return Ok(None),
            Some(group) => &group.aggregates[..],
            None if self.distinct => &[],
            None => return Ok(None),
        };
        if !aggregates.iter().all(can_hop) {
            return Ok(None);
        }

        // What must be the same for all rows of a group. MIN and MAX of a column can do without.
        let mut same = vec![false; table.columns.len()];
        match &self.group {
            Some(group) => (group.keys.iter()).for_each(|key| key.find_columns(&mut same)),
            None => {
                let outputs = self.outputs.iter();
                outputs.for_each(|output| output.expression.find_columns(&mut same));
            }
        }
        let is_extreme = |each: &&Aggregate| extreme_of(each).is_some();
        for aggregate in aggregates.iter().filter(|each| !is_extreme(each)) {
            let argument = aggregate.argument.iter();
            argument.for_each(|argument| argument.find_columns(&mut same));
        }

        let mut limits = Limits::none(table);
        if let Some(filter) = &self.filter {
            limits.add(filter);
        }
        let mut total = None;
        let mut best: Option<(u64, Access, Hops, bool)> = None;
        let indexes = (0..table.indexes.len()).map(Some);
        for index in std::iter::once(None).chain(indexes) {
            let Some(mut access) = way(&limits, needed, index) else {
                continue;
            };
            let Some(mut hops) = self.hops_of(table, &access, aggregates, same.clone()) else {
                continue;
            };
            let total = match total {
                Some(total) => total,
                None => {
                    let all = std::ops::Bound::Unbounded;
                    *total.insert(rows::estimate(reader, table, None, all, all).await?)
                }
            };
            access.rows = access.count_rows(reader, table).await?;
            let per_group = known.rows_per_key(reader, table, index, hops.columns, total as f64);
            let groups = access.rows as f64 / per_group.await?.max(1.0);
            hops.groups = (groups.ceil() as u64).max(1);

            let order = goal.order_of(&access, &limits);
            let mut expected = hops.groups;
            if self.distinct
                && (order.is_some() || !goal.has_order())
                && let Some(needed) = self.limit.needed()
            {
                expected = expected.min(needed as u64); // It stops after them.
            }
            let extremes = hops.extremes.iter().flatten().count();
            let hop_cost = HOP_COST * (1 + u64::from(hops.counts) + extremes as u64);
            let hop_all = access.ranges.len() as u64 * RANGE_COST + expected * hop_cost;
            let lowest = best.as_ref().map_or(cost, |(lowest, ..)| *lowest);
            if hop_all >= lowest {
                continue;
            }
            hops.most = access.cost(access.rows, 0) / hop_cost;
            access.order = order.unwrap_or(Order::Ascending);
            best = Some((hop_all, access, hops, order.is_some()));
        }
        Ok(best.map(|(_, access, hops, is_sorted)| (access, hops, is_sorted)))
    }

    /// Returns the hops for one way to read the rows, if it has all that they need. `same` has
    /// the columns that must be the same in a group.
    fn hops_of(
        &self,
        table: &Table,
        access: &Access,
        aggregates: &[Aggregate],
        mut same: Vec<bool>,
    ) -> Option<Hops> {
        if access.search.is_some() {
            return None; // Sorted by term, and a row is there once for each of its terms.
        }
        let key = table.primary_key.iter().copied();
        let (sorted_by, orders): (Vec<_>, Vec<_>) = match access.index(table) {
            Some(index) => {
                let columns = index.columns.iter().copied();
                let columns = columns.zip(index.orders.iter().copied());
                columns
                    .chain(key.map(|column| (column, Order::Ascending)))
                    .unzip()
            }
            None => key.map(|column| (column, Order::Ascending)).unzip(),
        };
        // Only the key is read, so everything has to be in it.
        if !access.columns.only_key() || access.ranges.is_empty() {
            return None;
        }
        // Then all rows of a group match, or none.
        if let (false, Some(filter)) = (access.is_exact, &self.filter) {
            filter.find_columns(&mut same);
        }
        let position_of = |column: usize| sorted_by.iter().position(|each| *each == column);
        let mut columns = 0;
        for column in (0..same.len()).filter(|column| same[*column]) {
            columns = columns.max(position_of(column)? + 1);
        }
        if columns == 0 {
            return None;
        }
        let mut next = None;
        let mut extremes = Vec::new();
        for aggregate in aggregates {
            let position = match extreme_of(aggregate) {
                Some(column) => position_of(column)?,
                None => 0,
            };
            if position > columns {
                return None;
            }
            if position == columns {
                next = Some((sorted_by[position], orders[position]));
            }
            extremes.push((position == columns).then_some(aggregate.function));
        }
        let counts = aggregates
            .iter()
            .zip(&extremes)
            .any(|(aggregate, is_extreme)| {
                aggregate.function == Function::Count && !aggregate.distinct && is_extreme.is_none()
            });
        Some(Hops {
            columns,
            counts,
            extremes,
            next,
            most: 0,
            groups: 0,
        })
    }

    /// Reads the rows with hops from now on.
    pub(super) fn use_hops(
        &mut self,
        table: Relation,
        (access, hops, is_sorted): (Access, Hops, bool),
        goal: &Goal,
    ) {
        self.use_order(is_sorted, goal);
        if let Some(group) = &mut self.group {
            group.only_first = false;
        }
        self.hops = Some(hops);
        self.source = Some(Source {
            table,
            parts: vec![Part {
                access,
                condition: None,
            }],
        });
    }
}

/// Returns whether an aggregate can be calculated from the values of the group and the number of
/// its rows, or from the first or last value in it.
fn can_hop(aggregate: &Aggregate) -> bool {
    let is_random = aggregate
        .argument
        .as_ref()
        .is_some_and(Expression::is_random);
    let is_simple = aggregate.order.is_empty() && !is_random;
    is_simple
        && match aggregate.function {
            Function::Count | Function::Min | Function::Max => true,
            Function::Sum | Function::Average => aggregate.distinct,
            Function::StringAgg | Function::ArrayAgg => false,
        }
}

/// Returns the column of `min(column)` and `max(column)`.
fn extreme_of(aggregate: &Aggregate) -> Option<usize> {
    match (aggregate.function, &aggregate.argument) {
        (Function::Min | Function::Max, Some(Expression::Column(column))) => Some(*column),
        _ => None,
    }
}
