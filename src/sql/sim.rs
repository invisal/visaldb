//! Runs a whole database on objects that fail like a network does, with several clients at once,
//! and opens it again from time to time, as after a crash.
//!
//! See `store::s3::sim` for the objects. Here too, everything is decided by one seed. All clients
//! run in one thread, and the seed decides who continues next. To look for new failures:
//!
//! ```text
//! VISALDB_SIM_MINUTES=60 cargo test --release simulate_sql_for_long -- --ignored --nocapture
//! ```
//!
//! Each client remembers what it was told about its own changes. From time to time, and after
//! each crash, the content of the database is compared with that.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use super::Connection;
use crate::{
    Database, Error, Result,
    btree::collect_garbage,
    relational::{Decimal, Value, check_integrity},
    store::{
        Cache, Commit, Gc, MAIN_BRANCH, PAGE_SIZE, Page, PageId, PageStore, PinnedRoot, Restore,
        Root, S3Store,
        s3::sim::{self, SimObjects},
    },
    test_util::{Random, for_long, run, with_seed},
};

const CLIENTS: u32 = 6;
const ACCOUNTS: i64 = 6;
/// The balance of each account at the beginning, in cents.
const START: i64 = 10_000;

const SCHEMA: [&str; 7] = [
    "CREATE TABLE accounts (
         id INTEGER PRIMARY KEY, name VARCHAR(20) NOT NULL UNIQUE, balance DECIMAL(12, 2) NOT NULL,
         CHECK (balance IS NOT NULL AND id IN (1, 2, 3, 4, 5, 6))
     )",
    "CREATE TABLE transfers (client INT, seq INT, PRIMARY KEY (client, seq))",
    "CREATE TABLE entries (
         id INTEGER PRIMARY KEY AUTOINCREMENT, client INT NOT NULL, seq INT NOT NULL,
         account INT NOT NULL REFERENCES accounts (id), amount DECIMAL(12, 2) NOT NULL,
         FOREIGN KEY (client, seq) REFERENCES transfers (client, seq) ON DELETE CASCADE
     )",
    "CREATE INDEX by_amount ON entries (account, amount DESC)",
    "CREATE TABLE notes (
         client INT NOT NULL, seq INT NOT NULL, version INT NOT NULL, body TEXT NOT NULL
     )",
    "CREATE INDEX by_version ON notes ((version + 1) DESC, client) WHERE version % 3 <> 1",
    "INSERT INTO accounts VALUES (1, 'a', 100), (2, 'b', 100), (3, 'c', 100), (4, 'd', 100),
         (5, 'e', 100), (6, 'f', 100)",
];

/// Changes that are not checked for themselves, but must not disturb anything else.
const OTHERS: [&str; 22] = [
    "CREATE INDEX extra1 ON notes ((version % 5), seq DESC)",
    "DROP INDEX extra1",
    "CREATE UNIQUE INDEX extra2 ON notes (seq, client)",
    "DROP INDEX extra2",
    "CREATE INDEX extra3 ON entries ((amount * 2) DESC, account)",
    "DROP INDEX extra3",
    "CREATE UNIQUE INDEX extra4 ON entries (client, seq, account) WHERE amount > 0",
    "DROP INDEX extra4",
    "CREATE TABLE extra (id INTEGER PRIMARY KEY AUTOINCREMENT, a TEXT UNIQUE)",
    "INSERT INTO extra (a) SELECT name FROM accounts",
    "DELETE FROM extra",
    "DROP TABLE extra",
    // Transfers change these rows all the time.
    "ALTER TABLE accounts ADD COLUMN IF NOT EXISTS city TEXT DEFAULT 'pp'",
    "ALTER TABLE accounts ADD IF NOT EXISTS level INT NOT NULL DEFAULT 1, ADD IF NOT EXISTS x INT",
    "ALTER TABLE extra ADD b DECIMAL(5, 2) NOT NULL DEFAULT 1.5",
    // Like a dump of PostgreSQL, which adds the keys after the rows.
    "CREATE TABLE late (seq INT, client INT, day DATE DEFAULT CURRENT_DATE, at TIMESTAMPTZ DEFAULT now())",
    "INSERT INTO late (client, seq) SELECT client, seq FROM transfers",
    "ALTER TABLE late ADD PRIMARY KEY (client, seq)",
    "ALTER TABLE late ADD CONSTRAINT late1 UNIQUE (seq, client)",
    "ALTER TABLE late ADD CONSTRAINT late2 FOREIGN KEY (client, seq) REFERENCES transfers ON DELETE CASCADE",
    "ALTER TABLE late ADD CONSTRAINT late3 CHECK (seq >= 0 AND client >= 0)",
    "DROP TABLE late",
];

type Store = Cache<Pausing>;
type Db = Database<Store>;

/// One in this many requests fails.
const FAULTS_ONE_IN: usize = 150;

/// The objects, and what decides when the store lets others continue.
#[derive(Clone)]
struct Sim {
    objects: SimObjects,
    pausing: Arc<std::sync::Mutex<Pauses>>,
}

struct Pauses {
    random: Random,
    paused: bool,
}

impl Sim {
    fn new(seed: u64) -> Self {
        Self {
            objects: SimObjects::with_faults(seed, FAULTS_ONE_IN),
            pausing: Arc::new(std::sync::Mutex::new(Pauses {
                random: Random::from_seed(seed.rotate_left(17)),
                paused: false,
            })),
        }
    }

    /// Without faults, and without pauses, so that `run` can be used.
    fn without_faults<T>(&self, action: impl FnOnce() -> T) -> T {
        let was = std::mem::replace(&mut self.pausing.lock().unwrap().paused, true);
        let result = self.objects.without_faults(action);
        self.pausing.lock().unwrap().paused = was;
        result
    }

    /// Returns whether a store that uses this should let others continue first.
    fn should_pause(&self) -> bool {
        let pauses = &mut *self.pausing.lock().unwrap();
        !pauses.paused && pauses.random.below(3) == 0
    }

    fn request_count(&self) -> usize {
        let requests = self.objects.objects.requests();
        (requests.puts + requests.gets + requests.lists + requests.deletes) as usize
    }
}

/// Lets others continue at random moments, as a store far away would.
struct Pausing {
    store: S3Store<SimObjects>,
    sim: Sim,
}

impl Pausing {
    async fn pause(&self) {
        if self.sim.should_pause() {
            let_others_continue().await;
        }
    }
}

async fn let_others_continue() {
    let mut is_first = true;
    std::future::poll_fn(|context| {
        if std::mem::take(&mut is_first) {
            context.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(())
    })
    .await;
}

impl PageStore for Pausing {
    async fn branches(&self) -> Result<Vec<String>> {
        self.store.branches().await
    }

    async fn restore(&self, restore: Restore<'_>) -> Result<u64> {
        self.store.restore(restore).await
    }

    async fn root(&self, branch: &str) -> Result<PinnedRoot> {
        self.pause().await;
        self.store.root(branch).await
    }

    async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
        self.store.create_branch(name, from).await
    }

    async fn delete_branch(&self, name: &str) -> Result<()> {
        self.store.delete_branch(name).await
    }

    async fn allocate(&self, runs: &[u64]) -> Result<Vec<PageId>> {
        self.pause().await;
        self.store.allocate(runs).await
    }

    async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        self.pause().await;
        self.store.read(ids).await
    }

    async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
        // This takes longest, so that others get ready meanwhile and form a group.
        for _ in 0..20 {
            self.pause().await;
        }
        let result = self.store.commit(branch, commit).await;
        self.pause().await;
        result
    }

    async fn used_pages(&self) -> Result<u64> {
        self.store.used_pages().await
    }

    async fn begin_gc(&self) -> Result<Gc> {
        self.store.begin_gc().await
    }

    async fn finish_gc(&self, gc: Gc, live: &HashSet<PageId>) -> Result<u64> {
        self.pause().await;
        self.store.finish_gc(gc, live).await
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Transfer,
    Note,
}

/// The kind, the client and its own number. Only that client changes it.
type Key = (Kind, u32, u32);

/// Which version there is, or `None` if there is none.
type State = Option<u32>;

#[derive(Clone, Copy, Debug)]
enum Known {
    Is(State),
    /// The client has no answer yet, or never got one.
    Unanswered {
        before: State,
        after: State,
    },
    /// Storage failed. Nobody can see the change, but it may appear after opening the
    /// database again.
    Failed {
        before: State,
        after: State,
    },
}

#[derive(Default)]
struct Model {
    items: BTreeMap<Key, Known>,
    next: u32,
    /// All that `entries` ever gave out.
    numbers: HashSet<i64>,
    counts: Counts,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Counts {
    commits: usize,
    conflicts: usize,
    failures: usize,
    versions: u64,
    operations: usize,
}

impl Model {
    fn new_key(&mut self, kind: Kind, client: u32) -> Key {
        self.next += 1;
        (kind, client, self.next)
    }

    /// Returns something of this client that certainly exists.
    fn pick(&self, kind: Kind, client: u32, random: &mut Random) -> Option<(Key, State)> {
        let items = self
            .items
            .range((kind, client, 0)..=(kind, client, u32::MAX));
        let mut items: Vec<_> = items
            .filter_map(|(key, known)| match known {
                Known::Is(state @ Some(_)) => Some((*key, *state)),
                _ => None,
            })
            .collect();
        match items.len() {
            0 => None,
            count => Some(items.swap_remove(random.below(count))),
        }
    }

    /// Compares with what is stored. After opening the database again, everything is certain.
    fn check(&mut self, stored: &BTreeMap<Key, u32>, is_new: bool) {
        for key in stored.keys() {
            assert!(self.items.contains_key(key), "{key:?} was never added");
        }
        for (key, known) in &mut self.items {
            let found = stored.get(key).copied();
            let is_valid = match *known {
                Known::Is(state) => found == state,
                Known::Failed { before, .. } if !is_new => found == before,
                Known::Failed { before, after } | Known::Unanswered { before, after } => {
                    found == before || found == after
                }
            };
            assert!(is_valid, "{key:?}: found {found:?}, expected {known:?}");
            if is_new {
                *known = Known::Is(found);
            }
        }
    }
}

/// Why a change failed, and whether it was the commit that failed.
struct Failure(Error, bool);

type Attempt<T> = std::result::Result<T, Failure>;

/// An error of a statement inside a transaction, which is certainly not saved then.
fn inside(error: Error) -> Failure {
    Failure(error, false)
}

/// An error of a commit, or of a statement that is its own transaction.
fn at_commit(error: Error) -> Failure {
    Failure(error, true)
}

fn is_simulated(error: &Error) -> bool {
    sim::is_simulated(error)
}

struct Client<'a> {
    db: &'a Db,
    id: u32,
    model: &'a RefCell<Model>,
    random: Random,
}

impl Client<'_> {
    async fn work(mut self) {
        loop {
            let_others_continue().await;
            match self.random.below(12) {
                0..4 => self.transfer().await,
                4 => self.undo_transfer().await,
                5 | 6 => self.add_note().await,
                7 | 8 => self.change_note().await,
                9 if self.id < 3 => self.change_others().await,
                10 => self.collect_garbage().await,
                _ => self.read().await,
            }
        }
    }

    /// Tries a change until it has no conflict, and remembers what came out.
    async fn change(
        &self,
        key: Key,
        before: State,
        after: State,
        mut attempt: impl AsyncFnMut() -> Attempt<()>,
    ) -> bool {
        let remember = |known| self.model.borrow_mut().items.insert(key, known);
        remember(Known::Unanswered { before, after });
        for _ in 0..4 {
            let error = match attempt().await {
                Ok(()) => {
                    remember(Known::Is(after));
                    self.model.borrow_mut().counts.commits += 1;
                    return true;
                }
                Err(error) => error,
            };
            match error {
                Failure(Error::Conflict { .. }, _) => {
                    self.model.borrow_mut().counts.conflicts += 1;
                    let_others_continue().await;
                }
                Failure(error, is_commit) if is_simulated(&error) => {
                    self.model.borrow_mut().counts.failures += 1;
                    remember(match is_commit {
                        true => Known::Failed { before, after },
                        false => Known::Is(before),
                    });
                    return false;
                }
                // It is still not certain while the database is open.
                Failure(Error::CommitUnknown, true) => return false,
                Failure(error, _) => panic!("{key:?}: {error}"),
            }
        }
        remember(Known::Is(before));
        false
    }

    async fn transfer(&mut self) {
        let key = self.model.borrow_mut().new_key(Kind::Transfer, self.id);
        let from = 1 + self.random.below(ACCOUNTS as usize) as i64;
        let to = 1 + self.random.below(ACCOUNTS as usize) as i64;
        let amount = 1 + self.random.below(5_000) as i64;
        let own = [integer(key.1), integer(key.2)];
        let numbers = RefCell::new(Vec::new());
        let is_saved = self
            .change(key, None, Some(1), async || {
                let mut connection = self.db.connect(MAIN_BRANCH);
                execute(&mut connection, "BEGIN", &[]).await?;
                let insert = "INSERT INTO transfers VALUES (?, ?)";
                execute(&mut connection, insert, &own).await?;
                for (account, amount) in [(from, -amount), (to, amount)] {
                    add(&mut connection, account, amount).await?;
                }
                let insert = "INSERT INTO entries (client, seq, account, amount)
                              VALUES (?1, ?2, ?3, ?4), (?1, ?2, ?5, ?6) RETURNING id";
                let [client, seq] = own.clone();
                let values = [
                    client,
                    seq,
                    Value::Integer(from),
                    cents(-amount),
                    Value::Integer(to),
                    cents(amount),
                ];
                let rows = execute(&mut connection, insert, &values).await?;
                *numbers.borrow_mut() = rows.iter().map(|row| to_integer(&row[0])).collect();
                commit(&mut connection).await
            })
            .await;
        if is_saved {
            for number in numbers.into_inner() {
                let is_new = self.model.borrow_mut().numbers.insert(number);
                assert!(is_new, "number {number} was given out twice");
            }
        }
    }

    async fn undo_transfer(&mut self) {
        let picked = self
            .model
            .borrow()
            .pick(Kind::Transfer, self.id, &mut self.random);
        let Some((key, before)) = picked else {
            return;
        };
        let own = [integer(key.1), integer(key.2)];
        self.change(key, before, None, async || {
            let mut connection = self.db.connect(MAIN_BRANCH);
            execute(&mut connection, "BEGIN", &[]).await?;
            let select = "SELECT account, amount FROM entries WHERE client = ? AND seq = ?";
            let rows = execute(&mut connection, select, &own).await?;
            assert_eq!(rows.len(), 2, "entries of {key:?}");
            for row in rows {
                add(&mut connection, to_integer(&row[0]), -to_cents(&row[1])).await?;
            }
            // This deletes the entries too.
            let delete = "DELETE FROM transfers WHERE client = ? AND seq = ?";
            execute(&mut connection, delete, &own).await?;
            commit(&mut connection).await
        })
        .await;
    }

    async fn add_note(&mut self) {
        let key = self.model.borrow_mut().new_key(Kind::Note, self.id);
        let version = self.random.below(1_000) as u32;
        let values = [
            integer(key.1),
            integer(key.2),
            integer(version),
            body(key, version),
        ];
        let insert = "INSERT INTO notes VALUES (?, ?, ?, ?)";
        self.change(key, None, Some(version), async || {
            let result = self.db.execute(MAIN_BRANCH, insert, &values).await;
            result.map(|_| ()).map_err(at_commit)
        })
        .await;
    }

    async fn change_note(&mut self) {
        let picked = self
            .model
            .borrow()
            .pick(Kind::Note, self.id, &mut self.random);
        let Some((key, before)) = picked else {
            return;
        };
        let own = [integer(key.1), integer(key.2)];
        let version = self.random.below(1_000) as u32;
        let (sql, values, after) = match self.random.below(3) {
            0 => (
                "DELETE FROM notes WHERE client = ? AND seq = ?",
                own.to_vec(),
                None,
            ),
            _ => {
                let update = "UPDATE notes SET version = ?3, body = ?4
                              WHERE client = ?1 AND seq = ?2";
                let values = [&own[..], &[integer(version), body(key, version)]].concat();
                (update, values, Some(version))
            }
        };
        self.change(key, before, after, async || {
            let result = self.db.execute(MAIN_BRANCH, sql, &values).await;
            let result = result.map_err(at_commit)?;
            assert_eq!(result.changes, 1, "{key:?}: {sql}");
            Ok(())
        })
        .await;
    }

    async fn change_others(&mut self) {
        let sql = OTHERS[self.random.below(OTHERS.len())];
        match self.db.execute(MAIN_BRANCH, sql, &[]).await {
            Ok(_)
            | Err(
                Error::IndexExists(_)
                | Error::IndexNotFound(_)
                | Error::TableExists(_)
                | Error::TableNotFound(_)
                | Error::ColumnExists(_)
                | Error::Conflict { .. }
                | Error::CommitUnknown,
            ) => {}
            Err(Error::DuplicateValue(_)) if sql.starts_with("INSERT") => {}
            // It can have the rows twice, the key already, or rows whose parents are gone.
            Err(
                Error::DuplicateValue(_)
                | Error::DuplicateKey(_)
                | Error::MissingParent { .. }
                | Error::InvalidTable(_),
            ) if sql.contains(" late ") => {}
            Err(error) if is_simulated(&error) => {}
            Err(error) => panic!("{sql}: {error}"),
        }
    }

    /// The database does this by itself too, but only when there is more to collect.
    async fn collect_garbage(&mut self) {
        match collect_garbage(self.db.store()).await {
            Ok(_) | Err(Error::GcRunning) => {}
            Err(error) if is_simulated(&error) => {}
            Err(error) => panic!("{error}"),
        }
    }

    /// Others are in the middle of their changes, but nobody may see that.
    async fn read(&mut self) {
        match check_balances(self.db).await {
            Err(error) if !is_simulated(&error) => panic!("{error}"),
            _ => {}
        }
    }
}

async fn execute(
    connection: &mut Connection<'_, Store>,
    sql: &str,
    values: &[Value],
) -> Attempt<Vec<Vec<Value>>> {
    let result = connection.execute(sql, values).await;
    Ok(result.map_err(inside)?.rows)
}

async fn commit(connection: &mut Connection<'_, Store>) -> Attempt<()> {
    let result = connection.execute("COMMIT", &[]).await;
    result.map(|_| ()).map_err(at_commit)
}

async fn add(connection: &mut Connection<'_, Store>, account: i64, amount: i64) -> Attempt<()> {
    let update = "UPDATE accounts SET balance = balance + ? WHERE id = ?";
    execute(
        connection,
        update,
        &[cents(amount), Value::Integer(account)],
    )
    .await?;
    Ok(())
}

async fn check_balances(db: &Db) -> Result<()> {
    let select = "SELECT a.id, a.balance, SUM(e.amount)
                  FROM accounts a LEFT JOIN entries e ON e.account = a.id GROUP BY a.id, a.balance";
    let result = db.execute(MAIN_BRANCH, select, &[]).await?;
    assert_eq!(result.rows.len(), ACCOUNTS as usize);
    let mut total = 0;
    for row in &result.rows {
        let moved = match &row[2] {
            Value::Null => 0,
            sum => to_cents(sum),
        };
        assert_eq!(to_cents(&row[1]), START + moved, "account {:?}", row[0]);
        total += to_cents(&row[1]);
    }
    assert_eq!(total, START * ACCOUNTS);
    Ok(())
}

fn integer(value: u32) -> Value {
    Value::Integer(value.into())
}

fn cents(value: i64) -> Value {
    Value::Decimal(Decimal::new(value, 2))
}

fn to_integer(value: &Value) -> i64 {
    match value {
        Value::Integer(value) => *value,
        other => panic!("{other:?} is not a number"),
    }
}

fn to_cents(value: &Value) -> i64 {
    match value {
        Value::Decimal(value) => {
            value.with_scale(2).expect("two digits are enough").digits() as i64
        }
        other => panic!("{other:?} is not a decimal"),
    }
}

/// Some need no extra page, some one, and some several.
fn body(key: Key, version: u32) -> Value {
    let size = [0, 200, 1_500, 9_000][version as usize % 4];
    Value::Text(format!(
        "{version}/{}/{}/{}",
        key.1,
        key.2,
        "x".repeat(size)
    ))
}

/// Returns everything that the clients have added.
async fn read_items(db: &Db) -> Result<BTreeMap<Key, u32>> {
    let mut items = BTreeMap::new();
    let key = |kind, row: &[Value]| {
        let number = |value| u32::try_from(to_integer(value)).unwrap();
        (kind, number(&row[0]), number(&row[1]))
    };
    let select = "SELECT client, seq, (
                      SELECT COUNT(*) FROM entries e WHERE e.client = t.client AND e.seq = t.seq
                  ) FROM transfers t";
    for row in db.execute(MAIN_BRANCH, select, &[]).await?.rows {
        let key = key(Kind::Transfer, &row);
        assert_eq!(row[2], Value::Integer(2), "entries of {key:?}");
        items.insert(key, 1);
    }
    let select = "SELECT client, seq, body, version FROM notes";
    for row in db.execute(MAIN_BRANCH, select, &[]).await?.rows {
        let key = key(Kind::Note, &row);
        let Value::Text(text) = &row[2] else {
            panic!("{key:?} has no text");
        };
        let version = text.split('/').next().unwrap().parse().unwrap();
        assert_eq!(row[3], integer(version), "{key:?}");
        assert!(row[2] == body(key, version), "{key:?} has the wrong text");
        assert!(items.insert(key, version).is_none(), "{key:?} exists twice");
    }
    Ok(items)
}

fn check(db: &Db, sim: &Sim, model: &RefCell<Model>, is_new: bool) {
    sim.without_faults(|| {
        let snapshot = run(db.read(MAIN_BRANCH)).unwrap();
        assert_eq!(run(check_integrity(&snapshot)).unwrap(), [""; 0]);
        drop(snapshot);
        run(check_balances(db)).unwrap();
        let items = run(read_items(db)).unwrap();
        model.borrow_mut().check(&items, is_new);
    });
}

/// Knows whether someone was woken up.
struct Flag(AtomicBool);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

type Task<'a> = (Arc<Flag>, Pin<Box<dyn Future<Output = ()> + 'a>>);

fn start<'a>(db: &'a Db, id: u32, model: &'a RefCell<Model>, random: &mut Random) -> Task<'a> {
    let client = Client {
        db,
        id,
        model,
        random: Random::from_seed(random.next()),
    };
    let flag = Arc::new(Flag(AtomicBool::new(true)));
    (flag, Box::pin(client.work()))
}

/// Lets a random client continue, of those that can, and returns which one it was.
fn continue_one(clients: &mut [Task<'_>], random: &mut Random) -> usize {
    let is_ready = |index: &usize| clients[*index].0.0.load(Ordering::Relaxed);
    let ready: Vec<_> = (0..clients.len()).filter(is_ready).collect();
    assert!(!ready.is_empty(), "everyone waits forever");
    let index = ready[random.below(ready.len())];
    let (flag, work) = &mut clients[index];
    flag.0.store(false, Ordering::Relaxed);
    let waker = Waker::from(flag.clone());
    let result = work.as_mut().poll(&mut Context::from_waker(&waker));
    assert!(result.is_pending(), "clients never finish");
    index
}

/// Opens the database, and lets the clients work until it ends.
fn session(sim: &Sim, model: &RefCell<Model>, random: &mut Random, steps: usize) -> Result<()> {
    let store = run(S3Store::open(sim.objects.clone()))?;
    let pausing = Pausing {
        store,
        sim: sim.clone(),
    };
    let db = Database::new(Cache::new(pausing, 64 * PAGE_SIZE));
    if model.borrow().next == 0 {
        sim.without_faults(|| {
            let has_tables = run(db.execute(MAIN_BRANCH, "SELECT 1 FROM accounts", &[])).is_ok();
            for sql in SCHEMA.iter().filter(|_| !has_tables) {
                run(db.execute(MAIN_BRANCH, sql, &[])).unwrap();
            }
        });
    }
    check(&db, sim, model, true);
    let version = || run(db.store().root(MAIN_BRANCH)).unwrap().version.0;
    let first_version = sim.without_faults(version);

    let mut clients: Vec<_> = (0..CLIENTS)
        .map(|id| start(&db, id, model, random))
        .collect();
    for _ in 0..steps {
        continue_one(&mut clients, random);
        if random.below(150) == 0 {
            // The connection breaks.
            let index = random.below(clients.len());
            clients[index] = start(&db, index as u32, model, random);
        }
        if random.below(60) == 0 {
            check(&db, sim, model, false);
        }
    }
    if steps > 0 {
        // Everyone must get their turn at some time.
        let mut waiting: HashSet<_> = (0..clients.len()).collect();
        for _ in 0..20_000 {
            waiting.remove(&continue_one(&mut clients, random));
            if waiting.is_empty() {
                break;
            }
        }
        assert!(waiting.is_empty(), "{waiting:?} wait forever");
    }
    check(&db, sim, model, false);
    model.borrow_mut().counts.versions += sim.without_faults(version) - first_version;
    Ok(())
}

fn simulate(seed: u64) -> Counts {
    let mut random = Random::from_seed(seed);
    let sim = Sim::new(!seed);
    let model = RefCell::new(Model::default());
    for _ in 0..5 {
        let steps = random.below(2_500);
        // When it ends, everything that is not in the objects is gone, as after a crash.
        match session(&sim, &model, &mut random, steps) {
            Err(error) if !is_simulated(&error) => panic!("cannot open: {error}"),
            _ => {}
        }
    }
    sim.without_faults(|| session(&sim, &model, &mut random, 0))
        .unwrap();
    Counts {
        operations: sim.request_count(),
        ..model.into_inner().counts
    }
}

#[test]
fn a_seed_always_gives_the_same_run() {
    for seed in 0..5 {
        assert_eq!(simulate(seed), simulate(seed));
    }
}

#[test]
fn simulate_sql() {
    let mut all = Counts::default();
    for seed in 0..80 {
        let counts = with_seed(seed, || simulate(seed));
        all.commits += counts.commits;
        all.conflicts += counts.conflicts;
        all.failures += counts.failures;
        all.versions += counts.versions;
    }
    // Enough must happen, and many must be saved together.
    assert!(all.commits > 5_000 && all.conflicts > 500, "{all:?}");
    assert!(all.failures > 200, "{all:?}");
    assert!(all.versions * 4 < all.commits as u64 * 3, "{all:?}");
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn simulate_sql_for_long() {
    for_long(|seed| {
        simulate(seed);
    });
}
