//! The rules of a table that is a queue. See `docs/internals/07-queue.md`.
//!
//! A queue is a normal table with three columns of its own in front, and the key
//! `(visible_at, id)`. So the first rows of the table are the messages that can be taken
//! next, and taking one moves it to the time when it can be taken again.
//!
//! What is refused here can be allowed later, but not the other way round.

use std::ops::Bound;

use super::{
    Column, DefaultValue, Numbering, Size, Table, Timestamp, Type, UnknownFields, Value,
    catalog::numbers_key,
    encode_key,
    fields::{DAMAGED, Fields, Writer},
    prefix_range, rows,
};
use crate::{
    Error, Result,
    btree::{Order, Reader, WriteTxn},
    store::PageStore,
};

/// Where the columns are that every queue has. Those of the user come after them.
pub const ID: usize = 0;
pub const VISIBLE_AT: usize = 1;
pub const ATTEMPTS: usize = 2;

/// How many columns a queue has before those of the user.
pub const OWN_COLUMNS: usize = 3;

const NAMES: [&str; OWN_COLUMNS] = ["id", "visible_at", "attempts"];

/// The name of what is not stored: the key of a message, as one text.
pub const RECEIPT: &str = "receipt";

/// How long a message is held if the table does not say.
pub const DEFAULT_LEASE: i64 = 30 * SECOND;

const SECOND: i64 = 1_000_000;

/// The shortest and the longest time that a message can be held.
const MIN_LEASE: i64 = SECOND;
const MAX_LEASE: i64 = 30 * 24 * 60 * 60 * SECOND;

/// How many numbers for `id` are set aside at once, see `set_id`.
const ID_STEP: i64 = 1024;

/// How many messages `take` reads at least before it asks which of them others have.
const MIN_ROUND: usize = 32;

pub const LEASE_EXAMPLE: &str = "a lease takes a whole number and SECONDS, MINUTES, HOURS or \
                                 DAYS, such as LEASE 30 SECONDS. It is 1 second at least, and \
                                 30 days at most";

pub const WAIT_EXAMPLE: &str = "WAIT takes a whole number and SECONDS, MINUTES or HOURS, such as \
                                WAIT 20 SECONDS. It is 1 second at least, and 1 hour at most";

/// The longest that `TAKE ... WAIT` waits.
const MAX_WAIT: i64 = 60 * 60 * SECOND;

/// Returns the microseconds of what comes after `WAIT`.
pub fn wait(count: i64, unit: &str) -> Option<i64> {
    lease(count, unit).filter(|wait| *wait <= MAX_WAIT)
}

/// What a table has that is a queue.
#[derive(Clone, Debug, PartialEq)]
pub struct Queue {
    /// How long a message that was taken is held, in microseconds.
    pub lease: i64,
    /// How many times a message can be taken. Without it, any number of times.
    pub retry: Option<i64>,
    pub unknown: UnknownFields,
}

impl Queue {
    pub fn new(lease: Option<i64>, retry: Option<i64>) -> Self {
        Self {
            lease: lease.unwrap_or(DEFAULT_LEASE),
            retry,
            unknown: UnknownFields::default(),
        }
    }

    pub(super) fn encode(&self) -> Value {
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, Value::Integer(self.lease));
        if let Some(retry) = self.retry {
            fields.add(1, Value::Integer(retry));
        }
        Value::Blob(fields.finish())
    }

    pub(super) fn decode(bytes: &[u8], table: &str) -> Result<Self> {
        let mut fields = Fields::open(bytes)?;
        let lease = fields.integer(0)?.ok_or(DAMAGED)?;
        let retry = fields.integer(1)?;
        let unknown = fields.finish(table)?;
        let is_valid = (MIN_LEASE..=MAX_LEASE).contains(&lease) && retry.is_none_or(|n| n >= 1);
        match is_valid {
            true => Ok(Self {
                lease,
                retry,
                unknown,
            }),
            false => Err(DAMAGED),
        }
    }
}

fn invalid<T>(reason: String) -> Result<T> {
    Err(Error::InvalidTable(reason))
}

/// Returns a lease in microseconds, from a number and a unit as they are written.
pub fn lease(count: i64, unit: &str) -> Option<i64> {
    let unit = match unit.to_ascii_uppercase().as_str() {
        "SECOND" | "SECONDS" => SECOND,
        "MINUTE" | "MINUTES" => 60 * SECOND,
        "HOUR" | "HOURS" => 60 * 60 * SECOND,
        "DAY" | "DAYS" => 24 * 60 * 60 * SECOND,
        _ => return None,
    };
    let lease = count.checked_mul(unit)?;
    (MIN_LEASE..=MAX_LEASE).contains(&lease).then_some(lease)
}

/// Returns whether a name is one that a queue uses itself.
pub fn is_own_name(name: &str) -> bool {
    let mut names = NAMES.iter().chain([&RECEIPT]);
    names.any(|own| own.eq_ignore_ascii_case(name))
}

/// Returns the columns of a new queue: its own, and then those of the user.
pub(super) fn define(columns: Vec<Column>) -> Result<Vec<Column>> {
    if let Some(column) = columns.iter().find(|column| is_own_name(&column.name)) {
        return invalid(format!(
            "a queue has a column {:?} of its own. Give yours another name",
            column.name.to_ascii_lowercase()
        ));
    }
    let own = |name: &str, column_type, default| Column {
        name: name.to_owned(),
        column_type,
        size: Size::Any,
        not_null: true,
        default,
        missing: Value::Null,
        numbering: Numbering::None,
        unknown: UnknownFields::default(),
    };
    let mut all = vec![
        own(NAMES[ID], Type::Integer, DefaultValue::default()),
        own(NAMES[VISIBLE_AT], Type::Instant, DefaultValue::Now),
        own(NAMES[ATTEMPTS], Type::Int32, Value::Integer(0).into()),
    ];
    all.extend(columns);
    Ok(all)
}

/// The names of the columns of the key, for a new queue.
pub(super) const KEY: [&str; 2] = [NAMES[VISIBLE_AT], NAMES[ID]];

/// Returns whether a table that says it is a queue has what every queue has.
pub(super) fn is_valid(columns: &[Column], primary_key: &[usize]) -> bool {
    let types = [Type::Integer, Type::Instant, Type::Int32];
    let mut own = columns.iter().zip(NAMES).zip(types);
    columns.len() >= OWN_COLUMNS
        && own.all(|((column, name), column_type)| {
            column.name == name && column.column_type == column_type
        })
        && primary_key == [VISIBLE_AT, ID]
}

impl Table {
    /// Fails if this is a queue, which cannot do `what`, such as "have an index".
    pub fn refuse_queue(&self, what: &str) -> Result<()> {
        match self.queue {
            Some(_) => invalid(format!("{} is a queue, which cannot {what}", self.name)),
            None => Ok(()),
        }
    }

    /// Returns the positions of the columns that a new row has values for, in their order,
    /// if a statement does not name them: all that users can see. A queue leaves out its own,
    /// so that `INSERT INTO jobs VALUES (...)` has the columns of `CREATE QUEUE TABLE`.
    pub fn given_columns(&self) -> std::ops::Range<usize> {
        let first = match self.queue {
            Some(_) => OWN_COLUMNS,
            None => 0,
        };
        first..self.visible_columns().len()
    }
}

/// Fails if the column at this position is one that a queue has itself, which stays as it
/// is, or if `new_name` is one that a queue uses.
pub(super) fn check_column_change(
    table: &Table,
    position: usize,
    new_name: Option<&str>,
) -> Result<()> {
    if table.queue.is_none() {
        return Ok(());
    }
    if position < OWN_COLUMNS {
        return invalid(format!(
            "the queue needs its column {:?} as it is",
            table.columns[position].name
        ));
    }
    check_name(table, new_name.unwrap_or_default())
}

/// Fails if a queue would get a column with a name that it uses itself.
pub(super) fn check_name(table: &Table, name: &str) -> Result<()> {
    match table.queue.is_some() && name.eq_ignore_ascii_case(RECEIPT) {
        true => invalid(format!(
            "a queue has a column {RECEIPT:?} of its own. Give yours another name"
        )),
        false => Ok(()),
    }
}

/// Fails if a statement wants to give a new message what only the queue gives.
pub fn check_inserted(table: &Table, positions: &[usize]) -> Result<()> {
    if table.queue.is_none() {
        return Ok(());
    }
    match positions
        .iter()
        .find(|column| [ID, ATTEMPTS].contains(column))
    {
        Some(column) => Err(Error::InvalidQuery(format!(
            "the queue gives a message its {}",
            NAMES[*column]
        ))),
        None => Ok(()),
    }
}

/// Fails if a statement wants to change what a message of a queue cannot change.
pub fn check_updated(table: &Table, positions: &[usize]) -> Result<()> {
    if table.queue.is_none() {
        return Ok(());
    }
    let is_allowed = |column: &&usize| [VISIBLE_AT, ATTEMPTS].contains(column);
    match positions.iter().find(|column| !is_allowed(column)) {
        Some(column) => Err(Error::InvalidQuery(format!(
            "a message of a queue only changes its visible_at and its attempts, not {:?}. \
             Delete it and add another one",
            table.columns[*column].name
        ))),
        None => Ok(()),
    }
}

/// The time of a message that is never taken again.
pub fn dead() -> Timestamp {
    Timestamp::last()
}

/// Returns the key of a message as one text, which is its receipt.
pub fn receipt(visible_at: &Value, id: &Value) -> Value {
    match (visible_at, id) {
        (Value::Instant(time), Value::Integer(id)) => {
            Value::Text(format!("{id}:{}", time.micros()))
        }
        _ => Value::Null,
    }
}

/// Returns the values of `visible_at` and `id` that a receipt stands for, or `None` if it
/// is not one.
pub fn read_receipt(receipt: &str) -> Option<(Value, Value)> {
    let (id, micros) = receipt.split_once(':')?;
    let is_number = |text: &str| {
        let digits = text.strip_prefix('-').unwrap_or(text);
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    };
    if !is_number(id) || !is_number(micros) {
        return None;
    }
    let time = Timestamp::new(micros.parse().ok()?)?;
    Some((Value::Instant(time), Value::Integer(id.parse().ok()?)))
}

/// Gives a new message its `id`, a number that no message of the queue ever had.
///
/// The numbers of other tables are found again from the row with the highest one. A queue is
/// sorted by time, and its messages go away, so the highest number that may have been used
/// is stored. It is stored for many at once, so that only one message in `ID_STEP` writes
/// it. After a restart the next number is the one after it, and those between are left out.
pub(super) async fn set_id<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    row: &mut [Value],
) -> Result<()> {
    if row.get(ID) != Some(&Value::Null) {
        return Ok(());
    }
    let key = numbers_key(table.id);
    let saved = match txn.get_untracked(&key).await? {
        Some(saved) => {
            let saved = <[u8; 8]>::try_from(&saved[..]);
            let saved = saved.map_err(|_| Error::CorruptRow("damaged highest row number"))?;
            i64::from_be_bytes(saved)
        }
        None => 0,
    };
    let none_left = || Error::NoNumbersLeft(NAMES[ID].to_owned());
    let number = txn.take_number_above(table.id, saved, ID_STEP);
    let number = number.ok_or_else(none_left)?;
    if number > saved {
        let highest = number.checked_add(ID_STEP - 1).ok_or_else(none_left)?;
        txn.put_highest(&key, &highest.to_be_bytes()).await?;
    }
    row[ID] = Value::Integer(number);
    txn.added_messages(table.id, 1);
    Ok(())
}

/// Returns from when the first message can be taken that no open transaction holds and
/// that is not dead, or `None` if there is none. That can be before now, if the message came
/// or was let go a moment ago.
///
/// `TAKE ... WAIT` sleeps until then, as nothing is committed when a message that waits
/// gets visible or a lease ends.
pub async fn next_visible(
    reader: &impl Reader,
    table: &Table,
    is_held: impl Fn(&[u8]) -> bool,
) -> Result<Option<Timestamp>> {
    let start = Bound::Included(encode_key(table.id, &[]));
    let end = Bound::Excluded(encode_key(table.id, [&Value::Instant(dead())]));
    let mut cursor = reader.scan((start, end), Order::Ascending).await?;
    while let Some(entry) = cursor.next().await? {
        if is_held(entry.key()) {
            continue;
        }
        let row = rows::decode(table, entry.key(), &entry.value().await?)?;
        return match row[VISIBLE_AT] {
            Value::Instant(time) => Ok(Some(time)),
            _ => Err(DAMAGED),
        };
    }
    Ok(None)
}

/// Takes up to `count` messages that can be taken now, the one that waits longest first.
/// Each is held for `lease` microseconds, or as long as the table says. Returns them as
/// they are stored afterwards.
///
/// A message that was taken as often as the table allows is not returned. It is moved to
/// the end of time, where nobody takes it.
///
/// This does not count as reading the start of the queue, unlike a SELECT. Otherwise two
/// of these at the same time would always be a conflict, and so would this and a new
/// message. What is not there when the transaction commits is the key of a message that
/// it took, and each of these counts as read. To keep even that rare, this leaves the
/// messages that another open transaction has taken, and those that were taken or deleted
/// by a commit since this transaction began.
pub async fn take<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    table: &Table,
    count: usize,
    lease: Option<i64>,
) -> Result<Vec<Vec<Value>>> {
    let Some(queue) = &table.queue else {
        let reason = format!(
            "{} is no queue, so nothing can be taken from it",
            table.name
        );
        return Err(Error::InvalidQuery(reason));
    };
    let now: Timestamp = txn.started().into();
    let dead = dead();
    // Before the end of time, which is for the dead ones.
    let until = now.micros().saturating_add(lease.unwrap_or(queue.lease));
    let until = Timestamp::new(until.min(dead.micros() - 1)).ok_or(DAMAGED)?;
    let (_, end) = prefix_range(encode_key(table.id, [&Value::Instant(now)]));
    let mut start = Bound::Included(encode_key(table.id, &[]));
    let mut taken = Vec::new();
    while taken.len() < count {
        let wanted = (count - taken.len()).max(MIN_ROUND);
        let mut found = Vec::new();
        let mut cursor = txn.scan_untracked((start.clone(), end.clone())).await?;
        while found.len() < wanted
            && let Some(entry) = cursor.next().await?
        {
            let key = entry.key().to_vec();
            let row = rows::decode(table, &key, &entry.value().await?)?;
            found.push((key, row));
        }
        drop(cursor);
        let mut is_end = found.len() < wanted;

        // Not more than are wanted, so that the others are left for someone else.
        let is_dead = |row: &[Value]| match (&row[ATTEMPTS], queue.retry) {
            (Value::Integer(attempts), Some(most)) => *attempts >= most,
            _ => false,
        };
        let mut left = count - taken.len();
        let mut held = Vec::new();
        for (key, row) in found {
            if left == 0 {
                is_end = false;
                break;
            }
            start = Bound::Excluded(key.clone());
            if txn.hold(table.id, &key) {
                left -= usize::from(!is_dead(&row));
                held.push((key, row));
            }
        }
        // After holding them: see `Holding::changed_by_others`.
        let keys: Vec<_> = held.iter().map(|(key, _)| key.clone()).collect();
        let gone = txn.changed_by_others(&keys);
        for (position, (key, mut row)) in held.into_iter().enumerate() {
            if gone.as_ref().is_some_and(|gone| gone[position]) {
                txn.let_go(&key);
                continue;
            }
            let old_key = [row[VISIBLE_AT].clone(), row[ID].clone()];
            let is_dead = is_dead(&row);
            match is_dead {
                true => row[VISIBLE_AT] = Value::Instant(dead),
                false => {
                    row[VISIBLE_AT] = Value::Instant(until);
                    if let Value::Integer(attempts) = &mut row[ATTEMPTS] {
                        *attempts = attempts.saturating_add(1).min(i64::from(i32::MAX));
                    }
                }
            }
            let is_there = rows::update(txn, table, &old_key, row.clone()).await?;
            if is_there && !is_dead {
                taken.push(row);
            }
        }
        if is_end {
            break;
        }
    }
    Ok(taken)
}
