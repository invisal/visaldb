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
    net::{IpAddr, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use postgres::{Client, NoTls, SimpleQueryMessage, error::SqlState};
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256, PKCS_ED25519, SignatureAlgorithm};
use rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs};
use tokio_postgres_rustls::MakeRustlsConnect;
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
        Self::start_from(Command::new(env!("CARGO_BIN_EXE_visaldb")).arg(config))
    }

    fn start_from(command: &mut Command) -> Self {
        let mut process = command.stdout(Stdio::piped()).spawn().unwrap();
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

fn error(client: &mut Client, sql: &str) -> SqlState {
    let error = client.batch_execute(sql).expect_err(sql);
    error.code().unwrap_or_else(|| panic!("{error:?}")).clone()
}

#[test]
fn databases_are_created_and_dropped_with_sql() {
    let directory = Directory::new("databases");
    let config = directory.write(r#"{ "listen": "127.0.0.1:0", "files": "data" }"#);
    let server = Server::start(&config);
    let data = directory.0.join("data");
    // Clients and tools expect one with this name to connect to.
    let mut first = server.connect("postgres");
    assert!(exists(&data, "postgres"));
    first.batch_execute("CREATE DATABASE shop").unwrap();
    // Also as a prepared statement, and with a name in quotes.
    first.execute("CREATE DATABASE \"Bank-2\"", &[]).unwrap();
    let mut shop = server.connect("shop");
    shop.batch_execute(CREATE).unwrap();
    assert!(value(&mut server.connect("Bank-2"), COUNT).is_err());

    for (sql, expected) in [
        ("CREATE DATABASE shop", SqlState::DUPLICATE_DATABASE),
        ("CREATE DATABASE \"a.b\"", SqlState::INVALID_NAME),
        (
            "CREATE DATABASE x WITH OWNER app",
            SqlState::FEATURE_NOT_SUPPORTED,
        ),
        ("DROP DATABASE missing", SqlState::UNDEFINED_DATABASE),
        ("DROP DATABASE postgres", SqlState::OBJECT_IN_USE),
        // Another session uses it.
        ("DROP DATABASE shop", SqlState::OBJECT_IN_USE),
        (
            "SELECT 1; CREATE DATABASE x",
            SqlState::ACTIVE_SQL_TRANSACTION,
        ),
        (
            "BEGIN; DROP DATABASE shop",
            SqlState::ACTIVE_SQL_TRANSACTION,
        ),
    ] {
        assert_eq!(error(&mut first, sql), expected, "{sql}");
        let _ = first.batch_execute("ROLLBACK");
    }
    assert!(!exists(&data, "x"));
    first
        .batch_execute("DROP DATABASE IF EXISTS missing")
        .unwrap();

    // The server finds them where they are.
    server.terminate();
    let server = Server::start(&config);
    let mut shop = server.connect("shop");
    assert_eq!(value(&mut shop, COUNT).unwrap(), "2");
    drop(shop);
    let mut first = server.connect("postgres");
    // A session that has just ended may not be counted out yet.
    let start = Instant::now();
    while let Err(found) = first.batch_execute("DROP DATABASE shop") {
        assert_eq!(found.code(), Some(&SqlState::OBJECT_IN_USE), "{found:?}");
        assert!(start.elapsed() < Duration::from_secs(10), "still in use");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!exists(&data, "shop"));
    // Nothing is left of it.
    assert!(!data.join("shop").exists());
    let gone = server.try_connect("shop", "user=anyone");
    assert_eq!(code(gone), SqlState::UNDEFINED_DATABASE);
    // A new one with the same name has nothing of the old one.
    first.batch_execute("CREATE DATABASE shop").unwrap();
    assert!(value(&mut server.connect("shop"), COUNT).is_err());
}

#[test]
fn users_are_the_same_for_every_database() {
    let directory = Directory::new("users");
    let printed = visaldb(&["password"], "from the tool\n");
    assert!(printed.status.success());
    let printed = text(&printed.stdout);
    assert!(printed.starts_with("SCRAM-SHA-256$4096:"), "{printed}");
    let config = directory.write(&format!(
        r#"{{ "listen": "127.0.0.1:0", "files": ".", "users": [
            {{ "user": "app", "password": "plain" }},
            {{ "user": "admin", "password": "{}" }}
        ] }}"#,
        printed.trim()
    ));
    let server = Server::start(&config);
    let mut first = server
        .try_connect("postgres", "user=app password=plain")
        .unwrap();
    first.batch_execute("CREATE DATABASE shop").unwrap();
    let mut admin = server
        .try_connect("shop", "user=admin password='from the tool'")
        .unwrap();
    admin.batch_execute(CREATE).unwrap();
    // The files are where the config says, and the memory they share does not mix them up.
    first.batch_execute("CREATE TABLE t (id INT)").unwrap();
    for _ in 0..3 {
        assert_eq!(value(&mut first, COUNT).unwrap(), "0");
        assert_eq!(value(&mut admin, COUNT).unwrap(), "2");
    }
    assert!(exists(&directory.0, "shop"));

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

/// Whether the directory of a server has the database: its marker, with the ID of its folder.
fn exists(data: &Path, name: &str) -> bool {
    let Ok(id) = fs::read_to_string(data.join(".databases").join(name)) else {
        return false;
    };
    data.join(name).join(id).join("segment").is_dir()
}

#[test]
fn serve_refuses_a_directory_with_something_else() {
    let directory = Directory::new("one");
    let path = directory.0.join("one");
    fs::create_dir(&path).unwrap();
    let refused = |reason: &str| {
        let output = visaldb(&["serve", path.to_str().unwrap()], "");
        assert!(!output.status.success());
        let error = text(&output.stderr);
        assert!(error.contains(reason), "{error}");
    };
    fs::write(path.join("letter.txt"), "").unwrap();
    refused("something else");
    fs::remove_file(path.join("letter.txt")).unwrap();
    // What `visaldb query` makes.
    let made = visaldb(&["query", path.to_str().unwrap(), CREATE], "");
    assert!(made.status.success(), "{}", text(&made.stderr));
    refused("is one database");
    let output = visaldb(&["serve", "--port", "0", path.to_str().unwrap()], "");
    assert!(text(&output.stderr).contains("Usage"));
}

#[test]
fn a_database_in_files_goes_back_in_time() {
    let directory = Directory::new("files-restore");
    let config = directory.write(
        r#"{ "listen": "127.0.0.1:0",
             "files": { "path": "data", "retention": "7d" } }"#,
    );
    let server = Server::start(&config);
    let mut client = server.connect("postgres");
    client.batch_execute(CREATE).unwrap();
    // Without a flush in between, which would come after 10 seconds.
    thread::sleep(Duration::from_millis(50));
    let before = value(&mut client, "SELECT now()").unwrap();
    thread::sleep(Duration::from_millis(50));
    client.batch_execute("DELETE FROM t").unwrap();
    assert_eq!(value(&mut client, COUNT).unwrap(), "0");

    client
        .batch_execute(&format!("RESTORE main TO '{before}' KEEPING mistake"))
        .unwrap();
    assert_eq!(value(&mut client, COUNT).unwrap(), "2");
    // Also after the server starts again.
    server.terminate();
    let server = Server::start(&config);
    let mut client = server.connect("postgres");
    assert_eq!(value(&mut client, COUNT).unwrap(), "2");
    client.batch_execute("USE BRANCH mistake").unwrap();
    assert_eq!(value(&mut client, COUNT).unwrap(), "0");
}

#[test]
fn a_wrong_config_starts_nothing() {
    let directory = Directory::new("wrong");
    let config = directory.write(
        r#"{ "listen": "0.0.0.0:0", "files": "data",
             "databases": [{ "name": "a", "file": "a.db" }] }"#,
    );
    let path = config.to_str().unwrap();
    let output = visaldb(&[path], "");
    assert!(!output.status.success());
    let errors = text(&output.stderr);
    let lines: Vec<_> = errors.lines().collect();
    assert_eq!(lines.len(), 1, "{errors}");
    assert!(lines[0].contains("CREATE DATABASE"));
    assert!(!directory.0.join("data").exists());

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
            keys: None,
        }))
    }

    /// A server on a machine whose disk is `directory`.
    fn start(&self, directory: &Directory) -> Server {
        self.start_with(directory, "")
    }

    /// Like `start`, with more settings for S3, such as `, "flush_interval": "1s"`.
    fn start_with(&self, directory: &Directory, settings: &str) -> Server {
        Server::start(&self.write_config(directory, settings))
    }

    /// The config of `start_with`.
    fn write_config(&self, directory: &Directory, settings: &str) -> PathBuf {
        let Options {
            bucket,
            prefix,
            region,
            endpoint,
            keys: _,
        } = &self.0;
        let optional = |key, value: &Option<String>| {
            let value = value.as_ref();
            value.map_or(String::new(), |value| format!(r#", "{key}": "{value}""#))
        };
        let (region, endpoint) = (optional("region", region), optional("endpoint", endpoint));
        directory.write(&format!(
            r#"{{ "listen": "127.0.0.1:0",
                "s3": {{ "bucket": "{bucket}", "prefix": "{prefix}", "local_path": "data"
                    {region}{endpoint}{settings} }} }}"#
        ))
    }

    /// A server that has the databases `shop` and `bank`.
    fn start_with_databases(&self, directory: &Directory) -> Server {
        let server = self.start(directory);
        let mut first = server.connect("postgres");
        first.batch_execute("CREATE DATABASE shop").unwrap();
        first.batch_execute("CREATE DATABASE bank").unwrap();
        server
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

/// A server that has no credentials of S3 but those in its config: none from the environment,
/// from `~/.aws`, or from the machine.
fn only_config_keys(config: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
    let nowhere = config.with_file_name("no-aws-file");
    command.arg(config);
    command.env("AWS_SHARED_CREDENTIALS_FILE", &nowhere);
    command.env("AWS_CONFIG_FILE", &nowhere);
    command.env("AWS_EC2_METADATA_DISABLED", "true");
    for key in [
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    ] {
        command.env_remove(key);
    }
    command
}

#[test]
fn the_keys_of_s3_can_be_in_the_config() {
    let Some(bucket) = Bucket::new("keys") else {
        return;
    };
    let (Ok(id), Ok(secret)) = (
        env::var("AWS_ACCESS_KEY_ID"),
        env::var("AWS_SECRET_ACCESS_KEY"),
    ) else {
        eprintln!("skipped: AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY are not set");
        return;
    };
    let directory = Directory::new("keys");
    // Without them, the server cannot reach the bucket, so the test shows that it uses them.
    let config = bucket.write_config(&directory, "");
    let output = only_config_keys(&config).output().unwrap();
    let error = text(&output.stderr);
    assert!(
        !output.status.success() && error.contains("no credentials"),
        "{error}"
    );

    let keys = format!(r#", "access_key_id": "{id}", "secret_access_key": "{secret}""#);
    let config = bucket.write_config(&directory, &keys);
    let server = Server::start_from(&mut only_config_keys(&config));
    let mut client = server.connect("postgres");
    client.batch_execute(CREATE).unwrap();
    assert_eq!(value(&mut client, COUNT).unwrap(), "2");
    drop(client);
    server.terminate();
}

#[test]
fn a_server_that_ends_in_order_leaves_everything_in_s3() {
    let Some(bucket) = Bucket::new("moves") else {
        return;
    };
    let first = Directory::new("moves-first");
    let server = bucket.start_with_databases(&first);
    server.connect("shop").batch_execute(CREATE).unwrap();
    server.terminate();
    // Another machine has nothing of the disk.
    let second = Directory::new("moves-second");
    let server = bucket.start(&second);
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
    let server = bucket.start(&directory);
    server
        .connect("postgres")
        .batch_execute("CREATE DATABASE shop")
        .unwrap();
    let mut client = server.connect("shop");
    client.batch_execute(CREATE).unwrap();
    // As someone would read it from a clock, in another time zone.
    let time = "SELECT now()";
    // Without a flush in between, which would come after 10 seconds.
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
    let server = bucket.start_with_databases(&directory);
    server.connect("shop").batch_execute(CREATE).unwrap();
    drop(server);
    let server = bucket.start(&directory);
    assert_eq!(value(&mut server.connect("shop"), COUNT).unwrap(), "2");
}

#[test]
fn a_dropped_database_in_s3_stays_dropped() {
    let Some(bucket) = Bucket::new("dropped") else {
        return;
    };
    let directory = Directory::new("dropped");
    let server = bucket.start_with_databases(&directory);
    server.connect("bank").batch_execute(CREATE).unwrap();
    server.connect("shop").batch_execute(CREATE).unwrap();
    let mut first = server.connect("postgres");
    let start = Instant::now();
    while let Err(found) = first.batch_execute("DROP DATABASE bank") {
        assert_eq!(found.code(), Some(&SqlState::OBJECT_IN_USE), "{found:?}");
        assert!(start.elapsed() < Duration::from_secs(10), "still in use");
        thread::sleep(Duration::from_millis(20));
    }
    server.terminate();
    // Another machine does not find it either.
    let other = Directory::new("dropped-other");
    let server = bucket.start(&other);
    let gone = server.try_connect("bank", "user=anyone");
    assert_eq!(code(gone), SqlState::UNDEFINED_DATABASE);
    assert_eq!(value(&mut server.connect("shop"), COUNT).unwrap(), "2");
    // A new one with the same name has nothing of the old one.
    server
        .connect("postgres")
        .batch_execute("CREATE DATABASE bank")
        .unwrap();
    assert!(value(&mut server.connect("bank"), COUNT).is_err());
}

#[test]
fn a_database_that_another_server_created_is_never_deleted() {
    let Some(bucket) = Bucket::new("created-elsewhere") else {
        return;
    };
    let first = Directory::new("created-elsewhere-first");
    let old = bucket.start(&first);
    let mut late = old.connect("postgres");
    // It takes `postgres`, and creates a database that the first one does not know.
    let second = Directory::new("created-elsewhere-second");
    let new = bucket.start(&second);
    let mut client = new.connect("postgres");
    client.batch_execute("CREATE DATABASE shop").unwrap();
    new.connect("shop").batch_execute(CREATE).unwrap();
    // This one used to delete what the other wrote, and to create it again.
    let found = late.batch_execute("CREATE DATABASE shop").unwrap_err();
    assert_eq!(
        found.code(),
        Some(&SqlState::DUPLICATE_DATABASE),
        "{found:?}"
    );
    new.terminate();
    old.terminate();
    let third = Directory::new("created-elsewhere-third");
    let server = bucket.start(&third);
    assert_eq!(value(&mut server.connect("shop"), COUNT).unwrap(), "2");
}

#[test]
fn a_server_whose_databases_were_taken_stops_serving_them() {
    let Some(bucket) = Bucket::new("taken") else {
        return;
    };
    let first = Directory::new("taken-first");
    let old = bucket.start_with_databases(&first);
    let mut client = old.connect("shop");
    client.batch_execute(CREATE).unwrap();
    let second = Directory::new("taken-second");
    // It opens every database in the bucket.
    let new = bucket.start(&second);

    // It only reads, and still finds out.
    let start = Instant::now();
    let error = loop {
        match value(&mut client, COUNT) {
            Ok(_) => assert!(start.elapsed() < Duration::from_secs(30), "still served"),
            Err(error) => break error,
        }
        thread::sleep(Duration::from_millis(200));
    };
    // The error and the end of the session arrive together, and the client of `postgres` may
    // report only the end. A new session, below, gets the error for certain.
    let is_shut_down = error.code() == Some(&SqlState::ADMIN_SHUTDOWN);
    assert!(is_shut_down || error.is_closed(), "{error:?}");
    // The session has ended.
    assert!(value(&mut client, "SELECT 1").is_err());
    let again = old.try_connect("shop", "user=anyone");
    assert_eq!(code(again), SqlState::ADMIN_SHUTDOWN);
    // The other one too, once it notices.
    let start = Instant::now();
    while old.try_connect("bank", "user=anyone").is_ok() {
        assert!(start.elapsed() < Duration::from_secs(30), "still served");
        thread::sleep(Duration::from_millis(200));
    }
    // The one that has it now goes on.
    let mut client = new.connect("shop");
    let create = "CREATE TABLE u (id INT PRIMARY KEY); INSERT INTO u VALUES (1)";
    client.batch_execute(create).unwrap();
    assert_eq!(value(&mut client, "SELECT id FROM u").unwrap(), "1");
}

/// Writes a new certificate for this computer, and returns a client that only trusts that.
fn new_certificate(directory: &Directory) -> MakeRustlsConnect {
    certificate_of_kind(directory, &PKCS_ECDSA_P256_SHA256)
}

fn certificate_of_kind(
    directory: &Directory,
    kind: &'static SignatureAlgorithm,
) -> MakeRustlsConnect {
    let mut names = vec!["localhost".to_owned(), "127.0.0.1".to_owned()];
    names.extend(own_address().map(|address| address.to_string()));
    let signing_key = KeyPair::generate_for(kind).unwrap();
    let parameters = CertificateParams::new(names).unwrap();
    let cert = parameters.self_signed(&signing_key).unwrap();
    fs::write(directory.0.join("server.crt"), cert.pem()).unwrap();
    fs::write(directory.0.join("server.key"), signing_key.serialize_pem()).unwrap();
    let mut trusted = RootCertStore::empty();
    trusted.add(cert.der().clone()).unwrap();
    let provider = aws_lc_rs::default_provider().into();
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(trusted)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"postgresql".to_vec()];
    MakeRustlsConnect::new(config)
}

/// An address of this computer that is not the loopback, so that a client looks like one on
/// another computer. Sends nothing.
fn own_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let address = socket.local_addr().ok()?.ip();
    (!address.is_loopback()).then_some(address)
}

fn tls_config(directory: &Directory, listen: &str, settings: &str) -> PathBuf {
    directory.write(&format!(
        r#"{{ "listen": "{listen}:0", {settings} "files": "data",
             "users": [{{ "user": "app", "password": "secret" }}] }}"#
    ))
}

const TLS: &str = r#""tls": { "cert": "server.crt", "key": "server.key" },"#;
const NO_TLS: &str = r#""dangerous_allow_no_tls": true,"#;

fn login(server: &Server, host: &str, options: &str) -> String {
    let port = server.port;
    format!("host={host} port={port} dbname=postgres user=app password=secret {options}")
}

#[test]
fn clients_can_check_the_certificate_and_bind_the_login_to_it() {
    let directory = Directory::new("tls");
    let trusting = new_certificate(&directory);
    let server = Server::start(&tls_config(&directory, "127.0.0.1", TLS));
    for options in [
        "sslmode=require",
        "sslmode=require channel_binding=require",
        "sslmode=require channel_binding=disable",
        "sslmode=require sslnegotiation=direct channel_binding=require",
    ] {
        let parameters = login(&server, "localhost", options);
        let mut client = Client::connect(&parameters, trusting.clone()).expect(options);
        assert_eq!(value(&mut client, "SELECT 1").unwrap(), "1", "{options}");
        let large = "x".repeat(300_000);
        let query = format!("SELECT '{large}'");
        assert_eq!(value(&mut client, &query).unwrap(), large);
    }
    // The password still counts.
    let wrong = login(&server, "localhost", "sslmode=require").replace("secret", "other");
    let wrong = Client::connect(&wrong, trusting.clone());
    assert_eq!(code(wrong), SqlState::INVALID_PASSWORD);
    // One that trusts another certificate notices.
    let other = Directory::new("tls-other");
    let suspicious = new_certificate(&other);
    let require = login(&server, "localhost", "sslmode=require");
    assert!(Client::connect(&require, suspicious).is_err());
    // On this computer it is not needed.
    Client::connect(&login(&server, "127.0.0.1", ""), NoTls).unwrap();
}

#[test]
fn other_computers_must_use_tls_unless_it_is_allowed_not_to() {
    let Some(address) = own_address() else {
        eprintln!("skipped: this computer has no network");
        return;
    };
    let address = address.to_string();
    let directory = Directory::new("tls-others");
    let trusting = new_certificate(&directory);
    let both = format!("{TLS} {NO_TLS}");
    for (settings, with, without) in [
        (TLS, true, false),
        (NO_TLS, false, true),
        (both.as_str(), true, true),
    ] {
        let server = Server::start(&tls_config(&directory, "0.0.0.0", settings));
        let require = login(&server, &address, "sslmode=require");
        let result = Client::connect(&require, trusting.clone());
        assert_eq!(result.is_ok(), with, "{settings}: {:?}", result.err());
        match Client::connect(&login(&server, &address, ""), NoTls) {
            Ok(_) => assert!(without, "{settings}"),
            Err(error) => {
                assert!(!without, "{settings}: {error:?}");
                let error = error.as_db_error().unwrap();
                assert_eq!(*error.code(), SqlState::INVALID_AUTHORIZATION_SPECIFICATION);
                assert!(error.message().contains("sslmode=require"), "{error}");
            }
        }
        Client::connect(&login(&server, "127.0.0.1", ""), NoTls).unwrap();
    }
}

#[test]
fn a_renewed_certificate_is_used_without_a_restart() {
    let directory = Directory::new("tls-renewed");
    let old = new_certificate(&directory);
    let server = Server::start(&tls_config(&directory, "127.0.0.1", TLS));
    let parameters = login(
        &server,
        "localhost",
        "sslmode=require channel_binding=require",
    );
    let connect = |trusting: &MakeRustlsConnect| Client::connect(&parameters, trusting.clone());
    let wait = || thread::sleep(Duration::from_millis(1100));
    let mut open = connect(&old).unwrap();

    // Only half of the new one is there, and then a damaged one: the old one goes on.
    let key = directory.0.join("server.key");
    let old_key = fs::read(&key).unwrap();
    let new = new_certificate(&directory);
    let new_key = fs::read(&key).unwrap();
    for broken in [old_key.as_slice(), b"nothing"] {
        fs::write(&key, broken).unwrap();
        wait();
        connect(&old).unwrap();
        assert!(connect(&new).is_err());
    }
    fs::remove_file(&key).unwrap();
    wait();
    connect(&old).unwrap();

    fs::write(&key, new_key).unwrap();
    wait();
    connect(&new).unwrap();
    assert!(connect(&old).is_err());
    assert_eq!(value(&mut open, "SELECT 1").unwrap(), "1");
}

#[test]
fn a_certificate_that_cannot_be_used_starts_nothing() {
    let directory = Directory::new("tls-wrong");
    let config = tls_config(&directory, "127.0.0.1", TLS);
    let refused = |reason: &str| {
        let output = visaldb(&[config.to_str().unwrap()], "");
        let errors = text(&output.stderr);
        assert!(
            !output.status.success() && errors.contains(reason),
            "{errors}"
        );
        assert!(!directory.0.join("data").exists());
    };
    refused("tls: cannot read");
    new_certificate(&directory);
    let (certificate, key) = (
        directory.0.join("server.crt"),
        directory.0.join("server.key"),
    );
    let first = fs::read(&key).unwrap();
    new_certificate(&directory);
    fs::write(&key, first).unwrap();
    refused("server.key: ");
    fs::write(&key, "").unwrap();
    refused("has no key in PEM");
    fs::write(&certificate, "").unwrap();
    refused("has no certificate in PEM");
}

#[test]
fn a_certificate_that_a_login_cannot_be_bound_to_still_encrypts() {
    let directory = Directory::new("tls-ed25519");
    let trusting = certificate_of_kind(&directory, &PKCS_ED25519);
    let server = Server::start(&tls_config(&directory, "127.0.0.1", TLS));
    let parameters = login(&server, "localhost", "sslmode=require");
    let mut client = Client::connect(&parameters, trusting).unwrap();
    assert_eq!(value(&mut client, "SELECT 1").unwrap(), "1");
}

#[test]
fn this_computer_is_known_on_a_socket_for_ipv4_and_ipv6() {
    if std::net::TcpListener::bind("[::]:0").is_err() {
        eprintln!("skipped: this computer has no IPv6");
        return;
    }
    let directory = Directory::new("tls-ipv6");
    new_certificate(&directory);
    let server = Server::start(&tls_config(&directory, "[::]", TLS));
    // Here the server sees ::ffff:127.0.0.1.
    Client::connect(&login(&server, "127.0.0.1", ""), NoTls).unwrap();
    if let Some(address) = own_address() {
        let result = Client::connect(&login(&server, &address.to_string(), ""), NoTls);
        assert_eq!(code(result), SqlState::INVALID_AUTHORIZATION_SPECIFICATION);
    }
}
