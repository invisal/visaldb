//! Measures small commits from several threads at once, where each commit
//! inserts one row. In the second part, each transaction also stays open for a
//! moment, as if the application did something else in between. Run it with `cargo run --release --bin threads`.

use std::{
    path::{Path, PathBuf},
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
    time::{Duration, Instant},
};

use rusqlite::{Connection, TransactionBehavior, params};
use visaldb::{
    Database, Error,
    btree::Order,
    relational::{Column, Numbering, Size, Table, Type, Value, create_index, create_table, rows},
    store::{Cache, DirObjects, Durability, LocalLog, MAIN_BRANCH, S3Options, S3Store},
};

/// Rows in the table before anything is measured.
const ROWS: i64 = 100_000;
const CACHE_BYTES: usize = 64 << 20;

fn main() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/data-threads");
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();

    for (commits, pause) in [(4_000, 0), (1_000, 1)] {
        println!("\n{commits} commits of one row, open for {pause} ms, commits per second\n");
        println!(
            "{:<9}{:>12}{:>12}{:>12}{:>12}{:>12}",
            "threads", "write", "(retries)", "exclusive", "SQLite", "SQLite WAL"
        );
        let pause = Duration::from_millis(pause);
        for threads in [1, 2, 4, 8] {
            let file = |name: &str| directory.join(format!("{name}-{threads}-{commits}.db"));
            let work = Work {
                threads,
                commits,
                pause,
            };
            let (shared, retries) = ours(file("shared"), &work, false);
            let (exclusive, _) = ours(file("exclusive"), &work, true);
            let delete = sqlite(&file("sqlite"), &work, "DELETE");
            let wal = sqlite(&file("wal"), &work, "WAL");
            println!(
                "{threads:<9}{shared:>12.0}{retries:>12}{exclusive:>12.0}{delete:>12.0}{wal:>12.0}"
            );
        }
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

struct Work {
    threads: usize,
    /// Divided among the threads.
    commits: i64,
    /// Time between the insert and the commit.
    pause: Duration,
}

impl Work {
    fn pause(&self) {
        if !self.pause.is_zero() {
            thread::sleep(self.pause);
        }
    }
}

fn name(id: i64) -> String {
    format!("Person number {id}")
}

fn email(id: i64) -> String {
    format!("{:08x}@example.com", (id as u32).wrapping_mul(0x9e37_79b1))
}

/// Runs `work` in every thread with the IDs to insert, and returns the commits
/// per second.
fn measure(work: &Work, run: impl Fn(&mut dyn Iterator<Item = i64>) + Sync) -> f64 {
    let start = Instant::now();
    thread::scope(|scope| {
        for first in 0..work.threads {
            let run = &run;
            scope.spawn(move || {
                let ids = ROWS..ROWS + work.commits;
                run(&mut ids.skip(first).step_by(work.threads));
            });
        }
    });
    work.commits as f64 / start.elapsed().as_secs_f64()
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

fn ours(path: PathBuf, work: &Work, exclusive: bool) -> (f64, usize) {
    // As the server has it: a commit is safe once it is in the log.
    let objects = DirObjects::open(&path).unwrap();
    let options = S3Options {
        durability: Durability::Local(LocalLog::new(path.with_extension("log"))),
        ..S3Options::default()
    };
    let store = Cache::new(
        block_on(S3Store::open_with(objects, options)).unwrap(),
        CACHE_BYTES,
    );
    let database = Database::new(store);
    let table = block_on(create(&database)).unwrap();
    let retries = AtomicUsize::new(0);
    let rate = measure(work, |ids| {
        for id in ids {
            while let Err(error) = block_on(insert(&database, &table, id, work, exclusive)) {
                assert!(matches!(error, Error::Conflict { .. }), "{error:?}");
                retries.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    let count = block_on(async {
        let snapshot = database.read(MAIN_BRANCH).await?;
        let all = std::ops::Bound::Unbounded;
        let mut cursor = rows::scan(&snapshot, &table, None, all, all, Order::Ascending).await?;
        let mut count = 0;
        while cursor.next().await?.is_some() {
            count += 1;
        }
        Ok::<_, Error>(count)
    });
    assert_eq!(count.unwrap(), ROWS + work.commits);
    (rate, retries.into_inner())
}

type Store = Cache<S3Store<DirObjects>>;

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
        size: Size::Any,
        numbering: Numbering::None,
        not_null: true,
        default: Value::Null.into(),
        unknown: visaldb::relational::UnknownFields::default(),
    });
    let mut txn = database.write_exclusive(MAIN_BRANCH).await?;
    create_table(&mut txn, "users", columns.to_vec(), &["id"]).await?;
    let table = create_index(
        &mut txn,
        "by_email",
        "users",
        &[("email", Order::Ascending)],
        true,
    )
    .await?;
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
    work: &Work,
    exclusive: bool,
) -> visaldb::Result<()> {
    let mut txn = if exclusive {
        database.write_exclusive(MAIN_BRANCH).await?
    } else {
        database.write(MAIN_BRANCH).await?
    };
    rows::insert(&mut txn, table, row(id)).await?;
    work.pause();
    txn.commit().await?;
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

fn sqlite(path: &Path, work: &Work, journal: &str) -> f64 {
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
    let insert = |connection: &mut Connection, ids: &mut dyn Iterator<Item = i64>, pause: bool| {
        // Takes the write lock at the start, like `write_exclusive`.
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
        if pause {
            work.pause();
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
    insert(&mut connection, &mut (0..ROWS), false);
    let rate = measure(work, |ids| {
        let mut connection = open();
        for id in ids {
            insert(&mut connection, &mut std::iter::once(id), true);
        }
    });
    let sql = "SELECT count(*) FROM users";
    let count: i64 = connection.query_row(sql, [], |row| row.get(0)).unwrap();
    assert_eq!(count, ROWS + work.commits);
    rate
}
