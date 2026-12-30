//! Prints rows and table definitions.

use std::{
    fmt::Write as _,
    io::{self, Write as _},
};

use unicode_width::UnicodeWidthStr;
use visaldb::{
    btree::Order,
    relational::{DefaultValue, Function, Numbering, OnDelete, Table, Type, Value, View},
    sql::{
        QueryResult,
        pg::{function_definition, trigger_definition},
    },
};

/// Unlike `print!`, returns an error if nobody reads the output any more.
pub fn write(text: &str) -> io::Result<()> {
    let mut output = io::stdout().lock();
    output.write_all(text.as_bytes())?;
    output.flush()
}

pub fn print_rows(result: &QueryResult, as_csv: bool) -> io::Result<()> {
    let mut output = io::BufWriter::new(io::stdout().lock());
    match as_csv {
        true => write_csv(&mut output, result)?,
        false => write_table(&mut output, result)?,
    }
    output.flush()
}

fn write_csv(output: &mut impl io::Write, result: &QueryResult) -> io::Result<()> {
    let names = result.columns.iter().map(|name| quote_csv(name));
    writeln!(output, "{}", names.collect::<Vec<_>>().join(","))?;
    for row in &result.rows {
        let values = row.iter().map(|value| match value {
            Value::Null => String::new(),
            Value::Text(text) => quote_csv(text),
            Value::Json(_) | Value::Jsonb(_) => quote_csv(&show(value)),
            other => show(other),
        });
        writeln!(output, "{}", values.collect::<Vec<_>>().join(","))?;
    }
    Ok(())
}

/// An empty text has quotes, so that it is not the same as NULL.
fn quote_csv(text: &str) -> String {
    match text.is_empty() || text.contains([',', '"', '\n', '\r']) {
        true => format!("\"{}\"", text.replace('"', "\"\"")),
        false => text.to_owned(),
    }
}

fn write_table(output: &mut impl io::Write, result: &QueryResult) -> io::Result<()> {
    let names: Vec<_> = result
        .columns
        .iter()
        .map(|name| on_one_line(name))
        .collect();
    let rows = result.rows.iter().map(|row| {
        let values = row.iter().map(|value| on_one_line(&show(value)));
        values.collect::<Vec<_>>()
    });
    let rows: Vec<_> = rows.collect();
    let mut widths: Vec<_> = names.iter().map(|name| name.width()).collect();
    for row in &rows {
        for (width, value) in widths.iter_mut().zip(row) {
            *width = value.width().max(*width);
        }
    }

    let lines = widths.iter().map(|width| "-".repeat(*width));
    write_line(output, &names, &widths, |_| false)?;
    writeln!(output, "{}", lines.collect::<Vec<_>>().join("-+-"))?;
    for (row, values) in result.rows.iter().zip(&rows) {
        let is_number = |column: usize| {
            matches!(
                row[column],
                Value::Integer(_) | Value::Real(_) | Value::Decimal(_)
            )
        };
        write_line(output, values, &widths, is_number)?;
    }
    Ok(())
}

fn write_line(
    output: &mut impl io::Write,
    values: &[String],
    widths: &[usize],
    is_right: impl Fn(usize) -> bool,
) -> io::Result<()> {
    let mut line = String::new();
    for (column, (value, width)) in values.iter().zip(widths).enumerate() {
        if column > 0 {
            line.push_str(" | ");
        }
        let space = " ".repeat(width - value.width());
        match is_right(column) {
            true => line.extend([space.as_str(), value]),
            false => line.extend([value.as_str(), &space]),
        }
    }
    writeln!(output, "{}", line.trim_end())
}

/// Shows special characters as `\n` and so on. They would break the table, and some can
/// even control the terminal.
fn on_one_line(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for character in text.chars() {
        match character.is_control() {
            true => result.extend(character.escape_default()),
            false => result.push(character),
        }
    }
    result
}

fn show(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Boolean(value) => value.to_string(),
        Value::Integer(value) => value.to_string(),
        Value::Real(value) => format!("{value:?}"),
        Value::Decimal(value) => value.to_string(),
        Value::Timestamp(value) => value.to_string(),
        Value::Date(value) => value.to_string(),
        Value::Uuid(value) => value.to_string(),
        Value::Json(value) => value.as_str().to_owned(),
        Value::Jsonb(value) => value.as_str().to_owned(),
        Value::Instant(value) => format!("{value}+00"),
        Value::Text(value) => value.clone(),
        Value::Blob(bytes) => {
            let mut text = String::from("x'");
            for byte in bytes {
                let _ = write!(text, "{byte:02x}");
            }
            text + "'"
        }
    }
}

/// How everything was created, or only the table or view that is called `name`. Empty if there
/// is nothing. `used` gives the tables and views that a query reads.
pub fn show_all(
    tables: Vec<Table>,
    views: Vec<View>,
    functions: &[Function],
    name: Option<&str>,
    is_name: &impl Fn(&str) -> bool,
    used: &impl Fn(&str) -> Vec<String>,
) -> String {
    let is_shown = |table: &&Table| name.is_none_or(|name| table.name.eq_ignore_ascii_case(name));
    let all = parents_first(tables);
    let shown: Vec<_> = all.iter().filter(is_shown).collect();
    let mut views = used_first(views, used);
    views.retain(|view| name.is_none_or(|name| view.is_called(name)));
    let triggers = show_triggers(&shown, functions, name.is_none());
    let tables = shown.iter().map(|table| show_schema(table, &all, is_name));
    let views = views.iter().map(|view| show_view(view, is_name));
    tables.chain(views).collect::<String>() + &triggers
}

/// Puts tables after those that they have foreign keys to, and otherwise keeps the order.
fn parents_first(mut tables: Vec<Table>) -> Vec<Table> {
    let mut sorted: Vec<Table> = Vec::new();
    while !tables.is_empty() {
        let is_ready = |table: &Table| {
            let waits_for = |other: &Table| {
                other.id != table.id && table.foreign_keys.iter().any(|key| key.is_to(other))
            };
            !tables.iter().any(waits_for)
        };
        // There always is one, as a table can only refer to those before it.
        let next = tables.iter().position(is_ready).unwrap_or(0);
        sorted.push(tables.remove(next));
    }
    sorted
}

/// Sorts views so that each one comes after those that it uses. `used` returns the names of
/// the tables and views in a query.
fn used_first(mut views: Vec<View>, used: &impl Fn(&str) -> Vec<String>) -> Vec<View> {
    let mut sorted: Vec<View> = Vec::new();
    while !views.is_empty() {
        let is_ready = |view: &View| {
            let used = used(&view.query);
            !(views.iter()).any(|other| used.iter().any(|name| other.is_called(name)))
        };
        // There always is one, as a view cannot use itself, also not through others.
        let next = views.iter().position(is_ready).unwrap_or(0);
        sorted.push(views.remove(next));
    }
    sorted
}

/// Returns a name as it can be in a statement.
fn quote(name: &str, is_name: &impl Fn(&str) -> bool) -> String {
    let is_simple = |c: char| c.is_ascii_alphanumeric() || c == '_';
    match name.chars().all(is_simple) && is_name(name) {
        true => name.to_owned(),
        false => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

/// Returns the statement that creates the view.
fn show_view(view: &View, is_name: &impl Fn(&str) -> bool) -> String {
    let columns = view.columns.iter().map(|column| quote(column, is_name));
    let columns = match view.columns.is_empty() {
        true => String::new(),
        false => format!(" ({})", columns.collect::<Vec<_>>().join(", ")),
    };
    // The text can end with a comment.
    let end = if view.query.contains("--") {
        "\n;\n"
    } else {
        ";\n"
    };
    let name = quote(&view.name, is_name);
    format!("CREATE VIEW {name}{columns} AS {}{end}", view.query)
}

/// Returns the statements that create the triggers of these tables, after the functions that
/// they run, or after all functions.
fn show_triggers(tables: &[&Table], functions: &[Function], all_functions: bool) -> String {
    let triggers = || {
        let tables = tables.iter();
        tables.flat_map(|table| table.triggers.iter().map(move |trigger| (table, trigger)))
    };
    let mut text = String::new();
    for function in functions {
        let mut triggers = triggers();
        if all_functions
            || triggers.any(|(_, each)| each.function.eq_ignore_ascii_case(&function.name))
        {
            let _ = writeln!(text, "{};", function_definition(function).trim_end());
        }
    }
    for (table, trigger) in triggers() {
        let _ = writeln!(text, "{};", trigger_definition(table, trigger, false));
        if trigger.is_disabled {
            let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
            let (table, trigger) = (quoted(&table.name), quoted(&trigger.name));
            let _ = writeln!(text, "ALTER TABLE {table} DISABLE TRIGGER {trigger};");
        }
    }
    text
}

/// Returns the statements that create the table, without its triggers. `is_name` says whether a word can be a
/// name without quotes. `parents` has the tables that it has foreign keys to.
fn show_schema(table: &Table, parents: &[Table], is_name: &impl Fn(&str) -> bool) -> String {
    let quote = |name: &str| quote(name, is_name);
    let list_of = |table: &Table, columns: &[usize]| {
        let names = columns
            .iter()
            .map(|column| quote(&table.columns[*column].name));
        names.collect::<Vec<_>>().join(", ")
    };
    let list = |columns: &[usize]| list_of(table, columns);
    let mut text = format!("CREATE TABLE {} (\n", quote(&table.name));
    let mut separator = "";
    for (position, column) in table.visible_columns().iter().enumerate() {
        let column_type = match (column.numbering, column.column_type) {
            (Numbering::Serial, Type::Int16) => "SMALLSERIAL".to_owned(),
            (Numbering::Serial, Type::Int32) => "SERIAL".to_owned(),
            (Numbering::Serial, _) => "BIGSERIAL".to_owned(),
            _ => column.type_name(),
        };
        let name = quote(&column.name);
        let _ = write!(text, "{separator}    {name} {column_type}");
        separator = ",\n";
        text.push_str(match column.numbering {
            Numbering::None | Numbering::Serial => "",
            Numbering::IfMissing => " GENERATED BY DEFAULT AS IDENTITY",
            Numbering::Always => " GENERATED ALWAYS AS IDENTITY",
        });
        // The primary key is never NULL anyway.
        if column.not_null && !table.primary_key.contains(&position) {
            text.push_str(" NOT NULL");
        }
        match &column.default {
            DefaultValue::Constant(Value::Null) => {}
            DefaultValue::Now => text.push_str(" DEFAULT CURRENT_TIMESTAMP"),
            DefaultValue::Constant(Value::Timestamp(value)) => {
                let _ = write!(text, " DEFAULT '{value}'");
            }
            DefaultValue::Constant(Value::Instant(value)) => {
                let _ = write!(text, " DEFAULT '{value}+00'");
            }
            DefaultValue::RandomUuid => text.push_str(" DEFAULT gen_random_uuid()"),
            DefaultValue::Constant(Value::Uuid(value)) => {
                let _ = write!(text, " DEFAULT '{value}'");
            }
            DefaultValue::Constant(Value::Date(value)) => {
                let _ = write!(text, " DEFAULT '{value}'");
            }
            DefaultValue::Constant(Value::Text(value)) => {
                let _ = write!(text, " DEFAULT '{}'", value.replace('\'', "''"));
            }
            DefaultValue::Constant(value @ (Value::Json(_) | Value::Jsonb(_))) => {
                let _ = write!(text, " DEFAULT '{}'", show(value).replace('\'', "''"));
            }
            DefaultValue::Constant(value) => {
                let _ = write!(text, " DEFAULT {}", show(value));
            }
        }
    }
    if table.visible_columns().len() == table.columns.len() {
        let _ = write!(text, ",\n    PRIMARY KEY ({})", list(&table.primary_key));
    }
    for key in &table.foreign_keys {
        let Some(parent) = parents.iter().find(|parent| key.is_to(parent)) else {
            continue;
        };
        let _ = write!(
            text,
            ",\n    CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({}){}{}",
            quote(&key.name),
            list(&key.columns),
            quote(&parent.name),
            list_of(parent, &key.parent_columns),
            match key.on_delete {
                OnDelete::NoAction => "",
                OnDelete::Cascade => " ON DELETE CASCADE",
                OnDelete::SetNull => " ON DELETE SET NULL",
            },
            match key.on_update {
                OnDelete::NoAction => "",
                OnDelete::Cascade => " ON UPDATE CASCADE",
                OnDelete::SetNull => " ON UPDATE SET NULL",
            }
        );
    }
    for check in &table.checks {
        let (name, condition) = (quote(&check.name), &check.condition);
        let _ = write!(text, ",\n    CONSTRAINT {name} CHECK ({condition})");
    }
    text.push_str("\n);\n");
    // The foreign keys create the automatic ones.
    for index in table.indexes.iter().filter(|index| !index.is_automatic) {
        let unique = if index.unique { "UNIQUE " } else { "" };
        let columns = index.columns.iter().zip(&index.orders);
        let columns = columns.map(|(column, order)| {
            let descending = if *order == Order::Descending {
                " DESC"
            } else {
                ""
            };
            let shown = match table.columns.get(*column) {
                Some(column) => quote(&column.name),
                None => format!("({})", table.key_column(*column).name),
            };
            shown + descending
        });
        let _ = writeln!(
            text,
            "CREATE {unique}INDEX {} ON {} ({}){};",
            quote(&index.name),
            quote(&table.name),
            columns.collect::<Vec<_>>().join(", "),
            match &index.condition {
                Some(condition) => format!(" WHERE {}", condition.text()),
                None => String::new(),
            }
        );
    }
    for search in &table.searches {
        let _ = writeln!(
            text,
            "CREATE INDEX {} ON {} USING gin ({});",
            quote(&search.index.name),
            quote(&table.name),
            search.text(table),
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use visaldb::{
        Database,
        store::{MAIN_BRANCH, MemoryStore},
    };

    use super::*;
    use crate::block_on;

    #[test]
    fn views_can_be_created_again() {
        let statements = "CREATE TABLE t (a INT);
            CREATE VIEW z AS SELECT a FROM t -- all; of them
            ; CREATE VIEW b (\"two words\") AS SELECT a + 1 FROM z;
            CREATE VIEW a AS SELECT * FROM b";
        let create = |statements: &str| {
            let database = Database::new(MemoryStore::new());
            let mut rest = statements.to_owned();
            while let Some(end) = visaldb::sql::statement_end(&rest) {
                let next = rest.split_off(end);
                block_on(database.execute(MAIN_BRANCH, &rest, &[])).unwrap();
                rest = next;
            }
            if !rest.trim().is_empty() {
                block_on(database.execute(MAIN_BRANCH, &rest, &[])).unwrap();
            }
            let connection = database.connect(MAIN_BRANCH);
            let mut tables = parents_first(block_on(connection.tables()).unwrap());
            let used = |query: &str| database.prepare(query).unwrap().tables_read();
            let views = used_first(block_on(connection.views()).unwrap(), &used);
            let is_name = |_: &str| true;
            let table = show_schema(&tables.remove(0), &[], &is_name);
            table
                + &views
                    .iter()
                    .map(|view| show_view(view, &is_name))
                    .collect::<String>()
        };
        let first = create(statements);
        assert!(
            first.contains("CREATE VIEW b (\"two words\") AS SELECT a + 1 FROM z;\n"),
            "{first}"
        );
        assert_eq!(create(&first), first);
    }

    #[test]
    fn triggers_can_be_created_again() {
        let statements = [
            "CREATE TABLE \"Odd t\" (id INT PRIMARY KEY, \"select\" INT)",
            "CREATE TABLE u (id INT PRIMARY KEY)",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE NOTICE '$function$; %', TG_ARGV[0]; RETURN NEW; END $$",
            "CREATE FUNCTION unused() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN RETURN NULL; END'",
            "CREATE TRIGGER \"A b\" BEFORE UPDATE OF \"select\", id OR INSERT ON \"Odd t\"
             FOR EACH ROW WHEN (NEW.id > 1 -- all
             ) EXECUTE FUNCTION f('it''s', 2)",
            "CREATE TRIGGER c AFTER DELETE ON u EXECUTE FUNCTION f()",
            "ALTER TABLE \"Odd t\" DISABLE TRIGGER \"A b\"",
        ];
        let create = |statements: &[String]| {
            let database = Database::new(MemoryStore::new());
            for sql in statements {
                let result = block_on(database.execute(MAIN_BRANCH, sql, &[]));
                result.unwrap_or_else(|error| panic!("{sql}: {error}"));
            }
            let connection = database.connect(MAIN_BRANCH);
            let tables = block_on(connection.tables()).unwrap();
            let functions = block_on(connection.functions()).unwrap();
            let all: Vec<_> = tables.iter().collect();
            let schemas = tables
                .iter()
                .map(|table| show_schema(table, &[], &|_| false));
            let one = show_triggers(&all[1..], &functions, false);
            let text = schemas.collect::<String>() + &show_triggers(&all, &functions, true);
            (text, one, tables)
        };
        let (text, one, tables) = create(&statements.map(str::to_owned));
        assert!(!one.contains("unused") && !one.contains("A b"), "{one}");
        assert!(one.contains("FUNCTION public.f()"), "{one}");
        assert!(text.contains("DISABLE TRIGGER \"A b\""), "{text}");
        let mut again = Vec::new();
        let mut rest = text.clone();
        while let Some(end) = visaldb::sql::statement_end(&rest) {
            let next = rest.split_off(end);
            again.push(std::mem::replace(&mut rest, next));
        }
        let (copy, _, copied) = create(&again);
        assert_eq!(copy, text);
        assert_eq!(copied[0].triggers.len() + copied[1].triggers.len(), 2);
        assert_eq!(copied.len(), tables.len());
    }

    #[test]
    fn the_schema_creates_the_same_table() {
        let original = Database::new(MemoryStore::new());
        let is_name = |name: &str| {
            let sql = format!("CREATE TABLE {name} ({name} INTEGER PRIMARY KEY)");
            original.prepare(&sql).is_ok()
        };
        let create = r#"
            CREATE TABLE "odd ""name" ("select" INT, b TEXT DEFAULT 'it''s', "ü" REAL NOT NULL DEFAULT -1.5,
                c BOOLEAN DEFAULT true, d BLOB DEFAULT x'00ff', f VARCHAR(7) DEFAULT 'a', e INT DEFAULT -3, PRIMARY KEY (b, "select"))"#;
        let index = r#"CREATE UNIQUE INDEX "by c" ON "odd ""name" (c, "ü")"#;
        let schema = |database: &Database<_>| {
            let tables = block_on(database.connect(MAIN_BRANCH).tables()).unwrap();
            let tables = parents_first(tables);
            let text = tables
                .iter()
                .map(|table| show_schema(table, &tables, &is_name));
            (text.collect::<String>(), tables)
        };
        let child = r#"CREATE TABLE child (id INT PRIMARY KEY, up INT CONSTRAINT "my up" REFERENCES child,
            b TEXT CHECK (b <> 'it''s'), s INT, CONSTRAINT "the sum" CHECK (id + s > 0 OR s IS NULL), FOREIGN KEY (s, b) REFERENCES "odd ""name" ("select", b) ON DELETE CASCADE)"#;
        let grandchild = "CREATE TABLE a (id INT PRIMARY KEY REFERENCES child ON DELETE SET NULL, c INT REFERENCES child ON UPDATE CASCADE)";
        let own = "CREATE INDEX own ON a (c DESC, id) WHERE ((c > 1) /* ; */ OR id = 3 -- all\n)";
        let numbers = "CREATE TABLE numbers (id SERIAL, b TEXT, c DECIMAL(8, 3) DEFAULT -1.5, d CHAR(2) DEFAULT 'a', e TIMESTAMP DEFAULT now(), f TIMESTAMP DEFAULT '2024-01-01 10:00', g DATE DEFAULT '2024-01-01', h DATE DEFAULT CURRENT_DATE, PRIMARY KEY (id, b))";
        let always = "CREATE TABLE always (id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY)";
        let no_key = "CREATE TABLE no_key (a INT NOT NULL, b TEXT)";
        // In the order in which they are shown, so that the copy gets the same IDs.
        for sql in [
            always, no_key, numbers, create, index, child, grandchild, own,
        ] {
            block_on(original.execute(MAIN_BRANCH, sql, &[])).unwrap();
        }
        let (text, tables) = schema(&original);
        let copy = Database::new(MemoryStore::new());
        for sql in text.split_inclusive(';') {
            if !sql.trim().is_empty() {
                let result = block_on(copy.execute(MAIN_BRANCH, sql, &[]));
                result.unwrap_or_else(|error| panic!("{sql}: {error}"));
            }
        }
        assert_eq!(schema(&copy), (text, tables));
    }
}
