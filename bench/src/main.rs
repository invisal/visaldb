//! Compares the database with SQLite on the same work. Run it with
//! `cargo run --release`, optionally followed by the number of rows.
//!
//! Every row is `(id INTEGER PRIMARY KEY, name TEXT, email TEXT, age INTEGER)`
//! with a unique index on `email`.

use std::{
    ops::Bound,
    path::{Path, PathBuf},
    pin::pin,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use rusqlite::{Connection, params};
use visaldb::{
    btree::{Order, Snapshot, WriteTxn, collect_garbage},
    relational::{Column, Numbering, Size, Table, Type, Value, create_index, create_table, rows},
    store::{Cache, DirObjects, Durability, LocalLog, MAIN_BRANCH, PageStore, S3Options, S3Store},
};

const COMMITS: usize = 3_000;
/// Page cache for each database.
const CACHE_BYTES: usize = 64 << 20;

fn main() {
    let rows = std::env::args().nth(1);
    let rows = rows.map_or(100_000, |n| n.parse().expect("number of rows"));
    // Not in /tmp, which is often in memory.
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/data");
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();

    let ours = run(&mut Ours::new(directory.join("ours")), rows);
    let sqlite = run(
        &mut Sqlite::new(directory.join("sqlite.db"), "DELETE"),
        rows,
    );
    let wal = run(&mut Sqlite::new(directory.join("wal.db"), "WAL"), rows);

    println!("\n{rows} rows, operations per second\n");
    println!(
        "{:<34}{:>12}{:>12}{:>12}",
        "", "ours", "SQLite", "SQLite WAL"
    );
    for ((ours, sqlite), wal) in ours.iter().zip(&sqlite).zip(&wal) {
        let rates = [ours, sqlite, wal].map(|result| {
            let rate = result.count as f64 / result.time.as_secs_f64();
            format!("{rate:.0}")
        });
        println!(
            "{:<34}{:>12}{:>12}{:>12}",
            ours.name, rates[0], rates[1], rates[2]
        );
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

struct Measured {
    name: &'static str,
    count: usize,
    time: Duration,
}

trait Database {
    /// Inserts rows in one transaction.
    fn insert(&mut self, ids: &[i64]);
    /// Reads rows one by one, and returns the sum of their ages.
    fn get_by_id(&mut self, ids: &[i64]) -> i64;
    fn get_by_email(&mut self, ids: &[i64]) -> i64;
    fn scan(&mut self) -> i64;
    /// Changes the age of rows in one transaction.
    fn update(&mut self, ids: &[i64], age: i64);
    /// Prints anything else worth knowing.
    fn print_details(&self) {}
    fn path(&self) -> &Path;
}

fn run(database: &mut dyn Database, rows: usize) -> Vec<Measured> {
    let mut results = Vec::new();
    let path = database.path().to_owned();
    let print_size = |when| {
        let size = size_of(&path) as f64 / 1e6;
        let name = path.file_name().unwrap().to_string_lossy();
        println!("{name:<10} {when:<16}{size:>6.1} MB");
    };
    let mut measure = |name, count, work: &mut dyn FnMut()| {
        let start = Instant::now();
        work();
        let time = start.elapsed();
        results.push(Measured { name, count, time });
    };
    let sequential: Vec<i64> = (0..rows as i64).collect();
    let shuffled = shuffle(&sequential);
    let expected: i64 = sequential.iter().map(|id| age(*id)).sum();

    measure("insert, one transaction", rows, &mut || {
        database.insert(&sequential);
    });
    print_size("after inserts");
    measure("get by primary key, random", rows, &mut || {
        assert_eq!(database.get_by_id(&shuffled), expected);
    });
    measure("get by unique index, random", rows, &mut || {
        assert_eq!(database.get_by_email(&shuffled), expected);
    });
    measure("scan all rows", rows, &mut || {
        assert_eq!(database.scan(), expected);
    });
    measure("update random, one transaction", rows / 10, &mut || {
        database.update(&shuffled[..rows / 10], 1);
    });
    print_size("after updates");
    measure("insert, commit each row", COMMITS, &mut || {
        for id in rows..rows + COMMITS {
            database.insert(&[id as i64]);
        }
    });
    print_size("at the end");
    database.print_details();
    results
}

/// Of a file, or of all files in a directory.
fn size_of(path: &Path) -> u64 {
    if !path.is_dir() {
        return std::fs::metadata(path).unwrap().len();
    }
    let entries = std::fs::read_dir(path).unwrap();
    entries.map(|entry| size_of(&entry.unwrap().path())).sum()
}

fn name(id: i64) -> String {
    format!("Person number {id}")
}

fn email(id: i64) -> String {
    // Mixed up, so that the index is not filled in order.
    format!("{:08x}@example.com", (id as u32).wrapping_mul(0x9e37_79b1))
}

fn age(id: i64) -> i64 {
    18 + id % 60
}

fn shuffle(ids: &[i64]) -> Vec<i64> {
    let mut ids = ids.to_vec();
    let mut random = 1u64;
    for i in (1..ids.len()).rev() {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        ids.swap(i, (random % (i as u64 + 1)) as usize);
    }
    ids
}

struct Ours {
    path: PathBuf,
    store: Cache<S3Store<DirObjects>>,
    table: Table,
    /// Collect garbage once more pages than this are used.
    gc_above: u64,
    gc_count: usize,
    gc_time: Duration,
}

/// A store on a local disk with one thread never waits, so its futures finish on the first
/// poll.
fn wait<T>(future: impl Future<Output = visaldb::Result<T>>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => result.unwrap(),
        Poll::Pending => unreachable!(),
    }
}

impl Ours {
    fn new(path: PathBuf) -> Self {
        let objects = DirObjects::open(&path).unwrap();
        // As the server has it: a commit is safe once it is in the log.
        let options = S3Options {
            durability: Durability::Local(LocalLog::new(path.with_extension("log"))),
            ..S3Options::default()
        };
        let store = Cache::new(wait(S3Store::open_with(objects, options)), CACHE_BYTES);
        let columns = [
            ("id", Type::Integer),
            ("name", Type::Text),
            ("email", Type::Text),
            ("age", Type::Integer),
        ];
        let columns = columns.map(|(name, column_type)| Column {
            name: name.to_owned(),
            column_type,
            size: Size::Any,
            numbering: Numbering::None,
            not_null: true,
            default: Value::Null.into(),
            unknown: visaldb::relational::UnknownFields::default(),
        });
        let table = wait(async {
            let mut txn = WriteTxn::begin(&store, MAIN_BRANCH).await?;
            create_table(&mut txn, "users", columns.to_vec(), &["id"]).await?;
            let table = create_index(
                &mut txn,
                "by_email",
                "users",
                &[("email", Order::Ascending)],
                true,
            )
            .await?;
            txn.commit().await?;
            Ok(table)
        });
        Self {
            path,
            store,
            table,
            gc_above: 0,
            gc_count: 0,
            gc_time: Duration::ZERO,
        }
    }

    /// Collects garbage from time to time, as a real application has to. This is
    /// called after every commit, and is part of the measured time.
    ///
    /// Once a quarter more pages are used than were live after the last GC, it is time for
    /// another one.
    fn collect_garbage_if_needed(&mut self) {
        let used = wait(self.store.used_pages());
        if used <= self.gc_above {
            return;
        }
        let start = Instant::now();
        let freed = wait(collect_garbage(&self.store));
        self.gc_above = (used - freed) / 4 * 5;
        self.gc_count += 1;
        self.gc_time += start.elapsed();
    }
}

fn age_of(row: &[Value]) -> i64 {
    match row[3] {
        Value::Integer(age) => age,
        _ => unreachable!(),
    }
}

impl Database for Ours {
    fn path(&self) -> &Path {
        &self.path
    }

    fn insert(&mut self, ids: &[i64]) {
        wait(async {
            let mut txn = WriteTxn::begin(&self.store, MAIN_BRANCH).await?;
            for id in ids {
                let row = vec![
                    Value::Integer(*id),
                    Value::Text(name(*id)),
                    Value::Text(email(*id)),
                    Value::Integer(age(*id)),
                ];
                rows::insert(&mut txn, &self.table, row).await?;
            }
            txn.commit().await
        });
        self.collect_garbage_if_needed();
    }

    fn get_by_id(&mut self, ids: &[i64]) -> i64 {
        wait(async {
            let snapshot = Snapshot::open(&self.store, MAIN_BRANCH).await?;
            let mut sum = 0;
            for id in ids {
                let row = rows::get(&snapshot, &self.table, &[Value::Integer(*id)]).await?;
                sum += age_of(&row.unwrap());
            }
            Ok(sum)
        })
    }

    fn get_by_email(&mut self, ids: &[i64]) -> i64 {
        wait(async {
            let snapshot = Snapshot::open(&self.store, MAIN_BRANCH).await?;
            let index = &self.table.indexes[0];
            let mut sum = 0;
            for id in ids {
                let key = [Value::Text(email(*id))];
                let range = Bound::Included(&key[..]);
                let mut cursor = rows::scan(
                    &snapshot,
                    &self.table,
                    Some(index),
                    range,
                    range,
                    Order::Ascending,
                )
                .await?;
                sum += age_of(&cursor.next().await?.unwrap());
            }
            Ok(sum)
        })
    }

    fn scan(&mut self) -> i64 {
        wait(async {
            let snapshot = Snapshot::open(&self.store, MAIN_BRANCH).await?;
            let all = Bound::Unbounded;
            let mut cursor =
                rows::scan(&snapshot, &self.table, None, all, all, Order::Ascending).await?;
            let mut sum = 0;
            while let Some(row) = cursor.next().await? {
                sum += age_of(&row);
            }
            Ok(sum)
        })
    }

    fn update(&mut self, ids: &[i64], age: i64) {
        wait(async {
            let mut txn = WriteTxn::begin(&self.store, MAIN_BRANCH).await?;
            for id in ids {
                let key = [Value::Integer(*id)];
                let mut row = rows::get(&txn, &self.table, &key).await?.unwrap();
                row[3] = Value::Integer(age);
                rows::update(&mut txn, &self.table, &key, row).await?;
            }
            txn.commit().await
        });
        self.collect_garbage_if_needed();
    }

    fn print_details(&self) {
        println!(
            "ours       GC ran {} times, {:?}",
            self.gc_count, self.gc_time
        );
    }
}

struct Sqlite(Connection, PathBuf);

impl Sqlite {
    fn new(path: PathBuf, journal: &str) -> Self {
        let connection = Connection::open(&path).unwrap();
        // FULL makes a commit as durable as ours.
        connection
            .execute_batch(&format!(
                "PRAGMA journal_mode = {journal};
                 PRAGMA synchronous = FULL;
                 PRAGMA cache_size = -{};
                 CREATE TABLE users (
                     id INTEGER PRIMARY KEY, name TEXT NOT NULL,
                     email TEXT NOT NULL, age INTEGER NOT NULL
                 );
                 CREATE UNIQUE INDEX by_email ON users (email);",
                CACHE_BYTES / 1024
            ))
            .unwrap();
        Self(connection, path)
    }

    /// Reads every column, as our database does.
    fn get<P: rusqlite::ToSql>(&self, condition: &str, keys: impl Iterator<Item = P>) -> i64 {
        let sql = format!("SELECT id, name, email, age FROM users WHERE {condition} = ?");
        // One transaction for all reads, like our snapshot. Otherwise SQLite locks
        // the file again for each of them.
        let txn = self.0.unchecked_transaction().unwrap();
        let mut statement = txn.prepare(&sql).unwrap();
        keys.map(|key| statement.query_row([key], read_row).unwrap())
            .sum()
    }
}

fn read_row(row: &rusqlite::Row) -> rusqlite::Result<i64> {
    std::hint::black_box((
        row.get::<_, i64>(0)?,
        row.get::<_, String>(1)?,
        row.get::<_, String>(2)?,
    ));
    row.get(3)
}

impl Database for Sqlite {
    fn path(&self) -> &Path {
        &self.1
    }

    fn insert(&mut self, ids: &[i64]) {
        let txn = self.0.transaction().unwrap();
        {
            let sql = "INSERT INTO users VALUES (?, ?, ?, ?)";
            let mut statement = txn.prepare_cached(sql).unwrap();
            for id in ids {
                let row = params![id, name(*id), email(*id), age(*id)];
                statement.execute(row).unwrap();
            }
        }
        txn.commit().unwrap();
    }

    fn get_by_id(&mut self, ids: &[i64]) -> i64 {
        self.get("id", ids.iter())
    }

    fn get_by_email(&mut self, ids: &[i64]) -> i64 {
        self.get("email", ids.iter().map(|id| email(*id)))
    }

    fn scan(&mut self) -> i64 {
        let sql = "SELECT id, name, email, age FROM users";
        let mut statement = self.0.prepare(sql).unwrap();
        let rows = statement.query_map([], read_row).unwrap();
        rows.map(Result::unwrap).sum()
    }

    fn update(&mut self, ids: &[i64], age: i64) {
        let txn = self.0.transaction().unwrap();
        {
            let sql = "UPDATE users SET age = ? WHERE id = ?";
            let mut statement = txn.prepare(sql).unwrap();
            for id in ids {
                statement.execute(params![age, id]).unwrap();
            }
        }
        txn.commit().unwrap();
    }
}
