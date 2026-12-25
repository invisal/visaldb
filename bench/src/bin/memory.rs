//! Measures what a statement needs besides the pages of the tables: the memory at its peak, how
//! often it allocates, and how many rows it reads for those that it returns. One that reads far
//! more than it returns may have a bad plan.
//!
//! `python3 bench/statements.py --memory` runs this. It gets the statements from there, on
//! stdin: groups of lines that begin with `@`, the title of the group, and then the SQL, with a
//! statement in each line. What comes before the first title creates the tables. With an
//! argument, it also prints the plans.
//!
//! The database is in memory and in this process, so all numbers but the time have no noise: the
//! same code gives the same ones, on any computer. The time is without a server and a disk, and
//! with an allocator that counts, so it only compares two versions of visaldb.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    io::Read,
    pin::pin,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use visaldb::{
    Database, rows_read,
    store::{Cache, MAIN_BRANCH, MemoryStore},
};

/// Counts what is allocated. There is only one thread.
struct Counting;

static USED: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static COUNT: AtomicUsize = AtomicUsize::new(0);

fn add(bytes: usize) {
    PEAK.fetch_max(USED.fetch_add(bytes, Relaxed) + bytes, Relaxed);
    COUNT.fetch_add(1, Relaxed);
}

// SAFETY: Everything is passed on to the allocator of the system.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        USED.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // The old one may still be there while the new one is filled.
        add(size);
        USED.fetch_sub(layout.size(), Relaxed);
        unsafe { System.realloc(pointer, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// How long to measure each kind.
const MOMENT: Duration = Duration::from_millis(40);

/// Nothing ever waits, as all pages are in memory.
fn now<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("a statement waits in memory"),
    }
}

fn main() {
    let with_plans = std::env::args().len() > 1;
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    let mut parts = input.split("\n@");
    // The cache is as in the server, and has room for everything.
    let database = Database::new(Cache::new(MemoryStore::new(), 2 << 30));
    let mut connection = database.connect(MAIN_BRANCH);
    for sql in parts.next().unwrap_or_default().split(";\n") {
        if !sql.trim().is_empty() {
            let result = now(connection.execute(sql, &[]));
            result.unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
    }
    println!("| Statement | Rows | Rows read | Peak memory | Allocations | Time |");
    println!("|---|--:|--:|--:|--:|--:|");
    for part in parts {
        let (title, statements) = part.split_once('\n').expect("a title and SQL");
        if statements.trim().is_empty() {
            println!("| **{title}** | | | | | |");
            continue;
        }
        let statements = statements.lines().map(|sql| sql.trim_end_matches(';'));
        // So that each one finds the same rows, also after one that changes some.
        let is_change = |sql: &&str| !matches!(*sql, "BEGIN" | "COMMIT");
        let statements: Vec<_> = statements.filter(is_change).collect();
        // Once, as most clients do.
        let prepare = |sql: &&str| database.prepare(sql).unwrap();
        let prepared: Vec<_> = statements.iter().map(prepare).collect();
        let (mut returned, mut read, mut peak, mut count) = (0, 0, 0, 0);
        // The fastest of all runs in a moment, but at least two, as the first one fills caches.
        let (mut time, mut runs, begin) = (f64::INFINITY, 0, Instant::now());
        while runs < 2 || begin.elapsed() < MOMENT {
            runs += 1;
            now(connection.execute("BEGIN", &[])).unwrap();
            let (start, read_before) = (Instant::now(), rows_read());
            let (used, count_before) = (USED.load(Relaxed), COUNT.load(Relaxed));
            PEAK.store(used, Relaxed);
            returned = 0;
            for (sql, prepared) in statements.iter().zip(&prepared) {
                let result = now(connection.run(prepared, &[]));
                let result = result.unwrap_or_else(|error| panic!("{sql}: {error}"));
                returned += result.rows.len();
            }
            time = time.min(start.elapsed().as_secs_f64() * 1e6);
            peak = PEAK.load(Relaxed) - used;
            count = COUNT.load(Relaxed) - count_before;
            read = rows_read() - read_before;
            now(connection.execute("ROLLBACK", &[])).unwrap();
        }
        let peak = match peak {
            0..1_000_000 => format!("{:.1} KB", peak as f64 / 1e3),
            _ => format!("{:.1} MB", peak as f64 / 1e6),
        };
        println!("| {title} | {returned} | {read} | {peak} | {count} | {time:.0} µs |");
        if with_plans {
            for sql in statements.iter().filter(|sql| !sql.starts_with("INSERT")) {
                let result = now(connection.execute(&format!("EXPLAIN {sql}"), &[]));
                for row in result.unwrap().rows {
                    println!("    {row:?}");
                }
            }
        }
    }
}
