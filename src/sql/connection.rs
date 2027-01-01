use std::{
    future::poll_fn,
    pin::pin,
    task::Poll,
    time::{Duration, Instant},
};

use super::branch::BranchStatement;
use super::{
    Description, Prepared, QueryResult,
    copy::{self, Copy},
    execute::{self, Given, triggers::Messages},
    pg::{Level, Session},
    syntax::Statement,
};
use crate::{
    Database, Error, Raised, Result, Writer,
    btree::Saved,
    relational::{
        Function, Table, Timestamp, Type, Value, View, find_table, list_functions, list_tables,
        list_views, queue,
    },
    store::PageStore,
};

/// The shortest time that `TAKE ... WAIT` sleeps before it takes again.
const SHORTEST_PAUSE: Duration = Duration::from_millis(1);

/// Waits until one of the two has ended.
async fn first_of(one: impl Future<Output = ()>, other: impl Future<Output = ()>) {
    let (mut one, mut other) = (pin!(one), pin!(other));
    poll_fn(|context| {
        let is_over =
            one.as_mut().poll(context).is_ready() || other.as_mut().poll(context).is_ready();
        match is_over {
            true => Poll::Ready(()),
            false => Poll::Pending,
        }
    })
    .await;
}

/// Runs SQL statements one after another, with transactions over several of them.
/// Any number of connections can be open at the same time.
///
/// Without BEGIN, each statement is a transaction of its own, as with
/// [`Database::execute`]. After BEGIN, nobody else sees the changes until COMMIT, and
/// ROLLBACK or dropping the connection discards them.
///
/// If a statement fails in a transaction, all of it has failed: the only thing left
/// to do is ROLLBACK. COMMIT then also ends it, but with an error. After SAVEPOINT,
/// ROLLBACK TO undoes what came after it, and the transaction goes on.
///
/// COMMIT fails with [`Error::Conflict`] if someone else changed what the transaction
/// has read. Then everything from BEGIN on must be run again. A transaction also has
/// the time limit of [`Database::write`].
pub struct Connection<'a, S> {
    database: &'a Database<S>,
    branch: String,
    transaction: Transaction<'a, S>,
    /// The changes at each SAVEPOINT of the open transaction, the latest last.
    savepoints: Vec<(String, Saved)>,
    session: Session,
    messages: Messages,
}

enum Transaction<'a, S> {
    None,
    Open(Box<Writer<'a, S>>),
    /// The transaction is kept only if there is a savepoint to go back to.
    Failed(Option<Box<Writer<'a, S>>>),
}

impl<S: PageStore> Database<S> {
    /// Opens a connection to a branch. This does not read anything yet.
    pub fn connect(&self, branch: &str) -> Connection<'_, S> {
        Connection {
            database: self,
            branch: branch.to_owned(),
            transaction: Transaction::None,
            savepoints: Vec::new(),
            session: Session::default(),
            messages: Messages::default(),
        }
    }
}

impl<'a, S: PageStore> Connection<'a, S> {
    /// Says who is connected to which database, for `current_database()`, `session_user`
    /// and the catalog.
    pub fn set_session(&mut self, session: Session) {
        self.session = session;
    }

    /// Runs one SQL statement. See [`Database::execute`] for the parameters.
    pub async fn execute(&mut self, sql: &str, parameters: &[Value]) -> Result<QueryResult> {
        let prepared = Prepared::new(sql).inspect_err(|_| self.fail())?;
        self.run(&prepared, parameters).await
    }

    /// The same as [`Database::prepare`]. A mistake does not fail the transaction yet.
    pub fn prepare(&self, sql: &str) -> Result<Prepared> {
        Prepared::new(sql)
    }

    /// Like [`Connection::prepare`], with the shape of the statement, which is its text
    /// without what differs from one run to the next: see [`shape`](super::shape()).
    pub fn prepare_with_shape(&self, sql: &str) -> Result<(Prepared, String)> {
        Prepared::with_shape(sql)
    }

    /// Like `run`, for whoever has a timer: `sleep` returns what ends after a time. Only
    /// with it, `TAKE ... WAIT` can wait for a message. Every other statement runs as in `run`.
    ///
    /// It takes, and if there was nothing, it waits until a message was added or let go, or
    /// until the first one that waits can be taken, and takes again. It returns with the
    /// first messages that it gets, or with none when the time is over.
    pub async fn run_with_timer<F: Future<Output = ()>>(
        &mut self,
        prepared: &Prepared,
        parameters: &[Value],
        sleep: impl Fn(Duration) -> F,
    ) -> Result<QueryResult> {
        let Some((once, name, wait)) = prepared.waiting() else {
            return self.run(prepared, parameters).await;
        };
        if self.in_transaction() {
            // Fails there, and says why.
            return self.run(prepared, parameters).await;
        }
        let table = {
            let snapshot = self.database.read(&self.branch).await?;
            find_table(&snapshot, name).await?
        };
        // Before the first try, so that nothing that is added after it is missed.
        let listener = self.database.waiting.listen(&self.branch, table.id);
        let end = Instant::now() + wait;
        loop {
            let result = self.run(&once, parameters).await?;
            let left = end.saturating_duration_since(Instant::now());
            if !result.rows.is_empty() || left.is_zero() || table.queue.is_none() {
                return Ok(result);
            }
            let next = self.next_message(&table).await?;
            // Not less than a moment, so that a mistake here cannot keep a processor busy.
            let pause = next.map_or(left, |next| next.max(SHORTEST_PAUSE).min(left));
            first_of(listener.woken(), sleep(pause)).await;
        }
    }

    /// Returns how long it is until the first message of a queue can be taken that nobody
    /// holds, or `None` if there is none.
    async fn next_message(&self, table: &Table) -> Result<Option<Duration>> {
        let snapshot = self.database.read(&self.branch).await?;
        let is_held = |key: &[u8]| self.database.held.is_held(&self.branch, key);
        let next = queue::next_visible(&snapshot, table, is_held).await?;
        let now = Timestamp::from(snapshot.started());
        Ok(next.map(|next| {
            let micros = next.micros().saturating_sub(now.micros());
            Duration::from_micros(u64::try_from(micros).unwrap_or(0))
        }))
    }

    /// Like `execute`, for a statement from [`Database::prepare`].
    pub async fn run(&mut self, prepared: &Prepared, parameters: &[Value]) -> Result<QueryResult> {
        if prepared.waiting().is_some() && !self.in_transaction() {
            let reason = "TAKE ... WAIT needs a timer, which only run_with_timer has";
            return Err(Error::Unsupported(reason.to_owned()));
        }
        self.messages.take();
        if let Err(error) = self.check_level(prepared) {
            self.fail();
            return Err(error);
        }
        let transaction = self.take();
        let result = self.run_in(transaction, prepared, parameters).await;
        if !self.in_transaction() {
            self.savepoints.clear();
        }
        result
    }

    /// Fails if the level of the user is too low for a statement. What a reader may run cannot
    /// write, whatever functions it calls, and COMMIT checks that once more.
    fn check_level(&self, prepared: &Prepared) -> Result<()> {
        let level = self.session.level;
        let needed = prepared.parsed.statement.level();
        if level >= needed {
            return Ok(());
        }
        let (level, needed, command) = (level.name(), needed.name(), prepared.command());
        let reason = format!("permission denied: {command} needs {needed}, and you are {level}");
        Err(Error::NotAllowed(reason))
    }

    /// Returns what triggers said with RAISE NOTICE and the like in the last statement, also if
    /// it failed.
    pub fn take_messages(&mut self) -> Vec<Raised> {
        self.messages.take()
    }

    /// Returns the types of the parameters and of the result, without running the
    /// statement. `types` has those of the first parameters, where they are known.
    /// The tables must exist. As with `run`, an error fails the transaction.
    pub async fn describe(
        &mut self,
        prepared: &Prepared,
        types: &[Option<Type>],
    ) -> Result<Description> {
        if let Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_)
        | Statement::Release(_)
        | Statement::RollbackTo(_) = prepared.parsed.statement
        {
            return Ok(Description::default());
        }
        if let Statement::Branch(statement) = &prepared.parsed.statement {
            return Ok(statement.describe());
        }
        match self.take() {
            Transaction::None => {
                let reader = self.database.read(&self.branch).await?;
                prepared.describe(&reader, types).await
            }
            Transaction::Open(txn) => {
                let description = prepared.describe(&**txn, types).await;
                match description {
                    Ok(_) => self.transaction = Transaction::Open(txn),
                    Err(_) => self.keep_failed(Transaction::Open(txn)),
                }
                description
            }
            failed => {
                self.keep_failed(failed);
                Err(Error::TransactionFailed)
            }
        }
    }

    /// Fails the open transaction, as an error in a statement does. This is for a program
    /// that finds a mistake before it runs the statement.
    pub fn fail(&mut self) {
        let transaction = self.take();
        self.keep_failed(transaction);
    }

    /// Only a statement that succeeds puts the transaction back. If it fails, or if its
    /// future is dropped, it may have changed only some of its rows.
    fn take(&mut self) -> Transaction<'a, S> {
        let next = match self.in_transaction() {
            true => Transaction::Failed(None),
            false => Transaction::None,
        };
        std::mem::replace(&mut self.transaction, next)
    }

    /// After an error, keeps the transaction if a savepoint can undo what went wrong.
    fn keep_failed(&mut self, transaction: Transaction<'a, S>) {
        self.transaction = match transaction {
            Transaction::None => Transaction::None,
            Transaction::Open(txn) | Transaction::Failed(Some(txn))
                if !self.savepoints.is_empty() =>
            {
                Transaction::Failed(Some(txn))
            }
            _ => Transaction::Failed(None),
        };
    }

    /// Returns where the latest savepoint with this name is.
    fn savepoint(&self, name: &str) -> Result<usize> {
        let found = self.savepoints.iter().rposition(|(each, _)| each == name);
        found.ok_or_else(|| Error::InvalidQuery(format!("savepoint {name:?} does not exist")))
    }

    async fn run_in(
        &mut self,
        transaction: Transaction<'a, S>,
        prepared: &Prepared,
        parameters: &[Value],
    ) -> Result<QueryResult> {
        if let Err(error) = prepared.check(parameters) {
            self.keep_failed(transaction);
            return Err(error);
        }
        match (transaction, &prepared.parsed.statement) {
            (
                Transaction::None,
                Statement::Savepoint(_) | Statement::Release(_) | Statement::RollbackTo(_),
            ) => return Err(Error::NoTransaction),
            (Transaction::Open(txn), Statement::Savepoint(name)) => {
                self.savepoints.push((name.clone(), txn.savepoint()));
                self.transaction = Transaction::Open(txn);
            }
            (Transaction::Open(txn), Statement::Release(name)) => {
                // It goes, with those after it.
                let found = self.savepoint(name);
                self.savepoints
                    .truncate(*found.as_ref().unwrap_or(&self.savepoints.len()));
                match found {
                    Ok(_) => self.transaction = Transaction::Open(txn),
                    Err(error) => {
                        self.keep_failed(Transaction::Open(txn));
                        return Err(error);
                    }
                }
            }
            (
                Transaction::Open(mut txn) | Transaction::Failed(Some(mut txn)),
                Statement::RollbackTo(name),
            ) => match self.savepoint(name) {
                // It stays, to go back to again.
                Ok(position) => {
                    self.savepoints.truncate(position + 1);
                    txn.go_back(self.savepoints[position].1.clone());
                    self.transaction = Transaction::Open(txn);
                }
                Err(error) => {
                    self.keep_failed(Transaction::Failed(Some(txn)));
                    return Err(error);
                }
            },
            (Transaction::None, Statement::Begin) => {
                let txn = self.database.write(&self.branch).await?;
                self.transaction = Transaction::Open(Box::new(txn));
            }
            (Transaction::None, Statement::Commit | Statement::Rollback) => {
                return Err(Error::NoTransaction);
            }
            (Transaction::None, Statement::Branch(BranchStatement::Use(name))) => {
                // Fails if it does not exist.
                self.database.read(name).await?;
                self.branch.clone_from(name);
            }
            (Transaction::Open(_), Statement::Branch(statement)) => {
                let command = statement.command();
                return Err(Error::Unsupported(format!("{command} in a transaction")));
            }
            (Transaction::None, _) => {
                let database = self.database;
                let given = given(parameters, &self.session, &self.messages);
                return database.run_as(&self.branch, prepared, given).await;
            }
            (Transaction::Open(_), Statement::Begin) => return Err(Error::TransactionOpen),
            (Transaction::Open(txn), Statement::Commit) => {
                self.transaction = Transaction::None;
                if self.session.level == Level::Reader && txn.is_changed() {
                    let reason = "permission denied: a reader cannot change anything";
                    return Err(Error::NotAllowed(reason.to_owned()));
                }
                self.database.commit_sql(&self.branch, *txn).await?;
            }
            (Transaction::Open(mut txn), statement) if *statement != Statement::Rollback => {
                let given = given(parameters, &self.session, &self.messages);
                let result = execute::run(&mut txn, prepared, given).await;
                match result {
                    Ok(_) => self.transaction = Transaction::Open(txn),
                    Err(_) => self.keep_failed(Transaction::Open(txn)),
                }
                return result;
            }
            (_, Statement::Rollback) => self.transaction = Transaction::None,
            (_, Statement::Commit) => {
                self.transaction = Transaction::None;
                return Err(Error::TransactionFailed);
            }
            (failed, _) => {
                self.keep_failed(failed);
                return Err(Error::TransactionFailed);
            }
        }
        Ok(QueryResult::default())
    }

    /// Checks that COPY can begin, and returns how many columns each row of its data has. As
    /// with `run`, an error fails the transaction.
    pub async fn begin_copy(&mut self, prepared: &Prepared) -> Result<usize> {
        let copy = copy_of(prepared)?;
        self.check_level(prepared).inspect_err(|_| self.fail())?;
        match self.take() {
            Transaction::None => {
                let reader = self.database.read(&self.branch).await?;
                let table = prepared.known.table(&reader, &copy.table).await?;
                Ok(copy.positions(&table)?.len())
            }
            Transaction::Open(txn) => {
                let table = prepared.known.table(&**txn, &copy.table).await?;
                let count = copy.positions(&table)?.len();
                self.transaction = Transaction::Open(txn);
                Ok(count)
            }
            failed => {
                self.keep_failed(failed);
                Err(Error::TransactionFailed)
            }
        }
    }

    /// Adds the rows in `data`, for a COPY from [`Database::prepare`]. Either all of them are
    /// added or none. Returns how many these are.
    pub async fn copy(&mut self, prepared: &Prepared, data: &[u8]) -> Result<u64> {
        let copy = copy_of(prepared)?;
        let known = &prepared.known;
        self.check_level(prepared).inspect_err(|_| self.fail())?;
        self.messages.take();
        match self.take() {
            Transaction::Open(mut txn) => {
                let given = given(&[], &self.session, &self.messages);
                let count = copy::run(&mut txn, copy, data, known, given).await?;
                self.transaction = Transaction::Open(txn);
                Ok(count)
            }
            Transaction::None if data.len() > LARGE_COPY => {
                let mut txn = self.database.write_exclusive(&self.branch).await?;
                let given = given(&[], &self.session, &self.messages);
                let count = copy::run(&mut txn, copy, data, known, given).await?;
                self.database.commit_sql(&self.branch, txn).await?;
                Ok(count)
            }
            Transaction::None => {
                let mut attempt = 0;
                loop {
                    let mut txn = self.database.begin_attempt(&self.branch, attempt).await?;
                    let given = given(&[], &self.session, &self.messages);
                    let count = copy::run(&mut txn, copy, data, known, given).await?;
                    match self.database.commit_sql(&self.branch, txn).await {
                        Ok(()) => return Ok(count),
                        Err(error) => self.database.check_retry(error, &mut attempt)?,
                    }
                }
            }
            Transaction::Failed(_) => Err(Error::TransactionFailed),
        }
    }

    /// Returns all tables, sorted by name, with the changes of the open transaction.
    pub async fn tables(&self) -> Result<Vec<Table>> {
        match &self.transaction {
            Transaction::Open(txn) => list_tables(&***txn).await,
            Transaction::None => list_tables(&self.database.read(&self.branch).await?).await,
            Transaction::Failed(_) => Err(Error::TransactionFailed),
        }
    }

    /// Returns the functions of triggers, like `tables`.
    pub async fn functions(&self) -> Result<Vec<Function>> {
        match &self.transaction {
            Transaction::Open(txn) => list_functions(&***txn).await,
            Transaction::None => list_functions(&self.database.read(&self.branch).await?).await,
            Transaction::Failed(_) => Err(Error::TransactionFailed),
        }
    }

    /// Returns all views, like `tables`.
    pub async fn views(&self) -> Result<Vec<View>> {
        match &self.transaction {
            Transaction::Open(txn) => list_views(&***txn).await,
            Transaction::None => list_views(&self.database.read(&self.branch).await?).await,
            Transaction::Failed(_) => Err(Error::TransactionFailed),
        }
    }

    /// Returns whether a transaction has failed, but ROLLBACK TO a savepoint can undo
    /// what went wrong.
    pub fn can_go_back(&self) -> bool {
        matches!(self.transaction, Transaction::Failed(Some(_)))
    }

    /// Returns whether a transaction has failed, and was not ended yet.
    pub fn has_failed(&self) -> bool {
        matches!(self.transaction, Transaction::Failed(_))
    }

    /// Returns whether a transaction was started and not ended yet, also if it failed.
    pub fn in_transaction(&self) -> bool {
        !matches!(self.transaction, Transaction::None)
    }
}

/// More data than this can take longer than a transaction has time. Then others wait with
/// their changes.
const LARGE_COPY: usize = 1 << 20;

fn given<'a>(parameters: &'a [Value], session: &'a Session, messages: &'a Messages) -> Given<'a> {
    Given {
        parameters,
        variables: None,
        session,
        messages,
        depth: 0,
    }
}

fn copy_of(prepared: &Prepared) -> Result<&Copy> {
    match &prepared.parsed.statement {
        Statement::Copy(copy) => Ok(copy),
        _ => Err(Error::Unsupported(
            "data for another statement than COPY".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        store::{MAIN_BRANCH, MemoryStore},
        test_util::run as wait,
    };

    type Db = Database<MemoryStore>;

    fn accounts() -> Db {
        let db = Database::new(MemoryStore::new());
        let mut connection = db.connect(MAIN_BRANCH);
        run(
            &mut connection,
            "CREATE TABLE accounts (id INT PRIMARY KEY, money INT)",
        );
        run(
            &mut connection,
            "INSERT INTO accounts VALUES (1, 100), (2, 100)",
        );
        drop(connection);
        db
    }

    fn run(connection: &mut Connection<MemoryStore>, sql: &str) -> QueryResult {
        let result = wait(connection.execute(sql, &[]));
        result.unwrap_or_else(|error| panic!("{sql}: {error}"))
    }

    fn fail(connection: &mut Connection<MemoryStore>, sql: &str) -> Error {
        wait(connection.execute(sql, &[])).expect_err(sql)
    }

    #[test]
    fn copy_adds_all_rows_or_none() {
        let db = Database::new(MemoryStore::new());
        let mut connection = db.connect(MAIN_BRANCH);
        run(
            &mut connection,
            "CREATE TABLE t (id INT PRIMARY KEY, parent INT REFERENCES t, n INT DEFAULT 5)",
        );
        let copy = connection
            .prepare("COPY public.t (parent, id) FROM STDIN")
            .unwrap();
        assert_eq!(wait(connection.begin_copy(&copy)).unwrap(), 2);
        // The parent can come later.
        let count = wait(connection.copy(&copy, b"2\t1\n\\N\t2\n")).unwrap();
        assert_eq!(count, 2);
        let error = wait(connection.copy(&copy, b"1\t3\n9\t4\n")).unwrap_err();
        assert!(matches!(error, Error::MissingParent { .. }), "{error}");
        let error = wait(connection.copy(&copy, b"1\t3\n1\n")).unwrap_err();
        assert!(matches!(error, Error::InCopy { line: 2, .. }), "{error}");
        let rows = run(&mut connection, "SELECT id, n FROM t ORDER BY id").rows;
        assert_eq!(
            rows,
            [1, 2].map(|id| vec![Value::Integer(id), Value::Integer(5)])
        );

        // Larger than what is done while others can also write.
        let rows: String = (10..150_000).map(|id| format!("1\t{id}\n")).collect();
        assert!(rows.len() > LARGE_COPY);
        assert_eq!(
            wait(connection.copy(&copy, rows.as_bytes())).unwrap(),
            149_990
        );

        run(&mut connection, "BEGIN");
        wait(connection.copy(&copy, b"1\t3\n")).unwrap();
        wait(connection.copy(&copy, b"1\tx\n")).unwrap_err();
        let error = wait(connection.copy(&copy, b"1\t4\n")).unwrap_err();
        assert!(matches!(error, Error::TransactionFailed));
        let error = wait(connection.begin_copy(&copy)).unwrap_err();
        assert!(matches!(error, Error::TransactionFailed));
        run(&mut connection, "ROLLBACK");
        assert!(
            run(&mut connection, "SELECT id FROM t WHERE id = 3")
                .rows
                .is_empty()
        );

        let other = connection.prepare("SELECT 1").unwrap();
        wait(connection.copy(&other, b"")).unwrap_err();
        fail(&mut connection, "COPY t FROM STDIN");
    }

    fn money(connection: &mut Connection<MemoryStore>) -> Vec<i64> {
        let rows = run(connection, "SELECT money FROM accounts").rows;
        let money = rows.iter().map(|row| match row[0] {
            Value::Integer(money) => money,
            _ => panic!("{row:?}"),
        });
        money.collect()
    }

    const TAKE: &str = "UPDATE accounts SET money = money - 10 WHERE id = 1";
    const GIVE: &str = "UPDATE accounts SET money = money + 10 WHERE id = 2";

    #[test]
    fn changes_are_visible_to_others_after_commit() {
        let db = accounts();
        let (mut a, mut b) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
        for (begin, commit) in [("BEGIN", "COMMIT"), ("BEGIN TRANSACTION", "END")] {
            let before = money(&mut b);
            run(&mut a, begin);
            run(&mut a, TAKE);
            run(&mut a, GIVE);
            assert_eq!(money(&mut a), [before[0] - 10, before[1] + 10]);
            assert_eq!(money(&mut b), before);
            run(&mut a, commit);
            assert!(!a.in_transaction());
            assert_eq!(money(&mut b), [before[0] - 10, before[1] + 10]);
        }
    }

    #[test]
    fn rollback_and_drop_discard_the_changes() {
        let db = accounts();
        let mut connection = db.connect(MAIN_BRANCH);
        run(&mut connection, "BEGIN");
        run(&mut connection, TAKE);
        run(&mut connection, "CREATE TABLE other (id INT PRIMARY KEY)");
        run(&mut connection, "ROLLBACK");
        assert_eq!(money(&mut connection), [100, 100]);
        fail(&mut connection, "SELECT * FROM other");
        // That was outside of a transaction, so nothing has failed.
        run(&mut connection, "BEGIN");
        run(&mut connection, TAKE);
        drop(connection);
        assert_eq!(money(&mut db.connect(MAIN_BRANCH)), [100, 100]);
    }

    #[test]
    fn rollback_to_a_savepoint_undoes_what_came_after() {
        let db = accounts();
        let mut connection = db.connect(MAIN_BRANCH);
        run(&mut connection, "BEGIN");
        run(&mut connection, TAKE);
        run(&mut connection, "SAVEPOINT a");
        run(&mut connection, GIVE);
        run(&mut connection, "CREATE TABLE other (id INT PRIMARY KEY)");
        run(&mut connection, "SAVEPOINT \"b\"");
        run(&mut connection, GIVE);
        run(&mut connection, "ROLLBACK TO b");
        assert_eq!(money(&mut connection), [90, 110]);
        // The savepoint stays, and the one before it too.
        run(&mut connection, GIVE);
        run(&mut connection, "ROLLBACK TO SAVEPOINT b");
        run(&mut connection, "ROLLBACK TO a");
        assert_eq!(money(&mut connection), [90, 100]);
        fail(&mut connection, "SELECT * FROM other");
        // Back to where the transaction was, which can then go on.
        run(&mut connection, "ROLLBACK TO a");
        fail(&mut connection, "ROLLBACK TO b");
        run(&mut connection, "ROLLBACK TO a");
        run(&mut connection, GIVE);
        run(&mut connection, "RELEASE a");
        fail(&mut connection, "ROLLBACK TO a");
        fail(&mut connection, "SELECT 1");
        run(&mut connection, "ROLLBACK");
        assert_eq!(money(&mut connection), [100, 100]);
        fail(&mut connection, "SAVEPOINT a");

        run(&mut connection, "BEGIN");
        run(&mut connection, "SAVEPOINT a");
        run(&mut connection, TAKE);
        run(&mut connection, "SAVEPOINT b");
        run(&mut connection, GIVE);
        // Also those after it go.
        run(&mut connection, "RELEASE SAVEPOINT a");
        fail(&mut connection, "ROLLBACK TO b");
        run(&mut connection, "ROLLBACK");

        run(&mut connection, "BEGIN");
        run(&mut connection, "SAVEPOINT a");
        run(&mut connection, TAKE);
        run(&mut connection, "COMMIT");
        assert_eq!(money(&mut connection), [90, 100]);
        // A new transaction has none of the old savepoints.
        run(&mut connection, "BEGIN");
        fail(&mut connection, "ROLLBACK TO a");
    }

    #[test]
    fn tables_can_be_created_and_used_in_one_transaction() {
        let db = accounts();
        let mut connection = db.connect(MAIN_BRANCH);
        run(&mut connection, "BEGIN");
        run(
            &mut connection,
            "CREATE TABLE logs (id INT PRIMARY KEY, kind INT)",
        );
        run(&mut connection, "INSERT INTO logs VALUES (1, 5), (2, 6)");
        let count = |connection: &Connection<_>| wait(connection.tables()).unwrap().len();
        assert_eq!(
            (count(&connection), count(&db.connect(MAIN_BRANCH))),
            (2, 1)
        );
        run(&mut connection, "CREATE INDEX by_kind ON logs (kind)");
        run(&mut connection, "DELETE FROM logs WHERE kind = 5");
        run(&mut connection, "COMMIT");
        let rows = run(&mut connection, "SELECT id FROM logs WHERE kind >= 0").rows;
        assert_eq!(rows, [[Value::Integer(2)]]);
    }

    #[test]
    fn any_error_fails_the_whole_transaction() {
        let db = accounts();
        let mut connection = db.connect(MAIN_BRANCH);
        for sql in [
            "INSERT INTO accounts VALUES (3, 1), (1, 1)",
            "SELECT * FROM missing",
            "SELEC",
            "SELECT ?",
            "BEGIN",
            "UPDATE accounts SET money = 1 / (id - 2)",
        ] {
            run(&mut connection, "BEGIN");
            run(&mut connection, TAKE);
            fail(&mut connection, sql);
            assert!(connection.in_transaction());
            let error = fail(&mut connection, "SELECT 1");
            assert!(matches!(error, Error::TransactionFailed), "{sql}");
            run(&mut connection, "ROLLBACK");
            assert_eq!(money(&mut connection), [100, 100], "{sql}");
        }

        run(&mut connection, "BEGIN");
        run(&mut connection, TAKE);
        fail(&mut connection, "SELECT * FROM missing");
        // Must not look as if the changes were saved.
        let error = fail(&mut connection, "COMMIT");
        assert!(matches!(error, Error::TransactionFailed));
        assert!(!connection.in_transaction());
        assert_eq!(money(&mut connection), [100, 100]);
    }

    #[test]
    fn a_conflict_ends_the_transaction() {
        let db = accounts();
        let (mut a, mut b) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
        run(&mut a, "BEGIN");
        run(&mut b, "BEGIN");
        run(&mut a, TAKE);
        run(&mut b, TAKE);
        run(&mut a, "COMMIT");
        assert!(matches!(fail(&mut b, "COMMIT"), Error::Conflict { .. }));
        assert!(!b.in_transaction());
        run(&mut b, "BEGIN");
        run(&mut b, TAKE);
        run(&mut b, "COMMIT");
        assert_eq!(money(&mut a), [80, 100]);

        // Other rows are not a conflict.
        run(&mut a, "BEGIN");
        run(&mut b, "BEGIN");
        run(&mut a, TAKE);
        run(&mut b, GIVE);
        run(&mut a, "COMMIT");
        run(&mut b, "COMMIT");
        assert_eq!(money(&mut a), [70, 110]);
    }

    #[test]
    fn describes_statements_before_they_run() {
        use Type::{Blob, Boolean, Integer, Real, Text};

        let db = accounts();
        let mut connection = db.connect(MAIN_BRANCH);
        run(
            &mut connection,
            "CREATE TABLE t (id INT PRIMARY KEY, r REAL, s TEXT, ok BOOLEAN, d BLOB)",
        );
        let (none, big, int) = (None, Some(Integer), Some(Type::Int32));
        for (sql, parameters, types) in [
            (
                "SELECT * FROM t WHERE id = ?",
                vec![int],
                vec![int, Some(Real), Some(Text), Some(Boolean), Some(Blob)],
            ),
            (
                "SELECT s FROM t WHERE ? < r AND s IN (?, ?)",
                vec![Some(Real), Some(Text), Some(Text)],
                vec![Some(Text)],
            ),
            (
                "SELECT id FROM t WHERE id BETWEEN ? AND ? LIMIT ? OFFSET ?",
                vec![int, int, big, big],
                vec![int],
            ),
            (
                "SELECT 1 FROM t WHERE ? BETWEEN r AND 5",
                vec![Some(Real)],
                vec![int],
            ),
            (
                "SELECT 1 FROM t WHERE ? IN (s, 'a')",
                vec![Some(Text)],
                vec![int],
            ),
            (
                "SELECT 1 FROM t WHERE ? AND NOT ? OR ok = ?",
                vec![Some(Boolean); 3],
                vec![int],
            ),
            (
                "SELECT id + ?, -? * r, r / id FROM t",
                vec![int, Some(Real)],
                vec![big, Some(Real), Some(Real)],
            ),
            // Known only from what comes later.
            (
                "SELECT $1, $1 IS NULL FROM t WHERE $1 = $2 AND r = $2",
                vec![Some(Real); 2],
                vec![Some(Real), Some(Boolean)],
            ),
            (
                "SELECT count(*), avg(id), sum(id + ?), max(s), min(r) FROM t",
                vec![int],
                vec![big, Some(Real), big, Some(Text), Some(Real)],
            ),
            (
                "SELECT s AS x FROM t GROUP BY s HAVING count(*) > ? ORDER BY max(r), x",
                vec![big],
                vec![Some(Text)],
            ),
            (
                "SELECT b.ok FROM t LEFT JOIN t AS b ON b.d = ? AND t.id = b.id",
                vec![Some(Blob)],
                vec![Some(Boolean)],
            ),
            ("SELECT ?, NULL", vec![none], vec![none, none]),
            (
                "EXPLAIN SELECT id FROM t WHERE r > ?",
                vec![Some(Real)],
                vec![Some(Text)],
            ),
            (
                "INSERT INTO t (s, id, r) VALUES (?, ? + 1, -?), ('a', ?, ?)",
                vec![Some(Text), int, Some(Real), int, Some(Real)],
                vec![],
            ),
            (
                "UPDATE t SET r = ?, d = ?, ok = ? WHERE id = ?",
                vec![Some(Real), Some(Blob), Some(Boolean), int],
                vec![],
            ),
            ("DELETE FROM t WHERE s = ?", vec![Some(Text)], vec![]),
            ("CREATE TABLE u (id INT PRIMARY KEY)", vec![], vec![]),
            ("BEGIN", vec![], vec![]),
        ] {
            let prepared = db.prepare(sql).unwrap();
            let found = wait(connection.describe(&prepared, &[])).unwrap();
            assert_eq!(
                (&found.parameters, &found.types),
                (&parameters, &types),
                "{sql}"
            );
            // The result must have what was promised.
            let value = |each: &Option<Type>| match each {
                None => Value::Null,
                Some(Boolean) => Value::Boolean(true),
                Some(Integer | Type::Int32 | Type::Int16) => Value::Integer(7),
                Some(Real) => Value::Real(1.5),
                Some(Type::Decimal) => Value::Decimal(crate::relational::Decimal::new(15, 1)),
                Some(Text | Type::Character) => Value::Text("a".into()),
                Some(Type::Timestamp) => Value::Timestamp(Default::default()),
                Some(Type::Date) => Value::Date(Default::default()),
                Some(Type::Uuid) => Value::Uuid(Default::default()),
                Some(Type::Json | Type::Jsonb) => Value::Null,
                Some(Type::Instant) => Value::Instant(Default::default()),
                Some(Blob) => Value::Blob(vec![1]),
            };
            let values: Vec<_> = parameters.iter().map(value).collect();
            let result = wait(connection.run(&prepared, &values)).unwrap();
            assert_eq!(
                (result.columns, result.types),
                (found.columns, types),
                "{sql}"
            );
        }
    }

    #[test]
    fn describing_uses_the_types_that_are_known() {
        let db = accounts();
        let mut connection = db.connect(MAIN_BRANCH);
        let prepared = db
            .prepare("SELECT money + $1 FROM accounts WHERE id = $2")
            .unwrap();
        let real = Some(Type::Real);
        let found = wait(connection.describe(&prepared, &[real])).unwrap();
        assert_eq!(found.parameters, [real, Some(Type::Int32)]);
        assert_eq!(found.types, [real]);
        let error = wait(connection.describe(&prepared, &[None, Some(Type::Text)]));
        assert!(matches!(error, Err(Error::InvalidQuery(_))));
        let error = wait(connection.describe(&prepared, &[None; 3]));
        assert!(matches!(error, Err(Error::WrongParameterCount { .. })));
    }

    #[test]
    fn describing_is_part_of_the_transaction() {
        let db = accounts();
        let mut connection = db.connect(MAIN_BRANCH);
        run(&mut connection, "BEGIN");
        run(&mut connection, "CREATE TABLE t (id INT PRIMARY KEY)");
        let prepared = db.prepare("SELECT id FROM t").unwrap();
        wait(connection.describe(&prepared, &[])).unwrap();
        run(&mut connection, "INSERT INTO t VALUES (1)");

        let wrong = db.prepare("INSERT INTO t VALUES (1, 2)").unwrap();
        let error = wait(connection.describe(&wrong, &[]));
        assert!(matches!(error, Err(Error::WrongValueCount { .. })));
        let error = wait(connection.describe(&prepared, &[]));
        assert!(matches!(error, Err(Error::TransactionFailed)));
        run(&mut connection, "ROLLBACK");
        let error = wait(connection.describe(&prepared, &[]));
        assert!(matches!(error, Err(Error::TableNotFound(_))));

        connection.fail();
        assert!(!connection.in_transaction());
        run(&mut connection, "BEGIN");
        connection.fail();
        assert!(matches!(
            fail(&mut connection, "SELECT 1"),
            Error::TransactionFailed
        ));
    }

    #[test]
    fn begin_can_ask_for_what_is_always_so() {
        let db = accounts();
        let mut connection = db.connect(MAIN_BRANCH);
        for sql in [
            "BEGIN ISOLATION LEVEL SERIALIZABLE",
            "START TRANSACTION ISOLATION LEVEL READ COMMITTED, READ WRITE",
        ] {
            run(&mut connection, sql);
            run(&mut connection, "COMMIT");
        }
        let error = fail(&mut connection, "BEGIN READ ONLY");
        assert!(matches!(error, Error::Unsupported(_)));
    }

    #[test]
    fn begin_and_end_must_match() {
        let db = accounts();
        let mut connection = db.connect(MAIN_BRANCH);
        for sql in ["COMMIT", "ROLLBACK"] {
            assert!(matches!(fail(&mut connection, sql), Error::NoTransaction));
        }
        run(&mut connection, "BEGIN");
        assert!(matches!(
            fail(&mut connection, "BEGIN"),
            Error::TransactionOpen
        ));
        let error = wait(db.execute(MAIN_BRANCH, "BEGIN", &[])).unwrap_err();
        assert!(matches!(error, Error::Unsupported(_)));
    }

    #[test]
    fn each_level_may_do_what_it_says() {
        let accounts = accounts();
        let connect = |level| {
            let mut connection = accounts.connect(MAIN_BRANCH);
            connection.set_session(Session {
                level,
                ..Session::default()
            });
            connection
        };
        let denied = |level, sql: &str| {
            let mut connection = connect(level);
            let result = wait(connection.execute(sql, &[]));
            matches!(result, Err(Error::NotAllowed(_)))
        };
        // The least level that may run each.
        for (sql, least) in [
            ("SELECT * FROM accounts", Level::Reader),
            ("EXPLAIN SELECT * FROM accounts", Level::Reader),
            ("EXPLAIN DELETE FROM accounts", Level::Reader),
            ("BEGIN", Level::Reader),
            ("SHOW BRANCHES", Level::Reader),
            ("USE BRANCH main", Level::Reader),
            ("INSERT INTO accounts VALUES (90, 1)", Level::Editor),
            ("UPDATE accounts SET id = id", Level::Editor),
            ("DELETE FROM accounts WHERE id = 90", Level::Editor),
            ("CREATE TABLE other (id INT PRIMARY KEY)", Level::Editor),
            ("CREATE INDEX i ON other (id)", Level::Editor),
            ("CREATE VIEW v AS SELECT 1 AS one", Level::Editor),
            ("ALTER TABLE other ADD COLUMN x INT", Level::Editor),
            ("DROP VIEW v", Level::Editor),
            ("DROP TABLE other", Level::Editor),
            ("CREATE SEQUENCE s", Level::Editor),
            ("CREATE BRANCH dev", Level::Editor),
            ("DROP BRANCH dev", Level::Editor),
            ("RESTORE main TO '2026-12-20'", Level::Admin),
        ] {
            for level in [Level::Reader, Level::Editor, Level::Admin] {
                assert_eq!(denied(level, sql), level < least, "{sql} as {level:?}");
            }
        }
    }

    #[test]
    fn what_a_reader_may_not_do_fails_the_transaction() {
        let accounts = accounts();
        let mut reader = accounts.connect(MAIN_BRANCH);
        reader.set_session(Session {
            level: Level::Reader,
            ..Session::default()
        });
        run(&mut reader, "BEGIN");
        assert!(matches!(
            fail(&mut reader, "DELETE FROM accounts"),
            Error::NotAllowed(_)
        ));
        assert!(matches!(
            fail(&mut reader, "SELECT 1"),
            Error::TransactionFailed
        ));
        run(&mut reader, "ROLLBACK");
        let copy = reader.prepare("COPY accounts FROM STDIN").unwrap();
        let begun = wait(reader.begin_copy(&copy));
        assert!(matches!(begun, Err(Error::NotAllowed(_))));
        let copied = wait(reader.copy(&copy, b"91\t1\n"));
        assert!(matches!(copied, Err(Error::NotAllowed(_))));
    }

    #[test]
    fn futures_are_send() {
        fn check(_: impl Send) {}
        let db = accounts();
        check(db.execute(MAIN_BRANCH, "SELECT 1", &[]));
        let mut connection = db.connect(MAIN_BRANCH);
        check(connection.execute("SELECT 1", &[]));
        let prepared = db.prepare("SELECT 1").unwrap();
        check(db.run(MAIN_BRANCH, &prepared, &[]));
        check(connection.run(&prepared, &[]));
        check(connection.describe(&prepared, &[]));
        check(connection.tables());
    }
}
