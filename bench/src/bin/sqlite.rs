//! Runs a script of `statements.py` on SQLite, as pgbench does on a server. Prints how many times
//! per second it ran. The script comes from the standard input.
//!
//! `sqlite FILE load` runs it once. `sqlite FILE run HIGHEST CLIENTS SECONDS NUMBER` runs it
//! again and again, in one thread and connection for each client. See `Ids` for the variables.

use std::{
    io::Read,
    thread,
    time::{Duration, Instant},
};

use rusqlite::{Connection, Statement};

/// As much as the servers have.
const CACHE_BYTES: usize = 256 << 20;

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let mut script = String::new();
    std::io::stdin().read_to_string(&mut script).unwrap();
    let connection = open(&arguments[0]);
    if arguments[1] == "load" {
        return connection.execute_batch(&script).unwrap();
    }
    let numbers: Vec<i64> = arguments[2..].iter().map(|n| n.parse().unwrap()).collect();
    let [highest, clients, seconds, number] = numbers[..] else {
        panic!("run needs four numbers");
    };
    let time = Duration::from_secs(seconds as u64);
    let rate: f64 = thread::scope(|scope| {
        let clients = (0..clients).map(|client| {
            let ids = Ids::new(highest, number * 1000 + client);
            let (path, script) = (&arguments[0], &script);
            scope.spawn(move || run(&open(path), script, ids, time))
        });
        let clients: Vec<_> = clients.collect();
        clients
            .into_iter()
            .map(|client| client.join().unwrap())
            .sum()
    });
    println!("{rate}");
}

/// A commit is as durable as in the other databases.
fn open(path: &str) -> Connection {
    let connection = Connection::open(path).unwrap();
    // First, as only one connection at a time can turn on the WAL.
    connection.busy_timeout(Duration::from_secs(60)).unwrap();
    let settings = format!(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA cache_size = -{};",
        CACHE_BYTES / 1024
    );
    connection.execute_batch(&settings).unwrap();
    connection
}

/// Returns how many times per second the script ran.
fn run(connection: &Connection, script: &str, mut ids: Ids, time: Duration) -> f64 {
    let statements = script.lines().filter(|line| !line.is_empty());
    let mut statements: Vec<_> = statements
        // A line that is only this asks for the next ID.
        .map(|line| (line != "NEXT").then(|| connection.prepare(line).unwrap()))
        .collect();
    let (start, mut count, mut id) = (Instant::now(), 0, 0);
    while start.elapsed() < time {
        for statement in &mut statements {
            match statement {
                Some(statement) => execute(statement, id),
                None => id = ids.next(),
            }
        }
        count += 1;
    }
    f64::from(count) / start.elapsed().as_secs_f64()
}

/// Reads every column of every row.
fn execute(statement: &mut Statement, id: i64) {
    let values = [(":id", id), (":area", id % 10), (":name", id % 20_000)];
    for (name, value) in values {
        if let Some(index) = statement.parameter_index(name).unwrap() {
            statement.raw_bind_parameter(index, value).unwrap();
        }
    }
    let columns = statement.column_count();
    let mut rows = statement.raw_query();
    while let Some(row) = rows.next().unwrap() {
        for column in 0..columns {
            std::hint::black_box(row.get_ref(column).unwrap());
        }
    }
}

/// Gives the numbers for `:id`: random ones up to the highest, or if that is 0, new ones.
struct Ids {
    highest: i64,
    last_new: i64,
    random: u64,
}

impl Ids {
    /// `client` is another one for each client of each run.
    fn new(highest: i64, client: i64) -> Self {
        Self {
            highest,
            last_new: client * 1_000_000_000,
            random: (client as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15),
        }
    }

    fn next(&mut self) -> i64 {
        if self.highest == 0 {
            self.last_new += 1;
            return self.last_new;
        }
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        1 + (self.random % self.highest as u64) as i64
    }
}
