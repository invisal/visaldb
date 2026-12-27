//! Names for the numbers of columns, so that statements that use sequences of PostgreSQL
//! work. The numbers are those of the table, see [`Numbering`], and not in here.

use super::{
    Column, DefaultValue, Numbering, Table, UnknownFields, Value,
    catalog::{self, SEQUENCES_ID, find_table, find_view, numbers_key, store},
    encode_key,
    fields::{DAMAGED, Fields, Writer},
    prefix_range,
};
use crate::{
    Error, Result,
    btree::{Order, Reader, WriteTxn},
    store::PageStore,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Sequence {
    pub name: String,
    /// The table and the column that it belongs to. It is dropped with the table.
    pub owner: Option<(String, String)>,
    /// The first number.
    pub start: i64,
    /// What a newer version has stored about it, see `fields`.
    pub unknown: UnknownFields,
}

impl Sequence {
    /// Numbered fields, see `fields`: 0 name, 1 table and 2 column if it belongs to one,
    /// 3 first number.
    pub(super) fn encode(&self) -> Vec<u8> {
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, Value::Text(self.name.clone()));
        if let Some((table, column)) = &self.owner {
            fields.add(1, Value::Text(table.clone()));
            fields.add(2, Value::Text(column.clone()));
        }
        fields.add(3, Value::Integer(self.start));
        fields.finish()
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut fields = Fields::open(bytes)?;
        let name = fields.text(0)?.ok_or(DAMAGED)?;
        Ok(Self {
            owner: match (fields.text(1)?, fields.text(2)?) {
                (Some(table), Some(column)) => Some((table, column)),
                (None, None) => None,
                _ => return Err(DAMAGED),
            },
            start: fields.integer(3)?.ok_or(DAMAGED)?,
            unknown: fields.finish(&name)?,
            name,
        })
    }

    fn is_of(&self, table: &str) -> bool {
        let owner = self.owner.as_ref();
        owner.is_some_and(|(owner, _)| owner.eq_ignore_ascii_case(table))
    }
}

fn sequence_key(name: &str) -> Vec<u8> {
    encode_key(SEQUENCES_ID, &[Value::Text(name.to_ascii_lowercase())])
}

pub async fn find_sequence(reader: &impl Reader, name: &str) -> Result<Sequence> {
    match reader.get(&sequence_key(name)).await? {
        Some(bytes) => Sequence::decode(&bytes),
        None => Err(Error::SequenceNotFound(name.to_owned())),
    }
}

pub async fn list_sequences(reader: &impl Reader) -> Result<Vec<Sequence>> {
    let range = prefix_range(encode_key(SEQUENCES_ID, &[]));
    let mut cursor = reader.scan(range, Order::Ascending).await?;
    let mut sequences = Vec::new();
    while let Some(entry) = cursor.next().await? {
        sequences.push(Sequence::decode(&entry.value().await?)?);
    }
    Ok(sequences)
}

pub async fn create_sequence<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    start: i64,
) -> Result<()> {
    if txn.get(&sequence_key(name)).await?.is_some() {
        return Err(Error::SequenceExists(name.to_owned()));
    }
    let has_table = match find_table(txn, name).await {
        Err(Error::TableNotFound(_)) => false,
        found => found.map(|_| true)?,
    };
    if has_table || find_view(txn, name).await?.is_some() {
        return Err(Error::TableExists(name.to_owned()));
    }
    let sequence = Sequence {
        name: name.to_owned(),
        owner: None,
        start,
        unknown: UnknownFields::default(),
    };
    txn.put(&sequence_key(name), &sequence.encode()).await
}

/// Lets a sequence belong to a column. This does not give the column numbers yet.
pub async fn own_sequence<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    table: &str,
    column: &str,
) -> Result<()> {
    let mut sequence = find_sequence(txn, name).await?;
    let table = find_table(txn, table).await?;
    table.refuse_series("give numbers to its rows")?;
    let column = &table.columns[position(&table, column)?];
    let owner = (table.name.clone(), column.name.clone());
    if sequence.owner.as_ref().is_some_and(|old| *old != owner)
        && numbered_table(txn, name).await?.is_some()
    {
        let reason = "a sequence for more than one column";
        return Err(Error::Unsupported(reason.into()));
    }
    sequence.owner = Some(owner);
    txn.put(&sequence_key(name), &sequence.encode()).await
}

pub async fn drop_sequence<S: PageStore>(txn: &mut WriteTxn<'_, S>, name: &str) -> Result<()> {
    find_sequence(txn, name).await?;
    if let Some(table) = numbered_table(txn, name).await? {
        let reason = format!(
            "sequence {name:?} still gives table {:?} numbers",
            table.name
        );
        return Err(Error::InvalidTable(reason));
    }
    txn.delete(&sequence_key(name)).await?;
    Ok(())
}

/// Must be called when a table is dropped.
pub(super) async fn drop_sequences_of<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &str,
) -> Result<()> {
    for sequence in list_sequences(txn).await? {
        if sequence.is_of(table) {
            txn.delete(&sequence_key(&sequence.name)).await?;
        }
    }
    Ok(())
}

/// Must be called when a table or one of its columns gets another name.
pub(super) async fn rename_owner<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &str,
    new_table: &str,
    column: Option<(&str, &str)>,
) -> Result<()> {
    for mut sequence in list_sequences(txn).await? {
        let Some((owner, owner_column)) = &mut sequence.owner else {
            continue;
        };
        if !owner.eq_ignore_ascii_case(table) {
            continue;
        }
        match column {
            None => *owner = new_table.to_owned(),
            Some((old, new)) if owner_column.eq_ignore_ascii_case(old) => {
                *owner_column = new.to_owned();
            }
            Some(_) => continue,
        }
        txn.put(&sequence_key(&sequence.name), &sequence.encode())
            .await?;
    }
    Ok(())
}

pub struct NewNumbers<'a> {
    pub numbering: Numbering,
    /// The name that the numbers get. It must exist.
    pub sequence: Option<&'a str>,
    /// The first number, unless the sequence has a higher one.
    pub start: i64,
}

/// Lets a column get numbers from now on. The table can get its primary key later, but until
/// then, all rows need their own number.
pub async fn number_column<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &str,
    column: &str,
    numbers: NewNumbers<'_>,
) -> Result<()> {
    let mut table = find_table(txn, table).await?;
    table.refuse_series("give numbers to its rows")?;
    let position = position(&table, column)?;
    let mut others = table.visible_columns().iter();
    if others.any(|other| other.numbering != Numbering::None) {
        let reason = "table already has a column with numbers, and can have only one";
        return Err(Error::InvalidTable(reason.into()));
    }
    let column = &mut table.columns[position];
    if !column.column_type.is_integer() || column.default != DefaultValue::default() {
        let name = &column.name;
        let reason = format!("column {name:?} needs type INTEGER and no default to have numbers");
        return Err(Error::InvalidTable(reason));
    }
    column.numbering = numbers.numbering;
    let column = column.name.clone();
    let mut start = numbers.start;
    if let Some(name) = numbers.sequence {
        start = start.max(find_sequence(txn, name).await?.start);
        own_sequence(txn, name, &table.name, &column).await?;
    }
    store(txn, &table).await?;
    skip_until(txn, &table, start - 1).await
}

/// Makes sure that the numbers go on after `last`. If there were higher ones already, they
/// go on after those.
pub async fn set_sequence<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    last: i64,
) -> Result<()> {
    let table = match find_sequence(txn, name).await {
        Err(Error::SequenceNotFound(_)) => None,
        found => found.map(Some)?,
    };
    let is_known = table.is_some();
    let Some(table) = numbered_table(txn, name).await? else {
        return Err(match is_known {
            true => Error::Unsupported("setval for a sequence that no column uses".into()),
            false => Error::SequenceNotFound(name.to_owned()),
        });
    };
    skip_until(txn, &table, last).await
}

async fn skip_until<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    last: i64,
) -> Result<()> {
    if last > 0 {
        let key = numbers_key(table.id);
        txn.put_highest(&key, &last.to_be_bytes()).await?;
        txn.skip_number(table.id, last, false);
    }
    Ok(())
}

/// Returns the table with a column that gets the numbers of this sequence. Without one of this
/// name, it can be the one that PostgreSQL would have made for a column, such as
/// `users_id_seq` for `users.id`.
async fn numbered_table(reader: &impl Reader, name: &str) -> Result<Option<Table>> {
    let owners = match find_sequence(reader, name).await {
        Ok(sequence) => sequence.owner.into_iter().collect(),
        Err(Error::SequenceNotFound(_)) => {
            let name = name.strip_suffix("_seq").unwrap_or_default();
            let places = name.match_indices('_');
            let owner = |at| (name[..at].to_owned(), name[at + 1..].to_owned());
            places.map(|(at, _)| owner(at)).collect::<Vec<_>>()
        }
        Err(error) => return Err(error),
    };
    for (table, column) in owners {
        let table = match find_table(reader, &table).await {
            Err(Error::TableNotFound(_)) => continue,
            found => found?,
        };
        let mut columns = table.visible_columns().iter();
        if columns.any(|each| each.is_called(&column) && each.numbering != Numbering::None) {
            return Ok(Some(table));
        }
    }
    Ok(None)
}

fn position(table: &Table, column: &str) -> Result<usize> {
    catalog::find_columns(table.visible_columns(), &[column]).map(|found| found[0])
}

/// Fails if a new row needs a number that it cannot get.
pub(super) fn check_missing(table: &Table, row: &[Value]) -> Result<()> {
    let is_missing = |(column, value): (&Column, &Value)| {
        column.numbering != Numbering::None && *value == Value::Null
    };
    let columns = table.columns.iter().zip(row);
    match columns.into_iter().find(|each| is_missing(*each)) {
        None => Ok(()),
        Some((column, _)) => Err(Error::Unsupported(format!(
            "numbers for column {:?}, which is not the first of the primary key",
            column.name
        ))),
    }
}
