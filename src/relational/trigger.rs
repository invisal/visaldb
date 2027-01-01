//! Triggers, which are part of the definition of their table, and the functions that they run,
//! which have a key of their own as many tables can use the same one.
//!
//! Only the SQL layer can run a function, so the functions of `rows` do not know triggers.

use super::{
    Table, UnknownFields, Value,
    catalog::{self, FUNCTIONS_ID, find_table, list_tables, store},
    encode_key,
    fields::{DAMAGED, Fields, Writer},
    prefix_range,
};
use crate::{
    Error, Result,
    btree::{Order, Reader, WriteTxn},
    store::PageStore,
};

/// Runs a function when rows of its table change.
#[derive(Clone, Debug, PartialEq)]
pub struct Trigger {
    /// No other trigger of the table has it, but one of another table can.
    pub name: String,
    pub function: String,
    pub timing: Timing,
    /// Runs for each row, and not once for each statement.
    pub for_each_row: bool,
    pub events: Events,
    /// `UPDATE OF`: positions of the columns that a statement has to change. Empty for any.
    pub update_columns: Vec<usize>,
    /// WHEN, as in SQL, without parentheses around it. It uses the rows `old` and `new`.
    pub condition: Option<String>,
    /// What the function gets as `TG_ARGV`.
    pub arguments: Vec<String>,
    pub is_disabled: bool,
    /// What a newer version has stored about it, see `fields`.
    pub unknown: UnknownFields,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timing {
    Before,
    After,
}

/// What happens to a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Insert,
    Update,
    Delete,
}

/// The kinds of statements that a trigger runs for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Events {
    pub insert: bool,
    pub update: bool,
    pub delete: bool,
}

impl Events {
    /// These numbers are stored, so they must never change.
    fn code(self) -> i64 {
        i64::from(self.insert) | i64::from(self.update) << 1 | i64::from(self.delete) << 2
    }

    fn from_code(code: i64) -> Option<Self> {
        (1..8).contains(&code).then_some(Self {
            insert: code & 1 != 0,
            update: code & 2 != 0,
            delete: code & 4 != 0,
        })
    }
}

impl Trigger {
    pub fn is_called(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    /// Returns whether it runs for this kind of change, if WHEN and UPDATE OF allow it too.
    pub fn runs_for(&self, event: Event) -> bool {
        let is_for = match event {
            Event::Insert => self.events.insert,
            Event::Update => self.events.update,
            Event::Delete => self.events.delete,
        };
        is_for && !self.is_disabled
    }

    /// The fields are in the comment of `Table`.
    pub(super) fn encode(&self) -> Value {
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, Value::Text(self.name.clone()));
        fields.add(1, Value::Text(self.function.clone()));
        if self.timing == Timing::Before {
            fields.add(2, Value::Integer(1));
        }
        fields.add_flag(3, self.for_each_row);
        fields.add(4, Value::Integer(self.events.code()));
        fields.add_numbers(5, self.update_columns.iter().copied());
        if let Some(condition) = &self.condition {
            fields.add(6, Value::Text(condition.clone()));
        }
        fields.add_list(7, self.arguments.iter().cloned().map(Value::Text));
        fields.add_flag(8, self.is_disabled);
        Value::Blob(fields.finish())
    }

    pub(super) fn decode(bytes: &[u8], column_count: usize, table: &str) -> Result<Self> {
        let mut fields = Fields::open(bytes)?;
        Ok(Self {
            name: fields.text(0)?.ok_or(DAMAGED)?,
            function: fields.text(1)?.ok_or(DAMAGED)?,
            timing: match fields.integer(2)? {
                None => Timing::After,
                Some(1) => Timing::Before,
                Some(_) => return Err(DAMAGED),
            },
            for_each_row: fields.flag(3)?,
            events: (fields.integer(4)?.and_then(Events::from_code)).ok_or(DAMAGED)?,
            update_columns: fields.numbers(5, column_count)?,
            condition: fields.text(6)?,
            arguments: fields.texts(7)?,
            is_disabled: fields.flag(8)?,
            unknown: fields.finish(table)?,
        })
    }
}

/// A function that triggers can run, written in PL/pgSQL.
#[derive(Clone, Debug, PartialEq)]
pub struct Function {
    pub name: String,
    pub body: String,
    /// What a newer version has stored about it, see `fields`.
    pub unknown: UnknownFields,
}

impl Function {
    /// Numbered fields, see `fields`: 0 name, 1 body.
    pub(super) fn encode(&self) -> Vec<u8> {
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, Value::Text(self.name.clone()));
        fields.add(1, Value::Text(self.body.clone()));
        fields.finish()
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut fields = Fields::open(bytes)?;
        let name = fields.text(0)?.ok_or(DAMAGED)?;
        Ok(Self {
            body: fields.text(1)?.ok_or(DAMAGED)?,
            unknown: fields.finish(&name)?,
            name,
        })
    }
}

fn function_key(name: &str) -> Vec<u8> {
    encode_key(FUNCTIONS_ID, &[Value::Text(name.to_ascii_lowercase())])
}

pub async fn find_function(reader: &impl Reader, name: &str) -> Result<Function> {
    match reader.get(&function_key(name)).await? {
        Some(bytes) => Function::decode(&bytes),
        None => Err(Error::FunctionNotFound(name.to_owned())),
    }
}

/// Returns all functions, sorted by name.
pub async fn list_functions(reader: &impl Reader) -> Result<Vec<Function>> {
    let range = prefix_range(encode_key(FUNCTIONS_ID, &[]));
    let mut cursor = reader.scan(range, Order::Ascending).await?;
    let mut functions = Vec::new();
    while let Some(entry) = cursor.next().await? {
        functions.push(Function::decode(&entry.value().await?)?);
    }
    Ok(functions)
}

/// Stores a function. This does not check its body. With `replace`, there can be one with
/// this name already, and its triggers run the new one from now on.
pub async fn create_function<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    function: &Function,
    replace: bool,
) -> Result<()> {
    let mut function = function.clone();
    match find_function(txn, &function.name).await {
        Err(Error::FunctionNotFound(_)) => {}
        Ok(old) if replace => function.unknown = old.unknown,
        Ok(_) => return Err(Error::FunctionExists(function.name)),
        Err(error) => return Err(error),
    }
    txn.put(&function_key(&function.name), &function.encode())
        .await
}

/// Drops a function. If triggers run it, this is an error, or with `cascade` they are dropped
/// too.
pub async fn drop_function<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    cascade: bool,
) -> Result<()> {
    let function = find_function(txn, name).await?;
    let runs = |trigger: &Trigger| trigger.function.eq_ignore_ascii_case(name);
    for mut table in list_tables(txn).await? {
        let Some(trigger) = table.triggers.iter().find(|trigger| runs(trigger)) else {
            continue;
        };
        if !cascade {
            return Err(still_needed(&function.name, trigger, &table));
        }
        table.triggers.retain(|trigger| !runs(trigger));
        store(txn, &table).await?;
    }
    txn.delete(&function_key(name)).await?;
    Ok(())
}

pub(super) fn still_needed(name: &str, trigger: &Trigger, table: &Table) -> Error {
    Error::NeededByTrigger {
        name: name.to_owned(),
        trigger: trigger.name.clone(),
        table: table.name.clone(),
    }
}

/// Adds a trigger to the definition of a table. The caller must make sure that its condition
/// is valid. With `replace`, the table can have one with this name already.
pub async fn create_trigger<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    trigger: Trigger,
    replace: bool,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    table.refuse_series("have a trigger")?;
    table.refuse_queue("have a trigger. A trigger of another table can add messages to it")?;
    // Reading it also makes sure that nobody drops it at the same time.
    find_function(txn, &trigger.function).await?;
    if trigger.name.is_empty() {
        return Err(Error::InvalidTable("the trigger name is empty".into()));
    }
    if let Some(old) = table
        .triggers
        .iter()
        .position(|t| t.is_called(&trigger.name))
    {
        if !replace {
            return Err(Error::TriggerExists {
                trigger: trigger.name,
                table: table.name,
            });
        }
        table.triggers.remove(old);
    }
    table.triggers.push(trigger);
    sort(&mut table);
    store(txn, &table).await?;
    Ok(table)
}

pub async fn drop_trigger<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    name: &str,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    let position = position(&table, name)?;
    table.triggers.remove(position);
    store(txn, &table).await?;
    Ok(table)
}

pub async fn rename_trigger<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    name: &str,
    new_name: &str,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    let position = position(&table, name)?;
    if new_name.is_empty() {
        return Err(Error::InvalidTable("the trigger name is empty".into()));
    }
    let mut others = table.triggers.iter().enumerate();
    if others.any(|(other, trigger)| other != position && trigger.is_called(new_name)) {
        return Err(Error::TriggerExists {
            trigger: new_name.to_owned(),
            table: table.name,
        });
    }
    table.triggers[position].name = new_name.to_owned();
    sort(&mut table);
    store(txn, &table).await?;
    Ok(table)
}

/// Lets a trigger run, or not any more. Without a name, all triggers of the table.
pub async fn enable_trigger<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table_name: &str,
    name: Option<&str>,
    is_enabled: bool,
) -> Result<Table> {
    let mut table = find_table(txn, table_name).await?;
    match name {
        Some(name) => {
            let position = position(&table, name)?;
            table.triggers[position].is_disabled = !is_enabled;
        }
        None => {
            for trigger in &mut table.triggers {
                trigger.is_disabled = !is_enabled;
            }
        }
    }
    catalog::store(txn, &table).await?;
    Ok(table)
}

/// PostgreSQL runs them in the order of their names.
fn sort(table: &mut Table) {
    table.triggers.sort_by(|a, b| a.name.cmp(&b.name));
}

fn position(table: &Table, name: &str) -> Result<usize> {
    let position = table.triggers.iter().position(|each| each.is_called(name));
    position.ok_or_else(|| Error::TriggerNotFound {
        trigger: name.to_owned(),
        table: table.name.clone(),
    })
}
