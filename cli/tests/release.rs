//! A database of each release, as that release wrote it, in `tests/release/<version>/data`.
//! Every later version has to open it, find no mistake in it, and answer the same.
//!
//! This guards everything that is stored: segments, checkpoints, the local log, pages,
//! definitions, and the SQL texts in them, which are parsed again each time (see
//! `docs/internals/04-catalog.md`). An index on an expression is checked against its table, so a
//! function that gives another result than it did is found too.
//!
//! **Never change the files of a release that is out.** If this test fails, the program is
//! wrong, not the files. Before a release, write its database once:
//!
//!   cargo test --test release -- --ignored
//!
//! `create.sql` makes the database, `queries.sql` is asked, and `expected.csv` is what the
//! release answered. A new release copies both files of the one before, and adds what is new.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

/// More runs than a checkpoint has segments, so that the database has one.
const RUNS: usize = 60;

fn releases() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/release")
}

fn run(command: &str, options: &[&str], database: &Path, input: &str) -> Output {
    let mut program = Command::new(env!("CARGO_BIN_EXE_visaldb"));
    program.arg(command).args(options).arg(database);
    program
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = program.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// Returns what the statements print as CSV. Panics if one fails.
fn ask(database: &Path, sql: &str) -> String {
    let output = run("query", &["--csv"], database, sql);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}: {error}", database.display());
    String::from_utf8(output.stdout).unwrap()
}

/// Returns the error of a statement. Panics if it does not fail.
fn refused(database: &Path, sql: &str) -> String {
    let output = run("query", &[], database, sql);
    assert!(!output.status.success(), "{sql}");
    String::from_utf8(output.stderr).unwrap()
}

fn assert_no_mistakes(database: &Path) {
    let output = run("check", &[], database, "");
    let found = String::from_utf8_lossy(&output.stdout);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{}: {found}{error}",
        database.display()
    );
    assert_eq!(found, "", "{}", database.display());
}

/// Without the locks, which belong to whoever has a database open.
fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else if !matches!(entry.file_name().to_str(), Some(".lock" | "lock")) {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A place for a copy, which is deleted at the end.
struct Copy(PathBuf);

impl Copy {
    fn new(name: &str) -> Self {
        let name = format!("visaldb-release-{}-{name}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        Self(path)
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_database_of_every_release_opens_and_answers_the_same() {
    let mut versions = Vec::new();
    for entry in fs::read_dir(releases()).unwrap() {
        let release = entry.unwrap().path();
        let version = release.file_name().unwrap().to_str().unwrap().to_owned();
        let copied = Copy::new(&version);
        copy(&release.join("data"), &copied.0);
        assert_no_mistakes(&copied.0);
        let queries = fs::read_to_string(release.join("queries.sql")).unwrap();
        let expected = fs::read_to_string(release.join("expected.csv")).unwrap();
        assert_eq!(ask(&copied.0, &queries), expected, "release {version}");
        // Its checks and its trigger still refuse what they refused.
        let error = refused(&copied.0, "INSERT INTO people (name) VALUES (' x')");
        assert!(
            error.contains("name_is_trimmed"),
            "release {version}: {error}"
        );
        let error = refused(&copied.0, "UPDATE orders SET total = 2000 WHERE id = 5");
        assert!(
            error.contains("order 5 is too large"),
            "release {version}: {error}"
        );
        // Nor did the writes of this version make a mistake in it.
        assert_no_mistakes(&copied.0);
        versions.push(version);
    }
    let this = env!("CARGO_PKG_VERSION").to_owned();
    assert!(
        versions.contains(&this),
        "there is no database of release {this}: see the top"
    );
}

/// Writes the database of this version. Only before its release: see the top.
#[test]
#[ignore]
fn write_the_database_of_this_release() {
    let release = releases().join(env!("CARGO_PKG_VERSION"));
    let data = release.join("data");
    let _ = fs::remove_dir_all(&data);
    let create = fs::read_to_string(release.join("create.sql")).unwrap();
    ask(&data, &create);
    // Each run opens the database again, which writes segments.
    for number in 0..RUNS {
        ask(
            &data,
            &format!("UPDATE tickets SET title = 'run {number}' WHERE id = 1"),
        );
    }
    assert!(data.join("checkpoint").is_dir(), "it has no checkpoint");
    // What the test changes must not get into the files, so it asks a copy.
    let copied = Copy::new("write");
    copy(&data, &copied.0);
    fs::remove_dir_all(&data).unwrap();
    copy(&copied.0, &data);
    let queries = fs::read_to_string(release.join("queries.sql")).unwrap();
    fs::write(release.join("expected.csv"), ask(&copied.0, &queries)).unwrap();
}
