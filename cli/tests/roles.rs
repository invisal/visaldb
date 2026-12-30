//! Users that are created while the server runs, and servers that need no config.

use std::{
    env, fs,
    io::{BufRead, BufReader},
    net::{IpAddr, UdpSocket},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use postgres::{Client, NoTls, SimpleQueryMessage, error::SqlState};
use rustls::{
    ClientConfig, RootCertStore,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, pem::PemObject},
};
use tokio_postgres_rustls::MakeRustlsConnect;

/// A directory that is deleted at the end.
struct Directory(PathBuf);

impl Directory {
    fn new(name: &str) -> Self {
        let name = format!("visaldb-roles-test-{}-{name}", std::process::id());
        let path = env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        Self(path)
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
    port: u16,
    /// What it printed until it was ready.
    lines: Vec<String>,
}

impl Server {
    /// Serves `data` in the directory, which it makes. `password` is for the first user.
    fn start(directory: &Directory, host: &str, password: Option<&str>) -> Self {
        Self::start_with_log(directory, host, password, Stdio::inherit())
    }

    /// As `start`, and what the server writes about errors goes to `log`.
    fn start_with_log(
        directory: &Directory,
        host: &str,
        password: Option<&str>,
        log: Stdio,
    ) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
        command.arg("serve").arg(directory.0.join("data"));
        command.args(["--listen", &format!("{host}:0")]);
        command.args(["--admin-listen", "127.0.0.1:0"]);
        command.env_remove("VISALDB_USER");
        match password {
            Some(password) => command.env("VISALDB_PASSWORD", password),
            None => command.env_remove("VISALDB_PASSWORD"),
        };
        let mut process = command.stdout(Stdio::piped()).stderr(log).spawn().unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let mut lines = Vec::new();
        for line in output.lines().map(Result::unwrap) {
            lines.push(line);
            if lines.last().unwrap().starts_with("listening on") {
                break;
            }
        }
        let last = lines.last().expect("the server did not start");
        let port = last.rsplit(':').next().unwrap().parse().unwrap();
        Self {
            process,
            port,
            lines,
        }
    }

    fn try_connect(&self, login: &str, database: &str) -> Result<Client, postgres::Error> {
        let (user, password) = login.split_once(':').unwrap();
        let port = self.port;
        let parameters = format!(
            "host=127.0.0.1 port={port} dbname={database} user='{user}' password='{password}'"
        );
        Client::connect(&parameters, NoTls)
    }

    fn connect(&self, login: &str, database: &str) -> Client {
        let client = self.try_connect(login, database);
        client.unwrap_or_else(|error| panic!("{login} {database}: {error:?}"))
    }

    fn refused(&self, login: &str, database: &str) -> (SqlState, String) {
        let error = self.try_connect(login, database).err().expect("connected");
        let error = error.as_db_error().unwrap_or_else(|| panic!("{error:?}"));
        (error.code().clone(), error.message().to_owned())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Runs `visaldb query` on an address, which gets the scheme, and returns whether it worked,
/// what it printed and what it complained about. The password is in the environment, if any.
fn query(address: &str, password: Option<&str>, options: &[&str]) -> (bool, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
    command.arg("query").arg(format!("postgres://{address}"));
    command.args(options).stdin(Stdio::null());
    command.env_remove("VISALDB_USER");
    match password {
        Some(password) => command.env("VISALDB_PASSWORD", password),
        None => command.env_remove("VISALDB_PASSWORD"),
    };
    let output = command.output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        output.status.success(),
        text(output.stdout),
        text(output.stderr),
    )
}

fn value(client: &mut Client, sql: &str) -> String {
    let messages = client.simple_query(sql).expect(sql);
    let row = messages.iter().find_map(|message| match message {
        SimpleQueryMessage::Row(row) => Some(row.get(0).unwrap_or("NULL").to_owned()),
        _ => None,
    });
    row.unwrap_or_default()
}

fn code(client: &mut Client, sql: &str) -> SqlState {
    let error = client.batch_execute(sql).expect_err(sql);
    error.code().unwrap_or_else(|| panic!("{error:?}")).clone()
}

/// Waits until the server has ended this client.
fn ends(client: &mut Client) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if client.batch_execute("SELECT 1").is_err() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

const DENIED: SqlState = SqlState::INSUFFICIENT_PRIVILEGE;
const ROOT: &str = "postgres:first";

#[test]
fn a_directory_is_enough_and_the_first_role_starts_the_logins() {
    let directory = Directory::new("open");
    let server = Server::start(&directory, "127.0.0.1", None);
    // As anyone, with any password, and they may do everything.
    let mut first = server.connect("anyone:x", "postgres");
    let mut other = server.connect("ana:x", "postgres");
    first.batch_execute("CREATE DATABASE shop").unwrap();
    let error = first.batch_execute("CREATE ROLE ana LOGIN PASSWORD 'a'");
    assert!(error.unwrap_err().to_string().contains("db error"));
    let admin = "CREATE ROLE ana LOGIN SUPERUSER PASSWORD 'a'";
    first.batch_execute(admin).unwrap();
    // The others have never shown a password, whatever name they gave.
    assert!(ends(&mut other));
    let (code, _) = server.refused("ana:x", "postgres");
    assert_eq!(code, SqlState::INVALID_PASSWORD);
    server.connect("ana:a", "shop");
    drop(server);
    // Also after a restart, and then the environment has no say any more.
    let server = Server::start(&directory, "127.0.0.1", Some("other"));
    server.connect("ana:a", "shop");
    let (code, _) = server.refused("postgres:other", "shop");
    assert_eq!(code, SqlState::INVALID_PASSWORD);
}

#[test]
fn roles_may_do_what_they_were_granted() {
    let directory = Directory::new("levels");
    let server = Server::start(&directory, "127.0.0.1", Some("first"));
    let mut root = server.connect(ROOT, "postgres");
    for sql in [
        "CREATE DATABASE shop",
        "CREATE DATABASE blog",
        // Several at once, as from a script.
        "CREATE ROLE ana LOGIN PASSWORD 'a'; CREATE USER ben PASSWORD 'b'",
    ] {
        root.batch_execute(sql).unwrap();
    }
    let mut shop = server.connect(ROOT, "shop");
    shop.batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();
    // Nothing at first, and the answer does not say which databases there are.
    let (code_there, there) = server.refused("ana:a", "shop");
    let (code_not, not_there) = server.refused("ana:a", "nope");
    assert_eq!((&code_there, &code_not), (&DENIED, &DENIED));
    assert_eq!(there.replace("shop", "nope"), not_there);
    // Without the password there is not even that.
    let (code_wrong, _) = server.refused("ana:x", "nope");
    assert_eq!(code_wrong, SqlState::INVALID_PASSWORD);

    root.batch_execute(
        "GRANT reader ON DATABASE shop TO ana; GRANT editor ON DATABASE blog TO ana",
    )
    .unwrap();
    let mut ana = server.connect("ana:a", "shop");
    assert_eq!(value(&mut ana, "SELECT count(*) FROM t"), "1");
    for sql in [
        "INSERT INTO t VALUES (2)",
        "DROP TABLE t",
        "CREATE BRANCH mine",
        "COPY t FROM STDIN",
        "CREATE DATABASE mine",
        "CREATE ROLE eve LOGIN PASSWORD 'e'",
        "GRANT admin TO ana",
        "ALTER ROLE ben PASSWORD 'mine'",
        "DROP ROLE ben",
    ] {
        assert_eq!(code(&mut ana, sql), DENIED, "{sql}");
    }
    assert_eq!(value(&mut ana, "SELECT count(*) FROM t"), "1");
    let can = |of: &mut Client, privilege: &str| {
        value(
            of,
            &format!("SELECT has_table_privilege('t', '{privilege}')"),
        )
    };
    assert_eq!(
        (&*can(&mut ana, "SELECT"), &*can(&mut ana, "INSERT")),
        ("t", "f")
    );
    assert_eq!(can(&mut shop, "INSERT"), "t");
    assert_eq!(value(&mut ana, "SELECT count(*) FROM pg_roles"), "1");
    let mut blog = server.connect("ana:a", "blog");
    blog.batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();
    assert_eq!(code(&mut blog, "RESTORE main TO '2026-01-01'"), DENIED);

    // An admin sees all of them, but no passwords.
    let sql = "SELECT string_agg(rolname, ',') FROM pg_roles WHERE NOT rolsuper";
    assert_eq!(value(&mut root, sql), "ana,ben");
    root.batch_execute("ALTER ROLE ben PASSWORD 'hidden'")
        .unwrap();
    let mut watcher = server.connect(ROOT, "shop");
    let sql = "SELECT string_agg(query, ';') FROM pg_stat_activity WHERE datname = 'postgres'";
    let shown = value(&mut watcher, sql);
    assert!(
        shown.contains("ALTER ROLE") && !shown.contains("hidden"),
        "{shown}"
    );
}

#[test]
fn others_only_see_and_end_their_own_connections() {
    let directory = Directory::new("own");
    let server = Server::start(&directory, "127.0.0.1", Some("first"));
    let mut root = server.connect(ROOT, "postgres");
    root.batch_execute("CREATE ROLE ana LOGIN PASSWORD 'a'; GRANT reader ON ALL DATABASES TO ana")
        .unwrap();
    let theirs = value(&mut root, "SELECT pg_backend_pid()");
    let mut ana = server.connect("ana:a", "postgres");
    for function in ["pg_cancel_backend", "pg_terminate_backend"] {
        assert_eq!(
            code(&mut ana, &format!("SELECT {function}({theirs})")),
            DENIED
        );
    }
    let sql = format!("SELECT query FROM pg_stat_activity WHERE pid = {theirs}");
    assert_eq!(value(&mut ana, &sql), "<insufficient privilege>");
    let mut second = server.connect("ana:a", "postgres");
    let own = value(&mut second, "SELECT pg_backend_pid()");
    assert_eq!(
        value(&mut ana, &format!("SELECT pg_terminate_backend({own})")),
        "t"
    );
    assert!(ends(&mut second));
    root.batch_execute("SELECT 1").unwrap();
}

#[test]
fn a_change_counts_at_once() {
    let directory = Directory::new("at-once");
    let server = Server::start(&directory, "127.0.0.1", Some("first"));
    let mut root = server.connect(ROOT, "postgres");
    root.batch_execute("CREATE DATABASE shop").unwrap();
    root.batch_execute(
        "CREATE ROLE ana LOGIN PASSWORD 'a';
         GRANT editor ON DATABASE shop TO ana;
         -- Which is less there.
         GRANT reader ON ALL DATABASES TO ana",
    )
    .unwrap();
    let mut shop = server.connect("ana:a", "shop");
    let mut other = server.connect("ana:a", "postgres");
    shop.batch_execute("BEGIN; CREATE TABLE t (id INT PRIMARY KEY)")
        .unwrap();
    root.batch_execute("REVOKE editor ON DATABASE shop FROM ana")
        .unwrap();
    // The one whose level is another now, and not the one that is as before.
    assert!(ends(&mut shop));
    other.batch_execute("SELECT 1").unwrap();
    let mut shop = server.connect("ana:a", "shop");
    assert_eq!(code(&mut shop, "CREATE TABLE t (id INT)"), DENIED);

    // Their own password, and the connection goes on.
    shop.batch_execute("ALTER ROLE ana PASSWORD 'b'").unwrap();
    shop.batch_execute("SELECT 1").unwrap();
    assert_eq!(
        server.refused("ana:a", "shop").0,
        SqlState::INVALID_PASSWORD
    );
    server.connect("ana:b", "shop");
    root.batch_execute("DROP ROLE ana").unwrap();
    assert!(ends(&mut shop) && ends(&mut other));
    assert_eq!(
        server.refused("ana:b", "shop").0,
        SqlState::INVALID_PASSWORD
    );
}

#[test]
fn a_new_database_with_an_old_name_has_no_old_grants() {
    let directory = Directory::new("again");
    let server = Server::start(&directory, "127.0.0.1", Some("first"));
    let mut root = server.connect(ROOT, "postgres");
    for sql in [
        "CREATE DATABASE shop",
        "CREATE ROLE ana LOGIN PASSWORD 'a'",
        "GRANT editor ON DATABASE shop TO ana",
        "DROP DATABASE shop",
        "CREATE DATABASE shop",
    ] {
        root.batch_execute(sql).unwrap();
    }
    assert_eq!(server.refused("ana:a", "shop").0, DENIED);
}

/// An address of this computer that is not the loopback, so that a client looks like one on
/// another computer. Sends nothing.
#[test]
fn the_log_says_why_a_login_was_refused() {
    let directory = Directory::new("refused");
    let path = directory.0.join("log");
    let log = fs::File::create(&path).unwrap();
    let server = Server::start_with_log(&directory, "127.0.0.1", Some("first"), log.into());
    let mut root = server.connect(ROOT, "postgres");
    root.batch_execute("CREATE ROLE ana LOGIN PASSWORD 'a'")
        .unwrap();
    // The client is told the same for both, and only the log says which it is.
    let (wrong_code, wrong) = server.refused("ana:x", "postgres");
    let (nobody_code, nobody) = server.refused("eve:x", "postgres");
    assert_eq!(wrong_code, SqlState::INVALID_PASSWORD);
    assert_eq!(nobody_code, SqlState::INVALID_PASSWORD);
    assert_eq!(wrong.replace("ana", "eve"), nobody);
    let (denied, _) = server.refused("ana:a", "postgres");
    assert_eq!(denied, DENIED);
    // A name cannot add a line of its own.
    server.refused("a\nlogin:x", "postgres");
    server.refused("ana:a", "ana");

    let written = fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = written.lines().collect();
    let ends: Vec<&str> = lines
        .iter()
        .map(|line| {
            let (from, cause) = line.split_once(": ").unwrap();
            assert!(from.starts_with("login refused from 127.0.0.1:"), "{line}");
            cause
        })
        .collect();
    assert_eq!(
        ends,
        [
            "wrong password for user \"ana\"",
            "there is no user \"eve\"",
            "role \"ana\" has no access to database \"postgres\". An admin can give it: \
             GRANT reader ON DATABASE \"postgres\" TO \"ana\"",
            "there is no user \"a\\nlogin\"",
            "role \"ana\" has no access to database \"ana\". An admin can give it: \
             GRANT reader ON DATABASE \"ana\" TO \"ana\"",
        ]
    );
}

#[test]
fn the_program_runs_statements_on_a_server() {
    let directory = Directory::new("program");
    let server = Server::start(&directory, "127.0.0.1", Some("first"));
    let place = format!("127.0.0.1:{}", server.port);
    // What an admin does first, with the user and the password that the server started with.
    let create = "CREATE DATABASE shop; CREATE ROLE ana LOGIN PASSWORD 'p@ss';
        GRANT editor ON DATABASE shop TO ana";
    assert_eq!(
        query(&place, Some("first"), &[create]),
        (true, String::new(), String::new())
    );
    // The password of another user is in the address, or in the environment.
    let ana = format!("ana:p%40ss@{place}/shop");
    let fill = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, size REAL, ok BOOLEAN,
            price DECIMAL(10, 2), bytes BYTEA);
        INSERT INTO t VALUES (1, 'a;b', 1, true, 1.5, '\\x01ff'), (20, NULL, 2.5, false, NULL, NULL),
            (3, '', NULL, NULL, 20, NULL);
        SELECT * FROM t";
    // As from a directory.
    let expected = "\
id | name | size | ok    | price | bytes
---+------+------+-------+-------+--------
 1 | a;b  |  1.0 | true  |  1.50 | x'01ff'
 3 |      | NULL | NULL  | 20.00 | NULL
20 | NULL |  2.5 | false | NULL  | NULL
";
    assert_eq!(
        query(&ana, None, &[fill]),
        (true, expected.to_owned(), String::new())
    );
    let expected = "id,name,size,ok,price,bytes\n1,a;b,1.0,true,1.50,x'01ff'\n3,\"\",,,20.00,\n";
    let rows = "SELECT * FROM t WHERE id < 20";
    let other = format!("ana@{place}/shop");
    assert_eq!(
        query(&other, Some("p@ss"), &["--csv", rows]),
        (true, expected.to_owned(), String::new())
    );

    // It stops at the first error, and says so to whoever started it.
    let (worked, printed, error) = query(&ana, None, &["SELECT 1 AS a; SELEC 2; SELECT 3"]);
    assert_eq!((worked, printed.as_str()), (false, "a\n-\n1\n"));
    assert!(error.starts_with("error: invalid SQL"), "{error}");
    let open = "BEGIN; INSERT INTO t (id) VALUES (4)";
    let (worked, _, error) = query(&ana, None, &[open]);
    assert!(!worked && error.contains("COMMIT is missing"), "{error}");
    let count = "SELECT count(*) AS rows FROM t";
    assert_eq!(query(&ana, None, &[count]).1, "rows\n----\n   3\n");
    let (worked, _, error) = query(&ana, None, &["COPY t FROM STDIN"]);
    assert!(!worked && error.contains("cannot send the rows"), "{error}");

    // Who may not log in learns why, as far as the server tells.
    for (address, password, reason) in [
        (
            other.clone(),
            Some("nope"),
            "password authentication failed",
        ),
        (other, None, "asks for a password"),
        (format!("ana:p%40ss@{place}"), None, "GRANT reader"),
        (format!("{ana}?sslmode=require"), None, "has no TLS"),
        (format!("{ana}?ssl=on"), None, "unknown option"),
    ] {
        let (worked, _, error) = query(&address, password, &["SELECT 1"]);
        assert!(!worked && error.contains(reason), "{address}: {error}");
    }
}

fn own_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let address = socket.local_addr().ok()?.ip();
    (!address.is_loopback()).then_some(address)
}

#[test]
fn a_server_for_other_computers_makes_its_password_and_certificate() {
    let directory = Directory::new("exposed");
    let server = Server::start(&directory, "0.0.0.0", None);
    let printed = server.lines.join("\n");
    let line = server
        .lines
        .iter()
        .find(|line| line.contains("created user"));
    let line = line.unwrap_or_else(|| panic!("{printed}"));
    let password = line.rsplit(' ').next().unwrap().to_owned();
    assert_eq!(password.len(), 24, "{printed}");
    let login = format!("postgres:{password}");
    server.connect(&login, "postgres");
    assert_eq!(
        server.refused("postgres:", "postgres").0,
        SqlState::INVALID_PASSWORD
    );

    let made = directory.0.join("data/.tls");
    let key = fs::metadata(made.join("server.key")).unwrap();
    assert_eq!(key.permissions().mode() & 0o777, 0o600);
    let certificate = fs::read(made.join("server.crt")).unwrap();
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(&certificate).unwrap())
        .unwrap();
    let config = ClientConfig::builder_with_provider(aws_lc_rs::default_provider().into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let port = server.port;
    let parameters = format!(
        "host=localhost port={port} user=postgres password={password} sslmode=require \
         channel_binding=require"
    );
    Client::connect(&parameters, MakeRustlsConnect::new(config)).unwrap();
    // The program uses TLS by itself, with the certificate that nobody vouches for.
    for mode in ["", "?sslmode=require"] {
        let local = format!("localhost:{port}{mode}");
        let (_, printed, error) = query(&local, Some(&password), &["--csv", "SELECT 1 AS a"]);
        assert_eq!((printed.as_str(), error.as_str()), ("a\n1\n", ""));
    }
    if let Some(address) = own_address() {
        let plain = format!("{address}:{port}?sslmode=disable");
        let (_, _, error) = query(&plain, Some(&password), &["SELECT 1"]);
        assert!(error.contains("needs TLS"), "{error}");
        let parameters =
            format!("host={address} port={port} user=postgres password={password} sslmode=disable");
        let error = Client::connect(&parameters, NoTls).err().expect("no TLS");
        assert!(error.as_db_error().unwrap().message().contains("needs TLS"));
    }
    drop(server);

    // The next time it has both.
    let server = Server::start(&directory, "0.0.0.0", None);
    let printed = server.lines.join("\n");
    assert!(
        !printed.contains("created") && !printed.contains("made"),
        "{printed}"
    );
    assert_eq!(fs::read(made.join("server.crt")).unwrap(), certificate);
    server.connect(&login, "postgres");
}
