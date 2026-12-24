//! Statements about triggers and their functions, as PostgreSQL has them:
//!
//! ```sql
//! CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN ... END $$;
//! CREATE TRIGGER t_touch BEFORE UPDATE OF a ON t FOR EACH ROW
//!   WHEN (NEW.a <> OLD.a) EXECUTE FUNCTION touch();
//! ALTER TABLE t DISABLE TRIGGER t_touch;
//! ```

use sqlparser::tokenizer::{Token, TokenWithSpan};

use super::{
    Expression, QueryResult,
    bind::{Inputs, Parameters, ResultColumn, Scope, ScopeColumns, ScopeTable},
    plpgsql,
    prepared::Known,
    syntax::{Comparison, Drop},
    words::{Words, expected},
};
use crate::{
    Error, Result,
    btree::WriteTxn,
    relational::{self, Events, Function, Table, Timestamp, Timing, Trigger, Type, UnknownFields},
    store::PageStore,
};

#[derive(Clone, Debug, PartialEq)]
pub enum TriggerStatement {
    CreateFunction {
        name: String,
        body: String,
        or_replace: bool,
    },
    DropFunction(Drop),
    /// ALTER FUNCTION ... OWNER TO, which changes nothing, as functions have no owner here.
    OwnFunction(String),
    Create(Box<CreateTrigger>),
    Drop {
        name: String,
        table: String,
        if_exists: bool,
    },
    Rename {
        name: String,
        table: String,
        new: String,
    },
    /// ALTER TABLE ... ENABLE or DISABLE TRIGGER.
    Enable {
        table: String,
        if_exists: bool,
        /// Without it, all of them.
        name: Option<String>,
        is_enabled: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateTrigger {
    pub table: String,
    pub or_replace: bool,
    /// Without the positions of the columns, as only the table knows them.
    pub trigger: Trigger,
    pub update_columns: Vec<String>,
}

const FUNCTION: &str = "the name of a function";
const TRIGGER: &str = "the name of a trigger";
const TABLE: &str = "the name of a table";

/// Returns `None` if it is another statement. `condition` is the text after WHEN.
pub fn parse(
    tokens: &[TokenWithSpan],
    condition: impl FnOnce() -> Option<String>,
) -> Result<Option<TriggerStatement>> {
    let after = |keywords: &[&str]| Words::after(tokens, keywords);
    let created = |kind: &str| match after(&["CREATE", "OR", "REPLACE", kind]) {
        Some(words) => Some((words, true)),
        None => after(&["CREATE", kind]).map(|words| (words, false)),
    };
    let mut words;
    let statement = if let Some((rest, or_replace)) = created("FUNCTION") {
        words = rest;
        create_function(&mut words, or_replace)?
    } else if let Some((rest, or_replace)) = created("TRIGGER") {
        words = rest;
        create_trigger(&mut words, or_replace, condition)?
    } else if created("CONSTRAINT").is_some() {
        return unsupported("CREATE CONSTRAINT TRIGGER");
    } else if let Some(rest) = after(&["DROP", "FUNCTION"]) {
        words = rest;
        let if_exists = if_exists(&mut words)?;
        let mut names = Vec::new();
        loop {
            names.push(words.table_name(FUNCTION)?);
            if words.take_token(&Token::LParen) {
                no_arguments(&mut words)?;
            }
            if !words.take_token(&Token::Comma) {
                break;
            }
        }
        TriggerStatement::DropFunction(Drop {
            names,
            if_exists,
            cascade: cascade(&mut words),
        })
    } else if let Some(rest) = after(&["ALTER", "FUNCTION"]) {
        words = rest;
        let name = words.table_name(FUNCTION)?;
        if words.take_token(&Token::LParen) {
            no_arguments(&mut words)?;
        }
        if !words.take_all(&["OWNER", "TO"]) {
            return unsupported("ALTER FUNCTION, except OWNER TO");
        }
        words.name("a user")?;
        TriggerStatement::OwnFunction(name)
    } else if let Some(rest) = after(&["DROP", "TRIGGER"]) {
        words = rest;
        let if_exists = if_exists(&mut words)?;
        let name = words.name(TRIGGER)?;
        words.expect("ON")?;
        let table = words.table_name(TABLE)?;
        // Nothing can need a trigger.
        cascade(&mut words);
        TriggerStatement::Drop {
            name,
            table,
            if_exists,
        }
    } else if let Some(rest) = after(&["ALTER", "TRIGGER"]) {
        words = rest;
        let name = words.name(TRIGGER)?;
        words.expect("ON")?;
        let table = words.table_name(TABLE)?;
        words.expect("RENAME")?;
        words.expect("TO")?;
        TriggerStatement::Rename {
            name,
            table,
            new: words.name(TRIGGER)?,
        }
    } else if let Some(rest) = after(&["ALTER", "TABLE"]) {
        words = rest;
        match enable(&mut words)? {
            Some(statement) => statement,
            None => return Ok(None),
        }
    } else {
        return Ok(None);
    };
    words.end()?;
    Ok(Some(statement))
}

fn unsupported<T>(what: &str) -> Result<T> {
    Err(Error::Unsupported(what.into()))
}

fn if_exists(words: &mut Words<'_>) -> Result<bool> {
    let if_exists = words.take("IF");
    if if_exists {
        words.expect("EXISTS")?;
    }
    Ok(if_exists)
}

fn cascade(words: &mut Words<'_>) -> bool {
    let cascade = words.take("CASCADE");
    if !cascade {
        words.take("RESTRICT"); // The default.
    }
    cascade
}

fn no_arguments(words: &mut Words<'_>) -> Result<()> {
    match words.take_token(&Token::RParen) {
        true => Ok(()),
        false => unsupported("functions with arguments"),
    }
}

fn create_function(words: &mut Words<'_>, or_replace: bool) -> Result<TriggerStatement> {
    let name = words.table_name(FUNCTION)?;
    words.expect_token(&Token::LParen)?;
    no_arguments(words)?;
    words.expect("RETURNS")?;
    if !matches!(&words.path("a type")?[..], [.., last] if last == "trigger") {
        return unsupported("functions that do not return trigger");
    }
    let (mut body, mut language) = (None, None);
    loop {
        if words.take("AS") {
            let text = match words.next() {
                Some(Token::DollarQuotedString(text)) => &text.value,
                Some(Token::SingleQuotedString(text)) => text,
                other => return Err(expected("the body of the function", other)),
            };
            if body.replace(text.clone()).is_some() {
                return Err(Error::Syntax("a function can have only one body".into()));
            }
        } else if words.take("LANGUAGE") {
            let name = match words.text_or_none() {
                Some(name) => name.to_ascii_lowercase(),
                None => words.name("a language")?,
            };
            if name != "plpgsql" {
                return unsupported(&format!("functions in the language {name}"));
            }
            if language.replace(name).is_some() {
                return Err(Error::Syntax("a function has only one language".into()));
            }
        } else if words.take("SECURITY") {
            // The same, as there is only one role.
            if !words.take("DEFINER") {
                words.expect("INVOKER")?;
            }
        } else if !words.take("VOLATILE") {
            break; // That is what a function is without another word.
        }
    }
    if !words.is_at_end() {
        return unsupported("a part of this CREATE FUNCTION");
    }
    let Some(body) = body else {
        return Err(Error::Syntax("the function has no body".into()));
    };
    if language.is_none() {
        return Err(Error::Syntax("the function has no LANGUAGE".into()));
    }
    Ok(TriggerStatement::CreateFunction {
        name,
        body,
        or_replace,
    })
}

fn create_trigger(
    words: &mut Words<'_>,
    or_replace: bool,
    condition: impl FnOnce() -> Option<String>,
) -> Result<TriggerStatement> {
    let name = words.name(TRIGGER)?;
    let timing = if words.take("BEFORE") {
        Timing::Before
    } else if words.take("INSTEAD") {
        return unsupported("INSTEAD OF triggers");
    } else {
        words.expect("AFTER")?;
        Timing::After
    };
    let mut events = Events::default();
    let mut update_columns = Vec::new();
    loop {
        let event = if words.take("INSERT") {
            &mut events.insert
        } else if words.take("DELETE") {
            &mut events.delete
        } else if words.take("TRUNCATE") {
            return unsupported("TRUNCATE triggers");
        } else {
            words.expect("UPDATE")?;
            &mut events.update
        };
        if std::mem::replace(event, true) {
            return Err(Error::Syntax("a trigger has the same event twice".into()));
        }
        if events.update && words.take("OF") {
            update_columns.push(words.name("a column")?);
            while words.take_token(&Token::Comma) {
                update_columns.push(words.name("a column")?);
            }
        }
        if !words.take("OR") {
            break;
        }
    }
    words.expect("ON")?;
    let table = words.table_name(TABLE)?;
    if words.take("REFERENCING") {
        return unsupported("REFERENCING in triggers");
    }
    let mut for_each_row = false;
    if words.take("FOR") {
        words.take("EACH");
        for_each_row = words.take("ROW");
        if !for_each_row {
            words.expect("STATEMENT")?;
        }
    }
    let mut when = None;
    if words.take("WHEN") {
        words.expect_token(&Token::LParen)?;
        let mut depth = 1;
        while depth > 0 {
            match words.next() {
                Some(Token::LParen) => depth += 1,
                Some(Token::RParen) => depth -= 1,
                Some(_) => {}
                None => return Err(expected(")", None)),
            }
        }
        when = Some(condition().ok_or_else(|| expected("a condition", None))?);
    }
    words.expect("EXECUTE")?;
    if !words.take("PROCEDURE") {
        words.expect("FUNCTION")?;
    }
    let function = words.table_name(FUNCTION)?;
    Ok(TriggerStatement::Create(Box::new(CreateTrigger {
        table,
        or_replace,
        trigger: Trigger {
            name,
            function,
            timing,
            for_each_row,
            events,
            update_columns: Vec::new(),
            condition: when,
            arguments: arguments(words)?,
            is_disabled: false,
            unknown: UnknownFields::default(),
        },
        update_columns,
    })))
}

/// Reads what a trigger gives its function. These are constants, and all become texts, also
/// names and numbers.
fn arguments(words: &mut Words<'_>) -> Result<Vec<String>> {
    words.expect_token(&Token::LParen)?;
    let mut arguments = Vec::new();
    if words.take_token(&Token::RParen) {
        return Ok(arguments);
    }
    loop {
        arguments.push(if let Some(text) = words.text_or_none() {
            text.to_owned()
        } else if let Some(number) = words.number_or_none() {
            // PostgreSQL reads integers, so zeros in front are gone.
            number
                .parse::<i32>()
                .map_or(number.to_owned(), |n| n.to_string())
        } else {
            words.name("a constant")?
        });
        if !words.take_token(&Token::Comma) {
            words.expect_token(&Token::RParen)?;
            return Ok(arguments);
        }
    }
}

/// Reads ALTER TABLE after its first words. Returns `None` if it changes something else.
fn enable(words: &mut Words<'_>) -> Result<Option<TriggerStatement>> {
    // Mistakes are found by the parser for all other changes.
    let Ok(if_exists) = if_exists(words) else {
        return Ok(None);
    };
    words.take("ONLY");
    let Ok(table) = words.table_name(TABLE) else {
        return Ok(None);
    };
    let is_enabled = words.take("ENABLE");
    if !is_enabled && !words.take("DISABLE") {
        return Ok(None);
    }
    if !words.take("TRIGGER") {
        return unsupported("ENABLE and DISABLE for anything else than TRIGGER");
    }
    if words.take("ALL") {
        // In PostgreSQL, this would also stop the checks of foreign keys.
        return unsupported("ENABLE and DISABLE TRIGGER ALL, but USER is for all triggers");
    }
    let name = match words.take("USER") {
        true => None,
        false => Some(words.name(TRIGGER)?),
    };
    Ok(Some(TriggerStatement::Enable {
        table,
        if_exists,
        name,
        is_enabled,
    }))
}

impl TriggerStatement {
    pub fn command(&self) -> &'static str {
        match self {
            Self::CreateFunction { .. } => "CREATE FUNCTION",
            Self::DropFunction(_) => "DROP FUNCTION",
            Self::OwnFunction(_) => "ALTER FUNCTION",
            Self::Create(_) => "CREATE TRIGGER",
            Self::Drop { .. } => "DROP TRIGGER",
            Self::Rename { .. } => "ALTER TRIGGER",
            Self::Enable { .. } => "ALTER TABLE",
        }
    }
}

pub async fn run<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    statement: &TriggerStatement,
) -> Result<QueryResult> {
    match statement {
        TriggerStatement::CreateFunction {
            name,
            body,
            or_replace,
        } => {
            // Fails if something in it could not run.
            plpgsql::parse(body)?;
            let function = Function {
                name: name.clone(),
                body: body.clone(),
                unknown: UnknownFields::default(),
            };
            relational::create_function(txn, &function, *or_replace).await?;
        }
        TriggerStatement::DropFunction(drop) => {
            for name in &drop.names {
                match relational::drop_function(txn, name, drop.cascade).await {
                    Err(Error::FunctionNotFound(_)) if drop.if_exists => {}
                    dropped => dropped?,
                }
            }
        }
        TriggerStatement::OwnFunction(name) => {
            relational::find_function(txn, name).await?;
        }
        TriggerStatement::Create(create) => {
            if relational::find_view(txn, &create.table).await?.is_some() {
                return unsupported("triggers of views");
            }
            let table = relational::find_table(txn, &create.table).await?;
            let mut trigger = create.trigger.clone();
            trigger.update_columns = table.positions(&create.update_columns)?;
            check_condition(&table, &trigger)?;
            relational::create_trigger(txn, &table.name, trigger, create.or_replace).await?;
        }
        TriggerStatement::Drop {
            name,
            table,
            if_exists,
        } => match relational::drop_trigger(txn, table, name).await {
            Err(Error::TriggerNotFound { .. } | Error::TableNotFound(_)) if *if_exists => {}
            dropped => {
                dropped?;
            }
        },
        TriggerStatement::Rename { name, table, new } => {
            relational::rename_trigger(txn, table, name, new).await?;
        }
        TriggerStatement::Enable {
            table,
            if_exists,
            name,
            is_enabled,
        } => match relational::enable_trigger(txn, table, name.as_deref(), *is_enabled).await {
            Err(Error::TableNotFound(_)) if *if_exists => {}
            enabled => {
                enabled?;
            }
        },
    }
    Ok(QueryResult::default())
}

/// Fails if the condition of a new trigger is not valid, or uses a row that is not there.
fn check_condition(table: &Table, trigger: &Trigger) -> Result<()> {
    let Some(text) = &trigger.condition else {
        return Ok(());
    };
    let known = Known::default();
    let condition = read_condition(&known, Timestamp::default(), table, text)?;
    let mut used = vec![false; 2 * table.columns.len()];
    condition.find_columns(&mut used);
    let (old, new) = used.split_at(table.columns.len());
    let invalid = |reason: &str| {
        let name = &trigger.name;
        let reason = format!("the condition of trigger {name:?} cannot use {reason}");
        Err(Error::InvalidTable(reason))
    };
    if !trigger.for_each_row && used.contains(&true) {
        return invalid("columns, as it is not FOR EACH ROW");
    }
    if trigger.events.insert && old.contains(&true) {
        return invalid("OLD, as an INSERT has none");
    }
    if trigger.events.delete && new.contains(&true) {
        return invalid("NEW, as a DELETE has none");
    }
    Ok(())
}

/// Reads the condition of a trigger. It is for a row with the columns of the old row, and then
/// those of the new one.
pub fn read_condition(
    known: &Known,
    now: Timestamp,
    table: &Table,
    text: &str,
) -> Result<Expression> {
    let width = table.columns.len();
    let condition = bind_condition(known, now, table, text)?;
    Ok(condition.replace_leaves(&mut |leaf| match leaf {
        Expression::Column(column) if column >= 2 * width => {
            let (one, other) = PAIRS[column - 2 * width];
            let start = |row| if row == "old" { 0 } else { width };
            let columns = (0..table.visible_columns().len()).map(|column| {
                let column_of = |row| Box::new(Expression::Column(start(row) + column));
                Expression::Compare(Comparison::Distinct, column_of(one), column_of(other))
            });
            Expression::Or(columns.collect())
        }
        leaf => leaf,
    }))
}

/// The rows that a condition can compare as a whole.
const PAIRS: [(&str, &str); 4] = [
    ("old", "new"),
    ("new", "old"),
    ("old", "old"),
    ("new", "new"),
];

/// Like `read_condition`, but after the columns of both rows are those that say whether the
/// rows of `PAIRS` are distinct.
fn bind_condition(known: &Known, now: Timestamp, table: &Table, text: &str) -> Result<Expression> {
    let width = table.columns.len();
    let row = |name, start| ScopeTable {
        name,
        start,
        width,
        columns: ScopeColumns::Table(table),
        merged: &[],
    };
    let pairs = PAIRS.map(|(one, other)| ResultColumn {
        name: plpgsql::distinct_name(one, other),
        value_type: Some(Type::Boolean),
    });
    let pairs = ScopeTable {
        name: "",
        start: 2 * width,
        width: PAIRS.len(),
        columns: ScopeColumns::Rows(&pairs),
        merged: &[],
    };
    let tables = [row("old", 0), row("new", width), pairs];
    let scope = Scope {
        tables: &tables,
        parameters: Parameters::Values(Inputs {
            now,
            ..Inputs::default()
        }),
        aggregates: None,
        is_exact: false,
        applied: None,
    };
    scope.condition(&*known.condition(&plpgsql::read_rows(text)?)?)
}

/// Returns whether a trigger names this column, in UPDATE OF or in its condition.
pub(crate) fn trigger_uses(table: &Table, trigger: &Trigger, column: usize) -> Result<bool> {
    if trigger.update_columns.contains(&column) {
        return Ok(true);
    }
    let Some(text) = &trigger.condition else {
        return Ok(false);
    };
    // A comparison of whole rows is fine without the column.
    let condition = bind_condition(&Known::default(), Timestamp::default(), table, text)?;
    let mut used = vec![false; 2 * table.columns.len() + PAIRS.len()];
    condition.find_columns(&mut used);
    Ok(used[column] || used[table.columns.len() + column])
}
