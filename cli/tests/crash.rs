//! Kills the real server at random moments while clients change data, and checks after each
//! restart that nothing confirmed is missing and nothing is half done.
//!
//! Only the process dies, so the system still has everything that was written. Power failures
//! are simulated in the tests of the library instead. To run this for longer:
//!
//! ```text
//! VISALDB_CRASH_MINUTES=10 cargo test --release crash_for_long -- --ignored --nocapture
//! ```

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use postgres::{Client, NoTls, SimpleQueryMessage, error::SqlState};

const CLIENTS: u32 = 6;
const ACCOUNTS: u32 = 5;
const START: i64 = 1_000;

const SCHEMA: &str = "
    CREATE TABLE accounts (id INT PRIMARY KEY, balance INT NOT NULL);
    CREATE TABLE transfers (
        client INT, seq INT, source INT NOT NULL REFERENCES accounts (id),
        target INT NOT NULL REFERENCES accounts (id), amount INT NOT NULL,
        PRIMARY KEY (client, seq)
    );
    CREATE TABLE notes (client INT NOT NULL, seq INT NOT NULL, body TEXT NOT NULL);
    CREATE INDEX notes_by_key ON notes (client, seq);
    INSERT INTO accounts VALUES (1, 1000), (2, 1000), (3, 1000), (4, 1000), (5, 1000);
";

/// A transfer with its note, the transfer alone after the note was deleted, or nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Nothing,
    Both,
    Transfer,
}

#[derive(Clone, Copy, Debug)]
enum Known {
    Is(State),
    /// The connection broke while it was committed.
    Either(State, State),
}

/// What the clients know about their own changes, by client and number.
type Model = BTreeMap<(u32, u32), Known>;

struct Server {
    process: Child,
    port: u16,
}

impl Server {
    /// Serves the databases in `path`, which has their config.
    fn start(path: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
        command.arg("serve").arg(path.join("config.json"));
        let mut process = command.stdout(Stdio::piped()).spawn().unwrap();
        // The databases come first.
        let output = BufReader::new(process.stdout.take().unwrap());
        let mut lines = output.lines().map_while(Result::ok);
        let line = lines.find(|line| line.starts_with("listening on"));
        let line = line.unwrap_or_default();
        let port = line.trim().rsplit(':').next();
        let port = port.and_then(|port| port.parse().ok());
        let port = port.unwrap_or_else(|| panic!("the server did not start: {line:?}"));
        Self { process, port }
    }

    fn connect(&self) -> Result<Client, postgres::Error> {
        connect(self.port)
    }

    fn kill(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}

/// Also if the test fails.
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn connect(port: u16) -> Result<Client, postgres::Error> {
    let parameters = format!("host=127.0.0.1 port={port} user=anyone dbname=postgres");
    Client::connect(&parameters, NoTls)
}

/// A small random number generator (xorshift).
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }
}

fn now_seed() -> u64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.unwrap().as_nanos() as u64 | 1
}

/// Some fit into a row, others need several pages.
fn body(client: u32, seq: u32) -> String {
    let size = [0, 300, 5_000, 30_000][(seq % 4) as usize];
    format!("{client}/{seq}/{}", "x".repeat(size))
}

/// How a statement failed.
enum Failure {
    /// A conflict: certainly not saved.
    Conflict,
    /// The server is gone.
    Gone,
}

fn run(client: &mut Client, sql: &str) -> Result<u64, Failure> {
    match client.simple_query(sql) {
        Ok(messages) => Ok(messages
            .iter()
            .map(|message| match message {
                SimpleQueryMessage::CommandComplete(count) => *count,
                _ => 0,
            })
            .sum()),
        Err(error) => match error.code() {
            Some(code) if *code == SqlState::T_R_SERIALIZATION_FAILURE => Err(Failure::Conflict),
            Some(_) => panic!("{sql}: {error}"),
            None => Err(Failure::Gone),
        },
    }
}

/// Changes data until the server is gone, and remembers what came out.
fn work(port: u16, id: u32, model: &Mutex<Model>, next: &mut u32, random: &mut Random) {
    let Ok(mut client) = connect(port) else {
        return;
    };
    loop {
        let remember = |key, known| model.lock().unwrap().insert(key, known);
        if random.below(4) == 0 {
            // Delete the note of an earlier transfer.
            let notes: Vec<_> = model
                .lock()
                .unwrap()
                .iter()
                .filter(|((client, _), known)| {
                    *client == id && matches!(known, Known::Is(State::Both))
                })
                .map(|(key, _)| *key)
                .collect();
            let Some(key) = notes.get(random.below(notes.len().max(1) as u64) as usize) else {
                continue;
            };
            remember(*key, Known::Either(State::Both, State::Transfer));
            let delete = format!(
                "DELETE FROM notes WHERE client = {} AND seq = {}",
                key.0, key.1
            );
            match run(&mut client, &delete) {
                Ok(1) => remember(*key, Known::Is(State::Transfer)),
                Ok(count) => panic!("{delete} deleted {count}"),
                Err(Failure::Conflict) => panic!("{delete}: a conflict, although it was retried"),
                Err(Failure::Gone) => return,
            };
            continue;
        }

        *next += 1;
        let key = (id, *next);
        let source = 1 + random.below(ACCOUNTS.into());
        let target = 1 + random.below(ACCOUNTS.into());
        let amount = 1 + random.below(100);
        let statements = [
            "BEGIN".to_owned(),
            format!("UPDATE accounts SET balance = balance - {amount} WHERE id = {source}"),
            format!("UPDATE accounts SET balance = balance + {amount} WHERE id = {target}"),
            format!(
                "INSERT INTO transfers VALUES ({id}, {}, {source}, {target}, {amount})",
                key.1
            ),
            format!(
                "INSERT INTO notes VALUES ({id}, {}, '{}')",
                key.1,
                body(id, key.1)
            ),
        ];
        let mut result = Ok(0);
        for statement in &statements {
            result = run(&mut client, statement);
            if result.is_err() {
                break;
            }
        }
        if let Err(Failure::Gone) = result {
            return; // Before COMMIT, so certainly not saved.
        }
        if let Err(Failure::Conflict) = result {
            let _ = run(&mut client, "ROLLBACK");
            continue;
        }
        remember(key, Known::Either(State::Nothing, State::Both));
        match run(&mut client, "COMMIT") {
            Ok(_) => remember(key, Known::Is(State::Both)),
            Err(Failure::Conflict) => remember(key, Known::Is(State::Nothing)),
            Err(Failure::Gone) => return,
        };
    }
}

/// Reads what is stored, and compares it with what the clients know.
fn compare(client: &mut Client, model: &mut Model) {
    let mut rows = |sql: &str| -> Vec<Vec<String>> {
        let messages = client
            .simple_query(sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        messages
            .iter()
            .filter_map(|message| match message {
                SimpleQueryMessage::Row(row) => Some(
                    (0..row.len())
                        .map(|i| row.get(i).unwrap().to_owned())
                        .collect(),
                ),
                _ => None,
            })
            .collect()
    };
    let number = |text: &String| -> i64 { text.parse().unwrap() };
    let key = |row: &[String]| (number(&row[0]) as u32, number(&row[1]) as u32);

    let mut found = BTreeMap::new();
    let mut balances = vec![START; ACCOUNTS as usize + 1];
    for row in rows("SELECT client, seq, source, target, amount FROM transfers") {
        found.insert(key(&row), State::Transfer);
        balances[number(&row[2]) as usize] -= number(&row[4]);
        balances[number(&row[3]) as usize] += number(&row[4]);
    }
    for row in rows("SELECT client, seq, body FROM notes") {
        let key = key(&row);
        assert!(row[2] == body(key.0, key.1), "{key:?} has the wrong text");
        let state = found
            .get_mut(&key)
            .unwrap_or_else(|| panic!("{key:?} has only a note"));
        assert_eq!(*state, State::Transfer, "{key:?} has two notes");
        *state = State::Both;
    }
    for row in rows("SELECT id, balance FROM accounts") {
        assert_eq!(
            number(&row[1]),
            balances[number(&row[0]) as usize],
            "account {}",
            row[0]
        );
    }
    for (key, state) in &found {
        assert!(
            model.contains_key(key),
            "{key:?} is {state:?}, but was never added"
        );
    }
    for (key, known) in model.iter_mut() {
        let state = found.get(key).copied().unwrap_or(State::Nothing);
        let is_valid = match *known {
            Known::Is(expected) => state == expected,
            Known::Either(before, after) => state == before || state == after,
        };
        assert!(is_valid, "{key:?} is {state:?}, but {known:?} was expected");
        *known = Known::Is(state);
    }
}

/// Checks the database that the server makes, in `<path>/data/postgres/<its ID>`.
fn check_database(path: &Path) {
    let data = path.join("data");
    let id = fs::read_to_string(data.join(".databases/postgres")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_visaldb"))
        .arg("check")
        .arg(data.join("postgres").join(id))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}{error}");
}

/// Kills the server again and again for this long. Returns the number of kills and of commits
/// that were confirmed.
fn crash(name: &str, time: Duration) -> (usize, usize) {
    let path = std::env::temp_dir().join(format!("visaldb-crash-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    let config = r#"{ "listen": "127.0.0.1:0", "files": "data", "admin": false }"#;
    fs::write(path.join("config.json"), config).unwrap();
    let _directory = Delete(path.clone());
    let mut random = Random(now_seed());
    let model = Mutex::new(Model::new());
    let mut next = vec![0; CLIENTS as usize];

    let server = Server::start(&path);
    server.connect().unwrap().batch_execute(SCHEMA).unwrap();
    let mut server = Some(server);
    let (end, mut kills) = (Instant::now() + time, 0);
    while Instant::now() < end {
        let mut running = server.take().unwrap();
        let port = running.port;
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            for (id, next) in next.iter_mut().enumerate() {
                let (model, stop) = (&model, &stop);
                let mut random = Random(random.below(u64::MAX) | 1);
                scope.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        work(port, id as u32, model, next, &mut random);
                    }
                });
            }
            thread::sleep(Duration::from_millis(20 + random.below(180)));
            stop.store(true, Ordering::Relaxed);
            running.kill();
        });
        kills += 1;
        check_database(&path);
        let restarted = Server::start(&path);
        compare(
            &mut restarted.connect().unwrap(),
            &mut model.lock().unwrap(),
        );
        server = Some(restarted);
    }
    server.unwrap().kill();
    let model = model.into_inner().unwrap();
    let saved = model
        .values()
        .filter(|known| !matches!(known, Known::Is(State::Nothing)));
    (kills, saved.count())
}

struct Delete(PathBuf);

impl Drop for Delete {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn killed_server_loses_nothing_confirmed() {
    let (kills, saved) = crash("fast", Duration::from_secs(3));
    println!("{kills} kills, {saved} saved");
    assert!(kills >= 3 && saved > 50, "{kills} kills, {saved} saved");
}

#[test]
#[ignore = "runs for as long as VISALDB_CRASH_MINUTES says"]
fn crash_for_long() {
    let minutes = std::env::var("VISALDB_CRASH_MINUTES").ok();
    let minutes = minutes
        .and_then(|minutes| minutes.parse().ok())
        .unwrap_or(1);
    let (kills, saved) = crash("long", Duration::from_secs(60 * minutes));
    println!("{kills} kills, {saved} transfers saved");
}
