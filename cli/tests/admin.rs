//! The admin pages: what a browser can do, and what pages of other sites cannot.

use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::Duration,
};

use rcgen::{CertificateParams, KeyPair};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned, crypto::aws_lc_rs};
use serde_json::Value as Json;

/// A directory that is deleted at the end.
struct Directory(PathBuf);

impl Directory {
    fn new(name: &str) -> Self {
        let name = format!("visaldb-admin-{}-{name}", std::process::id());
        let path = env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn config(&self, settings: &str) -> PathBuf {
        let path = self.0.join("config.json");
        let config = format!(r#"{{ "listen": "127.0.0.1:0", "files": "data", {settings} }}"#);
        fs::write(&path, config).unwrap();
        path
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A running server, which is killed at the end.
struct Server {
    process: Child,
    /// Where PostgreSQL clients connect.
    port: u16,
    /// Where the admin pages are, such as `http://127.0.0.1:5480`.
    admin: Option<String>,
    tls: Option<Arc<ClientConfig>>,
}

impl Server {
    /// `has_pages` says whether to wait for the line of the admin pages.
    fn start(config: &PathBuf, has_pages: bool) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
        let mut process = command.arg(config).stdout(Stdio::piped()).spawn().unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let mut lines = output.lines().map(Result::unwrap);
        let listening = lines.find(|line| line.starts_with("listening on"));
        let listening = listening.expect("the server did not start");
        let port = listening.rsplit(':').next().unwrap().parse().unwrap();
        let next = if has_pages { lines.next() } else { None };
        let admin = next
            .as_ref()
            .and_then(|line| Some(line.strip_prefix("admin pages on ")?.to_owned()));
        assert_eq!(admin.is_some(), has_pages, "{next:?}");
        Self {
            process,
            port,
            admin,
            tls: None,
        }
    }

    /// Sends a request, and returns the status, the headers in lowercase, and the body.
    fn request(&self, method: &str, path: &str, headers: &[&str], body: &str) -> Answer {
        let admin = self.admin.as_deref().expect("no admin pages");
        let (_, address) = admin.split_once("://").unwrap();
        let socket = TcpStream::connect(address).unwrap();
        let mut request = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
        if !headers.iter().any(|header| header.starts_with("Host:")) {
            request.push_str(&format!("Host: {address}\r\n"));
        }
        for header in headers {
            request.push_str(&format!("{header}\r\n"));
        }
        if !body.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
        }
        request.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        let mut response = Vec::new();
        match &self.tls {
            Some(config) => {
                let name = "localhost".try_into().unwrap();
                let connection = ClientConnection::new(config.clone(), name).unwrap();
                let mut stream = StreamOwned::new(connection, socket);
                stream.write_all(request.as_bytes()).unwrap();
                let _ = stream.read_to_end(&mut response);
            }
            None => {
                let mut socket = socket;
                socket.write_all(request.as_bytes()).unwrap();
                socket.read_to_end(&mut response).unwrap();
            }
        }
        Answer::read(&String::from_utf8(response).unwrap())
    }

    fn get(&self, path: &str, headers: &[&str]) -> Answer {
        self.request("GET", path, headers, "")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Answer {
    fn read(response: &str) -> Self {
        let (head, body) = response.split_once("\r\n\r\n").expect(response);
        let mut lines = head.lines();
        let status = lines
            .next()
            .unwrap()
            .split(' ')
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let headers = lines.filter_map(|line| line.split_once(':'));
        let headers = headers.map(|(name, value)| (name.to_lowercase(), value.trim().to_owned()));
        Self {
            status,
            headers: headers.collect(),
            body: body.to_owned(),
        }
    }

    fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(found, _)| found == name);
        found.map(|(_, value)| value.as_str())
    }

    /// The value of the cookie, as the browser sends it back.
    fn cookie(&self) -> String {
        let cookie = self.header("set-cookie").expect("no cookie");
        cookie.split(';').next().unwrap().to_owned()
    }
}

const API: &str = "X-VisalDB: 1";

const USERS: &str = r#""users": [{ "user": "app", "password": "secret" }]"#;

#[test]
fn without_users_the_pages_are_open_on_this_computer() {
    let directory = Directory::new("open");
    let server = Server::start(
        &directory.config(r#""admin": { "listen": "127.0.0.1:0" }"#),
        true,
    );
    let page = server.get("/", &[]);
    assert_eq!(page.status, 200);
    assert!(page.body.contains("<!DOCTYPE html>"));
    assert_eq!(
        page.header("content-type"),
        Some("text/html; charset=utf-8")
    );

    let me = server.get("/api/me", &[API]);
    assert_eq!(me.status, 200, "{}", me.body);
    assert_eq!(
        me.body,
        r#"{"admin":true,"has_users":false,"in_config":false,"user":null}"#
    );
    let databases = server.get("/api/databases", &[API]);
    let databases: serde_json::Value = serde_json::from_str(&databases.body).unwrap();
    assert_eq!(databases["storage"], "files");
    assert_eq!(databases["retention_seconds"], 3600);
    assert_eq!(databases["databases"][0]["name"], "postgres");
    assert_eq!(databases["databases"][0]["sessions"], 0);
    let login = r#"{"user": "app", "password": "secret"}"#;
    assert_eq!(
        server.request("POST", "/api/login", &[API], login).status,
        400
    );
    assert_eq!(server.get("/api/nothing", &[API]).status, 404);
}

#[test]
fn pages_of_other_sites_get_nothing() {
    let directory = Directory::new("sites");
    let server = Server::start(
        &directory.config(r#""admin": { "listen": "127.0.0.1:0" }"#),
        true,
    );
    // A form or a fetch of another site cannot send this header without asking first.
    let answer = server.get("/api/databases", &[]);
    assert_eq!(answer.status, 403);
    assert!(answer.body.contains("X-VisalDB"));
    // Its page can be served from here if its name points here. Without a login, only an
    // address or localhost are this server.
    for host in ["evil.example", "evil.example:5480", "127.0.0.1.nip.io"] {
        let header = format!("Host: {host}");
        let answer = server.get("/api/databases", &[&header, API]);
        assert_eq!(answer.status, 403, "{host}");
        assert_eq!(server.get("/", &[&header]).status, 403, "{host}");
    }
    for host in ["localhost:1", "[::1]:1", "127.0.0.1"] {
        let header = format!("Host: {host}");
        assert_eq!(
            server.get("/api/databases", &[&header, API]).status,
            200,
            "{host}"
        );
    }
    // Nothing allows other sites.
    let answer = server.request(
        "OPTIONS",
        "/api/databases",
        &["Origin: http://evil.example"],
        "",
    );
    assert!(answer.header("access-control-allow-origin").is_none());
}

#[test]
fn users_log_in_with_the_password_of_the_config() {
    let directory = Directory::new("login");
    let settings = format!(r#""admin": {{ "listen": "127.0.0.1:0" }}, {USERS}"#);
    let server = Server::start(&directory.config(&settings), true);
    let me = server.get("/api/me", &[API]);
    assert_eq!(me.status, 401);
    assert_eq!(server.get("/api/databases", &[API]).status, 401);

    for wrong in [
        r#"{"user": "app", "password": "other"}"#,
        r#"{"user": "nobody", "password": "secret"}"#,
    ] {
        let answer = server.request("POST", "/api/login", &[API], wrong);
        assert_eq!(answer.status, 401, "{wrong}");
        assert!(answer.header("set-cookie").is_none());
    }
    let answer = server.request("POST", "/api/login", &[API], r#"{"user": "app"}"#);
    assert_eq!(answer.status, 400);
    // The header counts for a login too.
    let login = r#"{"user": "app", "password": "secret"}"#;
    assert_eq!(server.request("POST", "/api/login", &[], login).status, 403);

    let answer = server.request("POST", "/api/login", &[API], login);
    assert_eq!(answer.status, 200, "{}", answer.body);
    let set = answer.header("set-cookie").unwrap();
    assert!(
        set.contains("HttpOnly") && set.contains("SameSite=Strict"),
        "{set}"
    );
    // Without TLS a browser would not send it back.
    assert!(!set.contains("Secure"), "{set}");
    let cookie = format!("Cookie: {}", answer.cookie());
    let me = server.get("/api/me", &[API, &cookie]);
    assert_eq!(
        me.body,
        r#"{"admin":true,"has_users":true,"in_config":true,"user":"app"}"#
    );
    let databases = server.get("/api/databases", &[API, &cookie]);
    assert_eq!(databases.status, 200);
    assert!(databases.body.contains("postgres"));
    // With a login, any name of the server will do: another site's has no cookie for it.
    let elsewhere = server.get("/api/databases", &[API, &cookie, "Host: db.example.com"]);
    assert_eq!(elsewhere.status, 200);
    assert_eq!(
        server
            .get("/api/me", &[API, "Cookie: visaldb_session=guess"])
            .status,
        401
    );

    let out = server.request("POST", "/api/logout", &[API, &cookie], "");
    assert_eq!(out.status, 204);
    assert!(out.header("set-cookie").unwrap().contains("Max-Age=0"));
    assert_eq!(server.get("/api/me", &[API, &cookie]).status, 401);
}

#[test]
fn other_computers_use_tls_with_the_certificate_of_the_server() {
    let directory = Directory::new("tls");
    let key = KeyPair::generate().unwrap();
    let names = vec!["localhost".to_owned()];
    let certificate = CertificateParams::new(names)
        .unwrap()
        .self_signed(&key)
        .unwrap();
    fs::write(directory.0.join("server.crt"), certificate.pem()).unwrap();
    fs::write(directory.0.join("server.key"), key.serialize_pem()).unwrap();
    let settings = format!(
        r#""admin": {{ "listen": "0.0.0.0:0" }}, {USERS},
           "tls": {{ "cert": "server.crt", "key": "server.key" }}"#
    );
    let mut server = Server::start(&directory.config(&settings), true);
    let admin = server.admin.clone().unwrap();
    assert!(admin.starts_with("https://0.0.0.0:"), "{admin}");
    server.admin = Some(admin.replace("0.0.0.0", "127.0.0.1"));
    let mut trusted = RootCertStore::empty();
    trusted.add(certificate.der().clone()).unwrap();
    let provider = aws_lc_rs::default_provider().into();
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(trusted)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    server.tls = Some(Arc::new(config));

    let login = r#"{"user": "app", "password": "secret"}"#;
    let answer = server.request("POST", "/api/login", &[API], login);
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(answer.header("set-cookie").unwrap().contains("Secure"));
    let cookie = format!("Cookie: {}", answer.cookie());
    assert_eq!(server.get("/api/databases", &[API, &cookie]).status, 200);
}

#[test]
fn paths_of_the_app_get_its_page_and_missing_files_get_nothing() {
    let directory = Directory::new("paths");
    let server = Server::start(
        &directory.config(r#""admin": { "listen": "127.0.0.1:0" }"#),
        true,
    );
    let page = server.get("/", &[]).body;
    // The app finds out in the browser which of its pages this is.
    for path in ["/login", "/databases/shop", "/databases/shop/tables/users"] {
        let answer = server.get(path, &[]);
        assert_eq!((answer.status, &answer.body), (200, &page), "{path}");
        assert_eq!(answer.header("cache-control"), Some("no-cache"), "{path}");
    }
    for path in ["/assets/missing.js", "/favicon.ico", "/databases/shop.csv"] {
        assert_eq!(server.get(path, &[]).status, 404, "{path}");
    }
    // Not the page in place of the API.
    assert_eq!(server.get("/api/nothing", &[API]).status, 404);
    assert!(
        server
            .get("/api/nothing", &[API])
            .body
            .contains("no such API")
    );
}

#[test]
fn browsers_are_told_to_allow_the_least() {
    let directory = Directory::new("headers");
    let server = Server::start(
        &directory.config(r#""admin": { "listen": "127.0.0.1:0" }"#),
        true,
    );
    for answer in [
        server.get("/", &[]),
        server.get("/api/me", &[API]),
        server.get("/api/me", &[]),
    ] {
        let policy = answer.header("content-security-policy").unwrap();
        assert!(policy.contains("default-src 'self'") && policy.contains("frame-ancestors 'none'"));
        assert_eq!(answer.header("x-frame-options"), Some("DENY"));
        assert_eq!(answer.header("x-content-type-options"), Some("nosniff"));
    }
}

#[test]
fn the_pages_can_be_turned_off() {
    let directory = Directory::new("off");
    let server = Server::start(&directory.config(r#""admin": false"#), false);
    assert!(server.admin.is_none());
}

/// A server without users, whose pages are at a port of their own.
fn open_server(directory: &Directory) -> Server {
    Server::start(
        &directory.config(r#""admin": { "listen": "127.0.0.1:0" }"#),
        true,
    )
}

impl Server {
    /// Runs SQL on a database, and returns the answer.
    fn sql(&self, database: &str, branch: Option<&str>, sql: &str) -> serde_json::Value {
        let body = serde_json::json!({ "sql": sql, "branch": branch }).to_string();
        let path = format!("/api/databases/{database}/query");
        let answer = self.request("POST", &path, &[API], &body);
        assert_eq!(answer.status, 200, "{sql}: {}", answer.body);
        serde_json::from_str(&answer.body).unwrap()
    }
}

#[test]
fn sql_runs_as_in_a_session_and_the_rows_come_back_as_json() {
    let directory = Directory::new("sql");
    let server = open_server(&directory);
    let answer = server.sql(
        "postgres",
        None,
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, big BIGINT, price DECIMAL(10, 2));
         INSERT INTO t VALUES (1, 'a', 9007199254740993, 1.50), (2, NULL, 2, 0.10);
         SELECT * FROM t ORDER BY id",
    );
    assert_eq!(answer["error"], serde_json::Value::Null);
    let results = answer["results"].as_array().unwrap();
    let commands: Vec<_> = results
        .iter()
        .map(|result| result["command"].as_str().unwrap())
        .collect();
    assert_eq!(commands, ["CREATE TABLE", "INSERT", "SELECT"]);
    assert_eq!(results[1]["changes"], 2);
    let select = &results[2];
    let names: Vec<_> = select["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| column["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["id", "name", "big", "price"]);
    // Too large for a number of JavaScript, and a decimal that must not be rounded.
    assert_eq!(
        select["rows"],
        serde_json::json!([[1, "a", "9007199254740993", "1.50"], [2, null, 2, "0.10"]])
    );
    assert_eq!(
        (select["row_count"].as_u64(), select["truncated"].as_bool()),
        (Some(2), Some(false))
    );

    // Who runs it, and where.
    let answer = server.sql("postgres", None, "SELECT current_database()");
    assert_eq!(
        answer["results"][0]["rows"],
        serde_json::json!([["postgres"]])
    );
}

#[test]
fn the_first_error_stops_and_an_open_transaction_is_rolled_back() {
    let directory = Directory::new("sql-errors");
    let server = open_server(&directory);
    let answer = server.sql(
        "postgres",
        None,
        "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1); INSERT INTO t VALUES (1); \
         INSERT INTO t VALUES (2)",
    );
    assert_eq!(answer["results"].as_array().unwrap().len(), 2);
    assert_eq!(answer["error"]["code"], "23505", "{answer}");
    assert_eq!(answer["error"]["statement"], 2);
    let answer = server.sql("postgres", None, "SELEC 1");
    assert_eq!(answer["error"]["code"], "42601", "{answer}");

    // The request is the session: what it leaves open is rolled back.
    let answer = server.sql("postgres", None, "BEGIN; INSERT INTO t VALUES (3)");
    assert_eq!(answer["rolled_back"], true);
    let answer = server.sql("postgres", None, "SELECT count(*) FROM t");
    assert_eq!(answer["results"][0]["rows"], serde_json::json!([[1]]));
    // Settings would be gone at once.
    let answer = server.sql("postgres", None, "SET search_path TO other");
    assert_eq!(answer["error"]["code"], "0A000");
}

#[test]
fn only_so_many_rows_are_sent() {
    let directory = Directory::new("sql-rows");
    let server = open_server(&directory);
    let values: Vec<_> = (0..1500).map(|id| format!("({id})")).collect();
    let sql = format!(
        "CREATE TABLE t (id INT); INSERT INTO t VALUES {}",
        values.join(", ")
    );
    server.sql("postgres", None, &sql);
    let select = &server.sql("postgres", None, "SELECT id FROM t")["results"][0];
    assert_eq!(select["rows"].as_array().unwrap().len(), 1000);
    assert_eq!(
        (select["row_count"].as_u64(), select["truncated"].as_bool()),
        (Some(1500), Some(true))
    );
}

#[test]
fn sql_can_use_a_branch() {
    let directory = Directory::new("sql-branch");
    let server = open_server(&directory);
    server.sql(
        "postgres",
        None,
        "CREATE TABLE t (id INT); CREATE BRANCH fix FROM main",
    );
    let answer = server.sql("postgres", Some("fix"), "INSERT INTO t VALUES (1)");
    assert_eq!(answer["error"], serde_json::Value::Null, "{answer}");
    let count = |branch| {
        server.sql("postgres", branch, "SELECT count(*) FROM t")["results"][0]["rows"][0][0].clone()
    };
    assert_eq!(
        (count(Some("fix")), count(None)),
        (serde_json::json!(1), serde_json::json!(0))
    );
    let branches = server.sql("postgres", None, "SHOW BRANCHES");
    assert!(branches.to_string().contains("\"fix\""), "{branches}");
}

/// The connections, once `is_ready` says so. What a client does shows a moment later here.
fn connections(server: &Server, is_ready: impl Fn(&[Json]) -> bool) -> Vec<Json> {
    for _ in 0..500 {
        let list = server.get("/api/connections", &[API]);
        assert_eq!(list.status, 200, "{}", list.body);
        let list: Vec<Json> = serde_json::from_str(&list.body).unwrap();
        if is_ready(&list) {
            return list;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("{}", server.get("/api/connections", &[API]).body);
}

fn connect(server: &Server, name: &str) -> postgres::Client {
    let port = server.port;
    let text =
        format!("host=127.0.0.1 port={port} user=app dbname=postgres application_name={name}");
    postgres::Client::connect(&text, postgres::NoTls).unwrap()
}

fn end(server: &Server, connection: &Json) -> Answer {
    let path = format!("/api/connections/{}", connection["pid"]);
    server.request("DELETE", &path, &[API], "")
}

fn cancel(server: &Server, connection: &Json) -> Answer {
    let path = format!("/api/connections/{}/cancel", connection["pid"]);
    server.request("POST", &path, &[API], "")
}

#[test]
fn connections_are_listed_and_ended() {
    let directory = Directory::new("connections");
    let server = open_server(&directory);
    assert!(connections(&server, |_| true).is_empty());
    let mut client = connect(&server, "first");
    let mut other = connect(&server, "second");
    client
        .batch_execute("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();
    client.batch_execute("BEGIN").unwrap();
    client.execute("INSERT INTO t VALUES ($1)", &[&2]).unwrap();
    let is_ready = |list: &[Json]| list.len() == 2 && list[0]["state"] == "idle in transaction";
    let list = connections(&server, is_ready);
    assert_eq!(list[0]["application"], "first");
    assert_eq!(list[0]["user"], "app");
    assert_eq!(list[0]["database"], "postgres");
    assert_eq!(list[0]["statement"], "INSERT INTO t VALUES ($1)");
    assert!(list[0]["transaction_seconds"].is_f64(), "{}", list[0]);
    assert_eq!(list[1]["state"], "idle");
    assert!(list[1]["transaction_seconds"].is_null(), "{}", list[1]);
    // The same as in SQL, also from the admin pages.
    let sql = "SELECT pid, application_name, state, client_addr FROM pg_stat_activity \
               WHERE pid <> pg_backend_pid() ORDER BY pid";
    let rows = server.sql("postgres", None, sql);
    let rows = &rows["results"][0]["rows"];
    assert_eq!(rows[0][0], list[0]["pid"], "{rows}");
    assert_eq!(rows[0][2], "idle in transaction");
    assert_eq!(
        (&rows[1][1], &rows[1][3]),
        (&"second".into(), &"127.0.0.1".into())
    );
    let own = "SELECT pid, state, query FROM pg_stat_activity WHERE pid = pg_backend_pid()";
    let own = other.query_one(own, &[]).unwrap();
    assert_eq!(list[1]["pid"], own.get::<_, i32>(0));
    assert_eq!(own.get::<_, &str>(1), "active");
    assert!(own.get::<_, &str>(2).starts_with("SELECT pid, state"));

    // The one with the open transaction, whose changes are gone.
    assert_eq!(cancel(&server, &list[0]).status, 409);
    assert_eq!(end(&server, &list[0]).status, 204);
    let left = connections(&server, |list| list.len() == 1);
    assert_eq!(left[0]["application"], "second");
    assert!(client.batch_execute("COMMIT").is_err());
    let count = other.query_one("SELECT count(*) FROM t", &[]).unwrap();
    assert_eq!(count.get::<_, i64>(0), 1);
    assert_eq!(end(&server, &list[0]).status, 404);
    assert_eq!(cancel(&server, &list[0]).status, 404);
}

/// One that waits for a lock of another client would otherwise never end.
#[test]
fn a_connection_that_waits_for_a_lock_can_be_ended() {
    let directory = Directory::new("connections-lock");
    let server = open_server(&directory);
    let mut first = connect(&server, "first");
    first.batch_execute("SELECT pg_advisory_lock(7)").unwrap();
    // Not with the client library, which only says "closed" when the reason and the end of the
    // connection arrive together.
    let mut second = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    let send = |socket: &mut TcpStream, kind: &[u8], content: &[u8]| {
        let length = (content.len() as u32 + 4).to_be_bytes();
        socket
            .write_all(&[kind, &length, content].concat())
            .unwrap();
    };
    let login = b"\x00\x03\x00\x00user\0app\0database\0postgres\0\0";
    send(&mut second, b"", login);
    connections(&server, |list| list.len() == 2);
    send(&mut second, b"Q", b"SELECT pg_advisory_lock(7)\0");
    let is_ready = |list: &[Json]| list.len() == 2 && list[1]["state"] == "active";
    let list = connections(&server, is_ready);
    assert_eq!(end(&server, &list[1]).status, 204);
    let mut answer = Vec::new();
    second.read_to_end(&mut answer).unwrap();
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.contains("FATAL\0C57P01\0"), "{answer:?}");
    connections(&server, |list| list.len() == 1);
    // It is not left behind with the lock.
    first.batch_execute("SELECT pg_advisory_unlock(7)").unwrap();
    let mut third = connect(&server, "third");
    let row = third
        .query_one("SELECT pg_try_advisory_lock(7)", &[])
        .unwrap();
    assert!(row.get::<_, bool>(0));
}

/// The first statement is cancelled, and the connection goes on. With the second one, it ends.
#[test]
fn a_statement_that_runs_is_stopped() {
    let directory = Directory::new("connections-busy");
    let server = open_server(&directory);
    let mut client = connect(&server, "busy");
    client
        .batch_execute(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, same INTEGER);
             INSERT INTO t SELECT i, 1 FROM generate_series(1, 50000) AS g(i)",
        )
        .unwrap();
    // It would take minutes, and all it needs is in memory, so it never waits.
    let slow = "SELECT count(*) FROM t x JOIN t y ON x.same = y.same";
    let busy = thread::spawn(move || {
        let canceled = client.query_one(slow, &[]).unwrap_err();
        let count = client.query_one("SELECT count(*) FROM t", &[]).unwrap();
        let ended = client.query_one(slow, &[]).unwrap_err();
        let is_closed = client.batch_execute("SELECT 1").is_err();
        (canceled, count.get::<_, i64>(0), ended, is_closed)
    });
    let is_busy = |list: &[Json]| list[0]["state"] == "active" && list[0]["statement"] == slow;
    let list = connections(&server, is_busy);
    assert_eq!(cancel(&server, &list[0]).status, 204);
    // The same statement again, which began later.
    let before = list[0]["state_seconds"].as_f64().unwrap();
    thread::sleep(Duration::from_secs_f64(before) + Duration::from_millis(300));
    let list = connections(&server, is_busy);
    assert_eq!(end(&server, &list[0]).status, 204);
    connections(&server, <[Json]>::is_empty);
    let (canceled, count, ended, is_closed) = busy.join().unwrap();
    let canceled = canceled.as_db_error().unwrap();
    assert_eq!(canceled.code().code(), "57014");
    assert_eq!(
        canceled.message(),
        "canceling statement due to user request"
    );
    assert_eq!(count, 50_000);
    // The reason can get lost in the client library, but not that it has ended.
    let code = ended.code().map(|code| code.code());
    assert!(matches!(code, None | Some("57P01")), "{ended}");
    assert!(is_closed);
}

#[test]
fn databases_are_created_and_dropped() {
    let directory = Directory::new("databases");
    let server = open_server(&directory);
    let create = |name: &str| {
        server.request(
            "POST",
            "/api/databases",
            &[API],
            &format!(r#"{{"name": "{name}"}}"#),
        )
    };
    assert_eq!(create("shop").status, 201);
    assert_eq!(create("shop").status, 409);
    assert_eq!(create("no/slash").status, 400);
    // Refused before anything is downloaded, so this needs no network.
    let sample = |name: &str, id: &str| {
        let body = format!(r#"{{"name": "{name}", "sample": "{id}"}}"#);
        server
            .request("POST", "/api/databases", &[API], &body)
            .status
    };
    assert_eq!(sample("music", "missing"), 400);
    assert_eq!(sample("shop", "chinook"), 409);
    assert_eq!(sample("no/slash", "chinook"), 400);
    let samples = server.get("/api/samples", &[API]);
    let samples: serde_json::Value = serde_json::from_str(&samples.body).unwrap();
    assert_eq!(samples[0]["id"], "chinook");
    // SQL does the same.
    let answer = server.sql("postgres", None, "CREATE DATABASE logs");
    assert_eq!(
        answer["results"][0]["command"], "CREATE DATABASE",
        "{answer}"
    );
    let list = server.get("/api/databases", &[API]);
    assert_eq!(list.status, 200);
    let list: serde_json::Value = serde_json::from_str(&list.body).unwrap();
    assert_eq!(list["storage"], "files");
    let names: Vec<_> = list["databases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|database| database["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["logs", "postgres", "shop"]);
    for database in list["databases"].as_array().unwrap() {
        assert_eq!(database["problem"], serde_json::Value::Null, "{database}");
        assert_eq!(database["taken_over"], false, "{database}");
        assert!(database["waiting_bytes"].is_u64(), "{database}");
        assert!(database["oldest_restore"].is_u64(), "{database}");
    }
    let usage = server.get("/api/usage", &[API]);
    let usage: serde_json::Value = serde_json::from_str(&usage.body).unwrap();
    assert!(usage["memory_cache"]["capacity"].as_u64() > Some(0));
    assert_eq!(usage["disk_cache"], serde_json::Value::Null);
    assert!(usage["disk"]["total"].as_u64() >= usage["disk"]["free"].as_u64());
    let load = server.get("/api/load?since=5", &[API]);
    assert_eq!(load.status, 200);
    let load: serde_json::Value = serde_json::from_str(&load.body).unwrap();
    if cfg!(target_os = "linux") {
        assert!(load["memory"]["own"].as_u64() > Some(0), "{load}");
        assert!(load["memory"]["total"].as_u64() > load["memory"]["own"].as_u64());
        assert!(load["minutes"].is_array(), "{load}");
    } else {
        assert_eq!(load, serde_json::Value::Null);
    }

    assert_eq!(
        server
            .request("DELETE", "/api/databases/shop", &[API], "")
            .status,
        204
    );
    assert_eq!(
        server
            .request("DELETE", "/api/databases/shop", &[API], "")
            .status,
        404
    );
    let path = "/api/databases/shop/query";
    let answer = server.request("POST", path, &[API], r#"{"sql": "SELECT 1"}"#);
    assert_eq!(answer.status, 404);
    // The database of the request is in use while it runs.
    let answer = server.sql("logs", None, "DROP DATABASE logs");
    assert_eq!(answer["error"]["code"], "55006", "{answer}");
}

#[test]
fn a_setting_changes_at_once_and_stays_without_writing_the_config() {
    let directory = Directory::new("resize");
    let settings = r#""admin": { "listen": "127.0.0.1:0" }, "memory_cache": "64MB""#;
    let config = directory.config(settings);
    let capacity = |server: &Server| {
        let usage = server.get("/api/usage", &[API]);
        let usage: Json = serde_json::from_str(&usage.body).unwrap();
        usage["memory_cache"]["capacity"].as_u64().unwrap()
    };
    let resize = |server: &Server, cache: &str, body: &str| {
        let path = format!("/api/settings/{cache}");
        let answer = server.request("PUT", &path, &[API], body);
        (answer.status, answer.body)
    };
    let describe = |server: &Server| -> Json {
        serde_json::from_str(&server.get("/api/server", &[API]).body).unwrap()
    };
    // The server may not write its config, as when Docker mounts the file to read only.
    let written = fs::read_to_string(&config).unwrap();
    let mut read_only = fs::metadata(&config).unwrap().permissions();
    read_only.set_readonly(true);
    fs::set_permissions(&config, read_only).unwrap();
    let server = Server::start(&config, true);
    // Its own file is beside the databases, and only there once something was changed.
    let file = directory.0.join("data").join(".settings.json");
    let described = describe(&server);
    assert_eq!(
        described["settings_file"].as_str().map(PathBuf::from),
        Some(fs::canonicalize(directory.0.join("data")).unwrap().join(".settings.json"))
    );
    assert_eq!(described["changed"], serde_json::json!({}));
    assert!(!file.exists());
    assert_eq!(capacity(&server), 64 << 20);
    server.sql(
        "postgres",
        None,
        "CREATE TABLE t (id int PRIMARY KEY); INSERT INTO t VALUES (1)",
    );

    // Smaller and larger, while the server goes on. The file of the server has it.
    for (size, bytes) in [("8MB", 8 << 20), ("1GB", 1 << 30)] {
        let body = format!(r#"{{"value": "{size}"}}"#);
        assert_eq!(resize(&server, "memory_cache", &body), (204, String::new()));
        assert_eq!(capacity(&server), bytes);
        let expected = format!("{{\n  \"memory_cache\": \"{size}\"\n}}\n");
        assert_eq!(fs::read_to_string(&file).unwrap(), expected);
        let rows = server.sql("postgres", None, "SELECT id FROM t");
        assert_eq!(
            rows["results"][0]["rows"],
            serde_json::json!([[1]]),
            "{rows}"
        );
    }

    // What cannot be changes nothing.
    for (cache, body, status, reason) in [
        (
            "memory_cache",
            r#"{"value": "lots"}"#,
            400,
            "must look like",
        ),
        ("memory_cache", r#"{"value": 5}"#, 400, "send JSON"),
        ("memory_cache", "", 400, "send JSON"),
        (
            "disk_cache",
            r#"{"value": "1GB"}"#,
            404,
            "there is no disk cache",
        ),
        (
            "flush_interval",
            r#"{"value": "0s"}"#,
            400,
            "must look like",
        ),
        (
            "flush_interval",
            r#"{"value": "1GB"}"#,
            400,
            "must look like",
        ),
        ("other", r#"{"value": "1GB"}"#, 404, "no such setting"),
    ] {
        let (found, answer) = resize(&server, cache, body);
        assert_eq!(found, status, "{cache} {body}: {answer}");
        assert!(answer.contains(reason), "{cache} {body}: {answer}");
    }
    assert_eq!(capacity(&server), 1 << 30);

    // The pages know what the config says, to go back to it.
    assert_eq!(
        describe(&server)["changed"],
        serde_json::json!({ "memory_cache": 64 << 20 })
    );

    // The flush interval. Commits go on, and a database that is created afterwards has it
    // too.
    let interval = |server: &Server| {
        describe(server)["storage"]["flush"]["interval_seconds"]
            .as_f64()
            .unwrap()
    };
    assert_eq!(interval(&server), 10.0);
    let body = r#"{"value": "1s"}"#;
    assert_eq!(
        resize(&server, "flush_interval", body),
        (204, String::new())
    );
    assert_eq!(interval(&server), 1.0);
    assert_eq!(
        describe(&server)["changed"],
        serde_json::json!({ "memory_cache": 64 << 20, "flush_interval": 10 })
    );
    server.sql("postgres", None, "INSERT INTO t VALUES (2)");
    let rows = server.sql("postgres", None, "SELECT count(*) FROM t");
    assert_eq!(
        rows["results"][0]["rows"],
        serde_json::json!([[2]]),
        "{rows}"
    );

    // The next start has both, and the config is as someone wrote it.
    drop(server);
    assert_eq!(fs::read_to_string(&config).unwrap(), written);
    let server = Server::start(&config, true);
    assert_eq!(capacity(&server), 1 << 30);
    assert_eq!(interval(&server), 1.0);
    let rows = server.sql("postgres", None, "SELECT count(*) FROM t");
    assert_eq!(
        rows["results"][0]["rows"],
        serde_json::json!([[2]]),
        "{rows}"
    );

    // Back to what the config says, at once and after a start. Twice is not a mistake.
    let reset = |server: &Server, setting: &str| {
        let path = format!("/api/settings/{setting}");
        let answer = server.request("DELETE", &path, &[API], "");
        (answer.status, answer.body)
    };
    for _ in 0..2 {
        assert_eq!(reset(&server, "memory_cache"), (204, String::new()));
        assert_eq!(capacity(&server), 64 << 20);
    }
    assert_eq!(
        describe(&server)["changed"],
        serde_json::json!({ "flush_interval": 10 })
    );
    assert_eq!(reset(&server, "flush_interval"), (204, String::new()));
    assert_eq!(interval(&server), 10.0);
    assert_eq!(fs::read_to_string(&file).unwrap(), "{}\n");
    assert_eq!(reset(&server, "disk_cache").0, 404);
    assert_eq!(reset(&server, "other").0, 404);
    drop(server);

    // A file that became wrong is said at the start, and not ignored.
    fs::write(&file, r#"{"memory_cache": "lots"}"#).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
    let output = command.arg(&config).output().unwrap();
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains(".settings.json: \"memory_cache\" must look like \"256MB\""),
        "{said}"
    );
}

#[test]
fn sql_needs_a_login_when_there_are_users() {
    let directory = Directory::new("sql-login");
    let settings = format!(r#""admin": {{ "listen": "127.0.0.1:0" }}, {USERS}"#);
    let server = Server::start(&directory.config(&settings), true);
    let path = "/api/databases/postgres/query";
    assert_eq!(
        server
            .request("POST", path, &[API], r#"{"sql": "SELECT 1"}"#)
            .status,
        401
    );
    let login = r#"{"user": "app", "password": "secret"}"#;
    let cookie = format!(
        "Cookie: {}",
        server.request("POST", "/api/login", &[API], login).cookie()
    );
    let answer = server.request(
        "POST",
        path,
        &[API, &cookie],
        r#"{"sql": "SELECT current_user"}"#,
    );
    assert!(answer.body.contains(r#"[["app"]]"#), "{}", answer.body);
}

#[test]
fn what_triggers_say_is_in_the_answer() {
    let directory = Directory::new("notices");
    let server = open_server(&directory);
    let answer = server.sql(
        "postgres",
        None,
        "CREATE TABLE t (id INT PRIMARY KEY);
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE NOTICE 'row %', NEW.id USING HINT = 'a hint'; RETURN NEW; END $$;
         CREATE TRIGGER f BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();
         INSERT INTO t VALUES (1), (1)",
    );
    let notice = serde_json::json!(
        { "severity": "NOTICE", "message": "row 1", "detail": null, "hint": "a hint" }
    );
    // Also those of a statement that failed.
    assert_eq!(answer["notices"], serde_json::json!([notice, notice]));
    assert_eq!(answer["error"]["code"], "23505");
}

#[test]
fn each_user_sees_what_they_may() {
    let directory = Directory::new("roles");
    let config = directory.config(&format!(
        r#""admin": {{ "listen": "127.0.0.1:0" }}, {USERS}"#
    ));
    let server = Server::start(&config, true);
    let log_in = |user: &str, password: &str| {
        let body = format!(r#"{{"user": "{user}", "password": "{password}"}}"#);
        let answer = server.request("POST", "/api/login", &["X-VisalDB: 1"], &body);
        let cookie = answer.headers.iter().find(|(name, _)| name == "set-cookie");
        cookie.map(|(_, cookie)| format!("Cookie: {}", cookie.split(';').next().unwrap()))
    };
    let admin = log_in("app", "secret").unwrap();
    let ask = |cookie: &str, method: &str, path: &str, body: &str| {
        server.request(method, path, &["X-VisalDB: 1", cookie], body)
    };
    for name in ["shop", "blog", "hidden"] {
        let body = format!(r#"{{"name": "{name}"}}"#);
        assert_eq!(ask(&admin, "POST", "/api/databases", &body).status, 201);
    }
    let role = |rest: &str| format!(r#"{{"name": "ana", "admin": false, {rest}}}"#);
    let grants = r#""all_databases": null, "databases":
        [{"name": "shop", "level": "reader"}, {"name": "blog", "level": "editor"}]"#;
    // Nothing that is missing is taken for "none".
    for body in ["", "{}", &role(r#""password": "x""#)] {
        assert_eq!(
            ask(&admin, "POST", "/api/roles", body).status,
            400,
            "{body}"
        );
    }
    let without_password = ask(&admin, "POST", "/api/roles", &role(grants));
    assert_eq!(without_password.status, 400, "{}", without_password.body);
    let unknown = role(
        r#""password": "x", "all_databases": null,
                          "databases": [{"name": "missing", "level": "reader"}]"#,
    );
    assert_eq!(ask(&admin, "POST", "/api/roles", &unknown).status, 404);
    let body = role(&format!(r#""password": "first", {grants}"#));
    let created = ask(&admin, "POST", "/api/roles", &body);
    assert_eq!(created.status, 201, "{}", created.body);
    assert_eq!(ask(&admin, "POST", "/api/roles", &body).status, 409);
    let list = ask(&admin, "GET", "/api/roles", "").body;
    let list: Json = serde_json::from_str(&list).unwrap();
    assert_eq!(list[0]["name"], "ana");
    assert_eq!(list[0]["databases"][0]["name"], "blog");
    assert_eq!(list[1]["in_config"], true);
    assert!(!list.to_string().contains("SCRAM"));

    let ana = log_in("ana", "first").unwrap();
    let me = ask(&ana, "GET", "/api/me", "").body;
    assert_eq!(
        me,
        r#"{"admin":false,"has_users":true,"in_config":false,"user":"ana"}"#
    );
    let databases = ask(&ana, "GET", "/api/databases", "").body;
    assert!(databases.contains("shop") && databases.contains("\"level\":\"editor\""));
    assert!(!databases.contains("hidden") && !databases.contains("postgres"));
    for (method, path) in [
        ("GET", "/api/server"),
        ("GET", "/api/usage"),
        ("PUT", "/api/settings/memory_cache"),
        ("DELETE", "/api/settings/memory_cache"),
        ("GET", "/api/load"),
        ("GET", "/api/samples"),
        ("GET", "/api/roles"),
        ("POST", "/api/roles"),
        ("PUT", "/api/roles/ana"),
        ("DELETE", "/api/roles/ana"),
        ("POST", "/api/databases"),
        ("DELETE", "/api/databases/shop"),
    ] {
        assert_eq!(ask(&ana, method, path, "").status, 403, "{method} {path}");
    }
    let query = |database: &str, sql: &str| {
        let body = serde_json::json!({ "sql": sql }).to_string();
        let answer = ask(
            &ana,
            "POST",
            &format!("/api/databases/{database}/query"),
            &body,
        );
        let body: Json = serde_json::from_str(&answer.body).unwrap();
        (
            answer.status,
            body["error"]["code"].as_str().map(str::to_owned),
        )
    };
    let denied = Some("42501".to_owned());
    let create = "CREATE TABLE t (id INT PRIMARY KEY)";
    assert_eq!(query("blog", create), (200, None));
    assert_eq!(query("shop", create), (200, denied.clone()));
    assert_eq!(query("shop", "SELECT 1"), (200, None));
    assert_eq!(query("hidden", "SELECT 1").0, 403);
    // The same as for one that exists.
    assert_eq!(query("missing", "SELECT 1").0, 403);
    // Of the statements that ran, each sees those of the databases that they may use.
    for database in ["shop", "hidden"] {
        let body = format!(r#"{{"sql": "SELECT '{database}'", "count": true}}"#);
        let path = format!("/api/databases/{database}/query");
        assert_eq!(ask(&admin, "POST", &path, &body).status, 200);
    }
    let insights = |cookie: &str, query: &str| {
        let answer = ask(cookie, "GET", &format!("/api/insights{query}"), "");
        assert_eq!(answer.status, 200, "{}", answer.body);
        let answer: Json = serde_json::from_str(&answer.body).unwrap();
        let statements = answer["statements"].as_array().unwrap().iter();
        let databases = statements.map(|each| each["database"].as_str().unwrap().to_owned());
        let mut databases: Vec<_> = databases.collect();
        databases.sort();
        (databases, answer["total"]["calls"].clone())
    };
    assert_eq!(
        insights(&admin, ""),
        (vec!["hidden".into(), "shop".into()], 2.into())
    );
    assert_eq!(insights(&ana, ""), (vec!["shop".to_owned()], 1.into()));
    assert_eq!(insights(&ana, "?database=hidden"), (vec![], 0.into()));
    for sql in [
        "CREATE DATABASE x",
        "DROP DATABASE shop",
        "CREATE ROLE x LOGIN PASSWORD 'x'",
        "GRANT admin TO ana",
        "ALTER ROLE ana SUPERUSER",
    ] {
        assert_eq!(query("blog", sql), (200, denied.clone()), "{sql}");
    }

    // Without a password it stays, and everything else is what was sent.
    let everywhere = role(r#""all_databases": "reader", "databases": []"#);
    let changed = ask(&admin, "PUT", "/api/roles/ana", &everywhere);
    assert_eq!(changed.status, 204, "{}", changed.body);
    assert_eq!(query("hidden", "SELECT 1"), (200, None));
    assert_eq!(query("blog", "DROP TABLE t"), (200, denied));
    // Another password ends the logins, also when it is their own change.
    assert_eq!(
        query("blog", "ALTER ROLE ana PASSWORD 'second'"),
        (200, None)
    );
    assert_eq!(ask(&ana, "GET", "/api/me", "").status, 401);
    assert!(log_in("ana", "first").is_none());
    let ana = log_in("ana", "second").unwrap();
    assert_eq!(ask(&admin, "DELETE", "/api/roles/ana", "").status, 204);
    assert_eq!(ask(&ana, "GET", "/api/me", "").status, 401);
    assert_eq!(ask(&admin, "DELETE", "/api/roles/app", "").status, 409);
}

#[test]
fn users_change_their_own_password() {
    let directory = Directory::new("own-password");
    let config = directory.config(&format!(
        r#""admin": {{ "listen": "127.0.0.1:0" }}, {USERS}"#
    ));
    let server = Server::start(&config, true);
    let log_in = |user: &str, password: &str| {
        let body = format!(r#"{{"user": "{user}", "password": "{password}"}}"#);
        let answer = server.request("POST", "/api/login", &[API], &body);
        (answer.status == 200).then(|| format!("Cookie: {}", answer.cookie()))
    };
    let ask = |cookie: &str, method: &str, path: &str, body: &str| {
        server.request(method, path, &[API, cookie], body)
    };
    let change = |cookie: &str, current: &str, password: &str| {
        let body = format!(r#"{{"current": "{current}", "password": "{password}"}}"#);
        ask(cookie, "POST", "/api/me/password", &body)
    };
    let admin = log_in("app", "secret").unwrap();
    let role = r#"{"name": "ana", "password": "first", "admin": false,
                   "all_databases": "reader", "databases": []}"#;
    assert_eq!(ask(&admin, "POST", "/api/roles", role).status, 201);
    let here = log_in("ana", "first").unwrap();
    let elsewhere = log_in("ana", "first").unwrap();

    // Not without a login, and not without the password of now.
    assert_eq!(change("Cookie: none=1", "first", "second").status, 401);
    assert_eq!(ask(&here, "POST", "/api/me/password", "{}").status, 400);
    assert_eq!(change(&here, "wrong", "second").status, 403);
    assert_eq!(change(&here, "first", "").status, 400);
    assert_eq!(ask(&here, "GET", "/api/me", "").status, 200);
    assert!(log_in("ana", "second").is_none());

    let changed = change(&here, "first", "second");
    assert_eq!(changed.status, 204, "{}", changed.body);
    // The browser that changed it stays logged in. The others have to log in again.
    assert_eq!(ask(&here, "GET", "/api/me", "").status, 200);
    assert_eq!(ask(&elsewhere, "GET", "/api/me", "").status, 401);
    assert!(log_in("ana", "first").is_none());
    assert!(log_in("ana", "second").is_some());
    // Nothing else of the user changed.
    let list: Json = serde_json::from_str(&ask(&admin, "GET", "/api/roles", "").body).unwrap();
    assert_eq!(list[0]["name"], "ana");
    assert_eq!(list[0]["all_databases"], "reader");

    // Only the config changes the users that are in it, and the pages know.
    let me = ask(&admin, "GET", "/api/me", "").body;
    assert_eq!(
        me,
        r#"{"admin":true,"has_users":true,"in_config":true,"user":"app"}"#
    );
    assert_eq!(change(&admin, "secret", "other").status, 409);
    assert!(log_in("app", "secret").is_some());
}

#[test]
fn only_sql_that_someone_wrote_counts_as_load() {
    let directory = Directory::new("counts");
    let config = directory.config(r#""admin": { "listen": "127.0.0.1:0" }"#);
    let server = Server::start(&config, true);
    let run = |sql: &str, count: &str| {
        let body = format!(r#"{{"sql": "{sql}"{count}}}"#);
        let path = "/api/databases/postgres/query";
        let answer = server.request("POST", path, &[API], &body);
        assert!(answer.body.contains(r#""error":null"#), "{}", answer.body);
    };
    // As the pages do for themselves.
    run(
        "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2)",
        "",
    );
    run("SELECT * FROM t", r#", "count": false"#);
    let written = "BEGIN; INSERT INTO t VALUES (3), (4), (5); COMMIT; SELECT * FROM t";
    run(written, r#", "count": true"#);
    // It is measured every 5 seconds.
    for _ in 0..150 {
        let load: Json = serde_json::from_str(&server.get("/api/load", &[API]).body).unwrap();
        let Some(minutes) = load["minutes"].as_array() else {
            if cfg!(target_os = "linux") {
                panic!("{load}");
            }
            return;
        };
        let sum = |field: usize| {
            minutes
                .iter()
                .map(|each| each[field].as_u64().unwrap())
                .sum()
        };
        let (queries, read, written): (u64, u64, u64) = (sum(7), sum(8), sum(9));
        // The first may be measured before the second has run.
        if queries > 1 {
            assert_eq!((queries, written), (2, 3), "{load}");
            assert!(read >= 5, "{load}");
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("nothing was counted");
}

#[test]
fn the_statements_of_the_last_day_are_counted_by_their_shape() {
    let directory = Directory::new("insights");
    let server = open_server(&directory);
    let insights = |query: &str| {
        let answer = server.get(&format!("/api/insights{query}"), &[API]);
        assert_eq!(answer.status, 200, "{}", answer.body);
        serde_json::from_str::<Json>(&answer.body).unwrap()
    };
    assert_eq!(insights("")["statements"], serde_json::json!([]));

    let mut client = connect(&server, "shop");
    client
        .batch_execute(
            "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);
             INSERT INTO t VALUES (1, 'secret one'), (2, 'secret two'), (3, 'secret three');
             SELECT name FROM t WHERE id = 1;
             /* request 81c3 */ SELECT name FROM t
                WHERE id = 2 -- of user 12",
        )
        .unwrap();
    // Prepared, and run with other values each time.
    let by_id = client.prepare("SELECT name FROM t WHERE id = $1").unwrap();
    for id in [3, 4] {
        client.query(&by_id, &[&id]).unwrap();
    }
    assert!(
        client
            .batch_execute("SELECT nothing FROM t WHERE id = 5")
            .is_err()
    );
    let mut copy = client.copy_in("COPY t FROM STDIN").unwrap();
    copy.write_all(b"8\teight\n9\tnine\n").unwrap();
    assert_eq!(copy.finish().unwrap(), 2);
    // What the pages ask for themselves is not counted, and what someone wrote there is.
    server.sql("postgres", None, "SELECT count(*) FROM t");
    let body = r#"{"sql": "SELECT * FROM t; SELECT * FROM t;", "count": true}"#;
    let written = server.request("POST", "/api/databases/postgres/query", &[API], body);
    assert_eq!(written.status, 200, "{}", written.body);

    let day = insights("");
    let found = |statement: &str| {
        let statements = day["statements"].as_array().unwrap();
        let found = statements
            .iter()
            .find(|each| each["statement"] == statement);
        found
            .unwrap_or_else(|| panic!("{statement}: {day}"))
            .clone()
    };
    let numbers = |statement: &str, names: &[&str]| -> Vec<u64> {
        let found = found(statement);
        let numbers = names.iter().map(|name| found[name].as_u64().unwrap());
        numbers.collect()
    };
    let all = [
        "calls",
        "rows_read",
        "rows_written",
        "rows_returned",
        "failures",
    ];
    assert_eq!(
        numbers("SELECT name FROM t WHERE id = ?", &all),
        [4, 3, 0, 3, 0]
    );
    assert_eq!(numbers("INSERT INTO t VALUES (?)", &all), [1, 0, 3, 0, 0]);
    assert_eq!(
        numbers("SELECT nothing FROM t WHERE id = ?", &all),
        [1, 0, 0, 0, 1]
    );
    assert_eq!(numbers("COPY t FROM STDIN", &all), [1, 0, 2, 0, 0]);
    assert_eq!(numbers("SELECT * FROM t", &all), [2, 10, 0, 10, 0]);
    let by_id = found("SELECT name FROM t WHERE id = ?");
    assert_eq!(by_id["database"], "postgres");
    let seconds = |name: &str| by_id[name].as_f64().unwrap();
    assert!(seconds("seconds") > 0.0 && seconds("longest_seconds") <= seconds("seconds"));
    // 24 finished hours and the one that runs, in which all of it was.
    assert_eq!(day["hours"].as_array().unwrap().len(), 25);
    assert_eq!(by_id["by_hour"].as_array().unwrap().len(), 25);
    assert_eq!(by_id["by_hour"][24][0], 4);
    assert_eq!(by_id["by_hour"][23][0], 0);
    assert_eq!(
        (&day["count"], &day["total"]["calls"]),
        (&6.into(), &10.into())
    );
    // Nothing that was stored or looked for, and nothing that a client says in a comment.
    let text = day.to_string();
    for hidden in ["secret", "request", "user 12", "count(*)"] {
        assert!(!text.contains(hidden), "{hidden}: {text}");
    }

    let most_called = insights("?order=calls&limit=1&hours=0");
    assert_eq!(most_called["statements"].as_array().unwrap().len(), 1);
    assert_eq!(
        most_called["statements"][0]["statement"],
        by_id["statement"]
    );
    assert_eq!(
        (&most_called["count"], &most_called["total"]["calls"]),
        (&6.into(), &10.into())
    );
    assert_eq!(most_called["hours"].as_array().unwrap().len(), 1);
    assert_eq!(insights("?database=other")["count"], 0);
    let wrong = server.get("/api/insights?order=name", &[API]);
    assert_eq!(wrong.status, 400, "{}", wrong.body);
    assert!(wrong.body.contains("rows_read"), "{}", wrong.body);

    // An agent gets the same, without the hours of each.
    let arguments = r#"{"order": "rows_written", "limit": 2, "database": "postgres"}"#;
    let (told, failed) = tool(&server, "", "insights", arguments);
    assert!(!failed, "{told}");
    let told: Json = serde_json::from_str(&told).unwrap();
    let statements = told["statements"].as_array().unwrap();
    let written: Vec<_> = statements.iter().map(|each| &each["statement"]).collect();
    assert_eq!(written, ["INSERT INTO t VALUES (?)", "COPY t FROM STDIN"]);
    assert!(statements[0].get("by_hour").is_none());
    let (refused, failed) = tool(&server, "", "insights", r#"{"order": "name"}"#);
    assert!(failed && refused.contains("rows_read"), "{refused}");
}

/// Sends one message of MCP, and returns the status and the answer, which is null without one.
fn mcp(server: &Server, token: &str, headers: &[&str], message: &str) -> (u16, Json) {
    let login = format!("Authorization: Bearer {token}");
    let mut all = vec![
        login.as_str(),
        "Accept: application/json, text/event-stream",
    ];
    all.extend(headers);
    let answer = server.request("POST", "/mcp", &all, message);
    let body = serde_json::from_str(&answer.body).unwrap_or(Json::Null);
    (answer.status, body)
}

/// Calls a tool, and returns what it said, and whether that is an error.
fn tool(server: &Server, token: &str, name: &str, arguments: &str) -> (String, bool) {
    let message = format!(
        r#"{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"{name}","arguments":{arguments}}}}}"#
    );
    let (status, answer) = mcp(server, token, &[], &message);
    assert_eq!(status, 200, "{answer}");
    let result = &answer["result"];
    let text = result["content"][0]["text"].as_str();
    let text = text.unwrap_or_else(|| panic!("{name}: {answer}"));
    (text.to_owned(), result["isError"] == true)
}

/// Makes a role for an agent, and returns its token.
fn agent(server: &Server, cookie: &str, name: &str, level: &str) -> String {
    let body = format!(r#"{{"name": "{name}", "database": "postgres", "level": "{level}"}}"#);
    let made = server.request("POST", "/api/agents", &[API, cookie], &body);
    assert_eq!(made.status, 201, "{}", made.body);
    let made: Json = serde_json::from_str(&made.body).unwrap();
    made["token"].as_str().unwrap().to_owned()
}

#[test]
fn an_agent_uses_the_server_with_the_token_of_its_role() {
    let directory = Directory::new("mcp");
    let settings = format!(r#"{USERS}, "admin": {{ "listen": "127.0.0.1:0" }}"#);
    let server = Server::start(&directory.config(&settings), true);
    let login = r#"{"user": "app", "password": "secret"}"#;
    let cookie = server.request("POST", "/api/login", &[API], login).cookie();
    let cookie = format!("Cookie: {cookie}");
    let reader = agent(&server, &cookie, "claude", "reader");
    let editor = agent(&server, &cookie, "builder", "editor");
    assert!(reader.starts_with("vdb_") && reader != editor);

    // Nothing without the token of a role, and nothing for a page of another site.
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    assert_eq!(
        mcp(&server, &reader, &[], ping),
        (
            200,
            serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": {} })
        )
    );
    for wrong in ["", "vdb_nothing", "secret", &reader[..reader.len() - 1]] {
        assert_eq!(mcp(&server, wrong, &[], ping).0, 401, "{wrong}");
    }
    let without = server.request("POST", "/mcp", &[], ping);
    assert_eq!(without.status, 401);
    assert!(
        without
            .header("www-authenticate")
            .unwrap()
            .starts_with("Bearer")
    );
    assert_eq!(
        mcp(&server, &reader, &["Origin: https://other.example"], ping).0,
        403
    );
    // The login of a browser is not one for an agent, and the other way round.
    assert_eq!(server.request("POST", "/mcp", &[&cookie], ping).status, 401);
    let as_agent = format!("Authorization: Bearer {reader}");
    assert_eq!(server.get("/api/me", &[API, &as_agent]).status, 401);
    assert_eq!(server.get("/mcp", &[&as_agent]).status, 405);

    // A client that starts with `initialize` gets the version that it asked for, if it is known.
    for (asked, answered) in [("2025-06-18", "2025-06-18"), ("2001-01-01", "2025-11-25")] {
        let start = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{asked}","capabilities":{{}},"clientInfo":{{"name":"test","version":"1"}}}}}}"#
        );
        let (status, answer) = mcp(&server, &reader, &[], &start);
        assert_eq!(status, 200);
        let result = &answer["result"];
        assert_eq!(result["protocolVersion"], answered);
        assert_eq!(result["serverInfo"]["name"], "visaldb");
        assert!(result["capabilities"]["tools"].is_object());
        assert!(result["instructions"].as_str().unwrap().contains("branch"));
    }
    let ready = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    assert_eq!(mcp(&server, &reader, &[], ready), (202, Json::Null));
    let (_, listed) = mcp(
        &server,
        &reader,
        &[],
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    );
    let tools = listed["result"]["tools"].as_array().unwrap();
    let names: Vec<_> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "query",
            "execute",
            "schema",
            "branch",
            "restore",
            "reference",
            "insights",
            "status"
        ]
    );
    assert!(listed["result"].get("resultType").is_none());
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert!(
            tool["description"]
                .as_str()
                .is_some_and(|text| text.len() > 40)
        );
    }
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    assert_eq!(tools[1]["annotations"]["readOnlyHint"], false);
    for (message, code) in [
        (r#"{"jsonrpc":"2.0","id":3,"method":"nothing"}"#, -32601),
        (
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"nothing"}}"#,
            -32602,
        ),
    ] {
        let (status, answer) = mcp(&server, &reader, &[], message);
        assert_eq!(
            (status, &answer["error"]["code"]),
            (200, &serde_json::json!(code))
        );
    }
    assert_eq!(mcp(&server, &reader, &[], "not JSON").0, 400);
    assert_eq!(mcp(&server, &reader, &[], "[]").0, 400);

    // The editor builds, and the reader only reads, with any tool.
    let on = |sql: &str| format!(r#"{{"database": "postgres", "sql": "{sql}"}}"#);
    let create = "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b')";
    let (made, failed) = tool(&server, &editor, "execute", &on(create));
    assert!(!failed && made.contains(r#""changes":2"#), "{made}");
    let (rows, failed) = tool(
        &server,
        &reader,
        "query",
        &on("SELECT * FROM t ORDER BY id"),
    );
    assert!(
        !failed && rows.contains(r#""rows":[[1,"a"],[2,"b"]]"#),
        "{rows}"
    );
    for (token, name, sql, reason) in [
        (&reader, "execute", "DELETE FROM t", "needs editor"),
        (&reader, "query", "DELETE FROM t", "needs editor"),
        // What promises to read does so for everyone, and says where to go.
        (
            &editor,
            "query",
            "DELETE FROM t",
            "run it with the tool `execute`",
        ),
        (
            &editor,
            "query",
            "CREATE DATABASE other",
            "run it with the tool `execute`",
        ),
        (
            &editor,
            "execute",
            "CREATE DATABASE other",
            "needs an admin",
        ),
        (&editor, "execute", "SELEC 1", "invalid SQL"),
    ] {
        let (answer, failed) = tool(&server, token, name, &on(sql));
        assert!(failed && answer.contains(reason), "{name} {sql}: {answer}");
    }
    for (name, arguments) in [
        ("query", r#"{"sql": "SELECT 1"}"#),
        ("schema", "{}"),
        ("branch", r#"{"name": "b"}"#),
    ] {
        let (missing, failed) = tool(&server, &editor, name, arguments);
        assert!(
            failed && missing.contains("`database` is missing"),
            "{name}: {missing}"
        );
    }
    // What is in a database needs one, also for who may do it.
    let (lost, failed) = tool(&server, &editor, "execute", r#"{"sql": "DELETE FROM t"}"#);
    assert!(failed && lost.contains("say which database"), "{lost}");
    let (missing, failed) = tool(&server, &reader, "query", r#"{"database": "postgres"}"#);
    assert!(failed && missing.contains("`sql` is missing"), "{missing}");
    let (other, failed) = tool(
        &server,
        &reader,
        "query",
        r#"{"database": "nope", "sql": "SELECT 1"}"#,
    );
    assert!(failed && other.contains("GRANT reader"), "{other}");
    // An agent pays for every row.
    let many = "SELECT i FROM generate_series(1, 500) AS s (i)";
    let (rows, _) = tool(&server, &reader, "query", &on(many));
    let rows: Json = serde_json::from_str(&rows).unwrap();
    let result = &rows["results"][0];
    assert_eq!(result["rows"].as_array().unwrap().len(), 200);
    assert_eq!(
        (&result["row_count"], &result["truncated"]),
        (&500.into(), &true.into())
    );
    assert!(
        result["note"]
            .as_str()
            .unwrap()
            .contains("first 200 of 500")
    );

    // A change is tried on a branch, where it does nothing to main.
    let (made, failed) = tool(
        &server,
        &editor,
        "branch",
        r#"{"database": "postgres", "name": "try"}"#,
    );
    assert!(!failed, "{made}");
    let (refused, failed) = tool(
        &server,
        &reader,
        "branch",
        r#"{"database": "postgres", "name": "mine"}"#,
    );
    assert!(failed && refused.contains("needs editor"), "{refused}");
    let (odd, failed) = tool(
        &server,
        &editor,
        "branch",
        r#"{"database": "postgres", "name": "a; DROP TABLE t"}"#,
    );
    assert!(failed && odd.contains("cannot be the name"), "{odd}");
    let change = r#"{"database": "postgres", "branch": "try", "sql": "ALTER TABLE t ADD COLUMN size INT; DELETE FROM t WHERE id = 1"}"#;
    assert!(!tool(&server, &editor, "execute", change).1);
    let (there, _) = tool(
        &server,
        &reader,
        "schema",
        r#"{"database": "postgres", "branch": "try"}"#,
    );
    assert!(there.contains("size INT"), "{there}");
    let (main, failed) = tool(
        &server,
        &reader,
        "schema",
        r#"{"database": "postgres", "table": "t"}"#,
    );
    assert!(
        !failed && main.starts_with("CREATE TABLE t (") && !main.contains("size"),
        "{main}"
    );
    let (count, _) = tool(&server, &reader, "query", &on("SELECT count(*) FROM t"));
    assert!(count.contains(r#""rows":[[2]]"#), "{count}");
    let (none, failed) = tool(
        &server,
        &reader,
        "schema",
        r#"{"database": "postgres", "table": "nope"}"#,
    );
    assert!(failed && none.contains("no table or view"), "{none}");
    let back = r#"{"database": "postgres", "to": "2026-01-01 00:00", "keeping": "before"}"#;
    let (refused, failed) = tool(&server, &editor, "restore", back);
    assert!(failed && refused.contains("needs admin"), "{refused}");

    let (topics, _) = tool(&server, &reader, "reference", "{}");
    assert!(topics.contains("- Branches"), "{topics}");
    let (branches, _) = tool(&server, &reader, "reference", r#"{"topic": "Branches"}"#);
    assert!(branches.contains("CREATE BRANCH"), "{branches}");
    let (status, _) = tool(&server, &reader, "status", "{}");
    let status: Json = serde_json::from_str(&status).unwrap();
    assert_eq!(
        (&status["you"], &status["admin"]),
        (&"claude".into(), &false.into())
    );
    assert_eq!(status["databases"][0]["you_are"], "reader");
    assert!(status.get("refused_logins").is_none());

    // A request that stands alone says its version itself, and the same in its headers.
    let meta = |version: &str| {
        format!(
            r#""_meta":{{"io.modelcontextprotocol/protocolVersion":"{version}","io.modelcontextprotocol/clientCapabilities":{{}}}}"#
        )
    };
    let alone = |method: &str, version: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":5,"method":"{method}","params":{{{}}}}}"#,
            meta(version)
        )
    };
    let (status, found) = mcp(
        &server,
        &reader,
        &[],
        &alone("server/discover", "2026-07-28"),
    );
    let result = &found["result"];
    assert_eq!(status, 200, "{found}");
    assert_eq!(
        result["supportedVersions"],
        serde_json::json!(["2026-07-28"])
    );
    assert_eq!(
        (&result["resultType"], &result["cacheScope"]),
        (&"complete".into(), &"public".into())
    );
    assert!(result["ttlMs"].is_u64() && result["capabilities"]["tools"].is_object());
    let headers = ["MCP-Protocol-Version: 2026-07-28", "Mcp-Method: tools/list"];
    let (status, listed) = mcp(
        &server,
        &reader,
        &headers,
        &alone("tools/list", "2026-07-28"),
    );
    assert_eq!(
        (status, &listed["result"]["resultType"]),
        (200, &"complete".into())
    );
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 8);
    let call = format!(
        r#"{{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{{"name":"status","arguments":{{}},{}}}}}"#,
        meta("2026-07-28")
    );
    let (status, called) = mcp(&server, &reader, &["Mcp-Name: status"], &call);
    assert_eq!(
        (status, &called["result"]["resultType"]),
        (200, &"complete".into())
    );
    assert!(called["result"].get("ttlMs").is_none());
    for (headers, message, status, code) in [
        (&["Mcp-Name: execute"][..], call.clone(), 400, -32020),
        (
            &["Mcp-Method: tools/call"][..],
            alone("tools/list", "2026-07-28"),
            400,
            -32020,
        ),
        (&[][..], alone("tools/list", "2030-01-01"), 400, -32022),
        (&[][..], alone("nothing", "2026-07-28"), 404, -32601),
    ] {
        let (found, answer) = mcp(&server, &reader, headers, &message);
        assert_eq!(
            (found, &answer["error"]["code"]),
            (status, &code.into()),
            "{answer}"
        );
    }

    // A new token replaces the old one, and without one the role has none.
    let listed = server.get("/api/roles", &[API, &cookie]);
    let listed: Json = serde_json::from_str(&listed.body).unwrap();
    let with_token: Vec<_> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|role| (role["name"].as_str().unwrap(), role["has_token"] == true))
        .collect();
    assert_eq!(
        with_token,
        [("app", false), ("builder", true), ("claude", true)]
    );
    let replaced = server.request("POST", "/api/roles/claude/token", &[API, &cookie], "");
    assert_eq!(replaced.status, 200, "{}", replaced.body);
    let replaced: Json = serde_json::from_str(&replaced.body).unwrap();
    let newer = replaced["token"].as_str().unwrap();
    assert_eq!(mcp(&server, &reader, &[], ping).0, 401);
    assert_eq!(mcp(&server, newer, &[], ping).0, 200);
    let removed = server.request("DELETE", "/api/roles/claude/token", &[API, &cookie], "");
    assert_eq!(removed.status, 204);
    assert_eq!(mcp(&server, newer, &[], ping).0, 401);
    assert_eq!(mcp(&server, &editor, &[], ping).0, 200);
    // Only an admin makes them, and not for a user of the config.
    let as_editor = format!("Authorization: Bearer {editor}");
    let made = server.request("POST", "/api/agents", &[API, &as_editor], "{}");
    assert_eq!(made.status, 401);
    let config = server.request("POST", "/api/roles/app/token", &[API, &cookie], "");
    assert_eq!(config.status, 409, "{}", config.body);
    let twice = r#"{"name": "builder", "database": "postgres", "level": "reader"}"#;
    assert_eq!(
        server
            .request("POST", "/api/agents", &[API, &cookie], twice)
            .status,
        409
    );
    let nowhere = r#"{"name": "lost", "database": "nope", "level": "reader"}"#;
    assert_eq!(
        server
            .request("POST", "/api/agents", &[API, &cookie], nowhere)
            .status,
        404
    );
}

#[test]
fn an_admin_agent_restores_and_sees_refused_logins() {
    let directory = Directory::new("mcp-admin");
    let settings = format!(r#"{USERS}, "admin": {{ "listen": "127.0.0.1:0" }}"#);
    let server = Server::start(&directory.config(&settings), true);
    let login = r#"{"user": "app", "password": "secret"}"#;
    let cookie = server.request("POST", "/api/login", &[API], login).cookie();
    let cookie = format!("Cookie: {cookie}");
    let admin = agent(&server, &cookie, "boss", "admin");
    let wrong = r#"{"user": "app", "password": "nope"}"#;
    assert_eq!(
        server.request("POST", "/api/login", &[API], wrong).status,
        401
    );

    let on = |sql: &str| format!(r#"{{"database": "postgres", "sql": "{sql}"}}"#);
    let create = "CREATE TABLE t (id BIGINT PRIMARY KEY); INSERT INTO t VALUES (1), (2)";
    assert!(!tool(&server, &admin, "execute", &on(create)).1);
    // A statement about the server is in no database, so it needs none.
    let about = r#"{"sql": "CREATE DATABASE shop; CREATE ROLE ana LOGIN PASSWORD 'a'; GRANT reader ON DATABASE shop TO ana"}"#;
    let (made, failed) = tool(&server, &admin, "execute", about);
    assert!(
        !failed && made.contains("CREATE DATABASE") && made.contains("GRANT"),
        "{made}"
    );
    let mixed = r#"{"sql": "DROP DATABASE shop; SELECT 1; CREATE DATABASE never"}"#;
    let (stopped, failed) = tool(&server, &admin, "execute", mixed);
    assert!(
        failed && stopped.contains("say which database"),
        "{stopped}"
    );
    let (status, _) = tool(&server, &admin, "status", "{}");
    assert!(
        !status.contains("shop") && !status.contains("never"),
        "{status}"
    );
    let (denied, failed) = tool(&server, &admin, "query", &on("DELETE FROM t"));
    assert!(
        failed && denied.contains("`execute`") && !denied.contains("reader"),
        "{denied}"
    );
    // The time is cut to its second, which has to be after the rows and before they are gone.
    thread::sleep(Duration::from_millis(1100));
    let (now, _) = tool(&server, &admin, "query", &on("SELECT now()::text"));
    let now: Json = serde_json::from_str(&now).unwrap();
    let now = now["results"][0]["rows"][0][0].as_str().unwrap()[..19].to_owned();
    thread::sleep(Duration::from_millis(1100));
    assert!(!tool(&server, &admin, "execute", &on("DELETE FROM t")).1);
    let back = format!(r#"{{"database": "postgres", "to": "{now}", "keeping": "emptied"}}"#);
    let (restored, failed) = tool(&server, &admin, "restore", &back);
    assert!(!failed, "{restored}");
    let (count, _) = tool(&server, &admin, "query", &on("SELECT count(*) FROM t"));
    assert!(count.contains(r#""rows":[[2]]"#), "{count}");
    // What was replaced is still there.
    let kept = r#"{"database": "postgres", "branch": "emptied", "sql": "SELECT count(*) FROM t"}"#;
    let (count, _) = tool(&server, &admin, "query", kept);
    assert!(count.contains(r#""rows":[[0]]"#), "{count}");

    let (status, _) = tool(&server, &admin, "status", "{}");
    let status: Json = serde_json::from_str(&status).unwrap();
    assert_eq!(status["admin"], true);
    let refused = status["refused_logins"].as_array().unwrap();
    let what = refused[0]["what"].as_str().unwrap();
    assert_eq!(
        (refused.len(), what),
        (1, "from the admin pages: wrong password for user \"app\"")
    );
}

#[test]
fn without_users_an_agent_needs_no_token_on_this_computer() {
    let directory = Directory::new("mcp-open");
    let server = Server::start(
        &directory.config(r#""admin": { "listen": "127.0.0.1:0" }"#),
        true,
    );
    let (status, _) = tool(&server, "", "status", "{}");
    let status: Json = serde_json::from_str(&status).unwrap();
    assert_eq!(
        (&status["you"], &status["admin"]),
        (&Json::Null, &true.into())
    );
    // A site that points its own name here gets nothing, and neither does its page.
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    assert_eq!(
        server
            .request("POST", "/mcp", &["Host: other.example"], ping)
            .status,
        403
    );
    assert_eq!(
        server
            .request("POST", "/mcp", &["Origin: https://other.example"], ping)
            .status,
        403
    );
}
