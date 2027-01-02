//! Speaks the protocol of PostgreSQL, so that its clients can use the database.
//!
//! Each client has a thread of its own. Reading and writing the disk blocks the thread,
//! and this way only the client that needs it has to wait.

mod admin;
mod clients;
mod insights;
mod load;
mod locks;
mod mcp;
mod owner;
mod pages;
mod query;
mod roles;
mod samples;
mod server;
mod settings;
mod tls;
mod together;
mod value;
mod web;

use std::{
    collections::{HashSet, VecDeque},
    fmt::{Debug, Display},
    io::Write as _,
    net::{SocketAddr, TcpListener, TcpStream},
    ops::{Deref, DerefMut},
    path::Path,
    pin::pin,
    sync::{Arc, Mutex as StdMutex, PoisonError},
    thread,
    time::{Instant, SystemTime},
};

use async_trait::async_trait;
use futures::{Sink, SinkExt, stream};
use pgwire::{
    api::{
        ClientInfo, ClientPortalStore, DEFAULT_NAME, ErrorHandler, METADATA_DATABASE,
        METADATA_USER, PgWireServerHandlers, PidSecretKeyGenerator, RandomPidSecretKeyGenerator,
        Type as PgType,
        auth::{
            AuthDriver, DefaultServerParameterProvider, StartupHandler, driver::AuthOutcome,
            mechanism::AuthMechanismFactory, protocol_negotiation, sasl::scram::ScramAuth,
            save_startup_parameters_to_metadata,
        },
        cancel::CancelHandler,
        copy::CopyHandler,
        portal::{Format, Portal},
        query::{
            ExtendedQueryHandler, SimpleQueryHandler, send_execution_response, send_query_response,
        },
        results::{
            CopyResponse, DataRowEncoder, FieldFormat, FieldInfo, QueryResponse, Response, Tag,
        },
        stmt::{QueryParser, StoredStatement},
        store::{Entry, PortalStore},
    },
    error::{ErrorInfo, PgWireError, PgWireResult},
    messages::{
        PgWireBackendMessage, PgWireFrontendMessage,
        cancel::CancelRequest,
        copy::{CopyData, CopyDone, CopyFail},
        data::{NoData, ParameterDescription},
        extendedquery::{
            Bind, BindComplete, Close, CloseComplete, Describe, Execute, Parse, ParseComplete,
            TARGET_TYPE_BYTE_STATEMENT,
        },
        response::TransactionStatus,
        simplequery::Query,
        startup::SecretKey,
    },
    tokio::process_socket,
};
use tokio::sync::{MappedMutexGuard, Mutex, MutexGuard};
use visaldb::{
    Error, Raised, Severity,
    relational::{Type, Value},
    rows_read,
    sql::{
        Connection, Description, Prepared, QueryResult,
        pg::{ActivityState, Level},
        statement_end,
    },
    store::MAIN_BRANCH,
};

use admin::Admin;
use clients::{Client, Listed};
use insights::{Run, Shape};
use server::{Access, Attached, Refusal, Running, Served, Server, Store};
use settings::{Request, STATEMENT_TIMEOUT, Settings};
use tls::Tls;
pub use tls::TlsFiles;
use together::Together;
use value::{array_type, chosen_type, decode, encode, formats, pg_type};

use crate::{
    Failure, HELP,
    config::{self, Config, Options, Place},
    is_empty,
};

pub const DEFAULT_PORT: u16 = 5432;

/// For deep expressions, and for triggers that run inside of each other. Only what is used
/// takes memory. The most triggers inside of each other need less than 1 MB with optimization,
/// and between 6 and 8 MB without, which the tests run (see
/// `docs/lessons/051-a-stack-that-only-fits-when-optimized.md`).
const STACK_BYTES: usize = 32 << 20;

pub fn run(arguments: &[String]) -> Result<(), Failure> {
    let Some(mut config) = read_arguments(arguments)? else {
        print!("{HELP}");
        return Ok(());
    };
    // First the port, so that a wrong one creates nothing.
    let tls = config.tls.clone();
    let tls = tls.map(|files| Tls::load(files, config.allow_no_tls));
    let tls = tls.transpose().map_err(|error| format!("tls: {error}"))?;
    let listener = listen(config.listen)?;
    // Such as port 0: the one that was given, for the admin pages.
    config.listen = listener.local_addr()?;
    let admin = config.admin.take().map(|admin| web::listen(&admin));
    let tls = match tls {
        None if config.needs_certificate => {
            let directory = match &config.place {
                Place::Files(files) => &files.path,
                Place::S3(s3) => &s3.local_path,
            };
            let made = TlsFiles::own(directory).and_then(|files| Tls::load(files, false));
            Some(made.map_err(|error| format!("tls: {error}"))?)
        }
        tls => tls,
    };
    let server = Server::of_config(config, tls)?;
    let admin = admin.transpose()?.flatten();
    // It is used until the program ends. To end it is safe at any time, as after a crash.
    let server: &'static _ = Box::leak(Box::new(server));
    end_on_signal(server)?;
    println!("listening on {}", listener.local_addr()?);
    std::io::stdout().flush()?;
    // Whoever started the server may have stopped reading, so nothing from here may fail
    // because of the output: a closed pipe would end the server without a word.
    if let Some(admin) = admin {
        web::start(server, admin)?;
    }
    let _ = std::io::stdout().flush();
    for socket in listener.incoming() {
        let client = socket.and_then(|socket| {
            let thread = thread::Builder::new().stack_size(STACK_BYTES);
            thread.spawn(move || {
                if let Err(error) = serve(server, socket) {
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

/// Returns `None` if someone only asks for help.
fn read_arguments(arguments: &[String]) -> Result<Option<Config>, Failure> {
    let mut options = Options::default();
    let mut paths = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let mut value = || {
            let value = arguments.next().cloned();
            value.ok_or_else(|| format!("{argument} needs an address"))
        };
        match argument.as_str() {
            "--help" | "-h" => return Ok(None),
            "--listen" => options.listen = Some(value()?),
            "--admin-listen" => options.admin_listen = Some(value()?),
            "--dangerous-allow-no-tls" => options.allow_no_tls = true,
            option if option.starts_with('-') => {
                return Err(format!("unknown option {option}\n\n{HELP}").into());
            }
            path => paths.push(Path::new(path)),
        }
    }
    let [path] = paths[..] else {
        return Err(HELP.into());
    };
    let show = path.display();
    if config::is_config(path) {
        let Options {
            listen: None,
            admin_listen: None,
            allow_no_tls: false,
        } = options
        else {
            return Err(format!("{show} is a config, so say it there and not in options").into());
        };
        return config::read(path).map(Some);
    }
    // Rather a mistake than the name of a directory.
    if !path.exists() && path.extension().is_some_and(|end| end == "json") {
        return Err(format!("{show} does not exist").into());
    }
    if path.is_file() {
        return Err(format!("{show} is not a config, which is JSON, and not a directory").into());
    }
    check_directory(path)?;
    config::of_directory(path, options).map(Some)
}

/// Fails for a directory that has something else, such as the home directory.
fn check_directory(path: &Path) -> Result<(), Failure> {
    let show = path.display();
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot open {show}: {error}").into()),
    };
    if path.join(".databases").is_dir() {
        return Ok(());
    }
    if path.join("segment").is_dir() {
        let reason = "is one database, and serve needs the directory that has all of them";
        return Err(format!("{show} {reason}").into());
    }
    // A new disk has the last one, and what starts with a dot can be ours, such as `.lock`.
    let is_other = |name: &str| !name.starts_with('.') && name != "lost+found";
    let mut names = entries.filter_map(|entry| Some(entry.ok()?.file_name()));
    if names.any(|name| is_other(&name.to_string_lossy())) {
        let reason = "has something else in it, so choose an empty directory or a new one";
        return Err(format!("{show} {reason}").into());
    }
    Ok(())
}

fn listen(address: SocketAddr) -> Result<TcpListener, Failure> {
    let listener = TcpListener::bind(address);
    listener.map_err(|error| format!("cannot listen on {address}: {error}").into())
}

/// Ends the program in order when it is asked to, and at once when it is asked twice.
fn end_on_signal(server: &'static Server) -> std::io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut signals = {
        let _inside = runtime.enter();
        use tokio::signal::unix::{SignalKind, signal};
        (
            signal(SignalKind::terminate())?,
            signal(SignalKind::interrupt())?,
        )
    };
    thread::Builder::new().spawn(move || {
        let mut next = || {
            runtime.block_on(async {
                tokio::select! {
                    _ = signals.0.recv() => {}
                    _ = signals.1.recv() => {}
                }
            });
        };
        next();
        thread::spawn(|| {
            server.stop();
            std::process::exit(0);
        });
        next();
        std::process::exit(1);
    })?;
    Ok(())
}

fn serve(server: &'static Server, socket: TcpStream) -> std::io::Result<()> {
    let client = server.clients.connect(socket.peer_addr()?);
    socket.set_nonblocking(true)?;
    socket.set_nodelay(true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let tls = server.tls.as_ref().map(Tls::identity);
    let (acceptor, binding) = tls.map(|tls| (tls.acceptor, tls.binding)).unzip();
    let session = Arc::new(Session {
        server,
        binding: binding.flatten(),
        client: client.clone(),
        state: Arc::new(Mutex::new(None)),
    });
    let serve = async {
        client.watch(tokio::net::TcpStream::from_std(socket.try_clone()?)?);
        let socket = tokio::net::TcpStream::from_std(socket)?;
        // In this order, so that the answer to a statement is on its way before the end.
        tokio::select! {
            biased;
            done = process_socket(socket, acceptor, Handlers(session)) => done,
            () = client.ended() => Ok(()),
        }
    };
    // At the end, this drops the connection, which rolls back an open transaction.
    runtime.block_on(serve)
}

/// The most rows that one Execute message gets. See `on_execute`.
const MOST_ROWS_AT_ONCE: i32 = 100_000;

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

    fn copy_handler(&self) -> Arc<impl CopyHandler> {
        self.0.clone()
    }

    fn error_handler(&self) -> Arc<impl ErrorHandler> {
        self.0.clone()
    }

    fn cancel_handler(&self) -> Arc<impl CancelHandler> {
        self.0.clone()
    }
}

/// One client.
#[derive(Clone)]
struct Session {
    server: &'static Server,
    /// The certificate that this connection has, if it uses TLS and a login can be bound to it.
    binding: Option<Arc<[u8]>>,
    client: Arc<Client>,
    /// `None` until the client has logged in. Never locked by two at the same time, as a
    /// client sends one query at a time.
    state: Arc<Mutex<Option<State>>>,
}

impl Session {
    /// For a statement. Fails, and ends the session, if the database can no longer be used.
    /// pgwire keeps a failed transaction failed until it ends. But a savepoint can undo
    /// what failed. Then the statement starts as in an open transaction, and anything
    /// but ROLLBACK or ROLLBACK TO fails it again.
    async fn may_go_back(&self, client: &mut impl ClientInfo) {
        if client.transaction_status() == TransactionStatus::Error
            && let Ok(state) = self.state().await
            && state.connection.can_go_back()
        {
            client.set_transaction_status(TransactionStatus::Transaction);
        }
    }

    async fn state(&self) -> PgWireResult<Active<'_>> {
        let stopped = || fatal("57P01", "the server is shutting down");
        let running = self.server.begin().ok_or_else(stopped)?;
        let state = MutexGuard::try_map(self.state.lock().await, Option::as_mut);
        let state = state.map_err(|_| fatal("08P01", "not logged in"))?;
        check_owner(state.served)?;
        // A COPY goes on, so it is not too late to stop it.
        if state.copy.is_none() {
            state.client.forget_cancel();
        }
        if state.client.is_ending() {
            return Err(ended());
        }
        state.client.set_running(true);
        Ok(Active {
            state,
            _running: running,
        })
    }
}

/// The state of a session while a statement runs.
struct Active<'a> {
    state: MappedMutexGuard<'a, State>,
    _running: Running,
}

impl Deref for Active<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        &self.state
    }
}

impl DerefMut for Active<'_> {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.state
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.state.settle();
        self.state.client.set_running(false);
    }
}

/// What a client gets that someone ended, as in PostgreSQL.
fn ended() -> PgWireError {
    fatal(
        "57P01",
        "terminating connection due to administrator command",
    )
}

/// Fails if another server has the database, as what this one reads is old.
fn check_owner(served: &Served) -> PgWireResult<()> {
    if served.database.store().store().is_taken_over() {
        let name = &served.name;
        let reason = format!("another server has opened database {name:?}, so connect to that");
        return Err(fatal("57P01", reason));
    }
    Ok(())
}

struct State {
    server: &'static Server,
    served: &'static Served,
    /// Keeps the database from being dropped while the session uses it.
    _attached: Attached,
    connection: Connection<'static, Store>,
    client: Arc<Client>,
    access: Access,
    /// Keeps it in the list of clients.
    _listed: Listed,
    settings: Settings,
    /// Names of the prepared statements that the client has not closed.
    prepared: HashSet<String>,
    /// Those that DEALLOCATE has closed, but that are still stored.
    closed: Vec<String>,
    copy: Option<Incoming>,
    /// The advisory locks that the session has.
    locks: locks::Held,
    /// What triggers said, which the client has not got yet.
    notices: Vec<Raised>,
}

impl State {
    /// Says what the client does now, after a statement or a part of one.
    fn settle(&self) {
        self.client.settle(match &self.connection {
            // The statement goes on with its rows.
            _ if self.copy.is_some() => ActivityState::Active,
            connection if connection.has_failed() => ActivityState::InFailedTransaction,
            connection if connection.in_transaction() => ActivityState::InTransaction,
            _ => ActivityState::Idle,
        });
    }

    /// What the client gets for an error of a statement.
    fn failure(&self, error: &Error) -> PgWireError {
        match error {
            Error::Canceled(_) if self.client.is_ending() => ended(),
            error => sql_failure(error),
        }
    }

    fn set(&mut self, name: &'static str, value: &str) {
        self.settings.set(name, value);
        if name == "application_name" {
            self.client.set_application(value);
        }
    }

    /// Must be called after each statement, as the next one forgets what this one said.
    fn keep_notices(&mut self) {
        let level = self
            .settings
            .get("client_min_messages")
            .to_ascii_lowercase();
        let said = self.connection.take_messages().into_iter();
        // As in PostgreSQL, INFO is always sent.
        self.notices.extend(said.filter(|each| match &*level {
            "warning" => matches!(each.severity, Severity::Warning | Severity::Info),
            "error" => each.severity == Severity::Info,
            _ => true,
        }));
    }

    async fn send_notices<C>(&mut self, client: &mut C) -> PgWireResult<()>
    where
        C: Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        for raised in std::mem::take(&mut self.notices) {
            let severity = raised.severity.to_string();
            let mut info = ErrorInfo::new(severity, raised.code, raised.message);
            info.detail = raised.detail;
            info.hint = raised.hint;
            let notice = PgWireBackendMessage::NoticeResponse(info.into());
            client.feed(notice).await?;
        }
        Ok(())
    }
}

/// A COPY whose data is on its way.
struct Incoming {
    prepared: Arc<Prepared>,
    shape: Shape,
    data: Vec<u8>,
}

/// Most data of one COPY. All of it is one transaction, whose changes are in memory until the
/// end.
const MAX_COPY: usize = 256 << 20;

/// A statement that the client has prepared.
struct Statement {
    command: Command,
    /// The start of its text, for the list of clients.
    sql: String,
    description: Description,
    /// The type of each parameter: what the client has chosen, or else what we tell it.
    parameters: Vec<PgType>,
}

enum Command {
    /// With what its runs are counted as.
    Sql(Arc<Prepared>, Shape),
    Setting(Request),
    Database(Admin),
}

#[async_trait]
impl StartupHandler for Session {
    async fn on_startup<C>(
        &self,
        client: &mut C,
        message: PgWireFrontendMessage,
    ) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let mut parameters = DefaultServerParameterProvider::default();
        parameters.server_version = visaldb::sql::pg::SERVER_VERSION.to_owned();
        // As SHOW says. Django calls set_config at each connection if this is another name.
        parameters.time_zone = "UTC".to_owned();
        let driver: AuthDriver<_> = AuthDriver::new(parameters);
        let driver = driver.with_pid_secret_key_generator(Arc::new(Pid(self.client.clone())));
        let (last, has_logged_in) = match message {
            PgWireFrontendMessage::Startup(startup) => {
                protocol_negotiation(client, &startup).await?;
                if let Some(tls) = &self.server.tls
                    && !client.is_secure()
                    && tls.is_needed(client.socket_addr().ip())
                {
                    // Before the login, so that nothing about it is sent.
                    let reason = "this server needs TLS: connect with sslmode=require";
                    refused_login(client.socket_addr(), "the client did not use TLS");
                    return Err(fatal("28000", reason));
                }
                save_startup_parameters_to_metadata(client, &startup);
                match self.server.roles.users() {
                    None => (None, false),
                    Some(users) => {
                        let mut scram = ScramAuth::new(users);
                        if let Some(certificate) = &self.binding {
                            scram.configure_certificate(certificate)?;
                        }
                        driver.begin_authentication(client, scram.create()).await?;
                        return Ok(());
                    }
                }
            }
            PgWireFrontendMessage::PasswordMessageFamily(message) => {
                match driver.advance_authentication(client, message).await {
                    Ok(AuthOutcome::Authenticated { final_message, .. }) => (final_message, true),
                    Ok(AuthOutcome::InProgress) => return Ok(()),
                    Err(PgWireError::InvalidPassword(_)) => {
                        // What clients send in SCRAM often has no name.
                        let user = client.metadata().get(METADATA_USER);
                        let user = user.map_or("", String::as_str);
                        // Only the log says which of the two it is: a client may not know.
                        let users = self.server.roles.users();
                        let is_known = users.is_some_and(|users| users.verifier(user).is_some());
                        let cause = match is_known {
                            true => format!("wrong password for user {user:?}"),
                            false => format!("there is no user {user:?}"),
                        };
                        refused_login(client.socket_addr(), &cause);
                        let reason = format!("password authentication failed for user {user:?}");
                        return Err(fatal("28P01", reason));
                    }
                    Err(error) => return Err(error),
                }
            }
            _ => return Ok(()),
        };
        let user = client.metadata().get(METADATA_USER);
        let user = user.cloned().unwrap_or_default();
        let (attached, level) = self.chosen(client, &user)?;
        let served = attached.0;
        let mut connection = served.database.connect(MAIN_BRANCH);
        let access = Access {
            user: user.clone(),
            database: served.name.clone(),
            id: served.id.clone(),
            level,
            has_logged_in,
        };
        let listed = self.server.clients.add(&self.client, access.clone());
        // Who changes the users ends those in the list, so this looks again once it is there.
        let is_same = self.server.level(&user, served) == Some(level)
            && (has_logged_in || !self.server.roles.has_users());
        if !is_same {
            return Err(fatal("28000", "the users have changed, so connect again"));
        }
        connection.set_session(visaldb::sql::pg::Session {
            database: served.name.clone(),
            user,
            pid: self.client.pid,
            activities: Some(self.server),
            level,
        });
        let mut state = State {
            server: self.server,
            served,
            _attached: attached,
            connection,
            client: self.client.clone(),
            access,
            _listed: listed,
            settings: Settings::default(),
            prepared: HashSet::new(),
            closed: Vec::new(),
            copy: None,
            locks: locks::Held::default(),
            notices: Vec::new(),
        };
        // Most clients say it when they connect, and not with SET.
        if let Some(name) = client.metadata().get("application_name") {
            state.set("application_name", name);
        }
        // Such as node-postgres, with the setting of the same name.
        if let Some(limit) = client.metadata().get(STATEMENT_TIMEOUT) {
            let limit = settings::duration(STATEMENT_TIMEOUT, limit);
            let limit = limit.map_err(|error| fatal("22023", error.to_string()))?;
            state.set(STATEMENT_TIMEOUT, &limit);
        }
        *self.state.lock().await = Some(state);
        driver.complete_authentication(client, last).await
    }
}

/// The number of a client, which it also gets when it connects.
struct Pid(Arc<Client>);

impl PidSecretKeyGenerator for Pid {
    fn generate(&self, client: &dyn ClientInfo) -> (i32, SecretKey) {
        let (_, key) = RandomPidSecretKeyGenerator::default().generate(client);
        self.0.set_key(key.clone());
        (self.0.pid, key)
    }
}

/// From a connection that does nothing else, and that needs no login.
#[async_trait]
impl CancelHandler for Session {
    async fn on_cancel_request(&self, request: CancelRequest) {
        let clients = &self.server.clients;
        clients.cancel_with_key(request.pid, &request.secret_key);
    }
}

impl Session {
    /// The database that the client asks for, and what its user may do there. Only after the
    /// login, as it tells which databases there are.
    fn chosen(&self, client: &impl ClientInfo, user: &str) -> PgWireResult<(Attached, Level)> {
        let metadata = client.metadata();
        // Without one, it is the name of the user, as in PostgreSQL.
        let name = metadata
            .get(METADATA_DATABASE)
            .filter(|name| !name.is_empty());
        let name = name.map_or(user, String::as_str);
        let entered = self.server.enter(user, name);
        let (attached, level) = entered.map_err(|Refusal(code, reason)| {
            refused_login(client.socket_addr(), &reason);
            fatal(code, reason)
        })?;
        check_owner(attached.0)?;
        Ok((attached, level))
    }
}

impl ErrorHandler for Session {
    /// Some errors are found before the statement runs, or after it. The client is told
    /// that the transaction has failed, so that has to be true.
    fn on_error<C: ClientInfo>(&self, _client: &C, _error: &mut PgWireError) {
        if let Ok(mut state) = self.state.try_lock()
            && let Some(state) = &mut *state
        {
            state.connection.fail();
            state.copy = None;
            state.settle();
        }
    }
}

#[async_trait]
impl SimpleQueryHandler for Session {
    async fn on_query<C>(&self, client: &mut C, query: Query) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        self.may_go_back(client).await;
        self._on_query(client, query).await
    }

    async fn do_query<C>(&self, client: &mut C, query: &str) -> PgWireResult<Vec<Response>>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let state = &mut *self.state().await?;
        state.client.begin(query.trim_start());
        let mut responses = Vec::new();
        let ran = run_all(state, query, &mut responses).await;
        state.send_notices(client).await?;
        if let Err(error) = ran {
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

    async fn on_execute<C>(&self, client: &mut C, message: Execute) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        self.may_go_back(client).await;
        // pgwire makes room for as many rows as the client asks for, before it has any. A
        // negative number is no limit, as in PostgreSQL. A client that asks for more than this
        // is told that the portal has more, and asks again, as it must anyway.
        let mut message = message;
        message.max_rows = message.max_rows.clamp(0, MOST_ROWS_AT_ONCE);
        self._on_execute(&mut Together(client), message).await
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
        self.state().await?.prepared.insert(name.to_owned());
        let done = PgWireBackendMessage::ParseComplete(ParseComplete::new());
        client.feed(done).await?;
        Ok(())
    }

    /// Like the default, which cannot be called from here, but does not flush.
    async fn on_bind<C>(&self, client: &mut C, message: Bind) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let name = message.statement_name.as_deref().unwrap_or(DEFAULT_NAME);
        match client.portal_store().get_statement(name) {
            Some(Entry::Value(statement)) => {
                let portal = Portal::try_new(&message, statement)?;
                client.portal_store().put_portal(Arc::new(portal));
            }
            Some(Entry::Empty) if !message.parameters.is_empty() => {
                let text = "an empty statement has no parameters".to_owned();
                let error = ErrorInfo::new("ERROR".to_owned(), "08P01".to_owned(), text);
                return Err(PgWireError::UserError(Box::new(error)));
            }
            Some(Entry::Empty) => {
                let portal = message.portal_name.as_deref().unwrap_or(DEFAULT_NAME);
                client.portal_store().put_empty_portal(portal);
            }
            None => return Err(PgWireError::StatementNotFound(name.to_owned())),
        }
        let done = PgWireBackendMessage::BindComplete(BindComplete::new());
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
        self._on_describe(&mut Together(client), message).await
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
            self.state().await?.prepared.remove(name);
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
        let state = &mut *self.state().await?;
        state.client.begin(&statement.sql);
        let result = run_command(
            state,
            &statement.command,
            &parameters,
            Some(&statement.description.types),
            &portal.result_column_format,
        );
        let result = result.await;
        state.send_notices(client).await?;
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
        let state = &mut *self.state().await?;
        let command = parse(state, sql)?;
        let is_chosen = |chosen: &&PgType| **chosen != PgType::UNKNOWN;
        let chosen = types.iter().map(|each| each.as_ref().filter(is_chosen));
        let chosen: Vec<_> = chosen.collect();
        let known = chosen.iter().map(|each| each.and_then(chosen_type));
        let known: Vec<_> = known.collect();
        let description = match &command {
            Command::Sql(prepared, _) => {
                let description = state.connection.describe(prepared, &known).await;
                description.map_err(|error| sql_failure(&error))?
            }
            Command::Setting(request) => request.describe(),
            Command::Database(_) => Description::default(),
        };
        let parameters = description.parameters.iter().enumerate();
        let parameters = parameters.map(|(index, found)| {
            let chosen = chosen.get(index).copied().flatten();
            let is_array = description.arrays.get(index) == Some(&true);
            chosen.cloned().unwrap_or_else(|| match is_array {
                true => array_type(&pg_type(*found)),
                false => pg_type(*found),
            })
        });
        Ok(Some(Arc::new(Statement {
            command,
            sql: clients::shorten(admin::without_password(sql)).to_owned(),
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

/// The rows of a COPY, which the client sends in pieces after the statement. They are only
/// added once all are here, so that a slow client does not keep a transaction open.
#[async_trait]
impl CopyHandler for Session {
    async fn on_copy_data<C>(&self, _client: &mut C, message: CopyData) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let state = &mut *self.state().await?;
        let stopped = state.client.check_cancel();
        stopped.map_err(|error| state.failure(&error))?;
        let Some(Incoming { data, .. }) = &mut state.copy else {
            return Err(failure("08P01", "data without COPY"));
        };
        if data.len() + message.data.len() > MAX_COPY {
            let reason = format!(
                "one COPY can have at most {} MB of data, so split it into several",
                MAX_COPY >> 20
            );
            return Err(failure("54000", reason));
        }
        data.extend_from_slice(&message.data);
        Ok(())
    }

    async fn on_copy_done<C>(&self, client: &mut C, _done: CopyDone) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let count = {
            let state = &mut *self.state().await?;
            let Some(Incoming {
                prepared,
                shape,
                data,
            }) = state.copy.take()
            else {
                return Err(failure("08P01", "the end of data without COPY"));
            };
            let limit = state.settings.statement_timeout();
            let copy = state.connection.copy(&prepared, &data);
            let (started, rows_before) = (Instant::now(), rows_read());
            let count = state.client.run(limit, pin!(copy)).await;
            let run = Run {
                time: started.elapsed(),
                rows_read: rows_read() - rows_before,
                rows_written: *count.as_ref().unwrap_or(&0) as u64,
                rows_returned: 0,
                failed: count.is_err(),
            };
            let database = &state.served.name;
            state.server.ran(database, "COPY", &shape, &run);
            state.keep_notices();
            state.send_notices(client).await?;
            count.map_err(|error| state.failure(&error))?
        };
        send_execution_response(client, Tag::new("COPY").with_rows(count as usize)).await
    }

    async fn on_copy_fail<C>(&self, _client: &mut C, message: CopyFail) -> PgWireError
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        failure("57014", format!("COPY was stopped: {}", message.message))
    }
}

/// Runs all statements of a query. As in PostgreSQL, they are one transaction, unless
/// the query has BEGIN, COMMIT or ROLLBACK itself.
async fn run_all(
    state: &mut State,
    query: &str,
    responses: &mut Vec<Response>,
) -> PgWireResult<()> {
    let statements = split(query);
    let is_one = statements.len() <= 1;
    let mut about_server = statements.iter().map(|each| Admin::parse(each));
    if !is_one
        && about_server
            .clone()
            .all(|each| matches!(each, Some(Ok(Admin::Role(_)))))
    {
        // Such as to create a role and say what it may do. They are one after another, and not
        // one transaction.
        for statement in statements {
            responses.push(run_one(state, statement).await?);
        }
        return Ok(());
    }
    if !is_one && let Some(admin) = about_server.find_map(|each| each) {
        // As in PostgreSQL, several statements in one query are one transaction.
        let command = admin.map_or("CREATE DATABASE", |admin| admin.command());
        return Err(in_transaction(command));
    }
    // Mistakes are reported once it is the turn of the statement.
    let several = if is_one { &[] } else { &statements[..] };
    let commands = several.iter().map(|statement| {
        let prepared = state.connection.prepare(statement);
        prepared.map_or("", |prepared| prepared.command())
    });
    let commands: Vec<_> = commands.collect();
    if commands.contains(&"COPY") {
        let reason = "not supported: COPY in one query with other statements";
        return Err(failure("0A000", reason));
    }
    let is_control = |command: &&str| {
        // Statements about branches cannot be in a transaction.
        matches!(
            *command,
            "BEGIN" | "COMMIT" | "ROLLBACK" | "RESTORE" | "SAVEPOINT" | "RELEASE" | "ROLLBACK TO"
        ) || command.contains("BRANCH")
    };
    let is_together =
        !is_one && !state.connection.in_transaction() && !commands.iter().any(is_control);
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
    if let Some(admin) = Admin::parse(sql) {
        return admin.map(Command::Database);
    }
    let prepared = state.connection.prepare_with_shape(sql);
    prepared
        .map(|(prepared, shape)| Command::Sql(Arc::new(prepared), Shape::new(shape)))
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
    let (prepared, shape) = match command {
        Command::Sql(prepared, shape) => (prepared, shape),
        Command::Database(admin) => {
            if state.connection.in_transaction() {
                return Err(in_transaction(admin.command()));
            }
            let refused = |Refusal(code, reason)| failure(code, reason);
            let Access { user, .. } = &state.access;
            if !matches!(admin, Admin::Role(_)) {
                let allowed = state.server.check_admin(user, admin.command());
                allowed.map_err(refused)?;
            }
            match admin {
                Admin::Role(statement) => {
                    let pid = Some(state.client.pid);
                    let changed = state
                        .server
                        .change_roles(user, pid, admin.command(), statement);
                    changed.map_err(refused)?;
                }
                Admin::Create(name) => state.server.create(name).map_err(refused)?,
                Admin::Drop { name, if_exists } => {
                    match state.server.drop(name, &state.served.name) {
                        Ok(()) => {}
                        // PostgreSQL only notices it.
                        Err(Refusal("3D000", _)) if *if_exists => {}
                        Err(refusal) => return Err(refused(refusal)),
                    }
                }
            }
            return Ok(Response::Execution(Tag::new(admin.command())));
        }
        Command::Setting(Request::Set(name, value)) => {
            state.set(name, value);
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
        Command::Setting(
            request @ (Request::Show(_)
            | Request::SetConfig(..)
            | Request::Lock { .. }
            | Request::Unlock(_)),
        ) => {
            let (value, tag) = match request {
                Request::Show(name) => (Value::Text(state.settings.get(name)), "SHOW"),
                Request::SetConfig(name, value) => {
                    state.set(name, value);
                    (Value::Text(value.clone()), "SELECT")
                }
                Request::Lock { key, wait } => {
                    let served = state.served;
                    // It can wait for as long as another client wants, and nothing is lost if
                    // it stops.
                    let limit = state.settings.statement_timeout();
                    let locks = &mut state.locks;
                    let take = async { Ok(locks.take(&served.locks, *key, *wait).await) };
                    let taken = state.client.run(limit, take).await;
                    let taken = taken.map_err(|error| state.failure(&error))?;
                    match wait {
                        true => (Value::Text(String::new()), "SELECT"),
                        false => (Value::Boolean(taken), "SELECT"),
                    }
                }
                Request::Unlock(Some(key)) => (Value::Boolean(state.locks.release(*key)), "SELECT"),
                Request::Unlock(None) => {
                    state.locks.release_all();
                    (Value::Text(String::new()), "SELECT")
                }
                _ => unreachable!("was checked above"),
            };
            let Description { columns, types, .. } = request.describe();
            let result = QueryResult {
                columns,
                rows: vec![vec![value]],
                types,
                changes: 0,
            };
            return Ok(Response::Query(rows(result, None, format, tag)?));
        }
    };
    let command = prepared.command();
    if command == "COPY" {
        let columns = state.connection.begin_copy(prepared).await;
        let columns = columns.map_err(|error| sql_failure(&error))?;
        state.copy = Some(Incoming {
            prepared: prepared.clone(),
            shape: shape.clone(),
            data: Vec::new(),
        });
        // 0 is text, which CSV also is.
        return Ok(Response::CopyIn(CopyResponse::new(
            0,
            columns,
            stream::empty(),
        )));
    }
    let limit = state.settings.statement_timeout();
    // Pinned here, as it is large, and each function that it is passed to would copy it to its
    // own part of the stack.
    // With a timer, for TAKE ... WAIT.
    let work = state
        .connection
        .run_with_timer(prepared, parameters, tokio::time::sleep);
    let (started, rows_before) = (Instant::now(), rows_read());
    let result = match prepared.waits() {
        true => state.client.run_while_connected(limit, pin!(work)).await,
        false => state.client.run(limit, pin!(work)).await,
    };
    let run = Run {
        time: started.elapsed(),
        rows_read: rows_read() - rows_before,
        rows_written: result.as_ref().map_or(0, |result| result.changes),
        rows_returned: result.as_ref().map_or(0, |result| result.rows.len() as u64),
        failed: result.is_err(),
    };
    let database = &state.served.name;
    state.server.ran(database, command, shape, &run);
    state.keep_notices();
    let result = match (command, result) {
        // PostgreSQL only warns about these.
        ("COMMIT" | "ROLLBACK", Err(Error::NoTransaction)) => QueryResult::default(),
        ("COMMIT", Err(Error::TransactionFailed)) => {
            return Ok(Response::TransactionEnd(Tag::new("ROLLBACK")));
        }
        (_, result) => result.map_err(|error| state.failure(&error))?,
    };
    let changes = Tag::new(command).with_rows(result.changes as usize);
    Ok(match command {
        "SELECT" | "EXPLAIN" => Response::Query(rows(result, types, format, command)?),
        "BEGIN" => Response::TransactionStart(Tag::new(command)),
        "COMMIT" | "ROLLBACK" => Response::TransactionEnd(Tag::new(command)),
        // The transaction goes on.
        "ROLLBACK TO" => Response::Execution(Tag::new("ROLLBACK")),
        "INSERT" if !result.columns.is_empty() => {
            Response::Query(rows(result, types, format, "INSERT 0")?)
        }
        // The 0 was once the ID of the new row.
        "INSERT" => Response::Execution(changes.with_oid(0)),
        "UPDATE" | "DELETE" if !result.columns.is_empty() => {
            Response::Query(rows(result, types, format, command)?)
        }
        "UPDATE" | "DELETE" => Response::Execution(changes),
        _ if !result.columns.is_empty() => Response::Query(rows(result, types, format, command)?),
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

fn in_transaction(command: &str) -> PgWireError {
    let reason = format!("{command} cannot run inside a transaction block");
    failure("25001", reason)
}

fn failure(code: &str, reason: impl Into<String>) -> PgWireError {
    let info = ErrorInfo::new("ERROR".into(), code.into(), reason.into());
    PgWireError::UserError(Box::new(info))
}

/// An error that ends the session.
/// Writes into the log of the server why someone could not log in, and from where. A client
/// is told less, and who runs the server cannot see what a client was told.
pub fn refused_login(from: impl Display, cause: &str) {
    eprintln!("login refused from {from}: {cause}");
    let mut recent = REFUSED.lock().unwrap_or_else(PoisonError::into_inner);
    if recent.len() == REFUSED_KEPT {
        recent.pop_front();
    }
    recent.push_back((SystemTime::now(), format!("from {from}: {cause}")));
}

/// How many refused logins are kept, for who asks the server how it is.
const REFUSED_KEPT: usize = 20;

static REFUSED: StdMutex<VecDeque<(SystemTime, String)>> = StdMutex::new(VecDeque::new());

/// The last refused logins since the server started, the oldest first.
pub fn refused_logins() -> Vec<(SystemTime, String)> {
    let recent = REFUSED.lock().unwrap_or_else(PoisonError::into_inner);
    recent.iter().cloned().collect()
}

fn fatal(code: &str, reason: impl Into<String>) -> PgWireError {
    let info = ErrorInfo::new("FATAL".into(), code.into(), reason.into());
    PgWireError::UserError(Box::new(info))
}

fn sql_failure(error: &Error) -> PgWireError {
    let mut info = ErrorInfo::new("ERROR".into(), error_code(error).into(), error.to_string());
    let cause = match error {
        Error::InCopy { error, .. } => error,
        error => error,
    };
    if let Error::Raised(raised) = cause {
        info.detail.clone_from(&raised.detail);
        info.hint.clone_from(&raised.hint);
    }
    PgWireError::UserError(Box::new(info))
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
fn error_code(error: &Error) -> &str {
    match error {
        Error::Raised(raised) => &raised.code,
        Error::Conflict { .. } => "40001",
        Error::InCopy { error, .. } => match **error {
            // The data is wrong, not the statement.
            Error::InvalidQuery(_) | Error::WrongValueCount { .. } => "22P04",
            ref error => error_code(error),
        },
        Error::TransactionFailed => "25P02",
        Error::TransactionExpired => "25P03",
        Error::TransactionTooLarge => "54000",
        Error::StatementMemory(_) => "53200",
        Error::TransactionOpen => "25001",
        Error::NoTransaction => "25P01",
        Error::DuplicateKey(_) | Error::DuplicateValue(_) => "23505",
        Error::NullNotAllowed(_) => "23502",
        Error::MissingParent { .. } | Error::StillReferenced { .. } => "23503",
        Error::CheckFailed { .. } => "23514",
        Error::StillNeeded { .. } | Error::NeededByTrigger { .. } => "2BP01",
        Error::FunctionNotFound(_) => "42883",
        Error::FunctionExists(_) => "42723",
        Error::TriggerNotFound { .. } => "42704",
        Error::TooManyTriggers(_) => "54001",
        Error::ChangedByTrigger(_) => "27000",
        Error::TriggerExists { .. } => "42710",
        Error::TextTooLong { .. } => "22001",
        Error::NumberTooLarge { .. } => "22003",
        Error::RowTooOld(_) => "23514",
        Error::Syntax(_) | Error::WrongValueCount { .. } => "42601",
        Error::Unsupported(_) | Error::NewerFormat { .. } | Error::NewerDefinition(_) => "0A000",
        Error::InvalidQuery(_) => "42000",
        Error::SequenceExists(_) => "42P07",
        Error::TableNotFound(_) | Error::ViewNotFound(_) | Error::SequenceNotFound(_) => "42P01",
        Error::ColumnNotFound(_) => "42703",
        Error::ColumnExists(_) => "42701",
        Error::IndexNotFound(_) | Error::ConstraintNotFound(_) => "42704",
        Error::TableExists(_) | Error::IndexExists(_) => "42P07",
        Error::InvalidTable(_) => "42P16",
        Error::WrongType(_) => "42804",
        Error::Calculation("division by zero") => "22012",
        Error::Calculation(reason) if reason.contains("LIKE pattern") => "22025",
        Error::Calculation("negative substring length") => "22011",
        Error::Calculation("the text has more than 256 MB") => "54000",
        Error::Calculation(_) => "22003",
        Error::WrongParameterCount { .. } => "08P01",
        Error::KeyTooLarge(_) => "54000",
        Error::NoNumbersLeft(_) => "2200H",
        Error::InvalidText { .. } => "22P02",
        Error::TooManyRows | Error::ChangedTwice => "21000",
        Error::NoUniqueIndex(_) => "42P10",
        Error::Io(_) => "58030",
        // As when the disk is full: nothing is wrong with the statement, and it works again
        // once the storage does.
        Error::FlushLimit { .. } => "53100",
        Error::BranchNotFound(_) => "42704",
        Error::BranchExists(_) => "42710",
        Error::DeleteMainBranch => "2BP01",
        Error::CommitUnknown => "08007",
        Error::Canceled(_) => "57014",
        // As when the server shuts down, so that clients connect again.
        Error::TakenOver => "57P01",
        Error::NotAllowed(_) => "42501",
        Error::PageNotFound(_)
        | Error::CorruptPage(_)
        | Error::CorruptRow(_)
        | Error::CorruptKey(_) => "XX001",
        _ => "XX000",
    }
}
