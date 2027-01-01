//! Cuts SQL text into tokens: words, texts, numbers, parameters and symbols.
//!
//! A token borrows from the text where it can, and knows where it is in it, so that an error
//! can say the line and the column, and a part of a statement can be kept as it was written.
//! Spaces and comments are not tokens. Whether there was one before a token is told by where
//! the token before it ends.

use std::{borrow::Cow, fmt};

use crate::{Error, Result};

#[derive(Clone, Debug, PartialEq)]
pub enum Token<'a> {
    /// A name or a keyword. In double quotes, it is a name, as it was written.
    Word {
        value: Cow<'a, str>,
        quoted: bool,
    },
    /// As it was written, such as `1.50` or `2e3`.
    Number(&'a str),
    /// What `'it''s'`, `E'a\nb'` or `$$it's$$` say: `it's`.
    Text(Cow<'a, str>),
    /// The digits of `X'0aff'`.
    Hex(&'a str),
    /// `?`, `?1` or `$1`, as it was written.
    Parameter(&'a str),
    Symbol(Symbol),
}

/// A token, and where it starts and ends in the text, in bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct Place<'a> {
    pub token: Token<'a>,
    pub start: usize,
    pub end: usize,
}

macro_rules! symbols {
    ($($name:ident $text:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Symbol {
            $($name,)*
        }

        impl Symbol {
            /// Longer ones first, so that the first that fits is the longest.
            const ALL: &'static [(&'static str, Symbol)] = &[$(($text, Symbol::$name),)*];

            pub fn text(self) -> &'static str {
                match self {
                    $(Symbol::$name => $text,)*
                }
            }
        }
    };
}

symbols! {
    NotDoubleTildeAsterisk "!~~*",
    DoubleTildeAsterisk "~~*",
    NotDoubleTilde "!~~",
    NotTildeAsterisk "!~*",
    LongArrow "->>",
    HashLongArrow "#>>",
    Spaceship "<=>",
    Arrow "->",
    HashArrow "#>",
    AtArrow "@>",
    ArrowAt "<@",
    AtAt "@@",
    ShiftLeft "<<",
    ShiftRight ">>",
    LtEq "<=",
    GtEq ">=",
    Neq "<>",
    NotEq "!=",
    StringConcat "||",
    DoubleColon "::",
    Assignment ":=",
    DoubleTilde "~~",
    TildeAsterisk "~*",
    NotTilde "!~",
    Overlap "&&",
    LParen "(",
    RParen ")",
    LBracket "[",
    RBracket "]",
    Comma ",",
    Period ".",
    SemiColon ";",
    Colon ":",
    Eq "=",
    Lt "<",
    Gt ">",
    Plus "+",
    Minus "-",
    Mul "*",
    Div "/",
    Mod "%",
    Caret "^",
    Ampersand "&",
    Pipe "|",
    Tilde "~",
    ExclamationMark "!",
    AtSign "@",
    Sharp "#",
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text())
    }
}

impl Token<'_> {
    /// Returns whether this is the keyword, which is a word without quotes, in any case.
    pub fn is(&self, keyword: &str) -> bool {
        matches!(self, Token::Word { value, quoted: false } if value.eq_ignore_ascii_case(keyword))
    }

    pub fn is_symbol(&self, symbol: Symbol) -> bool {
        *self == Token::Symbol(symbol)
    }

    /// The name that a word is: as it was written in quotes, and in lower case without them,
    /// as in PostgreSQL. So a name is stored and sent as `users`, however it was written, and
    /// only `"createdAt"` keeps its capitals.
    pub fn name(&self) -> Option<String> {
        match self {
            Token::Word {
                value,
                quoted: false,
            } => Some(value.to_ascii_lowercase()),
            Token::Word { value, .. } => Some(value.clone().into_owned()),
            _ => None,
        }
    }
}

/// How a token is shown in an error, and in the name of a column of a result.
impl fmt::Display for Token<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Token::Word {
                value,
                quoted: false,
            } => f.write_str(value),
            Token::Word { value, .. } => write!(f, "\"{value}\""),
            Token::Number(digits) => f.write_str(digits),
            Token::Text(text) => write!(f, "'{text}'"),
            Token::Hex(digits) => write!(f, "X'{digits}'"),
            Token::Parameter(name) => f.write_str(name),
            Token::Symbol(symbol) => f.write_str(symbol.text()),
        }
    }
}

/// Returns the line and the column of a place in a text, both counted from 1. A column is a
/// character.
pub fn line_and_column(sql: &str, offset: usize) -> (usize, usize) {
    let before = &sql[..offset.min(sql.len())];
    let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let start = before.rfind('\n').map_or(0, |newline| newline + 1);
    (line, before[start..].chars().count() + 1)
}

/// A mistake in the syntax at a place in the text.
pub fn error_at(sql: &str, offset: usize, reason: impl fmt::Display) -> Error {
    let (line, column) = line_and_column(sql, offset);
    Error::Syntax(format!("{reason}, at line {line}, column {column}"))
}

/// The text of a condition or an expression that a table keeps, from its tokens: without
/// parentheses around all of it, and with a space where a comment was, as one could go on to
/// the end of a line.
pub fn kept_text(sql: &str, mut places: &[Place<'_>]) -> String {
    let is = |place: &Place<'_>, symbol| place.token.is_symbol(symbol);
    // Whether the parenthesis at the start ends at the last token.
    let is_around = |places: &[Place<'_>]| {
        let mut depth = 0_usize;
        for (position, place) in places.iter().enumerate() {
            if is(place, Symbol::LParen) {
                depth += 1;
            } else if is(place, Symbol::RParen) {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return position == places.len() - 1;
                }
            }
        }
        false
    };
    while let [first, inner @ .., _] = places
        && is(first, Symbol::LParen)
        && is_around(places)
    {
        places = inner;
    }
    let mut text = String::new();
    for (position, place) in places.iter().enumerate() {
        if position > 0 {
            let space = &sql[places[position - 1].end..place.start];
            match space.contains("--") || space.contains("/*") {
                true => text.push(' '),
                false => text.push_str(space),
            }
        }
        text.push_str(&sql[place.start..place.end]);
    }
    text
}

/// Returns the tokens of a text.
pub fn tokens(sql: &str) -> Result<Vec<Place<'_>>> {
    let mut lexer = Lexer {
        sql,
        bytes: sql.as_bytes(),
        at: 0,
    };
    // A token has about 5 bytes with the space after it.
    let mut places = Vec::with_capacity(sql.len() / 5 + 1);
    while let Some(start) = lexer.skip_space()? {
        let token = lexer.token()?;
        places.push(Place {
            token,
            start,
            end: lexer.at,
        });
    }
    Ok(places)
}

struct Lexer<'a> {
    sql: &'a str,
    bytes: &'a [u8],
    /// Always where a character starts.
    at: usize,
}

fn starts_word(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || !byte.is_ascii()
}

fn is_in_word(byte: u8) -> bool {
    starts_word(byte) || byte.is_ascii_digit() || byte == b'$'
}

impl<'a> Lexer<'a> {
    fn peek(&self, skip: usize) -> Option<u8> {
        self.bytes.get(self.at + skip).copied()
    }

    fn error<T>(&self, at: usize, reason: &str) -> Result<T> {
        Err(error_at(self.sql, at, reason))
    }

    /// Goes past spaces and comments. Returns where the next token starts, if there is one.
    fn skip_space(&mut self) -> Result<Option<usize>> {
        loop {
            match (self.peek(0), self.peek(1)) {
                (None, _) => return Ok(None),
                (Some(b'-'), Some(b'-')) => {
                    let rest = &self.bytes[self.at..];
                    let length = rest.iter().position(|byte| *byte == b'\n');
                    self.at += length.unwrap_or(rest.len());
                }
                (Some(b'/'), Some(b'*')) => self.skip_comment()?,
                (Some(byte), _) if byte.is_ascii_whitespace() => self.at += 1,
                (Some(byte), _) if !byte.is_ascii() => {
                    let next = self.sql[self.at..].chars().next();
                    match next.filter(|next| next.is_whitespace()) {
                        Some(space) => self.at += space.len_utf8(),
                        None => return Ok(Some(self.at)),
                    }
                }
                _ => return Ok(Some(self.at)),
            }
        }
    }

    /// A comment can have others inside of it, as in PostgreSQL.
    fn skip_comment(&mut self) -> Result<()> {
        let start = self.at;
        let mut depth = 0_usize;
        loop {
            match (self.peek(0), self.peek(1)) {
                (Some(b'/'), Some(b'*')) => {
                    depth += 1;
                    self.at += 2;
                }
                (Some(b'*'), Some(b'/')) => {
                    depth -= 1;
                    self.at += 2;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                (Some(_), _) => self.at += 1,
                (None, _) => return self.error(start, "the comment that starts here has no end"),
            }
        }
    }

    fn token(&mut self) -> Result<Token<'a>> {
        let start = self.at;
        let Some(first) = self.peek(0) else {
            return self.error(start, "expected more");
        };
        let quote = |skip| self.peek(skip) == Some(b'\'');
        match first {
            b'\'' => self.text(false),
            b'"' => self.quoted_word(),
            b'$' => self.dollar(),
            b'?' => {
                self.at += 1;
                self.at += self.count_while(|byte| byte.is_ascii_digit());
                Ok(Token::Parameter(&self.sql[start..self.at]))
            }
            b'0'..=b'9' => self.number(),
            b'.' if self.peek(1).is_some_and(|next| next.is_ascii_digit()) => self.number(),
            b'e' | b'E' if quote(1) => {
                self.at += 1;
                self.text(true)
            }
            // A text of the national character set is a text like any other.
            b'n' | b'N' if quote(1) => {
                self.at += 1;
                self.text(false)
            }
            b'x' | b'X' if quote(1) => {
                self.at += 1;
                match self.text(false)? {
                    Token::Text(Cow::Borrowed(digits)) => Ok(Token::Hex(digits)),
                    _ => self.error(start, "a blob such as X'0aff' has only the digits 0 to f"),
                }
            }
            b'b' | b'B' if quote(1) => {
                self.error(start, "a text of bits, B'...', is not supported")
            }
            b'u' | b'U' if self.peek(1) == Some(b'&') && quote(2) => self.error(
                start,
                "a text with U& before it is not supported, write E'\\u00e9'",
            ),
            byte if starts_word(byte) => {
                self.at += self.count_while(is_in_word);
                Ok(Token::Word {
                    value: Cow::Borrowed(&self.sql[start..self.at]),
                    quoted: false,
                })
            }
            _ => self.symbol(),
        }
    }

    fn count_while(&self, is_wanted: impl Fn(u8) -> bool) -> usize {
        let rest = &self.bytes[self.at..];
        rest.iter()
            .position(|byte| !is_wanted(*byte))
            .unwrap_or(rest.len())
    }

    fn symbol(&mut self) -> Result<Token<'a>> {
        let rest = &self.sql[self.at..];
        for (text, symbol) in Symbol::ALL {
            if rest.starts_with(text) {
                self.at += text.len();
                return Ok(Token::Symbol(*symbol));
            }
        }
        let character = rest.chars().next().unwrap_or(' ');
        self.error(
            self.at,
            &format!("the character {character} has no meaning here"),
        )
    }

    /// `12`, `1.5`, `.5`, `1.` or `2e-3`.
    fn number(&mut self) -> Result<Token<'a>> {
        let start = self.at;
        let digits = |lexer: &Self| lexer.count_while(|byte| byte.is_ascii_digit());
        self.at += digits(self);
        if self.peek(0) == Some(b'.') && self.peek(1) != Some(b'.') {
            self.at += 1;
            self.at += digits(self);
        }
        if matches!(self.peek(0), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(self.peek(1), Some(b'+' | b'-')));
            if self
                .peek(1 + sign)
                .is_some_and(|next| next.is_ascii_digit())
            {
                self.at += 1 + sign;
                self.at += digits(self);
            }
        }
        if self.peek(0).is_some_and(starts_word) {
            // `1a` would be read as `1 AS a`, which nobody means.
            return self.error(start, "a letter directly after a number");
        }
        Ok(Token::Number(&self.sql[start..self.at]))
    }

    /// A name in double quotes, at its first quote. `""` inside of it is one quote.
    fn quoted_word(&mut self) -> Result<Token<'a>> {
        let start = self.at;
        let value = self.quoted(b'"', false).ok_or_else(|| {
            error_at(
                self.sql,
                start,
                "the name that starts here has no closing quote",
            )
        })?;
        if value.is_empty() {
            return self.error(start, "a name in quotes cannot be empty");
        }
        Ok(Token::Word {
            value,
            quoted: true,
        })
    }

    /// A text in single quotes, at its first quote. With `escapes`, it is `E'...'`.
    fn text(&mut self, escapes: bool) -> Result<Token<'a>> {
        let start = self.at;
        match self.quoted(b'\'', escapes) {
            Some(text) => Ok(Token::Text(text)),
            None => self.error(start, "the text that starts here has no closing quote"),
        }
    }

    /// Reads up to the closing quote, and returns what is inside. `None` if it does not end,
    /// or if an escape is not one.
    fn quoted(&mut self, quote: u8, escapes: bool) -> Option<Cow<'a, str>> {
        self.at += 1;
        let start = self.at;
        // Most have nothing to replace, and are a part of the text.
        let mut owned: Option<String> = None;
        let mut from = start;
        loop {
            let byte = self.peek(0)?;
            if byte == quote && self.peek(1) != Some(quote) {
                let text = match owned {
                    Some(mut text) => {
                        text.push_str(&self.sql[from..self.at]);
                        Cow::Owned(text)
                    }
                    None => Cow::Borrowed(&self.sql[start..self.at]),
                };
                self.at += 1;
                return Some(text);
            }
            if byte == quote {
                let text = owned.get_or_insert_default();
                text.push_str(&self.sql[from..=self.at]);
                self.at += 2;
                from = self.at;
            } else if byte == b'\\' && escapes {
                let text = owned.get_or_insert_default();
                text.push_str(&self.sql[from..self.at]);
                self.at += 1;
                text.push(self.escaped()?);
                from = self.at;
            } else {
                self.at += 1;
            }
        }
    }

    /// What comes after a backslash in `E'...'` means, as in PostgreSQL.
    fn escaped(&mut self) -> Option<char> {
        let rest = &self.sql[self.at..];
        let first = rest.chars().next()?;
        self.at += first.len_utf8();
        let number = |lexer: &mut Self, radix: u32, most: usize| {
            let rest = &lexer.bytes[lexer.at..];
            let is_digit = |byte: &u8| char::from(*byte).is_digit(radix);
            let length = rest
                .iter()
                .take(most)
                .take_while(|byte| is_digit(byte))
                .count();
            let digits = &lexer.sql[lexer.at..lexer.at + length];
            lexer.at += length;
            u32::from_str_radix(digits, radix).ok()
        };
        let code = match first {
            'b' => return Some('\u{8}'),
            'f' => return Some('\u{c}'),
            'n' => return Some('\n'),
            'r' => return Some('\r'),
            't' => return Some('\t'),
            '0'..='7' => {
                self.at -= 1;
                number(self, 8, 3)?
            }
            'x' => match number(self, 16, 2) {
                Some(code) => code,
                None => return Some('x'),
            },
            'u' => {
                let at = self.at;
                let code = number(self, 16, 4)?;
                (self.at - at == 4).then_some(code)?
            }
            'U' => {
                let at = self.at;
                let code = number(self, 16, 8)?;
                (self.at - at == 8).then_some(code)?
            }
            other => return Some(other),
        };
        // A text cannot have the character 0.
        char::from_u32(code).filter(|character| *character != '\0')
    }

    /// `$1`, or a text such as `$$it's$$` or `$tag$ ... $tag$`.
    fn dollar(&mut self) -> Result<Token<'a>> {
        let start = self.at;
        self.at += 1;
        let digits = self.count_while(|byte| byte.is_ascii_digit());
        if digits > 0 {
            self.at += digits;
            return Ok(Token::Parameter(&self.sql[start..self.at]));
        }
        self.at += self.count_while(|byte| is_in_word(byte) && byte != b'$');
        if self.peek(0) != Some(b'$') {
            let reason = "expected a parameter such as $1, or a text such as $$...$$";
            return self.error(start, reason);
        }
        self.at += 1;
        let tag = &self.sql[start..self.at];
        let inside = self.at;
        match self.sql[inside..].find(tag) {
            Some(length) => {
                self.at = inside + length + tag.len();
                Ok(Token::Text(Cow::Borrowed(
                    &self.sql[inside..inside + length],
                )))
            }
            None => self.error(start, "the text that starts here has no end"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(sql: &str) -> Vec<String> {
        let tokens = tokens(sql).unwrap();
        tokens.iter().map(|place| place.token.to_string()).collect()
    }

    fn error(sql: &str) -> String {
        tokens(sql).unwrap_err().to_string()
    }

    #[test]
    fn words_texts_numbers_and_symbols() {
        assert_eq!(
            shown("SELECT a1, \"A\"\"b\" FROM t WHERE x>=-1.5e3 AND y<>'it''s'"),
            [
                "SELECT", "a1", ",", "\"A\"b\"", "FROM", "t", "WHERE", "x", ">=", "-", "1.5e3",
                "AND", "y", "<>", "'it's'"
            ]
        );
        assert_eq!(
            shown("a->>'b'::text||c"),
            ["a", "->>", "'b'", "::", "text", "||", "c"]
        );
        // A sign is never a part of the symbol before it.
        assert_eq!(
            shown("a<-1 AND b=-2"),
            ["a", "<", "-", "1", "AND", "b", "=", "-", "2"]
        );
        assert_eq!(
            shown("t.a, 1.5, .5, 1., t1.e2"),
            [
                "t", ".", "a", ",", "1.5", ",", ".5", ",", "1.", ",", "t1", ".", "e2"
            ]
        );
        assert_eq!(
            shown("?, ?2, $3, -?"),
            ["?", ",", "?2", ",", "$3", ",", "-", "?"]
        );
        assert_eq!(shown("été = 'ë'"), ["été", "=", "'ë'"]);
    }

    #[test]
    fn texts_of_every_kind() {
        assert_eq!(
            shown(r"E'a\nb\'c\\ \x41\101\u00e9'"),
            ["'a\nb'c\\ AA\u{e9}'"]
        );
        assert_eq!(
            shown("$$it's$$ $a$ $$ $a$ N'x' X'0aFF'"),
            ["'it's'", "' $$ '", "'x'", "X'0aFF'"]
        );
        assert_eq!(shown("''"), ["''"]);
    }

    #[test]
    fn spaces_and_comments_are_no_tokens() {
        let sql = "SELECT /* a /* b */ c */ 1 -- the end\n;";
        assert_eq!(shown(sql), ["SELECT", "1", ";"]);
        let places = tokens(sql).unwrap();
        assert_eq!(&sql[places[1].start..places[1].end], "1");
        assert_eq!(shown(""), [""; 0]);
        assert_eq!(shown(" \n\t-- only this"), [""; 0]);
    }

    #[test]
    fn what_does_not_end_is_an_error_with_its_place() {
        for (sql, expected) in [
            (
                "SELECT 'abc",
                "the text that starts here has no closing quote, at line 1, column 8",
            ),
            (
                "SELECT\n \"abc",
                "the name that starts here has no closing quote, at line 2, column 2",
            ),
            (
                "SELECT $$ a",
                "the text that starts here has no end, at line 1, column 8",
            ),
            (
                "/* a",
                "the comment that starts here has no end, at line 1, column 1",
            ),
            (
                "SELECT $x",
                "expected a parameter such as $1, or a text such as $$...$$, at line 1, column 8",
            ),
            (
                "SELECT 1a",
                "a letter directly after a number, at line 1, column 8",
            ),
            (
                "SELECT `a`",
                "the character ` has no meaning here, at line 1, column 8",
            ),
            (
                "SELECT \"\"",
                "a name in quotes cannot be empty, at line 1, column 8",
            ),
        ] {
            assert_eq!(error(sql), format!("invalid SQL: {expected}"), "{sql}");
        }
    }
}
