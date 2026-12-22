//! The admin pages: what a browser can do, and what pages of other sites cannot.

use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Arc,
};

use rcgen::{CertificateParams, KeyPair};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned, crypto::aws_lc_rs};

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
        listening.expect("the server did not start");
        let next = if has_pages { lines.next() } else { None };
        let admin = next
            .as_ref()
            .and_then(|line| Some(line.strip_prefix("admin pages on ")?.to_owned()));
        assert_eq!(admin.is_some(), has_pages, "{next:?}");
        Self {
            process,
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
    assert_eq!(me.body, r#"{"has_users":false,"user":null}"#);
    let databases = server.get("/api/databases", &[API]);
    assert_eq!(databases.status, 200, "{}", databases.body);
    assert_eq!(
        databases.body,
        r#"{"databases":[{"name":"postgres","sessions":0}]}"#
    );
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
    assert_eq!(me.body, r#"{"has_users":true,"user":"app"}"#);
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
