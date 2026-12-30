//! The admin pages, for a browser. They log in as a user of the server, and see what that user
//! may see: an admin everything, and others the databases that they have.
//!
//! A browser also runs pages of other sites, which can send requests here. So every request to
//! `/api` needs a header that another site cannot send without asking first, and this server
//! never says yes to that. Without users there is no login, and then the name in `Host` must be
//! an address or `localhost`: a site that points its own name at this computer gets nothing.

use std::{
    collections::HashMap,
    io::Write as _,
    net::{IpAddr, TcpListener},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant, SystemTime},
};

use axum::{
    Extension, Json, Router,
    extract::Path,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, delete, get, post, put},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hyper::server::conn::http1;
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use serde_json::{Value, json};

use super::{
    insights::{self, Order, Wanted},
    load::{self, History},
    mcp, pages,
    query::{self, Query},
    roles::level_of,
    samples,
    server::{PutRole, Refusal, Server},
};
use visaldb::sql::pg::Level;

use crate::{
    Failure,
    config::{Admin, Setting},
    password::Users,
};

/// The header that every request to `/api` needs.
pub const HEADER: &str = "x-visaldb";

const COOKIE: &str = "visaldb_session";

/// The most SQL in one request, such as a script that creates the tables.
const MAX_SQL: usize = 16 << 20;

/// How long a login lasts.
const LOGIN_LASTS: Duration = Duration::from_secs(12 * 3600);

/// Only files of this server run on its pages, and no other site can show them in a frame,
/// where a click could be made to do something else. Base UI sets styles on elements.
const CONTENT_POLICY: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; \
                              img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; \
                              form-action 'self'";

/// Listens for the admin pages. If the port of the default is taken, it says so and returns
/// `None`, and the server goes on without them.
pub fn listen(admin: &Admin) -> Result<Option<TcpListener>, Failure> {
    match TcpListener::bind(admin.listen) {
        Ok(listener) => Ok(Some(listener)),
        Err(error) if admin.is_default => {
            eprintln!(
                "admin pages: cannot listen on {}: {error}. The server goes on without them; \
                 \"admin\": {{ \"listen\": \"...\" }} in a config chooses another address",
                admin.listen
            );
            Ok(None)
        }
        Err(error) => {
            Err(format!("admin pages: cannot listen on {}: {error}", admin.listen).into())
        }
    }
}

/// Serves the admin pages on a thread of their own.
pub fn start(server: &'static Server, listener: TcpListener) -> Result<(), Failure> {
    let address = listener.local_addr()?;
    // On this computer nobody on the way can read it, and a certificate is rarely for
    // localhost.
    let tls = server.tls.as_ref().filter(|_| !address.ip().is_loopback());
    let scheme = if tls.is_some() { "https" } else { "http" };
    // After "listening on", which is the first line. Nobody may read it.
    let _ = writeln!(std::io::stdout(), "admin pages on {scheme}://{address}");
    listener.set_nonblocking(true)?;
    let web = Arc::new(Web {
        server,
        sessions: Mutex::default(),
        is_secure: tls.is_some(),
        load: Mutex::new(History::start(server.counts())),
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    thread::Builder::new()
        .name("admin pages".to_owned())
        .spawn(move || runtime.block_on(serve(listener, web)))?;
    Ok(())
}

async fn serve(listener: TcpListener, web: Arc<Web>) {
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(error) => return eprintln!("admin pages: {error}"),
    };
    let tls = web.is_secure.then_some(web.server.tls.as_ref()).flatten();
    let service = TowerToHyperService::new(router(web.clone()));
    tokio::spawn(measure(web.clone()));
    loop {
        let socket = match listener.accept().await {
            Ok((socket, _)) => socket,
            Err(error) => {
                // Such as too many open files. Others may still work later.
                eprintln!("admin pages: {error}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let service = service.clone();
        let acceptor = tls.map(|tls| tls.identity().web);
        tokio::spawn(async move {
            let http = http1::Builder::new();
            let served = match acceptor {
                Some(acceptor) => match acceptor.accept(socket).await {
                    Ok(socket) => http.serve_connection(TokioIo::new(socket), service).await,
                    Err(_) => return,
                },
                None => http.serve_connection(TokioIo::new(socket), service).await,
            };
            // A browser that went away is nothing to report.
            drop(served);
        });
    }
}

/// The most statements that the page of the insights gets at once.
const MOST_STATEMENTS: usize = 200;

/// Measures how busy the computer is, for as long as the server runs.
async fn measure(web: Arc<Web>) {
    loop {
        tokio::time::sleep(load::EVERY).await;
        match web.load().as_mut() {
            Some(history) => history.measure(web.server.counts()),
            None => return,
        }
    }
}

struct Web {
    server: &'static Server,
    /// By the token in the cookie.
    sessions: Mutex<HashMap<String, Login>>,
    /// Whether browsers come with TLS, so that the cookie is only sent that way.
    is_secure: bool,
    /// `None` where it cannot be measured.
    load: Mutex<Option<History>>,
}

struct Login {
    user: String,
    /// What checked the password. Another one, or none, ends the login.
    verifier: String,
    until: Instant,
}

/// Who made a request: a user, or anyone if the server has no users.
#[derive(Clone, Default)]
struct Who(Option<String>);

impl Who {
    /// Empty if there are no users.
    fn name(&self) -> &str {
        self.0.as_deref().unwrap_or_default()
    }

    fn of(request: &Request) -> Self {
        request.extensions().get().cloned().unwrap_or_default()
    }
}

fn router(web: Arc<Web>) -> Router {
    // What is about the whole server.
    let for_admins = Router::new()
        .route("/server", get(server))
        .route("/usage", get(usage))
        .route("/settings/{setting}", put(change_setting).delete(reset_setting))
        .route("/load", get(load_history))
        .route("/samples", get(|| async { Json(samples::describe()) }))
        .route("/databases", post(create_database))
        .route("/databases/{name}", delete(drop_database))
        .route("/roles", get(roles).post(create_role))
        .route("/roles/{name}", put(change_role).delete(drop_role))
        .route("/roles/{name}/token", post(new_token).delete(drop_token))
        .route("/agents", post(create_agent))
        .layer(middleware::from_fn_with_state(web.clone(), only_admins));
    // These look at who asks themselves.
    let api = Router::new()
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/me", get(me))
        .route("/me/password", post(change_password))
        .route("/connections", get(connections))
        .route("/connections/{pid}", delete(end_connection))
        .route("/connections/{pid}/cancel", post(cancel_statement))
        .route("/databases", get(databases))
        .route("/databases/{name}/query", post(run_query))
        .route("/insights", get(statements))
        .merge(for_admins)
        .fallback(|| async { failure(StatusCode::NOT_FOUND, "no such API") })
        .layer(middleware::from_fn_with_state(web.clone(), guard));
    Router::new()
        .nest("/api", api)
        // For agents, which send a token and no cookie. It looks at who asks itself.
        .route("/mcp", any(mcp))
        .fallback(get(pages::page))
        .layer(middleware::from_fn_with_state(web.clone(), check_host))
        .layer(middleware::from_fn(protect))
        .with_state(web)
}

/// Headers for every answer, so that a browser does the least that it could be tricked into.
async fn protect(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CONTENT_POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

fn failure(status: StatusCode, reason: &str) -> Response {
    (status, Json(json!({ "error": reason }))).into_response()
}

async fn check_host(State(web): State<Arc<Web>>, request: Request, next: Next) -> Response {
    let host = request.headers().get(header::HOST);
    let host = host.and_then(|host| host.to_str().ok()).unwrap_or_default();
    if !web.server.roles.has_users() && !is_local_name(host) {
        let reason = "without users, the admin pages are only at an address or localhost";
        return failure(StatusCode::FORBIDDEN, reason);
    }
    next.run(request).await
}

/// Whether `Host` names no site: an address, or localhost. Only a site's own name can be made
/// to point here.
fn is_local_name(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    let name = match host.rsplit_once(':') {
        // An IPv6 address has colons, and brackets when it has a port.
        Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
        _ => host,
    };
    let name = name.trim_start_matches('[').trim_end_matches(']');
    name.eq_ignore_ascii_case("localhost") || name.parse::<IpAddr>().is_ok()
}

async fn guard(State(web): State<Arc<Web>>, mut request: Request, next: Next) -> Response {
    if !request.headers().contains_key(HEADER) {
        let reason = "requests to /api need the header X-VisalDB";
        return failure(StatusCode::FORBIDDEN, reason);
    }
    let who = match web.server.roles.users() {
        None => Who(None),
        Some(_) if request.uri().path() == "/login" => Who(None),
        Some(users) => match web.user(request.headers(), &users) {
            Some(user) => Who(Some(user)),
            None => return failure(StatusCode::UNAUTHORIZED, "log in first"),
        },
    };
    request.extensions_mut().insert(who);
    next.run(request).await
}

async fn only_admins(State(web): State<Arc<Web>>, request: Request, next: Next) -> Response {
    if !web.server.roles.is_admin(Who::of(&request).name()) {
        return failure(StatusCode::FORBIDDEN, "this needs an admin");
    }
    next.run(request).await
}

impl Web {
    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Login>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn load(&self) -> MutexGuard<'_, Option<History>> {
        self.load.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Who the cookie is of, if it is of a login that still lasts, and the user still has the
    /// same password.
    fn user(&self, headers: &HeaderMap, users: &Users) -> Option<String> {
        let token = token(headers)?;
        let sessions = self.sessions();
        let login = sessions
            .get(token)
            .filter(|login| login.until > Instant::now())
            .filter(|login| users.verifier(&login.user).as_ref() == Some(&login.verifier))?;
        Some(login.user.clone())
    }

    /// Whether a connection is there for this user: their own, or any for an admin.
    fn may_stop(&self, who: &Who, pid: i32) -> bool {
        self.server.roles.is_admin(who.name())
            || self.server.clients.user_of(pid).as_deref() == Some(who.name())
    }

    fn cookie(&self, token: &str, lasts: Duration) -> HeaderValue {
        let secure = if self.is_secure { "; Secure" } else { "" };
        let seconds = lasts.as_secs();
        let cookie = format!(
            "{COOKIE}={token}; Path=/; Max-Age={seconds}; HttpOnly; SameSite=Strict{secure}"
        );
        HeaderValue::try_from(cookie).expect("a cookie of letters")
    }
}

fn token(headers: &HeaderMap) -> Option<&str> {
    let cookies = headers.get_all(header::COOKIE).into_iter();
    let pairs = cookies.filter_map(|cookies| cookies.to_str().ok());
    let mut pairs = pairs.flat_map(|cookies| cookies.split(';'));
    pairs.find_map(|pair| {
        let (name, value) = pair.trim().split_once('=')?;
        (name == COOKIE).then_some(value)
    })
}

async fn login(State(web): State<Arc<Web>>, body: Option<Json<Value>>) -> Response {
    let Some(users) = web.server.roles.users() else {
        let reason = "this server has no users: everyone who can connect may use it";
        return failure(StatusCode::BAD_REQUEST, reason);
    };
    let field = |key| {
        let body = body.as_ref()?;
        body.get(key)?.as_str().map(str::to_owned)
    };
    let (Some(user), Some(password)) = (field("user"), field("password")) else {
        let reason = "send JSON: { \"user\": \"...\", \"password\": \"...\" }";
        return failure(StatusCode::BAD_REQUEST, reason);
    };
    let verifier = users.verifier(&user).unwrap_or_default();
    // As long as a login of PostgreSQL, on purpose: not while other requests wait.
    let checked = {
        let user = user.clone();
        tokio::task::spawn_blocking(move || users.check(&user, &password)).await
    };
    if !matches!(checked, Ok(true)) {
        let cause = match verifier.is_empty() {
            true => format!("there is no user {user:?}"),
            false => format!("wrong password for user {user:?}"),
        };
        super::refused_login("the admin pages", &cause);
        return failure(
            StatusCode::UNAUTHORIZED,
            "the user or the password is wrong",
        );
    }
    let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let cookie = web.cookie(&token, LOGIN_LASTS);
    {
        let mut sessions = web.sessions();
        let now = Instant::now();
        sessions.retain(|_, login| login.until > now);
        let until = now + LOGIN_LASTS;
        sessions.insert(
            token,
            Login {
                user: user.clone(),
                verifier,
                until,
            },
        );
    }
    let mut response = Json(json!({ "user": user })).into_response();
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    response
}

async fn logout(State(web): State<Arc<Web>>, headers: HeaderMap) -> Response {
    if let Some(token) = token(&headers) {
        web.sessions().remove(token);
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    let cookie = web.cookie("", Duration::ZERO);
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    response
}

/// Who is logged in, whether that is an admin, and whether the server has users at all.
async fn me(State(web): State<Arc<Web>>, request: Request) -> Json<Value> {
    let who = Who::of(&request);
    let roles = &web.server.roles;
    Json(json!({
        "user": who.0,
        "admin": roles.is_admin(who.name()),
        "has_users": roles.has_users(),
        "in_config": roles.is_in_config(who.name()),
    }))
}

/// `{ "current": "...", "password": "..." }`: a user gives themselves another password. The
/// old one is asked for again, so that a browser left open is not enough to take the user over.
/// This login stays, and the others of the user end, as after every change of a password.
async fn change_password(
    State(web): State<Arc<Web>>,
    Extension(Who(who)): Extension<Who>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let (Some(user), Some(users)) = (who, web.server.roles.users()) else {
        let reason = "this server has no users, so there is no password to change";
        return failure(StatusCode::BAD_REQUEST, reason);
    };
    let field = |key| {
        let body = body.as_ref()?;
        body.get(key)?.as_str().map(str::to_owned)
    };
    let (Some(current), Some(password)) = (field("current"), field("password")) else {
        let reason = "send JSON: { \"current\": \"...\", \"password\": \"...\" }";
        return failure(StatusCode::BAD_REQUEST, reason);
    };
    let checked = {
        let user = user.clone();
        tokio::task::spawn_blocking(move || users.check(&user, &current)).await
    };
    if !matches!(checked, Ok(true)) {
        // Not 401, which says that there is no login.
        return failure(StatusCode::FORBIDDEN, "the current password is wrong");
    }
    let changed = {
        let (web, user) = (web.clone(), user.clone());
        tokio::task::spawn_blocking(move || web.server.set_password(&user, &password)).await
    };
    match changed {
        Ok(Ok(())) => {}
        Ok(Err(refusal)) => return refused(refusal),
        Err(_) => return failure(StatusCode::INTERNAL_SERVER_ERROR, "changing it failed"),
    }
    // The login of this browser goes on with what checks the new password.
    let verifier = web
        .server
        .roles
        .users()
        .and_then(|users| users.verifier(&user));
    if let (Some(token), Some(verifier)) = (token(&headers), verifier)
        && let Some(login) = web.sessions().get_mut(token)
    {
        login.verifier = verifier;
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn roles(State(web): State<Arc<Web>>) -> Json<Value> {
    Json(web.server.describe_roles())
}

/// `{ "name", "password", "admin", "all_databases", "databases": [{ "name", "level" }] }`
async fn create_role(State(web): State<Arc<Web>>, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let name = body.get("name").and_then(Value::as_str).unwrap_or_default();
    let name = name.to_owned();
    put_role(web, true, name, body, StatusCode::CREATED).await
}

/// The same without the name. All of it is replaced, and without a password that stays.
async fn change_role(
    State(web): State<Arc<Web>>,
    Path(name): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    put_role(web, false, name, body, StatusCode::NO_CONTENT).await
}

async fn put_role(
    web: Arc<Web>,
    is_new: bool,
    name: String,
    body: Value,
    done: StatusCode,
) -> Response {
    let Some(put) = read_role(is_new, name, &body) else {
        let reason = "send JSON: { \"password\": \"...\", \"admin\": false, \"all_databases\": \
                      null or \"reader\" or \"editor\", \"databases\": [{ \"name\": \"...\", \
                      \"level\": \"reader\" }] }";
        return failure(StatusCode::BAD_REQUEST, reason);
    };
    changed(done, move || web.server.put_role(put)).await
}

/// Everything has to be there, so that nothing is taken away by leaving it out.
fn read_role(is_new: bool, name: String, body: &Value) -> Option<PutRole> {
    let password = match body.get("password") {
        None | Some(Value::Null) => None,
        Some(password) => Some(password.as_str()?.to_owned()),
    };
    let everywhere = match body.get("all_databases")? {
        Value::Null => None,
        level => Some(level_of(level.as_str()?)?),
    };
    let databases = body.get("databases")?.as_array()?.iter().map(|grant| {
        let name = grant.get("name")?.as_str()?.to_owned();
        Some((name, level_of(grant.get("level")?.as_str()?)?))
    });
    Some(PutRole {
        is_new,
        name,
        password,
        is_admin: body.get("admin")?.as_bool()?,
        everywhere,
        databases: databases.collect::<Option<_>>()?,
    })
}

/// What agents ask, in the protocol that they speak. See [`mcp`].
async fn mcp(State(web): State<Arc<Web>>, request: Request) -> Response {
    mcp::answer(web.server, request).await
}

/// `{ "name", "database": "..." or null for all, "level": "reader", "editor" or "admin" }`:
/// makes a role that only gets in with a token, for a program such as an agent. The answer is
/// `{ "token" }`, which is not shown again.
async fn create_agent(State(web): State<Arc<Web>>, body: Option<Json<Value>>) -> Response {
    let text = |key| body.as_ref()?.get(key)?.as_str().map(str::to_owned);
    let level = text("level").and_then(|level| match level.as_str() {
        "admin" => Some(Level::Admin),
        level => level_of(level),
    });
    let (Some(name), Some(level)) = (text("name"), level) else {
        let reason = "send JSON: { \"name\": \"...\", \"database\": \"...\" or null,                       \"level\": \"reader\" or \"editor\" or \"admin\" }";
        return failure(StatusCode::BAD_REQUEST, reason);
    };
    let database = text("database");
    let server = web.server;
    with_token(StatusCode::CREATED, move || {
        let token = server.create_agent(&name, database.as_deref(), level)?;
        Ok(Some(token))
    })
    .await
}

/// Gives a role a token, in place of the one that it had. The answer is `{ "token" }`.
async fn new_token(State(web): State<Arc<Web>>, Path(name): Path<String>) -> Response {
    with_token(StatusCode::OK, move || web.server.set_token(&name, true)).await
}

async fn drop_token(State(web): State<Arc<Web>>, Path(name): Path<String>) -> Response {
    with_token(StatusCode::OK, move || web.server.set_token(&name, false)).await
}

/// Runs a change that may make a token, on another thread, as it writes files, or asks S3.
async fn with_token(
    done: StatusCode,
    change: impl FnOnce() -> Result<Option<String>, Refusal> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(change).await {
        Ok(Ok(Some(token))) => (done, Json(json!({ "token": token }))).into_response(),
        Ok(Ok(None)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(refusal)) => refused(refusal),
        Err(_) => failure(StatusCode::INTERNAL_SERVER_ERROR, "changing it failed"),
    }
}

async fn drop_role(State(web): State<Arc<Web>>, Path(name): Path<String>) -> Response {
    changed(StatusCode::NO_CONTENT, move || web.server.drop_role(&name)).await
}

/// Runs a change on another thread, as it writes files, or asks S3.
async fn changed(
    done: StatusCode,
    change: impl FnOnce() -> Result<(), Refusal> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(change).await {
        Ok(Ok(())) => done.into_response(),
        Ok(Err(refusal)) => refused(refusal),
        Err(_) => failure(StatusCode::INTERNAL_SERVER_ERROR, "changing it failed"),
    }
}

/// How the server keeps its databases, as its config says.
async fn server(State(web): State<Arc<Web>>) -> Json<Value> {
    Json(web.server.describe())
}

/// How full the caches and the disk are now.
async fn usage(State(web): State<Arc<Web>>) -> Json<Value> {
    Json(web.server.usage())
}

/// `{ "value": "1GB" }` for `memory_cache` or `disk_cache`, or `{ "value": "30s" }` for
/// `flush_interval`. The server has it at once, and keeps it in its settings file, which counts
/// over its config from then on.
async fn change_setting(
    State(web): State<Arc<Web>>,
    Path(setting): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let Some(setting) = Setting::of_name(&setting) else {
        return failure(StatusCode::NOT_FOUND, "no such setting");
    };
    let value = body
        .as_ref()
        .and_then(|Json(body)| body.get("value")?.as_str());
    let Some(value) = value.map(str::to_owned) else {
        return failure(StatusCode::BAD_REQUEST, "send JSON: { \"value\": \"1GB\" }");
    };
    changed(StatusCode::NO_CONTENT, move || {
        web.server.set(setting, Some(&value))
    })
    .await
}

/// Back to what the config says for the setting, at once. Nothing happens if it is so already.
async fn reset_setting(State(web): State<Arc<Web>>, Path(setting): Path<String>) -> Response {
    let Some(setting) = Setting::of_name(&setting) else {
        return failure(StatusCode::NOT_FOUND, "no such setting");
    };
    changed(StatusCode::NO_CONTENT, move || {
        web.server.set(setting, None)
    })
    .await
}

/// The CPU, the memory and what the statements did, now and in the last day. `null` where they
/// cannot be measured. With `?since=`, in milliseconds since 1970, only what the page does not
/// have yet.
async fn load_history(State(web): State<Arc<Web>>, uri: Uri) -> Json<Value> {
    let since = uri.query().and_then(|query| query.strip_prefix("since="));
    let since = since.and_then(|since| since.parse().ok()).unwrap_or(0);
    let load = web.load();
    Json(
        load.as_ref()
            .map_or(Value::Null, |history| history.describe(since)),
    )
}

/// The statements that took the most in the last hours, of the databases that the user may
/// use: `?hours=6&database=shop&order=calls&limit=50`. `hours` are the finished ones, besides
/// the one that runs. Without them, the last day, by the time of all runs together.
async fn statements(State(web): State<Arc<Web>>, request: Request) -> Response {
    let query = request.uri().query().unwrap_or_default();
    let value = |name: &str| {
        let mut pairs = query.split('&');
        pairs.find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
    };
    let Some(order) = value("order").map_or(Some(Order::default()), Order::of) else {
        let reason = format!("`order` is one of: {}", Order::NAMES.join(", "));
        return failure(StatusCode::BAD_REQUEST, &reason);
    };
    let wanted = Wanted {
        hours: value("hours")
            .and_then(|hours| hours.parse().ok())
            .unwrap_or(insights::HOURS),
        database: value("database").map(str::to_owned),
        order,
        limit: value("limit")
            .and_then(|limit| limit.parse().ok())
            .unwrap_or(MOST_STATEMENTS)
            .min(MOST_STATEMENTS),
        by_hour: true,
    };
    Json(web.server.insights(Who::of(&request).name(), &wanted)).into_response()
}

/// The PostgreSQL clients that are connected now. How long something takes is counted here, as
/// the clock of the browser can be another.
async fn connections(State(web): State<Arc<Web>>, request: Request) -> Json<Value> {
    let who = Who::of(&request);
    let is_admin = web.server.roles.is_admin(who.name());
    let now = SystemTime::now();
    let since = |time: SystemTime| now.duration_since(time).unwrap_or_default().as_secs_f64();
    let all = web.server.clients.list().into_iter();
    let all = all.filter(|(client, _)| is_admin || client.user == who.name());
    let all = all.map(|(client, is_ending)| {
        json!({
            "pid": client.pid,
            "database": client.database,
            "user": client.user,
            "application": client.application,
            "address": client.address.to_string(),
            "state": client.state.name(),
            "statement": client.statement,
            "connected_seconds": since(client.connected),
            "transaction_seconds": client.transaction.map(since),
            "state_seconds": since(client.changed),
            "ending": is_ending,
        })
    });
    Json(Value::Array(all.collect()))
}

/// Ends a connection. The statement that it runs is stopped, and its open transaction is
/// rolled back. This can take a moment after the answer.
async fn end_connection(
    State(web): State<Arc<Web>>,
    Path(pid): Path<i32>,
    request: Request,
) -> Response {
    if !web.may_stop(&Who::of(&request), pid) {
        return failure(StatusCode::NOT_FOUND, "this connection has ended already");
    }
    match web.server.clients.end(pid) {
        true => StatusCode::NO_CONTENT.into_response(),
        false => failure(StatusCode::NOT_FOUND, "this connection has ended already"),
    }
}

/// Stops the statement that a connection runs, and nothing else.
async fn cancel_statement(
    State(web): State<Arc<Web>>,
    Path(pid): Path<i32>,
    request: Request,
) -> Response {
    if !web.may_stop(&Who::of(&request), pid) {
        return failure(StatusCode::NOT_FOUND, "this connection has ended already");
    }
    match web.server.clients.cancel(pid) {
        Some(true) => StatusCode::NO_CONTENT.into_response(),
        Some(false) => failure(StatusCode::CONFLICT, "the statement has ended already"),
        None => failure(StatusCode::NOT_FOUND, "this connection has ended already"),
    }
}

async fn databases(State(web): State<Arc<Web>>, request: Request) -> Json<Value> {
    let who = Who::of(&request);
    let retention = web.server.retention().as_secs();
    Json(json!({
        "storage": web.server.storage(),
        // How far back CREATE BRANCH ... AT and RESTORE can go.
        "retention_seconds": retention,
        "databases": web.server.databases(who.name()),
    }))
}

/// The same as CREATE DATABASE. With `sample`, the ID of one, its data is in it.
async fn create_database(State(web): State<Arc<Web>>, body: Option<Json<Value>>) -> Response {
    let name = body.as_ref().and_then(|body| body.get("name")?.as_str());
    let Some(name) = name else {
        return failure(StatusCode::BAD_REQUEST, "send JSON: { \"name\": \"...\" }");
    };
    let name = name.to_owned();
    let server = web.server;
    if let Some(id) = body.as_ref().and_then(|body| body.get("sample")) {
        let Some(sample) = id.as_str().and_then(samples::find) else {
            return failure(StatusCode::BAD_REQUEST, "there is no such sample");
        };
        return match samples::create(server, name, sample).await {
            Ok(()) => StatusCode::CREATED.into_response(),
            Err(refusal) => refused(refusal),
        };
    }
    // It opens files, or asks S3, which may take a while.
    let created = tokio::task::spawn_blocking(move || server.create(&name)).await;
    match created {
        Ok(Ok(())) => StatusCode::CREATED.into_response(),
        Ok(Err(refusal)) => refused(refusal),
        Err(_) => failure(StatusCode::INTERNAL_SERVER_ERROR, "creating it failed"),
    }
}

/// The same as DROP DATABASE.
async fn drop_database(State(web): State<Arc<Web>>, Path(name): Path<String>) -> Response {
    let server = web.server;
    let dropped = tokio::task::spawn_blocking(move || server.drop(&name, "")).await;
    match dropped {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(refusal)) => refused(refusal),
        Err(_) => failure(StatusCode::INTERNAL_SERVER_ERROR, "dropping it failed"),
    }
}

/// The status for what PostgreSQL would answer with this code.
fn refused(Refusal(code, reason): Refusal) -> Response {
    let status = match code {
        "3D000" | "42704" => StatusCode::NOT_FOUND,
        "42501" => StatusCode::FORBIDDEN,
        "42P04" | "42710" | "55006" | "55000" => StatusCode::CONFLICT,
        "42602" | "0A000" | "28P01" | "22023" => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let body = json!({ "error": reason, "code": code });
    (status, Json(body)).into_response()
}

/// `{ "sql": "...", "branch": "...", "count": true }`, where the branch is `main` if it is
/// missing. `count` is for what someone wrote, and not the page.
async fn run_query(
    State(web): State<Arc<Web>>,
    Path(database): Path<String>,
    request: Request,
) -> Response {
    let Who(user) = Who::of(&request);
    let body = axum::body::to_bytes(request.into_body(), MAX_SQL).await;
    let body: Option<Value> = body
        .ok()
        .and_then(|body| serde_json::from_slice(&body).ok());
    let text = |key| Some(body.as_ref()?.get(key)?.as_str()?.to_owned());
    let Some(sql) = text("sql") else {
        let reason = "send JSON: { \"sql\": \"...\", \"branch\": \"main\" }";
        return failure(StatusCode::BAD_REQUEST, reason);
    };
    let count = body.as_ref().and_then(|body| body.get("count")?.as_bool());
    let query = Query {
        counts: count.unwrap_or(false),
        database,
        branch: text("branch"),
        sql,
        user: user.unwrap_or_default(),
        read_only: None,
    };
    match query::run(web.server, query).await {
        Ok(answer) => Json(answer).into_response(),
        Err(refused) => {
            let status = StatusCode::from_u16(refused.status);
            failure(
                status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                &refused.reason,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_and_localhost_are_local_names() {
        for host in [
            "localhost",
            "localhost:5480",
            "LOCALHOST:1",
            "127.0.0.1",
            "127.0.0.1:5480",
            "10.0.0.5:80",
            "[::1]:5480",
            "[::1]",
            "::1",
        ] {
            assert!(is_local_name(host), "{host}");
        }
        for host in [
            "",
            "example.com",
            "example.com:5480",
            "localhost.example.com",
            "127.0.0.1.nip.io:5480",
        ] {
            assert!(!is_local_name(host), "{host}");
        }
    }

    #[test]
    fn the_token_is_read_from_the_cookies() {
        let mut headers = HeaderMap::new();
        headers.append(header::COOKIE, "a=1; visaldb_session=abc".parse().unwrap());
        assert_eq!(token(&headers), Some("abc"));
        headers.clear();
        headers.append(header::COOKIE, "other_visaldb_session=abc".parse().unwrap());
        assert_eq!(token(&headers), None);
    }
}
