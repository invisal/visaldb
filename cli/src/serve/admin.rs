//! Statements about the server and not about the database that the session uses: CREATE
//! DATABASE and DROP DATABASE, and those about its users.
//!
//! ```sql
//! CREATE ROLE ana LOGIN PASSWORD '...';
//! GRANT reader ON DATABASE shop TO ana;
//! GRANT editor ON ALL DATABASES TO ana;
//! GRANT admin TO ana;
//! ```
//!
//! The levels are ours. PostgreSQL has privileges for each table, which we do not. Those are
//! refused, as a REVOKE that does nothing is dangerous.

use pgwire::error::PgWireResult;
use visaldb::sql::pg::Level;

use super::{failure, roles::level_of};

pub enum Admin {
    Create(String),
    Drop { name: String, if_exists: bool },
    Role(RoleStatement),
}

pub enum RoleStatement {
    Create {
        name: String,
        password: String,
        is_admin: bool,
    },
    Alter {
        name: String,
        password: Option<String>,
        is_admin: Option<bool>,
    },
    Drop {
        names: Vec<String>,
        if_exists: bool,
    },
    /// GRANT, or REVOKE if `gives` is false.
    Grant {
        gives: bool,
        what: Grant,
        names: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Grant {
    /// Of the whole server.
    Admin,
    Everywhere(Level),
    Databases(Vec<String>, Level),
}

/// A part of the statement.
#[derive(PartialEq)]
enum Token {
    /// Without quotes, in lowercase as in PostgreSQL.
    Word(String),
    /// In double quotes, as it is.
    Quoted(String),
    /// In single quotes.
    Text(String),
    Other(char),
}

impl Admin {
    /// Returns `None` for any other statement.
    pub fn parse(sql: &str) -> Option<PgWireResult<Self>> {
        let sql = without_comments(sql).trim_end().trim_end_matches(';');
        let is_word = |token: Option<&Token>, word: &str| matches!(token, Some(Token::Word(found)) if found == word);
        // Before reading the rest, which may have a quote without an end.
        let start: Vec<_> = sql.split_whitespace().take(2).collect();
        if let Some(kind) = RoleStatement::kind(&start) {
            let Some(tokens) = tokens(sql) else {
                return Some(Err(failure("42601", "invalid SQL: a quote has no end")));
            };
            let statement = RoleStatement::parse(kind, &tokens);
            return Some(statement.map(Self::Role));
        }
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
            Self::Role(RoleStatement::Create { .. }) => "CREATE ROLE",
            Self::Role(RoleStatement::Alter { .. }) => "ALTER ROLE",
            Self::Role(RoleStatement::Drop { .. }) => "DROP ROLE",
            Self::Role(RoleStatement::Grant { gives: true, .. }) => "GRANT",
            Self::Role(RoleStatement::Grant { .. }) => "REVOKE",
        }
    }
}

/// What others may see of a statement: not the password that a role gets.
pub fn without_password(sql: &str) -> &str {
    let start: Vec<_> = without_comments(sql).split_whitespace().take(2).collect();
    match RoleStatement::kind(&start) {
        Some("CREATE") => "CREATE ROLE ...",
        Some("ALTER") => "ALTER ROLE ...",
        _ => sql,
    }
}

/// Without the comments and spaces in front of a statement.
fn without_comments(sql: &str) -> &str {
    let mut rest = sql.trim_start();
    loop {
        let end = match rest {
            _ if rest.starts_with("--") => rest.find('\n'),
            _ if rest.starts_with("/*") => rest.find("*/").map(|end| end + 2),
            _ => return rest,
        };
        rest = end.map_or("", |end| &rest[end..]).trim_start();
    }
}

/// Reads the tokens of a statement one after another.
struct Words<'a>(&'a [Token]);

impl Words<'_> {
    fn take(&mut self, word: &str) -> bool {
        let is_it = matches!(self.0.first(), Some(Token::Word(found)) if found == word);
        if is_it {
            self.0 = &self.0[1..];
        }
        is_it
    }

    fn take_all(&mut self, words: &[&str]) -> bool {
        let before = self.0;
        let has_all = words.iter().all(|word| self.take(word));
        if !has_all {
            self.0 = before;
        }
        has_all
    }

    fn name(&mut self, what: &str) -> PgWireResult<String> {
        match self.0.split_first() {
            Some((Token::Word(name) | Token::Quoted(name), rest)) => {
                self.0 = rest;
                Ok(name.clone())
            }
            _ => Err(failure("42601", format!("invalid SQL: expected {what}"))),
        }
    }

    /// One or more, with commas in between.
    fn names(&mut self, what: &str) -> PgWireResult<Vec<String>> {
        let mut names = vec![self.name(what)?];
        while self.0.first() == Some(&Token::Other(',')) {
            self.0 = &self.0[1..];
            names.push(self.name(what)?);
        }
        Ok(names)
    }

    fn end(&self, command: &str) -> PgWireResult<()> {
        match self.0.is_empty() {
            true => Ok(()),
            false => {
                let reason = format!("not supported: this {command}, from {}", self.0[0]);
                Err(failure("0A000", reason))
            }
        }
    }
}

const ROLE_NAME: &str = "the name of a role";

impl RoleStatement {
    /// The first word of the statement, if it is one of these.
    fn kind(start: &[&str]) -> Option<&'static str> {
        let first = start.first()?;
        let is_role = start.get(1).is_some_and(|second| {
            second.eq_ignore_ascii_case("role") || second.eq_ignore_ascii_case("user")
        });
        let kinds = ["CREATE", "ALTER", "DROP", "GRANT", "REVOKE"].into_iter();
        let mut kinds = kinds.filter(|kind| is_role || matches!(*kind, "GRANT" | "REVOKE"));
        kinds.find(|kind| first.eq_ignore_ascii_case(kind))
    }

    fn parse(kind: &str, tokens: &[Token]) -> PgWireResult<Self> {
        if matches!(kind, "GRANT" | "REVOKE") {
            return Self::grant(kind == "GRANT", Words(&tokens[1..]));
        }
        // CREATE USER is CREATE ROLE with LOGIN.
        let mut can_login = tokens[1] == Token::Word("user".into());
        let mut words = Words(&tokens[2..]);
        if kind == "DROP" {
            let if_exists = words.take_all(&["if", "exists"]);
            let names = words.names(ROLE_NAME)?;
            words.end("DROP ROLE")?;
            return Ok(Self::Drop { names, if_exists });
        }
        let name = words.name(ROLE_NAME)?;
        words.take("with");
        let (mut password, mut is_admin) = (None, None);
        while !words.0.is_empty() {
            if words.take("login") {
                can_login = true;
            } else if words.take("superuser") {
                is_admin = Some(true);
            } else if words.take("nosuperuser") {
                is_admin = Some(false);
            } else if words.take_all(&["encrypted", "password"]) || words.take("password") {
                let Some((Token::Text(text), rest)) = words.0.split_first() else {
                    let reason = "invalid SQL: expected a password in single quotes";
                    return Err(failure("42601", reason));
                };
                words.0 = rest;
                password = Some(text.clone());
            } else if [
                "inherit",
                "nocreatedb",
                "nocreaterole",
                "noreplication",
                "nobypassrls",
            ]
            .iter()
            .any(|word| words.take(word))
            {
                // It is so anyway.
            } else {
                words.end(match kind {
                    "CREATE" => "CREATE ROLE",
                    _ => "ALTER ROLE",
                })?;
            }
        }
        if kind == "ALTER" {
            return Ok(Self::Alter {
                name,
                password,
                is_admin,
            });
        }
        let Some(password) = password.filter(|_| can_login) else {
            let reason = "not supported: a role that cannot log in, as there are no groups: \
                          CREATE ROLE name LOGIN PASSWORD '...'";
            return Err(failure("0A000", reason));
        };
        Ok(Self::Create {
            name,
            password,
            is_admin: is_admin == Some(true),
        })
    }

    fn grant(gives: bool, mut words: Words<'_>) -> PgWireResult<Self> {
        let (command, to) = match gives {
            true => ("GRANT", "to"),
            false => ("REVOKE", "from"),
        };
        let unknown = || {
            let to = to.to_uppercase();
            let reason = format!(
                "not supported: this {command}. There are levels, and no privileges of tables: \
                 {command} reader|editor ON DATABASE name {to} role, {command} reader|editor \
                 ON ALL DATABASES {to} role, or {command} admin {to} role"
            );
            Err(failure("0A000", reason))
        };
        let what = if words.take("admin") {
            Grant::Admin
        } else {
            let level = match words.0.first() {
                Some(Token::Word(word)) => level_of(word),
                _ => None,
            };
            let Some(level) = level else {
                return unknown();
            };
            words.0 = &words.0[1..];
            if words.take_all(&["on", "all", "databases"]) {
                Grant::Everywhere(level)
            } else if words.take_all(&["on", "database"]) {
                Grant::Databases(words.names("the name of a database")?, level)
            } else {
                return unknown();
            }
        };
        if !words.take(to) {
            return unknown();
        }
        if words.0.first() == Some(&Token::Word("public".into())) {
            let reason = format!("not supported: {command} for PUBLIC, so name each role");
            return Err(failure("0A000", reason));
        }
        let names = words.names(ROLE_NAME)?;
        words.end(command)?;
        Ok(Self::Grant { gives, what, names })
    }
}

impl std::fmt::Display for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Word(word) => f.write_str(&word.to_uppercase()),
            Self::Quoted(name) => write!(f, "{name:?}"),
            // It may be a password.
            Self::Text(_) => f.write_str("the text"),
            Self::Other(other) => write!(f, "{other}"),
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
        if c == '-' && chars.peek() == Some(&'-') {
            // A comment.
            chars.by_ref().find(|c| *c == '\n');
        } else if c == '"' || c == '\'' {
            let mut text = String::new();
            loop {
                match chars.next()? {
                    // Two of them are one inside.
                    quote if quote == c && chars.peek() == Some(&c) => {
                        chars.next();
                        text.push(c);
                    }
                    quote if quote == c => break,
                    other => text.push(other),
                }
            }
            tokens.push(match c {
                '"' => Token::Quoted(text),
                _ => Token::Text(text),
            });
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
            Ok(Admin::Role(statement)) => Ok(match statement {
                RoleStatement::Create {
                    name,
                    password,
                    is_admin,
                } => format!("create role {name} {password} {is_admin}"),
                RoleStatement::Alter {
                    name,
                    password,
                    is_admin,
                } => format!("alter role {name} {password:?} {is_admin:?}"),
                RoleStatement::Drop { names, if_exists } => {
                    format!("drop role {names:?} {if_exists}")
                }
                RoleStatement::Grant { gives, what, names } => {
                    format!("{gives} {what:?} {names:?}")
                }
            }),
            Err(error) => Err(error.to_string()),
        })
    }

    #[test]
    fn statements_about_roles_are_read() {
        for (sql, expected) in [
            (
                "CREATE ROLE ana LOGIN PASSWORD 'it''s'",
                "create role ana it's false",
            ),
            (
                "-- the first\ncreate user \"Ana B\" with encrypted password 'x' superuser;",
                "create role Ana B x true",
            ),
            (
                "ALTER USER ana PASSWORD 'y'",
                "alter role ana Some(\"y\") None",
            ),
            (
                "ALTER ROLE ana NOSUPERUSER",
                "alter role ana None Some(false)",
            ),
            ("DROP ROLE IF EXISTS a, b", "drop role [\"a\", \"b\"] true"),
            ("GRANT admin TO ana", "true Admin [\"ana\"]"),
            (
                "GRANT reader ON DATABASE shop, \"my-blog\" TO ana, ben",
                "true Databases([\"shop\", \"my-blog\"], Reader) [\"ana\", \"ben\"]",
            ),
            (
                "REVOKE editor ON ALL DATABASES FROM ana -- done",
                "false Everywhere(Editor) [\"ana\"]",
            ),
        ] {
            assert_eq!(parsed(sql), Some(Ok(expected.to_owned())), "{sql}");
        }
    }

    #[test]
    fn roles_cannot_do_what_postgresql_has_more() {
        for (sql, reason) in [
            ("CREATE ROLE staff", "no groups"),
            ("CREATE USER ana", "no groups"),
            ("CREATE ROLE ana LOGIN PASSWORD secret", "in single quotes"),
            ("CREATE ROLE ana LOGIN PASSWORD 'x", "a quote has no end"),
            (
                "CREATE ROLE ana LOGIN PASSWORD 'x' VALID UNTIL '2030-01-01'",
                "from VALID",
            ),
            ("ALTER ROLE ana SET search_path TO x", "from SET"),
            ("GRANT SELECT ON t TO ana", "GRANT reader|editor"),
            ("GRANT ALL ON DATABASE shop TO ana", "GRANT reader|editor"),
            (
                "GRANT CONNECT ON DATABASE shop TO ana",
                "GRANT reader|editor",
            ),
            ("GRANT reader TO ana", "ON ALL DATABASES TO role"),
            ("GRANT reader ON DATABASE shop FROM ana", "not supported"),
            ("REVOKE ALL ON t FROM ana", "REVOKE reader|editor"),
            ("GRANT reader ON DATABASE shop TO PUBLIC", "name each role"),
            ("GRANT admin TO ana WITH GRANT OPTION", "from WITH"),
        ] {
            let found = parsed(sql).unwrap().unwrap_err();
            assert!(found.contains(reason), "{sql}: {found}");
        }
    }

    #[test]
    fn passwords_are_not_shown() {
        for sql in [
            "CREATE ROLE a LOGIN PASSWORD 'secret'",
            "/* x */ alter  user a password 'secret'",
        ] {
            assert!(!without_password(sql).contains("secret"), "{sql}");
        }
        assert_eq!(without_password("SELECT 1"), "SELECT 1");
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
