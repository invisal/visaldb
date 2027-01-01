//! Reads the statements that have no expressions, one word at a time.

use super::token::{Place, Symbol, Token, error_at, kept_text, tokens};
use crate::{Error, Result};

/// The words of a statement that were not read yet.
pub struct Words<'a> {
    sql: &'a str,
    tokens: &'a [Place<'a>],
    at: usize,
}

impl<'a> Words<'a> {
    /// `tokens` are those of `sql`, or a part of them.
    pub fn new(sql: &'a str, tokens: &'a [Place<'a>]) -> Self {
        Self { sql, tokens, at: 0 }
    }

    /// Returns what comes after these keywords, or `None` if it starts with something else.
    pub fn after(sql: &'a str, tokens: &'a [Place<'a>], keywords: &[&str]) -> Option<Self> {
        let mut words = Self::new(sql, tokens);
        words.take_all(keywords).then_some(words)
    }

    pub fn peek(&self) -> Option<&'a Token<'a>> {
        self.tokens.get(self.at).map(|place| &place.token)
    }

    /// Returns whether the next one is this keyword, and then goes on.
    pub fn take(&mut self, keyword: &str) -> bool {
        let found = self.peek().is_some_and(|token| token.is(keyword));
        self.at += usize::from(found);
        found
    }

    /// If the first one is there but not the others, it is gone anyway.
    pub fn take_all(&mut self, keywords: &[&str]) -> bool {
        keywords.iter().all(|keyword| self.take(keyword))
    }

    pub fn take_symbol(&mut self, wanted: Symbol) -> bool {
        let found = self.peek().is_some_and(|token| token.is_symbol(wanted));
        self.at += usize::from(found);
        found
    }

    pub fn expect(&mut self, keyword: &str) -> Result<()> {
        match self.take(keyword) {
            true => Ok(()),
            false => Err(self.expected(keyword)),
        }
    }

    pub fn expect_symbol(&mut self, wanted: Symbol) -> Result<()> {
        match self.take_symbol(wanted) {
            true => Ok(()),
            false => Err(self.expected(wanted.text())),
        }
    }

    pub fn next(&mut self) -> Option<&'a Token<'a>> {
        let token = self.peek()?;
        self.at += 1;
        Some(token)
    }

    /// The position of the next token, for `kept_text`.
    pub fn position(&self) -> usize {
        self.at
    }

    /// See [`kept_text`], for the tokens from one position up to another one.
    pub fn kept_text(&self, from: usize, to: usize) -> String {
        kept_text(self.sql, &self.tokens[from..to])
    }

    /// Where the next token starts in the text.
    pub fn offset(&self) -> usize {
        self.tokens
            .get(self.at)
            .map_or(self.sql.len(), |place| place.start)
    }

    /// An error at a place in the text.
    pub fn error_at(&self, offset: usize, reason: impl std::fmt::Display) -> Error {
        error_at(self.sql, offset, reason)
    }

    /// The error that something else was expected than the next token.
    pub fn expected(&self, what: &str) -> Error {
        match self.tokens.get(self.at) {
            Some(place) => {
                let found = &self.sql[place.start..place.end];
                error_at(
                    self.sql,
                    place.start,
                    format!("expected {what}, not {found}"),
                )
            }
            None => expected(what, None),
        }
    }

    /// Without quotes, a name is in lower case, as in PostgreSQL. `what` is for the error.
    pub fn name(&mut self, what: &str) -> Result<String> {
        match self.peek().and_then(Token::name) {
            Some(name) => {
                self.at += 1;
                Ok(name)
            }
            None => Err(self.expected(what)),
        }
    }

    /// A name with others before it, such as `public.users.id`.
    pub fn path(&mut self, what: &str) -> Result<Vec<String>> {
        let mut path = vec![self.name(what)?];
        while self.take_symbol(Symbol::Period) {
            path.push(self.name(what)?);
        }
        Ok(path)
    }

    /// The name of something that can be in the schema `public`.
    pub fn table_name(&mut self, what: &str) -> Result<String> {
        without_schema(self.path(what)?, 1).map(|mut path| path.remove(0))
    }

    pub fn text(&mut self) -> Result<&'a str> {
        self.text_or_none().ok_or_else(|| self.expected("a text"))
    }

    /// Returns the next one if it is a text, and then goes on.
    pub fn text_or_none(&mut self) -> Option<&'a str> {
        match self.peek() {
            Some(Token::Text(text)) => {
                self.at += 1;
                Some(text)
            }
            _ => None,
        }
    }

    /// Returns the next one if it is a number, as it is written, and then goes on.
    pub fn number_or_none(&mut self) -> Option<&'a str> {
        match self.peek() {
            Some(Token::Number(digits)) => {
                self.at += 1;
                Some(digits)
            }
            _ => None,
        }
    }

    /// Returns whether nothing else comes, except semicolons.
    pub fn is_at_end(&mut self) -> bool {
        matches!(self.peek(), None | Some(Token::Symbol(Symbol::SemiColon)))
    }

    pub fn integer(&mut self) -> Result<i64> {
        let is_negative = self.take_symbol(Symbol::Minus);
        match self.number_or_none() {
            Some(digits) => {
                let sign = if is_negative { "-" } else { "" };
                let number = format!("{sign}{digits}").parse();
                number.map_err(|_| Error::Syntax(format!("{digits} is not a possible integer")))
            }
            None => Err(self.expected("an integer")),
        }
    }

    /// Checks that nothing else comes.
    pub fn end(&mut self) -> Result<()> {
        while self.take_symbol(Symbol::SemiColon) {}
        match self.peek() {
            None => Ok(()),
            Some(_) => Err(self.expected("the end of the statement")),
        }
    }
}

/// Removes the schema `public` from a name that then has `count` parts.
pub fn without_schema(mut path: Vec<String>, count: usize) -> Result<Vec<String>> {
    if path.len() == count + 1 && path[0].eq_ignore_ascii_case("public") {
        path.remove(0);
    }
    match path.len() == count {
        true => Ok(path),
        false => Err(Error::Unsupported(format!("name {}", path.join(".")))),
    }
}

/// Reads a name that is in a text, such as `'public.users_id_seq'`.
pub fn name_in(text: &str, what: &str) -> Result<String> {
    let tokens = tokens(text)?;
    let mut words = Words::new(text, &tokens);
    let name = words.table_name(what)?;
    words.end()?;
    Ok(name)
}

/// The error that something else was expected than a token, where its place is not known.
pub fn expected(what: &str, found: Option<&Token>) -> Error {
    Error::Syntax(match found {
        Some(found) => format!("expected {what}, not {found}"),
        None => format!("expected {what}, not the end of the statement"),
    })
}
