//! The command line program.

mod config;
mod output;
mod password;
mod query;
mod serve;
mod storage;

use std::{
    io,
    path::Path,
    pin::pin,
    process::ExitCode,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
};

use visaldb::{
    Database, Error,
    relational::check_integrity,
    store::{Cache, FileStore, MAIN_BRANCH},
};

const HELP: &str = r#"Usage: visaldb query [--csv] FILE [SQL]
       visaldb serve [--port PORT] FILE
       visaldb serve CONFIG
       visaldb check FILE
       visaldb password

query runs SQL statements on a database file. Without SQL, it reads statements from
the input, or from you if that is a terminal.

serve lets PostgreSQL clients use the file, such as psql. Only programs on this
computer can connect, and they need no password.

With a config, serve has any number of databases: a file each in a directory, or all
in S3. The config is JSON, and `visaldb CONFIG` does the same:

  {
    "listen": "127.0.0.1:5432",
    "memory_cache": "256MB",
    "files": "/var/lib/visaldb",
    "users": [{ "user": "...", "password": "..." }]
  }

or, instead of "files":

    "s3": { "bucket": "...", "local_path": "/var/lib/visaldb", "retention": "7d" }

The server finds the databases there. Without any, it makes one named postgres.
Clients add and remove them with CREATE DATABASE and DROP DATABASE.

Other computers can connect if "listen" is an address that they can reach, such as
"0.0.0.0:5432". Then it needs a certificate, and they must use TLS:

    "tls": { "cert": "server.crt", "key": "server.key" }

Without one, "dangerous_allow_no_tls": true sends everything unencrypted. Without
"users", it needs "dangerous_allow_no_password": true, which lets everyone in.

The admin pages are for a browser, at http://127.0.0.1:5480. With "users", they ask
for the same login. "admin": false turns them off, and another address for them is

    "admin": { "listen": "127.0.0.1:5480" }

Where other computers can reach them, they need what the server needs: TLS and users.

check reads everything, and looks for mistakes such as an index that does not match
its table. It prints them, or nothing if there are none.

A database in S3 can go back to an earlier time, in UTC, as long ago as "retention"
says:

  CREATE BRANCH look FROM main AT '2026-12-20 14:03';
  RESTORE main TO '2026-12-20 14:03' KEEPING main_before;

password asks for a password, and prints what a config can have instead of it.

query and serve create the file if it does not exist.

  --csv         Print rows as CSV
  --port PORT   Listen on this port instead of 5432
"#;

/// Memory for pages of the file.
const CACHE_BYTES: usize = 256 << 20;

/// Why the program stops early. Is shown to the user.
type Failure = Box<dyn std::error::Error>;

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let result = match arguments.first().map(String::as_str) {
        Some("query") => query::run(&arguments[1..]),
        Some("serve") => serve::run(&arguments[1..]),
        Some("check") => check(&arguments[1..]),
        Some("password") => password::run(&arguments[1..]),
        Some("help" | "--help" | "-h") => {
            print!("{HELP}");
            Ok(())
        }
        Some(path) if config::is_config(Path::new(path)) => serve::run(&arguments),
        Some(other) => Err(format!("unknown command {other:?}\n\n{HELP}").into()),
        None => Err(HELP.into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        // Who reads our output, such as `head`, has enough.
        Err(error) if is_closed_pipe(&error) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn is_closed_pipe(error: &Failure) -> bool {
    let error = error.downcast_ref::<io::Error>();
    error.is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
}

fn check(arguments: &[String]) -> Result<(), Failure> {
    let [path] = arguments else {
        return Err(HELP.into());
    };
    if !Path::new(path).exists() {
        return Err(format!("{path} does not exist").into());
    }
    let database = open(path)?;
    let snapshot = block_on(database.read(MAIN_BRANCH))?;
    let problems = block_on(check_integrity(&snapshot))?;
    if problems.is_empty() {
        return Ok(());
    }
    for problem in &problems {
        println!("{problem}");
    }
    Err(format!("{path} has {} problems", problems.len()).into())
}

fn open(path: &str) -> Result<Database<Cache<FileStore>>, Failure> {
    let path = Path::new(path);
    if config::is_config(path) {
        let show = path.display();
        let reason = "is a config. Start it with `visaldb serve`, and use a PostgreSQL client";
        return Err(format!("{show} {reason}").into());
    }
    Ok(Database::new(Cache::new(open_file(path)?, CACHE_BYTES)))
}

/// Creates the file if there is none.
fn open_file(path: &Path) -> Result<FileStore, Failure> {
    let show = path.display();
    if !path.exists() {
        eprintln!("creating {show}");
    }
    let store = FileStore::open(path).map_err(|error| match error {
        Error::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
            format!("{show} is in use by another program")
        }
        Error::CorruptPage(_) => format!("{show} is damaged, or not a database: {error}"),
        error => format!("cannot open {show}: {error}"),
    })?;
    Ok(store)
}

/// Returns whether there are only spaces, comments and the semicolon.
fn is_empty(statement: &str) -> bool {
    let mut rest = statement.trim_start();
    loop {
        let end = match rest {
            _ if rest.starts_with("--") => rest.find('\n').map(|end| end + 1),
            _ if rest.starts_with("/*") => rest.find("*/").map(|end| end + 2),
            _ => return rest.is_empty() || rest == ";",
        };
        rest = end.map_or("", |end| &rest[end..]).trim_start();
    }
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs a future on this thread until it is done.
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
