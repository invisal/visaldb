//! Runs the triggers of a statement, in the order of PostgreSQL:
//!
//! ```text
//! BEFORE statement
//! for each row: BEFORE row, the change
//! foreign keys: checks, and changes of other tables with the triggers of those
//! AFTER row for each row, AFTER statement, and then those of the other tables
//! ```
//!
//! The rows to change are found before the first trigger runs. If a trigger then changes one of
//! them itself, this is an error, as one of the two changes would be lost.

use std::sync::{Arc, Mutex, PoisonError};

use super::Given;
use crate::{
    Error, Raised, Result, Severity,
    btree::WriteTxn,
    relational::{Event, Table, Timing, Value, find_function},
    sql::{
        expression::Expression,
        plpgsql::{About, Body, Rows},
        prepared::Known,
        trigger,
    },
    store::PageStore,
};

/// How many triggers can run inside of each other. Each one needs stack, of which threads
/// usually have 2 MB. All of them need less than 1 MB with optimization, and 6 to 8 MB without,
/// so the server gives its threads more.
pub const MAX_NESTED: usize = 32;

/// Most messages of RAISE that are kept for one statement.
const MAX_MESSAGES: usize = 1_000;

/// What RAISE NOTICE and so on said. A statement can fail after it, so this is not a part of its
/// result.
#[derive(Default)]
pub struct Messages(Mutex<Vec<Raised>>);

impl Messages {
    pub fn add(&self, message: Raised) {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match all.len() {
            0..MAX_MESSAGES => all.push(message),
            MAX_MESSAGES => all.push(Raised {
                severity: Severity::Warning,
                ..Raised::new("01000", "there were more messages, which are left out")
            }),
            _ => {}
        }
    }

    pub fn take(&self) -> Vec<Raised> {
        std::mem::take(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// The triggers of a table that a statement has to run for one kind of change.
pub struct Triggers {
    pub table: Arc<Table>,
    event: Event,
    all: Vec<Ready>,
}

struct Ready {
    /// Its position in the table.
    position: usize,
    timing: Timing,
    for_each_row: bool,
    body: Arc<Body>,
    /// For the old row, followed by the new one.
    condition: Option<Expression>,
}

impl Triggers {
    fn has(&self, timing: Timing, for_each_row: bool) -> bool {
        self.select(timing, for_each_row).next().is_some()
    }

    fn select(&self, timing: Timing, for_each_row: bool) -> impl Iterator<Item = &Ready> {
        let all = self.all.iter();
        all.filter(move |each| each.timing == timing && each.for_each_row == for_each_row)
    }

    /// Returns whether a trigger can replace a row, or leave it out.
    pub fn has_before_row(&self) -> bool {
        self.has(Timing::Before, true)
    }

    pub fn has_after_row(&self) -> bool {
        self.has(Timing::After, true)
    }

    /// Returns whether a trigger can change something after the rows were found.
    pub fn has_before(&self) -> bool {
        self.has(Timing::Before, true) || self.has(Timing::Before, false)
    }
}

/// The triggers of one statement, and of the changes that its foreign keys make.
pub struct Firing<'a> {
    pub known: &'a Known,
    given: Given<'a>,
    /// The AFTER triggers, which run at the end.
    queue: Vec<Queued>,
}

enum Queued {
    Row {
        triggers: Arc<Triggers>,
        /// The positions in `triggers` of those whose condition was true.
        which: Vec<usize>,
        old: Option<Vec<Value>>,
        new: Option<Vec<Value>>,
    },
    Statement(Arc<Triggers>),
}

impl<'a> Firing<'a> {
    pub fn new(known: &'a Known, given: Given<'a>) -> Self {
        Self {
            known,
            given,
            queue: Vec::new(),
        }
    }

    /// Finds the triggers for a change of a table, and runs those that are BEFORE the
    /// statement. `changed` are the columns that an update sets.
    pub async fn begin<S: PageStore>(
        &self,
        txn: &mut WriteTxn<'_, S>,
        table: &Arc<Table>,
        event: Event,
        changed: &[usize],
    ) -> Result<Arc<Triggers>> {
        let mut all = Vec::new();
        for (position, trigger) in table.triggers.iter().enumerate() {
            let columns = &trigger.update_columns;
            if !trigger.runs_for(event)
                || event == Event::Update
                    && !columns.is_empty()
                    && !columns.iter().any(|column| changed.contains(column))
            {
                continue;
            }
            // Always read, so that a change of the function at the same time is a conflict.
            let function = find_function(txn, &trigger.function).await?;
            let condition = trigger
                .condition
                .as_ref()
                .map(|text| trigger::read_condition(self.known, txn.started().into(), table, text));
            all.push(Ready {
                position,
                timing: trigger.timing,
                for_each_row: trigger.for_each_row,
                body: self.known.function(&function.body)?,
                condition: condition.transpose()?,
            });
        }
        let triggers = Arc::new(Triggers {
            table: table.clone(),
            event,
            all,
        });
        self.statement(txn, &triggers, Timing::Before).await?;
        Ok(triggers)
    }

    async fn statement<S: PageStore>(
        &self,
        txn: &mut WriteTxn<'_, S>,
        triggers: &Triggers,
        timing: Timing,
    ) -> Result<()> {
        for ready in triggers.select(timing, false) {
            if is_met(triggers, ready, None, None)? {
                self.fire(txn, triggers, ready, None, None).await?;
            }
        }
        Ok(())
    }

    /// Runs the triggers BEFORE the change of a row, which can change `new`. Returns false if
    /// the row has to stay as it is.
    pub async fn before<S: PageStore>(
        &self,
        txn: &mut WriteTxn<'_, S>,
        triggers: &Triggers,
        old: Option<&[Value]>,
        new: &mut Option<Vec<Value>>,
    ) -> Result<bool> {
        for ready in triggers.select(Timing::Before, true) {
            if !is_met(triggers, ready, old, new.as_deref())? {
                continue;
            }
            let old = old.map(<[Value]>::to_vec);
            let returned = self.fire(txn, triggers, ready, old, new.take()).await?;
            let Some(row) = returned else {
                return Ok(false);
            };
            if triggers.event != Event::Delete {
                *new = Some(row);
            }
        }
        Ok(true)
    }

    /// Remembers a change of a row for the triggers AFTER it.
    pub fn changed(
        &mut self,
        triggers: &Arc<Triggers>,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
    ) -> Result<()> {
        let mut which = Vec::new();
        for (position, ready) in triggers.all.iter().enumerate() {
            let is_after = ready.timing == Timing::After && ready.for_each_row;
            if is_after && is_met(triggers, ready, old, new)? {
                which.push(position);
            }
        }
        if !which.is_empty() {
            self.queue.push(Queued::Row {
                triggers: triggers.clone(),
                which,
                old: old.map(<[Value]>::to_vec),
                new: new.map(<[Value]>::to_vec),
            });
        }
        Ok(())
    }

    /// Must be called after all rows of a table have changed.
    pub fn end(&mut self, triggers: Arc<Triggers>) {
        if triggers.has(Timing::After, false) {
            self.queue.push(Queued::Statement(triggers));
        }
    }

    /// Runs the triggers AFTER the statement and its rows. Must be called when all foreign keys
    /// are fine.
    pub async fn finish<S: PageStore>(mut self, txn: &mut WriteTxn<'_, S>) -> Result<()> {
        for queued in std::mem::take(&mut self.queue) {
            match queued {
                Queued::Statement(triggers) => {
                    self.statement(txn, &triggers, Timing::After).await?;
                }
                Queued::Row {
                    triggers,
                    which,
                    old,
                    new,
                } => {
                    for position in which {
                        let ready = &triggers.all[position];
                        self.fire(txn, &triggers, ready, old.clone(), new.clone())
                            .await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn fire<S: PageStore>(
        &self,
        txn: &mut WriteTxn<'_, S>,
        triggers: &Triggers,
        ready: &Ready,
        old: Option<Vec<Value>>,
        new: Option<Vec<Value>>,
    ) -> Result<Option<Vec<Value>>> {
        let trigger = &triggers.table.triggers[ready.position];
        if self.given.depth >= MAX_NESTED {
            return Err(Error::TooManyTriggers(trigger.name.clone()));
        }
        let about = About {
            trigger,
            table: &triggers.table,
            event: triggers.event,
        };
        let given = Given {
            depth: self.given.depth + 1,
            ..self.given
        };
        ready.body.call(txn, &about, Rows { old, new }, given).await
    }
}

/// Returns whether the condition after WHEN is true.
fn is_met(
    triggers: &Triggers,
    ready: &Ready,
    old: Option<&[Value]>,
    new: Option<&[Value]>,
) -> Result<bool> {
    let Some(condition) = &ready.condition else {
        return Ok(true);
    };
    let width = triggers.table.columns.len();
    let mut both = Vec::with_capacity(2 * width);
    for row in [old, new] {
        match row {
            Some(row) => both.extend_from_slice(row),
            None => both.resize(both.len() + width, Value::Null),
        }
    }
    Ok(condition.is_true(&both)? == Some(true))
}
