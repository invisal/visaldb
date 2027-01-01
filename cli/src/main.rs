//! The command line program.

mod config;
mod output;
mod password;
mod query;
mod remote;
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
    Database,
    relational::check_integrity,
    store::{Cache, Durability, LocalLog, MAIN_BRANCH, S3Options, S3Store},
};

use storage::{Objects, Storage};

/// See cli/Cargo.toml.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const HELP: &str = r#"Usage: visaldb query [--csv] DATABASE [SQL]
       visaldb serve [OPTIONS] DIRECTORY
       visaldb serve CONFIG
       visaldb check DATABASE
       visaldb password
       visaldb --version

A DATABASE is a directory, or for query also the address of a server that runs.

query runs SQL statements on a database. Without SQL, it reads statements from the
input, or from you if that is a terminal. On a server, it logs in like any client:

  visaldb query postgres://ana@db.example.com:5432/shop "SELECT count(*) FROM orders"

Only the host has to be there: the port is 5432, and the database postgres. The user
and the password are those in VISALDB_USER and VISALDB_PASSWORD, which the server made
its first user from, or postgres and what you type. TLS is used if the server has it,
with any certificate. ?sslmode=require at the end refuses a server without TLS, and
?sslmode=disable does not ask for it.

serve lets PostgreSQL clients, such as psql, use all databases in a directory. It
makes the directory, and a database named postgres, if there is none:

  visaldb serve ./data

Clients connect to 127.0.0.1:5432, and browsers to http://127.0.0.1:5480. Clients add
and remove databases with CREATE DATABASE and DROP DATABASE.

  --listen ADDRESS            For clients, such as 0.0.0.0:5432
  --admin-listen ADDRESS      For browsers, such as 0.0.0.0:5480
  --dangerous-allow-no-tls    Other computers may connect without TLS

Without users, everyone on this computer may do everything. VISALDB_PASSWORD in the
environment makes the first user, an admin named postgres, or as VISALDB_USER says.
If other computers can connect, there has to be one, so without a password the server
makes one, and prints it once. From then on, admins change the users:

  CREATE ROLE ana LOGIN PASSWORD '...';
  GRANT reader ON DATABASE shop TO ana;
  GRANT editor ON ALL DATABASES TO ana;
  GRANT admin TO ana;

A reader only reads, an editor also changes data and tables, and an admin may do
everything. A new role can use no database until it gets one.

An agent, such as Claude, uses the server with MCP at /mcp on the address for
browsers. "Connect an agent" on the Users page there makes a role for it, and shows
the token to give it. Without users it needs none on this computer.

If other computers can connect, they must use TLS. Without a certificate the server
makes one, which clients cannot check.

A config says more, and can have the databases in S3. It is JSON, and
`visaldb CONFIG` does the same:

  {
    "listen": "127.0.0.1:5432",
    "memory_cache": "256MB",
    "statement_memory": "1GB",
    "files": "/var/lib/visaldb",
    "users": [{ "user": "...", "password": "..." }]
  }

"files" can also say how far back the databases can go:

    "files": { "path": "/var/lib/visaldb", "retention": "7d" }

or, instead of "files":

    "s3": { "bucket": "...", "local_path": "/var/lib/visaldb", "retention": "7d" }

"users" are admins that only the config can change. A certificate that clients can
check, and the address of the admin pages, or false for none, are

    "tls": { "cert": "server.crt", "key": "server.key" }
    "admin": { "listen": "127.0.0.1:5480" }

"dangerous_allow_no_tls": true lets other computers send everything unencrypted, and
"dangerous_allow_no_password": true lets everyone in, as long as there are no users.

check reads everything, and looks for mistakes such as an index that does not match
its table. It prints them, or nothing if there are none.

A database can go back to an earlier time, in UTC, as long ago as "retention" says
(an hour, unless the config says more):

  CREATE BRANCH look FROM main AT '2026-12-20 14:03';
  RESTORE main TO '2026-12-20 14:03' KEEPING main_before;

password asks for a password, and prints what a config can have instead of it.

query creates the database if it is a directory that does not exist.

  --csv         Print rows as CSV
"#;

/// In the directory of a database, the log of the commits that are not in a segment yet.
const LOG: &str = ".log";

/// Memory for pages of the database.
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
        Some("version" | "--version" | "-V") => {
            println!("visaldb {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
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

fn open(path: &str) -> Result<Database<Cache<Storage>>, Failure> {
    let path = Path::new(path);
    let show = path.display();
    if config::is_config(path) {
        let reason = "is a config. Start it with `visaldb serve`, and use a PostgreSQL client";
        return Err(format!("{show} {reason}").into());
    }
    if path.is_file() {
        return Err(format!(
            "{show} is a file, but a database is a directory. A database of one file, from an \
             older version, cannot be opened any more"
        )
        .into());
    }
    // Not a directory that has something else, such as the home directory.
    let is_ours = |name: &str| matches!(name, "segment" | "checkpoint" | "log" | ".lock" | LOG);
    match std::fs::read_dir(path) {
        Ok(entries) => {
            let mut names = entries.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
            let has_other = names.any(|name| !is_ours(&name));
            if has_other && !path.join("segment").is_dir() {
                return Err(format!("{show} is a directory, but not a database").into());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => eprintln!("creating {show}"),
        Err(error) => return Err(format!("cannot open {show}: {error}").into()),
    }
    let objects = Objects::open_directory(path)?;
    // The same log as the server's, which can have commits that no segment has yet.
    let options = S3Options {
        durability: Durability::Local(LocalLog::new(path.join(LOG))),
        ..S3Options::default()
    };
    let store = block_on(S3Store::open_with(objects, options)).map_err(|error| match error {
        error @ (visaldb::Error::CorruptObject(_) | visaldb::Error::CorruptPage(_)) => {
            format!("{show} is damaged, or not a database: {error}")
        }
        error => format!("cannot open {show}: {error}"),
    })?;
    Ok(Database::new(Cache::new(store, CACHE_BYTES)))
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
