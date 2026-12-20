//! Speaks the protocol of PostgreSQL, so that its clients can use the database.
//!
//! Each client has a thread of its own. Reading and writing the file blocks the thread,
//! and this way only the client that needs it has to wait.

use std::{
    fmt::Debug,
    io::Write as _,
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::Arc,
    thread,
};

use async_trait::async_trait;
use futures::{Sink, stream};
use pgwire::{
    api::{
        ClientInfo, ClientPortalStore, PgWireServerHandlers, Type,
        auth::{StartupHandler, noop::NoopStartupHandler},
        query::SimpleQueryHandler,
        results::{DataRowEncoder, FieldFormat, FieldInfo, QueryResponse, Response, Tag},
        store::PortalStore,
    },
    error::{ErrorInfo, PgWireError, PgWireResult},
    messages::PgWireBackendMessage,
    tokio::process_socket,
};
use tokio::sync::Mutex;
use visaldb::{
    Database, Error,
    relational::Value,
    sql::{Connection, QueryResult, statement_end},
    store::{Cache, FileStore, MAIN_BRANCH},
};

use crate::{Failure, HELP, is_empty, open};

const DEFAULT_PORT: u16 = 5432;

/// For deep expressions. Only what is used takes memory.
const STACK_BYTES: usize = 8 << 20;

type Store = Cache<FileStore>;

pub fn run(arguments: &[String]) -> Result<(), Failure> {
    let (mut port, mut path) = (DEFAULT_PORT, None);
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--port" => {
                let value = arguments.next().and_then(|value| value.parse().ok());
                port = value.ok_or_else(|| format!("--port needs a number\n\n{HELP}"))?;
            }
            "--help" | "-h" => {
                print!("{HELP}");
                return Ok(());
            }
            option if option.starts_with("--") => {
                return Err(format!("unknown option {option}\n\n{HELP}").into());
            }
            file if path.is_none() => path = Some(file),
            _ => return Err(HELP.into()),
        }
    }
    let path = path.ok_or(HELP)?;

    // First the port, so that a wrong one does not create a file.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .map_err(|error| format!("cannot listen on port {port}: {error}"))?;
    // It is used until the program ends. To end it is safe at any time, as after a crash.
    let database: &'static _ = Box::leak(Box::new(open(path)?));
    println!("listening on {}", listener.local_addr()?);
    std::io::stdout().flush()?;
    for socket in listener.incoming() {
        let client = socket.and_then(|socket| {
            let thread = thread::Builder::new().stack_size(STACK_BYTES);
            thread.spawn(move || {
                if let Err(error) = serve(database, socket) {
                    eprintln!("client: {error}");
                }
            })
        });
        // Other clients may still work.
        if let Err(error) = client {
            eprintln!("cannot serve a client: {error}");
        }
    }
    Ok(())
}

fn serve(database: &'static Database<Store>, socket: TcpStream) -> std::io::Result<()> {
    socket.set_nonblocking(true)?;
    socket.set_nodelay(true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let session = Arc::new(Session {
        connection: Mutex::new(database.connect(MAIN_BRANCH)),
    });
    let serve = async {
        let socket = tokio::net::TcpStream::from_std(socket)?;
        process_socket(socket, None, Handlers(session)).await
    };
    // At the end, this drops the connection, which rolls back an open transaction.
    runtime.block_on(serve)
}

struct Handlers(Arc<Session>);

impl PgWireServerHandlers for Handlers {
    fn simple_query_handler(&self) -> Arc<impl SimpleQueryHandler> {
        self.0.clone()
    }

    fn startup_handler(&self) -> Arc<impl StartupHandler> {
        self.0.clone()
    }
}

/// One client.
struct Session {
    /// Never locked by two at the same time, as a client sends one query at a time.
    connection: Mutex<Connection<'static, Store>>,
}

impl NoopStartupHandler for Session {}

#[async_trait]
impl SimpleQueryHandler for Session {
    async fn do_query<C>(&self, _client: &mut C, query: &str) -> PgWireResult<Vec<Response>>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let connection = &mut *self.connection.lock().await;
        let mut responses = Vec::new();
        if let Err(error) = run_all(connection, query, &mut responses).await {
            // What follows is not run.
            responses.push(Response::Error(Box::new(error_info(&error))));
        }
        if responses.is_empty() {
            responses.push(Response::EmptyQuery);
        }
        Ok(responses)
    }
}

/// Runs all statements of a query. As in PostgreSQL, they are one transaction, unless
/// the query has BEGIN, COMMIT or ROLLBACK itself.
async fn run_all(
    connection: &mut Connection<'static, Store>,
    query: &str,
    responses: &mut Vec<Response>,
) -> visaldb::Result<()> {
    let statements = split(query);
    let is_control = |statement: &&str| {
        let prepared = connection.prepare(statement);
        prepared.is_ok_and(|each| matches!(each.command(), "BEGIN" | "COMMIT" | "ROLLBACK"))
    };
    let is_together =
        statements.len() > 1 && !connection.in_transaction() && !statements.iter().any(is_control);
    if !is_together {
        for statement in statements {
            responses.push(run_one(connection, statement).await?);
        }
        return Ok(());
    }

    connection.execute("BEGIN", &[]).await?;
    for statement in statements {
        match run_one(connection, statement).await {
            Ok(response) => responses.push(response),
            Err(error) => {
                connection.execute("ROLLBACK", &[]).await?;
                return Err(error);
            }
        }
    }
    connection.execute("COMMIT", &[]).await?;
    Ok(())
}

/// Returns the statements, without those that are empty.
fn split(mut query: &str) -> Vec<&str> {
    let mut statements = Vec::new();
    while !query.is_empty() {
        let end = statement_end(query).unwrap_or(query.len());
        let (statement, rest) = query.split_at(end);
        if !is_empty(statement) {
            statements.push(statement.trim_start());
        }
        query = rest;
    }
    statements
}

async fn run_one(
    connection: &mut Connection<'static, Store>,
    sql: &str,
) -> visaldb::Result<Response> {
    // A mistake in the text has to fail the transaction too, which this does.
    let Ok(prepared) = connection.prepare(sql) else {
        let result = connection.execute(sql, &[]).await;
        return result.map(|_| Response::EmptyQuery);
    };
    let command = prepared.command();
    let result = match (command, connection.run(&prepared, &[]).await) {
        // PostgreSQL only warns about these.
        ("COMMIT" | "ROLLBACK", Err(Error::NoTransaction)) => QueryResult::default(),
        ("COMMIT", Err(Error::TransactionFailed)) => {
            return Ok(Response::TransactionEnd(Tag::new("ROLLBACK")));
        }
        (_, result) => result?,
    };
    let changes = Tag::new(command).with_rows(result.changes as usize);
    Ok(match command {
        "SELECT" | "EXPLAIN" => Response::Query(rows(result, command)),
        "BEGIN" => Response::TransactionStart(Tag::new(command)),
        "COMMIT" | "ROLLBACK" => Response::TransactionEnd(Tag::new(command)),
        // The 0 was once the ID of the new row.
        "INSERT" => Response::Execution(changes.with_oid(0)),
        "UPDATE" | "DELETE" => Response::Execution(changes),
        _ => Response::Execution(Tag::new(command)),
    })
}

fn rows(result: QueryResult, command: &str) -> QueryResponse {
    let columns = result.columns.into_iter().enumerate();
    let columns = columns.map(|(column, name)| {
        // All values of a column have the same type. If all are NULL, it does not matter.
        let mut values = result.rows.iter().map(|row| &row[column]);
        let column_type = values.find_map(|value| match value {
            Value::Null => None,
            Value::Boolean(_) => Some(Type::BOOL),
            Value::Integer(_) => Some(Type::INT8),
            Value::Real(_) => Some(Type::FLOAT8),
            Value::Text(_) => Some(Type::TEXT),
            Value::Blob(_) => Some(Type::BYTEA),
        });
        let column_type = column_type.unwrap_or(Type::TEXT);
        FieldInfo::new(name, None, None, column_type, FieldFormat::Text)
    });
    let columns = Arc::new(columns.collect::<Vec<_>>());
    let mut encoder = DataRowEncoder::new(columns.clone());
    let rows = result.rows.into_iter().map(move |row| {
        for value in &row {
            match value {
                Value::Null => encoder.encode_field(&None::<i64>),
                Value::Boolean(value) => encoder.encode_field(value),
                Value::Integer(value) => encoder.encode_field(value),
                Value::Real(value) => encoder.encode_field(&show_real(*value)),
                Value::Text(value) => encoder.encode_field(value),
                Value::Blob(value) => encoder.encode_field(value),
            }?;
        }
        Ok(encoder.take_row())
    });
    let mut response = QueryResponse::new(columns, stream::iter(rows));
    response.set_command_tag(command);
    response
}

/// Writes a number like PostgreSQL: with as few digits as it takes to read the same number
/// again, and with an exponent if it is very large or small.
fn show_real(value: f64) -> String {
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    let with_exponent = format!("{value:e}");
    let parts = with_exponent.split_once('e');
    let parts = parts.and_then(|(digits, exponent)| Some((digits, exponent.parse::<i32>().ok()?)));
    match parts {
        Some((digits, exponent)) if !(-4..15).contains(&exponent) => {
            let sign = if exponent < 0 { '-' } else { '+' };
            format!("{digits}e{sign}{:02}", exponent.abs())
        }
        _ => value.to_string(),
    }
}

fn error_info(error: &Error) -> ErrorInfo {
    ErrorInfo::new("ERROR".into(), error_code(error).into(), error.to_string())
}

/// Returns the code that PostgreSQL has for this error. Programs use it to decide what to
/// do: for example, after `40001` they run the transaction again.
fn error_code(error: &Error) -> &'static str {
    match error {
        Error::Conflict { .. } => "40001",
        Error::TransactionFailed => "25P02",
        Error::TransactionExpired => "25P03",
        Error::TransactionOpen => "25001",
        Error::NoTransaction => "25P01",
        Error::DuplicateKey(_) | Error::DuplicateValue(_) => "23505",
        Error::NullNotAllowed(_) => "23502",
        Error::Syntax(_) | Error::WrongValueCount { .. } => "42601",
        Error::Unsupported(_) => "0A000",
        Error::InvalidQuery(_) => "42000",
        Error::TableNotFound(_) => "42P01",
        Error::ColumnNotFound(_) => "42703",
        Error::IndexNotFound(_) => "42704",
        Error::TableExists(_) | Error::IndexExists(_) => "42P07",
        Error::InvalidTable(_) => "42P16",
        Error::WrongType(_) => "42804",
        Error::Calculation("division by zero") => "22012",
        Error::Calculation(_) => "22003",
        Error::WrongParameterCount { .. } => "08P01",
        Error::KeyTooLarge(_) => "54000",
        Error::Io(_) => "58030",
        Error::PageNotFound(_)
        | Error::CorruptPage(_)
        | Error::CorruptRow(_)
        | Error::CorruptKey(_) => "XX001",
        _ => "XX000",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reals_look_like_in_postgres() {
        for (value, expected) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (1.0, "1"),
            (-2.5, "-2.5"),
            (0.1 + 0.2, "0.30000000000000004"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (123_456_789_012_345.0, "123456789012345"),
            (1e15, "1e+15"),
            (-1.5e300, "-1.5e+300"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
            (f64::NAN, "NaN"),
        ] {
            assert_eq!(show_real(value), expected);
        }
    }
}
