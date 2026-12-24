//! Runs SQL from the arguments, a script, or a person at a terminal.

use std::{
    io::{self, IsTerminal, Read},
    time::Instant,
};

use rustyline::{DefaultEditor, error::ReadlineError};
use visaldb::{
    Database,
    relational::{Table, View},
    sql::{Connection, statement_end},
    store::{Cache, MAIN_BRANCH},
};

use crate::{
    Failure, HELP, block_on, is_empty, open,
    output::{parents_first, print_rows, show_schema, show_triggers, show_view, used_first, write},
};

const SHELL_HELP: &str = "\
End each statement with a semicolon. It can have several lines.

  .tables          Names of all tables
  .schema [TABLE]  How the tables were created
  .help            This help
  .quit            Leave, also with Ctrl-D
";

type Store = Cache<crate::Storage>;

struct Session<'a> {
    database: &'a Database<Store>,
    connection: Connection<'a, Store>,
    as_csv: bool,
    /// Also say what happened, not only print rows.
    is_chatty: bool,
}

pub fn run(arguments: &[String]) -> Result<(), Failure> {
    let (mut as_csv, mut others) = (false, Vec::new());
    for argument in arguments {
        match argument.as_str() {
            "--csv" => as_csv = true,
            "--help" | "-h" => {
                print!("{HELP}");
                return Ok(());
            }
            option if option.starts_with("--") && others.is_empty() => {
                return Err(format!("unknown option {option}\n\n{HELP}").into());
            }
            other => others.push(other),
        }
    }
    let (path, sql) = match others[..] {
        [path] => (path, None),
        [path, sql] => (path, Some(sql)),
        _ => return Err(HELP.into()),
    };

    let is_shell = sql.is_none() && io::stdin().is_terminal();
    let sql = match sql {
        Some(sql) => sql.to_owned(),
        None if is_shell => String::new(),
        None => {
            let mut text = String::new();
            io::stdin().read_to_string(&mut text)?;
            text
        }
    };
    let database = open(path)?;
    let mut session = Session {
        connection: database.connect(MAIN_BRANCH),
        database: &database,
        as_csv,
        is_chatty: is_shell,
    };
    let result = match is_shell {
        true => session.shell(),
        false => session.script(&sql),
    };
    drop(session);
    // The commits are safe in the log already, and the next open would do this too. Done now,
    // the folder has them in segments, where a restore finds them.
    let flushed = block_on(database.store().store().flush());
    result?;
    flushed.map_err(|error| format!("the commits are only in the log: {error}"))?;
    Ok(())
}

impl Session<'_> {
    /// Runs all statements, up to the first one that fails.
    fn script(&mut self, mut sql: &str) -> Result<(), Failure> {
        while !sql.is_empty() {
            let end = statement_end(sql).unwrap_or(sql.len());
            let (statement, rest) = sql.split_at(end);
            self.execute(statement)?;
            sql = rest;
        }
        if self.connection.in_transaction() {
            return Err("error: COMMIT is missing, so the transaction was rolled back".into());
        }
        Ok(())
    }

    fn shell(&mut self) -> Result<(), Failure> {
        let mut editor = DefaultEditor::new()?;
        eprintln!("Type .help for help, and .quit to leave.");
        let mut text = String::new();
        loop {
            let prompt = match (text.is_empty(), self.connection.in_transaction()) {
                (false, _) => "     ...> ",
                (true, false) => "visaldb > ",
                (true, true) => "visaldb*> ",
            };
            let line = match editor.readline(prompt) {
                Ok(line) => line,
                Err(ReadlineError::Interrupted) => {
                    text.clear();
                    continue;
                }
                Err(ReadlineError::Eof) => break,
                Err(error) => return Err(error.into()),
            };
            if text.is_empty() && line.trim_start().starts_with('.') {
                editor.add_history_entry(line.as_str())?;
                let words: Vec<_> = line.split_whitespace().collect();
                match words[..] {
                    [".quit" | ".exit"] => break,
                    [".help"] => write(SHELL_HELP)?,
                    [".tables"] => self.tables()?,
                    [".schema"] => self.schema(None)?,
                    [".schema", table] => self.schema(Some(table))?,
                    _ => eprintln!("unknown command, type .help for help"),
                }
                continue;
            }
            text.push_str(&line);
            text.push('\n');
            while let Some(end) = statement_end(&text) {
                let rest = text.split_off(end);
                let statement = std::mem::replace(&mut text, rest);
                editor.add_history_entry(statement.trim())?;
                if let Err(error) = self.execute(&statement) {
                    eprintln!("{error}");
                    if self.connection.in_transaction() {
                        eprintln!("The transaction has failed. End it with ROLLBACK.");
                    }
                    // What follows may depend on it.
                    text.clear();
                }
            }
            if text.trim().is_empty() {
                text.clear();
            }
        }
        if self.connection.in_transaction() {
            eprintln!("The open transaction was rolled back.");
        }
        Ok(())
    }

    fn execute(&mut self, statement: &str) -> Result<(), Failure> {
        if is_empty(statement) {
            return Ok(());
        }
        let start = Instant::now();
        let result = block_on(self.connection.execute(statement, &[]));
        for raised in self.connection.take_messages() {
            eprintln!("{}: {}", raised.severity, raised.message);
            for (what, text) in [("DETAIL", raised.detail), ("HINT", raised.hint)] {
                if let Some(text) = text {
                    eprintln!("{what}: {text}");
                }
            }
        }
        let result = result.map_err(|error| format!("error: {error}"))?;
        let time = start.elapsed().as_secs_f64() * 1e3;
        if !result.columns.is_empty() {
            print_rows(&result, self.as_csv)?;
        }
        if self.is_chatty {
            let (count, what) = match result.columns.is_empty() {
                true => (result.changes as usize, "changed"),
                false => (result.rows.len(), "returned"),
            };
            let rows = if count == 1 { "row" } else { "rows" };
            eprintln!("{count} {rows} {what} ({time:.1} ms)");
        }
        Ok(())
    }

    fn tables_and_views(&self) -> visaldb::Result<(Vec<Table>, Vec<View>)> {
        let tables = block_on(self.connection.tables())?;
        Ok((tables, block_on(self.connection.views())?))
    }

    fn tables(&self) -> Result<(), Failure> {
        match self.tables_and_views() {
            Ok((tables, views)) => {
                let names = tables.iter().map(|table| format!("{}\n", table.name));
                let views = views.iter().map(|view| format!("{} (view)\n", view.name));
                write(&names.chain(views).collect::<String>())?;
            }
            Err(error) => eprintln!("error: {error}"),
        }
        Ok(())
    }

    fn schema(&self, name: Option<&str>) -> Result<(), Failure> {
        // Asks the parser, as it knows which words cannot be names.
        let is_name = |name: &str| {
            let sql = format!("CREATE TABLE {name} ({name} INTEGER PRIMARY KEY)");
            self.database.prepare(&sql).is_ok()
        };
        match self.tables_and_views() {
            Ok((tables, views)) => {
                let is_shown =
                    |table: &&Table| name.is_none_or(|name| table.name.eq_ignore_ascii_case(name));
                let all = parents_first(tables);
                let shown: Vec<_> = all.iter().filter(is_shown).collect();
                let used = |query: &str| {
                    let prepared = self.database.prepare(query);
                    prepared.map_or(Vec::new(), |prepared| prepared.tables_read())
                };
                let mut views = used_first(views, &used);
                views.retain(|view| name.is_none_or(|name| view.is_called(name)));
                if shown.is_empty() && views.is_empty() && name.is_some() {
                    eprintln!("error: no such table");
                }
                let functions = match block_on(self.connection.functions()) {
                    Ok(functions) => functions,
                    Err(error) => {
                        eprintln!("error: {error}");
                        return Ok(());
                    }
                };
                let triggers = show_triggers(&shown, &functions, name.is_none());
                let all = shown.iter().map(|table| show_schema(table, &all, &is_name));
                let views = views.iter().map(|view| show_view(view, &is_name));
                write(&(all.chain(views).collect::<String>() + &triggers))?;
            }
            Err(error) => eprintln!("error: {error}"),
        }
        Ok(())
    }
}
