//! Measures small commits from several threads at once, where each commit
//! inserts one row. Run it with `cargo run --release --bin threads`.

use std::{
    path::{Path, PathBuf},
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
    time::{Duration, Instant},
};

use rusqlite::{Connection, TransactionBehavior, params};
use visaldb::{
    Database, Error,
    btree::{WriteTxn, collect_garbage},
    relational::{Column, Table, Type, Value, create_index, create_table, rows},
    store::{Cache, FileStore, MAIN_BRANCH},
};

/// Rows in the table before anything is measured.
const ROWS: i64 = 100_000;
/// Measured commits, divided among the threads.
const COMMITS: i64 = 4_000;
const CACHE_BYTES: usize = 64 << 20;

fn main() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/data-threads");
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();

    println!("{COMMITS} commits of one row, commits per second\n");
    println!(
        "{:<9}{:>12}{:>16}{:>12}{:>12}{:>12}",
        "threads", "ours", "ours, no queue", "(retries)", "SQLite", "SQLite WAL"
    );
    for threads in [1, 2, 4, 8] {
        let file = |name: &str| directory.join(format!("{name}-{threads}.db"));
        let (queue, _) = ours(file("queue"), threads, true);
        let (no_queue, retries) = ours(file("no-queue"), threads, false);
        let delete = sqlite(&file("sqlite"), threads, "DELETE");
        let wal = sqlite(&file("wal"), threads, "WAL");
        println!("{threads:<9}{queue:>12.0}{no_queue:>16.0}{retries:>12}{delete:>12.0}{wal:>12.0}");
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

fn name(id: i64) -> String {
    format!("Person number {id}")
}

fn email(id: i64) -> String {
    format!("{:08x}@example.com", (id as u32).wrapping_mul(0x9e37_79b1))
}

/// Runs `work` in every thread with the IDs to insert, and returns the commits
/// per second.
fn measure(threads: usize, work: impl Fn(&mut dyn Iterator<Item = i64>) + Sync) -> f64 {
    let start = Instant::now();
    thread::scope(|scope| {
        for first in 0..threads {
            let work = &work;
            scope.spawn(move || {
                let ids = ROWS..ROWS + COMMITS;
                work(&mut ids.skip(first).step_by(threads));
            });
        }
    });
    COMMITS as f64 / start.elapsed().as_secs_f64()
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(value) => return value,
            Poll::Pending => thread::park(),
        }
    }
}

fn ours(path: PathBuf, threads: usize, queue: bool) -> (f64, usize) {
    let store = Cache::new(FileStore::open(&path).unwrap(), CACHE_BYTES);
    let database = Database::new(store);
    let table = block_on(create(&database)).unwrap();
    let gc_above = Mutex::new(0);
    let retries = AtomicUsize::new(0);
    let rate = measure(threads, |ids| {
        for id in ids {
            while let Err(error) = block_on(insert(&database, &table, id, queue)) {
                assert!(matches!(error, Error::Conflict { .. }), "{error:?}");
                retries.fetch_add(1, Ordering::Relaxed);
            }
            // The same rule as in the other benchmark, by one thread at a time.
            if let Ok(mut gc_above) = gc_above.try_lock() {
                let size = std::fs::metadata(&path).unwrap().len();
                if size > *gc_above {
                    let freed = block_on(collect_garbage(database.store())).unwrap() * 4096;
                    *gc_above = size.max((size - freed) / 4 * 5);
                }
            }
        }
    });
    let count = block_on(async {
        let snapshot = database.read(MAIN_BRANCH).await?;
        let all = std::ops::Bound::Unbounded;
        let mut cursor = rows::scan(&snapshot, &table, all, all).await?;
        let mut count = 0;
        while cursor.next().await?.is_some() {
            count += 1;
        }
        Ok::<_, Error>(count)
    });
    assert_eq!(count.unwrap(), ROWS + COMMITS);
    (rate, retries.into_inner())
}

type Store = Cache<FileStore>;

async fn create(database: &Database<Store>) -> visaldb::Result<Table> {
    let columns = [
        ("id", Type::Integer),
        ("name", Type::Text),
        ("email", Type::Text),
        ("age", Type::Integer),
    ];
    let columns = columns.map(|(name, column_type)| Column {
        name: name.to_owned(),
        column_type,
        not_null: true,
        default: Value::Null,
    });
    let mut txn = database.write_exclusive(MAIN_BRANCH).await?;
    create_table(&mut txn, "users", columns.to_vec(), &["id"]).await?;
    let table = create_index(&mut txn, "by_email", "users", &["email"], true).await?;
    for id in 0..ROWS {
        rows::insert(&mut txn, &table, row(id)).await?;
    }
    txn.commit().await?;
    Ok(table)
}

async fn insert(
    database: &Database<Store>,
    table: &Table,
    id: i64,
    queue: bool,
) -> visaldb::Result<()> {
    if queue {
        let mut txn = database.write(MAIN_BRANCH).await?;
        rows::insert(&mut txn, table, row(id)).await?;
        txn.commit().await?;
    } else {
        let mut txn = WriteTxn::begin(database.store(), MAIN_BRANCH).await?;
        rows::insert(&mut txn, table, row(id)).await?;
        txn.commit().await?;
    }
    Ok(())
}

fn row(id: i64) -> Vec<Value> {
    vec![
        Value::Integer(id),
        Value::Text(name(id)),
        Value::Text(email(id)),
        Value::Integer(id % 60),
    ]
}

fn sqlite(path: &Path, threads: usize, journal: &str) -> f64 {
    let open = || {
        let connection = Connection::open(path).unwrap();
        connection.busy_timeout(Duration::from_secs(60)).unwrap();
        let cache = CACHE_BYTES / 1024;
        let sql = format!(
            "PRAGMA journal_mode = {journal}; PRAGMA synchronous = FULL;
             PRAGMA cache_size = -{cache};"
        );
        connection.execute_batch(&sql).unwrap();
        connection
    };
    let insert = |connection: &mut Connection, ids: &mut dyn Iterator<Item = i64>| {
        // Takes the write lock at the start, like our queue.
        let behavior = TransactionBehavior::Immediate;
        let txn = connection.transaction_with_behavior(behavior).unwrap();
        {
            let sql = "INSERT INTO users VALUES (?, ?, ?, ?)";
            let mut statement = txn.prepare_cached(sql).unwrap();
            for id in ids {
                let row = params![id, name(id), email(id), id % 60];
                statement.execute(row).unwrap();
            }
        }
        txn.commit().unwrap();
    };
    let mut connection = open();
    let sql = "CREATE TABLE users (
                   id INTEGER PRIMARY KEY, name TEXT NOT NULL,
                   email TEXT NOT NULL, age INTEGER NOT NULL
               );
               CREATE UNIQUE INDEX by_email ON users (email);";
    connection.execute_batch(sql).unwrap();
    insert(&mut connection, &mut (0..ROWS));
    let rate = measure(threads, |ids| {
        let mut connection = open();
        for id in ids {
            insert(&mut connection, &mut std::iter::once(id));
        }
    });
    let sql = "SELECT count(*) FROM users";
    let count: i64 = connection.query_row(sql, [], |row| row.get(0)).unwrap();
    assert_eq!(count, ROWS + COMMITS);
    rate
}
