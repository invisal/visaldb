//! Combines the rows of several queries: UNION, EXCEPT and INTERSECT.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use crate::{
    Error, Result,
    relational::{Value, encode_equal},
    sql::{
        bind::{Found, FoundResult, ResultColumn},
        syntax::{Combined, Operation},
    },
};

/// Combines rows from the first query to the last. For all of these, NULL is equal to NULL,
/// unlike in a condition.
pub fn combine(
    combined: &[Combined],
    found: &[Found],
    columns: &[ResultColumn],
) -> Result<Vec<Vec<Value>>> {
    let mut rows: Vec<Vec<Value>> = Vec::new();
    // The encoded rows, if there are no duplicates so far.
    let mut seen: Option<HashSet<Vec<u8>>> = None;
    for (position, part) in combined.iter().enumerate() {
        let FoundResult::Rows(relation) = &found[part.query].result else {
            let reason = "combining queries that depend on a row";
            return Err(Error::Unsupported(reason.into()));
        };
        let part_rows = relation.rows.iter().flat_map(|rows| rows.iter());
        let part_rows = part_rows.map(|row| convert(row, columns));
        if position == 0 {
            rows.extend(part_rows);
            continue;
        }
        if part.operation == Operation::Union {
            if part.is_all {
                rows.extend(part_rows);
                seen = None;
                continue;
            }
            let mut known = seen.take().unwrap_or_else(|| remove_duplicates(&mut rows));
            rows.extend(part_rows.filter(|row| known.insert(encode(row))));
            seen = Some(known);
            continue;
        }
        let is_except = part.operation == Operation::Except;
        if part.is_all {
            // Each row stands for one that is equal to it, and not for all of them.
            let mut counts: HashMap<_, usize> = HashMap::new();
            part_rows.for_each(|row| *counts.entry(encode(&row)).or_default() += 1);
            rows.retain(|row| {
                let left = counts.get_mut(&encode(row)).filter(|count| **count > 0);
                let has_one = left.map(|count| *count -= 1).is_some();
                has_one != is_except
            });
            // Removing rows makes no duplicates, but the list would have too many.
            seen = None;
        } else {
            let others: HashSet<_> = part_rows.map(|row| encode(&row)).collect();
            let mut known = HashSet::new();
            rows.retain(|row| {
                let row = encode(row);
                others.contains(&row) != is_except && known.insert(row)
            });
            seen = Some(known);
        }
    }
    Ok(rows)
}

/// Returns the row with the types of the result, which can be another one for numbers and dates.
fn convert(row: &[Value], columns: &[ResultColumn]) -> Vec<Value> {
    let values = row.iter().zip(columns);
    let values = values.map(|(value, column)| match (value, column.value_type) {
        (
            Value::Integer(_) | Value::Decimal(_) | Value::Date(_) | Value::Timestamp(_),
            Some(wanted),
        ) => {
            let accepted = wanted.accept(Cow::Borrowed(value));
            accepted.map_or(Value::Null, Cow::into_owned)
        }
        _ => value.clone(),
    });
    values.collect()
}

fn remove_duplicates(rows: &mut Vec<Vec<Value>>) -> HashSet<Vec<u8>> {
    let mut known = HashSet::new();
    rows.retain(|row| known.insert(encode(row)));
    known
}

fn encode(row: &[Value]) -> Vec<u8> {
    let mut encoded = Vec::new();
    row.iter()
        .for_each(|value| encode_equal(&mut encoded, value));
    encoded
}
