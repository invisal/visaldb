//! Renames in the SQL texts that a table keeps: its checks, and the expressions and conditions
//! of its indexes. They can only use the columns of their table, so each name in them that is
//! not a function is a column, or the table before a column.

use sqlparser::{
    dialect::PostgreSqlDialect,
    tokenizer::{Token, Tokenizer, Word},
};

use crate::{Error, Result};

/// What gets another name.
#[derive(Clone, Copy)]
pub(crate) enum Renamed<'a> {
    Column { old: &'a str, new: &'a str },
    Table { old: &'a str, new: &'a str },
}

/// Returns the text with the new name in place of the old one.
pub(crate) fn rename(text: &str, renamed: Renamed<'_>) -> Result<String> {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, text).tokenize();
    let mut tokens = tokens.map_err(|error| Error::Syntax(error.to_string()))?;
    let (old, new) = match renamed {
        Renamed::Column { old, new } | Renamed::Table { old, new } => (old, new),
    };
    for position in 0..tokens.len() {
        let Token::Word(word) = &tokens[position] else {
            continue;
        };
        if !word.value.eq_ignore_ascii_case(old) {
            continue;
        }
        let next = tokens[position + 1..].iter();
        let mut next = next.filter(|token| !matches!(token, Token::Whitespace(_)));
        let before_period = |token: Option<&Token>| matches!(token, Some(Token::Period));
        let previous = tokens[..position].iter().rev();
        let mut previous = previous.filter(|token| !matches!(token, Token::Whitespace(_)));
        let is_wanted = match renamed {
            // Not a function, and not a table: `lower(name)`, `t.name`.
            Renamed::Column { .. } => {
                let after = next.next();
                !matches!(after, Some(Token::LParen)) && !before_period(after)
            }
            Renamed::Table { .. } => before_period(next.next()) && !before_period(previous.next()),
        };
        if is_wanted {
            tokens[position] = Token::Word(word_for(new));
        }
    }
    Ok(tokens.iter().map(ToString::to_string).collect())
}

/// Words that PostgreSQL does not take as names without quotes.
const RESERVED: &[&str] = &[
    "ALL",
    "ANALYSE",
    "ANALYZE",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "ASYMMETRIC",
    "BOTH",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "CONSTRAINT",
    "CREATE",
    "CURRENT_CATALOG",
    "CURRENT_DATE",
    "CURRENT_ROLE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "DEFAULT",
    "DEFERRABLE",
    "DESC",
    "DISTINCT",
    "DO",
    "ELSE",
    "END",
    "EXCEPT",
    "FALSE",
    "FETCH",
    "FOR",
    "FOREIGN",
    "FROM",
    "GRANT",
    "GROUP",
    "HAVING",
    "IN",
    "INITIALLY",
    "INTERSECT",
    "INTO",
    "LATERAL",
    "LEADING",
    "LIMIT",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "NOT",
    "NULL",
    "OFFSET",
    "ON",
    "ONLY",
    "OR",
    "ORDER",
    "PLACING",
    "PRIMARY",
    "REFERENCES",
    "RETURNING",
    "SELECT",
    "SESSION_USER",
    "SOME",
    "SYMMETRIC",
    "SYSTEM_USER",
    "TABLE",
    "THEN",
    "TO",
    "TRAILING",
    "TRUE",
    "UNION",
    "UNIQUE",
    "USER",
    "USING",
    "VARIADIC",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "IS",
    "LIKE",
    "ILIKE",
    "BETWEEN",
    "JOIN",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "CROSS",
    "FULL",
    "NATURAL",
];

/// A name as SQL has it, in quotes unless it does not need them.
fn word_for(name: &str) -> Word {
    let is_plain = name.starts_with(|first: char| first.is_ascii_lowercase() || first == '_')
        && name
            .chars()
            .all(|each| each.is_ascii_lowercase() || each.is_ascii_digit() || each == '_')
        && !RESERVED.contains(&name.to_ascii_uppercase().as_str());
    Word {
        value: name.to_owned(),
        quote_style: (!is_plain).then_some('"'),
        keyword: sqlparser::keywords::Keyword::NoKeyword,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(text: &str, old: &str, new: &str) -> String {
        rename(text, Renamed::Column { old, new }).unwrap()
    }

    #[test]
    fn renames_columns_but_not_functions_or_tables() {
        assert_eq!(column("price >= 0", "price", "cost"), "cost >= 0");
        assert_eq!(column("lower(lower)", "lower", "name"), "lower(name)");
        assert_eq!(column("t.a + a", "a", "b"), "t.b + b");
        assert_eq!(column("\"Price\" > 1", "price", "Cost"), "\"Cost\" > 1");
        assert_eq!(column("name <> 'name'", "name", "title"), "title <> 'name'");
        assert_eq!(column("a > 1", "a", "select"), "\"select\" > 1");
    }

    #[test]
    fn renames_the_table_before_a_column() {
        let renamed = Renamed::Table {
            old: "t",
            new: "items",
        };
        assert_eq!(rename("t.a > t", renamed).unwrap(), "items.a > t");
    }
}
