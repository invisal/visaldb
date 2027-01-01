//! Measures what garbage collection costs a commit: many commits that each change one row of
//! a large table, as fast as one client can. It prints how long the commits took, how often a
//! GC that reads every tree ran, and how long those took. Run it with
//! `cargo run --release --bin gc`, optionally followed by the number of rows and of commits.
//!
//! The server flushes every second if it is due, so this does too.

use std::{
    collections::HashSet,
    path::Path,
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
    time::{Duration, Instant},
};

use visaldb::{
    Database,
    btree::Order,
    relational::{Column, Numbering, Size, Table, Type, Value, create_index, create_table, rows},
    store::{
        Cache, Commit, DirObjects, Durability, Gc, LocalLog, MAIN_BRANCH, Page, PageId, PageStore,
        PinnedRoot, Restore, Result, Root, S3Options, S3Store, Written,
    },
};

/// As the server has it, unless it is set.
const CACHE_BYTES: usize = 256 << 20;

type Inner = Cache<S3Store<DirObjects>>;

fn main() {
    let mut arguments = std::env::args().skip(1);
    let mut number = |default: i64| {
        let given = arguments.next();
        given.map_or(default, |n| n.parse().expect("a number"))
    };
    let (row_count, commits) = (number(2_000_000), number(200_000));
    // Not in /tmp, which is often in memory.
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/data-gc");
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("ours");

    let objects = DirObjects::open(&path).unwrap();
    let options = S3Options {
        durability: Durability::Local(LocalLog::new(path.with_extension("log"))),
        ..S3Options::default()
    };
    let options = match std::env::var("NO_COMPACTION") {
        Ok(_) => S3Options {
            compaction_bytes: 0,
            ..options
        },
        Err(_) => options,
    };
    let store = block_on(S3Store::open_with(objects, options)).unwrap();
    let counting = Counting {
        store: Cache::new(store, CACHE_BYTES),
        began: Mutex::new(None),
        count: AtomicU64::new(0),
        nanos: AtomicU64::new(0),
    };
    let database = Database::new(counting);
    let table = block_on(create(&database, row_count)).unwrap();
    let store = database.store();
    block_on(store.store.store().flush()).unwrap();
    let (loaded_count, loaded_nanos) = store.taken();
    println!("{row_count} rows loaded, {} pages in use", used(store));
    println!("while loading, GC ran {loaded_count} times, {loaded_nanos:?}");

    let mut times = Vec::with_capacity(commits as usize);
    let mut ticked = Instant::now();
    let mut ticks = Duration::ZERO;
    let start = Instant::now();
    for commit in 0..commits {
        // Spread over the table, and the same rows in every run.
        let id = (commit as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) % row_count as u64;
        let began = Instant::now();
        block_on(update(&database, &table, id as i64, commit)).unwrap();
        times.push(began.elapsed());
        if ticked.elapsed() >= Duration::from_secs(1) {
            ticked = Instant::now();
            block_on(store.store.store().flush_if_due()).unwrap();
            ticks += ticked.elapsed();
        }
    }
    let elapsed = start.elapsed();
    let (count, time) = store.taken();

    times.sort_unstable();
    let at = |part: f64| times[((times.len() - 1) as f64 * part) as usize];
    println!("\n{commits} commits of one row, by one client\n");
    println!(
        "{:<28}{:>12.0}",
        "commits per second",
        commits as f64 / elapsed.as_secs_f64()
    );
    for (name, part) in [("half", 0.5), ("99%", 0.99), ("99.9%", 0.999), ("all", 1.0)] {
        println!("{:<28}{:>12.3?}", format!("{name} took at most"), at(part));
    }
    println!("{:<28}{count:>12}", "GC ran");
    println!("{:<28}{:>12.3?}", "GC took, together", time);
    println!("{:<28}{:>12.3?}", "flushes took, together", ticks);
    println!("{:<28}{:>12}", "pages in use at the end", used(store));
    println!(
        "{:<28}{:>9.1} MB",
        "on the disk",
        size_of(&path) as f64 / 1e6
    );
    std::fs::remove_dir_all(&directory).unwrap();
}

fn used(store: &Counting) -> u64 {
    block_on(store.used_pages()).unwrap()
}

fn size_of(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return path.metadata().map_or(0, |file| file.len());
    };
    entries.map(|entry| size_of(&entry.unwrap().path())).sum()
}

async fn create(database: &Database<Counting>, row_count: i64) -> Result<Table> {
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
        missing: Value::Null,
        unknown: visaldb::relational::UnknownFields::default(),
    });
    let mut txn = database.write_exclusive(MAIN_BRANCH).await?;
    create_table(&mut txn, "users", columns.to_vec(), &["id"]).await?;
    let index = [("email", Order::Ascending)];
    let table = create_index(&mut txn, "by_email", "users", &index, true).await?;
    txn.commit().await?;
    // Not all in one transaction, whose pages would all be in memory.
    for first in (0..row_count).step_by(100_000) {
        let mut txn = database.write_exclusive(MAIN_BRANCH).await?;
        for id in first..row_count.min(first + 100_000) {
            let row = vec![
                Value::Integer(id),
                Value::Text(format!("Person number {id}")),
                Value::Text(format!("{id:08x}@example.com")),
                Value::Integer(id % 60),
            ];
            rows::insert(&mut txn, &table, row).await?;
        }
        txn.commit().await?;
    }
    Ok(table)
}

async fn update(database: &Database<Counting>, table: &Table, id: i64, age: i64) -> Result<()> {
    let mut txn = database.write(MAIN_BRANCH).await?;
    let key = [Value::Integer(id)];
    let mut row = rows::get(&*txn, table, &key).await?.expect("the row");
    row[3] = Value::Integer(age);
    rows::update(&mut txn, table, &key, row).await?;
    txn.commit().await?;
    Ok(())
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

/// Counts the GCs that read every tree, and how long they take from their beginning to their
/// end.
struct Counting {
    store: Inner,
    began: Mutex<Option<Instant>>,
    count: AtomicU64,
    nanos: AtomicU64,
}

impl Counting {
    /// How many GCs ran since this was last asked, and how long they took together.
    fn taken(&self) -> (u64, Duration) {
        let nanos = self.nanos.swap(0, Ordering::Relaxed);
        (
            self.count.swap(0, Ordering::Relaxed),
            Duration::from_nanos(nanos),
        )
    }
}

impl PageStore for Counting {
    async fn branches(&self) -> Result<Vec<String>> {
        self.store.branches().await
    }

    async fn restore(&self, restore: Restore<'_>) -> Result<u64> {
        self.store.restore(restore).await
    }

    async fn root(&self, branch: &str) -> Result<PinnedRoot> {
        self.store.root(branch).await
    }

    async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
        self.store.create_branch(name, from).await
    }

    async fn delete_branch(&self, name: &str) -> Result<()> {
        self.store.delete_branch(name).await
    }

    async fn allocate(&self, runs: &[u64]) -> Result<Vec<PageId>> {
        self.store.allocate(runs).await
    }

    async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        self.store.read(ids).await
    }

    async fn read_one(&self, id: PageId) -> Result<Page> {
        self.store.read_one(id).await
    }

    async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
        self.store.commit(branch, commit).await
    }

    async fn write_commit(&self, branch: &str, commit: Commit) -> Result<(Root, Written)> {
        self.store.write_commit(branch, commit).await
    }

    async fn sync_commit(&self, written: Written) -> Result<()> {
        self.store.sync_commit(written).await
    }

    async fn newest_root(&self, branch: &str) -> Result<PinnedRoot> {
        self.store.newest_root(branch).await
    }

    async fn used_pages(&self) -> Result<u64> {
        self.store.used_pages().await
    }

    async fn begin_gc(&self) -> Result<Gc> {
        *self.began.lock().unwrap() = Some(Instant::now());
        self.store.begin_gc().await
    }

    async fn finish_gc(&self, gc: Gc, live: &HashSet<PageId>) -> Result<u64> {
        let freed = self.store.finish_gc(gc, live).await;
        if let Some(began) = self.began.lock().unwrap().take() {
            self.count.fetch_add(1, Ordering::Relaxed);
            let nanos = began.elapsed().as_nanos() as u64;
            self.nanos.fetch_add(nanos, Ordering::Relaxed);
        }
        freed
    }
}
