//! Reads statements that the parser does not know, one word at a time.

use std::iter::Peekable;

use sqlparser::{
    dialect::PostgreSqlDialect,
    tokenizer::{Token, TokenWithSpan, Tokenizer},
};

use crate::{Error, Result};

type Tokens<'a> = Box<dyn Iterator<Item = &'a Token> + 'a>;

/// The words of a statement that were not read yet.
pub struct Words<'a>(Peekable<Tokens<'a>>);

impl<'a> Words<'a> {
    pub fn new(tokens: &'a [TokenWithSpan]) -> Self {
        let tokens = tokens.iter().map(|token| &token.token);
        let is_word = |token: &&Token| !matches!(token, Token::Whitespace(_) | Token::EOF);
        let tokens: Tokens<'_> = Box::new(tokens.filter(is_word));
        Self(tokens.peekable())
    }

    /// Returns what comes after these keywords, or `None` if it starts with something else.
    pub fn after(tokens: &'a [TokenWithSpan], keywords: &[&str]) -> Option<Self> {
        let mut words = Self::new(tokens);
        words.take_all(keywords).then_some(words)
    }

    /// Returns whether the next one is this keyword, and then goes on.
    pub fn take(&mut self, keyword: &str) -> bool {
        let is_keyword = |token: &&Token| {
            matches!(token, Token::Word(word)
                if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(keyword))
        };
        self.0.next_if(is_keyword).is_some()
    }

    /// If the first one is there but not the others, it is gone anyway.
    pub fn take_all(&mut self, keywords: &[&str]) -> bool {
        keywords.iter().all(|keyword| self.take(keyword))
    }

    pub fn take_token(&mut self, wanted: &Token) -> bool {
        self.0.next_if(|token| *token == wanted).is_some()
    }

    pub fn expect(&mut self, keyword: &str) -> Result<()> {
        match self.take(keyword) {
            true => Ok(()),
            false => Err(expected(keyword, self.0.peek().copied())),
        }
    }

    pub fn expect_token(&mut self, wanted: &Token) -> Result<()> {
        match self.take_token(wanted) {
            true => Ok(()),
            false => Err(expected(&wanted.to_string(), self.0.peek().copied())),
        }
    }

    pub fn next(&mut self) -> Option<&'a Token> {
        self.0.next()
    }

    /// Without quotes, a name is in lower case, as in PostgreSQL. `what` is for the error.
    pub fn name(&mut self, what: &str) -> Result<String> {
        match self.0.next() {
            Some(Token::Word(word)) if !word.value.is_empty() => Ok(match word.quote_style {
                Some(_) => word.value.clone(),
                None => word.value.to_ascii_lowercase(),
            }),
            other => Err(expected(what, other)),
        }
    }

    /// A name with others before it, such as `public.users.id`.
    pub fn path(&mut self, what: &str) -> Result<Vec<String>> {
        let mut path = vec![self.name(what)?];
        while self.take_token(&Token::Period) {
            path.push(self.name(what)?);
        }
        Ok(path)
    }

    /// The name of something that can be in the schema `public`.
    pub fn table_name(&mut self, what: &str) -> Result<String> {
        without_schema(self.path(what)?, 1).map(|mut path| path.remove(0))
    }

    pub fn text(&mut self) -> Result<&'a str> {
        match self.0.next() {
            Some(Token::SingleQuotedString(text)) => Ok(text),
            other => Err(expected("a text", other)),
        }
    }

    /// Returns the next one if it is a text, and then goes on.
    pub fn text_or_none(&mut self) -> Option<&'a str> {
        let next = self
            .0
            .next_if(|token| matches!(token, Token::SingleQuotedString(_)));
        match next {
            Some(Token::SingleQuotedString(text)) => Some(text),
            _ => None,
        }
    }

    /// Returns the next one if it is a number, as it is written, and then goes on.
    pub fn number_or_none(&mut self) -> Option<&'a str> {
        match self.0.next_if(|token| matches!(token, Token::Number(..))) {
            Some(Token::Number(digits, _)) => Some(digits),
            _ => None,
        }
    }

    /// Returns whether nothing else comes, except semicolons.
    pub fn is_at_end(&mut self) -> bool {
        matches!(self.0.peek(), None | Some(Token::SemiColon))
    }

    pub fn integer(&mut self) -> Result<i64> {
        let is_negative = self.take_token(&Token::Minus);
        match self.0.next() {
            Some(Token::Number(digits, _)) => {
                let sign = if is_negative { "-" } else { "" };
                let number = format!("{sign}{digits}").parse();
                number.map_err(|_| Error::Syntax(format!("{digits} is not a possible integer")))
            }
            other => Err(expected("an integer", other)),
        }
    }

    /// Checks that nothing else comes.
    pub fn end(&mut self) -> Result<()> {
        while self.take_token(&Token::SemiColon) {}
        match self.0.next() {
            None => Ok(()),
            Some(token) => Err(expected("the end of the statement", Some(token))),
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
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, text).tokenize_with_location();
    let tokens = tokens.map_err(|error| Error::Syntax(error.to_string()))?;
    let mut words = Words::new(&tokens);
    let name = words.table_name(what)?;
    words.end()?;
    Ok(name)
}

pub fn expected(what: &str, found: Option<&Token>) -> Error {
    let found = found.map_or("the end".to_owned(), Token::to_string);
    Error::Syntax(format!("expected {what}, not {found}"))
}
