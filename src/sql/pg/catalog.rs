//! The tables of `pg_catalog`, made from the definitions of the database each time a
//! statement reads them. Tools for databases read them to show what a database has.
//!
//! Everything has an OID, which must stay the same between statements, as clients keep them:
//! DBeaver reads all tables, and later the columns of one with `WHERE attrelid = $1`. Tables
//! and indexes have IDs already. Everything else gets one from its name.
//!
//! What does not exist here, such as rules and policies, has empty tables, so that
//! the queries of clients for them work.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::SystemTime,
};

use super::{Activities, Level, Role, Session, types};
use crate::{
    Error, Result,
    btree::{Order, Reader},
    relational::{
        Column, DefaultValue, Event, Function, Numbering, OnDelete, Sequence, Size, Table, Timing,
        Trigger, Type, Value, View, list_functions, list_sequences, list_tables, list_views,
    },
};

pub const PG_CATALOG: i32 = 11;
pub const PUBLIC: i32 = 2200;
pub const INFORMATION_SCHEMA: i32 = 13_000;
/// The only role, which is whoever is connected.
pub const ROLE: i32 = 10;
/// Of the other users of the server, counted from here in order of their names.
const FIRST_OTHER_ROLE: i32 = 14_000;
/// The language of functions.
const PLPGSQL: i32 = 13_500;
const HEAP: i32 = 2;
/// The access methods of our own tables, which PostgreSQL does not have. No release of it
/// uses OIDs from 8000 to 9999, which are for patches in development.
const TIMESERIES: i32 = 8001;
const QUEUE: i32 = 8002;
const BTREE: i32 = 403;
const GIN: i32 = 2742;
/// The collation of texts, as `pg_collation` has it.
const DEFAULT_COLLATION: i32 = 100;
/// Where the OIDs of tables and indexes start, as in PostgreSQL.
const FIRST_OID: i32 = 16_384;

/// A table of the catalog: its definition, and the type of each column in PostgreSQL.
pub struct Definition {
    pub table: Arc<Table>,
    kinds: Vec<&'static str>,
}

static DEFINITIONS: LazyLock<HashMap<&'static str, Definition>> = LazyLock::new(|| {
    let lines = include_str!("columns.txt").lines();
    let lines = lines.filter(|line| !line.starts_with('#') && !line.is_empty());
    lines
        .map(|line| {
            let (name, columns) = line.split_once('|').expect("a name and columns");
            let mut kinds = Vec::new();
            let mut columns: Vec<Column> = columns
                .split(", ")
                .map(|column| {
                    let (name, kind) = column.split_once(' ').expect("a name and a type");
                    kinds.push(kind);
                    Column {
                        name: name.to_owned(),
                        column_type: types::of_catalog(kind),
                        size: Size::Any,
                        not_null: false,
                        default: DefaultValue::default(),
                        missing: Value::Null,
                        numbering: Numbering::None,
                        unknown: crate::relational::UnknownFields::default(),
                    }
                })
                .collect();
            // A column of the system in PostgreSQL, which `SELECT *` does not show. Here it does.
            columns.push(Column {
                name: "tableoid".to_owned(),
                column_type: Type::Int32,
                size: Size::Any,
                not_null: false,
                default: DefaultValue::default(),
                missing: Value::Null,
                numbering: Numbering::None,
                unknown: crate::relational::UnknownFields::default(),
            });
            kinds.push("oid");
            columns.push(Column::hidden_key());
            let table = Table {
                id: 0,
                name: name.to_owned(),
                primary_key: vec![columns.len() - 1],
                columns,
                indexes: Vec::new(),
                searches: Vec::new(),
                series: None,
                queue: None,
                computed: Vec::new(),
                foreign_keys: Vec::new(),
                checks: Vec::new(),
                triggers: Vec::new(),
                referenced_by: Vec::new(),
                unknown: crate::relational::UnknownFields::default(),
            };
            let table = Arc::new(table);
            (name, Definition { table, kinds })
        })
        .collect()
});

/// Returns the name of the table of the catalog that `name` is, such as `pg_class` for
/// `pg_catalog.pg_class`. As in PostgreSQL, these come before tables with the same name.
pub fn table_name(name: &str) -> Option<&'static str> {
    let name = name.to_ascii_lowercase();
    let name = name.strip_prefix("pg_catalog.").unwrap_or(&name);
    if series(name).is_some() {
        return Some(SERIES);
    }
    DEFINITIONS.get_key_value(name).map(|(name, _)| *name)
}

/// The table of numbers that `generate_series` reads. The name says which numbers.
const SERIES: &str = "visaldb series";

/// The name of the table with the numbers from `first` to `last`, `step` apart.
pub fn series_name(first: i32, last: i32, step: i32) -> String {
    format!("pg_catalog.{SERIES} {first} {last} {step}")
}

/// The most numbers that a series can have.
pub const MAX_SERIES: i64 = 1_000_000;

/// Returns the first number, the last and the step of the table with this name, without
/// `pg_catalog.`.
fn series(name: &str) -> Option<(i32, i32, i32)> {
    let rest = name.strip_prefix(SERIES)?.strip_prefix(' ')?;
    let mut numbers = rest.split(' ').map(str::parse::<i32>);
    let (Some(Ok(first)), Some(Ok(last)), Some(Ok(step)), None) = (
        numbers.next(),
        numbers.next(),
        numbers.next(),
        numbers.next(),
    ) else {
        return None;
    };
    (step != 0).then_some((first, last, step))
}

pub fn definition(name: &str) -> Option<Arc<Table>> {
    let found = DEFINITIONS.get(table_name(name)?)?;
    Some(found.table.clone())
}

/// The rows of a table of the catalog, which are built by name.
struct Rows<'a> {
    definition: &'a Definition,
    rows: Vec<Vec<Value>>,
    /// The OID of the table, for its column `tableoid`, which is the last.
    table_oid: i32,
}

impl<'a> Rows<'a> {
    fn new(name: &str) -> Self {
        Self {
            definition: &DEFINITIONS[name],
            rows: Vec::new(),
            table_oid: catalog_oid(name).unwrap_or(0),
        }
    }

    /// Adds a row with these values, and for the other columns what PostgreSQL has where
    /// there is nothing.
    fn add(&mut self, values: &[(&str, Value)]) {
        let columns = self.definition.table.visible_columns();
        let mut row: Vec<Value> = (columns.iter().zip(&self.definition.kinds))
            .map(|(column, kind)| match (column.column_type, *kind) {
                (Type::Boolean, _) => Value::Boolean(false),
                (Type::Integer | Type::Int32 | Type::Int16, _) => Value::Integer(0),
                (Type::Real, _) => Value::Real(0.0),
                (_, "name" | "\"char\"" | "regproc") => Value::Text(String::new()),
                _ => Value::Null,
            })
            .collect();
        for (name, value) in values {
            let position = columns.iter().position(|column| column.name == *name);
            let position = position.unwrap_or_else(|| panic!("no column {name}"));
            row[position] = value.clone();
        }
        if let Some(last) = row.last_mut() {
            *last = int(self.table_oid);
        }
        self.rows.push(row);
    }
}

/// How PostgreSQL keeps values of a type: `x` (extended) for those of any length, and `p`
/// (plain) for the others.
fn storage(type_oid: i32) -> &'static str {
    match types::find(type_oid).is_some_and(|found| found.length == -1) {
        true => "x",
        false => "p",
    }
}

fn text(text: impl Into<String>) -> Value {
    Value::Text(text.into())
}

fn int(value: i32) -> Value {
    Value::Integer(value.into())
}

fn instant(time: SystemTime) -> Value {
    Value::Instant(time.into())
}

fn yes(value: bool) -> Value {
    Value::Boolean(value)
}

/// An OID for something that has only a name. These are below 2^31, as they are integers.
pub fn oid_of_name(kind: &str, name: &str) -> i32 {
    // FNV-1a, which is the same everywhere and in every version.
    let mut hash: u32 = 0x811c_9dc5;
    for byte in kind
        .bytes()
        .chain([0])
        .chain(name.to_ascii_lowercase().bytes())
    {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    0x2000_0000 | (hash & 0x1fff_ffff) as i32
}

pub fn table_oid(table: &Table) -> i32 {
    FIRST_OID + table.id as i32
}

/// What a statement that reads the catalog needs from the database, read before it runs.
pub struct Snapshot {
    tables: Vec<Table>,
    views: Vec<View>,
    /// The columns of each view, with their types. None for a view that cannot be read, such
    /// as one of a table that was dropped.
    view_columns: Vec<Vec<(String, Option<Type>)>>,
    sequences: Vec<Sequence>,
    functions: Vec<Function>,
    /// Who is connected, for the functions that end them.
    activities: Option<&'static dyn Activities>,
    /// Who asks, as others than an admin can only end their own.
    user: String,
    level: Level,
}

/// A constraint as `pg_constraint` has it.
struct Constraint<'a> {
    oid: i32,
    name: String,
    table: &'a Table,
    /// `p`, `f` or `c`.
    kind: &'static str,
    columns: Vec<usize>,
    /// The definition, as `pg_get_constraintdef` writes it.
    definition: String,
    /// For a foreign key: the table, its columns, the index that finds the rows, and what
    /// happens on delete.
    parent: Option<(&'a Table, Vec<usize>, i32, &'static str, &'static str)>,
    /// For a check: its condition.
    condition: Option<String>,
}

/// An index as `pg_index` has it, also for primary keys.
struct IndexInfo<'a> {
    oid: i32,
    name: String,
    table: &'a Table,
    /// Position in the columns of the table, or of a computed value after them.
    columns: Vec<usize>,
    descending: Vec<bool>,
    unique: bool,
    primary: bool,
    /// The index of a UNIQUE constraint.
    is_constraint: bool,
    condition: Option<String>,
    /// A full-text index. Its only column is `to_tsvector(...)`.
    is_full_text: bool,
}

impl IndexInfo<'_> {
    fn definition(&self) -> String {
        if self.is_full_text {
            return format!(
                "CREATE INDEX {} ON public.{} USING gin ({})",
                quote(&self.name),
                quote(&self.table.name),
                self.column_definition(1),
            );
        }
        let unique = if self.unique { "UNIQUE " } else { "" };
        let parts = self
            .columns
            .iter()
            .zip(&self.descending)
            .map(|(position, descending)| {
                let part = match self.table.columns.get(*position) {
                    Some(column) => quote(&column.name),
                    None => format!("({})", self.table.key_column(*position).name),
                };
                match descending {
                    true => format!("{part} DESC"),
                    false => part,
                }
            });
        let parts = parts.collect::<Vec<_>>().join(", ");
        let condition = match &self.condition {
            Some(condition) => format!(" WHERE ({condition})"),
            None => String::new(),
        };
        format!(
            "CREATE {unique}INDEX {} ON public.{} USING btree ({parts}){condition}",
            quote(&self.name),
            quote(&self.table.name),
        )
    }

    /// What `pg_get_indexdef` returns for one column, counted from 1: only its name or
    /// expression. Without that column, it is empty.
    fn column_definition(&self, number: usize) -> String {
        let position = number.checked_sub(1).and_then(|at| self.columns.get(at));
        position.map_or(String::new(), |position| {
            match self.table.columns.get(*position) {
                Some(column) => quote(&column.name),
                None => self.table.key_column(*position).name.clone(),
            }
        })
    }

    /// `indkey`: the number of each column, or 0 for an expression.
    fn keys(&self) -> String {
        let keys = self
            .columns
            .iter()
            .map(|position| match self.table.columns.get(*position) {
                Some(_) => (position + 1).to_string(),
                None => "0".to_owned(),
            });
        keys.collect::<Vec<_>>().join(" ")
    }

    fn expressions(&self) -> Option<String> {
        let expressions = self
            .columns
            .iter()
            .filter(|position| **position >= self.table.columns.len());
        let expressions: Vec<_> = expressions
            .map(|position| self.table.key_column(*position).name.clone())
            .collect();
        (!expressions.is_empty()).then(|| expressions.join(", "))
    }
}

/// Writes a name in double quotes if it needs them, as PostgreSQL does.
/// The reserved words of PostgreSQL, which `quote_ident` puts in quotes.
const RESERVED: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "both",
    "case",
    "cast",
    "check",
    "collate",
    "column",
    "constraint",
    "create",
    "current_catalog",
    "current_date",
    "current_role",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "false",
    "fetch",
    "for",
    "foreign",
    "from",
    "grant",
    "group",
    "having",
    "in",
    "initially",
    "intersect",
    "into",
    "lateral",
    "leading",
    "limit",
    "localtime",
    "localtimestamp",
    "not",
    "null",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "placing",
    "primary",
    "references",
    "returning",
    "select",
    "session_user",
    "some",
    "symmetric",
    "system_user",
    "table",
    "then",
    "to",
    "trailing",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "variadic",
    "when",
    "where",
    "window",
    "with",
];

/// A name as `regclass` reads it: without `public.`, and in lower case unless it has quotes.
fn unquote(name: &str) -> String {
    let name = name.strip_prefix("public.").unwrap_or(name);
    let name = name.strip_prefix("\"public\".").unwrap_or(name);
    match name
        .strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'))
    {
        Some(quoted) => quoted.replace("\"\"", "\""),
        None => name.to_ascii_lowercase(),
    }
}

/// Puts a name in quotes if it needs them, as `quote_ident` does.
pub fn quote(name: &str) -> String {
    let is_plain = name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first == '_')
        && name
            .chars()
            .all(|each| each.is_ascii_lowercase() || each.is_ascii_digit() || each == '_')
        && !RESERVED.contains(&name);
    match is_plain {
        true => name.to_owned(),
        false => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

fn names(table: &Table, columns: &[usize]) -> String {
    let names = columns
        .iter()
        .map(|position| quote(&table.columns[*position].name));
    names.collect::<Vec<_>>().join(", ")
}

fn array(values: impl IntoIterator<Item = impl ToString>) -> Value {
    let values: Vec<_> = values.into_iter().map(|value| value.to_string()).collect();
    text(format!("{{{}}}", values.join(",")))
}

impl Snapshot {
    pub async fn read(reader: &impl Reader, session: &Session) -> Result<Self> {
        let views = list_views(reader).await?;
        let mut view_columns = Vec::with_capacity(views.len());
        for view in &views {
            let described = match crate::sql::Prepared::new(&view.query) {
                Ok(prepared) => prepared.describe(reader, &[]).await.ok(),
                Err(_) => None,
            };
            let columns = described.map_or_else(Vec::new, |described| {
                let names = described.columns.into_iter().enumerate();
                // The view can name them.
                let names = names
                    .map(|(position, name)| view.columns.get(position).cloned().unwrap_or(name));
                names.zip(described.types).collect()
            });
            view_columns.push(columns);
        }
        Ok(Self {
            tables: list_tables(reader).await?,
            views,
            view_columns,
            sequences: list_sequences(reader).await?,
            functions: list_functions(reader).await?,
            activities: session.activities,
            user: session.user.clone(),
            level: session.level,
        })
    }

    /// For `pg_cancel_backend` and `pg_terminate_backend`.
    pub fn stop(&self, pid: i32, ends: bool) -> Result<bool> {
        let Some(activities) = self.activities else {
            return Ok(false);
        };
        if self.level < Level::Admin {
            let mut all = activities.list().into_iter();
            match all.find(|client| client.pid == pid) {
                None => return Ok(false),
                Some(client) if client.user == self.user => {}
                Some(_) => {
                    let reason = "permission denied: only an admin can end what others do";
                    return Err(Error::NotAllowed(reason.to_owned()));
                }
            }
        }
        Ok(activities.stop(pid, ends))
    }

    fn table(&self, name: &str) -> Option<&Table> {
        self.tables
            .iter()
            .find(|table| table.name.eq_ignore_ascii_case(name))
    }

    fn indexes(&self) -> Vec<IndexInfo<'_>> {
        let mut all = Vec::new();
        for table in &self.tables {
            if !table
                .primary_key
                .iter()
                .any(|position| table.columns[*position].is_hidden())
            {
                let name = format!("{}_pkey", table.name);
                all.push(IndexInfo {
                    oid: oid_of_name("index", &name),
                    name,
                    table,
                    columns: table.primary_key.clone(),
                    descending: vec![false; table.primary_key.len()],
                    unique: true,
                    primary: true,
                    is_constraint: false,
                    condition: None,
                    is_full_text: false,
                });
            }
            // Those for foreign keys are not there in PostgreSQL, so tools would drop them.
            for index in table.indexes.iter().filter(|index| !index.is_automatic) {
                all.push(IndexInfo {
                    oid: FIRST_OID + index.id as i32,
                    name: index.name.clone(),
                    table,
                    columns: index.columns.clone(),
                    descending: (index.orders.iter())
                        .map(|order| *order == Order::Descending)
                        .collect(),
                    unique: index.unique,
                    primary: false,
                    is_constraint: index.is_constraint,
                    condition: index.condition.as_ref().map(|each| each.text().to_owned()),
                    is_full_text: false,
                });
            }
            for search in &table.searches {
                all.push(IndexInfo {
                    oid: FIRST_OID + search.index.id as i32,
                    name: search.index.name.clone(),
                    table,
                    columns: search.index.columns.clone(),
                    descending: vec![false],
                    unique: false,
                    primary: false,
                    is_constraint: false,
                    condition: None,
                    is_full_text: true,
                });
            }
        }
        all
    }

    fn constraints(&self) -> Vec<Constraint<'_>> {
        let indexes = self.indexes();
        let mut all = Vec::new();
        for table in &self.tables {
            let constraint =
                |name: &str| oid_of_name("constraint", &format!("{}.{name}", table.name));
            if let Some(key) = indexes
                .iter()
                .find(|each| each.primary && std::ptr::eq(each.table, table))
            {
                all.push(Constraint {
                    oid: constraint(&key.name),
                    name: key.name.clone(),
                    table,
                    kind: "p",
                    columns: key.columns.clone(),
                    definition: format!("PRIMARY KEY ({})", names(table, &key.columns)),
                    parent: None,
                    condition: None,
                });
            }
            let uniques = indexes.iter().filter(|each| each.is_constraint);
            for index in uniques.filter(|each| std::ptr::eq(each.table, table)) {
                all.push(Constraint {
                    oid: constraint(&index.name),
                    name: index.name.clone(),
                    table,
                    kind: "u",
                    columns: index.columns.clone(),
                    definition: format!("UNIQUE ({})", names(table, &index.columns)),
                    parent: None,
                    condition: None,
                });
            }
            for foreign in &table.foreign_keys {
                let Some(parent) = self.table(&foreign.parent) else {
                    continue;
                };
                let action = |action: OnDelete, when: &str| match action {
                    OnDelete::NoAction => ("a", String::new()),
                    OnDelete::Cascade => ("c", format!(" ON {when} CASCADE")),
                    OnDelete::SetNull => ("n", format!(" ON {when} SET NULL")),
                };
                // PostgreSQL writes ON UPDATE first.
                let (update_action, on_update) = action(foreign.on_update, "UPDATE");
                let (action, on_delete) = action(foreign.on_delete, "DELETE");
                let on_delete = format!("{on_update}{on_delete}");
                let mut sorted = foreign.parent_columns.clone();
                sorted.sort_unstable();
                let index = indexes.iter().find(|each| {
                    let mut columns = each.columns.clone();
                    columns.sort_unstable();
                    std::ptr::eq(each.table, parent) && each.unique && columns == sorted
                });
                all.push(Constraint {
                    oid: constraint(&foreign.name),
                    name: foreign.name.clone(),
                    table,
                    kind: "f",
                    columns: foreign.columns.clone(),
                    definition: format!(
                        "FOREIGN KEY ({}) REFERENCES {}({}){on_delete}",
                        names(table, &foreign.columns),
                        quote(&parent.name),
                        names(parent, &foreign.parent_columns),
                    ),
                    parent: Some((
                        parent,
                        foreign.parent_columns.clone(),
                        index.map_or(0, |index| index.oid),
                        action,
                        update_action,
                    )),
                    condition: None,
                });
            }
            for check in &table.checks {
                all.push(Constraint {
                    oid: constraint(&check.name),
                    name: check.name.clone(),
                    table,
                    kind: "c",
                    columns: Vec::new(),
                    definition: format!("CHECK (({}))", check.condition),
                    parent: None,
                    condition: Some(check.condition.clone()),
                });
            }
        }
        all
    }

    /// The name of a table, view, sequence or index, as `oid::regclass` writes it.
    pub fn relation_name(&self, oid: i32) -> Option<String> {
        let tables = self
            .tables
            .iter()
            .map(|table| (table_oid(table), table.name.clone()));
        let views = self
            .views
            .iter()
            .map(|view| (oid_of_name("view", &view.name), view.name.clone()));
        let sequences = (self.sequences.iter()).map(|sequence| {
            (
                oid_of_name("sequence", &sequence.name),
                sequence.name.clone(),
            )
        });
        let column_sequences = (self.column_sequences())
            .map(|sequence| (oid_of_name("sequence", &sequence), sequence));
        let indexes = self
            .indexes()
            .into_iter()
            .map(|index| (index.oid, index.name));
        let all = tables.chain(views).chain(sequences).chain(column_sequences);
        let mut all = all.chain(indexes);
        all.find(|(each, _)| *each == oid)
            .map(|(_, name)| quote(&name))
    }

    /// Like `column_sequences`, with the first number and the type of the column.
    fn column_sequences_with_types(&self) -> Vec<(String, i64, Type)> {
        let names = self.column_sequences().collect::<Vec<_>>();
        let tables = self.tables.iter();
        let columns = tables.flat_map(|table| {
            let columns = table.visible_columns().iter();
            let numbered = columns.filter(|column| column.numbering != Numbering::None);
            numbered.map(move |column| (format!("{}_{}_seq", table.name, column.name), column))
        });
        let found = columns.filter(|(name, _)| names.contains(name));
        found
            .map(|(name, column)| (name, 1, column.column_type))
            .collect()
    }

    /// The sequences of columns that get numbers without one of their own, by the names that
    /// PostgreSQL would have given them, such as `users_id_seq` for `users.id`.
    fn column_sequences(&self) -> impl Iterator<Item = String> + '_ {
        self.tables.iter().flat_map(move |table| {
            let numbered = table.visible_columns().iter();
            let numbered = numbered.filter(|column| column.numbering != Numbering::None);
            numbered.filter_map(move |column| {
                let is_owner = |sequence: &&Sequence| {
                    sequence.owner.as_ref() == Some(&(table.name.clone(), column.name.clone()))
                };
                match self.sequences.iter().find(is_owner) {
                    Some(_) => None,
                    None => Some(format!("{}_{}_seq", table.name, column.name)),
                }
            })
        })
    }

    /// What `pg_get_serial_sequence` returns: the sequence of a column that gets numbers,
    /// with its schema, or None for other columns. The column is a name as it is, without
    /// quotes; the table can have quotes and `public.`.
    pub fn serial_sequence(&self, table: &str, column: &str) -> Result<Option<String>> {
        let name = unquote(table);
        let found = self.tables.iter().find(|each| each.name == name);
        let Some(table) = found else {
            let reason = format!("relation \"{table}\" does not exist");
            return Err(Error::InvalidQuery(reason));
        };
        let columns = table.visible_columns().iter();
        let Some(column) = columns.into_iter().find(|each| each.name == column) else {
            let reason = format!("column \"{column}\" of relation \"{name}\" does not exist");
            return Err(Error::InvalidQuery(reason));
        };
        if column.numbering == Numbering::None {
            return Ok(None);
        }
        let owner = Some((table.name.clone(), column.name.clone()));
        let owned = self.sequences.iter().find(|each| each.owner == owner);
        let name = match owned {
            Some(sequence) => sequence.name.clone(),
            None => format!("{}_{}_seq", table.name, column.name),
        };
        Ok(Some(format!("public.{}", quote(&name))))
    }

    /// The OID of a table, view, sequence or index by its name, as `'name'::regclass`.
    pub fn relation_oid(&self, name: &str) -> Option<i32> {
        let name = unquote(name);
        let is = |other: &str| other.eq_ignore_ascii_case(&name);
        if let Some(table) = self.tables.iter().find(|table| is(&table.name)) {
            return Some(table_oid(table));
        }
        if let Some(view) = self.views.iter().find(|view| is(&view.name)) {
            return Some(oid_of_name("view", &view.name));
        }
        if let Some(sequence) = self.sequences.iter().find(|sequence| is(&sequence.name)) {
            return Some(oid_of_name("sequence", &sequence.name));
        }
        if let Some(sequence) = self.column_sequences().find(|sequence| is(sequence)) {
            return Some(oid_of_name("sequence", &sequence));
        }
        let indexes = self.indexes();
        let index = indexes.iter().find(|index| is(&index.name));
        index.map(|index| index.oid).or_else(|| catalog_oid(&name))
    }

    /// Returns the triggers of all tables, with their OIDs.
    fn triggers(&self) -> impl Iterator<Item = (i32, &Table, &Trigger)> {
        self.tables.iter().flat_map(|table| {
            table.triggers.iter().map(move |trigger| {
                let name = format!("{}.{}", table.name, trigger.name);
                (oid_of_name("trigger", &name), table, trigger)
            })
        })
    }

    pub fn function(&self, oid: i32) -> Option<&Function> {
        let mut functions = self.functions.iter();
        functions.find(|function| function_oid(&function.name) == oid)
    }

    /// The OID of a function by its name, as `'f'::regproc` or `'f()'::regprocedure` has it.
    pub fn function_oid(&self, name: &str) -> Option<i32> {
        let name = unquote(name.strip_suffix("()").unwrap_or(name));
        let mut functions = self.functions.iter();
        let found = functions.find(|function| function.name.eq_ignore_ascii_case(&name))?;
        Some(function_oid(&found.name))
    }

    /// What `pg_get_constraintdef`, `pg_get_indexdef`, `pg_get_viewdef`, `pg_get_triggerdef` and
    /// `pg_get_functiondef` return. `pretty` is what the client asks for.
    pub fn definition_of(&self, oid: i32, pretty: bool) -> Option<String> {
        if let Some((_, table, trigger)) = self.triggers().find(|(each, ..)| *each == oid) {
            return Some(trigger_definition(table, trigger, !pretty));
        }
        if let Some(function) = self.function(oid) {
            return Some(function_definition(function));
        }
        let constraints = self.constraints();
        if let Some(found) = constraints.iter().find(|each| each.oid == oid) {
            return Some(found.definition.clone());
        }
        let indexes = self.indexes();
        if let Some(found) = indexes.iter().find(|each| each.oid == oid) {
            return Some(found.definition());
        }
        let views = self.views.iter();
        let mut views = views.filter(|view| oid_of_name("view", &view.name) == oid);
        views
            .next()
            .map(|view| format!(" {};", view.query.trim_end_matches(';')))
    }

    /// What `pg_get_indexdef(oid, column, pretty)` returns for a column, counted from 1.
    pub fn index_column(&self, oid: i32, column: usize) -> Option<String> {
        let indexes = self.indexes();
        let found = indexes.iter().find(|each| each.oid == oid)?;
        Some(found.column_definition(column))
    }

    /// Returns the rows of a table of the catalog.
    pub fn rows(&self, name: &str, session: &Session) -> Vec<Vec<Value>> {
        let full_name = name.to_ascii_lowercase();
        let name = table_name(name).expect("a table of the catalog");
        let mut rows = Rows::new(name);
        match name {
            SERIES => {
                let short = full_name.strip_prefix("pg_catalog.").unwrap_or(&full_name);
                let (first, last, step) = series(short).expect("was checked by its name");
                let (first, last, step) = (i64::from(first), i64::from(last), i64::from(step));
                let count = ((last - first) / step + 1).clamp(0, MAX_SERIES);
                for number in (0..count).map(|each| first + each * step) {
                    rows.add(&[("generate_series", Value::Integer(number))]);
                }
            }
            "pg_namespace" => {
                for (oid, name) in [
                    (PG_CATALOG, "pg_catalog"),
                    (PUBLIC, "public"),
                    (INFORMATION_SCHEMA, "information_schema"),
                ] {
                    rows.add(&[
                        ("oid", int(oid)),
                        ("nspname", text(name)),
                        ("nspowner", int(ROLE)),
                    ]);
                }
            }
            "pg_database" => rows.add(&[
                ("oid", int(oid_of_name("database", &session.database))),
                ("datname", text(&session.database)),
                ("datdba", int(ROLE)),
                ("encoding", int(6)),
                ("datlocprovider", text("c")),
                ("datallowconn", yes(true)),
                ("datconnlimit", int(-1)),
                ("dattablespace", int(1663)),
                ("datcollate", text("C.UTF-8")),
                ("datctype", text("C.UTF-8")),
            ]),
            "pg_stat_activity" => {
                let all = session.activities.map(Activities::list);
                for mut client in all.unwrap_or_default() {
                    if session.level < Level::Admin && client.user != session.user {
                        // As in PostgreSQL. It can be of a database that they cannot use.
                        client.statement = "<insufficient privilege>".to_owned();
                        client.application.clear();
                    }
                    let time = |time: Option<SystemTime>| time.map_or(Value::Null, instant);
                    rows.add(&[
                        ("datid", int(oid_of_name("database", &client.database))),
                        ("datname", text(client.database)),
                        ("pid", int(client.pid)),
                        ("leader_pid", Value::Null),
                        ("usesysid", int(ROLE)),
                        ("usename", text(client.user)),
                        ("application_name", text(client.application)),
                        ("client_addr", text(client.address.ip().to_string())),
                        ("client_port", int(client.address.port().into())),
                        ("backend_start", instant(client.connected)),
                        ("xact_start", time(client.transaction)),
                        ("query_start", time(client.began)),
                        ("state_change", instant(client.changed)),
                        ("state", text(client.state.name())),
                        ("backend_xid", Value::Null),
                        ("backend_xmin", Value::Null),
                        ("query_id", Value::Null),
                        ("query", text(client.statement)),
                        ("backend_type", text("client backend")),
                    ]);
                }
            }
            "pg_roles" | "pg_authid" | "pg_user" => {
                let is_admin = session.level == Level::Admin;
                let own = Role {
                    name: session.user.clone(),
                    is_admin,
                };
                // Everything belongs to whoever asks, so they have the number of the owner.
                let mut all = vec![(ROLE, own)];
                if let Some(activities) = session.activities.filter(|_| is_admin) {
                    let others = activities.roles().into_iter();
                    let others = others.filter(|role| role.name != session.user);
                    all.extend((FIRST_OTHER_ROLE..).zip(others));
                }
                for (oid, role) in all {
                    let (user, admin) = (text(role.name), yes(role.is_admin));
                    rows.add(&match name {
                        "pg_user" => vec![
                            ("usename", user),
                            ("usesysid", int(oid)),
                            ("usecreatedb", admin.clone()),
                            ("usesuper", admin),
                            ("passwd", text("********")),
                        ],
                        _ => vec![
                            ("oid", int(oid)),
                            ("rolname", user),
                            ("rolsuper", admin.clone()),
                            ("rolinherit", yes(true)),
                            ("rolcreaterole", admin.clone()),
                            ("rolcreatedb", admin.clone()),
                            ("rolcanlogin", yes(true)),
                            ("rolconnlimit", int(-1)),
                            ("rolbypassrls", admin),
                        ],
                    });
                }
            }
            "pg_settings" => {
                for (setting, value) in SETTINGS {
                    rows.add(&[
                        ("name", text(*setting)),
                        ("setting", text(*value)),
                        ("reset_val", text(*value)),
                        ("boot_val", text(*value)),
                        ("vartype", text("string")),
                        ("context", text("user")),
                        ("source", text("default")),
                        ("pending_restart", yes(false)),
                    ]);
                }
            }
            "pg_am" => {
                rows.add(&[
                    ("oid", int(HEAP)),
                    ("amname", text("heap")),
                    ("amtype", text("t")),
                ]);
                rows.add(&[
                    ("oid", int(TIMESERIES)),
                    ("amname", text("timeseries")),
                    ("amtype", text("t")),
                ]);
                rows.add(&[
                    ("oid", int(QUEUE)),
                    ("amname", text("queue")),
                    ("amtype", text("t")),
                ]);
                rows.add(&[
                    ("oid", int(BTREE)),
                    ("amname", text("btree")),
                    ("amtype", text("i")),
                ]);
                rows.add(&[
                    ("oid", int(GIN)),
                    ("amname", text("gin")),
                    ("amtype", text("i")),
                ]);
            }
            "pg_tablespace" => {
                for (oid, name) in [(1663, "pg_default"), (1664, "pg_global")] {
                    rows.add(&[
                        ("oid", int(oid)),
                        ("spcname", text(name)),
                        ("spcowner", int(ROLE)),
                    ]);
                }
            }
            "pg_collation" => {
                for (oid, name, provider) in [
                    (DEFAULT_COLLATION, "default", "d"),
                    (950, "C", "c"),
                    (951, "POSIX", "c"),
                ] {
                    rows.add(&[
                        ("oid", int(oid)),
                        ("collname", text(name)),
                        ("collnamespace", int(PG_CATALOG)),
                        ("collowner", int(ROLE)),
                        ("collprovider", text(provider)),
                        ("collisdeterministic", yes(true)),
                        ("collencoding", int(-1)),
                    ]);
                }
            }
            "pg_language" => {
                for (oid, name) in [
                    (12, "internal"),
                    (13, "c"),
                    (14, "sql"),
                    (PLPGSQL, "plpgsql"),
                ] {
                    rows.add(&[
                        ("oid", int(oid)),
                        ("lanname", text(name)),
                        ("lanowner", int(ROLE)),
                    ]);
                }
            }
            "pg_type" => self.types(&mut rows),
            "pg_class" => self.classes(&mut rows),
            "pg_attribute" => self.attributes(&mut rows),
            "pg_attrdef" => self.defaults(&mut rows),
            "pg_opclass" => {
                // The second text_ops is for VARCHAR, which uses that of TEXT.
                for (name, type_oid) in BTREE_CLASSES.iter().filter(|(_, of)| *of != 1043) {
                    rows.add(&[
                        ("oid", int(oid_of_name("operator class", name))),
                        ("opcmethod", int(BTREE)),
                        ("opcname", text(*name)),
                        ("opcnamespace", int(PG_CATALOG)),
                        ("opcowner", int(ROLE)),
                        ("opcfamily", int(oid_of_name("operator family", name))),
                        ("opcintype", int(*type_oid)),
                        ("opcdefault", yes(true)),
                    ]);
                }
            }
            "information_schema.columns" => self.information_columns(&mut rows, session),
            "information_schema.table_constraints"
            | "information_schema.constraint_column_usage"
            | "information_schema.key_column_usage" => {
                self.information_constraints(name, &mut rows, session);
            }
            "information_schema.sequences" => {
                for sequence in &self.sequences {
                    rows.add(&[
                        ("sequence_catalog", text(&session.database)),
                        ("sequence_schema", text("public")),
                        ("sequence_name", text(&sequence.name)),
                        ("data_type", text("bigint")),
                        ("numeric_precision", int(64)),
                        ("numeric_precision_radix", int(2)),
                        ("numeric_scale", int(0)),
                        ("start_value", text(sequence.start.to_string())),
                        ("minimum_value", text("1")),
                        ("maximum_value", text(i64::MAX.to_string())),
                        ("increment", text("1")),
                        ("cycle_option", text("NO")),
                    ]);
                }
            }
            "pg_trigger" => self.trigger_rows(&mut rows),
            "pg_proc" => {
                for function in &self.functions {
                    rows.add(&[
                        ("oid", int(function_oid(&function.name))),
                        ("proname", text(&function.name)),
                        ("pronamespace", int(PUBLIC)),
                        ("proowner", int(ROLE)),
                        ("prolang", int(PLPGSQL)),
                        ("procost", Value::Real(100.0)),
                        ("prosupport", text("-")),
                        ("prokind", text("f")),
                        ("provolatile", text("v")),
                        ("proparallel", text("u")),
                        ("prorettype", int(types::TRIGGER)),
                        ("proargtypes", text("")),
                        ("prosrc", text(&function.body)),
                    ]);
                }
            }
            "information_schema.triggers" => self.information_triggers(&mut rows, session),
            "pg_index" => self.index_rows(&mut rows),
            "pg_constraint" => self.constraint_rows(&mut rows),
            "pg_sequence" => {
                for sequence in &self.sequences {
                    rows.add(&[
                        ("seqrelid", int(oid_of_name("sequence", &sequence.name))),
                        ("seqtypid", int(20)),
                        ("seqstart", Value::Integer(sequence.start)),
                        ("seqincrement", Value::Integer(1)),
                        ("seqmax", Value::Integer(i64::MAX)),
                        ("seqmin", Value::Integer(1)),
                        ("seqcache", Value::Integer(1)),
                    ]);
                }
            }
            "pg_tables" => {
                for table in &self.tables {
                    rows.add(&[
                        ("schemaname", text("public")),
                        ("tablename", text(&table.name)),
                        ("tableowner", text(&session.user)),
                        (
                            "hasindexes",
                            yes(!table.indexes.is_empty() || !table.searches.is_empty()),
                        ),
                    ]);
                }
            }
            "pg_views" => {
                for view in &self.views {
                    rows.add(&[
                        ("schemaname", text("public")),
                        ("viewname", text(&view.name)),
                        ("viewowner", text(&session.user)),
                        ("definition", text(&view.query)),
                    ]);
                }
            }
            "pg_indexes" => {
                for index in self.indexes() {
                    rows.add(&[
                        ("schemaname", text("public")),
                        ("tablename", text(&index.table.name)),
                        ("indexname", text(&index.name)),
                        ("indexdef", text(index.definition())),
                    ]);
                }
            }
            // Also those of columns that get numbers, as PostgreSQL has a sequence for each.
            "pg_sequences" => {
                let explicit = (self.sequences.iter())
                    .map(|sequence| (sequence.name.clone(), sequence.start, Type::Integer));
                let of_columns = self.column_sequences_with_types();
                for (name, start, number_type) in explicit.chain(of_columns) {
                    let (oid, _) = types::of_column(number_type, Size::Any);
                    let largest = match number_type {
                        Type::Int16 => i64::from(i16::MAX),
                        Type::Int32 => i64::from(i32::MAX),
                        _ => i64::MAX,
                    };
                    rows.add(&[
                        ("schemaname", text("public")),
                        ("sequencename", text(&name)),
                        ("sequenceowner", text(&session.user)),
                        ("data_type", text(types::format(oid, None))),
                        ("start_value", Value::Integer(start)),
                        ("min_value", Value::Integer(1)),
                        ("max_value", Value::Integer(largest)),
                        ("increment_by", Value::Integer(1)),
                        ("cycle", yes(false)),
                        ("cache_size", Value::Integer(1)),
                    ]);
                }
            }
            "pg_stat_user_indexes" | "pg_stat_all_indexes" => {
                for index in self.indexes() {
                    rows.add(&[
                        ("relid", int(table_oid(index.table))),
                        ("indexrelid", int(index.oid)),
                        ("schemaname", text("public")),
                        ("relname", text(&index.table.name)),
                        ("indexrelname", text(&index.name)),
                        ("idx_scan", Value::Integer(0)),
                        ("idx_tup_read", Value::Integer(0)),
                        ("idx_tup_fetch", Value::Integer(0)),
                    ]);
                }
            }
            "pg_get_keywords" => {
                for word in crate::sql::parser::KEYWORDS {
                    rows.add(&[
                        ("word", text(word.to_ascii_lowercase())),
                        ("catcode", text("U")),
                        ("barelabel", yes(true)),
                        ("catdesc", text("unreserved")),
                        ("baredesc", text("can be bare label")),
                    ]);
                }
            }
            // What does not exist here.
            _ => {}
        }
        rows.rows
    }

    fn types(&self, rows: &mut Rows<'_>) {
        for each in types::BASE_TYPES
            .iter()
            .chain(&types::array_types().collect::<Vec<_>>())
        {
            let is_text = matches!(each.oid, 25 | 1042 | 1043 | 19);
            let input = match each.element {
                0 => format!("{}in", each.name),
                _ => "array_in".to_owned(),
            };
            rows.add(&[
                ("oid", int(each.oid)),
                ("typname", text(each.name)),
                ("typnamespace", int(PG_CATALOG)),
                ("typowner", int(ROLE)),
                ("typlen", int(each.length.into())),
                ("typbyval", yes((1..=8).contains(&each.length))),
                ("typtype", text(each.kind)),
                ("typcategory", text(each.category)),
                ("typispreferred", yes(false)),
                ("typisdefined", yes(true)),
                ("typdelim", text(",")),
                ("typelem", int(each.element)),
                ("typarray", int(each.array)),
                ("typinput", text(input)),
                ("typalign", text(if each.length == 8 { "d" } else { "i" })),
                (
                    "typstorage",
                    text(if each.length == -1 { "x" } else { "p" }),
                ),
                ("typtypmod", int(-1)),
                (
                    "typcollation",
                    int(if is_text { DEFAULT_COLLATION } else { 0 }),
                ),
            ]);
        }
    }

    fn classes(&self, rows: &mut Rows<'_>) {
        let indexes = self.indexes();
        let constraints = self.constraints();
        for table in &self.tables {
            let has_index = indexes.iter().any(|each| std::ptr::eq(each.table, table));
            let checks = constraints
                .iter()
                .filter(|each| std::ptr::eq(each.table, table) && each.kind == "c");
            // In PostgreSQL, a foreign key is kept by triggers on both tables. psql shows
            // foreign keys only for a table that has them.
            let has_triggers = !table.triggers.is_empty()
                || constraints.iter().any(|each| {
                    let parent = each.parent.as_ref().map(|parent| parent.0);
                    std::ptr::eq(each.table, table) && each.kind == "f"
                        || parent.is_some_and(|parent| std::ptr::eq(parent, table))
                });
            rows.add(&class(
                table_oid(table),
                &table.name,
                "r",
                match (&table.series, &table.queue) {
                    (Some(_), _) => TIMESERIES,
                    (_, Some(_)) => QUEUE,
                    _ => HEAP,
                },
                &[
                    ("relnatts", int(table.visible_columns().len() as i32)),
                    ("relhasindex", yes(has_index)),
                    ("relchecks", int(checks.count() as i32)),
                    ("relhastriggers", yes(has_triggers)),
                ],
            ));
        }
        for (view, columns) in self.views.iter().zip(&self.view_columns) {
            rows.add(&class(
                oid_of_name("view", &view.name),
                &view.name,
                "v",
                0,
                &[
                    ("relnatts", int(columns.len() as i32)),
                    ("relhasrules", yes(true)),
                ],
            ));
        }
        for sequence in &self.sequences {
            rows.add(&class(
                oid_of_name("sequence", &sequence.name),
                &sequence.name,
                "S",
                0,
                &[("relnatts", int(3))],
            ));
        }
        for index in &indexes {
            rows.add(&class(
                index.oid,
                &index.name,
                "i",
                if index.is_full_text { GIN } else { BTREE },
                &[("relnatts", int(index.columns.len() as i32))],
            ));
        }
    }

    fn attributes(&self, rows: &mut Rows<'_>) {
        for table in &self.tables {
            for (position, column) in table.visible_columns().iter().enumerate() {
                let (type_oid, modifier) = types::of_column(column.column_type, column.size);
                let identity = match column.numbering {
                    Numbering::None | Numbering::Serial => "",
                    Numbering::IfMissing => "d",
                    Numbering::Always => "a",
                };
                let is_text = matches!(column.column_type, Type::Text | Type::Character);
                rows.add(&[
                    ("attrelid", int(table_oid(table))),
                    ("attname", text(&column.name)),
                    ("atttypid", int(type_oid)),
                    (
                        "attlen",
                        int(types::find(type_oid).map_or(-1, |found| found.length.into())),
                    ),
                    ("attnum", int(position as i32 + 1)),
                    ("attcacheoff", int(-1)),
                    ("atttypmod", int(modifier)),
                    ("attnotnull", yes(column.not_null)),
                    ("atthasdef", yes(self.default_text(table, column).is_some())),
                    ("attidentity", text(identity)),
                    ("attislocal", yes(true)),
                    ("attstorage", text(storage(type_oid))),
                    ("attalign", text("i")),
                    (
                        "attcollation",
                        int(if is_text { DEFAULT_COLLATION } else { 0 }),
                    ),
                    ("attstattarget", int(-1)),
                ]);
            }
        }
        for (view, columns) in self.views.iter().zip(&self.view_columns) {
            for (position, (name, column_type)) in columns.iter().enumerate() {
                // A column that is always NULL is a text, as in PostgreSQL.
                let (type_oid, modifier) =
                    types::of_column(column_type.unwrap_or(Type::Text), Size::Any);
                rows.add(&[
                    ("attrelid", int(oid_of_name("view", &view.name))),
                    ("attname", text(name)),
                    ("atttypid", int(type_oid)),
                    (
                        "attlen",
                        int(types::find(type_oid).map_or(-1, |found| found.length.into())),
                    ),
                    ("attnum", int(position as i32 + 1)),
                    ("attcacheoff", int(-1)),
                    ("atttypmod", int(modifier)),
                    ("attislocal", yes(true)),
                    ("attstorage", text(storage(type_oid))),
                    ("attalign", text("i")),
                    ("attstattarget", int(-1)),
                ]);
            }
        }
        for index in self.indexes() {
            for (position, column) in index.columns.iter().enumerate() {
                let column = index.table.key_column(*column);
                let (type_oid, modifier) = types::of_column(column.column_type, column.size);
                rows.add(&[
                    ("attrelid", int(index.oid)),
                    ("attname", text(&column.name)),
                    ("atttypid", int(type_oid)),
                    ("attnum", int(position as i32 + 1)),
                    ("atttypmod", int(modifier)),
                    ("attislocal", yes(true)),
                ]);
            }
        }
    }

    /// `information_schema.columns`, as PostgreSQL has it, of tables and views.
    fn information_columns(&self, rows: &mut Rows<'_>, session: &Session) {
        let tables = self.tables.iter().map(|table| {
            let columns = table.visible_columns().iter();
            let columns = columns.map(|column| (column.name.as_str(), Some(column)));
            (&table.name, columns.collect::<Vec<_>>(), true)
        });
        let views = self
            .views
            .iter()
            .zip(&self.view_columns)
            .map(|(view, columns)| {
                let columns = columns.iter().map(|(name, _)| (name.as_str(), None));
                (&view.name, columns.collect::<Vec<_>>(), false)
            });
        let view_types = self.view_columns.iter().flatten().map(|(_, found)| *found);
        let mut view_types = view_types.collect::<Vec<_>>().into_iter();
        for (table, columns, is_table) in tables.chain(views) {
            for (position, (name, column)) in columns.into_iter().enumerate() {
                let (column_type, size) = match column {
                    Some(column) => (column.column_type, column.size),
                    None => (view_types.next().flatten().unwrap_or(Type::Text), Size::Any),
                };
                let (type_oid, _) = types::of_column(column_type, size);
                let found = types::find(type_oid);
                let data_type = types::format(type_oid, None);
                let data_type = match data_type.as_str() {
                    "bpchar" => "character".to_owned(),
                    _ => data_type,
                };
                let integer = |value: Option<u32>| {
                    value.map_or(Value::Null, |value| Value::Integer(value.into()))
                };
                let length = match size {
                    Size::Characters(most) => Some(most),
                    _ => None,
                };
                let (precision, radix, scale) = match (column_type, size) {
                    (Type::Integer, _) => (Some(64), Some(2), Some(0)),
                    (Type::Int32, _) => (Some(32), Some(2), Some(0)),
                    (Type::Int16, _) => (Some(16), Some(2), Some(0)),
                    (Type::Real, _) => (Some(53), Some(2), None),
                    (Type::Decimal, Size::Digits { precision, scale }) => {
                        (Some(u32::from(precision)), Some(10), Some(u32::from(scale)))
                    }
                    (Type::Decimal, _) => (None, Some(10), None),
                    _ => (None, None, None),
                };
                let datetime = match (column_type, size) {
                    (Type::Date, _) => Some(0),
                    (Type::Timestamp | Type::Instant, Size::Fraction(digits)) => {
                        Some(u32::from(digits))
                    }
                    (Type::Timestamp | Type::Instant, _) => Some(6),
                    _ => None,
                };
                let not_null = column.is_some_and(|column| column.not_null);
                let identity = match column.map_or(Numbering::None, |column| column.numbering) {
                    // A default, and not an identity column.
                    Numbering::Serial => Numbering::None,
                    numbering => numbering,
                };
                let yes_no = |value: bool| text(if value { "YES" } else { "NO" });
                let mut values = vec![
                    ("table_catalog", text(&session.database)),
                    ("table_schema", text("public")),
                    ("table_name", text(table)),
                    ("column_name", text(name)),
                    ("ordinal_position", int(position as i32 + 1)),
                    ("is_nullable", yes_no(!not_null)),
                    ("data_type", text(data_type)),
                    ("character_maximum_length", integer(length)),
                    ("numeric_precision", integer(precision)),
                    ("numeric_precision_radix", integer(radix)),
                    ("numeric_scale", integer(scale)),
                    ("datetime_precision", integer(datetime)),
                    ("udt_catalog", text(&session.database)),
                    ("udt_schema", text("pg_catalog")),
                    ("udt_name", text(found.map_or("text", |found| found.name))),
                    ("dtd_identifier", text((position + 1).to_string())),
                    ("is_self_referencing", text("NO")),
                    ("is_identity", yes_no(identity != Numbering::None)),
                    ("identity_cycle", text("NO")),
                    ("is_generated", text("NEVER")),
                    ("is_updatable", yes_no(is_table)),
                ];
                let of_table = self.tables.iter().find(|each| each.name == *table);
                let default = column.zip(of_table);
                if let Some(default) =
                    default.and_then(|(column, of)| self.default_text(of, column))
                {
                    values.push(("column_default", text(default)));
                }
                match identity {
                    Numbering::None | Numbering::Serial => {}
                    Numbering::IfMissing => {
                        values.push(("identity_generation", text("BY DEFAULT")))
                    }
                    Numbering::Always => values.push(("identity_generation", text("ALWAYS"))),
                }
                // Numbers count by one from the start, up to the largest of the type.
                if identity != Numbering::None {
                    let owner = Some((table.to_owned(), name.to_owned()));
                    let owned = self.sequences.iter().find(|each| each.owner == owner);
                    let start = owned.map_or(1, |sequence| sequence.start);
                    let largest = match column_type {
                        Type::Int16 => i64::from(i16::MAX),
                        Type::Int32 => i64::from(i32::MAX),
                        _ => i64::MAX,
                    };
                    values.push(("identity_start", text(start.to_string())));
                    values.push(("identity_increment", text("1")));
                    values.push(("identity_maximum", text(largest.to_string())));
                    values.push(("identity_minimum", text("1")));
                }
                rows.add(&values);
            }
        }
    }

    /// The constraints of `information_schema`, one table of it at a time. Unlike PostgreSQL,
    /// there is no row for NOT NULL, and checks use no columns.
    fn information_constraints(&self, name: &str, rows: &mut Rows<'_>, session: &Session) {
        let text = |value: &str| Value::Text(value.to_owned());
        let indexes = self.indexes();
        for constraint in self.constraints() {
            let table = constraint.table;
            let named = [
                ("constraint_catalog", text(&session.database)),
                ("constraint_schema", text("public")),
                ("constraint_name", text(&constraint.name)),
            ];
            let of_table = |table: &Table| {
                [
                    ("table_catalog", text(&session.database)),
                    ("table_schema", text("public")),
                    ("table_name", text(&table.name)),
                ]
            };
            match name {
                "information_schema.table_constraints" => {
                    let kind = match constraint.kind {
                        "p" => "PRIMARY KEY",
                        "u" => "UNIQUE",
                        "f" => "FOREIGN KEY",
                        _ => "CHECK",
                    };
                    let nulls_distinct = match constraint.kind {
                        "p" | "u" => text("YES"),
                        _ => Value::Null,
                    };
                    let mut values = named.to_vec();
                    values.extend(of_table(table));
                    values.extend([
                        ("constraint_type", text(kind)),
                        ("is_deferrable", text("NO")),
                        ("initially_deferred", text("NO")),
                        ("enforced", text("YES")),
                        ("nulls_distinct", nulls_distinct),
                    ]);
                    rows.add(&values);
                }
                // The columns that it uses: for a foreign key, those of the other table.
                "information_schema.constraint_column_usage" => {
                    let (used, columns) = match &constraint.parent {
                        Some((parent, columns, ..)) => (*parent, columns),
                        None => (table, &constraint.columns),
                    };
                    let mut columns: Vec<_> = columns.iter().collect();
                    columns.sort_unstable();
                    for column in columns {
                        let mut values = of_table(used).to_vec();
                        values.push(("column_name", text(&used.columns[*column].name)));
                        values.extend(named.clone());
                        rows.add(&values);
                    }
                }
                // The columns of keys, in their order, in the table of the constraint.
                _ if constraint.kind == "c" => {}
                _ => {
                    for (position, column) in constraint.columns.iter().enumerate() {
                        // For a foreign key, where the column is in the key of the other table.
                        let in_unique =
                            constraint.parent.as_ref().map(|(_, parents, index, ..)| {
                                let key = indexes.iter().find(|each| each.oid == *index);
                                let key = key.map_or(&parents[..], |key| &key.columns[..]);
                                let found = key.iter().position(|each| *each == parents[position]);
                                Value::Integer(found.unwrap_or(position) as i64 + 1)
                            });
                        let mut values = named.to_vec();
                        values.extend(of_table(table));
                        values.extend([
                            ("column_name", text(&table.columns[*column].name)),
                            ("ordinal_position", Value::Integer(position as i64 + 1)),
                            (
                                "position_in_unique_constraint",
                                in_unique.unwrap_or(Value::Null),
                            ),
                        ]);
                        rows.add(&values);
                    }
                }
            }
        }
    }

    fn defaults(&self, rows: &mut Rows<'_>) {
        for table in &self.tables {
            for (position, column) in table.visible_columns().iter().enumerate() {
                if let Some(default) = self.default_text(table, column) {
                    rows.add(&[
                        (
                            "oid",
                            int(oid_of_name(
                                "default",
                                &format!("{}.{}", table.name, column.name),
                            )),
                        ),
                        ("adrelid", int(table_oid(table))),
                        ("adnum", int(position as i32 + 1)),
                        ("adbin", text(default)),
                    ]);
                }
            }
        }
    }

    fn index_rows(&self, rows: &mut Rows<'_>) {
        for index in self.indexes() {
            let options = index.descending.iter().map(|descending| match descending {
                // Descending, and so NULL first, as PostgreSQL has it then.
                true => "3",
                false => "0",
            });
            let zeros = || vec!["0"; index.columns.len()].join(" ");
            let classes = index.columns.iter().map(|column| {
                let column = index.table.key_column(*column);
                let (type_oid, _) = types::of_column(column.column_type, column.size);
                let class = BTREE_CLASSES.iter().find(|(_, of)| *of == type_oid);
                class
                    .map_or(0, |(name, _)| oid_of_name("operator class", name))
                    .to_string()
            });
            let classes = classes.collect::<Vec<_>>().join(" ");
            rows.add(&[
                ("indexrelid", int(index.oid)),
                ("indrelid", int(table_oid(index.table))),
                ("indnatts", int(index.columns.len() as i32)),
                ("indnkeyatts", int(index.columns.len() as i32)),
                ("indisunique", yes(index.unique)),
                ("indisprimary", yes(index.primary)),
                ("indimmediate", yes(true)),
                ("indisvalid", yes(true)),
                ("indisready", yes(true)),
                ("indislive", yes(true)),
                ("indkey", text(index.keys())),
                ("indcollation", text(zeros())),
                ("indclass", text(classes)),
                ("indoption", text(options.collect::<Vec<_>>().join(" "))),
                ("indexprs", index.expressions().map_or(Value::Null, text)),
                ("indpred", index.condition.clone().map_or(Value::Null, text)),
            ]);
        }
    }

    fn trigger_rows(&self, rows: &mut Rows<'_>) {
        for (oid, table, trigger) in self.triggers() {
            // As in PostgreSQL.
            let bits = [
                (trigger.for_each_row, 1),
                (trigger.timing == Timing::Before, 2),
                (trigger.events.insert, 4),
                (trigger.events.delete, 8),
                (trigger.events.update, 16),
            ];
            let bits = bits.iter().map(|(is_set, bit)| i32::from(*is_set) * bit);
            let columns = trigger.update_columns.iter();
            let columns: Vec<_> = columns.map(|column| (column + 1).to_string()).collect();
            // Each one ends with a zero byte.
            let arguments = trigger.arguments.iter();
            let arguments = arguments.flat_map(|text| text.bytes().chain([0]));
            rows.add(&[
                ("oid", int(oid)),
                ("tgrelid", int(table_oid(table))),
                ("tgname", text(&trigger.name)),
                ("tgfoid", int(function_oid(&trigger.function))),
                ("tgtype", int(bits.sum())),
                (
                    "tgenabled",
                    text(if trigger.is_disabled { "D" } else { "O" }),
                ),
                ("tgnargs", int(trigger.arguments.len() as i32)),
                ("tgattr", text(columns.join(" "))),
                ("tgargs", Value::Blob(arguments.collect())),
                (
                    "tgqual",
                    trigger.condition.as_ref().map_or(Value::Null, text),
                ),
            ]);
        }
    }

    /// `information_schema.triggers`, which has a row for each event of a trigger.
    fn information_triggers(&self, rows: &mut Rows<'_>, session: &Session) {
        for (_, table, trigger) in self.triggers() {
            let events = [
                (trigger.events.insert, Event::Insert, "INSERT"),
                (trigger.events.delete, Event::Delete, "DELETE"),
                (trigger.events.update, Event::Update, "UPDATE"),
            ];
            for (_, event, event_name) in events.into_iter().filter(|(is_for, ..)| *is_for) {
                // Its place among those that run at the same moment. They are sorted.
                let before = table.triggers.iter().filter(|each| {
                    let is_for = match event {
                        Event::Insert => each.events.insert,
                        Event::Update => each.events.update,
                        Event::Delete => each.events.delete,
                    };
                    is_for
                        && (each.timing, each.for_each_row)
                            == (trigger.timing, trigger.for_each_row)
                });
                let order = before.take_while(|each| each.name != trigger.name).count() + 1;
                let condition = trigger.condition.as_ref();
                rows.add(&[
                    ("trigger_catalog", text(&session.database)),
                    ("trigger_schema", text("public")),
                    ("trigger_name", text(&trigger.name)),
                    ("event_manipulation", text(event_name)),
                    ("event_object_catalog", text(&session.database)),
                    ("event_object_schema", text("public")),
                    ("event_object_table", text(&table.name)),
                    ("action_order", int(order as i32)),
                    (
                        "action_condition",
                        condition.map_or(Value::Null, |each| text(format!("({each})"))),
                    ),
                    ("action_statement", text(action(trigger))),
                    (
                        "action_orientation",
                        text(if trigger.for_each_row {
                            "ROW"
                        } else {
                            "STATEMENT"
                        }),
                    ),
                    ("action_timing", text(timing(trigger))),
                ]);
            }
        }
    }

    fn constraint_rows(&self, rows: &mut Rows<'_>) {
        let indexes = self.indexes();
        for each in self.constraints() {
            let numbers = |columns: &[usize]| array(columns.iter().map(|column| column + 1));
            let mut values = vec![
                ("oid", int(each.oid)),
                ("conname", text(&each.name)),
                ("connamespace", int(PUBLIC)),
                ("contype", text(each.kind)),
                ("condeferrable", yes(false)),
                ("condeferred", yes(false)),
                ("convalidated", yes(true)),
                ("conrelid", int(table_oid(each.table))),
                ("conislocal", yes(true)),
                ("connoinherit", yes(each.kind == "c")),
                ("confupdtype", text(" ")),
                ("confdeltype", text(" ")),
                ("confmatchtype", text(" ")),
            ];
            if !each.columns.is_empty() {
                values.push(("conkey", numbers(&each.columns)));
            }
            if each.kind == "p" || each.kind == "u" {
                let index = indexes.iter().find(|index| {
                    std::ptr::eq(index.table, each.table)
                        && match each.kind {
                            "p" => index.primary,
                            _ => index.is_constraint && index.name == each.name,
                        }
                });
                values.push(("conindid", int(index.map_or(0, |index| index.oid))));
            }
            if let Some((parent, columns, index, action, update_action)) = &each.parent {
                values.extend([
                    ("confrelid", int(table_oid(parent))),
                    ("confkey", numbers(columns)),
                    ("conindid", int(*index)),
                    ("confupdtype", text(*update_action)),
                    ("confdeltype", text(*action)),
                    ("confmatchtype", text("s")),
                ]);
            }
            if let Some(condition) = &each.condition {
                values.push(("conbin", text(condition)));
            }
            rows.add(&values);
        }
    }
}

fn function_oid(name: &str) -> i32 {
    oid_of_name("function", name)
}

fn timing(trigger: &Trigger) -> &'static str {
    match trigger.timing {
        Timing::Before => "BEFORE",
        Timing::After => "AFTER",
    }
}

fn action(trigger: &Trigger) -> String {
    let arguments = trigger.arguments.iter();
    let arguments = arguments.map(|text| format!("'{}'", text.replace('\'', "''")));
    let arguments = arguments.collect::<Vec<_>>().join(", ");
    format!("EXECUTE FUNCTION {}({arguments})", quote(&trigger.function))
}

/// Returns the statement that creates a trigger, as `pg_get_triggerdef` writes it.
/// `with_schema` puts `public.` before the table.
pub fn trigger_definition(table: &Table, trigger: &Trigger, with_schema: bool) -> String {
    let mut events = Vec::new();
    if trigger.events.insert {
        events.push("INSERT".to_owned());
    }
    if trigger.events.delete {
        events.push("DELETE".to_owned());
    }
    if trigger.events.update {
        events.push(match trigger.update_columns.is_empty() {
            true => "UPDATE".to_owned(),
            false => format!("UPDATE OF {}", names(table, &trigger.update_columns)),
        });
    }
    let level = if trigger.for_each_row {
        "ROW"
    } else {
        "STATEMENT"
    };
    let condition = match &trigger.condition {
        // It can end with a comment.
        Some(condition) if condition.contains("--") => format!(" WHEN ({condition}\n)"),
        Some(condition) => format!(" WHEN ({condition})"),
        None => String::new(),
    };
    format!(
        "CREATE TRIGGER {} {} {} ON {}{} FOR EACH {level}{condition} {}",
        quote(&trigger.name),
        timing(trigger),
        events.join(" OR "),
        if with_schema { "public." } else { "" },
        quote(&table.name),
        action(trigger),
    )
}

/// Returns the statement that creates a function, as `pg_get_functiondef` writes it.
pub fn function_definition(function: &Function) -> String {
    let mut delimiter = "$function".to_owned();
    while function.body.contains(&delimiter) {
        delimiter.push('x');
    }
    format!(
        "CREATE OR REPLACE FUNCTION public.{}()\n RETURNS trigger\n LANGUAGE plpgsql\n\
         AS {delimiter}${}{delimiter}$\n",
        quote(&function.name),
        function.body,
    )
}

/// A row of `pg_class`.
fn class<'a>(
    oid: i32,
    name: &str,
    kind: &str,
    method: i32,
    others: &[(&'a str, Value)],
) -> Vec<(&'a str, Value)> {
    let mut values = vec![
        ("oid", int(oid)),
        ("relname", text(name)),
        ("relnamespace", int(PUBLIC)),
        ("relowner", int(ROLE)),
        ("relam", int(method)),
        ("relfilenode", int(oid)),
        ("relpages", int(0)),
        ("reltuples", Value::Real(-1.0)),
        ("relpersistence", text("p")),
        ("relkind", text(kind)),
        ("relreplident", text(if kind == "r" { "d" } else { "n" })),
    ];
    // Tables, views and sequences have a type of their rows, which tools look for.
    if matches!(kind, "r" | "v" | "S") {
        values.push(("reltype", int(oid_of_name("row type", name))));
    }
    values.extend(others.iter().cloned());
    values
}

/// The operator class that a btree index uses by default for each type, as `pg_opclass` has
/// them, by the OID of the type. A VARCHAR uses that of TEXT, as in PostgreSQL.
const BTREE_CLASSES: &[(&str, i32)] = &[
    ("bool_ops", 16),
    ("bytea_ops", 17),
    ("int8_ops", 20),
    ("int2_ops", 21),
    ("int4_ops", 23),
    ("text_ops", 25),
    ("float8_ops", 701),
    ("bpchar_ops", 1042),
    ("text_ops", 1043),
    ("date_ops", 1082),
    ("timestamp_ops", 1114),
    ("timestamptz_ops", 1184),
    ("numeric_ops", 1700),
    ("uuid_ops", 2950),
    ("jsonb_ops", 3802),
];

/// The default of a column, as SQL.
impl Snapshot {
    /// The default of a column as `pg_get_expr` writes it.
    fn default_text(&self, table: &Table, column: &Column) -> Option<String> {
        if column.numbering != Numbering::Serial {
            return default_text(column);
        }
        let sequence = self
            .serial_sequence(&quote(&table.name), &column.name)
            .ok()??;
        let sequence = sequence.strip_prefix("public.").unwrap_or(&sequence);
        Some(format!(
            "nextval('{}'::regclass)",
            sequence.replace('\'', "''")
        ))
    }
}

fn default_text(column: &Column) -> Option<String> {
    match &column.default {
        DefaultValue::Constant(Value::Null) => None,
        DefaultValue::Constant(value) => Some(literal(value)),
        DefaultValue::Now => Some("now()".to_owned()),
        DefaultValue::RandomUuid => Some("gen_random_uuid()".to_owned()),
    }
}

fn literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_owned(),
        Value::Boolean(value) => value.to_string(),
        Value::Integer(value) => value.to_string(),
        Value::Real(value) => crate::relational::show_real(*value),
        Value::Decimal(value) => value.to_string(),
        other => {
            let text = crate::sql::expression::as_text(other).unwrap_or_default();
            format!("'{}'", text.replace('\'', "''"))
        }
    }
}

/// The OIDs of the tables of the catalog itself, which `'pg_class'::regclass` and the like
/// are compared with.
pub fn catalog_oid(name: &str) -> Option<i32> {
    let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    Some(match name {
        "pg_type" => 1247,
        "pg_attribute" => 1249,
        "pg_proc" => 1255,
        "pg_class" => 1259,
        "pg_database" => 1262,
        "pg_authid" => 1260,
        "pg_constraint" => 2606,
        "pg_namespace" => 2615,
        "pg_index" => 2610,
        "pg_trigger" => 2620,
        "pg_rewrite" => 2618,
        "pg_description" => 2609,
        "pg_attrdef" => 2604,
        "pg_am" => 2601,
        "pg_language" => 2612,
        "pg_collation" => 3456,
        "pg_tablespace" => 1213,
        "pg_sequence" => 2224,
        _ => return None,
    })
}

/// Returns the value of a setting, as `current_setting` does without SET.
pub(super) fn setting(name: &str) -> Option<&'static str> {
    let mut settings = SETTINGS.iter();
    let found = settings.find(|(each, _)| each.eq_ignore_ascii_case(name));
    found.map(|(_, value)| *value)
}

/// What `pg_settings` shows. Changes with SET are not in it.
const SETTINGS: &[(&str, &str)] = &[
    ("client_encoding", "UTF8"),
    ("DateStyle", "ISO, MDY"),
    ("default_transaction_isolation", "serializable"),
    ("integer_datetimes", "on"),
    ("IntervalStyle", "postgres"),
    ("max_identifier_length", "63"),
    // As in PostgreSQL. JDBC reads foreign keys with it.
    ("max_index_keys", "32"),
    ("search_path", "\"$user\", public"),
    ("server_encoding", "UTF8"),
    ("server_version", super::SERVER_VERSION),
    ("server_version_num", super::SERVER_VERSION_NUMBER),
    ("standard_conforming_strings", "on"),
    ("TimeZone", "UTC"),
    ("transaction_isolation", "serializable"),
];
