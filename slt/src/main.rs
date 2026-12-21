//! Runs the test files of sqllogictest. See `USAGE`.
//!
//! The files are not part of this project, as they have 1 GB. Copies are at
//! <https://github.com/gregrahn/sqllogictest>, in the directory `test`.

mod script;

use std::{
    collections::BTreeMap,
    env, fs,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    pin::pin,
    process::ExitCode,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    thread,
    time::{Duration, Instant},
};

use script::{Expected, Record, Sort, parse};
use visaldb::{
    Database, Error,
    relational::Value,
    sql::Connection,
    store::{MAIN_BRANCH, MemoryStore},
};

const USAGE: &str = "\
Usage: slt [--all] FILE_OR_DIRECTORY...

Runs each .test file in a new database in memory, and shows what did not work, by reason.
Fails if a result was wrong. What we do not support is only counted.

  --all    Show every wrong result, and not only the first ones";

/// Where we are right to return something else than the files expect.
const LIKE_POSTGRES: &str = include_str!("../like-postgres.txt");

/// How many wrong results to show without `--all`.
const MAX_SHOWN: usize = 10;

fn main() -> ExitCode {
    let (options, paths): (Vec<_>, Vec<_>) = env::args().skip(1).partition(|a| a.starts_with('-'));
    let show_all = options == ["--all"];
    if paths.is_empty() || !(show_all || options.is_empty()) {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    }
    let mut files = Vec::new();
    for path in &paths {
        find_files(Path::new(path), &mut files);
    }
    files.sort();

    let start = Instant::now();
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    thread::scope(|scope| {
        let count = thread::available_parallelism().map_or(1, |count| count.get());
        for _ in 0..count.min(files.len()) {
            scope.spawn(|| {
                while let Some(file) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let report = run_file(file);
                    results.lock().unwrap().push((file, report));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(file, _)| *file);

    let mut groups = BTreeMap::<_, Report>::new();
    let mut total = Report::default();
    for (file, report) in results {
        groups
            .entry(file.parent().unwrap_or(file))
            .or_default()
            .add(&report);
        total.add(&report);
    }
    show(&groups, &total, show_all);
    println!("{} files in {:.1?}", files.len(), start.elapsed());
    match total.wrong.is_empty() {
        true => ExitCode::SUCCESS,
        false => ExitCode::FAILURE,
    }
}

fn find_files(path: &Path, files: &mut Vec<PathBuf>) {
    if path.is_dir() {
        let entries = fs::read_dir(path).expect("the directory can be read");
        for entry in entries {
            find_files(&entry.expect("the directory can be read").path(), files);
        }
    } else if path
        .extension()
        .is_some_and(|extension| extension == "test")
    {
        files.push(path.to_owned());
    }
}

#[derive(Clone, Default)]
struct Report {
    passed: usize,
    /// How often something failed for each reason, and the first place where it did.
    failed: BTreeMap<String, (usize, String)>,
    /// Queries that returned something else than expected.
    wrong: Vec<String>,
    time: Duration,
    slowest: (Duration, String),
}

impl Report {
    fn add(&mut self, other: &Report) {
        self.passed += other.passed;
        for (reason, (count, place)) in &other.failed {
            let entry = self.failed.entry(reason.clone());
            entry.or_insert((0, place.clone())).0 += count;
        }
        self.wrong.extend(other.wrong.iter().cloned());
        self.time += other.time;
        if other.slowest.0 > self.slowest.0 {
            self.slowest = other.slowest.clone();
        }
    }

    fn failed_count(&self) -> usize {
        self.failed.values().map(|(count, _)| count).sum()
    }
}

fn show(groups: &BTreeMap<&Path, Report>, total: &Report, show_all: bool) {
    println!("    passed     failed  wrong    passed   time  directory");
    let total = (Path::new("all"), total);
    for (name, report) in groups
        .iter()
        .map(|(name, report)| (*name, report))
        .chain([total])
    {
        let (failed, wrong) = (report.failed_count(), report.wrong.len());
        let all = (report.passed + failed + wrong).max(1);
        println!(
            "{:10} {failed:10} {wrong:6} {:8.2}% {:5.0}s  {}",
            report.passed,
            report.passed as f64 / all as f64 * 100.0,
            report.time.as_secs_f64(),
            name.display()
        );
    }
    let total = total.1;
    let mut reasons: Vec<_> = total.failed.iter().collect();
    reasons.sort_by_key(|(_, (count, _))| std::cmp::Reverse(*count));
    println!("\nReasons, each with the first place:");
    for (reason, (count, place)) in reasons {
        println!("{count:10}  {reason}\n            {place}");
    }
    let shown = if show_all { usize::MAX } else { MAX_SHOWN };
    for wrong in total.wrong.iter().take(shown) {
        println!("\nWRONG {wrong}");
    }
    println!("\nslowest: {:.1?} {}", total.slowest.0, total.slowest.1);
}

fn run_file(path: &Path) -> Report {
    let mut report = Report::default();
    let text = fs::read(path).expect("the file can be read");
    let text = String::from_utf8_lossy(&text);
    let records = match parse(&text) {
        Ok(records) => records,
        Err(error) => {
            let reason = "the test file cannot be read".to_owned();
            let place = format!("{}: {error}", path.display());
            report.failed.insert(reason, (1, place));
            return report;
        }
    };
    let database = Database::new(MemoryStore::new());
    let mut connection = database.connect(MAIN_BRANCH);
    // After a change that failed, the data can be different from what the file expects.
    let mut has_all_changes = true;
    for record in &records {
        let place = || {
            let sql = record.sql.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{}:{} {sql}", path.display(), record.line)
        };
        let start = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| run(&mut connection, record)));
        let time = start.elapsed();
        report.time += time;
        if time > report.slowest.0 {
            report.slowest = (time, place());
        }
        let reason = match outcome {
            Ok(Outcome::Passed) => {
                report.passed += 1;
                continue;
            }
            Ok(Outcome::Failed(error)) => {
                // Without an index, the results are still the same.
                let is_query = matches!(record.expected, Expected::Rows { .. });
                has_all_changes &= is_query || record.sql.starts_with("CREATE INDEX");
                reason(&error)
            }
            Ok(Outcome::Wrong(_)) if !has_all_changes => {
                "another result after a failed change".to_owned()
            }
            Ok(Outcome::Wrong(_)) if is_like_postgres(path, record.line) => {
                "the result of PostgreSQL, where SQLite has another one".to_owned()
            }
            Ok(Outcome::Wrong(result)) => {
                report.wrong.push(format!("{}\n{result}", place()));
                continue;
            }
            Err(_) => "PANIC".to_owned(),
        };
        report
            .failed
            .entry(reason)
            .or_insert_with(|| (0, place()))
            .0 += 1;
    }
    report
}

fn is_like_postgres(path: &Path, line: usize) -> bool {
    LIKE_POSTGRES.lines().any(|known| {
        let known = known.rsplit_once(':');
        known.is_some_and(|(file, number)| path.ends_with(file) && number == line.to_string())
    })
}

enum Outcome {
    Passed,
    Failed(Error),
    /// Describes the difference.
    Wrong(String),
}

fn run(connection: &mut Connection<'_, MemoryStore>, record: &Record<'_>) -> Outcome {
    let result = block_on(connection.execute(&record.sql, &[]));
    match (&record.expected, result) {
        (Expected::Success, Ok(_)) => Outcome::Passed,
        // That we do not support it is another reason than the expected one.
        (Expected::Error, Err(error)) if !matches!(error, Error::Unsupported(_)) => Outcome::Passed,
        (Expected::Error, Ok(_)) => Outcome::Wrong("  should be an error".to_owned()),
        (_, Err(error)) => Outcome::Failed(error),
        (
            Expected::Rows {
                types,
                sort,
                values,
            },
            Ok(result),
        ) => {
            if result.columns.len() != types.len() {
                let count = result.columns.len();
                return Outcome::Wrong(format!("  {count} columns instead of {}", types.len()));
            }
            check(&result.rows, types, *sort, values)
        }
    }
}

fn check(rows: &[Vec<Value>], types: &str, sort: Sort, expected: &[&str]) -> Outcome {
    let rows = rows.iter().map(|row| {
        let values = row.iter().zip(types.chars());
        values
            .map(|(value, as_type)| show_value(value, as_type))
            .collect()
    });
    let mut rows: Vec<Vec<String>> = rows.collect();
    if sort == Sort::Rows {
        rows.sort();
    }
    let mut values = rows.concat();
    if sort == Sort::Values {
        values.sort();
    }
    let found = match expected {
        [line] if line.contains(" values hashing to ") => {
            let text: String = values.iter().map(|value| format!("{value}\n")).collect();
            let hash = md5::compute(text);
            vec![format!("{} values hashing to {hash:x}", values.len())]
        }
        _ => values.clone(),
    };
    if found == expected {
        return Outcome::Passed;
    }
    let shorten = |mut values: Vec<String>| {
        if values.len() > 12 {
            values.truncate(12);
            values.push("...".to_owned());
        }
        values.join(", ")
    };
    let expected = expected.iter().map(|value| (*value).to_owned()).collect();
    let (expected, found) = (shorten(expected), shorten(values));
    Outcome::Wrong(format!("  expected {expected}\n  found    {found}"))
}

/// Shows a value like the program of SQLite that wrote the expected results.
fn show_value(value: &Value, as_type: char) -> String {
    match (as_type, value) {
        (_, Value::Null) => "NULL".to_owned(),
        ('I', Value::Integer(value)) => value.to_string(),
        ('I', Value::Real(value)) => (*value as i64).to_string(),
        ('I', Value::Boolean(value)) => i64::from(*value).to_string(),
        // Files can ask for a text as a number. SQLite then takes the digits it starts with.
        ('I', Value::Text(text)) => {
            let end = text.find(|c: char| !c.is_ascii_digit());
            let digits = &text[..end.unwrap_or(text.len())];
            digits.parse::<i64>().unwrap_or(0).to_string()
        }
        ('I', Value::Decimal(value)) => (value.to_real() as i64).to_string(),
        ('R', Value::Decimal(value)) => format!("{:.3}", value.to_real()),
        (_, Value::Decimal(value)) => value.to_string(),
        (_, Value::Timestamp(value)) => value.to_string(),
        (_, Value::Date(value)) => value.to_string(),
        (_, Value::Uuid(value)) => value.to_string(),
        (_, Value::Json(value)) => value.as_str().to_owned(),
        (_, Value::Jsonb(value)) => value.as_str().to_owned(),
        (_, Value::Instant(value)) => format!("{value}+00"),
        ('R', Value::Integer(value)) => format!("{:.3}", *value as f64),
        ('R', Value::Real(value)) => format!("{value:.3}"),
        (_, Value::Text(text)) if text.is_empty() => "(empty)".to_owned(),
        (_, Value::Text(text)) => {
            let is_shown = |c: char| c.is_ascii_graphic() || c == ' ';
            let shown = text.chars().map(|c| if is_shown(c) { c } else { '@' });
            shown.collect()
        }
        (_, Value::Integer(value)) => value.to_string(),
        (_, Value::Real(value)) => format!("{value:?}"),
        (_, Value::Boolean(value)) => i64::from(*value).to_string(),
        (_, Value::Blob(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Returns the error without names and numbers, so that similar ones are counted together.
fn reason(error: &Error) -> String {
    let mut reason = String::new();
    let mut quote = None;
    for c in error.to_string().chars() {
        match quote {
            Some(end) if c == end => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                reason.push('_');
            }
            None if c.is_ascii_digit() => {
                if !reason.ends_with('0') {
                    reason.push('0');
                }
            }
            None => reason.push(c),
        }
    }
    reason
}

/// The store is in memory, so nothing ever has to wait.
fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(result) = future.as_mut().poll(&mut context) {
            return result;
        }
    }
}
