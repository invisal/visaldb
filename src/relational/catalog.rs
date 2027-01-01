//! Table definitions, stored in the same tree as the rows.
//!
//! ```text
//! [0][name in lower case]  -> table definition
//! [1]["next_id"]           -> ID for the next table or index
//! [1]["format"]            -> format versions that are needed to read and to write, see `FORMAT`
//! [3][name in lower case]  -> name, query and columns of a view
//! [2][table ID]            -> highest row number that was used, if there is no row with it
//! [4][name in lower case]  -> name, table, column and first number of a sequence
//! [5][name in lower case]  -> name and body of a function
//! ```

use std::sync::Arc;

use std::{borrow::Cow, collections::HashSet, ops::Bound};

use super::{
    Check, Column, Condition, DefaultValue, ForeignKey, Index, KeyPart, Numbering, OnDelete, Queue,
    Row, Search, Series, Size, Table, Type, UnknownFields, Value, encode_key, encode_row,
    fields::{DAMAGED, Fields, Writer},
    prefix_range, queue, rows,
    sequence::{drop_sequences_of, sequence_key},
    series,
};
use crate::{
    Error, Result,
    btree::{Order, Reader, WriteTxn},
    search::RULES,
    store::PageStore,
};

const CATALOG_ID: u32 = 0;
const SETTINGS_ID: u32 = 1;
/// Has the highest row number that was ever used in a table, by table ID. Only needed if
/// there is no row with it, as it was deleted, or as the numbers should start later.
const NUMBERS_ID: u32 = 2;
const VIEWS_ID: u32 = 3;
pub(super) const SEQUENCES_ID: u32 = 4;
pub(super) const FUNCTIONS_ID: u32 = 5;
/// Lower IDs are reserved for the database itself.
const FIRST_TABLE_ID: u32 = 100;

/// The newest version of the format of the catalog that this program knows.
///
/// A branch can say which version is needed to read it, and which to write it, so that older
/// programs do not damage what they cannot see, such as a new kind of ID below
/// `FIRST_TABLE_ID`. Without that, both are 1. A transaction that first uses something that
/// needs a newer version must store that version too.
const FORMAT: i64 = 1;

/// Rows to read at a time when all rows of a table are changed.
const BATCH: usize = 1_000;

/// Returns the table called `name`, ignoring upper and lower case.
pub async fn find_table(reader: &impl Reader, name: &str) -> Result<Table> {
    match reader.get(&table_key(name)).await? {
        Some(bytes) => Table::decode(&bytes),
        None => Err(Error::TableNotFound(name.to_owned())),
    }
}

/// A table with the bytes that it was decoded from.
#[derive(Clone)]
pub(crate) struct Definition {
    key: Arc<[u8]>,
    bytes: Arc<[u8]>,
    pub table: Arc<Table>,
}

impl Definition {
    pub async fn find(reader: &impl Reader, name: &str) -> Result<Self> {
        let key = table_key(name);
        let decode = |bytes: &[u8]| Self::decode(key.as_slice().into(), bytes);
        let found = reader.read(&key, decode).await?;
        found.ok_or_else(|| Error::TableNotFound(name.to_owned()))
    }

    /// Returns the table with the same name as it is now, or `None` if it is the same.
    /// This still counts as reading it.
    pub async fn changed(&self, reader: &impl Reader, name: &str) -> Result<Option<Self>> {
        let decode = |bytes: &[u8]| match *bytes == *self.bytes {
            true => Ok(None),
            false => Self::decode(self.key.clone(), bytes).map(Some),
        };
        let found = reader.read(&self.key, decode).await?;
        found.ok_or_else(|| Error::TableNotFound(name.to_owned()))
    }

    fn decode(key: Arc<[u8]>, bytes: &[u8]) -> Result<Self> {
        Ok(Self {
            key,
            bytes: bytes.into(),
            table: Arc::new(Table::decode(bytes)?),
        })
    }
}

/// Returns all tables, sorted by name.
pub async fn list_tables(reader: &impl Reader) -> Result<Vec<Table>> {
    let mut cursor = reader
        .scan(prefix_range(encode_key(CATALOG_ID, &[])), Order::Ascending)
        .await?;
    let mut tables = Vec::new();
    while let Some(entry) = cursor.next().await? {
        tables.push(Table::decode(&entry.value().await?)?);
    }
    Ok(tables)
}

/// Creates an empty table. `primary_key` has the names of columns, which then cannot be
/// NULL. If there are none, the table gets a hidden column with row numbers as its key.
pub async fn create_table<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    columns: Vec<Column>,
    primary_key: &[&str],
) -> Result<Table> {
    create(txn, name, columns, primary_key, None, None).await
}

/// Creates an empty queue, see [`Queue`]. `columns` are those of the user, and the queue
/// adds its own before them.
pub async fn create_queue_table<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    columns: Vec<Column>,
    queue: Queue,
) -> Result<Table> {
    let columns = queue::define(columns)?;
    create(txn, name, columns, &queue::KEY, None, Some(queue)).await
}

/// Changes how long a queue holds a message that was taken, in microseconds, and how many
/// times one can be taken. `None` leaves it as it is, and `Some(None)` takes the limit
/// away. Messages that are held now stay held for as long as they were.
pub async fn set_queue<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    lease: Option<i64>,
    retry: Option<Option<i64>>,
) -> Result<()> {
    let mut table = find_table(txn, name).await?;
    let Some(queue) = &mut table.queue else {
        let reason = format!("{name} is no queue, so it has no lease and no limit of retries");
        return Err(Error::InvalidTable(reason));
    };
    queue.lease = lease.unwrap_or(queue.lease);
    queue.retry = retry.unwrap_or(queue.retry);
    store(txn, &table).await
}

/// Creates an empty time series, see [`Series`]. `series` has the names of the columns that
/// say what a row belongs to, and `time` that of the column with its time.
pub async fn create_series_table<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    mut columns: Vec<Column>,
    series: &[&str],
    time: &str,
    keep: Option<series::Keep>,
) -> Result<Table> {
    let (series, time) = series::define(&mut columns, series, time)?;
    create(txn, name, columns, &[], Some((series, time, keep)), None).await
}

/// Changes how long a time series keeps its rows. `None` is forever. Rows that are too old
/// now are gone for every reader from here on, and are deleted later.
pub async fn set_keep<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    keep: Option<series::Keep>,
) -> Result<()> {
    let mut table = find_table(txn, name).await?;
    let now = txn.started().into();
    let Some(series) = &mut table.series else {
        let reason = format!("{name} is no time series, so it keeps all its rows");
        return Err(Error::InvalidTable(reason));
    };
    series.set_keep(keep, now);
    store(txn, &table).await
}

async fn create<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    mut columns: Vec<Column>,
    primary_key: &[&str],
    series: Option<(Vec<usize>, usize, Option<series::Keep>)>,
    queue: Option<Queue>,
) -> Result<Table> {
    let primary_key = check_definition(name, &mut columns, primary_key)?;
    let key = table_key(name);
    check_name_is_free(txn, name).await?;
    let id = next_id(txn).await?;
    let series = match series {
        Some((columns, time, keep)) => Some(Series {
            blocks: next_id(txn).await?,
            columns,
            time,
            keep,
            floor: None,
            unknown: UnknownFields::default(),
        }),
        None => None,
    };
    let table = Table {
        id,
        name: name.to_owned(),
        columns,
        primary_key,
        indexes: Vec::new(),
        searches: Vec::new(),
        computed: Vec::new(),
        foreign_keys: Vec::new(),
        referenced_by: Vec::new(),
        checks: Vec::new(),
        triggers: Vec::new(),
        series,
        queue,
        unknown: UnknownFields::default(),
    };
    txn.reset_numbers(table.id);
    txn.put(&key, &table.encode()).await?;
    Ok(table)
}

/// A query with a name, which can be used like a table.
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub name: String,
    /// The text of a SELECT.
    pub query: String,
    /// The names of its columns. If there are none, they are those of the query.
    pub columns: Vec<String>,
    /// What a newer version has stored about it, see `fields`.
    pub unknown: UnknownFields,
}

impl View {
    pub fn is_called(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    /// Numbered fields, see `fields`: 0 name, 1 query, 2 list of columns if it names them.
    pub(super) fn encode(&self) -> Vec<u8> {
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, Value::Text(self.name.clone()));
        fields.add(1, Value::Text(self.query.clone()));
        fields.add_list(2, self.columns.iter().cloned().map(Value::Text));
        fields.finish()
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut fields = Fields::open(bytes)?;
        let name = fields.text(0)?.ok_or(DAMAGED)?;
        Ok(Self {
            query: fields.text(1)?.ok_or(DAMAGED)?,
            columns: fields.texts(2)?,
            unknown: fields.finish(&name)?,
            name,
        })
    }
}

/// Returns the view called `name`, ignoring upper and lower case.
pub async fn find_view(reader: &impl Reader, name: &str) -> Result<Option<View>> {
    let found = reader.get(&view_key(name)).await?;
    found.map(|bytes| View::decode(&bytes)).transpose()
}

/// Returns all views, sorted by name.
pub async fn list_views(reader: &impl Reader) -> Result<Vec<View>> {
    let range = prefix_range(encode_key(VIEWS_ID, &[]));
    let mut cursor = reader.scan(range, Order::Ascending).await?;
    let mut views = Vec::new();
    while let Some(entry) = cursor.next().await? {
        views.push(View::decode(&entry.value().await?)?);
    }
    Ok(views)
}

/// Stores a view. This does not check the query. With `replace`, there can be a view with
/// this name already, but never a table.
pub async fn create_view<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    view: &View,
    replace: bool,
) -> Result<()> {
    if view.name.is_empty() {
        return Err(Error::InvalidTable("the name is empty".into()));
    }
    let old = find_view(txn, &view.name).await?;
    if old.is_none() || !replace {
        check_name_is_free(txn, &view.name).await?;
    }
    let mut view = view.clone();
    if let Some(old) = old {
        view.unknown = old.unknown;
    }
    txn.put(&view_key(&view.name), &view.encode()).await
}

pub async fn drop_view<S: PageStore>(txn: &mut WriteTxn<'_, S>, name: &str) -> Result<()> {
    if find_view(txn, name).await?.is_none() {
        return Err(Error::ViewNotFound(name.to_owned()));
    }
    txn.delete(&view_key(name)).await?;
    Ok(())
}

fn view_key(name: &str) -> Vec<u8> {
    encode_key(VIEWS_ID, &[Value::Text(name.to_ascii_lowercase())])
}

/// Deletes a table with its rows and indexes. If this fails, the transaction may
/// have deleted only some of them, and must not be committed.
pub async fn drop_table<S: PageStore>(txn: &mut WriteTxn<'_, S>, name: &str) -> Result<()> {
    drop_tables(txn, &[name], false).await
}

/// Like `drop_table`, for tables that can have foreign keys to each other. If others have
/// foreign keys to them, this is an error, or with `cascade` those foreign keys are
/// dropped too.
pub async fn drop_tables<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    names: &[&str],
    cascade: bool,
) -> Result<()> {
    let is_dropped = |name: &str| names.iter().any(|each| each.eq_ignore_ascii_case(name));
    for name in names {
        let table = find_table(txn, name).await?;
        for child in table
            .referenced_by
            .iter()
            .filter(|child| !is_dropped(child))
        {
            let mut child = find_table(txn, child).await?;
            if let Some(foreign_key) = child.foreign_keys.iter().find(|key| key.is_to(&table))
                && !cascade
            {
                return Err(Error::StillNeeded {
                    name: table.name,
                    foreign_key: foreign_key.name.clone(),
                });
            }
            child.foreign_keys.retain(|key| !key.is_to(&table));
            adjust_indexes(txn, &mut child).await?;
            store(txn, &child).await?;
        }
        for foreign_key in &table.foreign_keys {
            // A parent can be dropped already.
            if !is_dropped(&foreign_key.parent) {
                let mut parent = find_table(txn, &foreign_key.parent).await?;
                parent.referenced_by.retain(|child| *child != table.name);
                store(txn, &parent).await?;
            }
        }
        delete_all(txn, table.id).await?;
        for id in table.entry_ids() {
            delete_all(txn, id).await?;
        }
        if let Some(series) = &table.series {
            delete_all(txn, series.blocks).await?;
        }
        txn.delete(&numbers_key(table.id)).await?;
        drop_sequences_of(txn, &table.name).await?;
        txn.delete(&table_key(name)).await?;
    }
    Ok(())
}

/// The definition of a foreign key.
pub struct NewForeignKey<'a> {
    pub name: &'a str,
    pub columns: &'a [&'a str],
    pub parent: &'a str,
    /// If there are none, this is the primary key.
    pub parent_columns: &'a [&'a str],
    pub on_delete: OnDelete,
    pub on_update: OnDelete,
}

/// Adds a foreign key to a table, whose rows must all have their parents. If no index can
/// find the rows by its columns, this also creates one. Returns the new table definition.
///
/// If this fails, the transaction must not be committed.
pub async fn add_foreign_key<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    new: NewForeignKey<'_>,
) -> Result<Table> {
    let invalid = |reason| {
        let name = new.name;
        Err(Error::InvalidTable(format!(
            "foreign key {name:?} {reason}"
        )))
    };
    let mut table = find_table(txn, table_name).await?;
    table.refuse_series("have a foreign key")?;
    table.refuse_queue("have a foreign key")?;
    if new.name.is_empty() || table.has_constraint(new.name) {
        return invalid("needs a name that the table does not have yet");
    }

    let parent = find_table(txn, new.parent).await?;
    parent.refuse_series("be the parent of a foreign key")?;
    parent.refuse_queue("be the parent of a foreign key")?;
    let columns = find_key_columns(&table.columns, new.columns)?;
    let parent_columns = match new.parent_columns {
        [] if parent.visible_columns().len() < parent.columns.len() => {
            return invalid("must name the columns, as the other table has no primary key");
        }
        [] => parent.primary_key.clone(),
        names => find_key_columns(&parent.columns, names)?,
    };
    if columns.is_empty() || columns.len() != parent_columns.len() {
        return invalid("must have as many columns as it refers to");
    }
    if !parent.is_unique(&parent_columns) {
        return invalid("must refer to the primary key or to all columns of a unique index");
    }
    let mut pairs = columns.iter().zip(&parent_columns);
    let has_other_type = |(a, b): (&usize, &usize)| {
        let (own, other) = (&table.columns[*a], &parent.columns[*b]);
        let format = |column: &Column| match column.size {
            Size::Digits { scale, .. } => (Some(scale), column.is_free()),
            _ => (None, false),
        };
        // With another scale, equal values would have other keys.
        let (own_type, other_type) = (own.column_type, other.column_type);
        let has_same = own_type == other_type || own_type.is_integer() && other_type.is_integer();
        !has_same || format(own) != format(other)
    };
    if pairs.any(has_other_type) {
        return invalid("must have the types of the columns that it refers to");
    }
    table.foreign_keys.push(ForeignKey {
        name: new.name.to_owned(),
        columns,
        parent: parent.name.clone(),
        parent_columns,
        on_delete: new.on_delete,
        on_update: new.on_update,
        unknown: UnknownFields::default(),
    });
    adjust_indexes(txn, &mut table).await?;
    let mut parent = parent;
    if parent.id == table.id {
        // The same definition has both sides.
        if !table.referenced_by.contains(&table.name) {
            table.referenced_by.push(table.name.clone());
        }
        parent = table.clone();
    } else if !parent.referenced_by.contains(&table.name) {
        parent.referenced_by.push(table.name.clone());
        store(txn, &parent).await?;
    }
    store(txn, &table).await?;
    let foreign_key = table.foreign_keys.last().expect("was added above");
    let mut last_key = None;
    loop {
        let batch = next_rows(txn, &table, &mut last_key).await?;
        if batch.is_empty() {
            break;
        }
        rows::check_parents(txn, &table, foreign_key, &parent, &batch).await?;
    }
    Ok(table)
}

pub(super) async fn store<S: PageStore>(txn: &mut WriteTxn<'_, S>, table: &Table) -> Result<()> {
    txn.put(&table_key(&table.name), &table.encode()).await
}

/// Makes sure that the rows for each foreign key can be found quickly. Otherwise, deleting
/// one parent would have to read all rows of the table. Removes automatic indexes that are
/// not needed any more, for example since the user created a better one.
pub(super) async fn adjust_indexes<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &mut Table,
) -> Result<()> {
    let mut position = 0;
    while position < table.indexes.len() {
        if table.indexes[position].is_automatic {
            let index = table.indexes.remove(position);
            let mut keys = table.foreign_keys.iter();
            if keys.all(|key| table.access_by(&key.columns).is_some()) {
                delete_all(txn, index.id).await?;
                continue;
            }
            table.indexes.insert(position, index);
        }
        position += 1;
    }
    for key in 0..table.foreign_keys.len() {
        let ForeignKey { name, columns, .. } = &table.foreign_keys[key];
        if table.access_by(columns).is_some() {
            continue;
        }
        let (columns, mut free_name, mut number) = (columns.clone(), name.clone(), 1);
        while name_error(txn, &free_name).await?.is_some()
            || table
                .index_names()
                .any(|name| name.eq_ignore_ascii_case(&free_name))
        {
            number += 1;
            free_name = format!("{}_{number}", table.foreign_keys[key].name);
        }
        let index = Index {
            id: next_id(txn).await?,
            name: free_name,
            orders: vec![Order::Ascending; columns.len()],
            columns,
            unique: false,
            is_automatic: true,
            is_constraint: false,
            condition: None,
            unknown: UnknownFields::default(),
        };
        fill_index(txn, table, &index).await?;
        table.indexes.push(index);
    }
    Ok(())
}

/// Creates an index on some columns of a table, and adds all existing rows to
/// it. Returns the new table definition, which must be used from now on. Index
/// names are unique in the whole database.
///
/// NULL is smaller than all other values, so it is last in a descending column.
///
/// If this fails, for example because a unique index finds duplicates, the
/// transaction must not be committed.
pub async fn create_index<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    table_name: &str,
    columns: &[(&str, Order)],
    unique: bool,
) -> Result<Table> {
    let columns = columns.iter();
    let columns = columns.map(|(name, order)| (KeyPart::Column((*name).to_owned()), *order));
    let columns: Vec<_> = columns.collect();
    create_partial_index(txn, name, table_name, &columns, unique, None).await
}

/// Like `create_index` with `unique`, for UNIQUE in a table, which PostgreSQL has as a
/// constraint.
pub async fn create_unique_constraint<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    table_name: &str,
    columns: &[(&str, Order)],
) -> Result<Table> {
    let columns = columns.iter();
    let columns = columns.map(|(name, order)| (KeyPart::Column((*name).to_owned()), *order));
    let columns: Vec<_> = columns.collect();
    new_index(txn, name, table_name, &columns, (true, true), None).await
}

/// Like `create_index`, but it can also have expressions. If there is a condition, it is only
/// for the rows for which that is true. Their texts are as in SQL, and the results may not
/// depend on anything but the row.
pub async fn create_partial_index<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    table_name: &str,
    columns: &[(KeyPart, Order)],
    unique: bool,
    condition: Option<&str>,
) -> Result<Table> {
    new_index(txn, name, table_name, columns, (unique, false), condition).await
}

/// `kind` says whether it is unique, and whether it is a constraint.
async fn new_index<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    table_name: &str,
    columns: &[(KeyPart, Order)],
    (unique, is_constraint): (bool, bool),
    condition: Option<&str>,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    if unique && table.series.is_some() {
        return Err(Error::InvalidTable(series::NO_DUPLICATES.into()));
    }
    table.refuse_series("have an index")?;
    table.refuse_queue("have an index. Its messages are found by their receipt")?;
    if name.is_empty() {
        return Err(Error::InvalidTable("the index name is empty".into()));
    }
    if columns.is_empty() {
        return Err(Error::InvalidTable("an index needs a column".into()));
    }
    let (mut found, mut orders) = (Vec::new(), Vec::new());
    for (part, order) in columns {
        let (position, text) = match part {
            KeyPart::Column(name) => (find_key_columns(&table.columns, &[name])?[0], name),
            KeyPart::Expression(text) => (table.add_computed(text.clone())?, text),
        };
        if found.contains(&position) {
            let reason = format!("column {text:?} is used twice");
            return Err(Error::InvalidTable(reason));
        }
        found.push(position);
        orders.push(*order);
    }
    let columns = found;
    // The user does not know about automatic ones. If this index replaces it, the name is
    // free.
    let replaces = find_index(txn, name)
        .await?
        .is_some_and(|(other, position)| {
            let old = &other.indexes[position];
            let is_better = condition.is_none() && columns.starts_with(&old.columns);
            old.is_automatic && other.id == table.id && is_better
        });
    if !replaces {
        check_name_is_free(txn, name).await?;
    }
    let condition = condition.map(|text| Condition::new(text.to_owned(), &table));
    let index = Index {
        condition: condition.transpose()?,
        id: next_id(txn).await?,
        name: name.to_owned(),
        columns,
        orders,
        unique,
        is_automatic: false,
        is_constraint,
        unknown: UnknownFields::default(),
    };
    fill_index(txn, &table, &index).await?;
    table.indexes.push(index);
    adjust_indexes(txn, &mut table).await?;
    store(txn, &table).await?;
    Ok(table)
}

/// Creates a full-text index for the documents that `text` calculates from a row, which is
/// `to_tsvector(...)` as in SQL, and adds all existing rows to it. Returns the new table
/// definition.
///
/// If this fails, the transaction must not be committed.
pub async fn create_search_index<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    table_name: &str,
    text: &str,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    table.refuse_series("have an index")?;
    table.refuse_queue("have an index. Its messages are found by their receipt")?;
    if name.is_empty() {
        return Err(Error::InvalidTable("the index name is empty".into()));
    }
    check_name_is_free(txn, name).await?;
    let column = table.add_computed(text.to_owned())?;
    let index = Index {
        id: next_id(txn).await?,
        name: name.to_owned(),
        columns: vec![column],
        orders: vec![Order::Ascending],
        ..Index::default()
    };
    let search = Search::new(index, &table, RULES, UnknownFields::default())?;
    let mut last_key = None;
    loop {
        let batch = next_rows(txn, &table, &mut last_key).await?;
        if batch.is_empty() {
            break;
        }
        for row in &batch {
            rows::add_to_search(txn, &table, &search, row).await?;
        }
    }
    table.searches.push(search);
    store(txn, &table).await?;
    Ok(table)
}

/// Adds all existing rows to a new index.
async fn fill_index<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    index: &Index,
) -> Result<()> {
    let mut last_key = None;
    loop {
        let batch = next_rows(txn, table, &mut last_key).await?;
        if batch.is_empty() {
            return Ok(());
        }
        for row in &batch {
            rows::add_to_index(txn, table, index, row).await?;
        }
    }
}

/// Adds a check to the definition of a table. The caller must make sure that its condition is
/// valid and that all rows meet it.
pub async fn add_check<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    check: Check,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    if check.name.is_empty() || table.has_constraint(&check.name) {
        let name = check.name;
        let reason = format!("check {name:?} needs a name that the table does not have yet");
        return Err(Error::InvalidTable(reason));
    }
    let position = table.checks.partition_point(|each| each.name < check.name);
    table.checks.insert(position, check);
    store(txn, &table).await?;
    Ok(table)
}

/// Reads some rows after `last_key`, and sets it to the key of the last of them. Returns none
/// at the end.
pub(super) async fn next_rows<S: PageStore>(
    txn: &WriteTxn<'_, S>,
    table: &Table,
    last_key: &mut Option<Vec<Value>>,
) -> Result<Vec<Vec<Value>>> {
    let start = last_key
        .as_deref()
        .map_or(Bound::Unbounded, Bound::Excluded);
    let mut batch = Vec::new();
    let mut cursor =
        rows::scan(txn, table, None, start, Bound::Unbounded, Order::Ascending).await?;
    while batch.len() < BATCH
        && let Some(row) = cursor.next().await?
    {
        batch.push(row);
    }
    if let Some(last) = batch.last() {
        *last_key = Some(table.key_of(last));
    }
    Ok(batch)
}

/// Deletes an index. Fails if a foreign key needs it, but if the index was only faster for
/// it, an automatic one takes its place. If this fails, the transaction must not be
/// committed.
pub async fn drop_index<S: PageStore>(txn: &mut WriteTxn<'_, S>, name: &str) -> Result<()> {
    if let Some((mut table, position)) = find_search(txn, name).await? {
        let search = table.searches.remove(position);
        delete_all(txn, search.index.id).await?;
        // Its computed value may not be needed any more.
        return store(txn, &table.rebind()?).await;
    }
    let Some((mut table, position)) = find_index(txn, name).await? else {
        return Err(Error::IndexNotFound(name.to_owned()));
    };
    let index = table.indexes.remove(position);
    let still_needed = |foreign_key: &ForeignKey| {
        Err(Error::StillNeeded {
            name: index.name.clone(),
            foreign_key: foreign_key.name.clone(),
        })
    };
    if index.is_automatic {
        let mut keys = table.foreign_keys.iter();
        if let Some(key) = keys.find(|key| table.access_by(&key.columns).is_none()) {
            return still_needed(key);
        }
    }
    if index.unique {
        for child in &table.referenced_by {
            let child = match *child == table.name {
                true => table.clone(),
                false => find_table(txn, child).await?,
            };
            let mut keys = child.foreign_keys.iter().filter(|key| key.is_to(&table));
            if let Some(key) = keys.find(|key| !table.is_unique(&key.parent_columns)) {
                return still_needed(key);
            }
        }
    }
    delete_all(txn, index.id).await?;
    adjust_indexes(txn, &mut table).await?;
    store(txn, &table).await
}

/// Returns the table with this index, and the position of the index in it.
async fn find_index(reader: &impl Reader, name: &str) -> Result<Option<(Table, usize)>> {
    let tables = list_tables(reader).await?;
    Ok(tables.into_iter().find_map(|table| {
        let mut indexes = table.indexes.iter();
        let position = indexes.position(|index| index.name.eq_ignore_ascii_case(name))?;
        Some((table, position))
    }))
}

/// Returns the table with this full-text index, and the position of the index in it.
async fn find_search(reader: &impl Reader, name: &str) -> Result<Option<(Table, usize)>> {
    let tables = list_tables(reader).await?;
    Ok(tables.into_iter().find_map(|table| {
        let mut searches = table.searches.iter();
        let is_called = |search: &Search| search.index.name.eq_ignore_ascii_case(name);
        let position = searches.position(is_called)?;
        Some((table, position))
    }))
}

/// Returns whether an index of any kind has this name.
async fn is_index_name(reader: &impl Reader, name: &str) -> Result<bool> {
    let tables = list_tables(reader).await?;
    let mut names = tables.iter().flat_map(Table::index_names);
    Ok(names.any(|each| each.eq_ignore_ascii_case(name)))
}

/// Fails if a table, a view, a sequence or an index has this name already. They share their
/// names, as in PostgreSQL, so whatever gives one of them a name asks this first.
///
/// Allowing more later is easy. Allowing less is not: databases would have what is refused.
pub(super) async fn check_name_is_free(reader: &impl Reader, name: &str) -> Result<()> {
    match name_error(reader, name).await? {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// The error that says what has this name, if anything has.
async fn name_error(reader: &impl Reader, name: &str) -> Result<Option<Error>> {
    let has_table = reader.get(&table_key(name)).await?.is_some();
    Ok(if has_table || find_view(reader, name).await?.is_some() {
        Some(Error::TableExists(name.to_owned()))
    } else if reader.get(&sequence_key(name)).await?.is_some() {
        Some(Error::SequenceExists(name.to_owned()))
    } else if is_index_name(reader, name).await? {
        Some(Error::IndexExists(name.to_owned()))
    } else {
        None
    })
}

/// Deletes every key of a table or index.
pub(super) async fn delete_all<S: PageStore>(txn: &mut WriteTxn<'_, S>, id: u32) -> Result<()> {
    loop {
        let mut keys = Vec::new();
        let mut cursor = txn.scan(prefix_range(encode_key(id, &[]))).await?;
        while keys.len() < BATCH
            && let Some(entry) = cursor.next().await?
        {
            keys.push(entry.key().to_vec());
        }
        drop(cursor);
        if keys.is_empty() {
            return Ok(());
        }
        for key in keys {
            txn.delete(&key).await?;
        }
    }
}

/// The key of the highest row number, which is stored as 8 bytes in the order of numbers.
pub(super) fn numbers_key(table: u32) -> Vec<u8> {
    encode_key(NUMBERS_ID, &[Value::Integer(table.into())])
}

pub(super) fn table_key(name: &str) -> Vec<u8> {
    encode_key(CATALOG_ID, &[Value::Text(name.to_ascii_lowercase())])
}

/// Returns a new table or index ID. IDs are never used again, even after the
/// table is dropped.
pub(super) async fn next_id<S: PageStore>(txn: &mut WriteTxn<'_, S>) -> Result<u32> {
    let id = next_free_id(txn).await?;
    let next = encode_row(&[Value::Integer(i64::from(id) + 1)]);
    txn.put(&next_id_key(), &next).await?;
    Ok(id)
}

/// Fails if a newer version of the format is needed to read the branch, or with `to_write` to
/// change it.
pub(crate) async fn check_format(reader: &impl Reader, to_write: bool) -> Result<()> {
    let check = |bytes: &[u8]| {
        let row = Row::open(bytes)?;
        let (Some(Value::Integer(read)), Some(Value::Integer(write))) = (row.get(0)?, row.get(1)?)
        else {
            return Err(Error::CorruptRow("damaged format version"));
        };
        if read > FORMAT {
            return Err(Error::NewerFormat { can_read: false });
        }
        if to_write && write > FORMAT {
            return Err(Error::NewerFormat { can_read: true });
        }
        Ok(())
    };
    reader.read(&format_key(), check).await?;
    Ok(())
}

fn format_key() -> Vec<u8> {
    encode_key(SETTINGS_ID, &[Value::Text("format".to_owned())])
}

fn next_id_key() -> Vec<u8> {
    encode_key(SETTINGS_ID, &[Value::Text("next_id".to_owned())])
}

/// Returns whether keys with this ID do not belong to a table or index.
pub(super) fn is_reserved(id: u32) -> bool {
    id < FIRST_TABLE_ID
}

/// Returns the ID that the next table or index gets.
pub(super) async fn next_free_id(reader: &impl Reader) -> Result<u32> {
    Ok(match reader.get(&next_id_key()).await? {
        None => FIRST_TABLE_ID,
        Some(bytes) => match Row::open(&bytes)?.get(0)? {
            Some(Value::Integer(id)) => {
                u32::try_from(id).map_err(|_| Error::InvalidTable("no table IDs left".into()))?
            }
            _ => return Err(Error::CorruptRow("damaged next table ID")),
        },
    })
}

/// Checks the definition of a new table, adjusts the columns to how they are
/// stored, and returns the indexes of the primary key columns.
fn check_definition(
    name: &str,
    columns: &mut Vec<Column>,
    primary_key: &[&str],
) -> Result<Vec<usize>> {
    let invalid = |reason: String| Err(Error::InvalidTable(reason));
    if name.is_empty() {
        return invalid("the name is empty".into());
    }
    let mut names = HashSet::new();
    for column in columns.iter_mut() {
        check_column(column)?;
        if !names.insert(column.name.to_ascii_lowercase()) {
            return invalid(format!("there are two columns called {:?}", column.name));
        }
        if column.numbering != Numbering::None {
            if !column.column_type.is_integer() || column.default != DefaultValue::default() {
                return invalid(format!(
                    "column {:?} needs type INTEGER and no default to have numbers",
                    column.name
                ));
            }
            if !(primary_key.first()).is_some_and(|first| column.is_called(first)) {
                return invalid(format!(
                    "column {:?} must be the first of the primary key to have numbers",
                    column.name
                ));
            }
        }
    }

    if primary_key.is_empty() {
        if columns.is_empty() {
            return invalid("there are no columns".into());
        }
        columns.push(Column::hidden_key());
        return Ok(vec![columns.len() - 1]);
    }
    let indexes = find_key_columns(columns, primary_key)?;
    for index in &indexes {
        columns[*index].not_null = true;
    }
    Ok(indexes)
}

/// Checks a column of a new table, or a new column, and adjusts its default to how it is
/// stored.
pub(super) fn check_column(column: &mut Column) -> Result<()> {
    let invalid = |reason: String| Err(Error::InvalidTable(reason));
    if column.name.is_empty() {
        return invalid("a column name is empty".into());
    }
    let default = match std::mem::take(&mut column.default) {
        DefaultValue::Constant(default) => column.column_type.accept(Cow::Owned(default)),
        DefaultValue::Now
            if matches!(
                column.column_type,
                Type::Timestamp | Type::Date | Type::Instant
            ) =>
        {
            column.default = DefaultValue::Now;
            return Ok(());
        }
        DefaultValue::RandomUuid if column.column_type == Type::Uuid => {
            column.default = DefaultValue::RandomUuid;
            return Ok(());
        }
        DefaultValue::Now | DefaultValue::RandomUuid => None,
    };
    let mut default = match default {
        Some(default) => default.into_owned(),
        None => {
            return invalid(format!(
                "the default of column {:?} has the wrong type",
                column.name
            ));
        }
    };
    column.fit(&mut default)?;
    column.default = default.into();
    Ok(())
}

/// Adds a column to a table. Rows that are stored already are not written again: when they
/// are read, they get what the default is now, which the column keeps as `missing`. Only if
/// each row gets its own value, a random UUID, all rows are written again.
pub async fn add_column<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    mut column: Column,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    if table
        .columns
        .iter()
        .any(|each| each.is_called(&column.name))
    {
        return Err(Error::ColumnExists(column.name));
    }
    if column.numbering != Numbering::None {
        return Err(Error::Unsupported("numbers in a new column".into()));
    }
    check_column(&mut column)?;
    queue::check_name(&table, &column.name)?;
    if table.series.is_some() {
        series::check_column(&column)?;
        series::check_count(table.visible_columns().len() + 1)?;
    }
    let mut rows = txn.scan(prefix_range(encode_key(table.id, &[]))).await?;
    let mut has_rows = rows.next().await?.is_some();
    drop(rows);
    if table.series.is_some() {
        has_rows = has_rows || super::blocks::has_rows(&*txn, &table).await?;
    }
    // What the rows that are there get. They are not written again, unless each gets its own.
    let own_values = has_rows && column.default == DefaultValue::RandomUuid;
    column.missing = match &column.default {
        DefaultValue::Constant(value) => value.clone(),
        // As in PostgreSQL: all of them get the time of this statement.
        DefaultValue::Now => {
            let now = Value::Timestamp(txn.started().into());
            let mut now = column.column_type.accept(Cow::Owned(now)).ok_or(DAMAGED)?;
            column.fit(now.to_mut())?;
            now.into_owned()
        }
        DefaultValue::RandomUuid => Value::Null,
    };
    if own_values && table.series.is_some() {
        let reason = "a new column with a random UUID as default, in a time series with rows";
        return Err(Error::Unsupported(reason.into()));
    }
    if has_rows && !own_values && column.not_null && column.missing == Value::Null {
        return Err(Error::NullNotAllowed(column.name));
    }
    let old = own_values.then(|| table.clone());
    // The hidden key column stays the last one. It is not stored in the value of a row, so
    // that does not change.
    let position = match table.columns.last() {
        Some(last) if last.is_hidden() => table.columns.len() - 1,
        _ => table.columns.len(),
    };
    table.columns.insert(position, column);
    for key_column in &mut table.primary_key {
        if *key_column >= position {
            *key_column += 1;
        }
    }
    // The computed values come after all columns.
    for column in table.index_columns_mut() {
        if *column >= position {
            *column += 1;
        }
    }
    if let Some(old) = old {
        let with_own_value = |mut row: Vec<Value>| {
            row.insert(position, Value::Uuid(super::Uuid::random()?));
            Ok(row)
        };
        return rebuild(txn, &old, table, with_own_value).await;
    }
    store(txn, &table).await?;
    Ok(table)
}

/// Gives a table without a primary key one. Its columns cannot be NULL from then on. Rows are
/// stored by their key, so this writes all rows and indexes again. Returns the new table
/// definition.
///
/// If this fails, for example because two rows have the same key, the transaction must not be
/// committed.
pub async fn add_primary_key<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    columns: &[&str],
) -> Result<Table> {
    let old = find_table(txn, table_name).await?;
    let invalid = |reason: &str| Err(Error::InvalidTable(reason.into()));
    if old.series.is_some() {
        return invalid(series::NO_DUPLICATES);
    }
    old.refuse_queue("have a primary key: its key is its own")?;
    if !old.columns.last().is_some_and(Column::is_hidden) {
        return invalid("there is more than one primary key");
    }
    if columns.is_empty() {
        return invalid("a primary key needs a column");
    }
    let mut new = old.clone();
    // It is the last one, so the others keep their positions.
    new.columns.pop();
    let count = new.columns.len();
    for column in new.index_columns_mut() {
        if *column >= count {
            *column -= 1; // The computed values come after all columns.
        }
    }
    new.primary_key = find_key_columns(&new.columns, columns)?;
    for column in &new.primary_key {
        new.columns[*column].not_null = true;
    }
    rebuild(txn, &old, new, |mut row| {
        row.pop();
        Ok(row)
    })
    .await
}

/// Writes all rows and indexes of a table again, with a new ID, as `new` says, after `change`
/// has changed each row. Returns the new definition, which is stored. Foreign keys and the
/// tables that refer to it use its name, so they need no change.
///
/// If this fails, for example because two rows have the same key now, the transaction must
/// not be committed.
pub(super) async fn rebuild<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    old: &Table,
    mut new: Table,
    mut change: impl FnMut(Vec<Value>) -> Result<Vec<Value>>,
) -> Result<Table> {
    new.id = next_id(txn).await?;
    for index in &mut new.indexes {
        index.id = next_id(txn).await?;
    }
    for search in &mut new.searches {
        search.index.id = next_id(txn).await?;
    }
    txn.reset_numbers(new.id);
    let mut last_key = None;
    loop {
        let batch = next_rows(txn, old, &mut last_key).await?;
        if batch.is_empty() {
            break;
        }
        for row in batch {
            rows::insert(txn, &new, change(row)?).await?;
        }
    }
    delete_all(txn, old.id).await?;
    for id in old.entry_ids() {
        delete_all(txn, id).await?;
    }
    if let Some(highest) = txn.get_untracked(&numbers_key(old.id)).await? {
        txn.delete(&numbers_key(old.id)).await?;
        txn.put_highest(&numbers_key(new.id), &highest).await?;
    }
    // A new key can make an automatic index unnecessary.
    adjust_indexes(txn, &mut new).await?;
    store(txn, &new).await?;
    Ok(new)
}

/// Like `find_columns`, for those of a key or an index.
fn find_key_columns(columns: &[Column], names: &[&str]) -> Result<Vec<usize>> {
    let found = find_columns(columns, names)?;
    for column in found.iter().map(|index| &columns[*index]) {
        if !column.column_type.is_comparable() {
            let column_type = column.column_type;
            let reason = format!("column {:?} in a key, as it is {column_type}", column.name);
            return Err(Error::Unsupported(reason));
        }
    }
    Ok(found)
}

/// Returns the positions of columns by name. Each can be used only once.
pub(super) fn find_columns(columns: &[Column], names: &[&str]) -> Result<Vec<usize>> {
    let mut indexes = Vec::new();
    for name in names {
        let found = columns.iter().position(|column| column.is_called(name));
        let index = found.ok_or_else(|| Error::ColumnNotFound((*name).to_owned()))?;
        if indexes.contains(&index) {
            let reason = format!("column {name:?} is used twice");
            return Err(Error::InvalidTable(reason));
        }
        indexes.push(index);
    }
    Ok(indexes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Database,
        btree::Snapshot,
        relational::Type,
        store::{MAIN_BRANCH, MemoryStore},
        test_util::run,
    };

    fn column(name: &str, column_type: Type) -> Column {
        Column {
            name: name.to_owned(),
            column_type,
            size: Size::Any,
            missing: Value::Null,
            numbering: Numbering::None,
            not_null: false,
            default: DefaultValue::default(),
            unknown: UnknownFields::default(),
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

    /// The blocks have an ID of their own. It belongs to the table: nothing else gets it,
    /// `check_integrity` knows it, and what is under it goes with the table.
    #[test]
    fn the_blocks_of_a_time_series_belong_to_it() {
        use crate::relational::check_integrity;
        let store = MemoryStore::new();
        let mut txn = begin(&store, MAIN_BRANCH);
        let columns = vec![
            column("time", Type::Instant),
            column("device", Type::Integer),
        ];
        let created = create_series_table(&mut txn, "readings", columns, &["DEVICE"], "Time", None);
        let table = run(created).unwrap();
        let series = table.series.clone().unwrap();
        assert_eq!((series.columns, series.time), (vec![1], 0));
        assert_eq!(table.primary_key, [2]);
        assert!(table.columns[0].not_null && table.columns[1].not_null);
        assert_eq!(table.columns[0].default, DefaultValue::Now);
        assert_eq!(run(find_table(&txn, "readings")).unwrap(), table);
        let other = create(&mut txn, "other");
        assert!(table.id < series.blocks && series.blocks < other.id);

        for second in 0..5 {
            let time = crate::relational::Timestamp::new(second * 1_000_000).unwrap();
            let row = vec![
                Value::Instant(time),
                Value::Integer(second % 2),
                Value::Null,
            ];
            run(rows::insert(&mut txn, &table, row)).unwrap();
        }
        assert_eq!(
            run(super::super::blocks::seal(&mut txn, &table, 3, 2)).unwrap(),
            3
        );
        let blocks = prefix_range(encode_key(series.blocks, &[]));
        // The entry of the seal, and two blocks with two columns each.
        assert_eq!(run(count_keys(&txn, blocks.clone())), 5);
        let no_problems = Vec::<String>::new();
        assert_eq!(run(check_integrity(&txn)).unwrap(), no_problems);
        run(rename_for_test(&mut txn)).unwrap();
        run(drop_table(&mut txn, "measurements")).unwrap();
        assert_eq!(run(count_keys(&txn, blocks)), 0);
        assert_eq!(run(check_integrity(&txn)).unwrap(), no_problems);
        assert_eq!(table_names(&txn), ["other"]);
    }

    /// The second line: SQL refuses these before it reads a row.
    #[test]
    fn rows_of_a_time_series_are_not_changed_below_sql_either() {
        let store = MemoryStore::new();
        let mut txn = begin(&store, MAIN_BRANCH);
        let columns = vec![column("time", Type::Instant), column("n", Type::Integer)];
        let table = run(create_series_table(
            &mut txn,
            "t",
            columns,
            &[],
            "time",
            None,
        ))
        .unwrap();
        let time = Value::Instant(crate::relational::Timestamp::new(0).unwrap());
        let row = vec![time, Value::Integer(1), Value::Null];
        let stored = run(rows::insert(&mut txn, &table, row)).unwrap();
        let key = [stored[2].clone()];
        let change = || rows::Change {
            old: stored.clone(),
            new: stored.clone(),
        };
        let is_refused = |result: Result<()>| matches!(result, Err(Error::Unsupported(_)));
        assert!(is_refused(
            run(rows::update(&mut txn, &table, &key, stored.clone())).map(|_| ())
        ));
        assert!(is_refused(
            run(rows::delete(&mut txn, &table, &key)).map(|_| ())
        ));
        assert!(is_refused(run(rows::update_all(
            &mut txn,
            &table,
            &[1],
            vec![change()]
        ))));
        assert!(is_refused(run(rows::delete_all(
            &mut txn,
            &table,
            std::slice::from_ref(&stored)
        ))));
        assert!(run(rows::get(&txn, &table, &key)).unwrap().is_some());
    }

    async fn count_keys(txn: &WriteTxn<'_, MemoryStore>, range: crate::btree::KeyRange) -> usize {
        let mut cursor = txn.scan(range).await.unwrap();
        let mut count = 0;
        while cursor.next().await.unwrap().is_some() {
            count += 1;
        }
        count
    }

    async fn rename_for_test(txn: &mut WriteTxn<'_, MemoryStore>) -> Result<Table> {
        crate::relational::rename_table(txn, "readings", "measurements").await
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
                default: Value::Integer(1).into(),
                ..column("score", Type::Real)
            },
            column("active", Type::Boolean),
            column("photo", Type::Blob),
        ];
        let created = run(create_table(&mut txn, "Users", columns, &["ID", "region"])).unwrap();
        assert_eq!(created.id, 100);
        assert_eq!(created.primary_key, [1, 0]);
        assert_eq!(created.columns[2].default, Value::Real(1.0).into());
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
            default: Value::Text("x".into()).into(),
            ..column("age", Type::Integer)
        };
        let cases: [(&str, Vec<Column>, &[&str]); 7] = [
            ("", vec![id()], &["id"]),
            ("t", vec![], &[]),
            ("t", vec![id()], &["other"]),
            ("t", vec![id()], &["id", "ID"]),
            ("t", vec![id(), column("ID", Type::Text)], &["id"]),
            ("t", vec![id(), column("", Type::Text)], &["id"]),
            ("t", vec![id(), wrong_default], &["id"]),
        ];
        for (name, columns, primary_key) in cases {
            let result = run(create_table(&mut txn, name, columns, primary_key));
            assert!(matches!(
                result,
                Err(Error::InvalidTable(_) | Error::ColumnNotFound(_))
            ));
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

    #[test]
    fn a_branch_that_needs_a_newer_version_is_refused() {
        let database = Database::new(MemoryStore::new());
        let set = |branch: &str, read, write| {
            // As a newer version would, so without the check.
            let mut txn = run(WriteTxn::begin(database.store(), branch)).unwrap();
            let versions = encode_row(&[Value::Integer(read), Value::Integer(write)]);
            run(txn.put(&format_key(), &versions)).unwrap();
            run(txn.commit()).unwrap();
        };
        // Returns whether it can be read and written.
        let works = |branch: &str| {
            let result = |result: Result<()>| match result {
                Ok(()) => true,
                Err(Error::NewerFormat { .. }) => false,
                Err(error) => panic!("{error}"),
            };
            let write = result(run(database.write(branch)).map(drop));
            let exclusive = result(run(database.write_exclusive(branch)).map(drop));
            assert_eq!(write, exclusive);
            (result(run(database.read(branch)).map(drop)), write)
        };
        assert_eq!(works(MAIN_BRANCH), (true, true)); // It says nothing.
        set(MAIN_BRANCH, FORMAT, FORMAT);
        assert_eq!(works(MAIN_BRANCH), (true, true));
        run(database.store().create_branch("old", MAIN_BRANCH)).unwrap();

        set(MAIN_BRANCH, FORMAT, FORMAT + 1);
        assert_eq!(works(MAIN_BRANCH), (true, false));
        set(MAIN_BRANCH, FORMAT + 1, FORMAT + 1);
        assert_eq!(works(MAIN_BRANCH), (false, false));
        // Each branch has its own.
        assert_eq!(works("old"), (true, true));
        run(database.store().create_branch("new", MAIN_BRANCH)).unwrap();
        assert_eq!(works("new"), (false, false));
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
