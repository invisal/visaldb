//! Speaks the protocol of PostgreSQL, so that its clients can use the database.
//!
//! Each client has a thread of its own. Reading and writing the file blocks the thread,
//! and this way only the client that needs it has to wait.

mod settings;
mod value;

use std::{
    collections::HashSet,
    fmt::Debug,
    io::Write as _,
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::Arc,
    thread,
};

use async_trait::async_trait;
use futures::{Sink, SinkExt, stream};
use pgwire::{
    api::{
        ClientInfo, ClientPortalStore, DEFAULT_NAME, ErrorHandler, PgWireServerHandlers,
        Type as PgType,
        auth::{StartupHandler, noop::NoopStartupHandler},
        portal::{Format, Portal},
        query::{
            ExtendedQueryHandler, SimpleQueryHandler, send_execution_response, send_query_response,
        },
        results::{DataRowEncoder, FieldFormat, FieldInfo, QueryResponse, Response, Tag},
        stmt::{QueryParser, StoredStatement},
        store::{Entry, PortalStore},
    },
    error::{ErrorInfo, PgWireError, PgWireResult},
    messages::{
        PgWireBackendMessage,
        data::{NoData, ParameterDescription},
        extendedquery::{
            Close, CloseComplete, Describe, Parse, ParseComplete, TARGET_TYPE_BYTE_STATEMENT,
        },
        response::TransactionStatus,
    },
    tokio::process_socket,
};
use tokio::sync::Mutex;
use visaldb::{
    Database, Error,
    relational::{Type, Value},
    sql::{Connection, Description, Prepared, QueryResult, statement_end},
    store::{Cache, FileStore, MAIN_BRANCH},
};

use settings::{Request, Settings};
use value::{chosen_type, decode, encode, formats, pg_type};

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
    let session = Arc::new(Session(Arc::new(Mutex::new(State {
        connection: database.connect(MAIN_BRANCH),
        settings: Settings::default(),
        prepared: HashSet::new(),
        closed: Vec::new(),
    }))));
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

    fn extended_query_handler(&self) -> Arc<impl ExtendedQueryHandler> {
        self.0.clone()
    }

    fn startup_handler(&self) -> Arc<impl StartupHandler> {
        self.0.clone()
    }

    fn error_handler(&self) -> Arc<impl ErrorHandler> {
        self.0.clone()
    }
}

/// One client. Never locked by two at the same time, as a client sends one query at a time.
#[derive(Clone)]
struct Session(Arc<Mutex<State>>);

struct State {
    connection: Connection<'static, Store>,
    settings: Settings,
    /// Names of the prepared statements that the client has not closed.
    prepared: HashSet<String>,
    /// Those that DEALLOCATE has closed, but that are still stored.
    closed: Vec<String>,
}

/// A statement that the client has prepared.
struct Statement {
    command: Command,
    description: Description,
    /// The type of each parameter: what the client has chosen, or else what we tell it.
    parameters: Vec<PgType>,
}

enum Command {
    Sql(Box<Prepared>),
    Setting(Request),
}

impl NoopStartupHandler for Session {}

impl ErrorHandler for Session {
    /// Some errors are found before the statement runs, or after it. The client is told
    /// that the transaction has failed, so that has to be true.
    fn on_error<C: ClientInfo>(&self, _client: &C, _error: &mut PgWireError) {
        if let Ok(mut state) = self.0.try_lock() {
            state.connection.fail();
        }
    }
}

#[async_trait]
impl SimpleQueryHandler for Session {
    async fn do_query<C>(&self, client: &mut C, query: &str) -> PgWireResult<Vec<Response>>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let state = &mut *self.0.lock().await;
        let mut responses = Vec::new();
        if let Err(error) = run_all(state, query, &mut responses).await {
            // What follows is not run, but what was before it has its answer.
            for response in responses {
                match response {
                    Response::Query(rows) => send_query_response(client, rows, true).await?,
                    Response::Execution(tag)
                    | Response::TransactionStart(tag)
                    | Response::TransactionEnd(tag) => send_execution_response(client, tag).await?,
                    _ => {}
                }
            }
            state.show_transaction(client);
            state.remove_closed(client);
            return Err(error);
        }
        state.remove_closed(client);
        if responses.is_empty() {
            responses.push(Response::EmptyQuery);
        }
        Ok(responses)
    }
}

/// With this, a client first sends the statement, then asks for its types, and then runs it
/// any number of times with parameters.
///
/// Without BEGIN, each run is a transaction of its own. In PostgreSQL, those that a client
/// sends without waiting for an answer are one.
#[async_trait]
impl ExtendedQueryHandler for Session {
    type Statement = Arc<Statement>;
    type QueryParser = Self;

    fn query_parser(&self) -> Arc<Self> {
        Arc::new(self.clone())
    }

    async fn on_parse<C>(&self, client: &mut C, message: Parse) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let name = message.name.as_deref().unwrap_or(DEFAULT_NAME);
        match StoredStatement::parse(client, &message, self.query_parser()).await? {
            Some(statement) => client.portal_store().put_statement(Arc::new(statement)),
            None => client.portal_store().put_empty_statement(name),
        }
        self.0.lock().await.prepared.insert(name.to_owned());
        let done = PgWireBackendMessage::ParseComplete(ParseComplete::new());
        client.feed(done).await?;
        Ok(())
    }

    /// For a statement with parameters but no result, such as an UPDATE, the default answer
    /// is a result without columns. JDBC then fails, as it expects none.
    async fn on_describe<C>(&self, client: &mut C, message: Describe) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let name = message.name.as_deref().unwrap_or(DEFAULT_NAME);
        if message.target_type == TARGET_TYPE_BYTE_STATEMENT
            && let Some(Entry::Value(stored)) = client.portal_store().get_statement(name)
            && stored.statement.description.columns.is_empty()
        {
            let types = stored.statement.parameters.iter().map(PgType::oid);
            let types = ParameterDescription::new(types.collect());
            client
                .feed(PgWireBackendMessage::ParameterDescription(types))
                .await?;
            client
                .feed(PgWireBackendMessage::NoData(NoData::new()))
                .await?;
            return Ok(());
        }
        self._on_describe(client, message).await
    }

    async fn on_close<C>(&self, client: &mut C, message: Close) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let name = message.name.as_deref().unwrap_or(DEFAULT_NAME);
        if message.target_type == TARGET_TYPE_BYTE_STATEMENT {
            self.0.lock().await.prepared.remove(name);
            client.portal_store().rm_statement(name);
        } else {
            client.portal_store().rm_portal(name);
        }
        let done = PgWireBackendMessage::CloseComplete(CloseComplete::new());
        client.feed(done).await?;
        Ok(())
    }

    async fn do_query<C>(
        &self,
        client: &mut C,
        portal: &Portal<Self::Statement>,
        _max_rows: usize,
    ) -> PgWireResult<Response>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let statement = &*portal.statement.statement;
        let parameters = read_parameters(portal)?;
        let state = &mut *self.0.lock().await;
        let result = run_command(
            state,
            &statement.command,
            &parameters,
            Some(&statement.description.types),
            &portal.result_column_format,
        );
        let result = result.await;
        if result.is_err() {
            state.show_transaction(client);
        }
        state.remove_closed(client);
        result
    }
}

#[async_trait]
impl QueryParser for Session {
    type Statement = Arc<Statement>;

    async fn parse_sql<C>(
        &self,
        _client: &C,
        sql: &str,
        types: &[Option<PgType>],
    ) -> PgWireResult<Option<Self::Statement>>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let statements = split(sql);
        let sql = match statements[..] {
            [] => return Ok(None),
            [sql] => sql,
            _ => {
                let reason = "a prepared statement can only have one command";
                return Err(failure("42601", reason));
            }
        };
        let state = &mut *self.0.lock().await;
        let command = parse(state, sql)?;
        let is_chosen = |chosen: &&PgType| **chosen != PgType::UNKNOWN;
        let chosen = types.iter().map(|each| each.as_ref().filter(is_chosen));
        let chosen: Vec<_> = chosen.collect();
        let known = chosen.iter().map(|each| each.and_then(chosen_type));
        let known: Vec<_> = known.collect();
        let description = match &command {
            Command::Sql(prepared) => {
                let description = state.connection.describe(prepared, &known).await;
                description.map_err(|error| sql_failure(&error))?
            }
            Command::Setting(request) => request.describe(),
        };
        let parameters = description.parameters.iter().enumerate();
        let parameters = parameters.map(|(index, found)| {
            let chosen = chosen.get(index).copied().flatten();
            chosen.cloned().unwrap_or_else(|| pg_type(*found))
        });
        Ok(Some(Arc::new(Statement {
            command,
            parameters: parameters.collect(),
            description,
        })))
    }

    fn get_parameter_types(&self, statement: &Self::Statement) -> PgWireResult<Vec<PgType>> {
        Ok(statement.parameters.clone())
    }

    fn get_result_schema(
        &self,
        statement: &Self::Statement,
        format: Option<&Format>,
    ) -> PgWireResult<Vec<FieldInfo>> {
        let Description { columns, types, .. } = &statement.description;
        fields(columns, types, format.unwrap_or(&Format::UnifiedText))
    }
}

impl State {
    /// After an error, the client is told that an open transaction has failed. But COMMIT
    /// has ended it, even if it fails.
    fn show_transaction(&self, client: &mut impl ClientInfo) {
        if !self.connection.in_transaction() {
            client.set_transaction_status(TransactionStatus::Idle);
        }
    }

    fn remove_closed(&mut self, client: &impl ClientPortalStore<PortalStore: PortalStore>) {
        for name in self.closed.drain(..) {
            client.portal_store().rm_statement(&name);
        }
    }
}

fn read_parameters(portal: &Portal<Arc<Statement>>) -> PgWireResult<Vec<Value>> {
    let types = &portal.statement.statement.parameters;
    if portal.parameters.len() != types.len() {
        let (expected, found) = (types.len(), portal.parameters.len());
        return Err(sql_failure(&Error::WrongParameterCount { expected, found }));
    }
    let formats = formats(&portal.parameter_format, types.len())?;
    let parameters = portal.parameters.iter().zip(types).zip(formats).enumerate();
    let values = parameters.map(|(index, ((bytes, pg_type), format))| match bytes {
        Some(bytes) => decode(bytes, format, pg_type, index + 1),
        None => Ok(Value::Null),
    });
    values.collect()
}

/// Runs all statements of a query. As in PostgreSQL, they are one transaction, unless
/// the query has BEGIN, COMMIT or ROLLBACK itself.
async fn run_all(
    state: &mut State,
    query: &str,
    responses: &mut Vec<Response>,
) -> PgWireResult<()> {
    let statements = split(query);
    let is_control = |statement: &&str| {
        let prepared = state.connection.prepare(statement);
        prepared.is_ok_and(|each| matches!(each.command(), "BEGIN" | "COMMIT" | "ROLLBACK"))
    };
    let is_together = statements.len() > 1
        && !state.connection.in_transaction()
        && !statements.iter().any(is_control);
    if !is_together {
        for statement in statements {
            responses.push(run_one(state, statement).await?);
        }
        return Ok(());
    }

    control(state, "BEGIN").await?;
    for statement in statements {
        match run_one(state, statement).await {
            Ok(response) => responses.push(response),
            Err(error) => {
                control(state, "ROLLBACK").await?;
                return Err(error);
            }
        }
    }
    control(state, "COMMIT").await
}

async fn control(state: &mut State, sql: &str) -> PgWireResult<()> {
    let result = state.connection.execute(sql, &[]).await;
    result.map(drop).map_err(|error| sql_failure(&error))
}

async fn run_one(state: &mut State, sql: &str) -> PgWireResult<Response> {
    match parse(state, sql) {
        Ok(command) => run_command(state, &command, &[], None, &Format::UnifiedText).await,
        Err(error) => {
            state.connection.fail();
            Err(error)
        }
    }
}

fn parse(state: &State, sql: &str) -> PgWireResult<Command> {
    if let Some(request) = Request::parse(sql) {
        return request.map(Command::Setting);
    }
    let prepared = state.connection.prepare(sql);
    prepared
        .map(|prepared| Command::Sql(Box::new(prepared)))
        .map_err(|error| sql_failure(&error))
}

/// Runs a statement. `types` are those of the result that the client was told, if it was.
async fn run_command(
    state: &mut State,
    command: &Command,
    parameters: &[Value],
    types: Option<&[Option<Type>]>,
    format: &Format,
) -> PgWireResult<Response> {
    let prepared = match command {
        Command::Sql(prepared) => prepared,
        Command::Setting(Request::Set(name, value)) => {
            state.settings.set(name, value);
            return Ok(Response::Execution(Tag::new("SET")));
        }
        Command::Setting(Request::Deallocate(None)) => {
            state.closed.extend(state.prepared.drain());
            return Ok(Response::Execution(Tag::new("DEALLOCATE ALL")));
        }
        Command::Setting(Request::Deallocate(Some(name))) => {
            let Some(name) = state.prepared.take(name) else {
                let reason = format!("prepared statement {name:?} not found");
                return Err(failure("26000", reason));
            };
            state.closed.push(name);
            return Ok(Response::Execution(Tag::new("DEALLOCATE")));
        }
        Command::Setting(request @ Request::Show(name)) => {
            let Description { columns, types, .. } = request.describe();
            let result = QueryResult {
                columns,
                rows: vec![vec![Value::Text(state.settings.get(name))]],
                types,
                changes: 0,
            };
            return Ok(Response::Query(rows(result, None, format, "SHOW")?));
        }
    };
    let command = prepared.command();
    let result = match (command, state.connection.run(prepared, parameters).await) {
        // PostgreSQL only warns about these.
        ("COMMIT" | "ROLLBACK", Err(Error::NoTransaction)) => QueryResult::default(),
        ("COMMIT", Err(Error::TransactionFailed)) => {
            return Ok(Response::TransactionEnd(Tag::new("ROLLBACK")));
        }
        (_, result) => result.map_err(|error| sql_failure(&error))?,
    };
    let changes = Tag::new(command).with_rows(result.changes as usize);
    Ok(match command {
        "SELECT" | "EXPLAIN" => Response::Query(rows(result, types, format, command)?),
        "BEGIN" => Response::TransactionStart(Tag::new(command)),
        "COMMIT" | "ROLLBACK" => Response::TransactionEnd(Tag::new(command)),
        "INSERT" if !result.columns.is_empty() => {
            Response::Query(rows(result, types, format, "INSERT 0")?)
        }
        // The 0 was once the ID of the new row.
        "INSERT" => Response::Execution(changes.with_oid(0)),
        "UPDATE" | "DELETE" => Response::Execution(changes),
        _ => Response::Execution(Tag::new(command)),
    })
}

fn rows(
    result: QueryResult,
    types: Option<&[Option<Type>]>,
    format: &Format,
    command: &str,
) -> PgWireResult<QueryResponse> {
    if let Some(types) = types
        && !is_same_result(types, &result.types)
    {
        let reason = "the columns of the result have changed since the statement was prepared, \
                      so it has to be prepared again";
        return Err(failure("0A000", reason));
    }
    let types = types.unwrap_or(&result.types).to_vec();
    let fields = Arc::new(fields(&result.columns, &types, format)?);
    let mut encoder = DataRowEncoder::new(fields.clone());
    let columns = fields.clone();
    let rows = result.rows.into_iter().map(move |row| {
        for ((value, value_type), field) in row.iter().zip(&types).zip(&*columns) {
            encode(&mut encoder, value, *value_type, field.format())?;
        }
        Ok(encoder.take_row())
    });
    let mut response = QueryResponse::new(fields, stream::iter(rows));
    response.set_command_tag(command);
    Ok(response)
}

/// Returns whether a result has the columns that were described. A column that was always
/// NULL may have values now.
fn is_same_result(described: &[Option<Type>], found: &[Option<Type>]) -> bool {
    described.len() == found.len()
        && (described.iter().zip(found)).all(|(a, b)| a.is_none() || b.is_none() || a == b)
}

/// Describes the columns of a result.
fn fields(
    names: &[String],
    types: &[Option<Type>],
    format: &Format,
) -> PgWireResult<Vec<FieldInfo>> {
    let columns = names.iter().zip(types).zip(formats(format, names.len())?);
    let fields = columns.map(|((name, value_type), format): (_, FieldFormat)| {
        FieldInfo::new(name.clone(), None, None, pg_type(*value_type), format)
    });
    Ok(fields.collect())
}

fn failure(code: &str, reason: impl Into<String>) -> PgWireError {
    let info = ErrorInfo::new("ERROR".into(), code.into(), reason.into());
    PgWireError::UserError(Box::new(info))
}

fn sql_failure(error: &Error) -> PgWireError {
    failure(error_code(error), error.to_string())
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
        Error::MissingParent { .. } | Error::StillReferenced { .. } => "23503",
        Error::StillNeeded { .. } => "2BP01",
        Error::TextTooLong { .. } => "22001",
        Error::NumberTooLarge { .. } => "22003",
        Error::Syntax(_) | Error::WrongValueCount { .. } => "42601",
        Error::Unsupported(_) => "0A000",
        Error::InvalidQuery(_) => "42000",
        Error::TableNotFound(_) | Error::ViewNotFound(_) => "42P01",
        Error::ColumnNotFound(_) => "42703",
        Error::ColumnExists(_) => "42701",
        Error::IndexNotFound(_) => "42704",
        Error::TableExists(_) | Error::IndexExists(_) => "42P07",
        Error::InvalidTable(_) => "42P16",
        Error::WrongType(_) => "42804",
        Error::Calculation("division by zero") => "22012",
        Error::Calculation(_) => "22003",
        Error::WrongParameterCount { .. } => "08P01",
        Error::KeyTooLarge(_) => "54000",
        Error::NoNumbersLeft(_) => "2200H",
        Error::InvalidText { .. } => "22P02",
        Error::TooManyRows => "21000",
        Error::Io(_) => "58030",
        Error::CommitUnknown => "08007",
        Error::PageNotFound(_)
        | Error::CorruptPage(_)
        | Error::CorruptRow(_)
        | Error::CorruptKey(_) => "XX001",
        _ => "XX000",
    }
}
