//! Time series whose rows are in blocks. The same rows are in a normal table, and every
//! query must return the same from both: sealing changes where rows are, and nothing else.

use super::*;
use crate::{
    relational::{Timestamp, blocks, find_table},
    rows_read,
    test_util::{Random, for_long, with_seed},
};

/// What the column is that says which series a row belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kind {
    Integer,
    Text,
    Uuid,
    /// The table is one series, and the column is like any other.
    Nothing,
}

/// A time series `s` and a normal table `n` with the same rows, and `devices` to join.
pub(super) struct Pair {
    pub db: Db,
    pub random: Random,
    kind: Kind,
    /// The devices, as they are written in SQL.
    devices: Vec<String>,
    /// The time of the last row, in seconds.
    time: i64,
    rows: usize,
    /// The columns that were added later.
    added: usize,
    /// If set, times are not one after the other. They are this time, in seconds, less a
    /// number of hours below `limit`, less half an hour. So no row is near a whole hour.
    pub grid: Option<i64>,
    pub limit: usize,
}

const START: i64 = 1_723_716_000; // 2024-08-15 10:00

pub(super) fn time(seconds: i64) -> String {
    let time = Timestamp::new(seconds * 1_000_000).unwrap();
    format!("TIMESTAMPTZ '{time}+00'")
}

impl Pair {
    pub(super) fn new(seed: u64, kind: Kind, seal_rows: usize, block_rows: usize) -> Self {
        let db = Database::new(MemoryStore::new()).with_seal_size(seal_rows, block_rows);
        let (kind_type, series) = match kind {
            Kind::Integer => ("BIGINT", "SERIES (dev, time)"),
            Kind::Text => ("TEXT", "SERIES (dev, time)"),
            Kind::Uuid => ("UUID", "SERIES (dev, time)"),
            Kind::Nothing => ("BIGINT", "SERIES (time)"),
        };
        let columns = "n INT, small SMALLINT, r REAL, ok BOOLEAN, name TEXT, id UUID, day DATE, \
                       price DECIMAL(10, 2), other TIMESTAMPTZ(3)";
        let not_null = match kind {
            Kind::Nothing => "",
            _ => "NOT NULL",
        };
        for sql in [
            format!(
                "CREATE TIMESERIES TABLE s (dev {kind_type}, time TIMESTAMPTZ, {columns}, {series})"
            ),
            format!(
                "CREATE TABLE n (dev {kind_type} {not_null}, time TIMESTAMPTZ NOT NULL, {columns})"
            ),
            format!("CREATE TABLE devices (id {kind_type} PRIMARY KEY, room TEXT)"),
        ] {
            run(&db, &sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
        let devices: Vec<String> = (0..12)
            .map(|device| match kind {
                Kind::Integer | Kind::Nothing => (device as i64 * 7 - 20).to_string(),
                Kind::Text => format!("'d{}'", "x".repeat(device % 4) + &device.to_string()),
                Kind::Uuid => format!(
                    "'{:08x}-0000-4000-8000-00000000000{device:x}'",
                    255 - device * 20
                ),
            })
            .collect();
        // Not every device has a row here, and one has no rows there.
        for (number, device) in devices.iter().enumerate().skip(2) {
            let sql = format!(
                "INSERT INTO devices VALUES ({device}, 'room {}')",
                number % 3
            );
            run(&db, &sql).unwrap();
        }
        let extra = match kind {
            Kind::Integer | Kind::Nothing => "1000".to_owned(),
            Kind::Text => "'none'".to_owned(),
            Kind::Uuid => "'ffffffff-0000-4000-8000-000000000000'".to_owned(),
        };
        run(
            &db,
            &format!("INSERT INTO devices VALUES ({extra}, 'empty')"),
        )
        .unwrap();
        Self {
            db,
            random: Random::from_seed(seed),
            kind,
            devices,
            time: START,
            rows: 0,
            added: 0,
            grid: None,
            limit: 2400,
        }
    }

    fn device(&mut self) -> String {
        // Some devices send far more than others.
        let device = self
            .random
            .below(self.devices.len())
            .min(self.random.below(self.devices.len()));
        self.devices[device].clone()
    }

    fn some_time(&mut self) -> String {
        if let Some(start) = self.grid {
            let hours = self.random.below(2500) as i64;
            return time(start - hours * 3600 - [0, 1800, 3599][self.random.below(3)]);
        }
        let span = (self.time - START).max(60) as usize;
        time(START - 30 + self.random.below(span + 60) as i64)
    }

    /// Returns one row, as it is written in VALUES.
    pub(super) fn row(&mut self) -> String {
        let random = &mut self.random;
        // Mostly later than the one before, sometimes the same, and sometimes much earlier.
        self.time = match self.grid {
            Some(start) => start - random.below(self.limit.max(1)) as i64 * 3600 - 1800,
            None => {
                self.time
                    + match random.below(10) {
                        0 => 0,
                        1 => -(random.below(600) as i64),
                        _ => random.below(30) as i64,
                    }
            }
        };
        let at = time(self.time);
        let or_null = |value: String, random: &mut Random| match random.below(8) {
            0 => "NULL".to_owned(),
            _ => value,
        };
        let random = &mut self.random;
        let n = or_null((random.below(2000) as i64 - 1000).to_string(), random);
        let small = or_null(random.below(5).to_string(), random);
        let real = [
            "0.0",
            "-0.0",
            "21.5",
            "21.75",
            "1e300",
            "-3.25",
            "0.1",
            "-1e-300",
            "123456789.125",
        ];
        let r = or_null(real[random.below(real.len())].to_owned(), random);
        let ok = or_null((random.below(2) == 0).to_string(), random);
        let names = [
            "",
            "a",
            "kitchen",
            "é",
            "a long name that is here more than once",
            "Z",
        ];
        let name = or_null(format!("'{}'", names[random.below(names.len())]), random);
        let id = or_null(
            format!("'{:08x}-1111-4111-8111-111111111111'", random.below(40)),
            random,
        );
        let day = or_null(
            format!("DATE '2024-0{}-1{}'", 1 + random.below(9), random.below(10)),
            random,
        );
        let price = or_null(
            format!(
                "{}.{:02}",
                random.below(500) as i64 - 100,
                random.below(100)
            ),
            random,
        );
        let other = or_null(time(self.time + random.below(100) as i64), random);
        let device = match (self.kind, self.random.below(8)) {
            (Kind::Nothing, 0) => "NULL".to_owned(),
            _ => self.device(),
        };
        let added: String = (0..self.added)
            .map(|_| format!(", {}", self.random.below(4)))
            .collect();
        format!(
            "({device}, {at}, {n}, {small}, {r}, {ok}, {name}, {id}, {day}, {price}, {other}{added})"
        )
    }

    /// Adds the same rows to both tables.
    pub(super) fn insert(&mut self, count: usize) {
        let rows: Vec<String> = (0..count).map(|_| self.row()).collect();
        let rows = rows.join(", ");
        for table in ["s", "n"] {
            let sql = format!("INSERT INTO {table} VALUES {rows}");
            run(&self.db, &sql).unwrap_or_else(|error| panic!("{error}: {sql}"));
        }
        self.rows += count;
    }

    /// Runs a query on both tables, where `{t}` is the table, and compares the rows. They
    /// can come in any order.
    pub(super) fn compare(&self, query: &str) {
        let rows = |table: &str| {
            let sql = query.replace("{t}", table);
            let result = run(&self.db, &sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            let rows = result.rows.iter().map(|row| {
                let values: Vec<_> = row.iter().map(show).collect();
                values.join("|")
            });
            let mut rows: Vec<String> = rows.collect();
            rows.sort();
            rows
        };
        let (normal, series) = (rows("n"), rows("s"));
        assert_eq!(
            series,
            normal,
            "{query}\n{:?}, {} rows, {:?}",
            self.kind,
            self.rows,
            self.places()
        );
    }

    fn condition(&mut self) -> String {
        let (a, b, c) = (self.device(), self.device(), self.device());
        let (from, to) = (self.some_time(), self.some_time());
        let number = self.random.below(2000) as i64 - 1000;
        match self.random.below(24) {
            0..=2 => format!("dev = {a}"),
            3 => format!("dev IN ({a}, {b}, {c})"),
            4 => format!("dev > {a}"),
            5 => format!("dev <= {a}"),
            6 => format!("dev BETWEEN {a} AND {b}"),
            7 => format!("dev <> {a}"),
            8 | 9 => format!("time >= {from}"),
            10 => format!("time < {from}"),
            11 => format!("time > {from} AND time <= {to}"),
            12 => format!("time BETWEEN {from} AND {to}"),
            13 => format!("time = {from}"),
            14 => format!("time > {from} - INTERVAL '5 minutes'"),
            15 => format!("time_bucket('10 minutes', time) = time_bucket('10 minutes', {from})"),
            16 => format!("n < {number}"),
            17 => "ok".to_owned(),
            18 => "name = 'kitchen'".to_owned(),
            19 => "r IS NULL".to_owned(),
            20 => "price > 5".to_owned(),
            21 => "dev IS NULL".to_owned(),
            22 => format!("other > {from}"),
            _ => "false".to_owned(),
        }
    }

    fn conditions(&mut self) -> String {
        let count = self.random.below(4);
        if count == 0 {
            return "true".to_owned();
        }
        let mut all = self.condition();
        for _ in 1..count {
            let next = self.condition();
            all = match self.random.below(4) {
                0 => format!("({all} OR {next})"),
                _ => format!("{all} AND {next}"),
            };
        }
        all
    }

    /// A condition that can be true for all rows of a block: only the time and the device.
    fn limits(&mut self) -> String {
        let (a, b) = (self.device(), self.device());
        let (from, to) = (self.some_time(), self.some_time());
        let time = match self.random.below(7) {
            0 => format!("time >= {from}"),
            1 => format!("time > {from} AND time <= {to}"),
            2 => format!("time BETWEEN {from} AND {to}"),
            3 => format!("time < {from}"),
            4 => format!("time = {from}"),
            5 => format!("time >= {from} AND time < {to} AND time <> {from}"),
            _ => "true".to_owned(),
        };
        let device = match self.random.below(8) {
            0 => format!("dev = {a}"),
            1 => format!("dev IN ({a}, {b})"),
            2 => format!("dev >= {a}"),
            3 => format!("dev = {a} AND dev < {b}"),
            _ => "true".to_owned(),
        };
        // A condition on another column is asked of each value of the column.
        let number = self.random.below(2000) as i64 - 1000;
        let value = match self.random.below(16) {
            0 => format!(" AND n < {number}"),
            1 => " AND r > 21.6".to_owned(),
            2 => " AND small IN (1, 3)".to_owned(),
            3 => " AND ok".to_owned(),
            4 => format!(" AND n BETWEEN {number} AND {}", number + 500),
            5 => " AND r IS NULL".to_owned(),
            6 => " AND price > 5 AND r <= 21.5".to_owned(),
            7 => " AND NOT ok AND small = 2".to_owned(),
            8 => " AND day >= DATE '2024-03-15'".to_owned(),
            9 => " AND r = 0.0".to_owned(),
            10 => " AND name = 'kitchen'".to_owned(),
            11 => format!(" AND other > {from}"),
            _ => String::new(),
        };
        format!("{time} AND {device}{value}")
    }

    /// Returns two queries on the time series that must give the same: one that can add the
    /// rows of a block as columns, and one that cannot, as it calculates with each value. A
    /// sum of reals depends on the order of the rows, so the normal table is no help here.
    pub(super) fn both_ways(&mut self) -> (String, String) {
        let condition = match self.random.below(4) {
            0 => self.conditions(),
            _ => self.limits(),
        };
        let (keys, group) = match self.random.below(6) {
            0 => ("dev, ", "GROUP BY dev"),
            1 => ("time_bucket('5 minutes', time) AS b, ", "GROUP BY b"),
            2 => ("dev, date_trunc('hour', time) AS b, ", "GROUP BY dev, b"),
            3 => ("time, ", "GROUP BY time"),
            _ => ("", ""),
        };
        let added = match self.added {
            0 => "",
            _ => ", sum({c1}), avg({c1}), count({c1}), max({c1})",
        };
        let query = format!(
            "SELECT {keys}count(*), sum({{r}}), avg({{r}}), min({{r}}), max({{r}}), count({{r}}), \
             sum({{n}}), avg({{n}}), min({{n}}), max({{small}}), avg({{small}}), min({{day}}), \
             max({{other}}), count({{other}}), min({{time}}), count({{dev}}){added} \
             FROM s WHERE {condition} {group}"
        );
        // Times and devices are the same when they are read from a row.
        let (mut columns, mut rows) = (query.clone(), query);
        for (name, calculated) in [
            ("r", "r * 1"),
            ("n", "n + 0"),
            ("small", "small + 0"),
            ("c1", "c1 + 0"),
            ("day", "coalesce(day, day)"),
            ("other", "coalesce(other, other)"),
            ("time", "coalesce(time, time)"),
            ("dev", "coalesce(dev, dev)"),
        ] {
            columns = columns.replace(&format!("{{{name}}}"), name);
            rows = rows.replace(&format!("{{{name}}}"), calculated);
        }
        (columns, rows)
    }

    /// Runs both queries of `both_ways`, and compares their rows to the last bit.
    pub(super) fn compare_both_ways(&mut self) {
        let (columns, by_row) = self.both_ways();
        let found = |sql: &str| {
            let result = run(&self.db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            let rows = result.rows.iter().map(|row| {
                let values = row.iter().map(|value| match value {
                    Value::Real(real) => format!("{:016x}", real.to_bits()),
                    value => show(value),
                });
                values.collect::<Vec<_>>().join("|")
            });
            let mut rows: Vec<String> = rows.collect();
            rows.sort();
            rows
        };
        assert_eq!(
            found(&columns),
            found(&by_row),
            "{columns}\n{:?}, {} rows, {:?}",
            self.kind,
            self.rows,
            self.places()
        );
    }

    pub(super) fn query(&mut self) -> String {
        let condition = match self.random.below(3) {
            0 => self.limits(),
            _ => self.conditions(),
        };
        let order = "dev, time, n, small, r, ok, name, id, day, price, other";
        let (limit, offset) = (self.random.below(12), self.random.below(12));
        match self.random.below(34) {
            // The last row of each series, and what looks like it.
            31 => format!(
                "SELECT DISTINCT ON (dev) dev, time, n, name FROM {{t}} WHERE {condition} ORDER BY dev, time DESC, {order}"
            ),
            32 => format!(
                "SELECT DISTINCT ON (dev) dev, time FROM {{t}} WHERE {condition} ORDER BY dev DESC, time DESC LIMIT {limit} OFFSET {offset}"
            ),
            33 => format!(
                "SELECT DISTINCT ON (dev) dev, time, n, r FROM {{t}} WHERE {condition} ORDER BY dev, time, {order}"
            ),
            27 => format!(
                "SELECT count(*), count(n), sum(n), avg(n), min(n), max(n), sum(small), min(day), max(other), count(r) FROM {{t}} WHERE {condition}"
            ),
            28 => format!(
                "SELECT dev, count(*), sum(n), min(time), max(small), avg(n) FROM {{t}} WHERE {condition} GROUP BY dev"
            ),
            29 => format!(
                "SELECT time_bucket('5 minutes', time) AS b, dev, avg(n), count(small), max(day) FROM {{t}} WHERE {condition} GROUP BY b, dev"
            ),
            30 => format!(
                "SELECT date_trunc('hour', time) AS b, sum(n), count(*) FROM {{t}} WHERE {condition} GROUP BY b HAVING count(*) > {limit}"
            ),
            22 => format!(
                "SELECT count(*), min(time), max(time), count(time) FROM {{t}} WHERE {condition}"
            ),
            23 => format!(
                "SELECT time_bucket('5 minutes', time) AS b, count(*), min(time), max(time) FROM {{t}} WHERE {condition} GROUP BY b"
            ),
            24 => format!(
                "SELECT date_trunc('hour', time_bucket('90 seconds', time)) AS b, count(time), max(time) FROM {{t}} WHERE {condition} GROUP BY b HAVING count(*) > {limit}"
            ),
            25 => format!(
                "SELECT time, count(*), max(time) FROM {{t}} WHERE {condition} GROUP BY time"
            ),
            26 => format!(
                "SELECT max(time), count(DISTINCT time), min(time + INTERVAL '1 hour') FROM {{t}} WHERE {condition}"
            ),
            0 | 1 => format!("SELECT * FROM {{t}} WHERE {condition}"),
            2 => format!("SELECT time, r, name FROM {{t}} WHERE {condition}"),
            3 | 4 => format!("SELECT count(*) FROM {{t}} WHERE {condition}"),
            5 => "SELECT count(*) FROM {t}".to_owned(),
            6 => format!(
                "SELECT count(*), count(r), count(time), count(dev) FROM {{t}} WHERE {condition}"
            ),
            7 => format!(
                "SELECT min(time), max(time), min(n), max(n), sum(n), sum(price) FROM {{t}} WHERE {condition}"
            ),
            8 => "SELECT min(time), max(time), count(*) FROM {t}".to_owned(),
            9 => format!(
                "SELECT dev, count(*), min(time), max(n), sum(small) FROM {{t}} WHERE {condition} GROUP BY dev"
            ),
            10 => format!(
                "SELECT time_bucket('5 minutes', time) AS b, count(*), min(price) FROM {{t}} WHERE {condition} GROUP BY b"
            ),
            11 => format!(
                "SELECT * FROM {{t}} WHERE {condition} ORDER BY {order} LIMIT {limit} OFFSET {offset}"
            ),
            12 => format!(
                "SELECT count(*) FROM (SELECT * FROM {{t}} WHERE {condition} LIMIT {limit} OFFSET {offset}) q"
            ),
            13 => format!(
                "SELECT count(*) FROM (SELECT 1 FROM {{t}} OFFSET {}) q",
                offset * 20
            ),
            14 => format!(
                "SELECT d.room, count(*), max(t.time) FROM devices d JOIN {{t}} t ON t.dev = d.id WHERE {} GROUP BY d.room",
                condition
            ),
            15 => "SELECT d.id, count(t.time) FROM devices d LEFT JOIN {t} t ON t.dev = d.id AND t.n > 0 GROUP BY d.id"
                .to_owned(),
            16 => format!(
                "SELECT t.time, d.room FROM {{t}} t LEFT JOIN devices d ON d.id = t.dev WHERE {}",
                condition
            ),
            17 => format!("SELECT DISTINCT dev, ok FROM {{t}} WHERE {condition}"),
            18 => format!(
                "SELECT DISTINCT ON (dev) dev, time FROM {{t}} WHERE {condition} ORDER BY dev, time DESC"
            ),
            19 => format!(
                "SELECT id FROM devices d WHERE EXISTS (SELECT 1 FROM {{t}} t WHERE t.dev = d.id AND {})",
                condition
            ),
            20 => format!(
                "SELECT dev, time FROM {{t}} WHERE {condition} ORDER BY time DESC, {order} LIMIT {limit}"
            ),
            _ => format!(
                "SELECT name, count(*) FROM {{t}} WHERE {condition} GROUP BY name HAVING count(*) > {limit}"
            ),
        }
    }

    /// Returns how many rows are recent ones, how many seals there are, and how many rows
    /// those have.
    fn places(&self) -> (u64, usize, usize) {
        let snapshot = wait(self.db.read(MAIN_BRANCH)).unwrap();
        let table = wait(find_table(&snapshot, "s")).unwrap();
        let seals = wait(blocks::seals(&snapshot, &table)).unwrap();
        let recent = rows(&self.db, "SELECT count(*) FROM s")
            .parse::<u64>()
            .unwrap();
        let sealed: usize = seals.iter().map(blocks::Seal::rows).sum();
        (recent - sealed as u64, seals.len(), sealed)
    }
}

/// Rows come, seals move them, columns are added, and after each step some queries run.
fn both_tables_answer_the_same(seed: u64, steps: usize) {
    let kinds = [Kind::Integer, Kind::Text, Kind::Uuid, Kind::Nothing];
    let mut sizes = Random::from_seed(seed ^ 0x5eed);
    let kind = kinds[sizes.below(4)];
    let seal_rows = [1, 7, 40, 64, 300][sizes.below(5)];
    let block_rows = [1, 3, 10, 64, 1000][sizes.below(5)];
    let mut pair = Pair::new(seed, kind, seal_rows, block_rows);
    for _ in 0..steps {
        match pair.random.below(40) {
            0 if pair.added < 3 => {
                pair.added += 1;
                let column = format!("c{}", pair.added);
                let default = ["", " DEFAULT 7", " DEFAULT 0"][pair.random.below(3)];
                for table in ["s", "n"] {
                    let sql = format!("ALTER TABLE {table} ADD COLUMN {column} INT{default}");
                    run(&pair.db, &sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
                }
            }
            _ => {
                let count = match pair.random.below(6) {
                    0 => 1,
                    1 => pair.random.below(200) + 1,
                    _ => pair.random.below(30) + 1,
                };
                pair.insert(count);
            }
        }
        for _ in 0..6 {
            let query = pair.query();
            pair.compare(&query);
        }
        for _ in 0..3 {
            pair.compare_both_ways();
        }
    }
    pair.compare("SELECT * FROM {t}");
    let (recent, seals, sealed) = pair.places();
    assert!(
        recent < seal_rows as u64,
        "{recent} recent rows, and a seal has {seal_rows}"
    );
    assert_eq!(sealed, seals * seal_rows);
    assert_eq!(recent as usize + sealed, pair.rows);
    check_integrity(&pair.db);
}

#[test]
fn a_time_series_in_blocks_answers_like_a_normal_table() {
    for seed in 0..24 {
        with_seed(seed, || both_tables_answer_the_same(seed, 40));
    }
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn a_time_series_in_blocks_answers_like_a_normal_table_with_new_seeds() {
    for_long(|seed| both_tables_answer_the_same(seed, 60));
}

pub(super) fn series_table(db: &Db) -> crate::relational::Table {
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    wait(find_table(&snapshot, "s")).unwrap()
}

pub(super) fn seals(db: &Db) -> Vec<blocks::Seal> {
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    wait(blocks::seals(&snapshot, &series_table(db))).unwrap()
}

/// 12 devices, a row from each every 10 seconds, in the order of the time.
fn readings(db: &Db, from: usize, rows: usize) {
    let values: Vec<String> = (from..from + rows)
        .map(|i| format!("({}, {}, {i})", i % 12, time(START + (i / 12 * 10) as i64)))
        .collect();
    run(db, &format!("INSERT INTO s VALUES {}", values.join(", "))).unwrap();
}

fn small() -> Db {
    let db = Database::new(MemoryStore::new()).with_seal_size(1200, 100);
    run(
        &db,
        "CREATE TIMESERIES TABLE s (dev BIGINT, time TIMESTAMPTZ, n INT, SERIES (dev, time))",
    )
    .unwrap();
    db
}

#[test]
fn rows_are_sealed_once_there_are_enough() {
    let db = small();
    readings(&db, 0, 1199);
    assert!(seals(&db).is_empty());
    readings(&db, 1199, 1);
    let found = seals(&db);
    assert_eq!(found.len(), 1);
    assert_eq!(
        (found[0].number, found[0].columns, found[0].blocks.len()),
        (1, 3, 12)
    );
    // Sorted by device and then by time: each block is one device, with all its times.
    for (device, block) in found[0].blocks.iter().enumerate() {
        let device = Value::Integer(device as i64);
        assert_eq!(block.rows, 100);
        assert_eq!(block.series, Some((device.clone(), device)));
        assert_eq!(show(&block.time.0), "2024-08-15 10:00:00+00");
        assert_eq!(show(&block.time.1), "2024-08-15 10:16:30+00");
    }
    // Many rows in one commit are several seals, and what is left stays.
    readings(&db, 1200, 3000);
    let found = seals(&db);
    assert_eq!(
        found.iter().map(|seal| seal.number).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT count(*), count(DISTINCT n), min(n), max(n) FROM s"
        ),
        "4200|4200|0|4199"
    );
    check_integrity(&db);
}

#[test]
fn blocks_that_cannot_match_are_not_read() {
    let db = small();
    readings(&db, 0, 6000);
    assert_eq!(seals(&db).len(), 5);
    let read = |sql: &str| {
        let before = rows_read();
        let result = rows(&db, sql);
        (result, rows_read() - before)
    };
    // The whole table is counted from the entries of the seals.
    assert_eq!(read("SELECT count(*) FROM s"), ("6000".to_owned(), 0));
    assert_eq!(read("SELECT count(n) FROM s"), ("6000".to_owned(), 6000));
    // One device is one block in each seal.
    assert_eq!(
        read("SELECT count(n) FROM s WHERE dev = 7"),
        ("500".to_owned(), 500)
    );
    assert_eq!(
        read("SELECT count(n) FROM s WHERE dev IN (2, 7)"),
        ("1000".to_owned(), 1000)
    );
    assert_eq!(
        read("SELECT count(n) FROM s WHERE dev > 10"),
        ("500".to_owned(), 500)
    );
    assert_eq!(
        read("SELECT count(*) FROM s WHERE dev = 99"),
        ("0".to_owned(), 0)
    );
    // A time is in one seal.
    let (count, read_rows) = read(&format!(
        "SELECT count(*) FROM s WHERE time >= {}",
        time(START + 4900)
    ));
    assert_eq!((count.as_str(), read_rows), ("120", 1200));
    let (count, read_rows) = read(&format!(
        "SELECT count(*) FROM s WHERE dev = 3 AND time < {}",
        time(START + 20)
    ));
    assert_eq!((count.as_str(), read_rows), ("2", 100));
    let (count, read_rows) = read(&format!(
        "SELECT count(*) FROM s WHERE time < {}",
        time(START)
    ));
    assert_eq!((count.as_str(), read_rows), ("0", 0));
    // The edges belong to the block.
    let (count, read_rows) = read(&format!(
        "SELECT count(*) FROM s WHERE dev = 11 AND time = {}",
        time(START + 990)
    ));
    assert_eq!((count.as_str(), read_rows), ("1", 100));
    let (count, _) = read(&format!(
        "SELECT count(*) FROM s WHERE time <= {}",
        time(START)
    ));
    assert_eq!(count, "12");
    // A condition on another column cannot skip anything.
    assert_eq!(
        read("SELECT count(*) FROM s WHERE n = 5"),
        ("1".to_owned(), 6000)
    );
    // With a join, the rows of the time series are read once.
    run(&db, "CREATE TABLE devices (id BIGINT PRIMARY KEY)").unwrap();
    run(&db, "INSERT INTO devices VALUES (1), (2), (3)").unwrap();
    let (count, read_rows) = read("SELECT count(*) FROM devices d JOIN s ON s.dev = d.id");
    assert_eq!(count, "1500");
    assert!(read_rows <= 6003, "{read_rows}");
}

#[test]
fn a_block_whose_rows_all_match_is_answered_from_its_seal() {
    let db = small();
    // Five seals of 1000 seconds each, and 60 recent rows.
    readings(&db, 0, 6060);
    assert_eq!(seals(&db).len(), 5);
    let read = |sql: String| {
        let before = rows_read();
        let result = rows(&db, &sql);
        (result, rows_read() - before)
    };
    let found = |result: &str, read_rows: u64| (result.to_owned(), read_rows);
    let from = time(START + 1000);
    let to = time(START + 3000);
    // Three seals are from the time on, and all of two are before the end. The recent rows
    // are always read.
    assert_eq!(
        read(format!("SELECT count(*) FROM s WHERE time >= {from}")),
        found("4860", 60)
    );
    assert_eq!(
        read(format!(
            "SELECT count(*) FROM s WHERE time >= {from} AND time < {to}"
        )),
        found("2400", 60)
    );
    // An end in the middle of a seal: that one is read.
    let middle = time(START + 3500);
    assert_eq!(
        read(format!(
            "SELECT count(*) FROM s WHERE time >= {from} AND time < {middle}"
        )),
        found("3000", 1260)
    );
    // The edges: a block whose greatest time is the end is not all before it.
    let last = time(START + 2990);
    assert_eq!(
        read(format!("SELECT count(*) FROM s WHERE time < {last}")),
        found("3588", 1260)
    );
    assert_eq!(
        read(format!("SELECT count(*) FROM s WHERE time <= {last}")),
        found("3600", 60)
    );
    assert_eq!(
        read(format!("SELECT count(*) FROM s WHERE time > {from}")),
        found("4848", 1260)
    );
    // The first and the last time, and how many, are known for each block.
    assert_eq!(
        read("SELECT min(time), max(time), count(time), count(*) FROM s".to_owned()),
        found(
            "2024-08-15 10:00:00+00|2024-08-15 11:24:00+00|6060|6060",
            60
        )
    );
    assert_eq!(
        read(format!(
            "SELECT min(time), max(time) FROM s WHERE time >= {from} AND time < {to}"
        )),
        found("2024-08-15 10:16:40+00|2024-08-15 10:49:50+00", 60)
    );
    // A block of one device, for that device.
    assert_eq!(
        read("SELECT count(*), max(time) FROM s WHERE dev = 7".to_owned()),
        found("505|2024-08-15 11:24:00+00", 60)
    );
    assert_eq!(
        read(format!(
            "SELECT count(*) FROM s WHERE dev IN (2, 7) AND time >= {from}"
        )),
        found("810", 60)
    );
    // Groups by the time: a block whose rows are all in one group is not read. An hour has
    // three whole seals, and those around its end are read.
    assert_eq!(
        read(
            "SELECT count(*), min(time) FROM s GROUP BY date_trunc('hour', time) ORDER BY 2"
                .to_owned()
        ),
        found(
            "4320|2024-08-15 10:00:00+00, 1740|2024-08-15 11:00:00+00",
            1260
        )
    );
    assert_eq!(
        read("SELECT count(*) FROM s GROUP BY time_bucket('1 day', time)".to_owned()),
        found("6060", 60)
    );
    // What needs more than that reads the rows.
    for (sql, result) in [
        ("SELECT count(n) FROM s", "6060"),
        ("SELECT count(DISTINCT time) FROM s", "505"),
        ("SELECT max(n) FROM s", "6059"),
        (
            "SELECT min(time + INTERVAL '1 hour') FROM s",
            "2024-08-15 11:00:00+00",
        ),
        ("SELECT count(*) FROM s WHERE n >= 0", "6060"),
        (
            "SELECT count(*) FROM s WHERE time >= TIMESTAMPTZ '2024-01-01 00:00:00+00' AND n >= 0",
            "6060",
        ),
        (
            "SELECT count(*) FROM s WHERE dev = 7 OR time < TIMESTAMPTZ '2024-01-01 00:00:00+00'",
            "505",
        ),
    ] {
        let (found, read_rows) = read(sql.to_owned());
        assert_eq!(found, result, "{sql}");
        assert!(read_rows >= 500, "{sql}: {read_rows}");
    }
    // Blocks that are skipped as a whole are not read: only the one where the skipping ends,
    // and those whose rows are returned.
    assert_eq!(
        read(format!(
            "SELECT count(*) FROM (SELECT 1 FROM s WHERE time >= {from} OFFSET 3600) q"
        )),
        found("1260", 1360)
    );
}

#[test]
fn the_last_row_of_each_series_is_found_without_reading_the_others() {
    let db = small();
    // A device that has one row only, from long ago.
    let long_ago = time(START - 50);
    run(&db, &format!("INSERT INTO s VALUES (99, {long_ago}, -1)")).unwrap();
    // Five seals, each of one block for a device, but for the last block of the first seal,
    // which has the old device too. And 61 recent rows.
    readings(&db, 0, 6060);
    assert_eq!(seals(&db).len(), 5);
    let read = |sql: String| {
        let before = rows_read();
        let result = rows(&db, &sql);
        (result, rows_read() - before)
    };
    // What 12 devices have from a number on, and the old device.
    let found = |from: usize, read_rows: u64| {
        let devices: Vec<_> = (0..12)
            .map(|device| format!("{device}|{}", from + device))
            .collect();
        (devices.join(", ") + ", 99|-1", read_rows)
    };
    let last = "SELECT DISTINCT ON (dev) dev, n FROM s";
    // The recent rows, and the times of the newest seal. Older blocks of these devices are
    // passed over by what their seal says. The block with the old device is read: its
    // series, its times, and its rows. So are the blocks of the newest seal.
    assert_eq!(
        read(format!("{last} ORDER BY dev, time DESC")),
        found(6048, 61 + 1200 + 100 + 100 + 1200 + 100)
    );
    // Until a time: device 11 has its last row in the fourth seal, and the others in the
    // third.
    let until = time(START + 3000);
    assert_eq!(
        read(format!(
            "{last} WHERE time < {until} ORDER BY dev, time DESC, n"
        )),
        found(3588, 61 + 100 + 1100 + 100 + 100 + 100 + 1100 + 100)
    );
    // Some devices: one block of the newest seal, and the block with the old device.
    assert_eq!(
        read(format!(
            "{last} WHERE dev IN (3, 99) ORDER BY dev DESC, time DESC"
        )),
        ("99|-1, 3|6051".to_owned(), 61 + 100 + 100 + 100 + 100 + 100)
    );
    // The first row of each, or with a condition on a value, reads all rows.
    assert_eq!(read(format!("{last} ORDER BY dev, time")), found(0, 6061));
    assert_eq!(
        read(format!("{last} WHERE n < 3000 ORDER BY dev, time DESC")).1,
        6061
    );
    // And so does what counts the rows of a device: its recent rows and its five blocks.
    let numbered = "SELECT DISTINCT ON (dev) dev, row_number() OVER (PARTITION BY dev ORDER BY time) \
                    FROM s WHERE dev = 3 ORDER BY dev, time DESC";
    assert_eq!(read(numbered.to_owned()), ("3|505".to_owned(), 61 + 500));
}

#[test]
fn sums_and_averages_of_a_block_are_calculated_on_its_columns() {
    use crate::sql::execute::columns::blocks_added;

    let db = small();
    // Five seals of 12 blocks, each of one device, and 60 recent rows.
    readings(&db, 0, 6060);
    let read = |sql: String| {
        let before = blocks_added();
        let result = rows(&db, &sql);
        (result, blocks_added() - before)
    };
    let found = |result: &str, blocks: u64| (result.to_owned(), blocks);
    assert_eq!(
        read("SELECT sum(n), avg(n), min(n), max(n), count(n), count(*) FROM s".to_owned()),
        found("18358770|3029.5|0|6059|6060|6060", 60)
    );
    // Blocks of other devices and other times are not read at all.
    assert_eq!(
        read("SELECT sum(n), count(*) FROM s WHERE dev = 7".to_owned()),
        found("1530655|505", 5)
    );
    let from = time(START + 1000);
    let middle = time(START + 3500);
    assert_eq!(
        read(format!(
            "SELECT max(n) FROM s WHERE time >= {from} AND time < {middle}"
        )),
        found("4199", 36)
    );
    // In groups: by the device, by the time, and by both.
    assert_eq!(
        read("SELECT dev, max(n) FROM s WHERE dev IN (2, 7) GROUP BY dev ORDER BY dev".to_owned()),
        found("2|6050, 7|6055", 10)
    );
    assert_eq!(
        read(
            "SELECT date_trunc('hour', time) AS hour, count(n), max(n) FROM s GROUP BY hour \
             ORDER BY hour"
                .to_owned()
        ),
        found(
            "2024-08-15 10:00:00+00|4320|4319, 2024-08-15 11:00:00+00|1740|6059",
            60
        )
    );
    assert_eq!(
        read(
            "SELECT dev, time_bucket('1 hour', time) AS hour, sum(n) FROM s WHERE dev < 2 \
             GROUP BY dev, hour ORDER BY dev, hour"
                .to_owned()
        ),
        found(
            "0|2024-08-15 10:00:00+00|775440, 0|2024-08-15 11:00:00+00|751680, \
             1|2024-08-15 10:00:00+00|775800, 1|2024-08-15 11:00:00+00|751825",
            10
        )
    );
    // Many groups in a block: one of 100 rows has 17 minutes. The end of a minute is
    // calculated, and not searched for, which would take too long.
    assert_eq!(
        read(
            "SELECT count(*), sum(c), max(n) FROM (SELECT time_bucket('1 minute', time) AS m, \
             count(*) AS c, max(n) AS n FROM s GROUP BY m) q"
                .to_owned()
        ),
        found("85|6060|6059", 60)
    );
    // A condition on another column is asked of each value of that column.
    assert_eq!(
        read("SELECT count(*), sum(n) FROM s WHERE n > 5 AND n <= 3000".to_owned()),
        found("2995|4501485", 60)
    );
    assert_eq!(
        read(format!(
            "SELECT count(*) FROM s WHERE dev = 7 AND time >= {from} AND n IN (1207, 1208, 5)"
        )),
        found("1", 4)
    );
    // What is not of this shape reads rows.
    for sql in [
        "SELECT sum(n + 1) FROM s",
        "SELECT count(DISTINCT n) FROM s",
        "SELECT sum(n) FROM s WHERE n IS NULL",
        "SELECT sum(n) FROM s WHERE n > 5 OR n < 2",
        "SELECT sum(n) FROM s WHERE n + 1 > 5",
        "SELECT n % 2, sum(n) FROM s GROUP BY n % 2",
        "SELECT sum(n) FROM s WHERE dev = 7 OR n = 3",
        "SELECT string_agg(n::text, ',') FROM s WHERE dev = 99",
        // A group for each time is too many for a block.
        "SELECT time, sum(n) FROM s GROUP BY time",
    ] {
        let (_, blocks) = read(sql.to_owned());
        assert_eq!(blocks, 0, "{sql}");
    }
}

#[test]
fn a_column_that_is_added_later_has_its_default_in_older_blocks() {
    let db = small();
    readings(&db, 0, 1200);
    all(
        &db,
        &[
            "ALTER TABLE s ADD COLUMN battery INT DEFAULT 100",
            "ALTER TABLE s ADD COLUMN note TEXT",
        ],
    );
    assert_eq!(
        rows(
            &db,
            "SELECT count(*), min(battery), max(battery), count(note) FROM s"
        ),
        "1200|100|100|0"
    );
    let values: Vec<String> = (0..1200)
        .map(|i| format!("({}, {}, {i}, 50, 'new')", i % 12, time(START + 5000 + i)))
        .collect();
    run(&db, &format!("INSERT INTO s VALUES {}", values.join(", "))).unwrap();
    let found = seals(&db);
    assert_eq!(
        found.iter().map(|seal| seal.columns).collect::<Vec<_>>(),
        [3, 5]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT battery, note, count(*) FROM s GROUP BY battery, note ORDER BY 1"
        ),
        "50|new|1200, 100|NULL|1200"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM s WHERE battery = 100 AND dev = 4"
        ),
        "100"
    );
    // What needs a value for each row that is there cannot be added, also if all are in
    // blocks. The time is one value for all of them, so that can.
    for sql in [
        "ALTER TABLE s ADD COLUMN code UUID DEFAULT gen_random_uuid()",
        "ALTER TABLE s ADD COLUMN must INT NOT NULL",
    ] {
        assert!(run(&db, sql).is_err(), "{sql}");
    }
    check_integrity(&db);
}

pub(super) fn all(db: &Db, statements: &[&str]) {
    for sql in statements {
        run(db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

#[test]
fn dropping_a_time_series_removes_its_blocks() {
    let db = small();
    readings(&db, 0, 2500);
    assert_eq!(seals(&db).len(), 2);
    all(
        &db,
        &[
            "ALTER TABLE s RENAME TO t",
            "ALTER TABLE t RENAME COLUMN dev TO device",
        ],
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM t WHERE device = 3"), "209");
    all(
        &db,
        &[
            "DROP TABLE t",
            "CREATE TIMESERIES TABLE s (dev BIGINT, time TIMESTAMPTZ, n INT, SERIES (dev, time))",
        ],
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM s"), "0");
    assert!(seals(&db).is_empty());
    check_integrity(&db);
}

/// Rows that come while a seal works have higher numbers than those that it read.
#[test]
fn rows_that_are_added_during_a_seal_are_no_conflict() {
    let db = small();
    let table = {
        // Not enough for a seal by itself.
        readings(&db, 0, 1000);
        series_table(&db)
    };
    let mut seal = wait(db.write(MAIN_BRANCH)).unwrap();
    assert_eq!(
        wait(blocks::seal(&mut seal, &table, 600, 100)).unwrap(),
        600
    );
    readings(&db, 1000, 100);
    wait(seal.commit()).unwrap();
    assert_eq!(seals(&db).len(), 1);
    assert_eq!(
        rows(&db, "SELECT count(*), count(DISTINCT n), max(n) FROM s"),
        "1100|1100|1099"
    );
    check_integrity(&db);
}

#[test]
fn of_two_seals_at_once_only_one_is_saved() {
    let db = small();
    readings(&db, 0, 1000);
    let table = series_table(&db);
    let mut one = wait(db.write(MAIN_BRANCH)).unwrap();
    let mut other = wait(db.write(MAIN_BRANCH)).unwrap();
    assert_eq!(wait(blocks::seal(&mut one, &table, 600, 100)).unwrap(), 600);
    assert_eq!(
        wait(blocks::seal(&mut other, &table, 300, 100)).unwrap(),
        300
    );
    wait(one.commit()).unwrap();
    assert!(matches!(wait(other.commit()), Err(Error::Conflict { .. })));
    assert_eq!(seals(&db).len(), 1);
    assert_eq!(
        rows(&db, "SELECT count(*), count(DISTINCT n) FROM s"),
        "1000|1000"
    );
    check_integrity(&db);
}

/// A transaction takes the number of its row when it adds it, and can commit much later.
/// Its row is then between rows that a seal has read, or has moved already.
#[test]
fn a_row_that_comes_late_with_an_early_number_is_kept() {
    for is_before_seal in [true, false] {
        let db = small();
        readings(&db, 0, 10);
        let mut late = db.connect(MAIN_BRANCH);
        wait(late.execute("BEGIN", &[])).unwrap();
        let insert = format!("INSERT INTO s VALUES (5, {}, -1)", time(START));
        wait(late.execute(&insert, &[])).unwrap();
        readings(&db, 10, 500);
        let table = series_table(&db);
        let mut seal = wait(db.write(MAIN_BRANCH)).unwrap();
        assert_eq!(
            wait(blocks::seal(&mut seal, &table, 400, 100)).unwrap(),
            400
        );
        if is_before_seal {
            // The seal read the place where the row now is, so it must not be saved.
            wait(late.execute("COMMIT", &[])).unwrap();
            assert!(matches!(wait(seal.commit()), Err(Error::Conflict { .. })));
            assert!(seals(&db).is_empty());
        } else {
            wait(seal.commit()).unwrap();
            wait(late.execute("COMMIT", &[])).unwrap();
            assert_eq!(seals(&db).len(), 1);
        }
        assert_eq!(
            rows(&db, "SELECT count(*), count(DISTINCT n), min(n) FROM s"),
            "511|511|-1"
        );
        // The next seal takes it, with the rows around it.
        let left = if is_before_seal { 511 } else { 111 };
        let mut next = wait(db.write(MAIN_BRANCH)).unwrap();
        assert_eq!(
            wait(blocks::seal(&mut next, &table, 1000, 100)).unwrap(),
            left
        );
        wait(next.commit()).unwrap();
        assert_eq!(
            rows(&db, "SELECT count(*) FROM s WHERE n = -1 AND dev = 5"),
            "1"
        );
        assert_eq!(
            rows(&db, "SELECT count(*), count(DISTINCT n), min(n) FROM s"),
            "511|511|-1"
        );
        check_integrity(&db);
    }
}

#[test]
fn a_reader_that_began_before_a_seal_sees_the_rows_where_they_were() {
    let db = small();
    readings(&db, 0, 1199);
    let before = wait(db.read(MAIN_BRANCH)).unwrap();
    readings(&db, 1199, 1);
    assert_eq!(seals(&db).len(), 1);
    let table = wait(find_table(&before, "s")).unwrap();
    assert!(wait(blocks::seals(&before, &table)).unwrap().is_empty());
    let recent = crate::relational::prefix_range(crate::relational::encode_key(table.id, &[]));
    assert_eq!(
        wait(crate::btree::Reader::estimate(&before, &recent)).unwrap(),
        1199
    );
    let now = wait(db.read(MAIN_BRANCH)).unwrap();
    assert_eq!(
        wait(crate::btree::Reader::estimate(&now, &recent)).unwrap(),
        0
    );
}

#[test]
fn a_time_series_is_sealed_on_its_branch_only() {
    let db = small();
    readings(&db, 0, 1000);
    run(&db, "CREATE BRANCH other").unwrap();
    let on = |branch: &str, sql: &str| {
        let result =
            wait(db.execute(branch, sql, &[])).unwrap_or_else(|error| panic!("{sql}: {error}"));
        result.rows[0]
            .iter()
            .map(show)
            .collect::<Vec<_>>()
            .join("|")
    };
    let values: Vec<String> = (0..300)
        .map(|i| format!("(1, {}, {})", time(START + i), 5000 + i))
        .collect();
    on(
        "other",
        &format!("INSERT INTO s VALUES {} RETURNING 1", values.join(", ")),
    );
    assert!(seals(&db).is_empty());
    assert_eq!(on("other", "SELECT count(*), max(n) FROM s"), "1300|5299");
    assert_eq!(
        on(MAIN_BRANCH, "SELECT count(*), max(n) FROM s"),
        "1000|999"
    );
    readings(&db, 1000, 300);
    assert_eq!(seals(&db).len(), 1);
    assert_eq!(
        on("other", "SELECT count(*), max(n), count(DISTINCT n) FROM s"),
        "1300|5299|1300"
    );
    assert_eq!(
        on(
            MAIN_BRANCH,
            "SELECT count(*), max(n), count(DISTINCT n) FROM s"
        ),
        "1300|1299|1300"
    );
    let other = wait(db.read("other")).unwrap();
    let table = wait(find_table(&other, "s")).unwrap();
    assert_eq!(wait(blocks::seals(&other, &table)).unwrap().len(), 1);
    assert!(
        wait(crate::relational::check_integrity(&other))
            .unwrap()
            .is_empty()
    );
    check_integrity(&db);
}

/// A block that is damaged in a way that its checksum does not show is an error, and never
/// other rows.
#[test]
fn a_block_that_does_not_fit_its_seal_is_an_error() {
    let db = small();
    readings(&db, 0, 1200);
    let table = series_table(&db);
    let blocks_id = table.series.as_ref().unwrap().blocks;
    let integer = Value::Integer;
    let key = |block, column| {
        crate::relational::encode_key(
            blocks_id,
            &[integer(1), integer(1), integer(block), integer(column)],
        )
    };
    // The times of another block, which has fewer rows: block 3 gets a column of 1 row.
    let one = crate::series::Column {
        values: crate::series::Values::Integers(vec![5]),
        nulls: Vec::new(),
    };
    let mut txn = wait(db.write(MAIN_BRANCH)).unwrap();
    wait(txn.put(&key(3, 2), &crate::series::encode(&one, &[]))).unwrap();
    // A column of reals where integers are.
    let reals = crate::series::Column {
        values: crate::series::Values::Reals(vec![0.5; 100]),
        nulls: Vec::new(),
    };
    wait(txn.put(&key(4, 2), &crate::series::encode(&reals, &[]))).unwrap();
    // A column that is gone.
    wait(txn.delete(&key(5, 2))).unwrap();
    wait(txn.commit()).unwrap();
    for device in [3, 4, 5] {
        let found = error(&db, &format!("SELECT sum(n) FROM s WHERE dev = {device}"));
        assert!(
            found.contains("a block of a time series is damaged"),
            "{found}"
        );
    }
    // What does not need the column still works, and so do the other blocks.
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM s WHERE dev = 3 AND time >= '2024-08-15 10:00+00'"
        ),
        "100"
    );
    assert_eq!(rows(&db, "SELECT count(n) FROM s WHERE dev = 6"), "100");
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    let problems = wait(crate::relational::check_integrity(&snapshot)).unwrap();
    assert_eq!(problems.len(), 4, "{problems:?}");
}

/// With the sizes that a database has if nothing else is said.
#[test]
fn a_seal_has_128_000_rows_in_blocks_of_2_000() {
    let db = Database::new(MemoryStore::new());
    all(
        &db,
        &[
            "CREATE TIMESERIES TABLE s (dev BIGINT, time TIMESTAMPTZ, temp REAL, SERIES (dev, time))",
            "CREATE TABLE n (dev BIGINT, time TIMESTAMPTZ, temp REAL)",
        ],
    );
    for table in ["s", "n"] {
        let sql = format!(
            "INSERT INTO {table} SELECT i % 1000, TIMESTAMPTZ '2024-08-15 10:00+00', 20 + (i % 7) * 0.5
             FROM generate_series(1, 127999) AS g (i)"
        );
        run(&db, &sql).unwrap();
        if table == "s" {
            assert!(seals(&db).is_empty());
        }
        let more = "VALUES (1, '2024-08-15 11:00+00', 1), (2, '2024-08-15 11:00+00', 2), (3, '2024-08-15 11:00+00', 3)";
        run(&db, &format!("INSERT INTO {table} {more}")).unwrap();
    }
    let found = seals(&db);
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0]
            .blocks
            .iter()
            .map(|block| block.rows)
            .collect::<Vec<_>>(),
        [2000; 64]
    );
    let query =
        "SELECT count(*), count(DISTINCT dev), sum(temp), max(time) FROM {t} WHERE dev < 500";
    assert_eq!(
        rows(&db, &query.replace("{t}", "s")),
        rows(&db, &query.replace("{t}", "n"))
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM s"), "128002");
    check_integrity(&db);
}

/// A seal deletes more keys than a transaction remembers one by one. If it remembered them
/// as read, the whole table would count as read, and every row that comes would be a
/// conflict.
#[test]
fn a_large_seal_is_no_conflict_with_rows_that_are_added() {
    let db = Database::new(MemoryStore::new()).with_seal_size(1_000_000, 8000);
    all(
        &db,
        &[
            "CREATE TIMESERIES TABLE s (dev BIGINT, time TIMESTAMPTZ, n INT, SERIES (dev, time))",
            "INSERT INTO s SELECT i % 12, TIMESTAMPTZ '2024-08-15 10:00+00', i
             FROM generate_series(1, 30000) AS g (i)",
        ],
    );
    let table = series_table(&db);
    let mut seal = wait(db.write(MAIN_BRANCH)).unwrap();
    assert_eq!(
        wait(blocks::seal(&mut seal, &table, 25_000, 8000)).unwrap(),
        25_000
    );
    run(&db, "INSERT INTO s VALUES (1, '2024-08-15 11:00+00', 0)").unwrap();
    wait(seal.commit()).unwrap();
    assert_eq!(
        rows(&db, "SELECT count(*), count(DISTINCT n), min(n) FROM s"),
        "30001|30001|0"
    );
    check_integrity(&db);
}
