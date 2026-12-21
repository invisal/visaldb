//! Runs servers with a config, which have several databases, users, and databases in S3.
//!
//! Those in S3 only run when `VISALDB_TEST_S3_BUCKET` is set, as in the tests of `visaldb-s3`:
//!
//! ```sh
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... VISALDB_TEST_S3_BUCKET=visaldb-test \
//! VISALDB_TEST_S3_ENDPOINT=http://localhost:9000 cargo test --test config
//! ```

use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use postgres::{Client, NoTls, SimpleQueryMessage, error::SqlState};
use visaldb::store::ObjectStore;
use visaldb_s3::{Options, S3Objects};

/// A directory that is deleted at the end.
struct Directory(PathBuf);

impl Directory {
    fn new(name: &str) -> Self {
        let name = format!("visaldb-config-{}-{name}", std::process::id());
        let path = env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, config: &str) -> PathBuf {
        let path = self.0.join("config.json");
        fs::write(&path, config).unwrap();
        path
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn visaldb(arguments: &[&str], input: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
    command.args(arguments).stdin(Stdio::piped());
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    // It may end without reading.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A running server, which is killed at the end.
struct Server {
    process: Child,
    port: u16,
}

impl Server {
    fn start(config: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
        let mut process = command.arg(config).stdout(Stdio::piped()).spawn().unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let mut lines = output.lines().map(Result::unwrap);
        let line = lines.find(|line| line.starts_with("listening on"));
        let line = line.expect("the server did not start");
        let port = line.rsplit(':').next().unwrap().parse().unwrap();
        Self { process, port }
    }

    fn try_connect(&self, database: &str, login: &str) -> Result<Client, postgres::Error> {
        let port = self.port;
        let parameters = format!("host=127.0.0.1 port={port} dbname={database} {login}");
        Client::connect(&parameters, NoTls)
    }

    fn connect(&self, database: &str) -> Client {
        self.try_connect(database, "user=anyone").unwrap()
    }

    /// Asks it to end, and waits until it has.
    fn terminate(mut self) {
        let id = self.process.id().to_string();
        assert!(Command::new("kill").arg(id).status().unwrap().success());
        assert!(self.process.wait().unwrap().success());
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn value(client: &mut Client, sql: &str) -> Result<String, postgres::Error> {
    let messages = client.simple_query(sql)?;
    let row = messages.iter().find_map(|message| match message {
        SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
        _ => None,
    });
    Ok(row.unwrap_or_default())
}

fn code(result: Result<Client, postgres::Error>) -> SqlState {
    let error = result.err().expect("it connected");
    error.code().unwrap_or_else(|| panic!("{error:?}")).clone()
}

#[test]
fn each_database_has_its_own_tables_and_users() {
    let directory = Directory::new("users");
    let printed = visaldb(&["password"], "from the tool\n");
    assert!(printed.status.success());
    let printed = text(&printed.stdout);
    assert!(printed.starts_with("SCRAM-SHA-256$4096:"), "{printed}");
    let config = directory.write(&format!(
        r#"{{ "listen": "127.0.0.1:0", "databases": [
            {{ "name": "open", "file": "open.db" }},
            {{ "name": "shop", "file": "shop.db", "users": [
                {{ "user": "app", "password": "plain" }},
                {{ "user": "admin", "password": "{}" }}
            ] }}
        ] }}"#,
        printed.trim()
    ));
    let server = Server::start(&config);
    let mut open = server.connect("open");
    open.batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();
    let mut shop = server
        .try_connect("shop", "user=app password=plain")
        .unwrap();
    shop.batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (2)")
        .unwrap();
    let mut admin = server
        .try_connect("shop", "user=admin password='from the tool'")
        .unwrap();
    // The files are next to the config, and the memory they share does not mix them up.
    for _ in 0..3 {
        assert_eq!(value(&mut open, "SELECT id FROM t").unwrap(), "1");
        assert_eq!(value(&mut admin, "SELECT id FROM t").unwrap(), "2");
    }
    assert!(directory.0.join("shop.db").exists());

    let wrong = SqlState::INVALID_PASSWORD;
    for login in [
        "user=app password=other",
        "user=app password='from the tool'",
        "user=nobody password=plain",
    ] {
        assert_eq!(code(server.try_connect("shop", login)), wrong, "{login}");
    }
    let unknown = server.try_connect("missing", "user=app password=plain");
    assert_eq!(code(unknown), SqlState::UNDEFINED_DATABASE);
}

#[test]
fn a_wrong_config_starts_nothing() {
    let directory = Directory::new("wrong");
    let config = directory.write(
        r#"{ "listen": "0.0.0.0:0", "databases": [
            { "name": "a", "file": "a.db" },
            { "name": "b", "file": "b.db", "auth": "none", "pitr": { "retention": "7d" } }
        ] }"#,
    );
    let path = config.to_str().unwrap();
    let output = visaldb(&[path], "");
    assert!(!output.status.success());
    let errors = text(&output.stderr);
    let lines: Vec<_> = errors.lines().collect();
    assert_eq!(lines.len(), 2, "{errors}");
    assert!(lines[0].contains("database \"a\"") && lines[0].contains("\"users\""));
    assert!(lines[1].contains("\"pitr\" is only for databases in S3"));
    assert!(!directory.0.join("a.db").exists());

    // These would take a config for a database, or create one.
    let output = visaldb(&["query", path, "SELECT 1"], "");
    assert!(text(&output.stderr).contains("is a config"));
    let missing = directory.0.join("missing.json");
    let output = visaldb(&["serve", missing.to_str().unwrap()], "");
    assert!(text(&output.stderr).contains("does not exist"));
    assert!(!missing.exists());
}

/// A place in the bucket for one test, which is emptied at the end.
struct Bucket(Options);

impl Bucket {
    /// Returns `None` if there is no bucket to test with.
    fn new(name: &str) -> Option<Self> {
        let Ok(bucket) = env::var("VISALDB_TEST_S3_BUCKET") else {
            eprintln!("skipped: VISALDB_TEST_S3_BUCKET is not set");
            return None;
        };
        let time = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        Some(Self(Options {
            bucket,
            prefix: format!("cli-{time}-{name}/"),
            region: env::var("VISALDB_TEST_S3_REGION").ok(),
            endpoint: env::var("VISALDB_TEST_S3_ENDPOINT").ok(),
        }))
    }

    /// A server on a machine whose disk is `directory`.
    fn start(&self, directory: &Directory, durability: &str) -> Server {
        let Options {
            bucket,
            prefix,
            region,
            endpoint,
        } = &self.0;
        let optional = |key, value: &Option<String>| {
            let value = value.as_ref();
            value.map_or(String::new(), |value| format!(r#", "{key}": "{value}""#))
        };
        let (region, endpoint) = (optional("region", region), optional("endpoint", endpoint));
        let config = directory.write(&format!(
            r#"{{ "listen": "127.0.0.1:0",
                "s3": {{ "bucket": "{bucket}", "prefix": "{prefix}", "local_path": "data"
                    {region}{endpoint} }},
                "databases": [
                    {{ "name": "shop", "storage": "s3", "durability": "{durability}" }},
                    {{ "name": "bank", "storage": "s3", "durability": "{durability}" }},
                    {{ "name": "dev", "file": "dev.db" }}
                ] }}"#
        ));
        Server::start(&config)
    }
}

impl Drop for Bucket {
    fn drop(&mut self) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let objects = S3Objects::connect(self.0.clone()).await.unwrap();
            let keys = objects.list("", None).await.unwrap();
            objects.delete(&keys).await.unwrap();
        });
    }
}

const CREATE: &str = "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2)";
const COUNT: &str = "SELECT count(*) FROM t";

#[test]
fn a_server_that_ends_in_order_leaves_everything_in_s3() {
    move_to_another_machine("local");
}

#[test]
fn a_server_that_ends_in_order_leaves_everything_in_s3_with_durability_s3() {
    move_to_another_machine("s3");
}

fn move_to_another_machine(durability: &str) {
    let Some(bucket) = Bucket::new(&format!("moves-{durability}")) else {
        return;
    };
    let first = Directory::new(&format!("moves-first-{durability}"));
    let server = bucket.start(&first, durability);
    server.connect("shop").batch_execute(CREATE).unwrap();
    server.terminate();
    // Another machine has nothing of the disk.
    let second = Directory::new(&format!("moves-second-{durability}"));
    let server = bucket.start(&second, durability);
    assert_eq!(value(&mut server.connect("shop"), COUNT).unwrap(), "2");
    // The other database is not the same one.
    assert!(value(&mut server.connect("bank"), COUNT).is_err());
}

#[test]
fn a_mistake_can_be_undone_with_restore() {
    let Some(bucket) = Bucket::new("restore") else {
        return;
    };
    let directory = Directory::new("restore");
    let server = bucket.start(&directory, "s3");
    let mut client = server.connect("shop");
    client.batch_execute(CREATE).unwrap();
    // As someone would read it from a clock, in another time zone.
    let time = "SELECT now()";
    thread::sleep(Duration::from_millis(50));
    let before = value(&mut client, time).unwrap();
    thread::sleep(Duration::from_millis(50));
    client.batch_execute("DELETE FROM t").unwrap();
    assert_eq!(value(&mut client, COUNT).unwrap(), "0");

    let look = format!("CREATE BRANCH fix FROM main AT '{before}'; USE BRANCH fix");
    assert!(!value(&mut client, &look).unwrap().is_empty());
    assert_eq!(value(&mut client, COUNT).unwrap(), "2");
    let restore = format!("RESTORE main TO '{before}' KEEPING mistake");
    // Also as a prepared statement, whose columns are described first.
    let rows = client.query(&restore, &[]).unwrap();
    assert_eq!(rows[0].columns()[0].name(), "last_change");
    let mut other = server.connect("shop");
    assert_eq!(value(&mut other, COUNT).unwrap(), "2");
    assert_eq!(value(&mut other, "SHOW BRANCHES").unwrap(), "fix");
    let branches = other.query("SHOW BRANCHES", &[]).unwrap();
    assert_eq!(branches.len(), 3);
    other.batch_execute("DROP BRANCH fix").unwrap();
    let error = value(&mut client, COUNT).unwrap_err();
    assert_eq!(error.code(), Some(&SqlState::UNDEFINED_OBJECT));
    client.batch_execute("USE BRANCH mistake").unwrap();
    assert_eq!(value(&mut client, COUNT).unwrap(), "0");
}

#[test]
fn a_killed_server_finds_its_commits_in_the_local_log() {
    let Some(bucket) = Bucket::new("killed") else {
        return;
    };
    let directory = Directory::new("killed");
    let server = bucket.start(&directory, "local");
    server.connect("shop").batch_execute(CREATE).unwrap();
    drop(server);
    let server = bucket.start(&directory, "local");
    assert_eq!(value(&mut server.connect("shop"), COUNT).unwrap(), "2");
}

#[test]
fn a_server_whose_database_was_taken_stops_serving_only_that_one() {
    take_a_database("local");
}

#[test]
fn a_server_whose_database_was_taken_stops_serving_only_that_one_with_durability_s3() {
    take_a_database("s3");
}

fn take_a_database(durability: &str) {
    let Some(bucket) = Bucket::new(&format!("taken-{durability}")) else {
        return;
    };
    let first = Directory::new(&format!("taken-first-{durability}"));
    let old = bucket.start(&first, durability);
    let mut client = old.connect("shop");
    client.batch_execute(CREATE).unwrap();
    let mut dev = old.connect("dev");
    dev.batch_execute(CREATE).unwrap();
    let second = Directory::new(&format!("taken-second-{durability}"));
    let new = bucket.start(&second, durability);

    // It only reads, and still finds out.
    let start = Instant::now();
    let error = loop {
        match value(&mut client, COUNT) {
            Ok(_) => assert!(start.elapsed() < Duration::from_secs(30), "still served"),
            Err(error) => break error,
        }
        thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(error.code(), Some(&SqlState::ADMIN_SHUTDOWN));
    // The session has ended.
    assert!(value(&mut client, "SELECT 1").is_err());
    let again = old.try_connect("shop", "user=anyone");
    assert_eq!(code(again), SqlState::ADMIN_SHUTDOWN);
    assert_eq!(value(&mut dev, COUNT).unwrap(), "2");
    // The one that has it now goes on.
    let mut client = new.connect("shop");
    let create = "CREATE TABLE u (id INT PRIMARY KEY); INSERT INTO u VALUES (1)";
    client.batch_execute(create).unwrap();
    assert_eq!(value(&mut client, "SELECT id FROM u").unwrap(), "1");
}
