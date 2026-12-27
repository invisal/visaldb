//! Looks for mistakes in what is stored, such as an index that does not match its table.

use std::collections::{HashMap, HashSet};

use super::{
    Index, Table, Value,
    catalog::{self, list_tables},
    encode_key,
    key::split_key,
    list_functions, prefix_range, rows,
};
use crate::{
    Result,
    btree::{Order, Reader},
};

/// Stops looking after this many problems.
const MAX_PROBLEMS: usize = 100;

/// Reads everything, and returns a text for each problem. Nobody can cause these with SQL, so
/// each one is a mistake in this program, or comes from damage that the checksums missed.
///
/// Damage that makes something unreadable is an error instead.
pub async fn check_integrity(reader: &impl Reader) -> Result<Vec<String>> {
    let tables = list_tables(reader).await?;
    let mut problems = Vec::new();
    check_functions(reader, &tables, &mut problems).await?;
    check_names(&tables, &mut problems);
    let counts = check_keys(reader, &tables, &mut problems).await?;
    for table in &tables {
        if table.series.is_some() {
            super::blocks::check(reader, table, &mut problems).await?;
        }
        check_table(reader, &tables, table, &counts, &mut problems).await?;
    }
    problems.truncate(MAX_PROBLEMS);
    Ok(problems)
}

/// Checks that every trigger has its function.
async fn check_functions(
    reader: &impl Reader,
    tables: &[Table],
    problems: &mut Vec<String>,
) -> Result<()> {
    let functions = list_functions(reader).await?;
    for table in tables {
        for trigger in &table.triggers {
            let mut names = functions.iter().map(|function| &function.name);
            if !names.any(|name| name.eq_ignore_ascii_case(&trigger.function)) {
                let (name, table) = (&trigger.name, &table.name);
                problems.push(format!(
                    "trigger {name:?} of table {table:?}: its function does not exist"
                ));
            }
        }
    }
    Ok(())
}

/// Checks that the definitions agree with each other.
fn check_names(tables: &[Table], problems: &mut Vec<String>) {
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for table in tables {
        let name = &table.name;
        let indexes = table.indexes.iter();
        let indexes = indexes.chain(table.searches.iter().map(|search| &search.index));
        let indexes = indexes.map(|index| (index.id, &index.name));
        if !ids.insert(table.id) {
            problems.push(format!("table {name:?}: its ID is used twice"));
        }
        if let Some(series) = &table.series
            && !ids.insert(series.blocks)
        {
            problems.push(format!(
                "table {name:?}: the ID of its blocks is used twice"
            ));
        }
        for (id, index) in indexes {
            if !ids.insert(id) {
                problems.push(format!("index {index:?}: its ID is used twice"));
            }
            if !names.insert(index.to_ascii_lowercase()) {
                problems.push(format!("index {index:?} exists twice"));
            }
        }
        for key in &table.foreign_keys {
            let parent = tables.iter().find(|parent| key.is_to(parent));
            let is_known = parent.is_some_and(|parent| parent.referenced_by.contains(name));
            if !is_known {
                let key = &key.name;
                problems.push(format!("foreign key {key:?}: its parent does not know it"));
            }
        }
        for child in &table.referenced_by {
            let child_table = tables.iter().find(|table| table.name == *child);
            let refers =
                child_table.is_some_and(|child| child.foreign_keys.iter().any(|k| k.is_to(table)));
            if !refers {
                problems.push(format!(
                    "table {name:?}: {child:?} has no foreign key to it"
                ));
            }
        }
    }
}

/// Checks the order of all keys, and that each belongs to something. Returns how many there
/// are for each ID.
async fn check_keys(
    reader: &impl Reader,
    tables: &[Table],
    problems: &mut Vec<String>,
) -> Result<HashMap<u32, u64>> {
    let mut counts = HashMap::new();
    let mut previous: Option<Vec<u8>> = None;
    let mut cursor = reader
        .scan(prefix_range(Vec::new()), Order::Ascending)
        .await?;
    while let Some(entry) = cursor.next().await? {
        let key = entry.key();
        let (id, _) = split_key(key)?;
        if previous.is_some_and(|previous| *previous >= *key) && problems.len() < MAX_PROBLEMS {
            problems.push(format!("a key of {id} is in the wrong place"));
        }
        *counts.entry(id).or_default() += 1;
        previous = Some(key.to_vec());
    }
    drop(cursor);

    let indexes = tables.iter().flat_map(Table::entry_ids);
    let known: HashSet<_> = tables
        .iter()
        .map(|table| table.id)
        .chain(indexes)
        .chain(
            tables
                .iter()
                .filter_map(|table| Some(table.series.as_ref()?.blocks)),
        )
        .collect();
    let next = catalog::next_free_id(reader).await?;
    for id in counts.keys().filter(|id| !catalog::is_reserved(**id)) {
        if !known.contains(id) {
            problems.push(format!("{} keys of {id} belong to nothing", counts[id]));
        }
    }
    for id in known.iter().filter(|id| **id >= next) {
        problems.push(format!("ID {id} is in use, but would be given out again"));
    }
    Ok(counts)
}

async fn check_table(
    reader: &impl Reader,
    tables: &[Table],
    table: &Table,
    counts: &HashMap<u32, u64>,
    problems: &mut Vec<String>,
) -> Result<()> {
    let name = &table.name;
    let mut entry_counts = vec![0_u64; table.indexes.len()];
    let mut search_counts = vec![0_u64; table.searches.len()];
    let mut cursor = reader
        .scan(prefix_range(encode_key(table.id, &[])), Order::Ascending)
        .await?;
    while let Some(entry) = cursor.next().await?
        && problems.len() < MAX_PROBLEMS
    {
        let row = rows::decode(table, entry.key(), &entry.value().await?)?;
        let shown = || format!("table {name:?}: the row {:?}", table.key_of(&row));
        // This also checks the types and NULLs.
        let encoded = match rows::encode(table, row.clone()) {
            Ok(encoded) => encoded,
            Err(error) => {
                problems.push(format!("{} is not valid: {error}", shown()));
                continue;
            }
        };
        if encoded.key != entry.key() {
            problems.push(format!("{} is in the wrong place", shown()));
        }
        let keys = table.indexes.iter().zip(&encoded.index_keys);
        for ((index, key), count) in keys.zip(&mut entry_counts) {
            let Some(key) = key else {
                continue; // The index is only for other rows.
            };
            *count += 1;
            if reader.get(key).await?.is_none() {
                let index = &index.name;
                problems.push(format!("{} is missing in index {index:?}", shown()));
            }
        }
        for (search, count) in table.searches.iter().zip(&mut search_counts) {
            let entries = match search.entries(table, &row) {
                Ok(entries) => entries,
                Err(error) => {
                    problems.push(format!("{} has no document: {error}", shown()));
                    continue;
                }
            };
            *count += entries.len() as u64;
            for (key, value) in entries {
                let found = reader.get(&key).await?;
                if found.as_deref() != Some(value.as_slice()) {
                    let index = &search.index.name;
                    let what = match found {
                        Some(_) => "has a wrong number",
                        None => "misses a word",
                    };
                    problems.push(format!("{} {what} in index {index:?}", shown()));
                    break;
                }
            }
        }
        for key in &table.foreign_keys {
            let values: Vec<_> = key.columns.iter().map(|column| &row[*column]).collect();
            let Some(parent) = tables.iter().find(|parent| key.is_to(parent)) else {
                continue; // Already found above.
            };
            let columns = key.parent_columns.iter().copied().zip(values).collect();
            if !has_parent(reader, parent, &columns).await? {
                let key = &key.name;
                problems.push(format!("{} has no parent for {key:?}", shown()));
            }
        }
    }

    for (index, expected) in table.indexes.iter().zip(entry_counts) {
        // Every row that belongs into it has its entry, and each entry ends with the primary key of its row. So
        // with the same number there can be no others.
        let count = counts.get(&index.id).copied().unwrap_or(0);
        if count != expected && problems.len() < MAX_PROBLEMS {
            let index = &index.name;
            problems.push(format!(
                "index {index:?} has {count} entries for {expected} rows"
            ));
        }
        if index.unique {
            check_unique(reader, table, index, problems).await?;
        }
    }
    for (search, expected) in table.searches.iter().zip(search_counts) {
        // As above: every row has its entries, so with the same number there are no others.
        let count = counts.get(&search.index.id).copied().unwrap_or(0);
        if count != expected && problems.len() < MAX_PROBLEMS {
            let index = &search.index.name;
            problems.push(format!(
                "index {index:?} has {count} entries, and the rows have {expected} words"
            ));
        }
    }
    Ok(())
}

/// `values` has the column of the parent for each value.
async fn has_parent(
    reader: &impl Reader,
    parent: &Table,
    values: &HashMap<usize, &Value>,
) -> Result<bool> {
    if values.values().any(|value| **value == Value::Null) {
        return Ok(true);
    }
    let is_same = |columns: &[usize]| {
        columns.len() == values.len() && columns.iter().all(|column| values.contains_key(column))
    };
    let select = |columns: &[usize]| -> Vec<_> {
        columns
            .iter()
            .map(|column| values[column].clone())
            .collect()
    };
    let start = if is_same(&parent.primary_key) {
        encode_key(parent.id, &select(&parent.primary_key))
    } else {
        let mut indexes = parent.whole_indexes();
        let Some(index) = indexes.find(|index| index.unique && is_same(&index.columns)) else {
            return Ok(false);
        };
        index.key_of(&select(&index.columns))
    };
    let mut cursor = reader.scan(prefix_range(start), Order::Ascending).await?;
    Ok(cursor.next().await?.is_some())
}

async fn check_unique(
    reader: &impl Reader,
    table: &Table,
    index: &Index,
    problems: &mut Vec<String>,
) -> Result<()> {
    let mut previous: Option<Vec<Value>> = None;
    let all = prefix_range(encode_key(index.id, &[]));
    let mut cursor = reader.scan(all, Order::Ascending).await?;
    while let Some(entry) = cursor.next().await? {
        let (_, mut values) = super::decode_key(entry.key())?;
        values.truncate(index.columns.len());
        if !values.contains(&Value::Null) && previous.as_ref() == Some(&values) {
            let (index, table) = (&index.name, &table.name);
            problems.push(format!(
                "unique index {index:?} of {table:?} has {values:?} twice"
            ));
        }
        if problems.len() >= MAX_PROBLEMS {
            break;
        }
        previous = Some(values);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Database,
        btree::WriteTxn,
        relational::find_table,
        store::{MAIN_BRANCH, MemoryStore},
        test_util::run,
    };

    #[test]
    fn problems_are_found() {
        let database = Database::new(MemoryStore::new());
        for sql in [
            "CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT UNIQUE)",
            "CREATE TABLE c (id INTEGER PRIMARY KEY, p INT REFERENCES p (id), n TEXT NOT NULL)",
            "CREATE INDEX by_n ON c (n DESC, p)",
            "INSERT INTO p VALUES (1, 'a'), (2, 'b'), (3, NULL), (4, NULL)",
            "INSERT INTO c VALUES (1, 1, 'x'), (2, NULL, 'y')",
        ] {
            run(database.execute(MAIN_BRANCH, sql, &[])).unwrap();
        }
        let store = database.store();
        let begin = || run(WriteTxn::begin(store, MAIN_BRANCH)).unwrap();
        assert_eq!(run(check_integrity(&begin())).unwrap(), [""; 0]);

        let parent = run(find_table(&begin(), "p")).unwrap();
        let child = run(find_table(&begin(), "c")).unwrap();
        let by_n = child.indexes.iter().find(|i| i.name == "by_n").unwrap();
        let by_name = &parent.indexes[0];
        let entry = |index: &Index, values: &[Value], id| {
            let id = encode_key(0, &[Value::Integer(id)]);
            [index.key_of(values), id[4..].to_vec()].concat()
        };
        let text = |text: &str| Value::Text(text.to_owned());
        let x = entry(by_n, &[text("x"), Value::Integer(1)], 1);
        let z = entry(by_n, &[text("z"), Value::Integer(1)], 1);
        let b = entry(by_name, &[text("b")], 3);
        let (parent_row, unknown) = (
            encode_key(parent.id, &[Value::Integer(1)]),
            encode_key(child.id + 50, &[]),
        );

        // What to delete, what to add, and the problem.
        let no_key = Vec::new();
        for (delete, add, expected) in [
            (&x, &no_key, "is missing in index \"by_n\""),
            (&no_key, &z, "index \"by_n\" has 3 entries for 2 rows"),
            (&x, &z, "is missing in index \"by_n\""),
            (&no_key, &b, "has [Text(\"b\")] twice"),
            (&parent_row, &no_key, "has no parent"),
            (&no_key, &unknown, "belong to nothing"),
        ] {
            let mut txn = begin();
            if !delete.is_empty() {
                assert!(run(txn.delete(delete)).unwrap());
            }
            if !add.is_empty() {
                run(txn.put(add, b"")).unwrap();
            }
            let problems = run(check_integrity(&txn)).unwrap();
            let is_found = problems.iter().any(|problem| problem.contains(expected));
            assert!(is_found, "{expected}: {problems:?}");
        }
    }
}
