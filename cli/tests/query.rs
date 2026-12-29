//! Runs the program like a user does.

use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

/// A database that is deleted at the end.
struct File(PathBuf);

impl File {
    fn new(name: &str) -> Self {
        let name = format!("visaldb-cli-{}-{name}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        let _ = fs::remove_file(&path);
        Self(path)
    }

    fn command(&self, options: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
        command.arg("query").args(options).arg(&self.0);
        command
    }

    /// Returns the output. Panics if the program fails.
    fn query(&self, options: &[&str], sql: &str) -> String {
        let output = self.command(options).arg(sql).output().unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{sql}: {error}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Returns the error message. Panics if the program does not fail.
    fn fail(&self, sql: &str) -> String {
        let output = self.command(&[]).arg(sql).output().unwrap();
        assert!(!output.status.success(), "{sql}");
        String::from_utf8(output.stderr).unwrap()
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_file(&self.0);
    }
}

#[test]
fn prints_rows_as_a_table_or_csv() {
    let file = File::new("rows");
    let create = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, size REAL);
        INSERT INTO t VALUES (1, 'a;b', 1), (20, NULL, 2.5), (3, 'two
lines, \"x\"', NULL), (4, '', 1e300), (5, 'ភាសា日本', 0);";
    assert_eq!(file.query(&[], create), "");
    let expected = "\
id | name            | size
---+-----------------+-----
 1 | a;b             |  1.0
 3 | two\\nlines, \"x\" | NULL
 5 | ភាសា日本        |  0.0
20 | NULL            |  2.5
";
    let some = "SELECT * FROM t WHERE id IN (1, 3, 5, 20) ORDER BY id";
    assert_eq!(file.query(&[], some), expected);

    let csv = file.query(&["--csv"], "SELECT * FROM t ORDER BY id");
    let expected = "id,name,size\n1,a;b,1.0\n3,\"two\nlines, \"\"x\"\"\",\n4,\"\",1e300\n5,ភាសា日本,0.0\n20,,2.5\n";
    assert_eq!(csv, expected);
}

#[test]
fn stops_at_the_first_error() {
    let file = File::new("error");
    file.query(&[], "CREATE TABLE t (id INT PRIMARY KEY)");
    let error = file.fail("INSERT INTO t VALUES (1); INSERT INTO t VALUES (1); DELETE FROM t");
    assert_eq!(
        error,
        "error: table \"t\" already has a row with this primary key\n"
    );
    assert_eq!(file.query(&["--csv"], "SELECT * FROM t"), "id\n1\n");

    let error = file.fail("BEGIN; INSERT INTO t VALUES (2)");
    assert!(error.contains("COMMIT is missing"), "{error}");
    assert_eq!(file.query(&["--csv"], "SELECT * FROM t"), "id\n1\n");
}

#[test]
fn reads_a_script_from_the_input() {
    let file = File::new("script");
    let mut command = file.command(&["--csv"]);
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let script = b"-- It's a comment.\nBEGIN;\nCREATE TABLE t (id INT PRIMARY KEY);;
        INSERT INTO t VALUES (7);\nCOMMIT; SELECT id FROM t /* no semicolon */\n-- end";
    child.stdin.take().unwrap().write_all(script).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"id\n7\n");
}

#[test]
fn refuses_files_that_it_cannot_use() {
    // Such as a database of one file, from an older version.
    let file = File::new("other");
    let content = vec![b'x'; 10_000];
    fs::write(&file.0, &content).unwrap();
    assert!(file.fail("SELECT 1").contains("is a file"));
    assert_eq!(fs::read(&file.0).unwrap(), content);

    // Nothing is added to a directory that has something else.
    let file = File::new("directory");
    fs::create_dir(&file.0).unwrap();
    fs::write(file.0.join("notes.txt"), "mine").unwrap();
    assert!(file.fail("SELECT 1").contains("not a database"));
    assert_eq!(fs::read_dir(&file.0).unwrap().count(), 1);

    let file = File::new("locked");
    let _open = visaldb::store::DirObjects::open(&file.0).unwrap();
    assert!(file.fail("SELECT 1").contains("in use by another program"));
}

#[test]
fn explains_how_to_use_it() {
    let run = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
        command.args(arguments).output().unwrap()
    };
    assert!(run(&["--help"]).status.success());
    let version = run(&["--version"]);
    let expected = format!("visaldb {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(String::from_utf8_lossy(&version.stdout), expected);
    for wrong in [&[][..], &["query"], &["other"], &["query", "--other", "x"]] {
        let output = run(wrong);
        assert!(!output.status.success(), "{wrong:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("Usage"));
    }
}
