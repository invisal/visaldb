//! The grammar of our SQL: reads tokens into a tree of what was written.
//!
//! It is written by hand, one function for each part of a statement, and only knows the SQL
//! that we have. So an error can say what was expected where, in our own words, and a new part
//! of the language is a new function here.
//!
//! Every function that calls itself again for what is inside counts how deep it is, as a text
//! with thousands of parentheses must be an error and not the end of the stack.

mod expression;
mod query;
mod statement;
pub mod tree;
mod types;

use super::token::{Place, Symbol, Token, error_at};
use crate::{Error, Result};
use tree::{Name, Path};

/// How many expressions and queries can be around another one. One in parentheses that is
/// after an operator counts twice, and so does a query in FROM, so this is more than the tree
/// can be deep. Each level needs up to 3.6 KB of the stack where nothing is optimized: see
/// `the_deepest_statement_needs_little_of_the_stack`.
const MAX_DEPTH: usize = 2 * super::syntax::MAX_DEPTH;

pub struct Parser<'a> {
    sql: &'a str,
    tokens: &'a [Place<'a>],
    /// The position of the next token.
    at: usize,
    depth: usize,
    /// Whether the text of each selected item is kept, to name its column.
    keeps_text: bool,
    /// Inside the definition of a column, where `NOT NULL` and `COLLATE` after a default
    /// are options of the column, and no part of the expression.
    in_column: bool,
    /// The keywords that could have been at `tried_at`, to say which one was meant.
    tried: Vec<&'static str>,
    tried_at: usize,
}

fn unsupported<T>(what: impl ToString) -> Result<T> {
    Err(Error::Unsupported(what.to_string()))
}

impl<'a> Parser<'a> {
    pub fn new(sql: &'a str, tokens: &'a [Place<'a>]) -> Self {
        Self {
            sql,
            tokens,
            at: 0,
            depth: 0,
            keeps_text: true,
            in_column: false,
            tried: Vec::new(),
            tried_at: 0,
        }
    }

    /// For a query that we write ourselves: its items have no text.
    pub fn without_texts(mut self) -> Self {
        self.keeps_text = false;
        self
    }

    fn peek(&self) -> Option<&'a Token<'a>> {
        self.peek_nth(0)
    }

    fn peek_nth(&self, skip: usize) -> Option<&'a Token<'a>> {
        self.tokens.get(self.at + skip).map(|place| &place.token)
    }

    fn next(&mut self) -> Option<&'a Token<'a>> {
        let token = self.peek()?;
        self.at += 1;
        Some(token)
    }

    pub fn is_at_end(&self) -> bool {
        self.at >= self.tokens.len()
    }

    /// Whether the next token is this keyword.
    fn is(&mut self, keyword: &'static str) -> bool {
        if self.peek().is_some_and(|token| token.is(keyword)) {
            return true;
        }
        if self.tried_at != self.at {
            self.tried.clear();
            self.tried_at = self.at;
        }
        self.tried.push(keyword);
        false
    }

    fn is_nth(&self, skip: usize, keyword: &str) -> bool {
        self.peek_nth(skip).is_some_and(|token| token.is(keyword))
    }

    fn take(&mut self, keyword: &'static str) -> bool {
        let found = self.is(keyword);
        self.at += usize::from(found);
        found
    }

    /// Takes all of these keywords, or none.
    fn take_all(&mut self, keywords: &[&'static str]) -> bool {
        let Some((first, rest)) = keywords.split_first() else {
            return true;
        };
        let mut others = rest.iter().enumerate();
        if !self.is(first) || !others.all(|(skip, keyword)| self.is_nth(skip + 1, keyword)) {
            return false;
        }
        self.at += keywords.len();
        true
    }

    fn expect(&mut self, keyword: &'static str) -> Result<()> {
        match self.take(keyword) {
            true => Ok(()),
            false => self.expected(keyword),
        }
    }

    fn expect_all(&mut self, keywords: &[&'static str]) -> Result<()> {
        keywords.iter().try_for_each(|keyword| self.expect(keyword))
    }

    fn is_symbol(&self, symbol: Symbol) -> bool {
        self.is_symbol_nth(0, symbol)
    }

    fn is_symbol_nth(&self, skip: usize, symbol: Symbol) -> bool {
        self.peek_nth(skip)
            .is_some_and(|token| token.is_symbol(symbol))
    }

    fn take_symbol(&mut self, symbol: Symbol) -> bool {
        let found = self.is_symbol(symbol);
        self.at += usize::from(found);
        found
    }

    fn expect_symbol(&mut self, symbol: Symbol) -> Result<()> {
        match self.take_symbol(symbol) {
            true => Ok(()),
            false => self.expected(symbol.text()),
        }
    }

    /// Whether a query starts at the token after `skip` others.
    fn is_query_nth(&self, skip: usize) -> bool {
        ["SELECT", "WITH", "VALUES"]
            .iter()
            .any(|keyword| self.is_nth(skip, keyword))
    }

    /// Reads a name: any word. Where a keyword could be meant, it was looked for before.
    fn name(&mut self, what: &str) -> Result<Name> {
        match self.peek() {
            Some(Token::Word { value, quoted }) => {
                self.at += 1;
                Ok(Name {
                    value: match quoted {
                        true => value.clone().into_owned(),
                        false => value.to_ascii_lowercase(),
                    },
                    quoted: *quoted,
                })
            }
            _ => self.expected(what),
        }
    }

    /// Reads a name with those before it, such as `public.users`.
    fn path(&mut self, what: &str) -> Result<Path> {
        let mut path = vec![self.name(what)?];
        while self.is_symbol(Symbol::Period) && matches!(self.peek_nth(1), Some(Token::Word { .. }))
        {
            self.at += 1;
            path.push(self.name(what)?);
        }
        Ok(path)
    }

    /// Reads names in parentheses.
    fn names(&mut self, what: &str) -> Result<Vec<Name>> {
        self.expect_symbol(Symbol::LParen)?;
        let names = self.list(|parser| parser.name(what))?;
        self.expect_symbol(Symbol::RParen)?;
        Ok(names)
    }

    /// Reads one or more of something, with commas between them.
    fn list<T>(&mut self, mut read: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut all = vec![read(self)?];
        while self.take_symbol(Symbol::Comma) {
            all.push(read(self)?);
        }
        Ok(all)
    }

    /// Goes one level deeper. Each call needs one of `leave`, unless it fails.
    fn enter(&mut self) -> Result<()> {
        #[cfg(test)]
        tests::LOWEST.with(|lowest| {
            let here = 0u8;
            lowest.set(lowest.get().min(&raw const here as usize));
        });
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.error("this is nested too deeply"));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    /// The text from one token up to another one, without the space around it.
    fn text(&self, from: usize, to: usize) -> &'a str {
        if from >= to {
            return "";
        }
        &self.sql[self.tokens[from].start..self.tokens[to - 1].end]
    }

    /// The text from one token up to another one, as it names a column: words without quotes
    /// in lower case, and one space where there was space or a comment.
    fn shown(&self, from: usize, to: usize) -> String {
        if !self.keeps_text {
            return String::new();
        }
        let tokens = &self.tokens[from..to];
        let mut text = String::with_capacity(self.text(from, to).len());
        for (position, place) in tokens.iter().enumerate() {
            if position > 0 && tokens[position - 1].end < place.start {
                text.push(' ');
            }
            match &place.token {
                Token::Word {
                    value,
                    quoted: false,
                } => text.extend(
                    value
                        .chars()
                        .map(|character| character.to_ascii_lowercase()),
                ),
                // What it says, so that `E'a'` and `'a'` are the same name.
                Token::Text(value) if !self.sql[place.start..].starts_with('$') => {
                    text.push('\'');
                    text.push_str(value);
                    text.push('\'');
                }
                Token::Hex(digits) => {
                    text.push_str("X'");
                    text.push_str(digits);
                    text.push('\'');
                }
                Token::Symbol(Symbol::NotEq) => text.push_str("<>"),
                // As it was written, with its quotes or its `$$`.
                _ => text.push_str(&self.sql[place.start..place.end]),
            }
        }
        text
    }

    /// An error at the next token.
    fn error(&self, reason: impl std::fmt::Display) -> Error {
        match self.tokens.get(self.at) {
            Some(place) => error_at(self.sql, place.start, reason),
            None => Error::Syntax(format!("{reason}, at the end of the statement")),
        }
    }

    /// The error that something else was expected than the next token.
    fn expected<T>(&self, what: &str) -> Result<T> {
        let Some(place) = self.tokens.get(self.at) else {
            let reason = format!("expected {what}, not the end of the statement");
            return Err(Error::Syntax(reason));
        };
        let found = &self.sql[place.start..place.end];
        // A long text says nothing more than its start.
        let found = match found.char_indices().nth(40) {
            Some((end, _)) => format!("{}...", &found[..end]),
            None => found.to_owned(),
        };
        let mut error = error_at(
            self.sql,
            place.start,
            format!("expected {what}, not {found}"),
        );
        if let (Error::Syntax(reason), Some(hint)) = (&mut error, self.hint()) {
            reason.push_str(&hint);
        }
        Err(error)
    }

    /// Says which keyword was probably meant by the next word, or by the one before it, which
    /// was then read as a name: `SELECT a FORM t` fails at `t`.
    fn hint(&self) -> Option<String> {
        let word = |position: usize| match self.tokens.get(position).map(|place| &place.token) {
            Some(Token::Word {
                value,
                quoted: false,
            }) => Some(value.as_ref()),
            _ => None,
        };
        let tried = match self.tried_at == self.at {
            true => &self.tried[..],
            false => &[],
        };
        if let Some(written) = word(self.at)
            && let Some(meant) = closest(written, tried)
        {
            return Some(format!(". Did you mean {meant}?"));
        }
        let written = word(self.at.checked_sub(1)?)?;
        let meant = closest(written, &CLAUSES)?;
        Some(format!(
            ". Did you mean {meant} and not {written} before it?"
        ))
    }

    /// Fails unless nothing follows but semicolons.
    pub fn end(&mut self) -> Result<()> {
        while self.take_symbol(Symbol::SemiColon) {}
        match self.is_at_end() {
            true => Ok(()),
            false if self.at > 0 && self.tokens[self.at - 1].token.is_symbol(Symbol::SemiColon) => {
                Err(self.error("expected one statement, but another one starts here"))
            }
            false => self.expected("end of statement"),
        }
    }
}

/// The words that mean something in our SQL, for `pg_get_keywords`. Most of them can still be
/// names.
pub const KEYWORDS: [&str; 184] = [
    "ADD",
    "ALL",
    "ALTER",
    "ALWAYS",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "AT",
    "AUTOINCREMENT",
    "AUTO_INCREMENT",
    "BEGIN",
    "BETWEEN",
    "BOTH",
    "BRANCH",
    "BRANCHES",
    "BY",
    "CASCADE",
    "CASE",
    "CAST",
    "CHAIN",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMENT",
    "COMMIT",
    "COMMITTED",
    "CONFLICT",
    "CONSTRAINT",
    "COPY",
    "CREATE",
    "CROSS",
    "CSV",
    "CURRENT_DATE",
    "CURRENT_ROLE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "DATA",
    "DEFAULT",
    "DEFERRABLE",
    "DEFERRED",
    "DELETE",
    "DELIMITER",
    "DESC",
    "DISTINCT",
    "DO",
    "DROP",
    "EACH",
    "ELSE",
    "ENCODING",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXECUTE",
    "EXISTS",
    "EXPLAIN",
    "EXTRACT",
    "FALSE",
    "FIRST",
    "FOR",
    "FOREIGN",
    "FOREVER",
    "FORMAT",
    "FROM",
    "FULL",
    "FUNCTION",
    "GENERATED",
    "GROUP",
    "HAVING",
    "HEADER",
    "IDENTITY",
    "IF",
    "ILIKE",
    "IMMEDIATE",
    "IN",
    "INDEX",
    "INITIALLY",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTERVAL",
    "INTO",
    "IS",
    "ISNULL",
    "ISOLATION",
    "JOIN",
    "KEEP",
    "KEEPING",
    "KEY",
    "LANGUAGE",
    "LAST",
    "LATERAL",
    "LEADING",
    "LEASE",
    "LEFT",
    "LEVEL",
    "LIKE",
    "LIMIT",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "MATCH",
    "NATURAL",
    "NO",
    "NOT",
    "NOTHING",
    "NOTNULL",
    "NULL",
    "NULLS",
    "OFFSET",
    "ON",
    "ONLY",
    "OR",
    "ORDER",
    "ORDINALITY",
    "OUTER",
    "OVER",
    "OWNER",
    "PARTITION",
    "PLAN",
    "POSITION",
    "PRIMARY",
    "PROCEDURE",
    "QUERY",
    "QUEUE",
    "QUOTE",
    "READ",
    "RECURSIVE",
    "REFERENCES",
    "RELEASE",
    "RENAME",
    "REPEATABLE",
    "REPLACE",
    "RESTORE",
    "RESTRICT",
    "RETRY",
    "RETURNING",
    "RETURNS",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SAVEPOINT",
    "SELECT",
    "SEQUENCE",
    "SERIALIZABLE",
    "SERIES",
    "SESSION_USER",
    "SET",
    "SHOW",
    "SIMILAR",
    "SOME",
    "START",
    "STDIN",
    "SUBSTRING",
    "TABLE",
    "TAKE",
    "THEN",
    "TIME",
    "TIMESERIES",
    "TO",
    "TRAILING",
    "TRANSACTION",
    "TRIGGER",
    "TRIM",
    "TRUE",
    "TYPE",
    "UNCOMMITTED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USE",
    "USING",
    "VALUES",
    "VIEW",
    "WAIT",
    "WHEN",
    "WHERE",
    "WITH",
    "WITHOUT",
    "WORK",
    "WRITE",
    "ZONE",
];

/// The words that start a part of a statement. One that is misspelled is read as a name.
const CLAUSES: [&str; 18] = [
    "FROM",
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "UNION",
    "JOIN",
    "LEFT",
    "INNER",
    "VALUES",
    "SET",
    "INTO",
    "RETURNING",
    "SELECT",
    "TABLE",
    "INDEX",
];

/// Returns the keyword that a word is with one mistake: a character that is wrong, missing
/// or too much, or two that changed places. Short words are too close to each other for this.
fn closest(written: &str, keywords: &[&'static str]) -> Option<&'static str> {
    if written.len() < 3 || written.len() > 20 {
        return None;
    }
    let written = written.to_ascii_uppercase();
    if keywords.contains(&written.as_str()) {
        return None;
    }
    let written = written.as_bytes();
    let is_close = |keyword: &&&str| {
        let keyword = keyword.as_bytes();
        if keyword.len() < 4 || written.len().abs_diff(keyword.len()) > 1 {
            return false;
        }
        let same_start = written
            .iter()
            .zip(keyword)
            .take_while(|(a, b)| a == b)
            .count();
        let (a, b) = (&written[same_start..], &keyword[same_start..]);
        match (a, b) {
            // Two that changed places.
            ([a1, a2, a_rest @ ..], [b1, b2, b_rest @ ..]) if a1 == b2 && a2 == b1 => {
                a_rest == b_rest
            }
            _ => match a.len().cmp(&b.len()) {
                std::cmp::Ordering::Equal => a.get(1..) == b.get(1..),
                std::cmp::Ordering::Less => *a == b[1..],
                std::cmp::Ordering::Greater => a[1..] == *b,
            },
        }
    };
    keywords.iter().find(is_close).copied()
}

#[cfg(test)]
mod tests {
    use super::{MAX_DEPTH, Parser, closest};

    thread_local! {
        /// The lowest address of the stack that `enter` saw, to measure how much the
        /// deepest statement needs.
        pub static LOWEST: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    }

    /// The limit of the depth is a count, and the stack is in bytes. A thread has 2 MB unless
    /// it asks for more, and the deepest statement must fit in half of it where nothing is
    /// optimized, which needs the most.
    #[test]
    fn the_deepest_statement_needs_little_of_the_stack() {
        const MOST: usize = 1024 * 1024;

        for (start, end) in [
            ("(", ")"),
            ("(SELECT ", ")"),
            ("CASE WHEN ", " THEN 1 END"),
            ("f(", ")"),
            ("- ", ""),
            ("NOT ", ""),
            ("ARRAY[", "]"),
            ("a IN (", ")"),
            ("EXISTS (SELECT 1 FROM (SELECT ", ") AS t)"),
            ("CAST(", " AS INT)"),
        ] {
            // The most that is read before the limit says no.
            let count = MAX_DEPTH;
            let sql = format!("SELECT {}1{}", start.repeat(count), end.repeat(count));
            let tokens = crate::sql::token::tokens(&sql).unwrap();
            let here = 0u8;
            let top = &raw const here as usize;
            LOWEST.with(|lowest| lowest.set(top));
            let _ = Parser::new(&sql, &tokens).statement();
            let used = top - LOWEST.with(std::cell::Cell::get);
            println!("{start:32} {used:7} bytes, {} a level", used / count);
            assert!(used < MOST, "{start} needs {used} bytes of the stack");
        }
    }

    #[test]
    fn a_keyword_with_one_mistake_is_found() {
        let keywords = ["SELECT", "FROM", "WHERE", "ORDER"];
        for (written, meant) in [
            ("selec", Some("SELECT")),
            ("SELETC", Some("SELECT")),
            ("form", Some("FROM")),
            ("fromm", Some("FROM")),
            ("wehre", Some("WHERE")),
            ("whera", Some("WHERE")),
            ("from", None),
            ("users", None),
            ("fr", None),
            ("frame", None),
        ] {
            assert_eq!(closest(written, &keywords), meant, "{written}");
        }
    }
}
