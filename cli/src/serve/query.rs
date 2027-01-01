//! SQL from the admin pages: what a PostgreSQL client could run, with the answer as JSON.
//!
//! Each request is a session of its own, which ends with it: an open transaction is rolled
//! back, and `USE BRANCH` lasts until the end of the request. It runs on a thread of its own,
//! as a session does, so that a slow statement does not hold up the other pages.

use std::{
    pin::pin,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use pgwire::error::PgWireError;
use serde_json::{Map, Value as Json, json};
use visaldb::{
    Error, Raised,
    interrupt::Interrupt,
    relational::Value,
    rows_read,
    sql::{QueryResult, pg::Level},
    store::MAIN_BRANCH,
};

use crate::output::show_all;

use super::{
    STACK_BYTES,
    admin::Admin,
    clients, error_code,
    insights::{Run, Shape},
    server::{Refusal, Server},
    settings::Request,
    split,
};

/// Rows of one result that are sent. The browser shows them, and does not need a million.
pub const MAX_ROWS: usize = 1000;

/// How long all statements of one request may take together.
pub const TIME_LIMIT: Duration = Duration::from_secs(60);

/// The code of PostgreSQL for a change where there are only reads.
const READ_ONLY: &str = "25006";

/// The code for what the user may not do.
const DENIED: &str = "42501";

/// What went wrong before any statement could run.
pub struct Refused {
    /// The HTTP status.
    pub status: u16,
    pub reason: String,
}

pub struct Query {
    pub database: String,
    /// Without one, `main`.
    pub branch: Option<String>,
    pub sql: String,
    /// Who runs it, for `current_user`. Empty if the server has no users.
    pub user: String,
    /// Whether someone wrote it, so that it counts as what the server did. The pages also ask
    /// for themselves, all the time.
    pub counts: bool,
    /// Only reads, whatever the user may do: a tool of an agent that promises to change
    /// nothing. This is what a statement that would change something is answered.
    pub read_only: Option<&'static str>,
}

/// Runs the statements one after another, and stops at the first that fails. The answer has
/// a result for each one that ran, and the error, if there was one.
pub async fn run(server: &'static Server, query: Query) -> Result<Json, Refused> {
    on_thread(move |runtime| runtime.block_on(run_all(server, query))).await
}

/// How the tables, views and triggers of a database were created, or only the table or view
/// with this name. Empty if there is none.
pub async fn schema(
    server: &'static Server,
    user: String,
    database: String,
    branch: Option<String>,
    table: Option<String>,
) -> Result<String, Refused> {
    on_thread(move |runtime| {
        let Some(_running) = server.begin() else {
            return Err(refused(503, "the server is shutting down".to_owned()));
        };
        let (attached, _) = server.enter(&user, &database).map_err(of_refusal)?;
        let database = &attached.0.database;
        let connection = database.connect(branch.as_deref().unwrap_or(MAIN_BRANCH));
        let read = async {
            let tables = connection.tables().await?;
            let views = connection.views().await?;
            Ok((tables, views, connection.functions().await?))
        };
        let read: visaldb::Result<_> = runtime.block_on(read);
        let (tables, views, functions) = read.map_err(|error| refused(400, error.to_string()))?;
        // The parser knows which words cannot be names, and what a view reads.
        let is_name = |name: &str| {
            let sql = format!("CREATE TABLE {name} ({name} INTEGER PRIMARY KEY)");
            database.prepare(&sql).is_ok()
        };
        let used = |query: &str| {
            let prepared = database.prepare(query);
            prepared.map_or(Vec::new(), |prepared| prepared.tables_read())
        };
        let name = table.as_deref();
        Ok(show_all(tables, views, &functions, name, &is_name, &used))
    })
    .await
}

/// Runs statements about the server itself, which are in no database: those that make and
/// drop databases, and those about users. Any other is refused, and so are all after it.
pub async fn run_on_server(
    server: &'static Server,
    user: String,
    sql: String,
) -> Result<Json, Refused> {
    on_thread(move |_| {
        let Some(_running) = server.begin() else {
            return Err(refused(503, "the server is shutting down".to_owned()));
        };
        let mut results = Vec::new();
        let mut error = Json::Null;
        for (index, statement) in split(&sql).into_iter().enumerate() {
            let ran = match Admin::parse(statement) {
                Some(admin) => database_command(server, "", &user, admin),
                None => {
                    let reason = "without a database, only statements about databases and users \
                                  run, such as CREATE DATABASE: say which database this is for";
                    Err(("3D000".to_owned(), reason.to_owned()))
                }
            };
            match ran {
                Ok(result) => results.push(result),
                Err((code, message)) => {
                    error = json!({ "code": code, "message": message, "statement": index });
                    break;
                }
            }
        }
        Ok(json!({ "results": results, "notices": [], "error": error, "rolled_back": false }))
    })
    .await
}

/// Does the work on a thread of its own, with the stack of a session.
async fn on_thread<T: Send + 'static>(
    work: impl FnOnce(&tokio::runtime::Runtime) -> Result<T, Refused> + Send + 'static,
) -> Result<T, Refused> {
    let (answer, answered) = tokio::sync::oneshot::channel();
    let thread = thread::Builder::new()
        .name("admin query".to_owned())
        .stack_size(STACK_BYTES);
    let started = thread.spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let result = match runtime {
            Ok(runtime) => work(&runtime),
            Err(error) => Err(refused(500, error.to_string())),
        };
        let _ = answer.send(result);
    });
    if let Err(error) = started {
        return Err(refused(503, format!("cannot start a thread: {error}")));
    }
    answered
        .await
        .unwrap_or_else(|_| Err(refused(500, "the statements failed".to_owned())))
}

fn refused(status: u16, reason: String) -> Refused {
    Refused { status, reason }
}

/// For a database that is not there, or not for this user.
fn of_refusal(refusal: Refusal) -> Refused {
    let status = if refusal.0 == "3D000" { 404 } else { 403 };
    refused(status, refusal.1)
}

async fn run_all(server: &'static Server, query: Query) -> Result<Json, Refused> {
    let Some(_running) = server.begin() else {
        return Err(refused(503, "the server is shutting down".to_owned()));
    };
    let name = &query.database;
    let (attached, level) = server.enter(&query.user, name).map_err(of_refusal)?;
    let served = attached.0;
    if served.database.store().store().is_taken_over() {
        let reason = format!("another server has opened database {name:?}");
        return Err(refused(409, reason));
    }
    // Who may do more is not told that they are a reader, but why they are one here.
    let refusal = query.read_only.filter(|_| level > Level::Reader);
    let level = match query.read_only {
        Some(_) => Level::Reader,
        None => level,
    };
    let branch = query.branch.as_deref().unwrap_or(MAIN_BRANCH);
    let mut connection = served.database.connect(branch);
    connection.set_session(visaldb::sql::pg::Session {
        database: name.clone(),
        user: query.user.clone(),
        activities: Some(server),
        level,
        ..Default::default()
    });

    let started = Instant::now();
    let interrupt = Arc::new(Interrupt::default());
    let mut results = Vec::new();
    let mut notices = Vec::new();
    let mut error = Json::Null;
    for (index, statement) in split(&query.sql).into_iter().enumerate() {
        let ran = if let Some(admin) = Admin::parse(statement) {
            match query.read_only {
                Some(reason) => Err((READ_ONLY.to_owned(), reason.to_owned())),
                None => database_command(server, name, &query.user, admin),
            }
        } else if Request::parse(statement).is_some() {
            let reason = "settings are for PostgreSQL sessions: each request here is a session \
                          of its own, which ends with it";
            Err(("0A000".to_owned(), reason.to_owned()))
        } else {
            match connection.prepare_with_shape(statement) {
                Ok((prepared, shape)) => {
                    let limit = TIME_LIMIT.saturating_sub(started.elapsed());
                    let work = connection.run_with_timer(&prepared, &[], tokio::time::sleep);
                    let (began, rows_before) = (Instant::now(), rows_read());
                    let result = clients::run(&interrupt, Some(limit), pin!(work)).await;
                    if query.counts {
                        let run = Run {
                            time: began.elapsed(),
                            rows_read: rows_read() - rows_before,
                            rows_written: result.as_ref().map_or(0, |result| result.changes),
                            rows_returned: result
                                .as_ref()
                                .map_or(0, |result| result.rows.len() as u64),
                            failed: result.is_err(),
                        };
                        let (command, shape) = (prepared.command(), Shape::new(shape));
                        server.ran(&served.name, command, &shape, &run);
                    }
                    if let Err(Error::Canceled(_)) = result {
                        let seconds = TIME_LIMIT.as_secs();
                        let reason = format!("the statements took more than {seconds}s");
                        return Err(refused(408, reason));
                    }
                    notices.extend(connection.take_messages().iter().map(notice));
                    match result {
                        Ok(result) => Ok(answer(prepared.command(), &result)),
                        Err(failed) => Err(sql_error(&failed)),
                    }
                }
                Err(failed) => {
                    connection.fail();
                    Err(sql_error(&failed))
                }
            }
        };
        let ran = match (ran, refusal) {
            (Err((code, _)), Some(reason)) if code == DENIED => {
                Err((READ_ONLY.to_owned(), reason.to_owned()))
            }
            (ran, _) => ran,
        };
        match ran {
            Ok(result) => results.push(result),
            Err((code, message)) => {
                error = json!({ "code": code, "message": message, "statement": index });
                break;
            }
        }
    }
    Ok(json!({
        "results": results,
        "notices": notices,
        "error": error,
        // Its changes are gone, as when a client disconnects.
        "rolled_back": connection.in_transaction(),
    }))
}

/// What a trigger said with RAISE.
fn notice(raised: &Raised) -> Json {
    json!({
        "severity": raised.severity.to_string(),
        "message": raised.message,
        "detail": raised.detail,
        "hint": raised.hint,
    })
}

/// A code of PostgreSQL, and the message.
type Failed = (String, String);

fn sql_error(error: &Error) -> Failed {
    (error_code(error).to_owned(), error.to_string())
}

/// Statements about the server: its databases and its users.
fn database_command(
    server: &Server,
    current: &str,
    user: &str,
    admin: Result<Admin, PgWireError>,
) -> Result<Json, Failed> {
    let admin = admin.map_err(|error| match error {
        PgWireError::UserError(info) => (info.code, info.message),
        other => ("XX000".to_owned(), other.to_string()),
    })?;
    let command = admin.command();
    if !matches!(admin, Admin::Role(_)) {
        let allowed = server.check_admin(user, command);
        allowed.map_err(|Refusal(code, reason)| (code.to_owned(), reason))?;
    }
    let done = match admin {
        Admin::Role(statement) => server.change_roles(user, None, command, &statement),
        Admin::Create(name) => server.create(&name),
        Admin::Drop { name, if_exists } => match server.drop(&name, current) {
            Err(Refusal("3D000", _)) if if_exists => Ok(()),
            other => other,
        },
    };
    done.map_err(|Refusal(code, reason)| (code.to_owned(), reason))?;
    Ok(json!({ "command": command }))
}

/// One result, with at most [`MAX_ROWS`] rows.
fn answer(command: &str, result: &QueryResult) -> Json {
    let columns = result
        .columns
        .iter()
        .zip(&result.types)
        .map(|(name, kind)| json!({ "name": name, "type": kind.map(|kind| kind.to_string()) }));
    let rows = result.rows.iter().take(MAX_ROWS).map(|row| {
        let cells = row.iter().map(cell);
        Json::Array(cells.collect())
    });
    let mut answer = Map::new();
    answer.insert("command".to_owned(), json!(command));
    answer.insert("columns".to_owned(), Json::Array(columns.collect()));
    answer.insert("rows".to_owned(), Json::Array(rows.collect()));
    answer.insert("row_count".to_owned(), json!(result.rows.len()));
    answer.insert("truncated".to_owned(), json!(result.rows.len() > MAX_ROWS));
    answer.insert("changes".to_owned(), json!(result.changes));
    Json::Object(answer)
}

/// Numbers that JavaScript reads exactly are numbers. Everything else is text as PostgreSQL
/// shows it, so that nothing is rounded on the way.
fn cell(value: &Value) -> Json {
    /// The largest integer that a number of JavaScript holds exactly.
    const EXACT: u64 = (1 << 53) - 1;
    match value {
        Value::Null => Json::Null,
        Value::Boolean(value) => json!(value),
        Value::Integer(value) if value.unsigned_abs() <= EXACT => json!(value),
        Value::Integer(value) => json!(value.to_string()),
        Value::Real(value) if value.is_finite() => json!(value),
        Value::Real(value) if value.is_nan() => json!("NaN"),
        Value::Real(value) if *value > 0.0 => json!("Infinity"),
        Value::Real(_) => json!("-Infinity"),
        Value::Decimal(value) => json!(value.to_string()),
        Value::Text(value) => json!(value),
        Value::Timestamp(value) => json!(value.to_string()),
        Value::Instant(value) => json!(format!("{value}+00")),
        Value::Date(value) => json!(value.to_string()),
        Value::Uuid(value) => json!(value.to_string()),
        Value::Json(value) => json!(value.as_str()),
        Value::Jsonb(value) => json!(value.as_str()),
        Value::Blob(bytes) => {
            let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            json!(format!("\\x{hex}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_that_javascript_would_round_are_text() {
        assert_eq!(cell(&Value::Integer(42)), json!(42));
        assert_eq!(
            cell(&Value::Integer(-(1 << 53) + 1)),
            json!(-(1_i64 << 53) + 1)
        );
        assert_eq!(cell(&Value::Integer(1 << 53)), json!("9007199254740992"));
        assert_eq!(
            cell(&Value::Integer(i64::MIN)),
            json!("-9223372036854775808")
        );
        assert_eq!(cell(&Value::Real(1.5)), json!(1.5));
        assert_eq!(cell(&Value::Real(f64::NAN)), json!("NaN"));
        assert_eq!(cell(&Value::Real(f64::NEG_INFINITY)), json!("-Infinity"));
        assert_eq!(cell(&Value::Blob(vec![0, 255])), json!("\\x00ff"));
        assert_eq!(cell(&Value::Null), Json::Null);
    }
}
