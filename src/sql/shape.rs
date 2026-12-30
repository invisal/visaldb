//! The shape of a statement: its text without what differs from one run to the next, so that
//! the runs of one query can be counted together.
//!
//! ```text
//! SELECT name FROM users   -- by id
//!   WHERE id IN (4, 8, 15) AND city = 'Phnom Penh'
//!
//! SELECT name FROM users WHERE id IN (?) AND city = ?
//! ```
//!
//! Nothing that a user stored or looked for is left in it: every text, number and parameter is
//! a `?`, and comments are gone, which some clients fill with the ID of a request.

use std::fmt::Write as _;

use sqlparser::{
    dialect::PostgreSqlDialect,
    tokenizer::{Token, Tokenizer},
};

/// A part of a statement: a token, or `None` for a constant, which is a text, a number or a
/// parameter. With whether there was a space before it.
type Part<'a> = (Option<&'a Token>, bool);

/// Returns the shape of one statement, or `None` if it cannot be read, such as with a text that
/// does not end.
///
/// Words stay as they were written, so `select` and `SELECT` are two shapes, and so are `a=1`
/// and `a = 1`. A program writes a statement the same way each time.
///
/// Reading a statement into its words takes most of the time here. Who prepares the statement
/// anyway gets its shape from the same words, with [`Connection::prepare_with_shape`].
///
/// [`Connection::prepare_with_shape`]: super::Connection::prepare_with_shape
pub fn shape(sql: &str) -> Option<String> {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize().ok()?;
    Some(of(tokens.iter(), sql.len()))
}

/// The shape of a statement with these tokens, as the tokenizer made them. `length` is about
/// how long it will be.
pub(super) fn of<'a>(tokens: impl Iterator<Item = &'a Token>, length: usize) -> String {
    let mut parts: Vec<Part> = Vec::new();
    let mut is_spaced = false;
    for token in tokens {
        let part = match token {
            // A comment is one too.
            Token::Whitespace(_) => {
                is_spaced = true;
                continue;
            }
            Token::EOF | Token::SemiColon => continue,
            Token::Number(..)
            | Token::SingleQuotedString(_)
            | Token::TripleSingleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::TripleSingleQuotedByteStringLiteral(_)
            | Token::SingleQuotedRawStringLiteral(_)
            | Token::TripleSingleQuotedRawStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::HexStringLiteral(_)
            | Token::Placeholder(_)
            | Token::Question => None,
            other => Some(other),
        };
        let is_spaced = std::mem::take(&mut is_spaced);
        if part.is_none() && matches!(parts[..], [.., (None, _), (Some(Token::Comma), _)]) {
            // `?, ?` is `?`, so that a list is one shape, however long it is.
            parts.pop();
            continue;
        }
        parts.push((part, is_spaced));
        if ends_with_two_rows(&parts) {
            // `(?), (?)` is `(?)`, so that an INSERT is one shape, however many rows it has.
            parts.truncate(parts.len() - 4);
        }
    }
    let mut shape = String::with_capacity(length);
    for (part, is_spaced) in &parts {
        if *is_spaced && !shape.is_empty() {
            shape.push(' ');
        }
        match part {
            None => shape.push('?'),
            // The most common, without the detour of how it would be formatted.
            Some(Token::Word(word)) if word.quote_style.is_none() => shape.push_str(&word.value),
            // Writing to a text cannot fail.
            Some(token) => drop(write!(shape, "{token}")),
        }
    }
    shape
}

fn ends_with_two_rows(parts: &[Part]) -> bool {
    matches!(
        parts,
        [
            ..,
            (Some(Token::LParen), _),
            (None, _),
            (Some(Token::RParen), _),
            (Some(Token::Comma), _),
            (Some(Token::LParen), _),
            (None, _),
            (Some(Token::RParen), _)
        ]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_differs_between_runs_is_gone() {
        for (sql, expected) in [
            ("SELECT * FROM users", "SELECT * FROM users"),
            (
                "SELECT * FROM users WHERE id = 7",
                "SELECT * FROM users WHERE id = ?",
            ),
            (
                "SELECT * FROM users WHERE id = $1 AND name = $2",
                "SELECT * FROM users WHERE id = ? AND name = ?",
            ),
            (
                "SELECT * FROM users WHERE id = ? LIMIT 10 OFFSET 20",
                "SELECT * FROM users WHERE id = ? LIMIT ? OFFSET ?",
            ),
            (
                "SELECT * FROM t WHERE a = 'it''s; --' AND b = E'a\\'b' AND c = 1.5e3",
                "SELECT * FROM t WHERE a = ? AND b = ? AND c = ?",
            ),
            (
                "SELECT $$ a 'text' $$, $tag$ $$ $tag$, X'ff', DATE '2026-12-30'",
                "SELECT ?, DATE ?",
            ),
            // A name is no constant, and neither is a word that stands for a value.
            (
                "SELECT \"Created At\", t1.a2 FROM t1 WHERE b IS NOT NULL AND c = true",
                "SELECT \"Created At\", t1.a2 FROM t1 WHERE b IS NOT NULL AND c = true",
            ),
        ] {
            assert_eq!(shape(sql).as_deref(), Some(expected), "{sql}");
        }
    }

    #[test]
    fn a_list_is_one_shape_however_long_it_is() {
        for (sql, expected) in [
            (
                "SELECT * FROM t WHERE a IN (1)",
                "SELECT * FROM t WHERE a IN (?)",
            ),
            (
                "SELECT * FROM t WHERE a IN (1, 2,3 , 4)",
                "SELECT * FROM t WHERE a IN (?)",
            ),
            (
                "SELECT * FROM t WHERE a IN ($1, $2, $3) AND b = ANY(ARRAY['x', 'y'])",
                "SELECT * FROM t WHERE a IN (?) AND b = ANY(ARRAY[?])",
            ),
            (
                "INSERT INTO t (a, b) VALUES (1, 'x')",
                "INSERT INTO t (a, b) VALUES (?)",
            ),
            (
                "INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'y'),($1, $2)",
                "INSERT INTO t (a, b) VALUES (?)",
            ),
            // Only constants are a list: with anything else, it is what was written.
            (
                "SELECT * FROM t WHERE a IN (1, b, 3)",
                "SELECT * FROM t WHERE a IN (?, b, ?)",
            ),
            (
                "INSERT INTO t VALUES (1, now()), (2, now())",
                "INSERT INTO t VALUES (?, now()), (?, now())",
            ),
        ] {
            assert_eq!(shape(sql).as_deref(), Some(expected), "{sql}");
        }
    }

    #[test]
    fn spaces_and_comments_do_not_make_another_shape() {
        let expected = "SELECT a FROM t WHERE b = ?";
        for sql in [
            "SELECT a FROM t WHERE b = 1",
            "  SELECT a\n\tFROM t\n   WHERE b = 2 ;  ",
            "/* request 81c3 */ SELECT a FROM t WHERE b = 3 -- user 12",
            "SELECT a FROM t /* a 'text\" in it */ WHERE b = 'x'",
        ] {
            assert_eq!(shape(sql).as_deref(), Some(expected), "{sql}");
        }
        // A comment between two words is still between them.
        assert_eq!(
            shape("SELECT a/**/FROM t").as_deref(),
            Some("SELECT a FROM t")
        );
    }

    #[test]
    fn what_was_written_another_way_is_another_shape() {
        assert_ne!(shape("select a from t"), shape("SELECT a FROM t"));
        assert_ne!(
            shape("SELECT a FROM t WHERE b=1"),
            shape("SELECT a FROM t WHERE b = 1")
        );
        // The sign is not a part of the number.
        assert_eq!(shape("SELECT a + -1").as_deref(), Some("SELECT a + -?"));
    }

    #[test]
    fn a_prepared_statement_has_the_same_shape() {
        // What the parser changes for itself, such as names in capitals, is not in it.
        for sql in [
            "SELECT Name FROM Users WHERE id = ? AND city IN ('a', 'b')",
            "INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'y') -- two",
            "CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT, name VARCHAR(20))",
            "CREATE BRANCH test FROM main",
            "BEGIN",
        ] {
            let (_, prepared) = crate::sql::Prepared::with_shape(sql).unwrap();
            assert_eq!(Some(prepared), shape(sql), "{sql}");
        }
        assert!(crate::sql::Prepared::with_shape("SELEC 1").is_err());
    }

    #[test]
    fn a_statement_that_cannot_be_read_has_no_shape() {
        assert_eq!(shape("SELECT 'a"), None);
        assert_eq!(shape("SELECT $$ a"), None);
        assert_eq!(shape("").as_deref(), Some(""));
    }
}
