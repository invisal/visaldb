//! Table definitions, stored in the same tree as the rows.
//!
//! ```text
//! [0][name in lower case]  -> table definition
//! [1]["next_id"]           -> ID for the next table or index
//! ```

use std::collections::HashSet;

use super::{Column, Row, Table, Value, encode_key, encode_row, prefix_range};
use crate::{
    Error, Result,
    btree::{Reader, WriteTxn},
    store::PageStore,
};

const CATALOG_ID: u32 = 0;
const SETTINGS_ID: u32 = 1;
/// Lower IDs are reserved for the database itself.
const FIRST_TABLE_ID: u32 = 100;

/// Rows to delete at a time when a table is dropped.
const DROP_BATCH: usize = 1_000;

/// Returns the table called `name`, ignoring upper and lower case.
pub async fn find_table(reader: &impl Reader, name: &str) -> Result<Table> {
    match reader.get(&table_key(name)).await? {
        Some(bytes) => Table::decode(&bytes),
        None => Err(Error::TableNotFound(name.to_owned())),
    }
}

/// Returns all tables, sorted by name.
pub async fn list_tables(reader: &impl Reader) -> Result<Vec<Table>> {
    let mut cursor = reader
        .scan(prefix_range(encode_key(CATALOG_ID, &[])))
        .await?;
    let mut tables = Vec::new();
    while let Some(entry) = cursor.next().await? {
        tables.push(Table::decode(&entry.value().await?)?);
    }
    Ok(tables)
}

/// Creates an empty table. `primary_key` has the names of one or more columns,
/// which then cannot be NULL.
pub async fn create_table<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    mut columns: Vec<Column>,
    primary_key: &[&str],
) -> Result<Table> {
    let primary_key = check_definition(name, &mut columns, primary_key)?;
    let key = table_key(name);
    if txn.get(&key).await?.is_some() {
        return Err(Error::TableExists(name.to_owned()));
    }
    let table = Table {
        id: next_id(txn).await?,
        name: name.to_owned(),
        columns,
        primary_key,
    };
    txn.put(&key, &table.encode()).await?;
    Ok(table)
}

/// Deletes a table and all its rows. If this fails, the transaction may have
/// deleted only some of them, and must not be committed.
pub async fn drop_table<S: PageStore>(txn: &mut WriteTxn<'_, S>, name: &str) -> Result<()> {
    let table = find_table(txn, name).await?;
    loop {
        let mut keys = Vec::new();
        let mut cursor = txn.scan(prefix_range(encode_key(table.id, &[]))).await?;
        while keys.len() < DROP_BATCH
            && let Some(entry) = cursor.next().await?
        {
            keys.push(entry.key().to_vec());
        }
        drop(cursor);
        if keys.is_empty() {
            break;
        }
        for key in keys {
            txn.delete(&key).await?;
        }
    }
    txn.delete(&table_key(name)).await?;
    Ok(())
}

fn table_key(name: &str) -> Vec<u8> {
    encode_key(CATALOG_ID, &[Value::Text(name.to_ascii_lowercase())])
}

/// Returns a new table or index ID. IDs are never used again, even after the
/// table is dropped.
async fn next_id<S: PageStore>(txn: &mut WriteTxn<'_, S>) -> Result<u32> {
    let key = encode_key(SETTINGS_ID, &[Value::Text("next_id".to_owned())]);
    let id = match txn.get(&key).await? {
        None => FIRST_TABLE_ID,
        Some(bytes) => match Row::open(&bytes)?.get(0)? {
            Some(Value::Integer(id)) => {
                u32::try_from(id).map_err(|_| Error::InvalidTable("no table IDs left".into()))?
            }
            _ => return Err(Error::CorruptRow("damaged next table ID")),
        },
    };
    let next = encode_row(&[Value::Integer(i64::from(id) + 1)]);
    txn.put(&key, &next).await?;
    Ok(id)
}

/// Checks the definition of a new table, adjusts the columns to how they are
/// stored, and returns the indexes of the primary key columns.
fn check_definition(
    name: &str,
    columns: &mut [Column],
    primary_key: &[&str],
) -> Result<Vec<usize>> {
    let invalid = |reason: String| Err(Error::InvalidTable(reason));
    if name.is_empty() {
        return invalid("the name is empty".into());
    }
    let mut names = HashSet::new();
    for column in columns.iter_mut() {
        if column.name.is_empty() {
            return invalid("a column name is empty".into());
        }
        if !names.insert(column.name.to_ascii_lowercase()) {
            return invalid(format!("there are two columns called {:?}", column.name));
        }
        match column.column_type.accept(column.default.clone()) {
            Some(default) => column.default = default,
            None => {
                return invalid(format!(
                    "the default of column {:?} has the wrong type",
                    column.name
                ));
            }
        }
    }

    if primary_key.is_empty() {
        return invalid("a primary key is required".into());
    }
    let mut indexes = Vec::new();
    for name in primary_key {
        let found = columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(name));
        let Some(index) = found else {
            return invalid(format!("primary key column {name:?} does not exist"));
        };
        if indexes.contains(&index) {
            return invalid(format!("column {name:?} is in the primary key twice"));
        }
        columns[index].not_null = true;
        indexes.push(index);
    }
    Ok(indexes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        btree::Snapshot,
        relational::Type,
        store::{MAIN_BRANCH, MemoryStore},
        test_util::run,
    };

    fn column(name: &str, column_type: Type) -> Column {
        Column {
            name: name.to_owned(),
            column_type,
            not_null: false,
            default: Value::Null,
        }
    }

    fn begin<'a>(store: &'a MemoryStore, branch: &str) -> WriteTxn<'a, MemoryStore> {
        run(WriteTxn::begin(store, branch)).unwrap()
    }

    /// Creates a table with only an integer primary key.
    fn create(txn: &mut WriteTxn<MemoryStore>, name: &str) -> Table {
        run(create_table(
            txn,
            name,
            vec![column("id", Type::Integer)],
            &["id"],
        ))
        .unwrap()
    }

    fn table_names(reader: &impl Reader) -> Vec<String> {
        let tables = run(list_tables(reader)).unwrap();
        tables.into_iter().map(|table| table.name).collect()
    }

    #[test]
    fn definition_is_stored_and_found_in_any_case() {
        let store = MemoryStore::new();
        let mut txn = begin(&store, MAIN_BRANCH);
        let columns = vec![
            column("Region", Type::Text),
            column("id", Type::Integer),
            Column {
                not_null: true,
                default: Value::Integer(1),
                ..column("score", Type::Real)
            },
            column("active", Type::Boolean),
            column("photo", Type::Blob),
        ];
        let created = run(create_table(&mut txn, "Users", columns, &["ID", "region"])).unwrap();
        assert_eq!(created.id, 100);
        assert_eq!(created.primary_key, [1, 0]);
        assert_eq!(created.columns[2].default, Value::Real(1.0));
        let not_null: Vec<_> = created.columns.iter().map(|c| c.not_null).collect();
        assert_eq!(not_null, [true, true, true, false, false]);

        assert_eq!(run(find_table(&txn, "users")).unwrap(), created);
        run(txn.commit()).unwrap();
        let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
        assert_eq!(run(find_table(&snapshot, "USERS")).unwrap(), created);
        assert!(matches!(
            run(find_table(&snapshot, "other")),
            Err(Error::TableNotFound(_))
        ));
    }

    #[test]
    fn each_branch_has_its_own_tables() {
        let store = MemoryStore::new();
        let mut txn = begin(&store, MAIN_BRANCH);
        create(&mut txn, "shared");
        run(txn.commit()).unwrap();
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();

        let mut txn = begin(&store, "dev");
        create(&mut txn, "only_dev");
        run(txn.commit()).unwrap();
        assert_eq!(table_names(&begin(&store, "dev")), ["only_dev", "shared"]);
        assert_eq!(table_names(&begin(&store, MAIN_BRANCH)), ["shared"]);
    }

    #[test]
    fn invalid_definitions_are_rejected() {
        let store = MemoryStore::new();
        let mut txn = begin(&store, MAIN_BRANCH);
        let id = || column("id", Type::Integer);
        let wrong_default = Column {
            default: Value::Text("x".into()),
            ..column("age", Type::Integer)
        };
        let cases: [(&str, Vec<Column>, &[&str]); 8] = [
            ("", vec![id()], &["id"]),
            ("t", vec![], &[]),
            ("t", vec![id()], &[]),
            ("t", vec![id()], &["other"]),
            ("t", vec![id()], &["id", "ID"]),
            ("t", vec![id(), column("ID", Type::Text)], &["id"]),
            ("t", vec![id(), column("", Type::Text)], &["id"]),
            ("t", vec![id(), wrong_default], &["id"]),
        ];
        for (name, columns, primary_key) in cases {
            let result = run(create_table(&mut txn, name, columns, primary_key));
            assert!(matches!(result, Err(Error::InvalidTable(_))));
        }

        create(&mut txn, "users");
        assert!(matches!(
            run(create_table(&mut txn, "USERS", vec![id()], &["id"])),
            Err(Error::TableExists(_))
        ));
        assert_eq!(table_names(&txn), ["users"]);
    }

    #[test]
    fn drop_deletes_only_the_rows_of_that_table() {
        let store = MemoryStore::new();
        let mut txn = begin(&store, MAIN_BRANCH);
        let tables = ["a", "b", "c"].map(|name| create(&mut txn, name));
        for table in &tables {
            for i in 0..2_500 {
                let key = encode_key(table.id, &[Value::Integer(i)]);
                run(txn.put(&key, b"row")).unwrap();
            }
        }
        run(drop_table(&mut txn, "B")).unwrap();
        assert_eq!(table_names(&txn), ["a", "c"]);
        assert!(matches!(
            run(drop_table(&mut txn, "b")),
            Err(Error::TableNotFound(_))
        ));

        let count = |table: &Table| {
            let range = prefix_range(encode_key(table.id, &[]));
            let mut cursor = run(txn.scan(range)).unwrap();
            let mut count = 0;
            while run(cursor.next()).unwrap().is_some() {
                count += 1;
            }
            count
        };
        assert_eq!(tables.each_ref().map(count), [2_500, 0, 2_500]);

        // A new table with the same name must get a new ID.
        assert_eq!(tables.map(|table| table.id), [100, 101, 102]);
        assert_eq!(create(&mut txn, "b").id, 103);
    }

    /// Multi-threaded async runtimes can only run futures that are `Send`.
    #[test]
    fn futures_are_send() {
        fn assert_send(_: impl Send) {}
        let store = MemoryStore::new();
        let mut txn = begin(&store, MAIN_BRANCH);
        assert_send(list_tables(&txn));
        assert_send(create_table(&mut txn, "a", vec![], &[]));
        assert_send(drop_table(&mut txn, "a"));
    }
}
