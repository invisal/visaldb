//! The admin pages, for a browser. They log in as a user of the config, and see what the
//! server has.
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
    Json, Router,
    extract::Path,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hyper::server::conn::http1;
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use serde_json::{Value, json};

use super::{
    load::{self, History},
    pages,
    query::{self, Query},
    samples,
    server::{Refusal, Server},
};
use crate::{Failure, config::Admin};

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
    until: Instant,
}

/// Who made a request: a user, or anyone if the server has no users.
#[derive(Clone)]
struct Who(Option<String>);

fn router(web: Arc<Web>) -> Router {
    let api = Router::new()
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/me", get(me))
        .route("/server", get(server))
        .route("/usage", get(usage))
        .route("/load", get(load_history))
        .route("/connections", get(connections))
        .route("/connections/{pid}", delete(end_connection))
        .route("/connections/{pid}/cancel", post(cancel_statement))
        .route("/samples", get(|| async { Json(samples::describe()) }))
        .route("/databases", get(databases).post(create_database))
        .route("/databases/{name}", delete(drop_database))
        .route("/databases/{name}/query", post(run_query))
        .fallback(|| async { failure(StatusCode::NOT_FOUND, "no such API") })
        .layer(middleware::from_fn_with_state(web.clone(), guard));
    Router::new()
        .nest("/api", api)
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
    if web.server.users.is_none() && !is_local_name(host) {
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
    let who = match web.server.users {
        None => Who(None),
        Some(_) if request.uri().path() == "/login" => Who(None),
        Some(_) => match web.user(request.headers()) {
            Some(user) => Who(Some(user)),
            None => return failure(StatusCode::UNAUTHORIZED, "log in first"),
        },
    };
    request.extensions_mut().insert(who);
    next.run(request).await
}

impl Web {
    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Login>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn load(&self) -> MutexGuard<'_, Option<History>> {
        self.load.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Who the cookie is of, if it is of a login that still lasts.
    fn user(&self, headers: &HeaderMap) -> Option<String> {
        let token = token(headers)?;
        let sessions = self.sessions();
        let login = sessions
            .get(token)
            .filter(|login| login.until > Instant::now())?;
        Some(login.user.clone())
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
    let Some(users) = web.server.users.clone() else {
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
    // As long as a login of PostgreSQL, on purpose: not while other requests wait.
    let checked = {
        let user = user.clone();
        tokio::task::spawn_blocking(move || users.check(&user, &password)).await
    };
    if !matches!(checked, Ok(true)) {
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

/// Who is logged in, and whether the server has users at all.
async fn me(State(web): State<Arc<Web>>, request: Request) -> Json<Value> {
    let Who(user) = request
        .extensions()
        .get::<Who>()
        .cloned()
        .unwrap_or(Who(None));
    Json(json!({ "user": user, "has_users": web.server.users.is_some() }))
}

/// How the server keeps its databases, as its config says.
async fn server(State(web): State<Arc<Web>>) -> Json<Value> {
    Json(web.server.describe())
}

/// How full the caches and the disk are now.
async fn usage(State(web): State<Arc<Web>>) -> Json<Value> {
    Json(web.server.usage())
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

/// The PostgreSQL clients that are connected now. How long something takes is counted here, as
/// the clock of the browser can be another.
async fn connections(State(web): State<Arc<Web>>) -> Json<Value> {
    let now = SystemTime::now();
    let since = |time: SystemTime| now.duration_since(time).unwrap_or_default().as_secs_f64();
    let all = web.server.clients.list().into_iter();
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
async fn end_connection(State(web): State<Arc<Web>>, Path(pid): Path<i32>) -> Response {
    match web.server.clients.end(pid) {
        true => StatusCode::NO_CONTENT.into_response(),
        false => failure(StatusCode::NOT_FOUND, "this connection has ended already"),
    }
}

/// Stops the statement that a connection runs, and nothing else.
async fn cancel_statement(State(web): State<Arc<Web>>, Path(pid): Path<i32>) -> Response {
    match web.server.clients.cancel(pid) {
        Some(true) => StatusCode::NO_CONTENT.into_response(),
        Some(false) => failure(StatusCode::CONFLICT, "the statement has ended already"),
        None => failure(StatusCode::NOT_FOUND, "this connection has ended already"),
    }
}

async fn databases(State(web): State<Arc<Web>>) -> Json<Value> {
    let retention = web.server.retention().as_secs();
    Json(json!({
        "storage": web.server.storage(),
        // How far back CREATE BRANCH ... AT and RESTORE can go.
        "retention_seconds": retention,
        "databases": web.server.databases(),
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
        "3D000" => StatusCode::NOT_FOUND,
        "42P04" | "55006" | "55000" => StatusCode::CONFLICT,
        "42602" | "0A000" => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let body = json!({ "error": reason, "code": code });
    (status, Json(body)).into_response()
}

/// `{ "sql": "...", "branch": "..." }`, where the branch is `main` if it is missing.
async fn run_query(
    State(web): State<Arc<Web>>,
    Path(database): Path<String>,
    request: Request,
) -> Response {
    let Who(user) = request
        .extensions()
        .get::<Who>()
        .cloned()
        .unwrap_or(Who(None));
    let body = axum::body::to_bytes(request.into_body(), MAX_SQL).await;
    let body: Option<Value> = body
        .ok()
        .and_then(|body| serde_json::from_slice(&body).ok());
    let text = |key| Some(body.as_ref()?.get(key)?.as_str()?.to_owned());
    let Some(sql) = text("sql") else {
        let reason = "send JSON: { \"sql\": \"...\", \"branch\": \"main\" }";
        return failure(StatusCode::BAD_REQUEST, reason);
    };
    let query = Query {
        database,
        branch: text("branch"),
        sql,
        user: user.unwrap_or_default(),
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
