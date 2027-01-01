//! Statements about sequences, as `pg_dump` writes them:
//!
//! ```sql
//! CREATE SEQUENCE users_id_seq START WITH 1 INCREMENT BY 1;
//! ALTER SEQUENCE users_id_seq OWNED BY users.id;
//! ALTER TABLE users ALTER COLUMN id SET DEFAULT nextval('users_id_seq'::regclass);
//! ALTER TABLE posts ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (START WITH 1);
//! SELECT setval('users_id_seq', 41, true);
//! ```
//!
//! A sequence is only a name here for the numbers that a column gets, see
//! [`Numbering`]. So it cannot be used for anything else, and always counts by one.

use super::token::{Place, Symbol};

use super::{
    QueryResult,
    syntax::Drop,
    words::{Words, name_in, without_schema},
};
use crate::{
    Error, Result,
    btree::WriteTxn,
    relational::{self, NewNumbers, Numbering, Type, Value},
    store::PageStore,
};

#[derive(Clone, Debug, PartialEq)]
pub enum SequenceStatement {
    Create {
        name: String,
        if_not_exists: bool,
        /// The first number.
        start: i64,
        /// The table and column.
        owner: Option<(String, String)>,
    },
    /// ALTER SEQUENCE, which can only say to which table and column it belongs.
    Alter {
        name: String,
        if_exists: bool,
        owner: Option<(String, String)>,
    },
    Drop(Drop),
    /// ALTER TABLE, for a column that gets numbers from now on.
    Number {
        table: String,
        if_exists: bool,
        column: String,
        numbering: Numbering,
        /// Without `is_new`, it exists already.
        sequence: Option<String>,
        is_new: bool,
        start: i64,
        /// What GENERATED AS IDENTITY says, checked against the type of the column.
        options: Option<Options>,
    },
    /// The next number is the one after `last`.
    Set {
        name: String,
        last: i64,
        /// What setval returns.
        value: i64,
    },
}

const SEQUENCE: &str = "the name of a sequence";

/// Returns `None` if it is another statement.
pub fn parse(sql: &str, tokens: &[Place<'_>]) -> Result<Option<SequenceStatement>> {
    let after = |keywords: &[&str]| Words::after(sql, tokens, keywords);
    let mut words;
    let statement = if let Some(rest) = after(&["CREATE", "SEQUENCE"]) {
        words = rest;
        let if_not_exists = words.take("IF");
        if if_not_exists {
            words.expect("NOT")?;
            words.expect("EXISTS")?;
        }
        let name = words.table_name(SEQUENCE)?;
        let options = options(&mut words)?;
        if options.name.is_some() {
            return Err(Error::Syntax("a sequence can have only one name".into()));
        }
        options.check_max(Type::Integer)?;
        SequenceStatement::Create {
            name,
            if_not_exists,
            start: options.start,
            owner: options.owner,
        }
    } else if let Some(rest) = after(&["ALTER", "SEQUENCE"]) {
        words = rest;
        let if_exists = if_exists(&mut words)?;
        let name = words.table_name(SEQUENCE)?;
        words.expect("OWNED").or_else(|_| words.expect("OWNER"))?;
        let owner = match words.take("TO") {
            true => {
                words.name("a user")?;
                None
            }
            false => {
                words.expect("BY")?;
                owner(&mut words)?
            }
        };
        SequenceStatement::Alter {
            name,
            if_exists,
            owner,
        }
    } else if let Some(rest) = after(&["DROP", "SEQUENCE"]) {
        words = rest;
        let if_exists = if_exists(&mut words)?;
        let mut names = vec![words.table_name(SEQUENCE)?];
        while words.take_symbol(Symbol::Comma) {
            names.push(words.table_name(SEQUENCE)?);
        }
        words.take("RESTRICT");
        SequenceStatement::Drop(Drop {
            names,
            if_exists,
            cascade: false,
        })
    } else if let Some(rest) = after(&["ALTER", "TABLE"]) {
        words = rest;
        match number(&mut words)? {
            Some(statement) => statement,
            None => return Ok(None),
        }
    } else if let Some(rest) = after(&["SELECT"]) {
        words = rest;
        if !is_call(&mut words, "setval") {
            return Ok(None);
        }
        let name = name_in(words.text()?, SEQUENCE)?;
        cast_to_regclass(&mut words)?;
        words.expect_symbol(Symbol::Comma)?;
        let value = words.integer()?;
        if value < 1 {
            return Err(Error::Unsupported("a sequence with numbers below 1".into()));
        }
        let mut is_used = true;
        if words.take_symbol(Symbol::Comma) && !words.take("true") {
            words.expect("false")?;
            is_used = false;
        }
        words.expect_symbol(Symbol::RParen)?;
        SequenceStatement::Set {
            name,
            last: value - i64::from(!is_used),
            value,
        }
    } else {
        return Ok(None);
    };
    words.end()?;
    Ok(Some(statement))
}

/// Reads ALTER TABLE after its first words. Returns `None` if it changes something else.
fn number(words: &mut Words<'_>) -> Result<Option<SequenceStatement>> {
    // Mistakes are found by the parser for all other changes.
    let Ok(if_exists) = if_exists(words) else {
        return Ok(None);
    };
    words.take("ONLY");
    let Ok(table) = words.table_name("a table") else {
        return Ok(None);
    };
    if !words.take("ALTER") {
        return Ok(None);
    }
    words.take("COLUMN");
    let Ok(column) = words.name("a column") else {
        return Ok(None);
    };
    if words.take_all(&["SET", "DEFAULT"]) {
        if !is_call(words, "nextval") {
            return Ok(None);
        }
        let sequence = name_in(words.text()?, SEQUENCE)?;
        cast_to_regclass(words)?;
        words.expect_symbol(Symbol::RParen)?;
        return Ok(Some(SequenceStatement::Number {
            table,
            if_exists,
            column,
            numbering: Numbering::Serial,
            sequence: Some(sequence),
            is_new: false,
            start: 1,
            options: None,
        }));
    }
    if !words.take_all(&["ADD", "GENERATED"]) {
        return Ok(None);
    }
    let numbering = match words.take("ALWAYS") {
        true => Numbering::Always,
        false => {
            words.expect("BY")?;
            words.expect("DEFAULT")?;
            Numbering::IfMissing
        }
    };
    words.expect("AS")?;
    words.expect("IDENTITY")?;
    let mut found = Options::default();
    if words.take_symbol(Symbol::LParen) {
        found = options(words)?;
        words.expect_symbol(Symbol::RParen)?;
    }
    if found.owner.is_some() {
        return Err(Error::Syntax("OWNED BY for an identity column".into()));
    }
    Ok(Some(SequenceStatement::Number {
        table,
        if_exists,
        column,
        numbering,
        sequence: found.name.clone(),
        is_new: true,
        start: found.start,
        options: Some(found),
    }))
}

/// What a sequence, or the numbers of an identity column, are said to be.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    pub name: Option<String>,
    pub start: i64,
    pub owner: Option<(String, String)>,
    /// MAXVALUE. Only the largest value of the column's type is possible, which is what a
    /// sequence has without it.
    pub max: Option<i64>,
    /// AS: the type of the numbers.
    pub of_type: Option<Type>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            name: None,
            start: 1,
            owner: None,
            max: None,
            of_type: None,
        }
    }
}

impl Options {
    /// Fails if MAXVALUE is not the largest value of this type, which is the column's or, for
    /// a sequence without a column, BIGINT.
    pub fn check_max(&self, column_type: Type) -> Result<()> {
        let column_type = self.of_type.unwrap_or(column_type);
        let largest = match column_type {
            Type::Int16 => i16::MAX.into(),
            Type::Int32 => i32::MAX.into(),
            _ => i64::MAX,
        };
        match self.max {
            Some(max) if max != largest => Err(Error::Unsupported(
                "a sequence with MAXVALUE below that of its type".into(),
            )),
            _ => Ok(()),
        }
    }
}

/// Reads the options in the parentheses after `AS IDENTITY`, without the parentheses.
pub fn identity_options(sql: &str, tokens: &[Place<'_>]) -> Result<Options> {
    let mut words = Words::new(sql, tokens);
    let found = options(&mut words)?;
    words.end()?;
    if found.owner.is_some() {
        return Err(Error::Syntax("OWNED BY for an identity column".into()));
    }
    Ok(found)
}

fn options(words: &mut Words<'_>) -> Result<Options> {
    let mut options = Options::default();
    let unsupported = |reason: &str| Err(Error::Unsupported(reason.into()));
    loop {
        if words.take("SEQUENCE") {
            words.expect("NAME")?;
            options.name = Some(words.table_name(SEQUENCE)?);
        } else if words.take("AS") {
            let name = words.name("a type")?;
            options.of_type = Some(match name.as_str() {
                "smallint" | "int2" => Type::Int16,
                "integer" | "int" | "int4" => Type::Int32,
                "bigint" | "int8" => Type::Integer,
                _ => return unsupported("a sequence of another type than integers"),
            });
        } else if words.take("START") {
            words.take("WITH");
            options.start = words.integer()?;
            if options.start < 1 {
                return unsupported("a sequence with numbers below 1");
            }
        } else if words.take("INCREMENT") {
            words.take("BY");
            if words.integer()? != 1 {
                return unsupported("a sequence that does not count by one");
            }
        } else if words.take("CACHE") {
            words.integer()?; // Only about speed.
        } else if words.take("MINVALUE") {
            if words.integer()? != 1 {
                return unsupported("a sequence with another MINVALUE than 1");
            }
        } else if words.take("NO") {
            let is_known = ["MINVALUE", "MAXVALUE", "CYCLE"]
                .iter()
                .any(|keyword| words.take(keyword));
            if !is_known {
                return Err(words.expected("MINVALUE, MAXVALUE or CYCLE"));
            }
        } else if words.take("MAXVALUE") {
            options.max = Some(words.integer()?);
        } else if words.take("CYCLE") {
            return unsupported("a sequence with CYCLE");
        } else if words.take("OWNED") {
            words.expect("BY")?;
            options.owner = owner(words)?;
        } else {
            // The caller checks that this is the end.
            return Ok(options);
        }
    }
}

/// Reads what comes after OWNED BY.
fn owner(words: &mut Words<'_>) -> Result<Option<(String, String)>> {
    if words.take("NONE") {
        return Ok(None);
    }
    let mut path = without_schema(words.path("a column with its table")?, 2)?;
    let column = path.pop().expect("has two parts");
    Ok(path.pop().map(|table| (table, column)))
}

fn if_exists(words: &mut Words<'_>) -> Result<bool> {
    let has = words.take("IF");
    if has {
        words.expect("EXISTS")?;
    }
    Ok(has)
}

/// Returns whether this function is called next, and then goes on inside of its parentheses.
fn is_call(words: &mut Words<'_>, function: &str) -> bool {
    if words.take("pg_catalog") && !words.take_symbol(Symbol::Period) {
        return false;
    }
    words.take(function) && words.take_symbol(Symbol::LParen)
}

fn cast_to_regclass(words: &mut Words<'_>) -> Result<()> {
    if words.take_symbol(Symbol::DoubleColon) {
        words.expect("regclass")?;
    }
    Ok(())
}

impl SequenceStatement {
    pub fn command(&self) -> &'static str {
        match self {
            Self::Create { .. } => "CREATE SEQUENCE",
            Self::Alter { .. } => "ALTER SEQUENCE",
            Self::Drop(_) => "DROP SEQUENCE",
            Self::Number { .. } => "ALTER TABLE",
            Self::Set { .. } => "SELECT",
        }
    }

    /// Returns the name and type of the only column of the result, if it has one.
    pub fn output(&self) -> Option<(&'static str, Type)> {
        matches!(self, Self::Set { .. }).then_some(("setval", Type::Integer))
    }
}

pub async fn run<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    statement: &SequenceStatement,
) -> Result<QueryResult> {
    let mut result = QueryResult::default();
    match statement {
        SequenceStatement::Create {
            name,
            if_not_exists,
            start,
            owner,
        } => match relational::create_sequence(txn, name, *start).await {
            Err(Error::SequenceExists(_)) if *if_not_exists => {}
            created => {
                created?;
                set_owner(txn, name, owner).await?;
            }
        },
        SequenceStatement::Alter {
            name,
            if_exists,
            owner,
        } => match relational::find_sequence(txn, name).await {
            Err(Error::SequenceNotFound(_)) if *if_exists => {}
            found => {
                found?;
                set_owner(txn, name, owner).await?;
            }
        },
        SequenceStatement::Drop(drop) => {
            for name in &drop.names {
                match relational::drop_sequence(txn, name).await {
                    Err(Error::SequenceNotFound(_)) if drop.if_exists => {}
                    dropped => dropped?,
                }
            }
        }
        SequenceStatement::Number {
            table,
            if_exists,
            column,
            numbering,
            sequence,
            is_new,
            start,
            options,
        } => {
            let found = match relational::find_table(txn, table).await {
                Err(Error::TableNotFound(_)) if *if_exists => return Ok(result),
                found => found?,
            };
            let mut columns = found.visible_columns().iter();
            if let (Some(options), Some(numbered)) =
                (options, columns.find(|each| each.is_called(column)))
            {
                options.check_max(numbered.column_type)?;
            }
            if let (Some(name), true) = (sequence, is_new) {
                relational::create_sequence(txn, name, *start).await?;
            }
            let numbers = NewNumbers {
                numbering: *numbering,
                sequence: sequence.as_deref(),
                start: *start,
            };
            relational::number_column(txn, table, column, numbers).await?;
        }
        SequenceStatement::Set { name, last, value } => {
            relational::set_sequence(txn, name, *last).await?;
            result.rows.push(vec![Value::Integer(*value)]);
        }
    }
    if let Some((name, value_type)) = statement.output() {
        result.columns.push(name.into());
        result.types.push(Some(value_type));
    }
    Ok(result)
}

async fn set_owner<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    name: &str,
    owner: &Option<(String, String)>,
) -> Result<()> {
    match owner {
        Some((table, column)) => relational::own_sequence(txn, name, table, column).await,
        None => Ok(()),
    }
}

/// Returns whether this is COMMENT ON, which is read and then forgotten, as it has no
/// influence on anything.
/// Returns whether this is CREATE SCHEMA IF NOT EXISTS public, which changes nothing, as
/// everything is in that schema. Tools that create their tables write it first.
pub fn is_public_schema(sql: &str, tokens: &[Place<'_>]) -> Result<bool> {
    let Some(mut words) = Words::after(sql, tokens, &["CREATE", "SCHEMA"]) else {
        return Ok(false);
    };
    let if_not_exists = words.take_all(&["IF", "NOT", "EXISTS"]);
    let name = words.name("schema")?;
    if !(if_not_exists && name.eq_ignore_ascii_case("public")) {
        return Err(Error::Unsupported("CREATE SCHEMA".into()));
    }
    words.end()?;
    Ok(true)
}

pub fn is_comment(sql: &str, tokens: &[Place<'_>]) -> Result<bool> {
    let Some(mut words) = Words::after(sql, tokens, &["COMMENT", "ON"]) else {
        return Ok(false);
    };
    while !words.take("IS") {
        if words.next().is_none() {
            return Err(words.expected("IS"));
        }
    }
    if !words.take("NULL") {
        words.text()?;
    }
    words.end()?;
    Ok(true)
}
