//! Runs the statements of `statements.py` on one database, and prints how many ran in a second.
//!
//! `python3 bench/statements.py --against sqlite` runs this, and so it does for Turso and MySQL.
//! pgbench cannot be the client there: MySQL has another protocol, and SQLite and Turso have no
//! server. So this is the client of both sides of those reports, and it does what pgbench does:
//! every client has a connection and prepared statements, and runs a transaction again after a
//! conflict.
//!
//!     compare <database> <where> <clients> <seconds> <rounds>
//!
//! | Database | Where | How |
//! |---|---|---|
//! | `visaldb` | a directory | in this process, as SQLite and Turso are |
//! | `sqlite`, `turso` | a file | in this process |
//! | `wire` | `host=... port=...` | a server with the protocol of PostgreSQL, such as visaldb |
//! | `mysql` | `mysql://...` | a server |
//!
//! The work is on stdin, in parts that begin with `@` at the start of a line. The first part
//! creates the tables, with `;` at the end of the line of each statement. Every other part is a
//! kind of transaction: a line with the highest ID (or `new`, or `none`), how often the
//! statements run in a transaction, how many names there are, and the statement that begins a
//! transaction, with tabs between them. Then the statements, each in a line. `:id`, `:area`
//! and `:name` in them are values.
//!
//! It prints `loaded` and the version of the database, if it knows it, and then a line for each measurement: the number of the kind, the
//! clients, the transactions in a second and the rows of one, or `failed` and why. The rows
//! are there to see that two databases answer the same.

use std::{
    io::{Read, Write},
    pin::pin,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{Receiver, Sender, channel},
    },
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
    time::{Duration, Instant},
};

use visaldb::{
    Error,
    relational::{Type, Value},
    sql::{Connection, Prepared},
    store::{Cache, DirObjects, Durability, LocalLog, MAIN_BRANCH, S3Options, S3Store},
};

const VARIABLES: [&str; 3] = ["id", "area", "name"];
/// How often a transaction is tried, as pgbench has it.
const TRIES: usize = 100;
/// For pages, as the server of visaldb has it.
const CACHE: usize = 256 << 20;
/// How long a client waits for another one that writes, where that is a setting.
const PATIENCE: Duration = Duration::from_secs(5);

const BEGIN: usize = 0;
const COMMIT: usize = 1;
const ROLLBACK: usize = 2;

struct Fail {
    /// The transaction can run again: it met another one.
    again: bool,
    message: String,
}

impl Fail {
    fn new(error: impl ToString) -> Self {
        let message = error.to_string();
        Self { again: false, message }
    }
}

/// A statement where the values are cut out.
struct Statement {
    /// One more than `variables`.
    text: Vec<String>,
    /// Which of `VARIABLES` is between two texts.
    variables: Vec<usize>,
}

impl Statement {
    fn parse(sql: &str) -> Self {
        let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
        let (mut text, mut variables, mut start) = (Vec::new(), Vec::new(), 0);
        for (at, _) in sql.match_indices(':') {
            let before = sql[..at].bytes().next_back();
            if at < start || before.is_some_and(|byte| byte == b':' || is_word(byte)) {
                continue;
            }
            let rest = &sql[at + 1..];
            let found = VARIABLES.iter().position(|name| {
                rest.starts_with(name) && !rest[name.len()..].bytes().next().is_some_and(is_word)
            });
            if let Some(variable) = found {
                text.push(sql[start..at].to_owned());
                variables.push(variable);
                start = at + 1 + VARIABLES[variable].len();
            }
        }
        text.push(sql[start..].to_owned());
        Self { text, variables }
    }

    /// The statement with what `mark` returns for each value: it gets the place, from 0, and
    /// the variable.
    fn write(&self, mut mark: impl FnMut(usize, usize) -> String) -> String {
        let mut sql = self.text[0].clone();
        for (place, (&variable, text)) in self.variables.iter().zip(&self.text[1..]).enumerate() {
            sql += &mark(place, variable);
            sql += text;
        }
        sql
    }

    /// The statement with `$1` or `?1` for the first variable in it, and so on, and the
    /// variable of each number.
    fn numbered(&self, sign: &str) -> (String, Vec<usize>) {
        let mut used = Vec::new();
        let sql = self.write(|_, variable| {
            let known = used.iter().position(|&other| other == variable);
            let number = known.unwrap_or_else(|| {
                used.push(variable);
                used.len() - 1
            });
            format!("{sign}{}", number + 1)
        });
        (sql, used)
    }
}

/// One connection. Its statements have numbers: first `BEGIN`, `COMMIT` and `ROLLBACK`.
trait Client {
    /// Runs a statement once, without values.
    fn execute(&mut self, sql: &str) -> Result<(), Fail>;
    /// Forgets the prepared statements, so that the next one has the number 0.
    fn forget(&mut self);
    /// Prepares the statement that has the next number.
    fn prepare(&mut self, statement: &Statement) -> Result<(), Fail>;
    /// Runs a prepared statement, takes all of its rows, and returns how many there were.
    fn run(&mut self, statement: usize, values: &[i64; 3]) -> Result<usize, Fail>;
}

trait Database: Sync {
    fn connect(&self) -> Result<Box<dyn Client + '_>, Fail>;

    /// Where only this program knows it.
    fn version(&self) -> &str {
        ""
    }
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

// visaldb, in this process.

type Store = Cache<S3Store<DirObjects>>;

struct Ours(&'static visaldb::Database<Store>);

impl Ours {
    fn open(path: &str) -> Result<Self, Fail> {
        // As the server has it: a commit is safe once it is in the log on the disk.
        let objects = DirObjects::open(path).map_err(Fail::new)?;
        let options = S3Options {
            durability: Durability::Local(LocalLog::new(format!("{path}/.log"))),
            ..S3Options::default()
        };
        let store = block_on(S3Store::open_with(objects, options)).map_err(ours)?;
        let database: &'static _ = Box::leak(Box::new(visaldb::Database::new(Cache::new(store, CACHE))));
        // And as the server does it: the log goes into a segment from time to time.
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_secs(1));
                if let Err(error) = block_on(database.store().store().flush_if_due()) {
                    eprintln!("flush: {error}");
                }
            }
        });
        Ok(Self(database))
    }
}

fn ours(error: Error) -> Fail {
    let again = match &error {
        Error::Conflict { .. } => true,
        Error::Raised(raised) => matches!(&*raised.code, "40001" | "40P01"),
        _ => false,
    };
    Fail { again, message: error.to_string() }
}

struct OursClient {
    connection: Connection<'static, Store>,
    /// With the variable of each parameter, and whether it is a text.
    prepared: Vec<(Prepared, Vec<(usize, bool)>)>,
}

impl Database for Ours {
    fn connect(&self) -> Result<Box<dyn Client + '_>, Fail> {
        let connection = self.0.connect(MAIN_BRANCH);
        Ok(Box::new(OursClient { connection, prepared: Vec::new() }))
    }
}

impl Client for OursClient {
    fn forget(&mut self) {
        self.prepared.clear();
    }

    fn execute(&mut self, sql: &str) -> Result<(), Fail> {
        block_on(self.connection.execute(sql, &[])).map_err(ours)?;
        Ok(())
    }

    fn prepare(&mut self, statement: &Statement) -> Result<(), Fail> {
        let (sql, variables) = statement.numbered("$");
        let prepared = self.connection.prepare(&sql).map_err(ours)?;
        let described = block_on(self.connection.describe(&prepared, &[])).map_err(ours)?;
        // A value is a text where the statement wants one, as a client sends it.
        let is_text = |number: usize| {
            let found = described.parameters.get(number).copied().flatten();
            matches!(found, Some(Type::Text | Type::Character))
        };
        let parameters = variables.iter().enumerate();
        let parameters = parameters.map(|(number, &variable)| (variable, is_text(number)));
        self.prepared.push((prepared, parameters.collect()));
        Ok(())
    }

    fn run(&mut self, statement: usize, values: &[i64; 3]) -> Result<usize, Fail> {
        let (prepared, parameters) = &self.prepared[statement];
        let parameters = parameters.iter().map(|&(variable, is_text)| match is_text {
            true => Value::Text(values[variable].to_string()),
            false => Value::Integer(values[variable]),
        });
        let parameters: Vec<_> = parameters.collect();
        let result = block_on(self.connection.run(prepared, &parameters)).map_err(ours)?;
        Ok(result.rows.len())
    }
}

// A server with the protocol of PostgreSQL.

struct Wire(String);

struct WireClient {
    client: postgres::Client,
    prepared: Vec<(postgres::Statement, Vec<usize>)>,
}

/// A value, sent as the type that the server wants.
#[derive(Debug)]
struct Number(i64);

impl postgres::types::ToSql for Number {
    fn to_sql(
        &self,
        wanted: &postgres::types::Type,
        out: &mut postgres::types::private::BytesMut,
    ) -> Result<postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        use postgres::types::Type;
        match *wanted {
            Type::INT2 => out.extend_from_slice(&(self.0 as i16).to_be_bytes()),
            Type::INT4 => out.extend_from_slice(&(self.0 as i32).to_be_bytes()),
            Type::INT8 => out.extend_from_slice(&self.0.to_be_bytes()),
            Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::UNKNOWN => {
                out.extend_from_slice(self.0.to_string().as_bytes());
            }
            _ => return Err(format!("a value as {wanted} is not known here").into()),
        }
        Ok(postgres::types::IsNull::No)
    }

    fn accepts(_: &postgres::types::Type) -> bool {
        true
    }

    postgres::types::to_sql_checked!();
}

fn wire(error: postgres::Error) -> Fail {
    let code = error.code().map(postgres::error::SqlState::code);
    let message = error.as_db_error().map(|error| error.message().to_owned());
    Fail {
        again: matches!(code, Some("40001" | "40P01")),
        message: message.unwrap_or_else(|| error.to_string()),
    }
}

impl Database for Wire {
    fn connect(&self) -> Result<Box<dyn Client + '_>, Fail> {
        let client = postgres::Client::connect(&self.0, postgres::NoTls).map_err(wire)?;
        Ok(Box::new(WireClient { client, prepared: Vec::new() }))
    }
}

impl Client for WireClient {
    fn forget(&mut self) {
        self.prepared.clear();
    }

    fn execute(&mut self, sql: &str) -> Result<(), Fail> {
        self.client.batch_execute(sql).map_err(wire)
    }

    fn prepare(&mut self, statement: &Statement) -> Result<(), Fail> {
        let (sql, variables) = statement.numbered("$");
        self.prepared.push((self.client.prepare(&sql).map_err(wire)?, variables));
        Ok(())
    }

    fn run(&mut self, statement: usize, values: &[i64; 3]) -> Result<usize, Fail> {
        let (prepared, variables) = &self.prepared[statement];
        let numbers: Vec<_> = variables.iter().map(|&variable| Number(values[variable])).collect();
        let parameters: Vec<_> = numbers.iter().map(|number| number as _).collect();
        Ok(self.client.query(prepared, &parameters).map_err(wire)?.len())
    }
}

// MySQL.

struct MySql(mysql::Opts);

enum MySqlStatement {
    Prepared(mysql::Statement, Vec<usize>),
    /// One that MySQL cannot prepare, such as `BEGIN`.
    Text(String),
}

struct MySqlClient {
    connection: mysql::Conn,
    prepared: Vec<MySqlStatement>,
}

fn my(error: mysql::Error) -> Fail {
    // A deadlock, or a lock that it waited too long for.
    let again = matches!(&error, mysql::Error::MySqlError(error) if matches!(error.code, 1213 | 1205));
    Fail { again, message: error.to_string() }
}

impl Database for MySql {
    fn connect(&self) -> Result<Box<dyn Client + '_>, Fail> {
        let connection = mysql::Conn::new(self.0.clone()).map_err(my)?;
        Ok(Box::new(MySqlClient { connection, prepared: Vec::new() }))
    }
}

impl Client for MySqlClient {
    fn forget(&mut self) {
        self.prepared.clear();
    }

    fn execute(&mut self, sql: &str) -> Result<(), Fail> {
        use mysql::prelude::Queryable;
        self.connection.query_drop(sql).map_err(my)
    }

    fn prepare(&mut self, statement: &Statement) -> Result<(), Fail> {
        use mysql::prelude::Queryable;
        let sql = statement.write(|_, _| "?".to_owned());
        let prepared = match self.connection.prep(&sql) {
            Ok(prepared) => MySqlStatement::Prepared(prepared, statement.variables.clone()),
            // ER_UNSUPPORTED_PS
            Err(mysql::Error::MySqlError(error)) if error.code == 1295 => MySqlStatement::Text(sql),
            Err(error) => return Err(my(error)),
        };
        self.prepared.push(prepared);
        Ok(())
    }

    fn run(&mut self, statement: usize, values: &[i64; 3]) -> Result<usize, Fail> {
        use mysql::prelude::Queryable;
        match &self.prepared[statement] {
            MySqlStatement::Prepared(prepared, variables) => {
                let parameters = variables.iter().map(|&variable| mysql::Value::Int(values[variable]));
                let parameters = mysql::Params::Positional(parameters.collect());
                let mut result = self.connection.exec_iter(prepared, parameters).map_err(my)?;
                let mut count = 0;
                while let Some(rows) = result.iter() {
                    for row in rows {
                        row.map_err(my)?;
                        count += 1;
                    }
                }
                Ok(count)
            }
            MySqlStatement::Text(sql) => self.connection.query_drop(sql).map(|()| 0).map_err(my),
        }
    }
}

// SQLite.

struct Sqlite(String);

impl Sqlite {
    fn open(path: &str) -> Result<Self, Fail> {
        // SQLite counts the memory that it uses, with one lock for all connections. With it,
        // 8 clients that read are slower than one. Its documentation says to turn it off.
        // SAFETY: Nothing has used SQLite yet, and no other thread runs.
        let code = unsafe {
            rusqlite::ffi::sqlite3_config(rusqlite::ffi::SQLITE_CONFIG_MEMSTATUS, 0)
        };
        match code {
            rusqlite::ffi::SQLITE_OK => Ok(Self(path.to_owned())),
            code => Err(Fail::new(format!("SQLite cannot be set up: {code}"))),
        }
    }
}

struct SqliteClient {
    connection: rusqlite::Connection,
    /// SQLite keeps what it prepared by the text.
    prepared: Vec<(String, Vec<usize>)>,
}

fn lite(error: rusqlite::Error) -> Fail {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    let again = matches!(error.sqlite_error_code(), Some(DatabaseBusy | DatabaseLocked));
    Fail { again, message: error.to_string() }
}

impl Database for Sqlite {
    fn connect(&self) -> Result<Box<dyn Client + '_>, Fail> {
        let connection = rusqlite::Connection::open(&self.0).map_err(lite)?;
        connection.busy_timeout(PATIENCE).map_err(lite)?;
        // As most use it: readers do not wait for the one that writes. And every commit waits
        // for the disk. Each connection has a cache of its own, and they cannot share one, so
        // each gets as much as visaldb has for all.
        let settings = format!(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA cache_size = -{};",
            CACHE / 1024
        );
        connection.execute_batch(&settings).map_err(lite)?;
        connection.set_prepared_statement_cache_capacity(64);
        Ok(Box::new(SqliteClient { connection, prepared: Vec::new() }))
    }

    fn version(&self) -> &str {
        rusqlite::version()
    }
}

impl Client for SqliteClient {
    fn forget(&mut self) {
        self.prepared.clear();
    }

    fn execute(&mut self, sql: &str) -> Result<(), Fail> {
        self.connection.execute_batch(sql).map_err(lite)
    }

    fn prepare(&mut self, statement: &Statement) -> Result<(), Fail> {
        let (sql, variables) = statement.numbered("?");
        self.connection.prepare_cached(&sql).map_err(lite)?;
        self.prepared.push((sql, variables));
        Ok(())
    }

    fn run(&mut self, statement: usize, values: &[i64; 3]) -> Result<usize, Fail> {
        let (sql, variables) = &self.prepared[statement];
        let mut prepared = self.connection.prepare_cached(sql).map_err(lite)?;
        for (number, &variable) in variables.iter().enumerate() {
            prepared.raw_bind_parameter(number + 1, values[variable]).map_err(lite)?;
        }
        let (columns, mut count) = (prepared.column_count(), 0);
        let mut rows = prepared.raw_query();
        while let Some(row) = rows.next().map_err(lite)? {
            // SQLite only reads a column when it is asked for.
            for column in 0..columns {
                row.get_ref(column).map_err(lite)?;
            }
            count += 1;
        }
        Ok(count)
    }
}

// Turso.

#[cfg(feature = "turso")]
mod turso_database {
    use super::{CACHE, Client, Database, Fail, PATIENCE, Statement, block_on};

    pub struct Turso(turso::Database);

    struct TursoClient {
        connection: turso::Connection,
        prepared: Vec<(turso::Statement, Vec<usize>)>,
    }

    fn fail(error: turso::Error) -> Fail {
        let again = matches!(error, turso::Error::Busy(_) | turso::Error::BusySnapshot(_));
        Fail { again, message: error.to_string() }
    }

    impl Turso {
        pub fn open(path: &str) -> Result<Self, Fail> {
            let database = block_on(turso::Builder::new_local(path).build()).map_err(fail)?;
            Ok(Self(database))
        }
    }

    impl Database for Turso {
        fn connect(&self) -> Result<Box<dyn Client + '_>, Fail> {
            let connection = self.0.connect().map_err(fail)?;
            connection.busy_timeout(PATIENCE).map_err(fail)?;
            // As for SQLite.
            let cache = format!("PRAGMA cache_size = -{}", CACHE / 1024);
            let mut rows = block_on(connection.query(&cache, ())).map_err(fail)?;
            while block_on(rows.next()).map_err(fail)?.is_some() {}
            Ok(Box::new(TursoClient { connection, prepared: Vec::new() }))
        }
    }

    impl Client for TursoClient {
        fn forget(&mut self) {
            self.prepared.clear();
        }

        fn execute(&mut self, sql: &str) -> Result<(), Fail> {
            let mut rows = block_on(self.connection.query(sql, ())).map_err(fail)?;
            while block_on(rows.next()).map_err(fail)?.is_some() {}
            Ok(())
        }

        fn prepare(&mut self, statement: &Statement) -> Result<(), Fail> {
            let (sql, variables) = statement.numbered("?");
            let prepared = block_on(self.connection.prepare(&sql)).map_err(fail)?;
            self.prepared.push((prepared, variables));
            Ok(())
        }

        fn run(&mut self, statement: usize, values: &[i64; 3]) -> Result<usize, Fail> {
            let (prepared, variables) = &mut self.prepared[statement];
            let parameters: Vec<_> = variables.iter().map(|&variable| values[variable]).collect();
            // A row has all of its columns when it comes.
            let (mut rows, mut count) = (block_on(prepared.query(parameters)).map_err(fail)?, 0);
            while block_on(rows.next()).map_err(fail)?.is_some() {
                count += 1;
            }
            Ok(count)
        }
    }
}

fn open(database: &str, place: &str) -> Result<Box<dyn Database>, Fail> {
    Ok(match database {
        "visaldb" => Box::new(Ours::open(place)?),
        "wire" => Box::new(Wire(place.to_owned())),
        "mysql" => Box::new(MySql(mysql::Opts::from_url(place).map_err(Fail::new)?)),
        "sqlite" => Box::new(Sqlite::open(place)?),
        #[cfg(feature = "turso")]
        "turso" => Box::new(turso_database::Turso::open(place)?),
        _ => return Err(Fail::new(format!("no database {database:?} in this program"))),
    })
}

/// Which ID the statements of a transaction get.
enum Highest {
    /// One that no other client has, and that was in no other run.
    New,
    /// There is none in the statements.
    None,
    /// Any from 1 to this.
    Any(u64),
}

struct Kind {
    highest: Highest,
    /// How often the statements run in a transaction.
    repeat: usize,
    /// `:name` is the ID modulo this.
    names: i64,
    begin: Statement,
    statements: Vec<Statement>,
}

impl Kind {
    fn parse(part: &str) -> Self {
        let (head, statements) = part.split_once('\n').expect("a head and statements");
        let head: Vec<_> = head.split('\t').collect();
        let [highest, repeat, names, begin] = head[..] else {
            panic!("the head of a kind has 4 fields: {head:?}");
        };
        let highest = match highest {
            "new" => Highest::New,
            "none" => Highest::None,
            number => Highest::Any(number.parse().expect("the highest ID")),
        };
        let statements = statements.lines().map(|sql| sql.trim_end_matches(';'));
        Self {
            highest,
            repeat: repeat.parse().expect("how often"),
            names: names.parse().expect("how many names"),
            begin: Statement::parse(begin),
            statements: statements.filter(|sql| !sql.is_empty()).map(Statement::parse).collect(),
        }
    }
}

/// What differs between the clients of a measurement.
struct Numbers {
    /// The number of the measurement, and of the client in it.
    run: i64,
    client: i64,
    /// How many new IDs it has had.
    new: i64,
    random: u64,
}

impl Numbers {
    fn next(&mut self, kind: &Kind) -> [i64; 3] {
        let id = match kind.highest {
            Highest::None => return [0; 3],
            Highest::New => {
                self.new += 1;
                (self.run * 1000 + self.client) * 1_000_000_000 + self.new
            }
            Highest::Any(highest) => {
                // xorshift
                self.random ^= self.random << 13;
                self.random ^= self.random >> 7;
                self.random ^= self.random << 17;
                (1 + self.random % highest) as i64
            }
        };
        [id, id % 10, id % kind.names]
    }
}

/// Returns how many rows came.
fn transaction(client: &mut dyn Client, kind: &Kind, values: &[[i64; 3]]) -> Result<usize, Fail> {
    if kind.repeat > 1 {
        client.run(BEGIN, &[0; 3])?;
    }
    let mut rows = 0;
    for values in values {
        for statement in 0..kind.statements.len() {
            rows += client.run(ROLLBACK + 1 + statement, values)?;
        }
    }
    if kind.repeat > 1 {
        client.run(COMMIT, &[0; 3])?;
    }
    Ok(rows)
}

/// One measurement, as a client gets it.
struct Work<'a> {
    kind: &'a Kind,
    numbers: Numbers,
    /// All clients begin together, and end when `stop` is set.
    start: Arc<Barrier>,
    stop: Arc<AtomicBool>,
}

/// What a client did in a measurement.
#[derive(Default)]
struct Count {
    transactions: u64,
    rows: usize,
    /// Transactions that met another one at every try. As pgbench, the client then goes on.
    gave_up: Option<(u64, Fail)>,
}

/// Runs transactions until `stop`.
fn work(client: &mut Result<Box<dyn Client + '_>, Fail>, work: Work) -> Result<Count, Fail> {
    let Work { kind, mut numbers, start, stop } = work;
    let prepared = client.as_mut().map_err(|fail| Fail::new(&fail.message)).and_then(|client| {
        client.forget();
        let fixed = ["COMMIT", "ROLLBACK"].map(Statement::parse);
        for statement in [&kind.begin].into_iter().chain(&fixed).chain(&kind.statements) {
            client.prepare(statement)?;
        }
        Ok(client)
    });
    // Also after an error, as the others wait for all.
    start.wait();
    let client = prepared?;
    let (mut count, mut values) = (Count::default(), Vec::new());
    while !stop.load(Relaxed) {
        values.clear();
        values.extend((0..kind.repeat).map(|_| numbers.next(kind)));
        for tries in 1.. {
            match transaction(&mut **client, kind, &values) {
                Ok(rows) => {
                    count.transactions += 1;
                    count.rows += rows;
                    break;
                }
                Err(fail) => {
                    // There may be no transaction.
                    let _ = client.run(ROLLBACK, &[0; 3]);
                    if !fail.again {
                        return Err(fail);
                    }
                    if tries == TRIES {
                        let before = count.gave_up.take().map_or(0, |(before, _)| before);
                        count.gave_up = Some((before + 1, fail));
                        break;
                    }
                }
            }
        }
    }
    Ok(count)
}

type Done = Result<Count, Fail>;

/// Returns the transactions in a second, and the rows of one. Each of `clients` gets work, and
/// the answers come to `done`.
fn measure<'a>(
    clients: &[Sender<Work<'a>>],
    done: &Receiver<Done>,
    kind: &'a Kind,
    seconds: u64,
    run: i64,
) -> Result<(f64, f64), Fail> {
    let start = Arc::new(Barrier::new(clients.len() + 1));
    let stop = Arc::new(AtomicBool::new(false));
    for (client, sender) in clients.iter().enumerate() {
        let random = 0x9e37_79b9_7f4a_7c15 ^ (run as u64) << 20 ^ client as u64 + 1;
        let numbers = Numbers { run, client: client as i64, new: 0, random };
        let (start, stop) = (start.clone(), stop.clone());
        sender.send(Work { kind, numbers, start, stop }).expect("a client");
    }
    start.wait();
    let begin = Instant::now();
    thread::sleep(Duration::from_secs(seconds));
    stop.store(true, Relaxed);
    let (mut count, mut rows, mut gave_up) = (0, 0, 0);
    let mut failed = None;
    for _ in clients {
        match done.recv().expect("a client") {
            Ok(done) => {
                (count, rows) = (count + done.transactions, rows + done.rows);
                if let Some((times, fail)) = done.gave_up {
                    gave_up += times;
                    // As statements.py has it for pgbench: at most one for each client.
                    if gave_up > clients.len() as u64 {
                        let message = format!("{gave_up} transactions failed: {}", fail.message);
                        failed = Some(Fail { again: true, message });
                    }
                }
            }
            Err(fail) => failed = Some(fail),
        }
    }
    let rate = count as f64 / begin.elapsed().as_secs_f64();
    failed.map_or(Ok((rate, rows as f64 / count.max(1) as f64)), Err)
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let [database, place, clients, seconds, rounds] = &arguments[..] else {
        eprintln!("compare <database> <where> <clients> <seconds> <rounds>");
        std::process::exit(2);
    };
    let number = |text: &String| text.parse::<u64>().expect("a number");
    let (clients, seconds, rounds) = (number(clients) as usize, number(seconds), number(rounds));
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    let mut parts = input.split("\n@");
    let setup = parts.next().unwrap_or_default();
    let kinds: Vec<_> = parts.map(Kind::parse).collect();

    let database = open(database, place).unwrap_or_else(|fail| panic!("{}", fail.message));
    let database = &*database;
    {
        let mut client = database.connect().unwrap_or_else(|fail| panic!("{}", fail.message));
        for sql in setup.split(";\n").filter(|sql| !sql.trim().is_empty()) {
            if let Err(fail) = client.execute(sql) {
                eprintln!("{}: {}", sql.trim(), fail.message);
                std::process::exit(1);
            }
        }
    }
    println!("loaded {}", database.version());
    thread::scope(|scope| {
        // Every client keeps its connection for all measurements, as the clients of a program
        // do. In SQLite and Turso a connection has the pages that it has read.
        let (done, all_done) = channel();
        let senders: Vec<_> = (0..clients)
            .map(|_| {
                let (sender, receiver) = channel::<Work>();
                let done = done.clone();
                scope.spawn(move || {
                    let mut client = database.connect();
                    for next in receiver {
                        done.send(work(&mut client, next)).expect("the main thread");
                    }
                });
                sender
            })
            .collect();
        let mut run = 0;
        // Every kind once, and then all of them again, so that a slow moment does not hit all
        // the rounds of one kind.
        for _ in 0..rounds {
            for (index, kind) in kinds.iter().enumerate() {
                for clients in [1, clients] {
                    run += 1;
                    match measure(&senders[..clients], &all_done, kind, seconds, run) {
                        Ok((rate, rows)) => println!("{index} {clients} {rate} {rows}"),
                        Err(fail) => {
                            let reason = fail.message.replace('\n', " ");
                            println!("{index} {clients} failed {reason}");
                        }
                    }
                    std::io::stdout().flush().unwrap();
                }
            }
        }
    });
}
