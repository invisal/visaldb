//! Connects to the server with a real client.

use std::{
    error::Error,
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::TcpStream,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use bytes::BytesMut;
use postgres::{
    Client, NoTls, SimpleQueryMessage,
    error::SqlState,
    types::{FromSql, IsNull, ToSql, Type, to_sql_checked},
};

/// A running server, which is stopped at the end.
struct Server {
    process: Child,
    port: u16,
    path: PathBuf,
}

impl Server {
    /// A server of a new directory, which has a config and the databases.
    fn start(name: &str) -> Self {
        let name = format!("visaldb-serve-{}-{name}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let config = r#"{ "listen": "127.0.0.1:0", "files": "data", "admin": false }"#;
        fs::write(path.join("config.json"), config).unwrap();
        Self::open(path)
    }

    fn open(path: PathBuf) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
        command.arg("serve").arg(path.join("config.json"));
        let mut process = command.stdout(Stdio::piped()).spawn().unwrap();
        // The databases come first.
        let output = BufReader::new(process.stdout.take().unwrap());
        let mut lines = output.lines().map_while(Result::ok);
        let line = lines.find(|line| line.starts_with("listening on"));
        let line = line.unwrap_or_default();
        let port = line.trim().rsplit(':').next().unwrap().parse().unwrap();
        Self {
            process,
            port,
            path,
        }
    }

    fn connect(&self) -> Client {
        let parameters = format!(
            "host=127.0.0.1 port={} user=anyone dbname=postgres",
            self.port
        );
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
        let _ = fs::remove_dir_all(&self.path);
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
    let create =
        "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT, size REAL, ok BOOLEAN, data BLOB)";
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
        "CREATE TABLE t (id BIGINT PRIMARY KEY, a BIGINT NOT NULL)",
    );
    query(&mut client, "INSERT INTO t VALUES (1, 1)");
    for (sql, code) in [
        ("SELEC", SqlState::SYNTAX_ERROR),
        ("SELECT * FROM missing", SqlState::UNDEFINED_TABLE),
        ("SELECT missing FROM t", SqlState::UNDEFINED_COLUMN),
        (
            "CREATE TABLE t (id BIGINT PRIMARY KEY)",
            SqlState::DUPLICATE_TABLE,
        ),
        ("INSERT INTO t VALUES (1, 1)", SqlState::UNIQUE_VIOLATION),
        (
            "INSERT INTO t VALUES (2, NULL)",
            SqlState::NOT_NULL_VIOLATION,
        ),
        ("SELECT 1 / 0", SqlState::DIVISION_BY_ZERO),
        ("DROP SCHEMA t", SqlState::FEATURE_NOT_SUPPORTED),
        ("DROP TABLE missing", SqlState::UNDEFINED_TABLE),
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
    query(&mut a, "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)");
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
    query(&mut client, "CREATE TABLE t (id BIGINT PRIMARY KEY)");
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
    query(&mut client, "CREATE TABLE t (id BIGINT PRIMARY KEY)");
    query(&mut client, "BEGIN; INSERT INTO t VALUES (1)");
    drop(client);
    let mut client = server.connect();
    query(&mut client, "INSERT INTO t VALUES (1)");
}

#[test]
fn many_clients_lose_no_updates() {
    let server = Server::start("many");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
    );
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
    query(&mut client, "CREATE TABLE t (id BIGINT PRIMARY KEY)");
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

#[test]
fn prepared_statements_have_types() {
    let server = Server::start("prepared");
    let mut client = server.connect();
    let create =
        "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT, size REAL, ok BOOLEAN, data BLOB)";
    assert_eq!(client.execute(create, &[]).unwrap(), 0);
    let insert = client
        .prepare("INSERT INTO t VALUES ($1, $2, $3, $4, $5)")
        .unwrap();
    let all = [
        Type::INT8,
        Type::TEXT,
        Type::FLOAT8,
        Type::BOOL,
        Type::BYTEA,
    ];
    assert_eq!(insert.params(), all);
    assert!(insert.columns().is_empty());
    let name = r"it's '\\x' សួស្តី";
    for id in 1..=3_i64 {
        let count = client.execute(&insert, &[&id, &name, &0.1, &true, &&[0_u8, 255][..]]);
        assert_eq!(count.unwrap(), 1);
    }
    let nothing = (None::<&str>, None::<f64>, None::<bool>, None::<&[u8]>);
    let count = client.execute(
        &insert,
        &[&4_i64, &nothing.0, &nothing.1, &nothing.2, &nothing.3],
    );
    assert_eq!(count.unwrap(), 1);

    // The client gets and reads these in their binary form.
    let select = client
        .prepare("SELECT * FROM t WHERE id >= $1 ORDER BY id LIMIT $2")
        .unwrap();
    assert_eq!(select.params(), [Type::INT8, Type::INT8]);
    let types = select.columns().iter().map(|column| column.type_().clone());
    assert_eq!(types.collect::<Vec<_>>(), all);
    let rows = client.query(&select, &[&3_i64, &5_i64]).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get::<_, i64>("id"), 3);
    assert_eq!(rows[0].get::<_, &str>("name"), name);
    assert_eq!(rows[0].get::<_, f64>("size"), 0.1);
    assert!(rows[0].get::<_, bool>("ok"));
    assert_eq!(rows[0].get::<_, &[u8]>("data"), [0, 255]);
    assert_eq!(rows[1].get::<_, Option<&[u8]>>("data"), None);
    assert!(client.query(&select, &[&9_i64, &5_i64]).unwrap().is_empty());

    // The client chooses the types.
    let chosen = client.prepare_typed(
        "SELECT id + $1 FROM t WHERE id = $2",
        &[Type::FLOAT4, Type::INT4],
    );
    let row = client
        .query_one(&chosen.unwrap(), &[&0.5_f32, &2_i32])
        .unwrap();
    assert_eq!(row.get::<_, f64>(0), 2.5);

    // Many statements can be sent without waiting, and rows read in parts.
    let mut transaction = client.transaction().unwrap();
    let portal = transaction
        .bind("SELECT id FROM t ORDER BY id", &[])
        .unwrap();
    let sizes = [3, 3].map(|rows| transaction.query_portal(&portal, rows).unwrap().len());
    assert_eq!(sizes, [3, 1]);
    transaction
        .execute("DELETE FROM t WHERE id > $1", &[&1_i64])
        .unwrap();
    transaction.commit().unwrap();
    let count = client.query_one("SELECT count(*) FROM t", &[]).unwrap();
    assert_eq!(count.get::<_, i64>(0), 1);
    assert!(client.query("", &[]).unwrap().is_empty());
    assert!(client.query("-- nothing", &[]).unwrap().is_empty());
}

#[test]
fn an_array_of_a_client_is_what_any_looks_in() {
    let server = Server::start("arrays");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n INT, name TEXT, key UUID)",
    );
    let insert = "INSERT INTO t VALUES
        (1, 10, 'a', '00000000-0000-0000-0000-000000000001'),
        (2, 20, 'b,c', '00000000-0000-0000-0000-000000000002'),
        (3, 30, NULL, NULL)";
    query(&mut client, insert);
    let mut found = |sql: &str, array: &(dyn postgres::types::ToSql + Sync)| -> Vec<i64> {
        let sql = format!("SELECT id FROM t WHERE {sql} ORDER BY id");
        let rows = client.query(&sql, &[array]);
        let rows = rows.unwrap_or_else(|error| panic!("{sql}: {error}"));
        rows.iter().map(|row| row.get(0)).collect()
    };
    // With the type, as most drivers write it, and without.
    let ids = vec![1_i64, 3, 4];
    assert_eq!(found("id = ANY($1::bigint[])", &ids), [1, 3]);
    assert_eq!(found("id = ANY(($1::int8[]))", &ids), [1, 3]);
    assert_eq!(found("id = ANY(CAST($1 AS BIGINT[]))", &ids), [1, 3]);
    assert_eq!(found("id = ANY($1)", &ids), [1, 3]);
    assert_eq!(found("id = ANY($1::bigint[])", &Vec::<i64>::new()), []);
    assert_eq!(found("n = ANY($1::int[])", &vec![20_i32, 30]), [2, 3]);
    let names = vec!["b,c", "x"];
    assert_eq!(found("name = ANY($1::text[])", &names), [2]);
    assert_eq!(found("NOT name = ANY($1::text[])", &names), [1]);
}

#[test]
fn a_mistake_in_a_prepared_statement_fails_the_transaction() {
    let server = Server::start("mistakes");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    query(&mut client, "INSERT INTO t VALUES (1, 0)");
    for (sql, code) in [
        ("SELEC", SqlState::SYNTAX_ERROR),
        ("SELECT * FROM missing", SqlState::UNDEFINED_TABLE),
        ("SELECT 1; SELECT 2", SqlState::SYNTAX_ERROR),
        ("SET missing = 1", SqlState::UNDEFINED_OBJECT),
        (
            "INSERT INTO t VALUES (2, 1), (2, 1)",
            SqlState::UNIQUE_VIOLATION,
        ),
        ("SELECT 1 / 0", SqlState::DIVISION_BY_ZERO),
    ] {
        let found = client.execute(sql, &[]).expect_err(sql);
        assert_eq!(found.code(), Some(&code), "{sql}");
        // Nothing to clean up.
        assert_eq!(query(&mut client, "SELECT 1"), "1 (1)");

        client.execute("BEGIN", &[]).unwrap();
        client.execute("DELETE FROM t", &[]).unwrap();
        client.execute(sql, &[]).expect_err(sql);
        let failed = client.execute("SELECT 1", &[]).unwrap_err();
        assert_eq!(failed.code(), Some(&SqlState::IN_FAILED_SQL_TRANSACTION));
        client.execute("COMMIT", &[]).unwrap();
        assert_eq!(query(&mut client, "SELECT count(*) FROM t"), "1 (1)");
    }

    let mut other = server.connect();
    let add = "UPDATE t SET n = n + $1 WHERE id = $2";
    let parameters: &[&(dyn postgres::types::ToSql + Sync)] = &[&1_i64, &1_i64];
    for client in [&mut client, &mut other] {
        client.execute("BEGIN", &[]).unwrap();
        client.execute(add, parameters).unwrap();
    }
    client.execute("COMMIT", &[]).unwrap();
    let conflict = other.execute("COMMIT", &[]).unwrap_err();
    assert_eq!(conflict.code(), Some(&SqlState::T_R_SERIALIZATION_FAILURE));
    other.execute(add, parameters).unwrap();
    assert_eq!(query(&mut other, "SELECT n FROM t"), "2 (1)");
}

#[test]
fn settings_of_clients_work() {
    let server = Server::start("settings");
    let mut client = server.connect();
    query(
        &mut client,
        "SET extra_float_digits = 3; SET application_name = 'a;b'",
    );
    assert_eq!(query(&mut client, "SHOW application_name"), "a;b (1)");
    client.execute("SET application_name = 'c'", &[]).unwrap();
    let row = client.query_one("SHOW application_name", &[]).unwrap();
    assert_eq!(row.get::<_, &str>(0), "c");
    assert_eq!(
        query(&mut client, "SHOW TRANSACTION ISOLATION LEVEL"),
        "serializable (1)"
    );
    let refused = error(&mut client, "SET client_encoding = 'LATIN1'");
    assert_eq!(refused, SqlState::FEATURE_NOT_SUPPORTED);
}

#[test]
fn deallocate_closes_prepared_statements() {
    let server = Server::start("deallocate");
    let mut client = server.connect();
    let statement = client.prepare("SELECT 1").unwrap();
    client.query(&statement, &[]).unwrap();
    query(&mut client, "DEALLOCATE ALL");
    let gone = client.query(&statement, &[]).unwrap_err();
    assert_eq!(gone.code(), Some(&SqlState::INVALID_SQL_STATEMENT_NAME));
    let missing = error(&mut client, "DEALLOCATE missing");
    assert_eq!(missing, SqlState::INVALID_SQL_STATEMENT_NAME);
}

/// Sends messages, and returns the kind and the content of each answer until the server is
/// ready for more.
fn exchange(socket: &mut TcpStream, messages: &[u8]) -> Vec<(char, Vec<u8>)> {
    socket.write_all(messages).unwrap();
    let mut answers = Vec::new();
    loop {
        let mut head = [0; 5];
        socket.read_exact(&mut head).unwrap();
        let length = u32::from_be_bytes(head[1..].try_into().unwrap());
        let mut content = vec![0; length as usize - 4];
        socket.read_exact(&mut content).unwrap();
        if head[0] == b'Z' {
            return answers;
        }
        answers.push((head[0].into(), content));
    }
}

fn message(kind: &[u8], content: &[u8]) -> Vec<u8> {
    let length = u32::try_from(content.len() + 4).unwrap().to_be_bytes();
    [kind, &length, content].concat()
}

#[test]
fn statements_without_a_result_say_so() {
    let server = Server::start("no-result");
    query(
        &mut server.connect(),
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n REAL)",
    );
    let mut socket = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    exchange(
        &mut socket,
        &message(b"", b"\0\x03\0\0user\0me\0database\0postgres\0\0"),
    );
    for (sql, answer) in [
        ("UPDATE t SET n = $1 WHERE id = $2", 'n'),
        ("DELETE FROM t", 'n'),
        ("SELECT n FROM t WHERE n = $1 AND id = $2", 'T'),
    ] {
        let parse = message(b"P", format!("\0{sql}\0\0\0").as_bytes());
        let messages = [parse, message(b"D", b"S\0"), message(b"S", b"")].concat();
        let answers = exchange(&mut socket, &messages);
        let kinds: String = answers.iter().map(|(kind, _)| kind).collect();
        assert_eq!(kinds, format!("1t{answer}"), "{sql}");
        if sql.contains('$') {
            // FLOAT8 and INT8.
            assert_eq!(answers[1].1, [0, 2, 0, 0, 2, 189, 0, 0, 0, 20], "{sql}");
        }
    }
}

#[test]
fn answers_are_sent_together() {
    let server = Server::start("together");
    let mut socket = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    exchange(
        &mut socket,
        &message(b"", b"\0\x03\0\0user\0me\0database\0postgres\0\0"),
    );
    let run = [
        message(b"P", b"\0SELECT 1\0\0\0"),
        message(b"B", b"\0\0\0\0\0\0\0\0"),
        message(b"D", b"P\0"),
        message(b"E", b"\0\0\0\0\0"),
    ]
    .concat();
    socket.write_all(&run).unwrap();
    // Nothing yet, as the client did not ask for the answers.
    socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let early = socket.read(&mut [0; 100]).unwrap_err();
    assert!(matches!(
        early.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut
    ));
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    // Flush sends them, and Sync ends the exchange.
    socket.write_all(&message(b"H", b"")).unwrap();
    let mut first = [0; 5];
    socket.read_exact(&mut first).unwrap();
    assert_eq!(first, *b"1\0\0\0\x04");
    let answers = exchange(&mut socket, &message(b"S", b""));
    let kinds: String = answers.iter().map(|(kind, _)| kind).collect();
    assert_eq!(kinds, "2TDC");
}

#[test]
fn a_prepared_copy_is_answered_before_the_rows() {
    let server = Server::start("prepared-copy");
    let mut client = server.connect();
    query(&mut client, "CREATE TABLE t (id BIGINT PRIMARY KEY)");
    let mut socket = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    exchange(
        &mut socket,
        &message(b"", b"\0\x03\0\0user\0me\0database\0postgres\0\0"),
    );
    // As rust-postgres does it: Sync comes before the rows, and is ignored.
    let begin = [
        message(b"P", b"\0COPY t FROM STDIN\0\0\0"),
        message(b"B", b"\0\0\0\0\0\0\0\0"),
        message(b"E", b"\0\0\0\0\0"),
        message(b"S", b""),
    ]
    .concat();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    socket.write_all(&begin).unwrap();
    // Parse and Bind are complete, and then the rows may come.
    let mut answer = [0; 11];
    socket.read_exact(&mut answer).unwrap();
    assert_eq!(answer, *b"1\0\0\0\x042\0\0\0\x04G");
}

#[test]
fn many_clients_get_different_numbers() {
    let server = Server::start("numbers");
    let mut client = server.connect();
    let create = "CREATE TABLE t (id BIGSERIAL PRIMARY KEY, client BIGINT); CREATE TABLE logs (client BIGINT)";
    client.batch_execute(create).unwrap();
    let mut numbers: Vec<i64> = std::thread::scope(|scope| {
        let threads = (0..8_i64).map(|id| {
            let mut client = server.connect();
            scope.spawn(move || {
                let insert = client.prepare("INSERT INTO t (client) VALUES ($1) RETURNING id");
                let insert = insert.unwrap();
                let numbers = (0..50).map(|_| {
                    let log = client.execute("INSERT INTO logs VALUES ($1)", &[&id]);
                    assert_eq!(log.unwrap(), 1);
                    client
                        .query_one(&insert, &[&id])
                        .unwrap()
                        .get::<_, i64>("id")
                });
                numbers.collect::<Vec<_>>()
            })
        });
        let threads: Vec<_> = threads.collect();
        let numbers = threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap());
        numbers.collect()
    });
    numbers.sort_unstable();
    assert_eq!(numbers, (1..=400).collect::<Vec<_>>());
    assert_eq!(query(&mut client, "SELECT COUNT(*) FROM logs"), "400 (1)");
}

/// The client has no type for decimal numbers, so this reads the bytes.
#[derive(Debug)]
struct Numeric(Vec<u8>);

impl<'a> FromSql<'a> for Numeric {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(Self(raw.to_vec()))
    }

    fn accepts(found: &Type) -> bool {
        *found == Type::NUMERIC
    }
}

impl ToSql for Numeric {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        out.extend_from_slice(&self.0);
        Ok(IsNull::No)
    }

    fn accepts(found: &Type) -> bool {
        *found == Type::NUMERIC
    }

    to_sql_checked!();
}

#[test]
fn times_are_sent_like_in_postgres() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let server = Server::start("time");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, at TIMESTAMP DEFAULT CURRENT_TIMESTAMP)",
    );
    let insert = client.prepare("INSERT INTO t VALUES ($1, $2)").unwrap();
    assert_eq!(insert.params(), [Type::INT8, Type::TIMESTAMP]);
    let time = UNIX_EPOCH + Duration::from_micros(951_782_400_000_001);
    client.execute(&insert, &[&1_i64, &time]).unwrap();
    assert!(query(&mut client, "SELECT at FROM t").starts_with("2000-02-29 00:00:00.000001"));
    let find = "SELECT at FROM t WHERE at = $1";
    let row = client.query_one(find, &[&time]).unwrap();
    assert_eq!(row.get::<_, SystemTime>(0), time);
    let with_zone = client
        .prepare_typed("SELECT id FROM t WHERE at = $1", &[Type::TIMESTAMPTZ])
        .unwrap();
    assert_eq!(client.query(&with_zone, &[&time]).unwrap().len(), 1);
    client
        .execute("INSERT INTO t (id) VALUES (2)", &[])
        .unwrap();
    let row = client
        .query_one("SELECT at FROM t WHERE id = 2", &[])
        .unwrap();
    let age = row.get::<_, SystemTime>(0).elapsed().unwrap();
    assert!(age < Duration::from_secs(60));
    assert_eq!(
        error(&mut client, "SELECT id FROM t WHERE at = 'soon'"),
        SqlState::INVALID_TEXT_REPRESENTATION
    );
}

#[test]
fn times_with_a_zone_have_their_own_type() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let server = Server::start("zone");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id BIGSERIAL PRIMARY KEY, at TIMESTAMPTZ DEFAULT now())",
    );
    let insert = client.prepare("INSERT INTO t (at) VALUES ($1)").unwrap();
    assert_eq!(insert.params(), [Type::TIMESTAMPTZ]);
    let time = UNIX_EPOCH + Duration::from_micros(951_782_400_500_000);
    client.execute(&insert, &[&time]).unwrap();
    let row = client.query_one("SELECT at FROM t WHERE at = $1", &[&time]);
    let row = row.unwrap();
    assert_eq!(row.columns()[0].type_(), &Type::TIMESTAMPTZ);
    assert_eq!(row.get::<_, SystemTime>(0), time);
    assert_eq!(
        copy(
            &mut client,
            "COPY t FROM STDIN",
            "5\t2024-01-01 03:00:00+07\n"
        )
        .unwrap(),
        1
    );
    assert_eq!(
        query(&mut client, "SELECT at FROM t ORDER BY id"),
        "2000-02-29 00:00:00.5+00 2023-12-31 20:00:00+00 (2)"
    );
    let set = client.prepare("SELECT setval('t_id_seq', 20)").unwrap();
    assert_eq!(set.columns()[0].type_(), &Type::INT8);
    assert_eq!(client.query_one(&set, &[]).unwrap().get::<_, i64>(0), 20);
    assert_eq!(
        query(&mut client, "INSERT INTO t (at) VALUES (NULL) RETURNING id"),
        "21 (1)"
    );
}

#[test]
fn old_dumps_can_be_read() {
    let server = Server::start("dump");
    let mut client = server.connect();
    // The parts of the Northwind example database that are special.
    query(
        &mut client,
        r"SET check_function_bodies = false;
          SET default_tablespace = '';
          SET default_with_oids = false;
          CREATE TABLE orders (
              order_id smallint NOT NULL, order_date date, customer_id character varying(5)
          );
          CREATE TABLE customers (customer_id character varying(5) NOT NULL, picture bytea);
          INSERT INTO orders VALUES (2, '1996-07-04', 'VINET');
          INSERT INTO orders VALUES (1, '1996-07-05', NULL);
          INSERT INTO customers VALUES ('VINET', '\x');
          ALTER TABLE ONLY orders ADD CONSTRAINT pk_orders PRIMARY KEY (order_id);
          ALTER TABLE ONLY customers ADD CONSTRAINT pk_customers PRIMARY KEY (customer_id);
          ALTER TABLE ONLY orders
              ADD CONSTRAINT fk FOREIGN KEY (customer_id) REFERENCES customers;",
    );
    let find = client
        .prepare("SELECT order_id, order_date FROM orders WHERE order_date < $1")
        .unwrap();
    assert_eq!(find.params(), [Type::DATE]);
    assert_eq!(find.columns()[1].type_(), &Type::DATE);
    assert_eq!(
        error(&mut client, "INSERT INTO orders VALUES (3, NULL, 'NOBOD')"),
        SqlState::FOREIGN_KEY_VIOLATION
    );
    assert_eq!(
        error(
            &mut client,
            "ALTER TABLE orders ADD UNIQUE (order_id), ADD PRIMARY KEY (order_date)"
        ),
        SqlState::INVALID_TABLE_DEFINITION
    );
}

/// Sends rows with COPY, and returns how many were added.
fn copy(client: &mut Client, sql: &str, rows: &str) -> Result<u64, postgres::Error> {
    let mut writer = client.copy_in(sql)?;
    writer.write_all(rows.as_bytes()).unwrap();
    writer.finish()
}

#[test]
fn pg_dump_files_can_be_read() {
    let server = Server::start("pg_dump");
    let mut client = server.connect();
    query(
        &mut client,
        "SELECT pg_catalog.set_config('search_path', '', false);
         CREATE TABLE public.b (id integer NOT NULL, a integer, t text);
         ALTER TABLE public.b OWNER TO postgres;
         CREATE TABLE public.a (id integer NOT NULL);
         ALTER TABLE public.a OWNER TO postgres;",
    );
    let rows = "1\t\\N\tone\\ntwo\n2\t7\t\n";
    assert_eq!(
        copy(&mut client, "COPY public.b (id, a, t) FROM stdin;", rows).unwrap(),
        2
    );
    assert_eq!(
        copy(&mut client, "COPY public.a (id) FROM stdin", "7\n").unwrap(),
        1
    );
    query(
        &mut client,
        "ALTER TABLE ONLY public.b ADD CONSTRAINT b_pkey PRIMARY KEY (id);
         ALTER TABLE ONLY public.a ADD CONSTRAINT a_pkey PRIMARY KEY (id);
         CREATE INDEX b_t ON public.b USING btree (t);
         ALTER TABLE ONLY public.b
             ADD CONSTRAINT b_a_fkey FOREIGN KEY (a) REFERENCES public.a(id);",
    );
    let rows = client
        .query("SELECT id, a, t FROM b ORDER BY id", &[])
        .unwrap();
    let rows: Vec<(i32, Option<i32>, String)> = rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    assert_eq!(
        rows,
        [(1, None, "one\ntwo".into()), (2, Some(7), "".into())]
    );
}

#[test]
fn copy_adds_rows_to_a_time_series() {
    let server = Server::start("copy_series");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TIMESERIES TABLE readings (
             device BIGINT, time TIMESTAMPTZ, temp REAL, note TEXT, SERIES (device, time)
         )",
    );
    // More than a seal has, so that most of them are in blocks after it. Ten devices, with
    // a reading from each every second.
    let count = 130_000;
    let mut rows = String::new();
    for row in 0..count {
        let (minute, second) = (row / 10 / 60 % 60, row / 10 % 60);
        let hour = row / 10 / 3600;
        let note = if row % 7 == 0 {
            "\\N".to_owned()
        } else {
            format!("n{row}")
        };
        rows += &format!(
            "{}\t2024-08-15 {hour:02}:{minute:02}:{second:02}+00\t{}.5\t{note}\n",
            row % 10,
            row % 40
        );
    }
    assert_eq!(
        copy(&mut client, "COPY readings FROM STDIN", &rows).unwrap(),
        count
    );
    assert_eq!(
        query(
            &mut client,
            "SELECT count(*), count(note), sum(temp), min(time), max(time) FROM readings"
        ),
        "130000|111428|2600000|2024-08-15 00:00:00+00|2024-08-15 03:36:39+00 (1)"
    );
    assert_eq!(
        query(
            &mut client,
            "SELECT DISTINCT ON (device) device, temp, note FROM readings
             WHERE device >= 8 ORDER BY device, time DESC"
        ),
        "8|38.5|n129998 9|39.5|n129999 (2)"
    );
    assert_eq!(
        query(
            &mut client,
            "SELECT count(*), max(note) FROM readings
             WHERE device = 3 AND time >= '2024-08-15 03:00:00+00' AND temp > 20"
        ),
        "1100|n129993 (1)"
    );
    // Only some columns: the time is the current one. And a row that is wrong adds nothing.
    assert_eq!(
        copy(
            &mut client,
            "COPY readings (device, temp) FROM STDIN",
            "77\t1.5\n"
        )
        .unwrap(),
        1
    );
    assert_eq!(
        query(
            &mut client,
            "SELECT count(*) FROM readings WHERE device = 77 AND time > '2025-01-01'"
        ),
        "1 (1)"
    );
    let error = copy(
        &mut client,
        "COPY readings FROM STDIN",
        "5\t2024-08-16\t1\tx\n5\tnever\t1\tx\n",
    );
    assert_eq!(
        error.unwrap_err().code(),
        Some(&SqlState::INVALID_TEXT_REPRESENTATION)
    );
    assert_eq!(
        query(&mut client, "SELECT count(*) FROM readings"),
        "130001 (1)"
    );
}

#[test]
fn a_failed_copy_adds_nothing() {
    let server = Server::start("copy");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, a BIGINT)",
    );
    for (rows, state) in [
        ("1\t1\n2\n", SqlState::BAD_COPY_FILE_FORMAT),
        ("1\t1\n2\tx\n", SqlState::INVALID_TEXT_REPRESENTATION),
        ("1\t1\n1\t2\n", SqlState::UNIQUE_VIOLATION),
    ] {
        let error = copy(&mut client, "COPY t FROM STDIN", rows).unwrap_err();
        assert_eq!(error.code(), Some(&state), "{rows:?}");
        assert_eq!(query(&mut client, "SELECT count(*) FROM t"), "0 (1)");
    }
    // The client stops without the end.
    let mut writer = client.copy_in("COPY t FROM STDIN").unwrap();
    writer.write_all(b"1\t1\n").unwrap();
    drop(writer);
    assert_eq!(query(&mut client, "SELECT count(*) FROM t"), "0 (1)");
    for sql in [
        "SELECT 1; COPY t FROM STDIN",
        "COPY t TO STDOUT",
        "COPY t FROM '/etc/passwd'",
        "COPY t FROM PROGRAM 'ls'",
    ] {
        assert_eq!(
            error(&mut client, sql),
            SqlState::FEATURE_NOT_SUPPORTED,
            "{sql}"
        );
    }

    let mut transaction = client.transaction().unwrap();
    let mut writer = transaction.copy_in("COPY t FROM STDIN").unwrap();
    // In pieces that do not end where a row ends.
    for piece in ["1\t", "1\n2", "\t2\n"] {
        writer.write_all(piece.as_bytes()).unwrap();
        writer.flush().unwrap();
    }
    assert_eq!(writer.finish().unwrap(), 2);
    transaction.rollback().unwrap();
    assert_eq!(query(&mut client, "SELECT count(*) FROM t"), "0 (1)");

    let mut transaction = client.transaction().unwrap();
    let writer = transaction.copy_in("COPY t FROM STDIN");
    let mut writer = writer.unwrap();
    writer.write_all(b"x\n").unwrap();
    writer.finish().unwrap_err();
    let failed = transaction.query("SELECT 1", &[]).unwrap_err();
    assert_eq!(failed.code(), Some(&SqlState::IN_FAILED_SQL_TRANSACTION));
    transaction.rollback().unwrap();
}

#[test]
fn a_slow_copy_blocks_nobody() {
    let server = Server::start("slow_copy");
    let (mut one, mut other) = (server.connect(), server.connect());
    query(&mut one, "CREATE TABLE t (id BIGINT PRIMARY KEY)");
    let mut writer = one.copy_in("COPY t FROM STDIN").unwrap();
    writer.write_all(b"1\n").unwrap();
    writer.flush().unwrap();
    query(&mut other, "INSERT INTO t VALUES (2)");
    assert_eq!(writer.finish().unwrap(), 1);
    assert_eq!(query(&mut other, "SELECT count(*) FROM t"), "2 (1)");
}

#[test]
fn char_columns_have_their_own_type() {
    let server = Server::start("char");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, c CHAR(4))",
    );
    let insert = client.prepare("INSERT INTO t VALUES ($1, $2)").unwrap();
    assert_eq!(insert.params(), [Type::INT8, Type::BPCHAR]);
    client.execute(&insert, &[&1_i64, &"ab  "]).unwrap();
    let find = client
        .prepare("SELECT c FROM t WHERE c = $1 AND c IN ('x', $1)")
        .unwrap();
    assert_eq!(find.params(), [Type::BPCHAR]);
    assert_eq!(find.columns()[0].type_(), &Type::BPCHAR);
    for text in ["ab", "ab ", "ab      "] {
        let row = client.query_one(&find, &[&text]).unwrap();
        assert_eq!(row.get::<_, String>(0), "ab", "{text:?}");
    }
}

#[test]
fn decimal_numbers_are_sent_like_in_postgres() {
    let server = Server::start("decimal");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE item (id BIGINT PRIMARY KEY, price DECIMAL(12, 2))",
    );
    let insert = client.prepare("INSERT INTO item VALUES ($1, $2)").unwrap();
    assert_eq!(insert.params(), [Type::INT8, Type::NUMERIC]);
    // -12345.60 has the groups 1, 2345 and 6000. The first one counts 10000.
    let groups = [3, 1, 0x4000, 2, 1, 2345, 6000_u16];
    let price = Numeric(
        groups
            .iter()
            .flat_map(|group| group.to_be_bytes())
            .collect(),
    );
    client.execute(&insert, &[&1_i64, &price]).unwrap();
    let shown = query(&mut client, "SELECT price, price * 2 FROM item");
    assert!(shown.starts_with("-12345.60|-24691.20"), "{shown}");
    let row = client
        .query_one("SELECT price FROM item WHERE price = $1", &[&price])
        .unwrap();
    assert_eq!(row.get::<_, Numeric>(0).0, price.0);
    let too_large = "INSERT INTO item VALUES (2, 10000000000)";
    assert_eq!(
        error(&mut client, too_large),
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE
    );
}

#[test]
fn prepared_statements_notice_new_columns() {
    let server = Server::start("new-columns");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id BIGINT PRIMARY KEY); INSERT INTO t VALUES (1)",
    );
    let all = client.prepare("SELECT * FROM t").unwrap();
    let one = client.prepare("SELECT id FROM t").unwrap();
    query(
        &mut client,
        "ALTER TABLE t ADD COLUMN name TEXT DEFAULT 'x'",
    );
    assert_eq!(query(&mut client, "SELECT * FROM t"), "1|x (1)");
    // Like PostgreSQL: "cached plan must not change result type".
    let changed = client.query(&all, &[]).unwrap_err();
    assert_eq!(changed.code(), Some(&SqlState::FEATURE_NOT_SUPPORTED));
    let rows = client.query(&one, &[]).unwrap();
    assert_eq!(rows[0].get::<_, i64>(0), 1);
    let again = client.prepare("SELECT * FROM t").unwrap();
    let rows = client.query(&again, &[]).unwrap();
    assert_eq!(rows[0].get::<_, &str>(1), "x");
    let twice = error(&mut client, "ALTER TABLE t ADD name INT");
    assert_eq!(twice, SqlState::DUPLICATE_COLUMN);
}

#[test]
fn integers_are_sent_with_the_size_of_their_column() {
    let server = Server::start("sizes");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id SERIAL PRIMARY KEY, s SMALLINT, b BIGINT)",
    );
    let insert = client
        .prepare("INSERT INTO t VALUES ($1, $2, $3) RETURNING *")
        .unwrap();
    assert_eq!(insert.params(), [Type::INT4, Type::INT2, Type::INT8]);
    let row = client.query_one(&insert, &[&-7_i32, &i16::MIN, &i64::MAX]);
    let row = row.unwrap();
    let values: (i32, i16, i64) = (row.get(0), row.get(1), row.get(2));
    assert_eq!(values, (-7, i16::MIN, i64::MAX));
    let row = client.query_one("SELECT 1, count(*), coalesce(max(id), 0) FROM t", &[]);
    let row = row.unwrap();
    let values: (i32, i64, i32) = (row.get(0), row.get(1), row.get(2));
    assert_eq!(values, (1, 1, -7));
    let state = error(&mut client, "INSERT INTO t (s) VALUES (40000)");
    assert_eq!(state, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
}

#[test]
fn uuids_have_their_own_type() {
    #[derive(Debug, PartialEq)]
    struct Id([u8; 16]);

    impl ToSql for Id {
        fn to_sql(
            &self,
            _: &Type,
            out: &mut BytesMut,
        ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
            out.extend_from_slice(&self.0);
            Ok(IsNull::No)
        }
        fn accepts(found: &Type) -> bool {
            *found == Type::UUID
        }
        to_sql_checked!();
    }
    impl<'a> FromSql<'a> for Id {
        fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
            Ok(Self(raw.try_into()?))
        }
        fn accepts(found: &Type) -> bool {
            *found == Type::UUID
        }
    }

    let server = Server::start("uuid");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id UUID DEFAULT gen_random_uuid() PRIMARY KEY, n INT)",
    );
    client
        .execute("INSERT INTO t VALUES ($1, 1)", &[&Id([7; 16])])
        .unwrap();
    let row = client.query_one("SELECT id FROM t WHERE id = $1", &[&Id([7; 16])]);
    assert_eq!(row.unwrap().get::<_, Id>(0), Id([7; 16]));
    assert_eq!(
        query(&mut client, "SELECT id FROM t"),
        "07070707-0707-0707-0707-070707070707 (1)"
    );
}

#[test]
fn json_has_its_own_types() {
    /// The bytes as they are sent.
    #[derive(Debug, PartialEq)]
    struct Raw(Vec<u8>);

    impl ToSql for Raw {
        fn to_sql(
            &self,
            _: &Type,
            out: &mut BytesMut,
        ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
            out.extend_from_slice(&self.0);
            Ok(IsNull::No)
        }
        fn accepts(found: &Type) -> bool {
            matches!(*found, Type::JSON | Type::JSONB)
        }
        to_sql_checked!();
    }
    impl<'a> FromSql<'a> for Raw {
        fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
            Ok(Self(raw.to_vec()))
        }
        fn accepts(found: &Type) -> bool {
            matches!(*found, Type::JSON | Type::JSONB)
        }
    }

    let server = Server::start("json");
    let mut client = server.connect();
    query(
        &mut client,
        "CREATE TABLE t (id INT PRIMARY KEY, b JSONB, j JSON)",
    );
    let raw = |bytes: &[u8]| Raw(bytes.to_vec());
    let insert = "INSERT INTO t VALUES (1, $1, $2) RETURNING b, j, b ->> 'b'";
    let row = client.query_one(insert, &[&raw(b"\x01{\"b\":1,\"a\":[]}"), &raw(b"{ }")]);
    let row = row.unwrap();
    assert_eq!(row.columns()[0].type_(), &Type::JSONB);
    assert_eq!(row.columns()[1].type_(), &Type::JSON);
    assert_eq!(row.get::<_, Raw>(0), raw(b"\x01{\"a\": [], \"b\": 1}"));
    assert_eq!(row.get::<_, Raw>(1), raw(b"{ }"));
    assert_eq!(row.get::<_, String>(2), "1");
    assert_eq!(
        query(&mut client, "SELECT b, j FROM t"),
        r#"{"a": [], "b": 1}|{ } (1)"#
    );
    assert!(
        client
            .query_one(insert, &[&raw(b"\x02{}"), &raw(b"{}")])
            .is_err()
    );
    let state = error(&mut client, "INSERT INTO t VALUES (2, '{')");
    assert_eq!(state, SqlState::INVALID_TEXT_REPRESENTATION);
}

#[test]
fn a_savepoint_undoes_a_mistake_and_the_transaction_goes_on() {
    let server = Server::start("savepoints");
    let mut client = server.connect();
    query(&mut client, "CREATE TABLE t (id BIGINT PRIMARY KEY)");
    // The postgres crate makes a nested transaction with SAVEPOINT.
    let mut outer = client.transaction().unwrap();
    outer
        .execute("INSERT INTO t VALUES ($1)", &[&1_i64])
        .unwrap();
    let mut inner = outer.transaction().unwrap();
    inner
        .execute("INSERT INTO t VALUES ($1)", &[&2_i64])
        .unwrap();
    let found = inner
        .execute("INSERT INTO t VALUES ($1)", &[&1_i64])
        .unwrap_err();
    assert_eq!(found.code(), Some(&SqlState::UNIQUE_VIOLATION));
    // Without the savepoint, this would end the transaction.
    inner.rollback().unwrap();
    outer
        .execute("INSERT INTO t VALUES ($1)", &[&3_i64])
        .unwrap();
    outer.commit().unwrap();
    assert_eq!(
        query(&mut client, "SELECT id FROM t ORDER BY id"),
        "1 3 (2)"
    );

    // The same with plain statements.
    client.batch_execute("BEGIN; SAVEPOINT a").unwrap();
    client.batch_execute("INSERT INTO t VALUES (4)").unwrap();
    client.batch_execute("SELECT 1 / 0").unwrap_err();
    let failed = client.batch_execute("SELECT 1").unwrap_err();
    assert_eq!(failed.code(), Some(&SqlState::IN_FAILED_SQL_TRANSACTION));
    client.batch_execute("ROLLBACK TO SAVEPOINT a").unwrap();
    client
        .batch_execute("INSERT INTO t VALUES (5); RELEASE a; COMMIT")
        .unwrap();
    assert_eq!(
        query(&mut client, "SELECT id FROM t ORDER BY id"),
        "1 3 5 (3)"
    );
    let outside = client.batch_execute("SAVEPOINT a").unwrap_err();
    assert_eq!(outside.code(), Some(&SqlState::NO_ACTIVE_SQL_TRANSACTION));
}

/// A server with a table whose trigger says something, or refuses the row.
fn with_a_trigger(name: &str) -> Server {
    let server = Server::start(name);
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, a TEXT);
        CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF NEW.id < 0 THEN
                RAISE EXCEPTION 'no % here', NEW.id
                    USING ERRCODE = 'AB123', DETAIL = 'it is negative', HINT = 'try 1';
            END IF;
            RAISE NOTICE 'row %', NEW.id USING HINT = 'a hint';
            RAISE WARNING 'careful';
            RAISE LOG 'only for the server';
            NEW.a := upper(NEW.a);
            RETURN NEW;
        END $$;
        CREATE TRIGGER t_f BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();";
    // One statement after the other, as a query with several is one transaction.
    server.connect().batch_execute(sql).unwrap();
    server
}

#[test]
fn clients_get_what_triggers_say() {
    let server = with_a_trigger("notices");
    let (sender, notices) = std::sync::mpsc::channel();
    let mut client = postgres::Config::new()
        .host("127.0.0.1")
        .port(server.port)
        .user("anyone")
        .dbname("postgres")
        .notice_callback(move |notice| {
            let hint = notice.hint().unwrap_or_default();
            let text = format!("{} {} {hint}", notice.severity(), notice.message());
            sender.send(text).unwrap();
        })
        .connect(NoTls)
        .unwrap();
    let said = || notices.try_iter().collect::<Vec<_>>();

    // With parameters, as one query, and from COPY.
    let insert = "INSERT INTO t VALUES ($1, $2)";
    client.execute(insert, &[&1_i32, &"a"]).unwrap();
    assert_eq!(said(), ["NOTICE row 1 a hint", "WARNING careful "]);
    let two = "INSERT INTO t VALUES (2, 'b'); INSERT INTO t VALUES (3, 'c')";
    client.batch_execute(two).unwrap();
    assert_eq!(said().len(), 4);
    let mut writer = client.copy_in("COPY t FROM STDIN").unwrap();
    writer.write_all(b"4\td\n").unwrap();
    assert_eq!(writer.finish().unwrap(), 1);
    assert_eq!(said(), ["NOTICE row 4 a hint", "WARNING careful "]);
    let row = client.query_one("SELECT string_agg(a, '' ORDER BY id) FROM t", &[]);
    assert_eq!(row.unwrap().get::<_, String>(0), "ABCD");

    // Also before an error.
    let rows = "INSERT INTO t VALUES (5, 'e'), (-6, 'f')";
    let error = client.batch_execute(rows).unwrap_err();
    let error = error.as_db_error().unwrap();
    assert_eq!(error.code().code(), "AB123");
    assert_eq!(error.message(), "no -6 here");
    assert_eq!(error.detail(), Some("it is negative"));
    assert_eq!(error.hint(), Some("try 1"));
    assert_eq!(said().len(), 2);

    client
        .batch_execute("SET client_min_messages = warning")
        .unwrap();
    client.execute(insert, &[&7_i32, &"g"]).unwrap();
    assert_eq!(said(), ["WARNING careful "]);
}

#[test]
fn an_error_of_a_trigger_in_copy_has_its_code() {
    let server = with_a_trigger("trigger-copy");
    let mut client = server.connect();
    let mut writer = client.copy_in("COPY t FROM STDIN").unwrap();
    writer.write_all(b"1\ta\n-2\tb\n").unwrap();
    let error = writer.finish().unwrap_err();
    let error = error.as_db_error().unwrap();
    assert_eq!(error.code().code(), "AB123");
    assert_eq!(error.message(), "line 2: no -2 here");
    assert_eq!(error.hint(), Some("try 1"));
    assert_eq!(client.query("SELECT * FROM t", &[]).unwrap().len(), 0);
}

/// Each trigger needs more stack than a thread of the runtime has for many of them.
#[test]
fn a_trigger_that_runs_itself_ends_with_an_error() {
    let server = with_a_trigger("recursion");
    let mut client = server.connect();
    let sql = "CREATE FUNCTION again() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN INSERT INTO t VALUES (NEW.id + 1, 'x'); RETURN NULL; END $$;
        CREATE TRIGGER again AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION again();";
    client.batch_execute(sql).unwrap();
    let error = client
        .execute("INSERT INTO t VALUES (1, 'x')", &[])
        .unwrap_err();
    assert_eq!(error.code().unwrap().code(), "54001");
    assert_eq!(client.query("SELECT * FROM t", &[]).unwrap().len(), 0);
}

/// It would take minutes, and all it needs is in memory, so it never waits.
const SLOW: &str = "SELECT count(*) FROM many x JOIN many y ON x.same = y.same";

fn with_many_rows(name: &str) -> Server {
    let server = Server::start(name);
    let sql = "CREATE TABLE many (id INTEGER PRIMARY KEY, same INTEGER);
         INSERT INTO many SELECT i, 1 FROM generate_series(1, 50000) AS g(i)";
    server.connect().batch_execute(sql).unwrap();
    server
}

/// Waits until a client runs a statement that begins with `start`, and returns its number.
fn running(client: &mut Client, start: &str) -> i32 {
    let sql = "SELECT pid FROM pg_stat_activity
         WHERE state = 'active' AND query LIKE $1 || '%' AND pid <> pg_backend_pid()";
    for _ in 0..1000 {
        if let Some(row) = client.query_opt(sql, &[&start]).unwrap() {
            return row.get(0);
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("{start} does not run");
}

fn message_of(error: &postgres::Error) -> (&str, &str) {
    let error = error.as_db_error().unwrap_or_else(|| panic!("{error}"));
    (error.code().code(), error.message())
}

const BY_REQUEST: (&str, &str) = ("57014", "canceling statement due to user request");
const BY_TIMEOUT: (&str, &str) = ("57014", "canceling statement due to statement timeout");

/// What Ctrl-C in psql does.
#[test]
fn a_client_can_stop_its_statement() {
    let server = with_many_rows("cancel");
    let mut client = server.connect();
    let mut other = server.connect();
    let token = client.cancel_token();
    // Without a statement, it does nothing to the next one.
    token.cancel_query(NoTls).unwrap();
    // The library does not wait until the server has read it.
    thread::sleep(Duration::from_millis(200));
    assert_eq!(query(&mut client, "SELECT 1"), "1 (1)");
    let busy = thread::spawn(move || {
        client.batch_execute("BEGIN").unwrap();
        let prepared = client.query(SLOW, &[]).unwrap_err();
        client.batch_execute("ROLLBACK; BEGIN").unwrap();
        let simple = client.simple_query(SLOW).unwrap_err();
        (prepared, simple, client)
    });
    for _ in 0..2 {
        running(&mut other, SLOW);
        token.cancel_query(NoTls).unwrap();
        // Until the first one has ended.
        thread::sleep(Duration::from_millis(300));
    }
    let (prepared, simple, mut client) = busy.join().unwrap();
    assert_eq!(message_of(&prepared), BY_REQUEST);
    assert_eq!(message_of(&simple), BY_REQUEST);
    assert_eq!(error(&mut client, "SELECT 1").code(), "25P02");
    client.batch_execute("ROLLBACK").unwrap();
    assert_eq!(query(&mut client, "SELECT count(*) FROM many"), "50000 (1)");
}

/// Someone who guesses the number of a client cannot stop it.
#[test]
fn a_cancel_needs_the_key() {
    let server = with_many_rows("cancel-key");
    let mut client = server.connect();
    let mut other = server.connect();
    client
        .batch_execute("SET statement_timeout = 1000")
        .unwrap();
    let busy = thread::spawn(move || client.query(SLOW, &[]).unwrap_err());
    let pid = running(&mut other, SLOW);
    let mut socket = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    let request = [16, 80_877_102, pid, 12345].map(i32::to_be_bytes);
    socket.write_all(&request.concat()).unwrap();
    // The server closes it, so it has been read.
    let _ = socket.read_to_end(&mut Vec::new());
    assert_eq!(message_of(&busy.join().unwrap()), BY_TIMEOUT);
}

#[test]
fn functions_stop_and_end_others() {
    let server = with_many_rows("cancel-sql");
    let mut client = server.connect();
    let mut other = server.connect();
    let busy = thread::spawn(move || (client.query(SLOW, &[]).unwrap_err(), client));
    let pid = running(&mut other, SLOW);
    // Neither of these calls it, although its value could be known before there are rows.
    let end = format!("SELECT pg_terminate_backend({pid})");
    other.batch_execute(&format!("EXPLAIN {end}")).unwrap();
    assert_eq!(query(&mut other, &format!("{end} WHERE 1 = 2")), "(0)");
    assert_eq!(running(&mut other, SLOW), pid);
    let cancel = other.prepare("SELECT pg_cancel_backend($1)").unwrap();
    assert!(other.query_one(&cancel, &[&pid]).unwrap().get::<_, bool>(0));
    let (stopped, mut client) = busy.join().unwrap();
    assert_eq!(message_of(&stopped), BY_REQUEST);
    assert_eq!(query(&mut client, "SELECT 1"), "1 (1)");
    let busy = thread::spawn(move || {
        let is_ended = client.query(SLOW, &[]).is_err();
        (is_ended, client.simple_query("SELECT 1").is_err())
    });
    running(&mut other, SLOW);
    let end = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
         WHERE pid <> pg_backend_pid() AND state = 'active'";
    assert_eq!(query(&mut other, end), "t (1)");
    assert_eq!(busy.join().unwrap(), (true, true));
    let gone = format!("SELECT pg_cancel_backend({pid}), pg_terminate_backend({pid})");
    assert_eq!(query(&mut other, &gone), "f|f (1)");
}

#[test]
fn statements_have_a_time_limit() {
    let server = with_many_rows("timeout");
    let mut client = server.connect();
    client
        .batch_execute("SET statement_timeout = '200ms'")
        .unwrap();
    assert_eq!(query(&mut client, "SHOW statement_timeout"), "200ms (1)");
    let begun = Instant::now();
    assert_eq!(
        message_of(&client.query(SLOW, &[]).unwrap_err()),
        BY_TIMEOUT
    );
    let took = begun.elapsed();
    assert!(took >= Duration::from_millis(200), "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    // The limit is for each statement, and one that waits also has it.
    assert_eq!(query(&mut client, "SELECT 1"), "1 (1)");
    let mut other = server.connect();
    other.batch_execute("SELECT pg_advisory_lock(1)").unwrap();
    let waits = client.batch_execute("SELECT pg_advisory_lock(1)");
    assert_eq!(message_of(&waits.unwrap_err()), BY_TIMEOUT);
    client
        .batch_execute("SET statement_timeout = DEFAULT")
        .unwrap();
    assert_eq!(query(&mut client, "SHOW statement_timeout"), "0 (1)");
}

#[test]
fn a_take_waits_for_a_message() {
    let server = Server::start("take_wait");
    let mut client = server.connect();
    query(&mut client, "CREATE QUEUE TABLE jobs (body TEXT)");
    // Nothing comes: it ends with no rows when the time is over.
    let start = Instant::now();
    assert_eq!(query(&mut client, "TAKE 1 FROM jobs WAIT 1 SECONDS"), "(0)");
    assert!(start.elapsed() >= Duration::from_secs(1));
    // A message of another client ends the wait, also for a prepared statement.
    thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let mut client = server.connect();
            let start = Instant::now();
            let taken = client
                .query("TAKE 1 FROM jobs WAIT 60 SECONDS", &[])
                .unwrap();
            let body: String = taken[0].get("body");
            let receipt: String = taken[0].get("receipt");
            let delete = "DELETE FROM jobs WHERE receipt = $1";
            assert_eq!(client.execute(delete, &[&receipt]).unwrap(), 1);
            (body, start.elapsed())
        });
        thread::sleep(Duration::from_millis(300));
        query(&mut client, "INSERT INTO jobs (body) VALUES ('hello')");
        let (body, time) = waiter.join().unwrap();
        assert_eq!(body, "hello");
        assert!(time < Duration::from_secs(20), "{time:?}");
    });
    assert_eq!(query(&mut client, "SELECT count(*) FROM jobs"), "0 (1)");
    // Not in a transaction, which sees the queue as it was when it began.
    query(&mut client, "BEGIN");
    let code = error(&mut client, "TAKE 1 FROM jobs WAIT 5 SECONDS");
    assert_eq!(code, SqlState::SYNTAX_ERROR_OR_ACCESS_RULE_VIOLATION);
    query(&mut client, "ROLLBACK");
    // A time limit that is shorter than the wait ends it with an error.
    client
        .batch_execute("SET statement_timeout = '300ms'")
        .unwrap();
    let start = Instant::now();
    let code = error(&mut client, "TAKE 1 FROM jobs WAIT 30 SECONDS");
    assert_eq!(code, SqlState::QUERY_CANCELED);
    assert!(start.elapsed() < Duration::from_secs(20));
    client
        .batch_execute("SET statement_timeout = DEFAULT")
        .unwrap();
    // The connection works as before.
    query(&mut client, "INSERT INTO jobs (body) VALUES ('next')");
    let taken = query(&mut client, "TAKE 1 FROM jobs WAIT 5 SECONDS");
    assert!(
        taken.contains("|next|") && taken.ends_with("(1)"),
        "{taken}"
    );
}

#[test]
fn a_client_that_stops_waiting_takes_nothing() {
    let server = Server::start("take_leave");
    let mut client = server.connect();
    query(&mut client, "CREATE QUEUE TABLE jobs (body TEXT)");
    // One cancels its statement, and one closes its connection.
    let mut canceled = server.connect();
    let token = canceled.cancel_token();
    let mut socket = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    exchange(
        &mut socket,
        &message(b"", b"\0\x03\0\0user\0me\0database\0postgres\0\0"),
    );
    thread::scope(|scope| {
        let waiter = scope.spawn(|| error(&mut canceled, "TAKE 1 FROM jobs WAIT 60 SECONDS"));
        let take = message(b"Q", b"TAKE 1 FROM jobs WAIT 60 SECONDS\0");
        socket.write_all(&take).unwrap();
        thread::sleep(Duration::from_millis(300));
        token.cancel_query(NoTls).unwrap();
        assert_eq!(waiter.join().unwrap(), SqlState::QUERY_CANCELED);
        drop(socket);
    });
    thread::sleep(Duration::from_millis(300));
    query(
        &mut client,
        "INSERT INTO jobs (body) VALUES ('for someone who is there')",
    );
    thread::sleep(Duration::from_millis(500));
    // Nobody took it.
    assert_eq!(query(&mut client, "SELECT attempts FROM jobs"), "0 (1)");
    let taken = query(&mut client, "TAKE 1 FROM jobs WAIT 5 SECONDS");
    assert!(taken.ends_with("(1)"), "{taken}");
}
