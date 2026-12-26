//! The functions of PostgreSQL that tools call to show what a database has.
//!
//! Many only matter for what does not exist here, such as the size of a tablespace or the
//! comment on an object, and return what PostgreSQL would for nothing. The others read the
//! [`Snapshot`] of the statement, or calculate from their arguments.

use std::{fmt, sync::Arc};

use super::{Level, SERVER_VERSION, catalog::Snapshot, types};
use crate::{
    Error, Result,
    relational::{Type, Value},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PgFunction {
    /// `pg_backend_pid()`.
    BackendPid,
    /// `pg_cancel_backend(pid)` and `pg_terminate_backend(pid)`.
    StopBackend {
        ends: bool,
    },
    /// `format_type(type, modifier)`.
    FormatType,
    /// `oid::regclass`: the name of a table, view, sequence or index.
    RelationName,
    /// `'name'::regclass`: its OID.
    RelationOid,
    /// `oid::regtype`.
    TypeName,
    /// `pg_get_serial_sequence(table, column)`: the sequence whose numbers the column gets.
    SerialSequence,
    /// `oid::regnamespace`.
    NamespaceName,
    /// `pg_get_constraintdef`, `pg_get_indexdef`, `pg_get_viewdef`, `pg_get_triggerdef` and
    /// `pg_get_functiondef`.
    Definition,
    /// `oid::regproc`, or with `()` after the name for `oid::regprocedure`. The catalog has
    /// texts in the columns of this type, which stay as they are.
    FunctionName {
        has_arguments: bool,
    },
    /// `pg_get_function_result(oid)`.
    FunctionResult,
    /// `pg_get_function_arguments(oid)`: there never are any.
    FunctionArguments,
    /// `array_to_string(array, separator)`, for an array as PostgreSQL writes it.
    ArrayToString,
    /// `array_length(array, dimension)`.
    ArrayLength,
    /// `array_upper(array, dimension)`: the length, or one less for a vector such as
    /// `int2vector`, which counts from 0.
    ArrayUpper,
    /// `array_lower(array, dimension)`: 0 for a vector such as `int2vector`, else 1.
    ArrayLower,
    /// `array[position]`, for the arrays of numbers in the catalog, such as `indkey[0]`.
    /// A vector counts from 0, others from 1.
    ArrayElement,
    /// `quote_ident(name)`.
    QuoteIdent,
    /// `pg_size_pretty(bytes)`, such as `16 kB`.
    SizePretty,
    /// `visaldb_element(array, position)`: an element as a text, counted from 1. It is what
    /// `unnest(array)` reads.
    Element,
    /// The same as a number, for the arrays of numbers in the catalog.
    NumberElement,
    /// The bound of a `generate_series` that is only known while the query runs. It reads
    /// a table of the numbers from 0 to `SERIES_END`, so others are refused.
    SeriesBound,
    /// `(row).x` and `(row).n`, of what `information_schema._pg_expandarray(array)` returns for
    /// each element: the element and its position, as a text such as `(7,1)`.
    ExpandedElement,
    ExpandedPosition,
    /// `value = ANY(array)`.
    ArrayContains,
    /// `text ~ pattern`, or `!~` if negated, and `~*` and `!~*`, which ignore case.
    Match {
        negated: bool,
        ignores_case: bool,
    },
    /// `current_database()`.
    Database,
    /// `session_user` and `pg_get_userbyid`: there is one role, whoever is connected.
    User,
    /// `has_table_privilege([user,] table, privilege)` and the like, with at most this many
    /// arguments. The binder adds the level and the name of the user.
    Privilege {
        most: usize,
    },
    /// `current_setting(name [, missing_ok])`, as `pg_settings` has it.
    Setting,
}

/// What a name of a function in PostgreSQL is here.
pub enum Found {
    Function(PgFunction),
    /// The same for any arguments.
    Constant(Value),
    /// Its first argument, such as `pg_get_expr`, whose argument is the text already here.
    First,
}

/// Returns what a function is, by its name without `pg_catalog.`, in lower case.
pub fn find(name: &str) -> Option<Found> {
    use Found::{Constant, Function};
    let yes = || Constant(Value::Boolean(true));
    let null = || Constant(Value::Null);
    Some(match name {
        "format_type" => Function(PgFunction::FormatType),
        "pg_get_constraintdef"
        | "pg_get_indexdef"
        | "pg_get_viewdef"
        | "pg_get_ruledef"
        | "pg_get_functiondef"
        | "pg_get_triggerdef" => Function(PgFunction::Definition),
        "array_to_string" => Function(PgFunction::ArrayToString),
        "array_length" => Function(PgFunction::ArrayLength),
        "array_upper" => Function(PgFunction::ArrayUpper),
        "array_lower" => Function(PgFunction::ArrayLower),
        "visaldb_series_bound" => Function(PgFunction::SeriesBound),
        "visaldb_element" => Function(PgFunction::Element),
        "visaldb_number_element" => Function(PgFunction::NumberElement),
        "quote_ident" => Function(PgFunction::QuoteIdent),
        "pg_size_pretty" => Function(PgFunction::SizePretty),
        // What belongs to someone belongs to whoever is connected.
        "pg_has_role" => yes(),
        name if name.ends_with("_is_visible") => yes(),
        // The object, a column of it for that kind, and the privilege, after the user if there
        // is one.
        "has_column_privilege" => Function(PgFunction::Privilege { most: 4 }),
        name if name.starts_with("has_") && name.ends_with("_privilege") => {
            Function(PgFunction::Privilege { most: 3 })
        }
        // For tables that are not partitions, it is the table itself, as a `regclass`.
        "pg_partition_ancestors" | "pg_partition_root" => Function(PgFunction::RelationOid),
        "pg_get_expr" => Found::First,
        "current_database" => Function(PgFunction::Database),
        "current_setting" => Function(PgFunction::Setting),
        "current_user" | "session_user" | "user" | "pg_get_userbyid" => Function(PgFunction::User),
        "current_schema" => Constant(Value::Text("public".into())),
        "current_schemas" => Constant(Value::Text("{pg_catalog,public}".into())),
        "version" => Constant(Value::Text(format!(
            "PostgreSQL {SERVER_VERSION} (visaldb {})",
            env!("CARGO_PKG_VERSION")
        ))),
        "pg_encoding_to_char" => Constant(Value::Text("UTF8".into())),
        "pg_tablespace_location" => Constant(Value::Text(String::new())),
        "pg_relation_is_publishable" | "pg_is_in_recovery" => Constant(Value::Boolean(false)),
        "pg_stat_get_numscans" => Constant(Value::Integer(0)),
        "pg_backend_pid" => Function(PgFunction::BackendPid),
        "pg_cancel_backend" => Function(PgFunction::StopBackend { ends: false }),
        "pg_terminate_backend" => Function(PgFunction::StopBackend { ends: true }),
        "pg_get_partkeydef"
        | "obj_description"
        | "col_description"
        | "shobj_description"
        | "pg_get_statisticsobjdef_columns" => null(),
        "pg_get_function_result" => Function(PgFunction::FunctionResult),
        "pg_get_function_arguments" | "pg_get_function_identity_arguments" => {
            Function(PgFunction::FunctionArguments)
        }
        "pg_get_serial_sequence" => Function(PgFunction::SerialSequence),
        _ => return None,
    })
}

impl PgFunction {
    /// The number of arguments, or the fewest and the most.
    pub fn arguments(self) -> (usize, usize) {
        match self {
            PgFunction::FormatType
            | PgFunction::ArrayToString
            | PgFunction::ArrayLength
            | PgFunction::ArrayUpper
            | PgFunction::ArrayLower
            | PgFunction::ArrayElement
            | PgFunction::Element
            | PgFunction::NumberElement
            | PgFunction::ArrayContains
            | PgFunction::Match { .. }
            | PgFunction::SerialSequence => (2, 2),
            // pg_get_indexdef(oid, column, pretty), and the others with `pretty`.
            PgFunction::Definition => (1, 3),
            PgFunction::BackendPid => (0, 0),
            PgFunction::Database | PgFunction::User => (0, 1),
            PgFunction::Setting => (1, 2),
            PgFunction::Privilege { most } => (most - 1, most),
            _ => (1, 1),
        }
    }

    pub fn result_type(self) -> Type {
        match self {
            PgFunction::RelationOid | PgFunction::BackendPid => Type::Int32,
            PgFunction::ArrayLength
            | PgFunction::ArrayUpper
            | PgFunction::ArrayLower
            | PgFunction::ArrayElement
            | PgFunction::NumberElement
            | PgFunction::ExpandedElement
            | PgFunction::ExpandedPosition
            | PgFunction::SeriesBound => Type::Int32,
            PgFunction::ArrayContains
            | PgFunction::Match { .. }
            | PgFunction::Privilege { .. }
            | PgFunction::StopBackend { .. } => Type::Boolean,
            _ => Type::Text,
        }
    }

    /// Whether it reads the catalog.
    pub fn uses_catalog(self) -> bool {
        matches!(
            self,
            PgFunction::RelationName
                | PgFunction::RelationOid
                | PgFunction::Definition
                | PgFunction::FunctionName { .. }
                | PgFunction::FunctionResult
                | PgFunction::FunctionArguments
                | PgFunction::SerialSequence
                | PgFunction::StopBackend { .. }
        )
    }

    pub fn call(self, arguments: &[Value], catalog: Option<&Snapshot>) -> Result<Value> {
        let first = arguments.first().unwrap_or(&Value::Null);
        if *first == Value::Null && self != PgFunction::ArrayContains {
            return Ok(Value::Null);
        }
        let catalog = || catalog.ok_or_else(|| Error::Unsupported("the catalog here".into()));
        let oid = |value: &Value| match value {
            Value::Integer(oid) => i32::try_from(*oid).ok(),
            Value::Text(text) => text.trim().parse().ok(),
            _ => None,
        };
        let text = |value: Option<String>| value.map_or(Value::Null, Value::Text);
        Ok(match self {
            PgFunction::FormatType => {
                let modifier = arguments.get(1).and_then(oid);
                let Some(found) = oid(first) else {
                    return Ok(Value::Null);
                };
                Value::Text(types::format(found, modifier))
            }
            PgFunction::RelationName => match (oid(first), first) {
                (Some(found), _) => {
                    text(catalog()?.relation_name(found).or(Some(found.to_string())))
                }
                // A name that is only known while the query runs, such as what
                // `pg_get_serial_sequence` returns: as PostgreSQL writes it.
                (None, Value::Text(name)) => match catalog()?.relation_oid(name) {
                    Some(found) => text(catalog()?.relation_name(found)),
                    None => {
                        let reason = format!("relation \"{name}\" does not exist");
                        return Err(Error::InvalidQuery(reason));
                    }
                },
                (None, _) => Value::Null,
            },
            PgFunction::RelationOid => {
                let Value::Text(name) = first else {
                    return Ok(first.clone());
                };
                if let Ok(number) = name.trim().parse::<i64>() {
                    return Ok(Value::Integer(number));
                }
                match catalog()?.relation_oid(name) {
                    Some(found) => Value::Integer(found.into()),
                    None => {
                        let reason = format!("relation \"{name}\" does not exist");
                        return Err(Error::InvalidQuery(reason));
                    }
                }
            }
            PgFunction::ExpandedElement | PgFunction::ExpandedPosition => {
                let parts = match first {
                    Value::Text(text) => text.strip_prefix('(').and_then(|text| {
                        let (element, position) = text.strip_suffix(')')?.split_once(',')?;
                        Some((element.parse().ok()?, position.parse().ok()?))
                    }),
                    _ => None,
                };
                let Some((element, position)) = parts else {
                    let reason = "a field of something else than _pg_expandarray";
                    return Err(Error::Unsupported(reason.into()));
                };
                Value::Integer(match self {
                    PgFunction::ExpandedElement => element,
                    _ => position,
                })
            }
            PgFunction::SerialSequence => match (first, arguments.get(1)) {
                (Value::Text(table), Some(Value::Text(column))) => {
                    text(catalog()?.serial_sequence(table, column)?)
                }
                _ => Value::Null,
            },
            PgFunction::TypeName => match oid(first) {
                Some(found) => Value::Text(types::format(found, None)),
                None => Value::Null,
            },
            PgFunction::NamespaceName => Value::Text(match oid(first) {
                Some(super::catalog::PG_CATALOG) => "pg_catalog".into(),
                Some(super::catalog::INFORMATION_SCHEMA) => "information_schema".into(),
                Some(super::catalog::PUBLIC) => "public".into(),
                found => found.map_or_else(String::new, |found| found.to_string()),
            }),
            PgFunction::FunctionName { has_arguments } => {
                let Some(found) = oid(first) else {
                    return Ok(first.clone());
                };
                let name = match catalog()?.function(found) {
                    Some(function) => {
                        let end = if has_arguments { "()" } else { "" };
                        super::catalog::quote(&function.name) + end
                    }
                    None if found == 0 => "-".to_owned(),
                    None => found.to_string(),
                };
                Value::Text(name)
            }
            PgFunction::FunctionResult | PgFunction::FunctionArguments => {
                let is_known = match (oid(first), first) {
                    (Some(found), _) => catalog()?.function(found).is_some(),
                    (None, Value::Text(name)) => catalog()?.function_oid(name).is_some(),
                    _ => false,
                };
                let shown = match self {
                    PgFunction::FunctionResult => "trigger",
                    _ => "",
                };
                text(is_known.then(|| shown.to_owned()))
            }
            PgFunction::Definition => {
                let found = match (oid(first), first) {
                    // `'f'::regproc` is only the name here.
                    (None, Value::Text(name)) => catalog()?.function_oid(name),
                    (found, _) => found,
                };
                let Some(found) = found else {
                    return Ok(Value::Null);
                };
                let pretty = arguments.get(1) == Some(&Value::Boolean(true));
                match arguments {
                    // Only `pg_get_indexdef` has three. The column 0 is all of them.
                    [_, Value::Integer(column @ 1..), _] => {
                        text(catalog()?.index_column(found, *column as usize))
                    }
                    _ => text(catalog()?.definition_of(found, pretty)),
                }
            }
            PgFunction::ArrayToString => {
                let separator = match arguments.get(1) {
                    Some(Value::Text(separator)) => separator.as_str(),
                    _ => return Ok(Value::Null),
                };
                let all = elements_or_null(first).into_iter().flatten();
                Value::Text(all.collect::<Vec<_>>().join(separator))
            }
            PgFunction::ArrayLength => match elements(first).len() {
                0 => Value::Null,
                count => Value::Integer(count as i64),
            },
            PgFunction::ArrayUpper => match elements(first).len() {
                0 => Value::Null,
                count => Value::Integer(count as i64 - i64::from(is_vector(first))),
            },
            PgFunction::ArrayLower => match elements(first).len() {
                0 => Value::Null,
                _ => Value::Integer(i64::from(!is_vector(first))),
            },
            PgFunction::ArrayElement => {
                let Some(Value::Integer(position)) = arguments.get(1) else {
                    return Ok(Value::Null);
                };
                let start = i64::from(!is_vector(first));
                let element = usize::try_from(*position - start).ok();
                let all = elements(first);
                let element = element.and_then(|element| all.get(element));
                match element.and_then(|element| element.parse().ok()) {
                    Some(number) => Value::Integer(number),
                    None => Value::Null,
                }
            }
            PgFunction::QuoteIdent => match first {
                Value::Text(name) => Value::Text(super::catalog::quote(name)),
                _ => Value::Null,
            },
            PgFunction::SizePretty => match first {
                Value::Integer(bytes) => Value::Text(size_pretty(*bytes)),
                _ => Value::Null,
            },
            PgFunction::Element => {
                let Some(Value::Integer(position)) = arguments.get(1) else {
                    return Ok(Value::Null);
                };
                let element = usize::try_from(*position - 1).ok();
                let all = elements_or_null(first);
                match element.and_then(|element| all.get(element)) {
                    Some(Some(element)) => Value::Text(element.clone()),
                    _ => Value::Null,
                }
            }
            PgFunction::NumberElement => {
                let Some(Value::Integer(position)) = arguments.get(1) else {
                    return Ok(Value::Null);
                };
                let element = usize::try_from(*position - 1).ok();
                let all = elements(first);
                let element = element.and_then(|element| all.get(element));
                match element.and_then(|element| element.parse().ok()) {
                    Some(number) => Value::Integer(number),
                    None => Value::Null,
                }
            }
            PgFunction::SeriesBound => match first {
                Value::Integer(bound) if (0..=SERIES_END).contains(bound) => first.clone(),
                Value::Null => Value::Null,
                _ => {
                    return Err(Error::Unsupported(format!(
                        "generate_series with a bound that is only known while the query \
                         runs, and is not from 0 to {SERIES_END}"
                    )));
                }
            },
            PgFunction::ArrayContains => {
                let array = arguments.get(1).unwrap_or(&Value::Null);
                if *first == Value::Null || *array == Value::Null {
                    return Ok(Value::Null);
                }
                let wanted = crate::sql::expression::as_text(first).unwrap_or_default();
                Value::Boolean(elements_or_null(array).contains(&Some(wanted)))
            }
            // The binder makes these constants.
            PgFunction::Database | PgFunction::User | PgFunction::BackendPid => Value::Null,
            PgFunction::StopBackend { ends } => {
                let Value::Integer(pid) = first else {
                    return Ok(Value::Null);
                };
                let pid = i32::try_from(*pid).ok();
                let stopped = pid.map(|pid| catalog()?.stop(pid, ends)).transpose()?;
                Value::Boolean(stopped.unwrap_or(false))
            }
            PgFunction::Privilege { most } => {
                let [given @ .., Value::Text(level), Value::Text(user)] = arguments else {
                    return Ok(Value::Null);
                };
                // What others may do is not known here.
                let is_own = match first {
                    _ if given.len() < most => true,
                    Value::Text(name) => name == user,
                    other => *other == Value::Integer(super::catalog::ROLE.into()),
                };
                let Some(Value::Text(wanted)) = given.last().filter(|_| is_own) else {
                    return Ok(Value::Null);
                };
                let is_reader = level == Level::Reader.name();
                // As in PostgreSQL, one of several is enough.
                let mut wanted = wanted
                    .split(',')
                    .map(|each| each.trim().to_ascii_uppercase());
                Value::Boolean(wanted.any(|each| {
                    !is_reader || matches!(&*each, "SELECT" | "USAGE" | "CONNECT" | "EXECUTE")
                }))
            }
            PgFunction::Setting => {
                let Value::Text(name) = first else {
                    return Ok(Value::Null);
                };
                match super::catalog::setting(name) {
                    Some(value) => Value::Text(value.to_owned()),
                    None if arguments.get(1) == Some(&Value::Boolean(true)) => Value::Null,
                    None => {
                        let reason = format!("unrecognized configuration parameter \"{name}\"");
                        return Err(Error::InvalidQuery(reason));
                    }
                }
            }
            PgFunction::Match {
                negated,
                ignores_case,
            } => {
                let (Value::Text(text), Some(Value::Text(pattern))) = (first, arguments.get(1))
                else {
                    return Ok(Value::Null);
                };
                let mut builder = regex_lite::RegexBuilder::new(pattern);
                let pattern = builder
                    .case_insensitive(ignores_case)
                    .build()
                    .map_err(|error| {
                        Error::InvalidQuery(format!("invalid regular expression: {error}"))
                    })?;
                Value::Boolean(pattern.is_match(text) != negated)
            }
        })
    }
}

/// Writes a number of bytes as `pg_size_pretty` does: in bytes below 10 kB, and otherwise in
/// the largest unit that gives fewer than 20 * 1024 - 1 of it, rounded half away from zero.
fn size_pretty(bytes: i64) -> String {
    // The units, how many there must be fewer of, and whether they are rounded.
    const UNITS: [(&str, u64, bool, u32); 6] = [
        ("bytes", 10 * 1024, false, 0),
        ("kB", 20 * 1024 - 1, true, 10),
        ("MB", 20 * 1024 - 1, true, 20),
        ("GB", 20 * 1024 - 1, true, 30),
        ("TB", 20 * 1024 - 1, true, 40),
        ("PB", 20 * 1024 - 1, true, 50),
    ];
    let mut size = bytes;
    for (position, (name, limit, rounds, bits)) in UNITS.iter().enumerate() {
        let next = UNITS.get(position + 1);
        if size.unsigned_abs() < *limit || next.is_none() {
            if *rounds {
                // In halves of the unit, which are rounded away from zero.
                size = (size + size.signum()) / 2;
            }
            return format!("{size} {name}");
        }
        let (_, _, next_rounds, next_bits) = next.expect("was checked above");
        let shift = next_bits - bits - u32::from(*next_rounds) + u32::from(*rounds);
        size /= 1 << shift;
    }
    unreachable!("the last unit is always used")
}

/// The largest number of the table that `generate_series` reads when its bounds are only known
/// while the query runs. There are at most this many columns in a table of PostgreSQL, whose
/// numbers are what the catalog queries of tools count.
pub const SERIES_END: i64 = 1600;

/// Whether an array is written like a vector, such as `1 2`, which counts from 0.
fn is_vector(value: &Value) -> bool {
    matches!(value, Value::Text(text) if !text.trim_start().starts_with('{'))
}

/// Writes an element of an array as PostgreSQL does: in double quotes if it would be read as
/// something else without them.
pub(crate) fn array_element(text: &str) -> String {
    let needs_quotes = text.is_empty()
        || text.eq_ignore_ascii_case("NULL")
        || text.contains(|c: char| c.is_whitespace() || "{},\"\\".contains(c));
    if !needs_quotes {
        return text.to_owned();
    }
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Writes values as an array, as PostgreSQL does, such as `{1,NULL,"a b"}`. This is how
/// arrays are kept.
pub fn array_text(values: &[Value]) -> String {
    let elements = values.iter().map(|value| match value {
        Value::Null => "NULL".to_owned(),
        value => array_element(&crate::sql::expression::as_text(value).unwrap_or_default()),
    });
    format!("{{{}}}", elements.collect::<Vec<_>>().join(","))
}

/// The elements of an array as PostgreSQL writes it: `{a,b}`, or `1 2` for the vectors of
/// the catalog.
pub fn elements(value: &Value) -> Vec<String> {
    let all = elements_or_null(value).into_iter();
    all.map(|element| element.unwrap_or_else(|| "NULL".to_owned()))
        .collect()
}

/// Like `elements`, with `None` for NULL, which has no quotes.
pub fn elements_or_null(value: &Value) -> Vec<Option<String>> {
    let Value::Text(text) = value else {
        return Vec::new();
    };
    let text = text.trim();
    let Some(inner) = text
        .strip_prefix('{')
        .and_then(|text| text.strip_suffix('}'))
    else {
        return text
            .split_whitespace()
            .map(|each| Some(each.to_owned()))
            .collect();
    };
    if inner.is_empty() {
        return Vec::new();
    }
    let mut all = Vec::new();
    let mut current = String::new();
    let (mut quoted, mut escaped, mut had_quotes) = (false, false, false);
    let mut finish = |current: &mut String, had_quotes: &mut bool| {
        let element = std::mem::take(current);
        let is_null = !*had_quotes && element.eq_ignore_ascii_case("NULL");
        *had_quotes = false;
        all.push((!is_null).then_some(element));
    };
    for character in inner.chars() {
        match character {
            _ if escaped => {
                current.push(character);
                escaped = false;
            }
            '\\' => escaped = true,
            '"' => {
                quoted = !quoted;
                had_quotes = true;
            }
            ',' if !quoted => finish(&mut current, &mut had_quotes),
            _ => current.push(character),
        }
    }
    finish(&mut current, &mut had_quotes);
    all
}

/// The catalog that a bound expression reads, compared by identity.
#[derive(Clone)]
pub struct CatalogRef(pub Arc<Snapshot>);

impl fmt::Debug for CatalogRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the catalog")
    }
}

impl PartialEq for CatalogRef {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
