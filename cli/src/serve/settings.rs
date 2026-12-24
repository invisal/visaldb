//! Statements about the connection and not the data, above all for the settings of
//! PostgreSQL. Clients change some when they connect, so those statements have to work. But a value that would need us to do something else is an error.

use std::{collections::HashMap, time::Duration};

use pgwire::error::PgWireResult;
use visaldb::{relational::Type, sql::Description};

use super::failure;

/// How long a statement may take. 0 is without a limit.
pub const STATEMENT_TIMEOUT: &str = "statement_timeout";

/// The units of a time, in milliseconds, from the largest.
const UNITS: &[(&str, u64)] = &[
    ("d", 24 * 60 * 60 * 1000),
    ("h", 60 * 60 * 1000),
    ("min", 60 * 1000),
    ("s", 1000),
    ("ms", 1),
];

/// Transactions are always serializable, which is more than any other level asks for.
const ISOLATION: &str = "transaction_isolation";

const LEVELS: &[&str] = &[
    "serializable",
    "repeatable read",
    "read committed",
    "read uncommitted",
];

/// The name, the value at the start, and the values that it can have. With no values, it
/// can have any, as it changes nothing here.
const KNOWN: &[(&str, &str, &[&str])] = &[
    ("application_name", "", &[]),
    // Those of triggers are always checked. Tablespaces do not exist here.
    ("check_function_bodies", "on", &[]),
    ("client_encoding", "UTF8", &["utf8", "utf-8", "unicode"]),
    ("client_min_messages", "notice", &[]),
    ("datestyle", "ISO, MDY", &[]),
    ("default_table_access_method", "heap", &["heap"]),
    ("default_tablespace", "", &[""]),
    // PostgreSQL 12 removed it, but older dumps still have it.
    ("default_with_oids", "off", &["off", "false"]),
    ("intervalstyle", "postgres", &[]),
    ("timezone", "UTC", &[]),
    ("default_transaction_isolation", "serializable", LEVELS),
    ("default_transaction_read_only", "off", &["off", "false"]),
    // Any of these means that a number can be read back without losing anything.
    ("extra_float_digits", "1", &["1", "2", "3"]),
    ("idle_in_transaction_session_timeout", "0", &["0"]),
    ("lock_timeout", "0", &["0"]),
    ("row_security", "on", &[]),
    (STATEMENT_TIMEOUT, "0", &[]),
    ("transaction_timeout", "0", &["0"]),
    // PostgreSQL has no default schema with "". Names without one then mean `public` here.
    (
        "search_path",
        "public",
        // DBeaver sets the second, from what `pg_settings` says.
        &[
            "public",
            "",
            "$user, public",
            "public, $user",
            "public, pg_catalog",
            "pg_catalog, public",
        ],
    ),
    ("standard_conforming_strings", "on", &["on", "true"]),
    ("xmloption", "content", &["content"]),
    ("synchronous_commit", "on", &["on", "true"]),
    (ISOLATION, "serializable", LEVELS),
];

/// The settings that a client has changed.
#[derive(Default)]
pub struct Settings(HashMap<&'static str, String>);

#[derive(Debug, PartialEq)]
pub enum Request {
    Set(&'static str, String),
    Show(&'static str),
    /// Like `Set`, but as a function, so it returns the value.
    SetConfig(&'static str, String),
    /// Forget the prepared statement with this name, or all of them.
    Deallocate(Option<String>),
    /// `pg_advisory_lock(key)`, or with `wait` false `pg_try_advisory_lock(key)`.
    Lock {
        key: i64,
        wait: bool,
    },
    /// `pg_advisory_unlock(key)`, or `pg_advisory_unlock_all()`.
    Unlock(Option<i64>),
}

impl Settings {
    pub fn statement_timeout(&self) -> Option<Duration> {
        // Most clients never set it.
        let limit = milliseconds(self.0.get(STATEMENT_TIMEOUT)?)?;
        (limit > 0).then(|| Duration::from_millis(limit))
    }

    pub fn get(&self, name: &str) -> String {
        let start = KNOWN.iter().find(|known| known.0 == name);
        let start = start.map_or("", |known| known.1);
        self.0.get(name).map_or(start, String::as_str).to_owned()
    }

    pub fn set(&mut self, name: &'static str, value: &str) {
        // Others are only other words for what is so already.
        if KNOWN
            .iter()
            .any(|known| known.0 == name && known.2.is_empty())
        {
            self.0.insert(name, value.to_owned());
        }
    }
}

impl Request {
    /// Returns `None` if this is another statement.
    pub fn parse(sql: &str) -> Option<PgWireResult<Self>> {
        let sql = sql.trim_end().trim_end_matches(';');
        let first = sql.split(|c: char| !c.is_ascii_alphabetic()).next()?;
        if sql[first.len()..].trim().eq_ignore_ascii_case("branches") {
            // SHOW BRANCHES is about the data.
            return None;
        }
        let read = match first.to_ascii_uppercase().as_str() {
            "SET" => set,
            "SHOW" => show,
            "SELECT" => return advisory_lock(sql).or_else(|| set_config(sql)),
            "DEALLOCATE" => deallocate,
            _ => return None,
        };
        let Some(words) = words(&sql[first.len()..]) else {
            return Some(Err(failure("42601", "invalid SQL: a quote has no end")));
        };
        Some(read(&words.iter().map(String::as_str).collect::<Vec<_>>()))
    }

    /// The name of the only column of the result.
    fn column(&self) -> &'static str {
        match self {
            Request::Show(name) => name,
            Request::Lock { wait: true, .. } => "pg_advisory_lock",
            Request::Lock { wait: false, .. } => "pg_try_advisory_lock",
            Request::Unlock(Some(_)) => "pg_advisory_unlock",
            Request::Unlock(None) => "pg_advisory_unlock_all",
            _ => "set_config",
        }
    }

    pub fn describe(&self) -> Description {
        let value_type = match self {
            Request::Set(..) | Request::Deallocate(_) => return Description::default(),
            Request::Lock { wait: false, .. } | Request::Unlock(Some(_)) => Type::Boolean,
            // Those that return nothing, which is shown as an empty text.
            Request::Show(_)
            | Request::SetConfig(..)
            | Request::Lock { .. }
            | Request::Unlock(_) => Type::Text,
        };
        Description {
            columns: vec![self.column().to_owned()],
            types: vec![Some(value_type)],
            ..Description::default()
        }
    }
}

/// Reads `SELECT pg_advisory_lock(1)` and the others for advisory locks, with a number as
/// the key. Returns `None` for any other.
fn advisory_lock(sql: &str) -> Option<PgWireResult<Request>> {
    let call = sql["SELECT".len()..].trim();
    let call = match call.split_at_checked("pg_catalog.".len()) {
        Some((schema, rest)) if schema.eq_ignore_ascii_case("pg_catalog.") => rest,
        _ => call,
    };
    let (name, arguments) = call.split_once('(')?;
    let argument = arguments.strip_suffix(')')?.trim();
    let key = || argument.parse::<i64>().ok();
    Some(Ok(match name.trim().to_ascii_lowercase().as_str() {
        "pg_advisory_lock" => Request::Lock {
            key: key()?,
            wait: true,
        },
        "pg_try_advisory_lock" => Request::Lock {
            key: key()?,
            wait: false,
        },
        "pg_advisory_unlock" => Request::Unlock(Some(key()?)),
        "pg_advisory_unlock_all" if argument.is_empty() => Request::Unlock(None),
        _ => return None,
    }))
}

/// Reads the SELECT with which every file of `pg_dump` begins. Returns `None` for any other.
fn set_config(sql: &str) -> Option<PgWireResult<Request>> {
    const CALL: &str = "set_config(";

    let call = sql["SELECT".len()..].trim();
    let call = match call.split_at_checked("pg_catalog.".len()) {
        Some((schema, rest)) if schema.eq_ignore_ascii_case("pg_catalog.") => rest,
        _ => call,
    };
    let (start, arguments) = call.split_at_checked(CALL.len())?;
    if !start.eq_ignore_ascii_case(CALL) {
        return None;
    }
    let words = words(arguments.strip_suffix(')')?)?;
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let [name, ",", value, ",", is_local] = words[..] else {
        return None;
    };
    if !is_local.eq_ignore_ascii_case("false") {
        let reason = "not supported: set_config for one transaction";
        return Some(Err(failure("0A000", reason)));
    }
    Some(set(&[name, "=", value]).map(|request| match request {
        Request::Set(name, value) => Request::SetConfig(name, value),
        other => other,
    }))
}

fn set(words: &[&str]) -> PgWireResult<Request> {
    if let Some(modes) = after(words, "SESSION CHARACTERISTICS AS TRANSACTION") {
        return isolation("default_transaction_isolation", modes);
    }
    if let Some(modes) = after(words, "TRANSACTION") {
        return isolation(ISOLATION, modes);
    }
    if let Some([.., when]) = after(words, "CONSTRAINTS")
        && ["IMMEDIATE", "DEFERRED"].contains(&when.to_ascii_uppercase().as_str())
    {
        // Every constraint is checked at the end of each statement anyway.
        return Ok(Request::Set("constraints", when.to_ascii_lowercase()));
    }
    let words = after(words, "SESSION").unwrap_or(words);
    if after(words, "LOCAL").is_some() {
        return Err(failure("0A000", "not supported: SET LOCAL"));
    }
    let (name, value) = if let Some(value) = after(words, "TIME ZONE") {
        ("timezone", value)
    } else if let Some(value) = after(words, "NAMES") {
        ("client_encoding", value)
    } else {
        match words {
            [name, sign, value @ ..] if *sign == "=" || sign.eq_ignore_ascii_case("TO") => {
                (*name, value)
            }
            _ => return Err(failure("42601", "invalid SQL: expected SET name = value")),
        }
    };
    let (name, start, values) = find(name)?;
    let value = match value {
        [] => return Err(failure("42601", "invalid SQL: SET needs a value")),
        [value] if value.eq_ignore_ascii_case("DEFAULT") => start.to_owned(),
        value => value.join(" ").replace(" , ", ", "),
    };
    let is_same = |each: &&str| each.eq_ignore_ascii_case(&value);
    if !values.is_empty() && !values.iter().any(is_same) && !is_same(&start) {
        return Err(failure("0A000", format!("not supported: {name} = {value}")));
    }
    let value = match name {
        STATEMENT_TIMEOUT => duration(name, &value)?,
        _ => value,
    };
    Ok(Request::Set(name, value))
}

/// Reads a time such as `1500`, in milliseconds, or `2s`, and writes it as PostgreSQL does.
pub fn duration(name: &str, value: &str) -> PgWireResult<String> {
    // As much as PostgreSQL has.
    let time = milliseconds(value).filter(|time| *time <= i32::MAX as u64);
    let time = time.ok_or_else(|| {
        let reason = format!("invalid value for {name}: {value:?}, which needs a time such as 5s");
        failure("22023", reason)
    })?;
    if time == 0 {
        return Ok("0".to_owned());
    }
    let unit = UNITS.iter().find(|(_, each)| time.is_multiple_of(*each));
    let (unit, each) = unit.expect("all are a multiple of 1 ms");
    Ok(format!("{}{unit}", time / each))
}

fn milliseconds(value: &str) -> Option<u64> {
    let value = value.trim();
    let end = value.find(|c: char| !c.is_ascii_digit());
    let (number, unit) = value.split_at(end.unwrap_or(value.len()));
    let unit = match unit.trim() {
        "" => 1,
        unit => UNITS.iter().find(|(name, _)| *name == unit)?.1,
    };
    number.parse::<u64>().ok()?.checked_mul(unit)
}

fn isolation(name: &'static str, modes: &[&str]) -> PgWireResult<Request> {
    let mode = modes.join(" ").to_ascii_lowercase();
    let level = mode.strip_prefix("isolation level ");
    match level.filter(|level| LEVELS.contains(level)) {
        Some(level) => Ok(Request::Set(name, level.to_owned())),
        None if mode == "read write" => Ok(Request::Set(name, "serializable".to_owned())),
        None => Err(failure(
            "0A000",
            format!("not supported: TRANSACTION {mode}"),
        )),
    }
}

fn show(words: &[&str]) -> PgWireResult<Request> {
    let name = match words {
        [name] => name,
        _ if after(words, "TRANSACTION ISOLATION LEVEL") == Some(&[]) => ISOLATION,
        _ if after(words, "TIME ZONE") == Some(&[]) => "timezone",
        _ => return Err(failure("42601", "invalid SQL: expected SHOW name")),
    };
    Ok(Request::Show(find(name)?.0))
}

fn deallocate(words: &[&str]) -> PgWireResult<Request> {
    match after(words, "PREPARE").unwrap_or(words) {
        [all] if all.eq_ignore_ascii_case("ALL") => Ok(Request::Deallocate(None)),
        [name] => Ok(Request::Deallocate(Some((*name).to_owned()))),
        _ => Err(failure("42601", "invalid SQL: expected DEALLOCATE name")),
    }
}

fn find(name: &str) -> PgWireResult<(&'static str, &'static str, &'static [&'static str])> {
    let found = KNOWN
        .iter()
        .find(|known| known.0.eq_ignore_ascii_case(name));
    found
        .copied()
        .ok_or_else(|| failure("42704", format!("setting {name:?} not found")))
}

/// Returns the words that come after these, if it starts with them.
fn after<'a, 'b>(words: &'a [&'b str], start: &str) -> Option<&'a [&'b str]> {
    let mut rest = words;
    for expected in start.split(' ') {
        let (word, after) = rest.split_first()?;
        if !word.eq_ignore_ascii_case(expected) {
            return None;
        }
        rest = after;
    }
    Some(rest)
}

/// Splits at spaces, and around `=` and `,`. Returns `None` if a quote has no end.
fn words(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        let length = match first {
            '=' | ',' => 1,
            '\'' | '"' => {
                let mut word = String::new();
                rest = &rest[1..];
                loop {
                    let (part, after) = rest.split_once(first)?;
                    word += part;
                    rest = after;
                    // Two of them are one inside the text.
                    match rest.strip_prefix(first) {
                        Some(after) => rest = after,
                        None => break,
                    }
                    word.push(first);
                }
                words.push(word);
                0
            }
            _ => {
                let is_end = |c: char| c.is_whitespace() || "=,'\"".contains(c);
                rest.find(is_end).unwrap_or(rest.len())
            }
        };
        if length > 0 {
            words.push(rest[..length].to_owned());
        }
        rest = rest[length..].trim_start();
    }
    Some(words)
}

#[cfg(test)]
mod tests {
    use pgwire::error::ErrorInfo;

    use super::*;

    fn code(sql: &str) -> String {
        let error = Request::parse(sql).expect(sql).expect_err(sql);
        ErrorInfo::from(error).code
    }

    #[test]
    fn reads_what_clients_send() {
        for (sql, name, value) in [
            ("SET extra_float_digits = 3", "extra_float_digits", "3"),
            (
                "set session Application_Name='it''s = me'",
                "application_name",
                "it's = me",
            ),
            ("SET application_name TO ''", "application_name", ""),
            ("SET client_encoding TO 'UTF8';", "client_encoding", "UTF8"),
            ("SET NAMES 'utf8'", "client_encoding", "utf8"),
            ("SET DateStyle=ISO, DMY", "datestyle", "ISO, DMY"),
            ("SET default_tablespace = ''", "default_tablespace", ""),
            (
                "SET default_with_oids = false",
                "default_with_oids",
                "false",
            ),
            (
                "SET TIME ZONE 'Asia/Phnom_Penh'",
                "timezone",
                "Asia/Phnom_Penh",
            ),
            ("SET search_path = DEFAULT", "search_path", "public"),
            (
                "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
                "default_transaction_isolation",
                "read committed",
            ),
            (
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                ISOLATION,
                "serializable",
            ),
            // Django, which makes deferred foreign keys. All are checked at once anyway.
            ("SET CONSTRAINTS ALL IMMEDIATE", "constraints", "immediate"),
            ("SET CONSTRAINTS a, b DEFERRED", "constraints", "deferred"),
        ] {
            let found = Request::parse(sql).unwrap().unwrap();
            assert_eq!(found, Request::Set(name, value.to_owned()), "{sql}");
        }
        for (sql, name) in [
            ("SHOW TRANSACTION ISOLATION LEVEL", ISOLATION),
            ("show timezone", "timezone"),
        ] {
            assert_eq!(Request::parse(sql).unwrap().unwrap(), Request::Show(name));
        }
        let first = "SELECT pg_catalog.set_config('search_path', '', false);";
        let found = Request::parse(first).unwrap().unwrap();
        assert_eq!(found, Request::SetConfig("search_path", String::new()));
        let found = Request::parse("SELECT set_config('TimeZone', 'UTC', false)");
        assert_eq!(
            found.unwrap().unwrap(),
            Request::SetConfig("timezone", "UTC".into())
        );
        for (sql, name) in [
            ("DEALLOCATE ALL", None),
            ("DEALLOCATE PREPARE \"a b\"", Some("a b".to_owned())),
        ] {
            let found = Request::parse(sql).unwrap().unwrap();
            assert_eq!(found, Request::Deallocate(name));
        }
        for other in [
            "SELECT 1",
            "SELECT",
            "SELECT 'ស ស ស ស ស ស ស ស ស ស'",
            "SETTLE",
            "",
            "ស",
        ] {
            assert!(Request::parse(other).is_none(), "{other}");
        }
    }

    #[test]
    fn nothing_is_ignored() {
        for (sql, expected) in [
            ("SET missing = 1", "42704"),
            ("SHOW missing", "42704"),
            ("SET client_encoding = 'LATIN1'", "0A000"),
            ("SET lock_timeout = 100", "0A000"),
            ("SET statement_timeout = soon", "22023"),
            ("SET statement_timeout = -1", "22023"),
            ("SET statement_timeout = '5 parsecs'", "22023"),
            ("SET statement_timeout = '25d'", "22023"),
            ("SET synchronous_commit = off", "0A000"),
            ("SET default_tablespace = fast", "0A000"),
            ("SET default_with_oids = true", "0A000"),
            ("SET LOCAL application_name = 'a'", "0A000"),
            (
                "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY",
                "0A000",
            ),
            ("SET", "42601"),
            ("SET application_name =", "42601"),
            ("SET application_name = 'a", "42601"),
            ("SHOW", "42601"),
            (
                "SELECT pg_catalog.set_config('search_path', 'a', false)",
                "0A000",
            ),
            (
                "SELECT pg_catalog.set_config('search_path', '', true)",
                "0A000",
            ),
        ] {
            assert_eq!(code(sql), expected, "{sql}");
        }
    }

    #[test]
    fn times_have_units() {
        for (sql, shown, limit) in [
            ("SET statement_timeout = 1500", "1500ms", Some(1500)),
            ("SET statement_timeout TO '5s'", "5s", Some(5000)),
            ("SET statement_timeout = '120 s'", "2min", Some(120_000)),
            ("SET SESSION statement_timeout = 0", "0", None),
            ("SET statement_timeout = DEFAULT", "0", None),
            (
                "SELECT set_config('statement_timeout', '1000', false)",
                "1s",
                Some(1000),
            ),
        ] {
            let request = Request::parse(sql).unwrap().unwrap();
            let (Request::Set(name, value) | Request::SetConfig(name, value)) = request else {
                panic!("{sql}");
            };
            let mut settings = Settings::default();
            settings.set(name, &value);
            assert_eq!(settings.get(STATEMENT_TIMEOUT), shown, "{sql}");
            let limit = limit.map(Duration::from_millis);
            assert_eq!(settings.statement_timeout(), limit, "{sql}");
        }
        assert_eq!(Settings::default().statement_timeout(), None);
    }

    #[test]
    fn shows_what_is_true() {
        let mut settings = Settings::default();
        settings.set("application_name", "me");
        assert_eq!(settings.get("application_name"), "me");
        // It is accepted, but it stays serializable.
        settings.set(ISOLATION, "read committed");
        assert_eq!(settings.get(ISOLATION), "serializable");
    }
}
