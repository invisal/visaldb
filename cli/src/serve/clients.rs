//! The clients that are connected now: who they are, what they do, and how one is ended. The
//! admin pages show them, and `pg_stat_activity`.
//!
//! Each statement writes here when it begins and when it ends, so this must cost next to
//! nothing: the lock is only waited for while someone looks, and the text of a statement goes
//! where the one before was.

use std::{
    collections::BTreeMap,
    future::{pending, poll_fn},
    net::SocketAddr,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    task::Poll,
    time::{Duration, SystemTime},
};

use super::{admin::without_password, server::Access};
use pgwire::messages::startup::SecretKey;
use tokio::sync::watch;
use visaldb::{
    Result,
    interrupt::{Cause, Interrupt},
    sql::pg::{Activity, ActivityState},
};

/// How much of a statement is kept, as in PostgreSQL.
const MOST_TEXT: usize = 1024;

/// How long the answer to the last statement has to go out before a client is ended.
const LAST_ANSWER: Duration = Duration::from_millis(100);

/// What `pg_backend_pid()` is in the admin pages, whose requests are not clients.
const ADMIN_PID: i32 = 1;

#[derive(Debug)]
pub struct Clients {
    all: Mutex<BTreeMap<i32, Arc<Client>>>,
    last: AtomicI32,
}

impl Default for Clients {
    fn default() -> Self {
        Self {
            all: Mutex::default(),
            last: AtomicI32::new(ADMIN_PID),
        }
    }
}

/// One connection.
#[derive(Debug)]
pub struct Client {
    /// Not of a process, as each client has a thread. It is what PostgreSQL calls it.
    pub pid: i32,
    address: SocketAddr,
    started: SystemTime,
    /// What it must show to stop its statement from another connection, as Ctrl-C of psql does.
    key: OnceLock<SecretKey>,
    /// Someone asked for its end.
    ending: watch::Sender<bool>,
    /// A statement runs. It is stopped with `interrupt`, and the client must not be ended
    /// before that.
    is_running: AtomicBool,
    interrupt: Arc<Interrupt>,
    now: Mutex<Now>,
    /// Once it has logged in.
    access: OnceLock<Access>,
    /// The connection once more, only to see whether the client is still there.
    socket: OnceLock<tokio::net::TcpStream>,
}

#[derive(Debug)]
struct Now {
    database: String,
    user: String,
    application: String,
    state: ActivityState,
    /// Since when it is in this state.
    changed: SystemTime,
    transaction: Option<SystemTime>,
    /// The statement that runs, or the last one.
    statement: String,
    /// When that began.
    began: Option<SystemTime>,
}

/// That a client is in the list, until it is dropped.
pub struct Listed {
    clients: &'static Clients,
    pid: i32,
}

impl Drop for Listed {
    fn drop(&mut self) {
        lock(&self.clients.all).remove(&self.pid);
    }
}

impl Clients {
    /// A client that has not logged in yet, so it is not in the list.
    pub fn connect(&self, address: SocketAddr) -> Arc<Client> {
        let now = SystemTime::now();
        let next = |last: i32| Some(last.checked_add(1).unwrap_or(ADMIN_PID + 1));
        let order = Ordering::Relaxed;
        let last = self.last.try_update(order, order, next);
        let pid = last.ok().and_then(next).expect("there is always a next");
        Arc::new(Client {
            pid,
            address,
            started: now,
            key: OnceLock::new(),
            ending: watch::Sender::new(false),
            is_running: AtomicBool::new(false),
            interrupt: Arc::default(),
            socket: OnceLock::new(),
            now: Mutex::new(Now {
                database: String::new(),
                user: String::new(),
                application: String::new(),
                state: ActivityState::Idle,
                changed: now,
                transaction: None,
                statement: String::new(),
                began: None,
            }),
            access: OnceLock::new(),
        })
    }

    /// Adds a client that has logged in.
    pub fn add(&'static self, client: &Arc<Client>, access: Access) -> Listed {
        {
            let mut now = lock(&client.now);
            now.database.clone_from(&access.database);
            now.user.clone_from(&access.user);
            now.changed = SystemTime::now();
        }
        let _ = client.access.set(access);
        lock(&self.all).insert(client.pid, client.clone());
        Listed {
            clients: self,
            pid: client.pid,
        }
    }

    /// All of them, by their number, and whether each was asked to end.
    pub fn list(&self) -> Vec<(Activity, bool)> {
        // Not locked while looking at each.
        let all: Vec<_> = lock(&self.all).values().cloned().collect();
        let describe = |client: &Arc<Client>| (client.describe(), client.is_ending());
        all.iter().map(describe).collect()
    }

    fn get(&self, pid: i32) -> Option<Arc<Client>> {
        lock(&self.all).get(&pid).cloned()
    }

    /// Asks for the end of a client, and stops the statement that it runs. Returns false if
    /// there is none with this number.
    pub fn end(&self, pid: i32) -> bool {
        let Some(client) = self.get(pid) else {
            return false;
        };
        // In this order, so that a statement that begins now sees one of them.
        client.ending.send_replace(true);
        client.interrupt.ask(Cause::Request);
        true
    }

    /// Ends all for which this says so.
    pub fn end_where(&self, is_over: impl Fn(i32, &Access) -> bool) {
        let all: Vec<_> = lock(&self.all).values().cloned().collect();
        for client in all {
            if client
                .access
                .get()
                .is_some_and(|access| is_over(client.pid, access))
            {
                self.end(client.pid);
            }
        }
    }

    /// Who a client is, for those who may only stop their own.
    pub fn user_of(&self, pid: i32) -> Option<String> {
        self.get(pid)?
            .access
            .get()
            .map(|access| access.user.clone())
    }

    /// Stops the statement that a client runs, if it runs one. Returns `None` if there is no
    /// client with this number, or else whether it runs one.
    pub fn cancel(&self, pid: i32) -> Option<bool> {
        let client = self.get(pid)?;
        // Between statements this does nothing, as the next one forgets it.
        client.interrupt.ask(Cause::Request);
        // A COPY that waits for its data also runs.
        let is_active = client.describe().state == ActivityState::Active;
        Some(is_active || client.is_running.load(Ordering::SeqCst))
    }

    /// Like `cancel`, for someone who has not logged in, but who knows the key of the client.
    pub fn cancel_with_key(&self, pid: i32, key: &SecretKey) {
        let client = self.get(pid);
        let known = client.as_ref().and_then(|client| client.key.get());
        if known.is_some_and(|known| known.eq_value(key)) {
            self.cancel(pid);
        }
    }
}

impl Client {
    pub fn set_application(&self, name: &str) {
        name.clone_into(&mut lock(&self.now).application);
    }

    /// A statement begins.
    pub fn begin(&self, sql: &str) {
        let at = SystemTime::now();
        let now = &mut *lock(&self.now);
        now.state = ActivityState::Active;
        now.changed = at;
        now.transaction.get_or_insert(at);
        now.began = Some(at);
        shorten(without_password(sql)).clone_into(&mut now.statement);
    }

    /// What the client does after a statement, or after a part of one. Nothing changes if
    /// that is what it did before.
    pub fn settle(&self, state: ActivityState) {
        let now = &mut *lock(&self.now);
        if now.state == state {
            return;
        }
        now.state = state;
        now.changed = SystemTime::now();
        if state == ActivityState::Idle {
            now.transaction = None;
        }
    }

    pub fn set_running(&self, is_running: bool) {
        self.is_running.store(is_running, Ordering::SeqCst);
    }

    /// Must be called before asking `is_ending`: whoever ends the client sets that first, and
    /// then stops the statement.
    pub fn forget_cancel(&self) {
        self.interrupt.reset();
    }

    /// Fails if someone stopped the statement, for one that is not in `run` now.
    pub fn check_cancel(&self) -> Result<()> {
        self.interrupt.check()
    }

    /// Runs a part of a statement that can be stopped.
    pub async fn run<T>(
        &self,
        limit: Option<Duration>,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        run(&self.interrupt, limit, work).await
    }

    /// Gives it its connection once more, to look at with `run_while_connected`.
    pub fn watch(&self, socket: tokio::net::TcpStream) {
        let _ = self.socket.set(socket);
    }

    /// Like `run`, for a statement that waits for long, as `TAKE ... WAIT` does: it is also
    /// stopped when the client closes the connection. Otherwise it would go on for a client
    /// that is gone, and take a message that nobody gets.
    ///
    /// It is only noticed while the client has sent nothing after the statement. What it
    /// sent cannot be read here, so nothing says whether the end comes after it.
    pub async fn run_while_connected<T>(
        &self,
        limit: Option<Duration>,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let gone = async {
            let closed = match self.socket.get() {
                Some(socket) => matches!(socket.peek(&mut [0]).await, Ok(0) | Err(_)),
                None => false,
            };
            if closed {
                // Not dropped: a commit that has begun must end.
                self.interrupt.ask(Cause::Request);
            }
            pending().await
        };
        tokio::select! {
            biased;
            result = self.run(limit, work) => result,
            result = gone => result,
        }
    }

    /// Only the first key counts, as there is one login.
    pub fn set_key(&self, key: SecretKey) {
        let _ = self.key.set(key);
    }

    pub fn is_ending(&self) -> bool {
        *self.ending.borrow()
    }

    /// Returns once someone asked for the end, also while a statement runs.
    async fn asked_to_end(&self) {
        // Only fails without a sender, which this has.
        let _ = self.ending.subscribe().wait_for(|ending| *ending).await;
    }

    /// Returns once the client can be ended: someone asked for it, no statement runs, and there
    /// was time to send the answer of the last one.
    ///
    /// Must be polled by the task that runs the statements, after them. Nothing else wakes it
    /// when a statement ends.
    pub async fn ended(&self) {
        self.asked_to_end().await;
        poll_fn(|_| match self.is_running.load(Ordering::SeqCst) {
            true => Poll::Pending,
            false => Poll::Ready(()),
        })
        .await;
        // Sending can take more than one turn of the task. No other statement begins meanwhile.
        tokio::time::sleep(LAST_ANSWER).await;
    }

    fn describe(&self) -> Activity {
        let now = lock(&self.now);
        Activity {
            pid: self.pid,
            database: now.database.clone(),
            user: now.user.clone(),
            application: now.application.clone(),
            address: self.address,
            state: now.state,
            statement: now.statement.clone(),
            connected: self.started,
            transaction: now.transaction,
            began: now.began,
            changed: now.changed,
        }
    }
}

/// Runs `work` until it ends, someone stops it, or it takes longer than `limit`.
pub async fn run<T>(
    interrupt: &Arc<Interrupt>,
    limit: Option<Duration>,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let work = interrupt.run(limit, work);
    let Some(limit) = limit else {
        return work.await;
    };
    // Work that calculates looks at the clock itself. This is for work that waits.
    let timer = async {
        tokio::time::sleep(limit).await;
        interrupt.ask(Cause::Timeout);
        pending().await
    };
    tokio::select! {
        biased;
        result = work => result,
        result = timer => result,
    }
}

/// The part of a statement that is kept.
pub fn shorten(sql: &str) -> &str {
    &sql[..sql.floor_char_boundary(MOST_TEXT)]
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use super::*;

    fn access() -> Access {
        Access {
            user: "app".to_owned(),
            database: "shop".to_owned(),
            id: String::new(),
            level: visaldb::sql::pg::Level::Admin,
            has_logged_in: true,
        }
    }

    fn client() -> (&'static Clients, Arc<Client>) {
        let clients: &'static _ = Box::leak(Box::new(Clients::default()));
        (clients, clients.connect(([127, 0, 0, 1], 5000).into()))
    }

    #[test]
    fn a_client_is_listed_from_its_login_to_its_end() {
        let (clients, client) = client();
        assert!(clients.list().is_empty());
        assert!(!clients.end(client.pid));
        assert_eq!(clients.cancel(client.pid), None);
        let listed = clients.add(&client, access());
        client.begin("SELECT 1");
        let (activity, ending) = clients.list().remove(0);
        assert_eq!((&*activity.database, &*activity.user), ("shop", "app"));
        assert_eq!(activity.state, ActivityState::Active);
        assert_eq!(activity.statement, "SELECT 1");
        assert!(activity.transaction.is_some() && !ending);
        client.settle(ActivityState::Idle);
        let (activity, _) = clients.list().remove(0);
        assert_eq!(activity.statement, "SELECT 1");
        assert_eq!(activity.transaction, None);
        drop(listed);
        assert!(clients.list().is_empty());
        assert_ne!(clients.connect(client.address).pid, client.pid);
    }

    #[test]
    fn a_long_statement_is_cut_between_characters() {
        let sql = format!("{}é", "x".repeat(MOST_TEXT - 1));
        assert_eq!(shorten(&sql).len(), MOST_TEXT - 1);
        assert_eq!(shorten("é"), "é");
    }

    #[test]
    fn only_the_key_of_a_client_stops_it() {
        let (clients, client) = client();
        let _listed = clients.add(&client, access());
        // Before it has one.
        clients.cancel_with_key(client.pid, &SecretKey::default());
        client.check_cancel().unwrap();
        client.set_key(SecretKey::I32(7));
        clients.cancel_with_key(client.pid, &SecretKey::I32(8));
        clients.cancel_with_key(client.pid + 1, &SecretKey::I32(7));
        client.check_cancel().unwrap();
        clients.cancel_with_key(client.pid, &SecretKey::I32(7));
        assert!(client.check_cancel().is_err());
        client.forget_cancel();
        client.check_cancel().unwrap();
    }

    #[test]
    fn a_client_ends_only_between_statements() {
        let (clients, client) = client();
        let _listed = clients.add(&client, access());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build();
        runtime.unwrap().block_on(async {
            let mut ended = pin!(client.ended());
            // Whether it ends within twice the time that it needs.
            let mut is_ended = async || {
                tokio::time::timeout(LAST_ANSWER * 2, &mut ended)
                    .await
                    .is_ok()
            };
            assert!(!is_ended().await);
            client.set_running(true);
            assert!(clients.end(client.pid));
            assert!(!is_ended().await);
            client.set_running(false);
            assert!(is_ended().await);
        });
    }
}
