//! The command line program.

mod output;
mod query;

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
    store::{Cache, FileStore},
};

const HELP: &str = "\
Usage: visaldb query [--csv] FILE [SQL]

Runs SQL statements on a database file, which is created if it does not exist.
Without SQL, it reads statements from the input, or from you if that is a terminal.

  --csv   Print rows as CSV
";

/// Memory for pages of the file.
const CACHE_BYTES: usize = 256 << 20;

/// Why the program stops early. Is shown to the user.
type Failure = Box<dyn std::error::Error>;

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let result = match arguments.first().map(String::as_str) {
        Some("query") => query::run(&arguments[1..]),
        Some("help" | "--help" | "-h") => {
            print!("{HELP}");
            Ok(())
        }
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

fn open(path: &str) -> Result<Database<Cache<FileStore>>, Failure> {
    if !Path::new(path).exists() {
        eprintln!("creating {path}");
    }
    let store = FileStore::open(path).map_err(|error| match error {
        Error::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
            format!("{path} is in use by another program")
        }
        Error::CorruptPage(_) => format!("{path} is damaged, or not a database: {error}"),
        error => format!("cannot open {path}: {error}"),
    })?;
    Ok(Database::new(Cache::new(store, CACHE_BYTES)))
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
