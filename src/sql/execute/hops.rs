//! Reads one row of each group, instead of all rows. `plan/hops.rs` decides when.

use super::{Target, matches};
use crate::{
    Result,
    btree::{Order, Reader},
    relational::{Value, rows::GroupCursor},
    sql::{
        expression::Expression,
        plan::{Hops, Source},
        syntax::Function,
    },
};

/// Passes the groups of the source to `output`, until it has enough.
pub async fn read_groups(
    reader: &impl Reader,
    Source { table, parts }: &Source,
    hops: &Hops,
    filter: Option<&Expression>,
    output: &mut (impl Target + Send),
) -> Result<()> {
    let [part] = &parts[..] else {
        return Ok(());
    };
    let access = &part.access;
    let index = access.index.map(|index| &table.indexes[index]);
    let mut row = vec![Value::Null; table.columns.len()];
    let mut found = row.clone();
    let mut left = hops.most;
    let mut ranges: Vec<_> = access.ranges.iter().collect();
    if access.order == Order::Descending {
        ranges.reverse();
    }
    for range in ranges {
        let bounds = (range.start(), range.end());
        let count = hops.columns;
        let mut groups = GroupCursor::new(reader, table, index, bounds, access.order, count)?;
        while left > 0 && groups.next(&access.columns, &mut row).await? {
            left -= 1;
            if !matches(filter, &row)? {
                continue;
            }
            let count = match hops.counts {
                true => groups.rows().await?,
                false => 1,
            };
            let mut extremes = Vec::with_capacity(hops.extremes.len());
            for extreme in &hops.extremes {
                extremes.push(match (extreme, hops.next) {
                    (Some(function), Some((column, order))) => {
                        let is_max = *function == Function::Max;
                        let columns = &access.columns;
                        let search = groups.extreme(is_max, order, columns, &mut found);
                        Some(match search.await? {
                            true => std::mem::replace(&mut found[column], Value::Null),
                            false => Value::Null,
                        })
                    }
                    _ => None,
                });
            }
            output.add_same(&mut row, count, &extremes)?;
            if output.is_done() {
                return Ok(());
            }
        }
        if left > 0 {
            continue;
        }
        // There are many small groups, so reading each row takes less time.
        let mut rest = groups.into_rest().await?;
        let mut is_done = false;
        let add = |row: &mut [Value]| {
            output.add(row)?;
            is_done = output.is_done();
            Ok(!is_done)
        };
        let is_match = |row: &[Value]| matches(filter, row);
        let reading = rest.for_each_match(&access.columns, &mut row, is_match, add);
        reading.await?;
        if is_done {
            return Ok(());
        }
    }
    Ok(())
}
