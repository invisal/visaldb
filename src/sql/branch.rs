//! Statements about branches. They are not standard SQL, so we read them ourselves:
//!
//! ```sql
//! SHOW BRANCHES;
//! USE BRANCH fix;
//! CREATE BRANCH fix FROM main AT '2026-12-20 14:03';
//! RESTORE main TO '2026-12-20 14:03' KEEPING main_before;
//! DROP BRANCH fix;
//! ```
//!
//! They change which branches there are, and not what is in one, so they cannot be part of a
//! transaction.

use std::iter::Peekable;

use sqlparser::tokenizer::{Token, TokenWithSpan};

use super::{Description, QueryResult};
use crate::{
    Database, Error, Result,
    relational::{Timestamp, Type, Value},
    store::{PageStore, Restore, RestoreTo},
};

#[derive(Clone, Debug, PartialEq)]
pub enum BranchStatement {
    Create {
        name: String,
        /// Without one, it is the branch of the connection.
        from: Option<String>,
        at: Option<Timestamp>,
    },
    Drop(String),
    Restore {
        branch: String,
        to: Timestamp,
        keeping: Option<String>,
    },
    Show,
    Use(String),
}

/// Returns `None` if it is another statement.
pub fn parse(tokens: &[TokenWithSpan]) -> Result<Option<BranchStatement>> {
    let tokens = tokens.iter().map(|token| &token.token);
    let is_word = |token: &&Token| !matches!(token, Token::Whitespace(_) | Token::EOF);
    let tokens = tokens.filter(is_word);
    let starts_with = |keywords: &[&str]| {
        let mut start = Words(tokens.clone().peekable());
        keywords.iter().all(|keyword| start.take(keyword))
    };
    let after = |count| Words(tokens.clone().skip(count).peekable());
    let mut words;
    let statement = if starts_with(&["CREATE", "BRANCH"]) {
        words = after(2);
        BranchStatement::Create {
            name: words.name()?,
            from: words.take("FROM").then(|| words.name()).transpose()?,
            at: words.take("AT").then(|| words.time()).transpose()?,
        }
    } else if starts_with(&["DROP", "BRANCH"]) {
        words = after(2);
        BranchStatement::Drop(words.name()?)
    } else if starts_with(&["RESTORE"]) {
        words = after(1);
        let branch = words.name()?;
        words.expect("TO")?;
        BranchStatement::Restore {
            branch,
            to: words.time()?,
            keeping: words.take("KEEPING").then(|| words.name()).transpose()?,
        }
    } else if starts_with(&["SHOW", "BRANCHES"]) {
        words = after(2);
        BranchStatement::Show
    } else if starts_with(&["USE", "BRANCH"]) {
        words = after(2);
        BranchStatement::Use(words.name()?)
    } else {
        return Ok(None);
    };
    while words
        .0
        .next_if(|token| **token == Token::SemiColon)
        .is_some()
    {}
    match words.0.next() {
        None => Ok(Some(statement)),
        Some(token) => Err(expected("the end of the statement", Some(token))),
    }
}

struct Words<'a, I: Iterator<Item = &'a Token>>(Peekable<I>);

impl<'a, I: Iterator<Item = &'a Token>> Words<'a, I> {
    /// Returns whether the next one is this keyword, and then goes on.
    fn take(&mut self, keyword: &str) -> bool {
        let is_keyword = |token: &&Token| {
            matches!(token, Token::Word(word)
                if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(keyword))
        };
        self.0.next_if(is_keyword).is_some()
    }

    fn expect(&mut self, keyword: &str) -> Result<()> {
        match self.take(keyword) {
            true => Ok(()),
            false => Err(expected(keyword, self.0.peek().copied())),
        }
    }

    /// Without quotes, a name is in lower case, as in PostgreSQL.
    fn name(&mut self) -> Result<String> {
        match self.0.next() {
            Some(Token::Word(word)) if !word.value.is_empty() => Ok(match word.quote_style {
                Some(_) => word.value.clone(),
                None => word.value.to_ascii_lowercase(),
            }),
            other => Err(expected("the name of a branch", other)),
        }
    }

    fn time(&mut self) -> Result<Timestamp> {
        let example = "a time in UTC such as '2026-12-20 14:03'";
        match self.0.next() {
            Some(Token::SingleQuotedString(text)) => Timestamp::parse_with_zone(text)
                .ok_or_else(|| Error::Syntax(format!("expected {example}, not '{text}'"))),
            other => Err(expected(example, other)),
        }
    }
}

fn expected(what: &str, found: Option<&Token>) -> Error {
    let found = found.map_or("the end".to_owned(), Token::to_string);
    Error::Syntax(format!("expected {what}, not {found}"))
}

impl BranchStatement {
    pub fn command(&self) -> &'static str {
        match self {
            Self::Create { .. } => "CREATE BRANCH",
            Self::Drop(_) => "DROP BRANCH",
            Self::Restore { .. } => "RESTORE",
            Self::Show => "SHOW BRANCHES",
            Self::Use(_) => "USE BRANCH",
        }
    }

    pub fn describe(&self) -> Description {
        let columns: &[_] = match self {
            Self::Create { at: Some(_), .. } | Self::Restore { .. } => {
                &[("last_change", Type::Timestamp)]
            }
            Self::Show => &[("branch", Type::Text), ("current", Type::Boolean)],
            Self::Create { at: None, .. } | Self::Drop(_) | Self::Use(_) => &[],
        };
        Description {
            parameters: Vec::new(),
            columns: columns.iter().map(|(name, _)| (*name).into()).collect(),
            types: columns.iter().map(|(_, each)| Some(*each)).collect(),
        }
    }
}

/// Runs a statement on a connection to `current`.
pub async fn run<S: PageStore>(
    database: &Database<S>,
    current: &str,
    statement: &BranchStatement,
) -> Result<QueryResult> {
    let store = database.store();
    let mut rows = Vec::new();
    match statement {
        BranchStatement::Create { name, from, at } => {
            let from = from.as_deref().unwrap_or(current);
            match at {
                None => drop(store.create_branch(name, from).await?),
                Some(at) => {
                    let to = RestoreTo::New(name);
                    rows.push(vec![go_back(database, from, *at, to).await?]);
                }
            }
        }
        BranchStatement::Drop(name) => store.delete_branch(name).await?,
        BranchStatement::Restore {
            branch,
            to,
            keeping,
        } => {
            let keeping = keeping.as_deref();
            let same = RestoreTo::Same { keeping };
            rows.push(vec![go_back(database, branch, *to, same).await?]);
        }
        BranchStatement::Show => {
            let branches = store.branches().await?.into_iter();
            rows.extend(branches.map(|name| {
                let is_current = Value::Boolean(name == current);
                vec![Value::Text(name), is_current]
            }));
        }
        BranchStatement::Use(_) => {
            let reason = "USE BRANCH without a connection";
            return Err(Error::Unsupported(reason.to_owned()));
        }
    }
    let Description { columns, types, .. } = statement.describe();
    Ok(QueryResult {
        columns,
        types,
        rows,
        changes: 0,
    })
}

async fn go_back<S: PageStore>(
    database: &Database<S>,
    from: &str,
    at: Timestamp,
    to: RestoreTo<'_>,
) -> Result<Value> {
    // A segment of the same millisecond is not after it.
    let time = u64::try_from(at.micros().div_euclid(1000)).unwrap_or(0);
    let last_change = database.restore(Restore { from, time, to }).await?;
    let micros = i64::try_from(last_change).ok();
    let micros = micros.and_then(|millis| millis.checked_mul(1000));
    let last_change = micros.and_then(Timestamp::new);
    Ok(last_change.map_or(Value::Null, Value::Timestamp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{sql::parse, sql::syntax::Statement, store::MemoryStore, test_util::run as wait};

    fn read(sql: &str) -> Result<Option<BranchStatement>> {
        Ok(match parse::parse(sql)?.statement {
            Statement::Branch(statement) => Some(statement),
            _ => None,
        })
    }

    #[test]
    fn statements_are_read() {
        let at = Timestamp::parse("2026-12-20 14:03").unwrap();
        let name = |name: &str| name.to_owned();
        for (sql, expected) in [
            ("show branches", BranchStatement::Show),
            ("USE BRANCH Fix;", BranchStatement::Use(name("fix"))),
            ("DROP BRANCH \"Fix\" ;;", BranchStatement::Drop(name("Fix"))),
            (
                "CREATE BRANCH fix -- comment",
                BranchStatement::Create {
                    name: name("fix"),
                    from: None,
                    at: None,
                },
            ),
            (
                "CREATE BRANCH fix FROM dev AT '2026-12-20 14:03'",
                BranchStatement::Create {
                    name: name("fix"),
                    from: Some(name("dev")),
                    at: Some(at),
                },
            ),
            (
                "RESTORE main TO '2026-12-20T14:03:00Z' KEEPING old",
                BranchStatement::Restore {
                    branch: name("main"),
                    to: at,
                    keeping: Some(name("old")),
                },
            ),
        ] {
            assert_eq!(read(sql).unwrap(), Some(expected), "{sql}");
        }
        assert_eq!(read("CREATE TABLE branch (id INT)").unwrap(), None);
    }

    #[test]
    fn mistakes_are_errors() {
        for (sql, reason) in [
            ("CREATE BRANCH", "the name of a branch, not the end"),
            ("CREATE BRANCH a AT 14", "a time in UTC"),
            ("CREATE BRANCH a AT 'yesterday'", "not 'yesterday'"),
            ("RESTORE main", "expected TO"),
            (
                "RESTORE main TO '2026-12-20' FROM b",
                "the end of the statement, not FROM",
            ),
            (
                "SHOW BRANCHES; SELECT 1",
                "the end of the statement, not SELECT",
            ),
        ] {
            let error = read(sql).unwrap_err().to_string();
            assert!(error.contains(reason), "{sql}: {error}");
        }
        for sql in ["CREATE DROP BRANCH a", "CREATE SHOW BRANCHES"] {
            assert!(read(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn a_store_without_history_still_has_branches() {
        let database = Database::new(MemoryStore::new());
        let mut connection = database.connect("main");
        let mut execute = |sql: &str| wait(connection.execute(sql, &[]));
        for sql in [
            "CREATE TABLE t (id INT PRIMARY KEY)",
            "CREATE BRANCH dev",
            "USE BRANCH dev",
            "INSERT INTO t VALUES (1)",
            // From the branch of the connection.
            "CREATE BRANCH copy",
            "USE BRANCH copy",
        ] {
            execute(sql).unwrap();
        }
        let rows = execute("SELECT id FROM t").unwrap().rows;
        assert_eq!(rows, [[Value::Integer(1)]]);
        let error = execute("RESTORE main TO '2026-12-20'").unwrap_err();
        assert!(error.to_string().contains("S3"), "{error}");
        execute("BEGIN").unwrap();
        let error = execute("USE BRANCH main").unwrap_err();
        assert!(error.to_string().contains("in a transaction"), "{error}");
    }
}
