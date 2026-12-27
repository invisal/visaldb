//! Measures readings of devices in a normal table: how large they are, how fast they are
//! added, and how long the queries of a dashboard take. This is what a time series table
//! has to be better than, see `docs/timeseries`. Run it with
//! `cargo run --release --bin series`, optionally followed by the number of rows.
//!
//! 1,000 devices send a row every 10 seconds. Every commit has the rows of one moment.

use std::{
    path::{Path, PathBuf},
    pin::pin,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use visaldb::{
    Database,
    relational::{Timestamp, Value},
    sql::QueryResult,
    store::{Cache, DirObjects, Durability, LocalLog, MAIN_BRANCH, PageStore, S3Options, S3Store},
};

const DEVICES: i64 = 1_000;
/// Seconds between two rows of a device.
const STEP: i64 = 10;
/// Rows in one INSERT. More would be too many tokens for the parser.
const ROWS_PER_STATEMENT: usize = 100;
/// As the server has it.
const CACHE_BYTES: usize = 256 << 20;
/// 2026-01-01 00:00 UTC, in seconds since 1970.
const START: i64 = 1_767_225_600;

type Store = Cache<S3Store<DirObjects>>;

fn main() {
    let rows = std::env::args().nth(1);
    let rows: i64 = rows.map_or(1_000_000, |n| n.parse().expect("number of rows"));
    let moments = rows / DEVICES;
    let rows = moments * DEVICES;
    let only = std::env::args().nth(2);
    for (name, kind, key) in [
        (
            "key (device_id, time)",
            "",
            ", PRIMARY KEY (device_id, time)",
        ),
        ("no key, in the order of arrival", "", ""),
        ("time series", "TIMESERIES", ", SERIES (device_id, time)"),
    ] {
        if only
            .as_ref()
            .is_some_and(|only| !name.contains(only.as_str()))
        {
            continue;
        }
        println!("\n== {name}: {rows} rows of {DEVICES} devices, {moments} commits\n");
        measure(kind, key, moments);
    }
}

fn measure(kind: &str, key: &str, moments: i64) {
    let rows = moments * DEVICES;
    // Not in /tmp, which is often in memory.
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/data-series");
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();

    let database = open(&directory);
    let run = |sql: &str| wait(database.execute(MAIN_BRANCH, sql, &[]));
    run(&format!(
        "CREATE {kind} TABLE readings (
           device_id BIGINT, time TIMESTAMPTZ, temp REAL, humidity REAL, is_open BOOLEAN{key})"
    ));

    let started = Instant::now();
    insert(&database, moments);
    let inserting = started.elapsed();
    wait(database.store().store().flush());
    println!(
        "inserting          {:>10.0} rows per second",
        rows as f64 / inserting.as_secs_f64()
    );
    let objects = size_of(&directory.join("objects"));
    println!(
        "size in objects    {:>10.1} MB, {:.1} bytes for each row",
        objects as f64 / 1e6,
        objects as f64 / rows as f64
    );
    for kind in kinds(&directory.join("objects")) {
        println!("  {:<17}{:>10.1} MB", kind.0, kind.1 as f64 / 1e6);
    }
    println!(
        "pages in use       {:>10.1} MB, before they are compressed\n",
        wait(database.store().used_pages()) as f64 * 4096.0 / 1e6
    );

    // The same again with an empty cache, as after a start.
    drop(database);
    let database = open(&directory);
    let end = START + moments * STEP;
    let day = (end - 86_400).max(START);
    let hour = (end - 3_600).max(START);
    let queries = [
        (
            "one device, one day",
            format!(
                "SELECT count(*), avg(temp) FROM readings
                 WHERE device_id = 7 AND time >= '{}' AND time < '{}'",
                text(day),
                text(end)
            ),
        ),
        (
            "all devices, one hour",
            format!(
                "SELECT device_id, avg(temp) FROM readings
                 WHERE time >= '{}' AND time < '{}' GROUP BY device_id",
                text(hour),
                text(end)
            ),
        ),
        (
            "one device, a day by hour",
            format!(
                "SELECT time_bucket('1 hour', time) AS hour, avg(temp) FROM readings
                 WHERE device_id = 7 AND time >= '{}' AND time < '{}' GROUP BY hour",
                text(day),
                text(end)
            ),
        ),
        (
            "all devices, a day by hour",
            format!(
                "SELECT time_bucket('1 hour', time) AS hour, avg(temp) FROM readings
                 WHERE time >= '{}' AND time < '{}' GROUP BY hour",
                text(day),
                text(end)
            ),
        ),
        (
            "last row of each device",
            "SELECT DISTINCT ON (device_id) device_id, time, temp FROM readings
             ORDER BY device_id, time DESC"
                .to_owned(),
        ),
        (
            "all rows",
            "SELECT count(*), avg(temp), max(humidity) FROM readings".to_owned(),
        ),
        // What a seal says about its blocks can be the whole answer, for a time series.
        (
            "a day: how many rows",
            format!(
                "SELECT count(*) FROM readings WHERE time >= '{}' AND time < '{}'",
                text(day),
                text(end)
            ),
        ),
        (
            "the same, with count(temp)",
            format!(
                "SELECT count(temp) FROM readings WHERE time >= '{}' AND time < '{}'",
                text(day),
                text(end)
            ),
        ),
        (
            "a day: rows in each hour",
            format!(
                "SELECT time_bucket('1 hour', time) AS hour, count(*) FROM readings
                 WHERE time >= '{}' AND time < '{}' GROUP BY hour",
                text(day),
                text(end)
            ),
        ),
        (
            "first and last time",
            "SELECT min(time), max(time), count(*) FROM readings".to_owned(),
        ),
        (
            "last time of one device",
            "SELECT max(time) FROM readings WHERE device_id = 7".to_owned(),
        ),
    ];
    println!("{:<28}{:>12}{:>12}{:>10}", "", "first", "again", "rows");
    for (name, sql) in queries {
        let (first, result) = timed(&database, &sql);
        let (again, _) = timed(&database, &sql);
        println!(
            "{name:<28}{:>9.1} ms{:>9.1} ms{:>10}",
            first.as_secs_f64() * 1e3,
            again.as_secs_f64() * 1e3,
            result.rows.len()
        );
    }
    drop(database);
    std::fs::remove_dir_all(&directory).unwrap();
}

fn open(directory: &Path) -> Database<Store> {
    let objects = DirObjects::open(directory.join("objects")).unwrap();
    // As the server has it: a commit is safe once it is in the log.
    let options = S3Options {
        durability: Durability::Local(LocalLog::new(directory.join("log"))),
        ..S3Options::default()
    };
    let database = Database::new(Cache::new(
        wait(S3Store::open_with(objects, options)),
        CACHE_BYTES,
    ));
    // To measure other sizes of a seal and of a block: SEAL_ROWS=128000 BLOCK_ROWS=1000.
    let size = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|size| size.parse::<usize>().unwrap())
    };
    match (size("SEAL_ROWS"), size("BLOCK_ROWS")) {
        (None, None) => database,
        (seal, block) => database.with_seal_size(seal.unwrap_or(128_000), block.unwrap_or(2_000)),
    }
}

/// Adds the rows of each moment in one transaction.
fn insert(database: &Database<Store>, moments: i64) {
    let row = "(?, ?, ?, ?, ?)";
    let rows = vec![row; ROWS_PER_STATEMENT].join(", ");
    let mut devices: Vec<Device> = (0..DEVICES).map(Device::new).collect();
    let mut connection = database.connect(MAIN_BRANCH);
    let statement = connection.prepare(&format!("INSERT INTO readings VALUES {rows}"));
    let statement = statement.unwrap();
    for moment in 0..moments {
        let time = Timestamp::new((START + moment * STEP) * 1_000_000).unwrap();
        wait(connection.execute("BEGIN", &[]));
        for devices in devices.chunks_mut(ROWS_PER_STATEMENT) {
            let mut parameters = Vec::with_capacity(devices.len() * 5);
            for device in devices {
                device.step();
                parameters.extend([
                    Value::Integer(device.id),
                    Value::Instant(time),
                    Value::Real(device.temp as f64 / 10.0),
                    Value::Real(device.humidity as f64),
                    Value::Boolean(device.is_open),
                ]);
            }
            wait(connection.run(&statement, &parameters));
        }
        wait(connection.execute("COMMIT", &[]));
        // The server does this every second.
        if moment % 100 == 0 {
            wait(database.store().store().flush_if_due());
        }
    }
}

/// What a device measures: values that change slowly, with one digit after the point, as a
/// sensor for a room gives them.
struct Device {
    id: i64,
    random: u64,
    /// In tenths of a degree.
    temp: i64,
    humidity: i64,
    is_open: bool,
}

impl Device {
    fn new(id: i64) -> Self {
        let mut device = Self {
            id,
            random: 0x9E37_79B9_7F4A_7C15 ^ (id as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9),
            temp: 0,
            humidity: 0,
            is_open: false,
        };
        device.temp = 150 + (device.next() % 100) as i64;
        device.humidity = 30 + (device.next() % 40) as i64;
        device
    }

    fn next(&mut self) -> u64 {
        // xorshift64
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        self.random
    }

    fn step(&mut self) {
        let random = self.next();
        // Mostly the same as before.
        match random % 10 {
            0 => self.temp += 1,
            1 => self.temp -= 1,
            _ => {}
        }
        match (random >> 8) % 30 {
            0 => self.humidity = (self.humidity + 1).min(100),
            1 => self.humidity = (self.humidity - 1).max(0),
            _ => {}
        }
        if (random >> 16).is_multiple_of(500) {
            self.is_open = !self.is_open;
        }
    }
}

fn timed(database: &Database<Store>, sql: &str) -> (Duration, QueryResult) {
    let started = Instant::now();
    let result = wait(database.execute(MAIN_BRANCH, sql, &[]));
    (started.elapsed(), result)
}

/// A time as SQL reads it.
fn text(seconds: i64) -> String {
    let (days, rest) = (
        seconds.div_euclid(86_400) - (START / 86_400),
        seconds.rem_euclid(86_400),
    );
    // Only 2026 is needed.
    let lengths = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let (mut month, mut day) = (0, days);
    while day >= lengths[month] {
        day -= lengths[month];
        month += 1;
    }
    format!(
        "2026-{:02}-{:02} {:02}:{:02}:{:02}+00",
        month + 1,
        day + 1,
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// The size of each kind of object, which is the name of the directory that its files are in.
fn kinds(directory: &Path) -> Vec<(String, u64)> {
    let mut kinds: Vec<(String, u64)> = Vec::new();
    let mut waiting = vec![directory.to_path_buf()];
    while let Some(directory) = waiting.pop() {
        let name = directory
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for entry in std::fs::read_dir(&directory).unwrap() {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            if metadata.is_dir() {
                waiting.push(entry.path());
                continue;
            }
            match kinds.iter_mut().find(|kind| kind.0 == name) {
                Some(kind) => kind.1 += metadata.len(),
                None => kinds.push((name.clone(), metadata.len())),
            }
        }
    }
    kinds.sort();
    kinds
}

fn size_of(directory: &PathBuf) -> u64 {
    let mut size = 0;
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let metadata = entry.metadata().unwrap();
        size += match metadata.is_dir() {
            true => size_of(&entry.path()),
            false => metadata.len(),
        };
    }
    size
}

/// A store on a local disk with one thread never waits for anyone else, so a future that is
/// not ready is polled again.
fn wait<T>(future: impl Future<Output = visaldb::Result<T>>) -> T {
    let mut future = pin!(future);
    loop {
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(result) => return result.unwrap(),
            Poll::Pending => std::thread::yield_now(),
        }
    }
}
