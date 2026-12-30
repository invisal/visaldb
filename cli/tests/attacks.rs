//! Sends the real server what no honest client sends: random bytes, messages whose lengths lie,
//! values that are too short, rows of a COPY that are broken, SQL that means nothing, and
//! requests that are not HTTP.
//!
//! The server may answer with an error, or close the connection. What it must not do:
//!
//! - end, or panic in the thread of a client,
//! - keep a connection whose client is gone,
//! - take much memory because a length says so,
//! - stop serving honest clients, or change what they stored.
//!
//! One number, the seed, decides what is sent, so a failure can be repeated:
//!
//! ```text
//! VISALDB_ATTACK_SEED=7 cargo test --test attacks -- --nocapture
//! VISALDB_ATTACK_MINUTES=10 cargo test --release --test attacks for_long -- --ignored --nocapture
//! ```
//!
//! What it does not test: TLS, a client that sends slowly on purpose, and many connections at
//! once. An answer is not checked either, only that honest clients still get the right one.
//!
//! Only on Linux: the memory and the threads of the server are read from `/proc`.

#![cfg(target_os = "linux")]

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpStream},
    path::PathBuf,
    process::{Child, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use postgres::{Client, NoTls};

/// How long the server may take to close a connection whose client has sent everything.
const PATIENCE: Duration = Duration::from_secs(20);
/// The most memory that the server may ever have had. Without attacks it has about 40 MB.
const MOST_MEMORY_KB: u64 = 600_000;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }

    fn one_in(&mut self, count: usize) -> bool {
        self.below(count) == 0
    }

    fn pick<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len())]
    }

    fn bytes(&mut self, most: usize) -> Vec<u8> {
        let length = self.below(most + 1);
        (0..length).map(|_| self.next() as u8).collect()
    }
}

/// A running server with the admin pages, which is stopped at the end.
struct Server {
    process: Child,
    port: u16,
    admin: String,
    path: PathBuf,
    /// Who an honest client is, if the server has users.
    user: &'static str,
    /// Kept, so that the server can always write.
    _output: BufReader<ChildStdout>,
}

impl Server {
    fn start(name: &str) -> Self {
        Self::start_with(name, "", "user=anyone")
    }

    /// With more settings, and what an honest client connects with.
    fn start_with(name: &str, settings: &str, user: &'static str) -> Self {
        let name = format!("visaldb-attacks-{}-{name}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let config = format!(
            r#"{{ "listen": "127.0.0.1:0", "files": "data", {settings}
            "admin": {{ "listen": "127.0.0.1:0" }} }}"#
        );
        fs::write(path.join("config.json"), config).unwrap();
        let errors = fs::File::create(path.join("errors.txt")).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
        command.arg("serve").arg(path.join("config.json"));
        command.stdout(Stdio::piped()).stderr(errors);
        let mut process = command.spawn().unwrap();
        let mut output = BufReader::new(process.stdout.take().unwrap());
        let mut line = |start: &str| loop {
            let mut line = String::new();
            assert!(output.read_line(&mut line).unwrap() > 0, "no {start:?}");
            if let Some(rest) = line.trim().strip_prefix(start) {
                return rest.to_owned();
            }
        };
        let port = line("listening on ");
        let port = port.rsplit(':').next().unwrap().parse().unwrap();
        let admin = line("admin pages on ");
        let (_, admin) = admin.split_once("://").unwrap();
        let server = Self {
            process,
            port,
            admin: admin.to_owned(),
            path,
            user,
            _output: output,
        };
        let mut client = server.connect();
        let tables = "CREATE TABLE health (id BIGINT PRIMARY KEY, word TEXT);
            INSERT INTO health VALUES (1, 'one'), (2, 'two'), (3, 'three');
            CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT, word TEXT, at TIMESTAMP, j JSONB);
            INSERT INTO t VALUES (1, 10, 'a', '2026-01-01 00:00:00', '{\"k\": [1, 2]}'),
                (2, NULL, 'b', NULL, NULL), (3, 30, NULL, '2026-06-01 12:00:00', '7');
            CREATE INDEX t_n ON t (n)";
        client.batch_execute(tables).unwrap();
        // The one that the requests to the admin pages name. A request that is damaged can
        // become one that drops it, which the pages allow (see docs/lessons/053).
        client.batch_execute("CREATE DATABASE pages").unwrap();
        server
    }

    fn connect(&self) -> Client {
        let parameters = format!(
            "host=127.0.0.1 port={} {} dbname=postgres",
            self.port, self.user
        );
        Client::connect(&parameters, NoTls).unwrap()
    }

    /// A line of `/proc/<pid>/status`, as a number.
    fn status(&self, name: &str) -> u64 {
        let status = fs::read_to_string(format!("/proc/{}/status", self.process.id())).unwrap();
        let line = status.lines().find(|line| line.starts_with(name)).unwrap();
        let number = line.split_whitespace().nth(1).unwrap();
        number.parse().unwrap()
    }

    /// Fails if the server is not well. `sent` says what it got before.
    fn check(&mut self, sent: &str) {
        let ended = self.process.try_wait().unwrap();
        assert!(ended.is_none(), "the server ended with {ended:?} {sent}");
        let errors = fs::read_to_string(self.path.join("errors.txt")).unwrap();
        if let Some(panic) = errors.lines().find(|line| line.contains("panicked")) {
            let after = errors.split(panic).nth(1).unwrap_or_default();
            let after: Vec<_> = after.lines().take(4).collect();
            panic!("the server panicked {sent}: {panic}\n{}", after.join("\n"));
        }
        let mut client = self.connect();
        let rows = client
            .query("SELECT word FROM health ORDER BY id", &[])
            .unwrap();
        let words: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
        assert_eq!(words, ["one", "two", "three"], "{sent}");
        let memory = self.status("VmHWM:");
        assert!(memory < MOST_MEMORY_KB, "the server had {memory} kB {sent}");
    }

    /// Waits until the threads of the clients have ended.
    fn check_threads(&self, at_first: u64) {
        let start = Instant::now();
        loop {
            let threads = self.status("Threads:");
            if threads <= at_first + 2 {
                return;
            }
            assert!(
                start.elapsed() < PATIENCE,
                "{threads} threads are left, and there were {at_first}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        if !thread::panicking() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn message(kind: &[u8], content: &[u8]) -> Vec<u8> {
    let length = u32::try_from(content.len() + 4).unwrap().to_be_bytes();
    [kind, &length, content].concat()
}

fn startup() -> Vec<u8> {
    message(b"", b"\0\x03\0\0user\0anyone\0database\0postgres\0\0")
}

fn text(parts: &[&[u8]]) -> Vec<u8> {
    let mut all = Vec::new();
    for part in parts {
        all.extend_from_slice(part);
        all.push(0);
    }
    all
}

const WORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "JOIN",
    "LEFT JOIN",
    "ON",
    "USING",
    "AS",
    "AND",
    "OR",
    "NOT",
    "IN",
    "EXISTS",
    "BETWEEN",
    "LIKE",
    "IS NULL",
    "IS NOT NULL",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "UNION",
    "UNION ALL",
    "EXCEPT",
    "INTERSECT",
    "DISTINCT",
    "WITH",
    "RECURSIVE",
    "INSERT INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE FROM",
    "RETURNING",
    "ON CONFLICT",
    "DO UPDATE",
    "DO NOTHING",
    "CREATE TABLE",
    "CREATE INDEX",
    "DROP TABLE",
    "ALTER TABLE",
    "ADD COLUMN",
    "DROP COLUMN",
    "PRIMARY KEY",
    "REFERENCES",
    "UNIQUE",
    "DEFAULT",
    "CAST",
    "OVER",
    "PARTITION BY",
    "EXPLAIN",
    "ANALYZE",
    "CREATE FUNCTION",
    "RETURNS",
    "LANGUAGE plpgsql",
    "$$",
    "BEGIN",
    "DECLARE",
    "IF",
    "LOOP",
    "RAISE",
    "RETURN",
    "CREATE TRIGGER",
    "BEFORE",
    "AFTER",
    "FOR EACH ROW",
    "EXECUTE FUNCTION",
    "NEW",
    "OLD",
    "t",
    "t",
    "t AS a",
    "t AS b",
    "id",
    "n",
    "word",
    "at",
    "j",
    "a.id",
    "b.n",
    "*",
    "count(*)",
    "sum(n)",
    "max(",
    "min(",
    "avg(",
    "coalesce(",
    "lower(",
    "length(",
    "substr(",
    "now()",
    "generate_series(1, 5)",
    "jsonb_build_object(",
    "to_tsvector(",
    "j -> 'k'",
    "j ->> 0",
    "@>",
    "::",
    "BIGINT",
    "TEXT",
    "TIMESTAMP",
    "JSONB",
    "INTERVAL '1 day'",
    "INT",
    "NUMERIC",
    "UUID",
    "BOOLEAN",
    "DATE",
    "BYTEA",
    "(",
    ")",
    "(",
    ")",
    ",",
    ",",
    ";",
    "=",
    "<>",
    "<",
    ">=",
    "+",
    "-",
    "*",
    "/",
    "%",
    "||",
    "0",
    "1",
    "-1",
    "2",
    "9223372036854775807",
    "1e308",
    "0.1",
    "NULL",
    "TRUE",
    "FALSE",
    "''",
    "'a'",
    "'%a_'",
    "'2026-01-01'",
    "'{\"k\": 1}'",
    "$1",
    "$2",
    "\"",
    "'",
    "--",
    "/*",
    "*/",
    "\\",
    "E'\\x'",
    "x",
    "y",
    "ARRAY[1, 2]",
    "[",
    "]",
    "ANY(",
    "ROW(",
    ".",
    "COPY",
    "TO STDOUT",
    "FROM STDIN",
    "SHOW",
    "ALL",
    "PREPARE",
    "DEALLOCATE",
    "DECLARE c CURSOR FOR",
    "FETCH",
    "TRUNCATE",
    "VACUUM",
    "LOCK",
];

/// Words in a random order. They never name the table that `check` reads, which no attack may
/// change. The other one can change, or be dropped.
fn nonsense(random: &mut Random) -> String {
    let count = 1 + random.below(40);
    let words: Vec<_> = (0..count).map(|_| random.pick(WORDS)).collect();
    words.join(" ")
}

/// Statements that work, so that what comes after them gets further.
const STATEMENTS: &[&str] = &[
    "SELECT * FROM t WHERE id = $1",
    "SELECT $1::BIGINT + $2::BIGINT",
    "SELECT * FROM t WHERE at > $1 AND word = $2",
    "INSERT INTO t VALUES ($1, $2, $3, $4, $5)",
    "UPDATE t SET j = $1, at = $2 WHERE n = $3",
    "SELECT $1::UUID, $2::NUMERIC, $3::DATE, $4::BYTEA, $5::BOOLEAN, $6::REAL",
    "SELECT $1::INT, $2::SMALLINT, $3::JSON, $4::TIMESTAMPTZ, $5::TEXT",
    "SELECT * FROM t WHERE id = ANY($1)",
    "SELECT count(*) FROM t",
    "COPY t FROM STDIN",
];

/// The OIDs of types that we know, of arrays, and of some that we do not.
const OIDS: &[u32] = &[
    0,
    16,
    17,
    18,
    19,
    20,
    21,
    23,
    25,
    26,
    114,
    700,
    701,
    1000,
    1005,
    1007,
    1016,
    1042,
    1043,
    1082,
    1114,
    1184,
    1186,
    1700,
    2950,
    3802,
    3807,
    2249,
    705,
    99999,
    u32::MAX,
];

/// A value of a parameter in the binary format: often of a length that a type has.
fn value(random: &mut Random) -> Vec<u8> {
    let length = random.pick(&[0, 1, 2, 4, 8, 8, 12, 16, 16, 20, 40]);
    let mut bytes: Vec<u8> = (0..length).map(|_| random.next() as u8).collect();
    match random.below(6) {
        // An array, or a number with many digits, begins with small counts.
        0 => {
            let counts = [1u32, 0, 20, 1, 1, 8];
            bytes = counts
                .iter()
                .flat_map(|count| count.to_be_bytes())
                .collect();
            bytes.extend(random.bytes(12));
        }
        1 => bytes = random.bytes(60),
        2 => bytes = b"{\"k\": [1, {\"a\": null}]}".to_vec(),
        _ => {}
    }
    bytes
}

/// How many parameters a statement has.
fn parameters(statement: &str) -> u16 {
    (1..10)
        .rev()
        .find(|number| statement.contains(&format!("${number}")))
        .unwrap_or(0)
}

/// Values for so many parameters, or sometimes for more or fewer.
fn bind(random: &mut Random, count: u16) -> Vec<u8> {
    let mut content = text(&[b"", b""]);
    let count = if random.one_in(6) {
        random.below(7) as u16
    } else {
        count
    };
    // One format for all, one for each, or a count that is wrong. Mostly binary: text is
    // read like the text of a query.
    let formats = random.pick(&[0, 1, 1, 1, count, count, count + 1]);
    content.extend(formats.to_be_bytes());
    for _ in 0..formats {
        content.extend(random.pick(&[0u16, 1, 1, 1, 1, 1, 2, 999]).to_be_bytes());
    }
    let said = if random.one_in(8) { count + 3 } else { count };
    content.extend(said.to_be_bytes());
    for _ in 0..count {
        let value = value(random);
        let length = match random.below(40) {
            0 => -1,
            1 => value.len() as i32 + 5,
            2 => i32::MAX,
            3 => -7,
            _ => value.len() as i32,
        };
        content.extend(length.to_be_bytes());
        content.extend(value);
    }
    content.extend(random.pick(&[0u16, 1, 1]).to_be_bytes());
    if random.one_in(2) {
        content.extend(random.pick(&[0u16, 1, 7]).to_be_bytes());
    }
    message(b"B", &content)
}

/// One message of a client, mostly well formed.
fn client_message(random: &mut Random) -> Vec<u8> {
    let statement = random.pick(STATEMENTS).as_bytes();
    match random.below(16) {
        0 | 1 => message(b"Q", &text(&[statement])),
        2 => message(b"Q", &text(&[nonsense(random).as_bytes()])),
        3 => message(b"Q", &random.bytes(80)),
        4..7 => {
            let mut content = text(&[b"", statement]);
            let count = random.below(4) as u16;
            content.extend(count.to_be_bytes());
            for _ in 0..count {
                content.extend(random.pick(OIDS).to_be_bytes());
            }
            message(b"P", &content)
        }
        7..10 => {
            let count = parameters(random.pick(STATEMENTS));
            bind(random, count)
        }
        10 => message(b"D", &text(&[random.pick(&[b"S" as &[u8], b"P", b"x"])])),
        11 => {
            let rows = random.pick(&[0i32, 1, -1, i32::MAX]).to_be_bytes();
            message(b"E", &[b"\0" as &[u8], &rows].concat())
        }
        12 => message(b"S", b""),
        13 => {
            let rows = random.pick(&[
                b"4\t1\tw\t2026-01-01 00:00:00\t{}\n" as &[u8],
                b"5\t\\N\t\\N\t\\N\t\\N\n",
                b"6\t1\n",
                b"\\.\n",
                b"\xff\xfe\t\t\t\t\n",
            ]);
            let data = if random.one_in(3) {
                random.bytes(60)
            } else {
                rows.to_vec()
            };
            message(b"d", &data)
        }
        14 => message(
            random.pick(&[b"c" as &[u8], b"f", b"H", b"C", b"X", b"p", b"F"]),
            b"x\0",
        ),
        _ => message(&[random.next() as u8], &random.bytes(30)),
    }
}

/// Damages bytes as a broken or hostile client would.
fn damage(random: &mut Random, bytes: &mut Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    let at = random.below(bytes.len());
    match random.below(6) {
        0 => bytes[at] ^= 1 << random.below(8),
        1 => bytes.truncate(at),
        2 => {
            let more = random.bytes(10);
            bytes.splice(at..at, more);
        }
        // A length that lies, if this is where one is.
        3 => {
            let length = random.pick(&[0u32, 3, 4, 5, 1 << 20, 0x3fff_ffff, 0x7fff_ffff, u32::MAX]);
            let end = (at + 4).min(bytes.len());
            bytes.splice(at..end, length.to_be_bytes());
        }
        4 => bytes[at] = random.next() as u8,
        _ => {
            let again = bytes[at..].to_vec();
            bytes.extend(again);
        }
    }
}

/// What one client sends to the port of PostgreSQL, from its first byte on.
fn attack(random: &mut Random) -> (&'static str, Vec<u8>) {
    match random.below(10) {
        0 => ("random bytes", random.bytes(300)),
        1 => {
            // Something like the first message: also the requests for TLS and to cancel.
            let code = random.pick(&[196_608u32, 80_877_103, 80_877_102, 80_877_104, 0, 131_072]);
            let mut content = code.to_be_bytes().to_vec();
            content.extend(match random.below(3) {
                0 => text(&[b"user", b"anyone", b"database", b"postgres", b""]),
                1 => text(&[b"user", &random.bytes(40), &random.bytes(40), b"x"]),
                _ => random.bytes(100),
            });
            let mut bytes = message(b"", &content);
            if random.one_in(2) {
                damage(random, &mut bytes);
            }
            ("a first message", bytes)
        }
        2 => {
            // It says how much comes, and then less comes.
            let length = random.pick(&[8u32, 1 << 16, 1 << 24, 0x7fff_ffff, u32::MAX]);
            let bytes = [&length.to_be_bytes() as &[u8], &random.bytes(20)].concat();
            ("a length without its bytes", bytes)
        }
        3..6 => {
            let mut bytes = startup();
            for _ in 0..1 + random.below(12) {
                let mut next = client_message(random);
                if random.one_in(4) {
                    damage(random, &mut next);
                }
                bytes.extend(next);
            }
            ("messages", bytes)
        }
        6 | 7 => {
            // Values that do not fit their types, in a statement that works.
            let mut bytes = startup();
            for _ in 0..1 + random.below(4) {
                let statement = random.pick(STATEMENTS);
                let mut parse = text(&[b"", statement.as_bytes()]);
                parse.extend([0, 0]);
                bytes.extend(message(b"P", &parse));
                bytes.extend(bind(random, parameters(statement)));
                bytes.extend(message(b"D", b"P\0"));
                bytes.extend(message(b"E", b"\0\0\0\0\0"));
                bytes.extend(message(b"S", b""));
            }
            ("values", bytes)
        }
        8 => {
            let mut bytes = startup();
            let options = random.pick(&["", " WITH (FORMAT csv)", " (id, word)", " BINARY"]);
            let copy = format!("COPY t FROM STDIN{options}");
            bytes.extend(message(b"Q", &text(&[copy.as_bytes()])));
            for _ in 0..random.below(6) {
                let mut data = match random.below(3) {
                    0 => random.bytes(100),
                    1 => b"7\t1\tw\t2026-01-01 00:00:00\t{}\n8\t\\N".to_vec(),
                    _ => b"9,2,\"w\"\"\n".to_vec(),
                };
                if random.one_in(3) {
                    damage(random, &mut data);
                }
                bytes.extend(message(b"d", &data));
            }
            bytes.extend(match random.below(3) {
                0 => message(b"c", b""),
                1 => message(b"f", b"no\0"),
                _ => Vec::new(),
            });
            ("a copy", bytes)
        }
        _ => {
            // Not for long, and mostly in a transaction that never ends, so that the table is
            // still there for the next ones.
            let mut bytes = startup();
            let begin = "SET statement_timeout = 500; BEGIN";
            bytes.extend(message(b"Q", &text(&[begin.as_bytes()])));
            for _ in 0..1 + random.below(4) {
                bytes.extend(message(b"Q", &text(&[nonsense(random).as_bytes()])));
            }
            ("SQL", bytes)
        }
    }
}

/// What one client sends to the port of the admin pages.
fn attack_of_pages(random: &mut Random, address: &str) -> (&'static str, Vec<u8>) {
    let json = match random.below(5) {
        0 => random.bytes(80),
        1 => b"{\"sql\": 7, \"branch\": [null]}".to_vec(),
        2 => format!("{{\"sql\": {:?}}}", "(".repeat(1 + random.below(3_000))).into_bytes(),
        3 => "[".repeat(1 + random.below(20_000)).into_bytes(),
        _ => b"{\"user\": {}, \"password\": 1e999, \"sql\": \"\\ud800\"}".to_vec(),
    };
    let path = random.pick(&[
        "/api/databases/pages/query",
        "/api/login",
        "/api/me",
        "/api/databases/%00/query",
        "/api/connections/-1/cancel",
        "/../../etc/passwd",
        "/api/roles/%ff",
    ]);
    let method = random.pick(&["POST", "POST", "GET", "DELETE", "PUT", "BREW"]);
    match random.below(4) {
        0 => ("random bytes for the pages", random.bytes(300)),
        1 => {
            // A length that is wrong, or far too large.
            let said = random.pick(&["0", "5", "99999999999999999999", "-1", "1000000000"]);
            let head = format!(
                "{method} {path} HTTP/1.1\r\nHost: {address}\r\nX-VisalDB: 1\r\n\
                 Content-Type: application/json\r\nContent-Length: {said}\r\n\r\n"
            );
            (
                "a request with a wrong length",
                [head.as_bytes(), &json].concat(),
            )
        }
        _ => {
            let head = format!(
                "{method} {path} HTTP/1.1\r\nHost: {address}\r\nX-VisalDB: 1\r\n\
                 Connection: close\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n",
                json.len()
            );
            let mut bytes = [head.as_bytes(), &json].concat();
            if random.one_in(2) {
                damage(random, &mut bytes);
            }
            ("a request", bytes)
        }
    }
}

/// Sends the bytes, says that no more come, and waits until the server closes the connection.
fn send(address: &str, bytes: &[u8], sent: &str) -> Vec<u8> {
    let mut socket = TcpStream::connect(address).unwrap();
    socket.set_read_timeout(Some(PATIENCE)).unwrap();
    // The server may have closed it already.
    let _ = socket.write_all(bytes);
    let _ = socket.shutdown(Shutdown::Write);
    let mut answer = Vec::new();
    let mut part = [0; 4096];
    loop {
        match socket.read(&mut part) {
            Ok(0) => return answer,
            Ok(length) => answer.extend(&part[..length]),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => return answer,
            Err(error) => panic!("the server keeps the connection {sent}: {error}"),
        }
    }
}

/// How far the attacks got: what the server answered on the port of PostgreSQL.
#[derive(Debug, Default)]
struct Answers {
    /// Each kind of client.
    clients: BTreeMap<&'static str, usize>,
    /// Each kind of message, and of an error the first two characters of its code.
    messages: BTreeMap<String, usize>,
}

impl Answers {
    fn add(&mut self, answer: &[u8]) {
        let mut rest = answer;
        while rest.len() >= 5 {
            let length = u32::from_be_bytes(rest[1..5].try_into().unwrap()) as usize;
            let Some(content) = rest.get(5..1 + length) else {
                break;
            };
            let mut kind = char::from(rest[0]).to_string();
            if kind == "E" {
                let code = content.split(|byte| *byte == 0);
                let code = code.filter_map(|field| field.strip_prefix(b"C")).next();
                let class = code.and_then(|code| code.get(..2)).unwrap_or_default();
                kind.push_str(&String::from_utf8_lossy(class));
            }
            *self.messages.entry(kind).or_default() += 1;
            rest = &rest[1 + length..];
        }
    }

    fn of(&self, kind: &str) -> usize {
        self.messages.get(kind).copied().unwrap_or_default()
    }
}

fn attack_with(server: &mut Server, seed: u64, clients: usize, answers: &mut Answers) {
    let mut random = Random(seed);
    let port = format!("127.0.0.1:{}", server.port);
    for client in 0..clients {
        let admin = server.admin.clone();
        let (kind, bytes, address) = if random.one_in(6) {
            let (kind, bytes) = attack_of_pages(&mut random, &admin);
            (kind, bytes, admin)
        } else {
            let (kind, bytes) = attack(&mut random);
            (kind, bytes, port.clone())
        };
        let sent = format!("after {kind}, client {client} of VISALDB_ATTACK_SEED={seed}");
        let answer = send(&address, &bytes, &sent);
        if address == port {
            answers.add(&answer);
        }
        *answers.clients.entry(kind).or_default() += 1;
        // Not after each one, as that is slow. The next lines of a failure say more.
        if client % 20 == 19 || client + 1 == clients {
            server.check(&sent);
        }
    }
}

#[test]
fn nothing_that_a_client_sends_harms_the_server() {
    let mut server = Server::start("fixed");
    let threads = server.status("Threads:");
    let seeds = match std::env::var("VISALDB_ATTACK_SEED") {
        Ok(seed) => vec![seed.parse().expect("VISALDB_ATTACK_SEED must be a number")],
        Err(_) => (0..6).collect(),
    };
    let mut answers = Answers::default();
    for seed in seeds {
        attack_with(&mut server, seed, 400, &mut answers);
    }
    server.check_threads(threads);
    eprintln!("{answers:?}, most memory {} kB", server.status("VmHWM:"));
    // So that the test does not pass by doing nothing.
    if std::env::var("VISALDB_ATTACK_SEED").is_err() {
        let clients = &answers.clients;
        assert_eq!(clients.len(), 10, "{answers:?}");
        assert!(clients.values().all(|count| *count > 50), "{answers:?}");
        // Some get far: statements that work, rows, values that are refused, and rows of a COPY.
        for (kind, least) in [("1", 200), ("2", 150), ("D", 20), ("G", 50), ("C", 200)] {
            assert!(answers.of(kind) > least, "too few of {kind}: {answers:?}");
        }
        // Protocol, values, and SQL that is wrong.
        for kind in ["E08", "E22", "E42"] {
            assert!(answers.of(kind) > 100, "too few of {kind}: {answers:?}");
        }
    }
}

#[test]
#[ignore = "runs for as long as VISALDB_ATTACK_MINUTES says"]
fn nothing_that_a_client_sends_harms_the_server_for_long() {
    let minutes = std::env::var("VISALDB_ATTACK_MINUTES").ok();
    let minutes: u64 = minutes.and_then(|text| text.parse().ok()).unwrap_or(1);
    let start = Instant::now();
    let first = start.duration_since(Instant::now()).as_nanos() as u64
        ^ std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
    // Now, and not only at the end: a failure needs it.
    eprintln!("seeds from {first} on");
    let mut seeds = 0;
    while start.elapsed() < Duration::from_secs(minutes * 60) {
        // A new server from time to time, as an attack can drop the table that others use.
        let mut server = Server::start("long");
        let threads = server.status("Threads:");
        for _ in 0..20 {
            attack_with(
                &mut server,
                first.wrapping_add(seeds),
                400,
                &mut Answers::default(),
            );
            seeds += 1;
        }
        server.check_threads(threads);
    }
    eprintln!("{seeds} seeds from {first} on");
}

/// pgwire made room for as many rows as an Execute message asked for: a negative number was a
/// panic, and a large one could end the server (see docs/lessons/050).
#[test]
fn a_client_cannot_ask_for_more_rows_than_there_is_memory() {
    let mut server = Server::start("rows");
    let execute = |rows: i32| message(b"E", &[b"\0" as &[u8], &rows.to_be_bytes()].concat());
    for rows in [-1, i32::MIN, i32::MAX, 1 << 30] {
        let mut bytes = startup();
        let mut parse = text(&[b"", b"SELECT id FROM t ORDER BY id"]);
        parse.extend([0, 0]);
        bytes.extend(message(b"P", &parse));
        bytes.extend(message(
            b"B",
            &[&text(&[b"", b""]) as &[u8], &[0; 6]].concat(),
        ));
        // Only after the first rows, the portal is asked for the rest.
        bytes.extend([execute(1), execute(rows), message(b"S", b"")].concat());
        let sent = format!("after an Execute with {rows} rows");
        let mut answers = Answers::default();
        answers.add(&send(&format!("127.0.0.1:{}", server.port), &bytes, &sent));
        server.check(&sent);
        // One row and a portal that has more, and then the two others.
        let found = ["D", "s", "C"].map(|kind| answers.of(kind));
        assert_eq!(found, [3, 1, 1], "{sent}: {answers:?}");
    }
}

/// With users in the config, the same clients do not get in: they do not know a password.
#[test]
fn a_stranger_gets_nothing_from_a_server_with_users() {
    let users = r#""users": [{ "user": "app", "password": "secret" }],"#;
    let mut server = Server::start_with("users", users, "user=app password=secret");
    let threads = server.status("Threads:");
    let mut answers = Answers::default();
    for seed in 100..103 {
        attack_with(&mut server, seed, 400, &mut answers);
    }
    server.check_threads(threads);
    eprintln!("{answers:?}");
    // Many are asked for a password, and nobody gets what comes after a login, or an answer to a
    // statement.
    assert!(answers.of("R") > 300, "{answers:?}");
    for kind in ["1", "2", "T", "D", "C", "G", "S", "K"] {
        assert_eq!(answers.of(kind), 0, "{kind}: {answers:?}");
    }

    // After a password message that is broken, pgwire says that the server is ready for a query.
    // It is not: the connection has ended.
    let mut bytes = startup();
    bytes.extend(message(b"p", b"x\0"));
    bytes.extend(message(b"Q", b"SELECT word FROM health\0"));
    let mut answers = Answers::default();
    answers.add(&send(
        &format!("127.0.0.1:{}", server.port),
        &bytes,
        "a broken password",
    ));
    let kinds: Vec<_> = answers.messages.keys().map(String::as_str).collect();
    assert_eq!(kinds, ["E08", "R", "Z"], "{answers:?}");
    assert_eq!(answers.of("Z"), 1, "{answers:?}");
}
