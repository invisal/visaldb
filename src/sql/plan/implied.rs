//! Finds out whether a partial index has all rows that a query needs: those for which the
//! condition of the query is true must all meet that of the index.

use std::{cmp::Ordering, ops::Bound};

use super::Limits;
use crate::{
    relational::{Index, Value},
    sql::{expression::Expression, syntax::Comparison},
};

/// Try no more combinations of values than this.
const MAX_COMBINATIONS: usize = 100;

impl Limits<'_> {
    /// Returns whether the index has all rows within the limits. If it is not certain, this
    /// is false. `not_null` has columns that are not NULL in those rows for other reasons.
    pub fn has_all_rows(&self, index: &Index, not_null: &[usize]) -> bool {
        let condition = index.condition.as_ref();
        condition.is_none_or(|condition| self.implies(condition.expression(), not_null))
    }

    fn implies(&self, wanted: &Expression, not_null: &[usize]) -> bool {
        use Expression as E;

        if self.is_impossible || self.conditions.contains(wanted) {
            return true;
        }
        let is_implied = match wanted {
            E::And(all) => return all.iter().all(|each| self.implies(each, not_null)),
            E::Or(all) => all.iter().any(|each| self.implies(each, not_null)),
            E::Not(inner) => match &**inner {
                E::IsNull(value) => match **value {
                    E::Column(column) => not_null.contains(&column) || self.is_never_null(column),
                    _ => false,
                },
                _ => false,
            },
            _ => false,
        };
        is_implied || self.is_true_for_all_values(wanted) || self.is_within(wanted)
    }

    fn is_never_null(&self, column: usize) -> bool {
        let limit = &self.columns[column];
        let has_bound = (&limit.start, &limit.end) != (&Bound::Unbounded, &Bound::Unbounded);
        let has_values =
            (limit.values.as_ref()).is_some_and(|values| !values.contains(&Value::Null));
        // A comparison with NULL is not true.
        let is_column = |value: &Expression| *value == Expression::Column(column);
        let mut conditions = self.conditions.iter();
        self.table.key_column(column).not_null
            || has_bound
            || has_values
            || conditions.any(|condition| match condition {
                Expression::Compare(Comparison::Distinct | Comparison::NotDistinct, ..) => false,
                Expression::Compare(_, left, right) => is_column(left) || is_column(right),
                Expression::Like(value, ..) => is_column(value),
                _ => false,
            })
    }

    /// Tries all values that the columns of the condition can have, if those are known.
    fn is_true_for_all_values(&self, wanted: &Expression) -> bool {
        if !only_compares(wanted) {
            return false;
        }
        let mut used = vec![false; self.table.columns.len()];
        wanted.find_columns(&mut used);
        let mut rows = vec![vec![Value::Null; used.len()]];
        for column in (0..used.len()).filter(|column| used[*column]) {
            let Some(values) = &self.columns[column].values else {
                return false;
            };
            if rows.len() * values.len() > MAX_COMBINATIONS {
                return false;
            }
            let longer = rows.iter().flat_map(|row| {
                values.iter().map(|value| {
                    let mut row = row.clone();
                    row[column] = value.clone();
                    row
                })
            });
            rows = longer.collect();
        }
        rows.iter()
            .all(|row| matches!(wanted.is_true(row), Ok(Some(true))))
    }

    /// Returns whether the condition is a range that has all values within the limits.
    fn is_within(&self, wanted: &Expression) -> bool {
        let mut range = Limits::none(self.table);
        range.add(wanted);
        // Otherwise the range can be larger than the condition says.
        if !range.is_exact || range.is_impossible {
            return false;
        }
        let mut columns = self.columns.iter().zip(&range.columns);
        columns.all(|(own, range)| {
            range.values.is_none()
                && is_inside(&own.start, &range.start, Ordering::Greater)
                && is_inside(&own.end, &range.end, Ordering::Less)
        })
    }
}

/// Returns whether a bound lets nothing through that the other one does not. `inside` is how
/// values inside of the other bound compare with it.
fn is_inside(own: &Bound<Value>, other: &Bound<Value>, inside: Ordering) -> bool {
    let (Bound::Included(limit) | Bound::Excluded(limit)) = other else {
        return true;
    };
    let (Bound::Included(value) | Bound::Excluded(value)) = own else {
        return false;
    };
    match value.compare(limit) {
        Some(Ordering::Equal) => {
            matches!(own, Bound::Excluded(_)) || matches!(other, Bound::Included(_))
        }
        order => order == Some(inside),
    }
}

/// Returns whether the result is the same for all values that are equal. A cast to a text, for
/// example, can tell 1.0 from 1.00.
fn only_compares(condition: &Expression) -> bool {
    use Expression as E;

    let is_plain = |value: &E| matches!(value, E::Column(_) | E::Constant(_));
    match condition {
        E::Column(_) | E::Constant(_) => true,
        E::And(all) | E::Or(all) => all.iter().all(only_compares),
        E::Not(inner) => only_compares(inner),
        E::IsNull(value) | E::InList(value, _) => is_plain(value),
        E::Compare(_, left, right) | E::Like(left, right, _) => is_plain(left) && is_plain(right),
        E::Between(value, low, high) => is_plain(value) && is_plain(low) && is_plain(high),
        E::In(value, list) => is_plain(value) && list.iter().all(is_plain),
        _ => false,
    }
}
