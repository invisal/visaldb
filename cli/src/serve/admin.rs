//! CREATE DATABASE and DROP DATABASE, which are about the server and not about the database
//! that the session uses.

use pgwire::error::PgWireResult;

use super::failure;

pub enum Admin {
    Create(String),
    Drop { name: String, if_exists: bool },
}

/// A part of the statement.
#[derive(PartialEq)]
enum Token {
    /// Without quotes, in lowercase as in PostgreSQL.
    Word(String),
    /// In double quotes, as it is.
    Quoted(String),
    Other(char),
}

impl Admin {
    /// Returns `None` for any other statement.
    pub fn parse(sql: &str) -> Option<PgWireResult<Self>> {
        let sql = sql.trim().trim_end_matches(';');
        let is_word = |token: Option<&Token>, word: &str| matches!(token, Some(Token::Word(found)) if found == word);
        // Before reading the rest, which may have a quote without an end.
        let start: Vec<_> = sql.split_whitespace().take(2).collect();
        let command = match start[..] {
            [first, second] if second.eq_ignore_ascii_case("database") => first.to_uppercase(),
            _ => return None,
        };
        if command != "CREATE" && command != "DROP" {
            return None;
        }
        let Some(tokens) = tokens(sql) else {
            return Some(Err(failure("42601", "invalid SQL: a quote has no end")));
        };
        let mut rest = &tokens[2..];
        let if_exists =
            command == "DROP" && is_word(rest.first(), "if") && is_word(rest.get(1), "exists");
        if if_exists {
            rest = &rest[2..];
        }
        let name = match rest.first() {
            Some(Token::Word(name) | Token::Quoted(name)) => name.clone(),
            _ => {
                let reason = format!("invalid SQL: {command} DATABASE needs a name");
                return Some(Err(failure("42601", reason)));
            }
        };
        // FORCE would also end the sessions of others. Without them, which it still needs, it
        // is the same.
        let force: &[Token] = &[
            Token::Other('('),
            Token::Word("force".into()),
            Token::Other(')'),
        ];
        let after_name = match &rest[1..] {
            [Token::Word(with), others @ ..] if with == "with" && others == force => &[][..],
            others if others == force => &[][..],
            others => others,
        };
        if command == "DROP" && after_name.is_empty() {
            rest = &rest[..1];
        }
        if rest.len() > 1 {
            // Such as WITH OWNER, or IF NOT EXISTS, which PostgreSQL does not have either.
            let reason = format!(
                "not supported: {command} DATABASE with anything after the name. A name with - \
                 needs double quotes"
            );
            return Some(Err(failure("0A000", reason)));
        }
        Some(Ok(match command.as_str() {
            "CREATE" => Self::Create(name),
            _ => Self::Drop { name, if_exists },
        }))
    }

    pub fn command(&self) -> &'static str {
        match self {
            Self::Create(_) => "CREATE DATABASE",
            Self::Drop { .. } => "DROP DATABASE",
        }
    }
}

/// Returns `None` if a quote has no end.
fn tokens(sql: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        if c == '"' {
            let mut name = String::new();
            loop {
                match chars.next()? {
                    // Two of them are one inside the name.
                    '"' if chars.peek() == Some(&'"') => {
                        chars.next();
                        name.push('"');
                    }
                    '"' => break,
                    other => name.push(other),
                }
            }
            tokens.push(Token::Quoted(name));
        } else if c.is_alphanumeric() || c == '_' {
            let mut word = c.to_lowercase().collect::<String>();
            while let Some(&next) = chars.peek() {
                if !(next.is_alphanumeric() || next == '_' || next == '$') {
                    break;
                }
                word.extend(next.to_lowercase());
                chars.next();
            }
            tokens.push(Token::Word(word));
        } else {
            tokens.push(Token::Other(c));
        }
    }
    Some(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(sql: &str) -> Option<Result<String, String>> {
        let result = Admin::parse(sql)?;
        Some(match result {
            Ok(Admin::Create(name)) => Ok(format!("create {name}")),
            Ok(Admin::Drop { name, if_exists }) => Ok(format!("drop {name} {if_exists}")),
            Err(error) => Err(error.to_string()),
        })
    }

    #[test]
    fn names_are_read_as_in_postgresql() {
        for (sql, expected) in [
            ("CREATE DATABASE shop", "create shop"),
            ("create database Shop;", "create shop"),
            ("CREATE DATABASE \"Shop-2\"", "create Shop-2"),
            ("CREATE DATABASE \"a\"\"b\"", "create a\"b"),
            ("DROP DATABASE shop", "drop shop false"),
            ("DROP DATABASE IF EXISTS shop ;", "drop shop true"),
            ("drop  database  if  exists  \"if\"", "drop if true"),
            (
                "DROP DATABASE IF EXISTS \"a-b\" WITH (FORCE)",
                "drop a-b true",
            ),
            ("DROP DATABASE shop (force)", "drop shop false"),
        ] {
            assert_eq!(parsed(sql), Some(Ok(expected.to_owned())), "{sql}");
        }
    }

    #[test]
    fn other_statements_are_not_these() {
        for sql in [
            "CREATE TABLE database (a INT)",
            "DROP TABLE database",
            "CREATE BRANCH database FROM main",
            "SELECT 'CREATE DATABASE x'",
            "CREATE",
        ] {
            assert!(parsed(sql).is_none(), "{sql}");
        }
    }

    #[test]
    fn what_is_not_supported_is_refused() {
        for (sql, reason) in [
            ("CREATE DATABASE", "needs a name"),
            (
                "CREATE DATABASE shop WITH OWNER app",
                "anything after the name",
            ),
            (
                "CREATE DATABASE IF NOT EXISTS shop",
                "anything after the name",
            ),
            ("CREATE DATABASE my-shop", "double quotes"),
            (
                "DROP DATABASE shop WITH (FORCE, OTHER)",
                "anything after the name",
            ),
            (
                "CREATE DATABASE shop WITH (FORCE)",
                "anything after the name",
            ),
            ("DROP DATABASE IF EXISTS", "needs a name"),
            ("CREATE DATABASE \"shop", "a quote has no end"),
        ] {
            let found = parsed(sql).unwrap().unwrap_err();
            assert!(found.contains(reason), "{sql}: {found}");
        }
    }
}
