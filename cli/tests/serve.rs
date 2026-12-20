//! Connects to the server with a real client.

use std::{
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use postgres::{Client, NoTls, SimpleQueryMessage, error::SqlState};

/// A running server, which is stopped at the end.
struct Server {
    process: Child,
    port: u16,
    path: PathBuf,
}

impl Server {
    fn start(name: &str) -> Self {
        let name = format!("visaldb-serve-{}-{name}.db", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_file(&path);
        Self::open(path)
    }

    fn open(path: PathBuf) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
        command.args(["serve", "--port", "0"]).arg(&path);
        let mut process = command.stdout(Stdio::piped()).spawn().unwrap();
        let mut line = String::new();
        let mut output = BufReader::new(process.stdout.take().unwrap());
        output.read_line(&mut line).unwrap();
        let port = line.trim().rsplit(':').next().unwrap().parse().unwrap();
        Self {
            process,
            port,
            path,
        }
    }

    fn connect(&self) -> Client {
        let parameters = format!("host=127.0.0.1 port={} user=anyone", self.port);
        Client::connect(&parameters, NoTls).unwrap()
    }

    fn kill(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = fs::remove_file(&self.path);
    }
}

/// Returns the rows of all statements as text, and the number of changes of others.
fn query(client: &mut Client, sql: &str) -> String {
    let messages = client.simple_query(sql);
    let messages = messages.unwrap_or_else(|error| panic!("{sql}: {error:?}"));
    let parts = messages.iter().filter_map(|message| match message {
        SimpleQueryMessage::Row(row) => {
            let values = (0..row.len()).map(|column| row.get(column).unwrap_or("NULL"));
            Some(values.collect::<Vec<_>>().join("|"))
        }
        SimpleQueryMessage::CommandComplete(count) => Some(format!("({count})")),
        _ => None,
    });
    parts.collect::<Vec<_>>().join(" ")
}

fn error(client: &mut Client, sql: &str) -> SqlState {
    let error = client.simple_query(sql).expect_err(sql);
    error.code().unwrap_or_else(|| panic!("{error:?}")).clone()
}

#[test]
fn runs_queries() {
    let server = Server::start("queries");
    let mut client = server.connect();
    let create = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, size REAL, ok BOOLEAN, data BLOB)";
    assert_eq!(query(&mut client, create), "(0)");
    let insert = "INSERT INTO t VALUES (1, 'a;b', 1, true, x'00ff'), (2, 'សួស្តី', 2.5, false, NULL)";
    assert_eq!(query(&mut client, insert), "(2)");
    assert_eq!(
        query(&mut client, "SELECT * FROM t ORDER BY id"),
        "1|a;b|1|t|\\x00ff 2|សួស្តី|2.5|f|NULL (2)"
    );
    assert_eq!(query(&mut client, "SELECT id FROM t WHERE id > 5"), "(0)");
    assert_eq!(query(&mut client, "UPDATE t SET size = NULL"), "(2)");
    assert_eq!(query(&mut client, "SELECT size FROM t"), "NULL NULL (2)");
    assert_eq!(query(&mut client, "DELETE FROM t WHERE id = 1"), "(1)");
    let explain = query(&mut client, "EXPLAIN SELECT * FROM t WHERE id = 2");
    assert!(explain.starts_with("search t by primary key"), "{explain}");
    for empty in ["", " ; ;", "-- only a comment"] {
        assert_eq!(query(&mut client, empty), "(0)", "{empty}");
    }
    assert_eq!(
        query(&mut client, "SELECT 1; SELECT ';' -- end"),
        "1 (1) ; (1)"
    );
}

#[test]
fn errors_have_the_codes_of_postgres() {
    let server = Server::start("errors");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT NOT NULL)",
    );
    query(&mut client, "INSERT INTO t VALUES (1, 1)");
    for (sql, code) in [
        ("SELEC", SqlState::SYNTAX_ERROR),
        ("SELECT * FROM missing", SqlState::UNDEFINED_TABLE),
        ("SELECT missing FROM t", SqlState::UNDEFINED_COLUMN),
        (
            "CREATE TABLE t (id INT PRIMARY KEY)",
            SqlState::DUPLICATE_TABLE,
        ),
        ("INSERT INTO t VALUES (1, 1)", SqlState::UNIQUE_VIOLATION),
        (
            "INSERT INTO t VALUES (2, NULL)",
            SqlState::NOT_NULL_VIOLATION,
        ),
        ("SELECT 1 / 0", SqlState::DIVISION_BY_ZERO),
        ("DROP TABLE t", SqlState::FEATURE_NOT_SUPPORTED),
    ] {
        assert_eq!(error(&mut client, sql), code, "{sql}");
        // The connection still works.
        assert_eq!(query(&mut client, "SELECT 1"), "1 (1)");
    }
}

#[test]
fn clients_have_their_own_transactions() {
    let server = Server::start("transactions");
    let (mut a, mut b) = (server.connect(), server.connect());
    query(&mut a, "CREATE TABLE t (id INT PRIMARY KEY, n INT)");
    query(&mut a, "INSERT INTO t VALUES (1, 0)");
    let count = "SELECT count(*) FROM t";

    query(&mut a, "BEGIN");
    query(&mut a, "INSERT INTO t VALUES (2, 0)");
    assert_eq!(query(&mut a, count), "2 (1)");
    assert_eq!(query(&mut b, count), "1 (1)");
    query(&mut a, "COMMIT");
    assert_eq!(query(&mut b, count), "2 (1)");

    // After a mistake, nothing works until the end, and COMMIT saves nothing.
    for mistake in ["SELEC", "SELECT * FROM missing"] {
        query(&mut a, "BEGIN");
        query(&mut a, "DELETE FROM t");
        error(&mut a, mistake);
        let failed = error(&mut a, count);
        assert_eq!(failed, SqlState::IN_FAILED_SQL_TRANSACTION);
        query(&mut a, "COMMIT");
        assert_eq!(query(&mut a, count), "2 (1)");
    }
    // PostgreSQL has only a warning for this.
    query(&mut a, "COMMIT");
    query(&mut a, "ROLLBACK");

    let add = "UPDATE t SET n = n + 1 WHERE id = 1";
    for client in [&mut a, &mut b] {
        query(client, "BEGIN");
        query(client, add);
    }
    query(&mut a, "COMMIT");
    let conflict = error(&mut b, "COMMIT");
    assert_eq!(conflict, SqlState::T_R_SERIALIZATION_FAILURE);
    query(&mut b, add);
    assert_eq!(query(&mut b, "SELECT n FROM t WHERE id = 1"), "2 (1)");
}

#[test]
fn several_statements_are_one_transaction() {
    let server = Server::start("several");
    let mut client = server.connect();
    query(&mut client, "CREATE TABLE t (id INT PRIMARY KEY)");
    let wrong = "INSERT INTO t VALUES (1); INSERT INTO t VALUES (1)";
    assert_eq!(error(&mut client, wrong), SqlState::UNIQUE_VIOLATION);
    assert_eq!(query(&mut client, "SELECT count(*) FROM t"), "0 (1)");
    query(
        &mut client,
        "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)",
    );
    // With its own COMMIT, what is before it stays.
    let committed = "/* own */ BEGIN; INSERT INTO t VALUES (3); COMMIT; INSERT INTO t VALUES (3)";
    assert_eq!(error(&mut client, committed), SqlState::UNIQUE_VIOLATION);
    assert_eq!(query(&mut client, "SELECT count(*) FROM t"), "3 (1)");
}

#[test]
fn a_client_that_leaves_rolls_back() {
    let server = Server::start("leaves");
    let mut client = server.connect();
    query(&mut client, "CREATE TABLE t (id INT PRIMARY KEY)");
    query(&mut client, "BEGIN; INSERT INTO t VALUES (1)");
    drop(client);
    let mut client = server.connect();
    query(&mut client, "INSERT INTO t VALUES (1)");
}

#[test]
fn many_clients_lose_no_updates() {
    let server = Server::start("many");
    let mut client = server.connect();
    query(&mut client, "CREATE TABLE t (id INT PRIMARY KEY, n INT)");
    query(&mut client, "INSERT INTO t VALUES (1, 0)");
    thread::scope(|scope| {
        for _ in 0..20 {
            scope.spawn(|| {
                let mut client = server.connect();
                for _ in 0..20 {
                    query(&mut client, "UPDATE t SET n = n + 1 WHERE id = 1");
                }
            });
        }
    });
    assert_eq!(query(&mut client, "SELECT n FROM t"), "400 (1)");
}

#[test]
fn a_killed_server_keeps_what_was_committed() {
    let mut server = Server::start("killed");
    let mut client = server.connect();
    query(&mut client, "CREATE TABLE t (id INT PRIMARY KEY)");
    query(&mut client, "INSERT INTO t VALUES (1)");
    query(&mut client, "BEGIN; INSERT INTO t VALUES (2)");
    server.kill();
    // Who waits for an answer notices.
    let start = Instant::now();
    assert!(client.simple_query("SELECT 1").is_err());
    assert!(start.elapsed() < Duration::from_secs(5));

    let again = Server::open(server.path.clone());
    assert_eq!(query(&mut again.connect(), "SELECT id FROM t"), "1 (1)");
}
