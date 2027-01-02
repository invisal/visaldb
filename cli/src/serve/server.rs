//! The databases of a server, and what they need while it runs.
//!
//! Which databases there are is not in the config. The server finds them where its config
//! says they are, a directory or a bucket, and CREATE DATABASE and DROP DATABASE change them
//! while it runs.

use std::{
    collections::BTreeMap,
    io::Write as _,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use visaldb::{
    Database, Error,
    sql::pg::{Activities, Activity as ClientActivity, Level, Role as Shown},
    store::{
        Cache, CacheUsage, DiskCache, Durability, LocalLog, ObjectStore, Pool, Put, S3Options,
        S3Store,
    },
};
use visaldb_s3::S3Objects;

use super::{
    admin::{Grant, RoleStatement},
    clients::Clients,
    insights::{Insights, Run, Shape, Wanted},
    load::Counts,
    owner::{self, Owner},
    roles::{self, Role, Roles, new_token},
    tls::Tls,
};
use crate::{
    Failure, block_on,
    config::{Config, Flush, Local, NAME_RULE, Place, S3, Setting, is_name},
    storage::{Objects, Storage},
};

/// The database that a server makes when its storage has none, so that clients have one to
/// connect to, as in PostgreSQL.
pub const FIRST_DATABASE: &str = "postgres";

/// An object here for each database, so that finding them is one short list. A database name
/// has no dot, so this is never where a database is.
const MARKERS: &str = ".databases/";

/// How often a database is looked after.
const TICK: Duration = Duration::from_secs(1);

/// How long a database without writes can be read here after another server took it, or half as
/// long again if the storage does not answer. Each time, this is one request, for all of them.
const OWNER_CHECK: Duration = Duration::from_secs(10);

const RECLAIM_EVERY: Duration = Duration::from_secs(5 * 60);

/// After an error, such as when S3 does not answer, or the disk is full.
const RETRY_AFTER: Duration = Duration::from_secs(10);

/// How long the end of the server waits for statements that run.
const PATIENCE: Duration = Duration::from_secs(10);

pub type Store = Cache<Storage>;

/// A database that clients can use.
///
/// It lives until the server ends, also after DROP DATABASE: sessions hold on to it without
/// counting references. What it keeps open of a dropped database is small, such as files
/// that are deleted already.
pub struct Served {
    pub name: String,
    /// Of this one, and not of another with the same name.
    pub id: String,
    pub database: Database<Store>,
    /// How many sessions use it. It cannot be dropped while any do.
    sessions: AtomicUsize,
    /// What `pg_advisory_lock` takes.
    pub locks: super::locks::Locks,
    /// The thread that looks after it, and what ends that thread once it is dropped.
    care: Mutex<Option<(JoinHandle<()>, Sender<()>)>>,
    /// Why its storage does not work, if it does not, and since when.
    problem: Mutex<Option<(String, SystemTime)>>,
}

impl Served {
    fn describe(&self) -> serde_json::Value {
        let store = self.database.store().store();
        let status = store.status();
        let millis = |time: SystemTime| {
            let since = time.duration_since(SystemTime::UNIX_EPOCH);
            since.map_or(0, |since| since.as_millis() as u64)
        };
        let problem = lock(&self.problem).clone();
        serde_json::json!({
            "name": self.name,
            "sessions": self.sessions.load(Ordering::SeqCst),
            // With all branches, and the history that is kept.
            "stored_bytes": status.stored_bytes,
            // Only on this computer.
            "waiting_bytes": status.waiting_bytes,
            "waiting_seconds": status.waiting_for.map(|waiting| waiting.as_secs_f64()),
            // Both in milliseconds since 1970.
            "last_flush": status.last_flush,
            "oldest_restore": status.oldest_restore,
            "taken_over": store.is_taken_over(),
            "problem": problem.map(|(reason, since)| serde_json::json!({
                "reason": reason,
                "since": millis(since),
            })),
        })
    }
}

/// That a session uses a database, until it is dropped.
pub struct Attached(pub &'static Served);

impl Drop for Attached {
    fn drop(&mut self) {
        self.0.sessions.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Why a statement about the server did not work: the code of PostgreSQL, and the reason.
#[derive(Debug)]
pub struct Refusal(pub &'static str, pub String);

fn already_exists(name: &str) -> Refusal {
    Refusal("42P04", format!("database {name:?} already exists"))
}

pub struct Server {
    databases: RwLock<BTreeMap<String, &'static Served>>,
    home: Home,
    owner: Arc<Owner<Objects>>,
    pool: Arc<Pool>,
    pub clients: Clients,
    /// Without any, everyone may do everything.
    pub roles: Roles,
    pub tls: Option<Tls>,
    /// Where PostgreSQL clients connect.
    listen: SocketAddr,
    /// One CREATE or DROP DATABASE at a time.
    changing: Mutex<()>,
    /// The settings that were changed while the server ran, and their file. One change of a
    /// setting at a time.
    local: Mutex<Local>,
    stopping: AtomicBool,
    /// How many statements run now.
    running: AtomicUsize,
    pub activity: Activity,
    insights: Insights,
}

/// What the statements of PostgreSQL clients did since the server started, and those that someone
/// wrote in the admin pages. Not those of the pages themselves, which ask all the time.
#[derive(Default)]
pub struct Activity {
    queries: AtomicU64,
    rows_read: AtomicU64,
    rows_written: AtomicU64,
}

impl Activity {
    /// After a statement, also one that failed.
    pub fn add(&self, command: &str, rows_read: u64, rows_written: u64) {
        // Those that only begin or end something would hide how much the others read.
        if matches!(
            command,
            "BEGIN" | "COMMIT" | "ROLLBACK" | "ROLLBACK TO" | "SAVEPOINT" | "RELEASE"
        ) {
            return;
        }
        self.queries.fetch_add(1, Ordering::Relaxed);
        self.rows_read.fetch_add(rows_read, Ordering::Relaxed);
        self.rows_written.fetch_add(rows_written, Ordering::Relaxed);
    }
}

/// Counts as a statement that runs until it is dropped.
pub struct Running(&'static Server);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Server {
    fn new(
        home: Home,
        owner: Owner<Objects>,
        pool: Arc<Pool>,
        roles: Roles,
        tls: Option<Tls>,
        local: Local,
    ) -> Self {
        Self {
            databases: RwLock::default(),
            home,
            owner: Arc::new(owner),
            pool,
            clients: Clients::default(),
            roles,
            tls,
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            changing: Mutex::default(),
            local: Mutex::new(local),
            stopping: AtomicBool::new(false),
            running: AtomicUsize::new(0),
            activity: Activity::default(),
            insights: Insights::default(),
        }
    }

    /// Opens all databases, and prints where each is. Makes the first if there are none.
    pub fn of_config(mut config: Config, tls: Option<Tls>) -> Result<Self, Failure> {
        // What was changed while a server ran counts over the config.
        let local = Local::load(&mut config)?;
        let pool = Arc::new(Pool::new(config.memory_cache));
        visaldb::set_statement_memory(config.statement_memory);
        let home = Home::connect(config.place)?;
        let roles = Roles::open(home.objects.within(roles::KEYS), config.users)?;
        if !roles.has_users() {
            create_first_user(&roles, config.needs_user)?;
        }
        // Late, so that a server that cannot start changes nothing for the one that runs.
        let owner = block_on(Owner::claim(home.objects.within(owner::KEYS)))?;
        let mut server = Self::new(home, owner, pool, roles, tls, local);
        server.listen = config.listen;
        let names = server.find_all()?;
        for name in &names {
            server
                .open(name)
                .map_err(|error| format!("database {name:?}: {error}"))?;
        }
        if names.is_empty() {
            match server.create(FIRST_DATABASE) {
                Ok(()) => {}
                // Another server that started at the same time created it.
                Err(Refusal("42P04", _)) => {
                    server
                        .open(FIRST_DATABASE)
                        .map_err(|error| format!("database {FIRST_DATABASE:?}: {error}"))?;
                }
                Err(Refusal(_, reason)) => return Err(reason.into()),
            };
        }
        Ok(server)
    }

    /// The names of the databases in storage.
    fn find_all(&self) -> Result<Vec<String>, Failure> {
        let mut names = self.home.find_all()?;
        names.sort();
        Ok(names)
    }

    /// Opens a database that is in storage, or creates it there.
    fn open(&self, name: &str) -> Result<&'static Served, Failure> {
        let (id, store) = self.home.open(name)?;
        say(&format!("database {name:?}: {}", self.home.address(name)));
        Ok(self.add(name.to_owned(), id, store))
    }

    fn add(&self, name: String, id: String, store: Storage) -> &'static Served {
        let served: &'static _ = Box::leak(Box::new(Served {
            database: Database::new(Cache::with_pool(store, &self.pool)),
            name: name.clone(),
            id,
            sessions: AtomicUsize::new(0),
            locks: super::locks::Locks::default(),
            care: Mutex::default(),
            problem: Mutex::default(),
        }));
        start_care(served, self.owner.clone());
        write(&self.databases).insert(name, served);
        served
    }

    /// Where the databases are: `files` or `s3`.
    pub fn storage(&self) -> &'static str {
        match self.home.place {
            Where::Files { .. } => "files",
            Where::S3 { .. } => "s3",
        }
    }

    /// How far back a database can go.
    pub fn retention(&self) -> Duration {
        self.home.retention
    }

    /// What the config says about where the databases are and how they are kept, for the admin
    /// pages. Never the keys of S3.
    pub fn describe(&self) -> serde_json::Value {
        let local = lock(&self.local);
        // What the config says for each setting that is not as it says: bytes or seconds, or
        // `null` if it does not say.
        let changed = [
            Setting::MemoryCache,
            Setting::DiskCache,
            Setting::FlushInterval,
        ];
        let changed = changed.into_iter().filter(|setting| local.has(*setting));
        let changed: serde_json::Map<_, _> = changed
            .map(|setting| (setting.name().to_owned(), local.of_config(setting).into()))
            .collect();
        let flush = |flush: &Flush| {
            serde_json::json!({
                // Not as the config said it when the server started: it can change.
                "interval_seconds": self.home.flush_interval().as_secs_f64(),
                "size_bytes": flush.size,
                "limit_bytes": flush.limit,
            })
        };
        // As the config says it, it may be relative to where the server started.
        let absolute = |path: &PathBuf| {
            let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            path.display().to_string()
        };
        let storage = match &self.home.place {
            Where::Files {
                directory,
                flush: each,
            } => serde_json::json!({
                "kind": "files",
                "path": absolute(directory),
                "flush": flush(each),
            }),
            Where::S3 { config, .. } => {
                let options = &config.options;
                serde_json::json!({
                    "kind": "s3",
                    "bucket": options.bucket,
                    "prefix": options.prefix,
                    "region": options.region,
                    "endpoint": options.endpoint,
                    "local_path": absolute(&config.local_path),
                    "flush": flush(&config.flush),
                })
            }
        };
        // The file is only there once a setting was changed, the directory always.
        let file = local.file();
        let settings_file = match (file.parent(), file.file_name()) {
            (Some(directory), Some(name)) => {
                let directory = absolute(&directory.to_owned());
                Path::new(&directory).join(name).display().to_string()
            }
            _ => file.display().to_string(),
        };
        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            // Where a changed setting is kept for the next start.
            "settings_file": settings_file,
            "changed": changed,
            "listen": self.listen.to_string(),
            "tls": self.tls.is_some(),
            "users": self.roles.has_users(),
            "retention_seconds": self.home.retention.as_secs(),
            "storage": storage,
        })
    }

    /// The databases that a user may use, in order of their names, for the admin pages: how many
    /// sessions use each, what it has in storage, what is not there yet, and the user's level.
    pub fn databases(&self, user: &str) -> Vec<serde_json::Value> {
        // Not locked while looking at each.
        let databases: Vec<_> = read(&self.databases).values().copied().collect();
        let databases = databases.into_iter().filter_map(|served| {
            let level = self.level(user, served)?;
            let mut described = served.describe();
            described["level"] = level.name().into();
            Some(described)
        });
        databases.collect()
    }

    /// What a user may do in a database now, or `None` for nothing.
    pub fn level(&self, user: &str, served: &Served) -> Option<Level> {
        self.roles.level(user, &served.name, &served.id)
    }

    /// The database for a user who has logged in, and what they may do there.
    pub fn enter(&self, user: &str, name: &str) -> Result<(Attached, Level), Refusal> {
        let attached = self.attach(name);
        let level = attached
            .as_ref()
            .and_then(|attached| self.level(user, attached.0));
        match (attached, level) {
            (Some(attached), Some(level)) => Ok((attached, level)),
            (None, _) if self.roles.is_admin(user) => Err(Refusal(
                "3D000",
                format!("database {name:?} does not exist"),
            )),
            // The same whether it exists, which is not for them to know.
            _ => Err(Refusal(
                "42501",
                format!(
                    "role {user:?} has no access to database {name:?}. An admin can give it: \
                     GRANT reader ON DATABASE {name:?} TO {user:?}"
                ),
            )),
        }
    }

    /// Fails for those who may not change databases and roles.
    pub fn check_admin(&self, user: &str, command: &str) -> Result<(), Refusal> {
        match self.roles.is_admin(user) {
            true => Ok(()),
            false => Err(Refusal(
                "42501",
                format!("permission denied: {command} needs an admin"),
            )),
        }
    }

    /// Runs a statement about roles. `pid` is the client that runs it, if it is one.
    pub fn change_roles(
        &self,
        user: &str,
        pid: Option<i32>,
        command: &str,
        statement: &RoleStatement,
    ) -> Result<(), Refusal> {
        let is_own_password = matches!(
            statement,
            RoleStatement::Alter { name, password: Some(_), is_admin: None } if name == user
        );
        if !is_own_password {
            self.check_admin(user, command)?;
        }
        self.check_changeable()?;
        match statement {
            RoleStatement::Create {
                name,
                password,
                is_admin,
            } => {
                let mut role = Role::new(name.clone(), password)?;
                role.is_admin = *is_admin;
                self.roles.create(role)?;
            }
            RoleStatement::Alter {
                name,
                password,
                is_admin,
            } => self.roles.update(std::slice::from_ref(name), |role| {
                role.is_admin = is_admin.unwrap_or(role.is_admin);
                password
                    .as_ref()
                    .map_or(Ok(()), |password| role.set_password(password))
            })?,
            RoleStatement::Drop { names, if_exists } => self.roles.remove(names, *if_exists)?,
            RoleStatement::Grant { gives, what, names } => self.grant(*gives, what, names)?,
        }
        self.end_outdated(pid);
        Ok(())
    }

    fn grant(&self, gives: bool, what: &Grant, names: &[String]) -> Result<(), Refusal> {
        let change = |role: &mut Role, database: Option<(&str, &str)>, level| match gives {
            true => role.grant(database, level),
            false => role.revoke(database, level),
        };
        match what {
            Grant::Admin => self.roles.update(names, |role| {
                role.is_admin = gives;
                Ok(())
            }),
            Grant::Everywhere(level) => self.roles.update(names, |role| change(role, None, *level)),
            Grant::Databases(databases, level) => {
                let databases = self.with_ids(databases)?;
                self.roles.update(names, |role| {
                    let mut all = databases.iter();
                    all.try_for_each(|(name, id)| change(role, Some((name, id)), *level))
                })
            }
        }
    }

    /// Fails if one of them does not exist.
    fn with_ids(&self, names: &[String]) -> Result<Vec<(String, String)>, Refusal> {
        let databases = read(&self.databases);
        let with_id = |name: &String| match databases.get(name) {
            Some(served) => Ok((name.clone(), served.id.clone())),
            None => Err(Refusal(
                "3D000",
                format!("database {name:?} does not exist"),
            )),
        };
        names.iter().map(with_id).collect()
    }

    /// For the admin pages: creates a user, or changes all of one at once.
    pub fn put_role(&self, put: PutRole) -> Result<(), Refusal> {
        self.check_changeable()?;
        let names: Vec<_> = put.databases.iter().map(|(name, _)| name.clone()).collect();
        let ids = self.with_ids(&names)?.into_iter().zip(&put.databases);
        let databases: BTreeMap<_, _> = ids
            .map(|((name, id), (_, level))| (name, (id, *level)))
            .collect();
        let apply = |role: &mut Role| {
            role.is_admin = put.is_admin;
            role.everywhere = put.everywhere;
            role.databases.clone_from(&databases);
        };
        match (put.is_new, &put.password) {
            (true, password) => {
                let password = password.as_deref().unwrap_or_default();
                let mut role = Role::new(put.name.clone(), password)?;
                apply(&mut role);
                self.roles.create(role)?;
            }
            (false, password) => {
                self.roles.update(std::slice::from_ref(&put.name), |role| {
                    apply(role);
                    match password {
                        Some(password) => role.set_password(password),
                        None => Ok(()),
                    }
                })?;
            }
        }
        self.end_outdated(None);
        Ok(())
    }

    /// For the admin pages: a user gives themselves another password, as with ALTER ROLE.
    pub fn set_password(&self, name: &str, password: &str) -> Result<(), Refusal> {
        self.check_changeable()?;
        let names = [name.to_owned()];
        self.roles
            .update(&names, |role| role.set_password(password))?;
        self.end_outdated(None);
        Ok(())
    }

    /// Makes a role for a program, such as an agent, and returns its token, which is shown
    /// once. `database` is where it gets `level`, or everywhere without one. An admin is one
    /// of the whole server.
    pub fn create_agent(
        &self,
        name: &str,
        database: Option<&str>,
        level: Level,
    ) -> Result<String, Refusal> {
        self.check_changeable()?;
        let mut role = Role::for_token(name.to_owned())?;
        match (level, database) {
            (Level::Admin, _) => role.is_admin = true,
            (level, None) => role.everywhere = Some(level),
            (level, Some(database)) => {
                let ids = self.with_ids(&[database.to_owned()])?;
                let (name, id) = ids.into_iter().next().expect("one for each name");
                role.databases.insert(name, (id, level));
            }
        }
        let token = new_token();
        role.set_token(Some(&token));
        self.roles.create(role)?;
        self.end_outdated(None);
        Ok(token)
    }

    /// Gives a role a new token, which replaces the one it had, or with `false` takes it
    /// away. Returns the new one.
    pub fn set_token(&self, name: &str, has_one: bool) -> Result<Option<String>, Refusal> {
        self.check_changeable()?;
        let token = has_one.then(new_token);
        self.roles.update(&[name.to_owned()], |role| {
            role.set_token(token.as_deref());
            Ok(())
        })?;
        Ok(token)
    }

    pub fn drop_role(&self, name: &str) -> Result<(), Refusal> {
        self.check_changeable()?;
        self.roles.remove(&[name.to_owned()], false)?;
        self.end_outdated(None);
        Ok(())
    }

    /// The users, for the admin pages.
    pub fn describe_roles(&self) -> serde_json::Value {
        let databases = read(&self.databases);
        self.roles
            .describe(|name, id| databases.get(name).is_some_and(|served| served.id == id))
    }

    /// Ends the clients that could do something else if they connected now. `but` is the one
    /// that made the change: it need not log in for the first user that it has created.
    fn end_outdated(&self, but: Option<i32>) {
        let has_users = self.roles.has_users();
        self.clients.end_where(|pid, access| {
            let Access {
                user,
                database,
                id,
                level,
                has_logged_in,
            } = access;
            self.roles.level(user, database, id) != Some(*level)
                || (has_users && !has_logged_in && but != Some(pid))
        });
    }

    /// After a statement has run in a database, also one that failed. `shape` is what its
    /// runs are counted as, for the statements of the last day.
    pub fn ran(&self, database: &'static str, command: &str, shape: &Shape, run: &Run) {
        self.activity.add(command, run.rows_read, run.rows_written);
        self.insights.record(database, shape, run);
    }

    /// What the statements of the last day did, in the databases that a user may use.
    pub fn insights(&self, user: &str, wanted: &Wanted) -> serde_json::Value {
        let databases = read(&self.databases);
        let may_see = |name: &str| {
            let served = databases.get(name);
            served.is_some_and(|served| self.level(user, served).is_some())
        };
        self.insights.describe(wanted, may_see)
    }

    /// What the history of the admin pages has for each minute.
    pub fn counts(&self) -> Counts {
        let cache = self.pool.usage();
        let count = |count: &AtomicU64| count.load(Ordering::Relaxed);
        Counts {
            hits: cache.hits,
            misses: cache.misses,
            queries: count(&self.activity.queries),
            rows_read: count(&self.activity.rows_read),
            rows_written: count(&self.activity.rows_written),
            disk_misses: match &self.home.place {
                Where::Files { .. } => 0,
                Where::S3 { cache, .. } => cache.usage().misses,
            },
        }
    }

    /// Changes a setting while everything goes on, to a text as the config has it, such as
    /// `1GB` for a cache or `30s` for the flush interval. A smaller cache forgets what no
    /// longer fits. Without a text, back to what the config says.
    ///
    /// The file of the server gets it first, so that the next start has it too, and if that
    /// fails nothing changes: the server never runs with something else than its next start
    /// would. The config is not written, which the server may not be allowed to.
    pub fn set(&self, setting: Setting, text: Option<&str>) -> Result<(), Refusal> {
        let invalid = |reason: String| Refusal("22023", reason);
        let mut local = lock(&self.local);
        let disk = match (setting, &self.home.place) {
            (Setting::DiskCache, Where::Files { .. }) => {
                let reason = "there is no disk cache: the databases are in a directory";
                return Err(Refusal("42704", reason.to_owned()));
            }
            (Setting::DiskCache, Where::S3 { config, cache }) => Some((config, cache)),
            _ => None,
        };
        let value = match text {
            Some(text) => {
                let reason = || match setting {
                    Setting::FlushInterval => {
                        invalid(format!("an interval must look like \"10s\", not {text:?}"))
                    }
                    Setting::MemoryCache | Setting::DiskCache => {
                        invalid(format!("a size must look like \"256MB\", not {text:?}"))
                    }
                };
                let value = setting.read(text).ok_or_else(reason)?;
                // The local log is on the same disk: if that is full, no commit works.
                let most = disk.and_then(|(config, cache)| {
                    let free = disk_space(&config.local_path)?.free;
                    Some(free.saturating_add(cache.usage().bytes))
                });
                if let Some(most) = most.filter(|most| value > *most) {
                    let reason = format!(
                        "the disk has room for a disk cache of at most {} MB",
                        most >> 20
                    );
                    return Err(invalid(reason));
                }
                value
            }
            None if !local.has(setting) => return Ok(()),
            None => match (local.of_config(setting), disk) {
                (Some(value), _) => value,
                // The config does not say how large the disk cache is.
                (None, Some((config, _))) => default_disk_cache(&config.local_path.join("cache")),
                (None, None) => return Ok(()),
            },
        };
        // A database that is created now would open with the old interval, or the new.
        let _changing = (setting == Setting::FlushInterval).then(|| lock(&self.changing));
        local
            .save(setting, text)
            .map_err(|why| Refusal("58030", why))?;
        match setting {
            Setting::MemoryCache => {
                self.pool
                    .resize(usize::try_from(value).unwrap_or(usize::MAX));
            }
            Setting::DiskCache => {
                if let Some((_, cache)) = disk {
                    cache.resize(value);
                }
            }
            Setting::FlushInterval => {
                let interval = Duration::from_secs(value);
                // Only when the log is flushed changes. A commit is safe once it is in the
                // log, with any interval, so the databases need not agree for a moment.
                self.home.set_flush_interval(interval);
                for served in read(&self.databases).values() {
                    served.database.store().store().set_flush_interval(interval);
                }
            }
        }
        Ok(())
    }

    /// How full the caches and the disk are, for the admin pages.
    pub fn usage(&self) -> serde_json::Value {
        let cache = |usage: CacheUsage| {
            serde_json::json!({
                "bytes": usage.bytes,
                "capacity": usage.capacity,
                "hits": usage.hits,
                "misses": usage.misses,
            })
        };
        // The disk with the local log: if it is full, no commit works.
        let (path, disk_cache) = match &self.home.place {
            Where::Files { directory, .. } => (directory, None),
            Where::S3 { config, cache } => (&config.local_path, Some(cache.usage())),
        };
        let disk = disk_space(path);
        serde_json::json!({
            "memory_cache": cache(self.pool.usage()),
            "disk_cache": disk_cache.map(cache),
            "disk": disk.map(|disk| serde_json::json!({
                "free": disk.free,
                "total": disk.total,
            })),
        })
    }

    /// The database with this name, which cannot be dropped until the result is.
    pub fn attach(&self, name: &str) -> Option<Attached> {
        // Counted while the lock keeps others from dropping it.
        let databases = read(&self.databases);
        let served = databases.get(name).copied()?;
        served.sessions.fetch_add(1, Ordering::SeqCst);
        Some(Attached(served))
    }

    /// Fails if a database with this name cannot be created.
    pub fn check_new(&self, name: &str) -> Result<(), Refusal> {
        if !is_name(name) {
            return Err(Refusal("42602", NAME_RULE.to_owned()));
        }
        self.check_changeable()?;
        if read(&self.databases).contains_key(name) {
            return Err(already_exists(name));
        }
        Ok(())
    }

    pub fn create(&self, name: &str) -> Result<(), Refusal> {
        let _changing = lock(&self.changing);
        self.check_new(name)?;
        let failed = |error: &dyn std::fmt::Display| {
            Refusal("58030", format!("cannot create database {name:?}: {error}"))
        };
        // Another server can have created it since this one looked.
        if !self.home.make_room(name).map_err(|error| failed(&error))? {
            return Err(already_exists(name));
        }
        self.open(name).map_err(|error| failed(&error))?;
        Ok(())
    }

    /// Fails with `3D000` if there is no such database. `current` is the one of the session.
    pub fn drop(&self, name: &str, current: &str) -> Result<(), Refusal> {
        let _changing = lock(&self.changing);
        self.check_changeable()?;
        if name == current {
            let reason = "cannot drop the currently open database".to_owned();
            return Err(Refusal("55006", reason));
        }
        let served = {
            let mut databases = write(&self.databases);
            let Some(&served) = databases.get(name) else {
                return Err(Refusal(
                    "3D000",
                    format!("database {name:?} does not exist"),
                ));
            };
            if served.sessions.load(Ordering::SeqCst) > 0 {
                let reason = format!("database {name:?} is being accessed by other users");
                return Err(Refusal("55006", reason));
            }
            databases.remove(name);
            served
        };
        if let Some((care, end)) = lock(&served.care).take() {
            drop(end);
            let _ = care.join();
        }
        if let Err(error) = self.home.remove(name) {
            // Still there, so it can still be used, and dropped again.
            start_care(served, self.owner.clone());
            write(&self.databases).insert(name.to_owned(), served);
            let reason = format!("cannot drop database {name:?}: {error}");
            return Err(Refusal("58030", reason));
        }
        if let Err(Refusal(_, reason)) = self.roles.forget(name, &served.id) {
            // They are only for this one, and not for the next with the same name.
            eprintln!("database {name:?}: dropped, but not what roles could do in it: {reason}");
        }
        Ok(())
    }

    /// Fails if databases cannot be created or dropped here.
    fn check_changeable(&self) -> Result<(), Refusal> {
        let databases = read(&self.databases);
        let is_taken = |served: &&Served| served.database.store().store().is_taken_over();
        if databases.values().any(is_taken) {
            let reason = "another server has opened databases of this storage, so it decides \
                          which there are";
            return Err(Refusal("55000", reason.to_owned()));
        }
        Ok(())
    }

    /// Before a statement. Returns `None` if the server is about to end.
    pub fn begin(&'static self) -> Option<Running> {
        // First this, so that `stop` either sees it, or is seen here.
        self.running.fetch_add(1, Ordering::SeqCst);
        let running = Running(self);
        (!self.stopping.load(Ordering::SeqCst)).then_some(running)
    }

    /// Refuses statements from now on, waits for those that run, and uploads what is only in
    /// the local log, so that another machine can go on without losing anything.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let start = Instant::now();
        while self.running.load(Ordering::SeqCst) > 0 && start.elapsed() < PATIENCE {
            thread::sleep(Duration::from_millis(10));
        }
        let databases: Vec<_> = read(&self.databases).values().copied().collect();
        thread::scope(|scope| {
            for served in databases {
                let store = served.database.store().store();
                scope.spawn(move || match block_on(store.flush()) {
                    Ok(_) | Err(Error::TakenOver) => {}
                    Err(error) => eprintln!(
                        "database {:?}: the newest commits are not in a segment, only in the log \
                         on this computer, which has them when the server starts again: {error}",
                        served.name
                    ),
                });
            }
        });
    }
}

/// What the admin pages send for a user.
pub struct PutRole {
    pub is_new: bool,
    pub name: String,
    /// Needed for a new one. Otherwise, without it, it stays.
    pub password: Option<String>,
    pub is_admin: bool,
    pub everywhere: Option<Level>,
    pub databases: Vec<(String, Level)>,
}

/// What a client could do when it connected.
#[derive(Clone, Debug)]
pub struct Access {
    pub user: String,
    pub database: String,
    pub id: String,
    pub level: Level,
    pub has_logged_in: bool,
}

/// The environment variable with the password of the first user.
const FIRST_PASSWORD: &str = "VISALDB_PASSWORD";

/// Its name, if it is not that of the user that PostgreSQL makes.
const FIRST_USER: &str = "VISALDB_USER";

/// Makes an admin if someone chose its password, or if there has to be one, as other computers
/// can connect. Then the password is random, and is only shown now.
fn create_first_user(roles: &Roles, is_needed: bool) -> Result<(), Failure> {
    let chosen = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    let password = chosen(FIRST_PASSWORD);
    if password.is_none() && !is_needed {
        return Ok(());
    }
    let name = chosen(FIRST_USER).unwrap_or_else(|| "postgres".to_owned());
    let is_chosen = password.is_some();
    let password = password.unwrap_or_else(|| {
        let random = rand::random::<[u8; 18]>();
        base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, random)
    });
    let refused = |Refusal(_, reason): Refusal| format!("the first user: {reason}");
    let mut role = Role::new(name.clone(), &password).map_err(refused)?;
    role.is_admin = true;
    roles.create(role).map_err(refused)?;
    // Without `say`: nobody could log in if this was lost.
    match is_chosen {
        true => println!("created user {name:?} with the password in {FIRST_PASSWORD}"),
        false => {
            println!("created user {name:?} with the password {password}");
            println!("the password is not shown again, so keep it");
        }
    }
    Ok(())
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Server")
    }
}

/// For the catalog and the functions of PostgreSQL.
impl Activities for Server {
    fn list(&self) -> Vec<ClientActivity> {
        self.clients
            .list()
            .into_iter()
            .map(|(client, _)| client)
            .collect()
    }

    fn stop(&self, pid: i32, ends: bool) -> bool {
        match ends {
            true => self.clients.end(pid),
            false => self.clients.cancel(pid).is_some(),
        }
    }

    fn roles(&self) -> Vec<Shown> {
        self.roles.list()
    }
}

/// Prints a line. Databases are also created while the server runs, when nobody may read its
/// output any more, and that must not fail.
fn say(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

fn read<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts the thread that looks after a database.
fn start_care(served: &'static Served, owner: Arc<Owner<Objects>>) {
    let thread = thread::Builder::new().name(format!("care of {}", served.name));
    let (end, ended) = mpsc::channel();
    match thread.spawn(move || look_after(served, &owner, &ended)) {
        Ok(care) => *lock(&served.care) = Some((care, end)),
        Err(error) => eprintln!(
            "database {:?}: cannot start what deletes old segments: {error}",
            served.name
        ),
    }
}

/// Where the databases are, and what they share.
struct Home {
    place: Where,
    objects: Objects,
    /// How far back a database can go.
    retention: Duration,
    /// When the log of a database is flushed, in milliseconds. Not that of `place`, which is
    /// what the config said when the server started.
    flush_interval: AtomicU64,
}

/// A read that misses the disk cache gets 1 MB from S3, also for one page. If the data that is in
/// use does not fit, almost every read does, so this should be large.
const MOST_DISK_CACHE: u64 = 10 << 30;
const LEAST_DISK_CACHE: u64 = 128 << 20;

enum Where {
    Files { directory: PathBuf, flush: Flush },
    S3 { config: Box<S3>, cache: DiskCache },
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl Home {
    fn connect(place: Place) -> Result<Self, Failure> {
        match place {
            Place::Files(files) => Ok(Self {
                flush_interval: AtomicU64::new(millis(files.flush.interval)),
                objects: Objects::open_directory(&files.path)?,
                place: Where::Files {
                    directory: files.path,
                    flush: files.flush,
                },
                retention: files.retention,
            }),
            Place::S3(config) => {
                let cache = config.local_path.join("cache");
                let size = config
                    .disk_cache
                    .unwrap_or_else(|| default_disk_cache(&cache));
                let cache = DiskCache::open(&cache, size)
                    .map_err(|error| format!("cannot use {}: {error}", cache.display()))?;
                let objects = block_on(S3Objects::connect(config.options.clone()))?;
                Ok(Self {
                    objects: Objects::S3(objects),
                    retention: config.retention,
                    flush_interval: AtomicU64::new(millis(config.flush.interval)),
                    place: Where::S3 {
                        config: Box::new(config),
                        cache,
                    },
                })
            }
        }
    }

    fn flush_interval(&self) -> Duration {
        Duration::from_millis(self.flush_interval.load(Ordering::Relaxed))
    }

    /// For the databases that are opened from now on.
    fn set_flush_interval(&self, interval: Duration) {
        self.flush_interval
            .store(millis(interval), Ordering::Relaxed);
    }

    fn address(&self, name: &str) -> String {
        match &self.place {
            Where::Files { directory, .. } => directory.join(name).display().to_string(),
            Where::S3 { config, .. } => {
                let options = &config.options;
                format!("s3://{}/{}{name}", options.bucket, options.prefix)
            }
        }
    }

    fn find_all(&self) -> visaldb::Result<Vec<String>> {
        let keys = block_on(self.objects.list(MARKERS, None))?;
        let names = keys.iter().filter_map(|key| key.strip_prefix(MARKERS));
        Ok(names
            .filter(|name| is_name(name))
            .map(str::to_owned)
            .collect())
    }

    /// Opens a database, or creates it if there is none. Also returns its ID.
    fn open(&self, name: &str) -> visaldb::Result<(String, Storage)> {
        let id = self.id(name)?.ok_or_else(|| {
            visaldb::Error::InvalidSetting(format!("database {name:?} was dropped meanwhile"))
        })?;
        let options = match &self.place {
            // A commit is safe once it is in the log, after one sync, and the log becomes a
            // segment every few seconds. A segment for each commit would be a file and two
            // syncs for each, which is several times slower, and makes many small files.
            Where::Files { directory, flush } => S3Options {
                retention: self.retention,
                durability: Durability::Local(LocalLog {
                    // In its folder, so that `visaldb query` and `check` find it too.
                    directory: directory.join(folder(name, &id)).join(crate::LOG),
                    flush_interval: self.flush_interval(),
                    flush_size: flush.size,
                    flush_limit: flush.limit,
                }),
                ..S3Options::default()
            },
            Where::S3 { config, cache } => S3Options {
                retention: self.retention,
                disk_cache: Some(cache.clone()),
                durability: Durability::Local(LocalLog {
                    directory: config.local_path.join("log"),
                    flush_interval: self.flush_interval(),
                    flush_size: config.flush.size,
                    flush_limit: config.flush.limit,
                }),
                ..S3Options::default()
            },
        };
        let store = block_on(S3Store::open_with(self.of(name, &id), options))?;
        Ok((id, store))
    }

    /// The ID in the marker of a database, or `None` if it has none.
    fn id(&self, name: &str) -> visaldb::Result<Option<String>> {
        let found = block_on(self.objects.get(&format!("{MARKERS}{name}")))?;
        let Some(bytes) = found else {
            return Ok(None);
        };
        match String::from_utf8(bytes.to_vec()) {
            Ok(id) if id.is_empty() || is_id(&id) => Ok(Some(id)),
            _ => Err(visaldb::Error::CorruptObject(
                "the marker of a database has no ID",
            )),
        }
    }

    /// The objects of a database: `<name>/<id>/`, with the ID in its marker. Each database
    /// that is created gets a new one, so one with the same name never sees its objects, nor
    /// deletes them. An empty marker is from before there were IDs: `<name>/`.
    fn of(&self, name: &str, id: &str) -> Objects {
        self.objects.within(&folder(name, id))
    }

    /// Adds the marker of a new database, or returns false if there is one. Only then, it
    /// deletes what is left of dropped databases with the same name: only the one that created
    /// the marker writes into its own folder, so everything else under the name is left over.
    fn make_room(&self, name: &str) -> visaldb::Result<bool> {
        let id = format!("{:016x}", rand::random::<u64>());
        let marker = format!("{MARKERS}{name}");
        if block_on(self.objects.put_new(&marker, id.clone().into_bytes()))? == Put::Exists {
            // It can be ours, from a try whose answer was lost: S3 clients try again by
            // themselves. The ID is random, so no one else has it.
            if self.id(name)?.as_deref() != Some(id.as_str()) {
                return Ok(false);
            }
        }
        let ours = folder(name, &id);
        let left = block_on(async {
            let all = self.objects.list(&format!("{name}/"), None).await?;
            let left: Vec<_> = all
                .into_iter()
                .filter(|key| !key.starts_with(&ours))
                .collect();
            if !left.is_empty() {
                self.objects.delete(&left).await?;
            }
            visaldb::Result::Ok(())
        });
        if let Err(error) = left {
            // They are never read, and the next database with this name tries again.
            eprintln!(
                "database {name:?}: created, but objects of a dropped one with the same name are \
                 still there: {error}"
            );
        }
        Ok(true)
    }

    /// The marker first: without it, the database is gone, even if deleting its objects fails.
    /// Then only its own objects: one with the same name can be created meanwhile.
    fn remove(&self, name: &str) -> visaldb::Result<()> {
        let id = self.id(name)?.unwrap_or_default();
        block_on(self.objects.delete(&[format!("{MARKERS}{name}")]))?;
        let objects = self.of(name, &id);
        let deleted = block_on(async {
            let mut keys = objects.list("", None).await?;
            if id.is_empty() {
                // Under `<name>/`, which also has the folders of newer databases.
                let kinds = ["segment/", "checkpoint/", "log/"];
                keys.retain(|key| kinds.iter().any(|kind| key.starts_with(kind)));
            }
            objects.delete(&keys).await
        });
        if let Err(error) = deleted {
            eprintln!(
                "database {name:?}: dropped, but some of its objects are still there until a \
                 database with this name is created: {error}"
            );
        }
        Ok(())
    }
}

/// How much of a disk can be used, in bytes.
struct DiskSpace {
    free: u64,
    total: u64,
}

/// Of the disk with this file or directory, if it exists.
// The types differ between systems.
#[allow(clippy::unnecessary_cast)]
fn disk_space(path: &Path) -> Option<DiskSpace> {
    let disk = nix::sys::statvfs::statvfs(path).ok()?;
    let bytes = |blocks: u64| blocks.saturating_mul(disk.fragment_size() as u64);
    Some(DiskSpace {
        free: bytes(disk.blocks_available() as u64),
        total: bytes(disk.blocks() as u64),
    })
}

/// The size of the disk cache if the config has none.
fn default_disk_cache(directory: &Path) -> u64 {
    // It can not exist yet. The disk is that of the first directory above it that does.
    let free = directory.ancestors().find_map(|path| {
        let path = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        Some(disk_space(path)?.free)
    });
    share_of_disk(free.unwrap_or(0), size_of_files(directory))
}

/// At most half of what the disk has for it, as the local log is on the same disk: if that is
/// full, no commit works. `cached` is what the cache has already, so that it does not get
/// smaller with each start.
fn share_of_disk(free: u64, cached: u64) -> u64 {
    (free.saturating_add(cached) / 2).clamp(LEAST_DISK_CACHE, MOST_DISK_CACHE)
}

/// Of all files in the directory, and in those in it. What cannot be read counts as nothing.
fn size_of_files(directory: &Path) -> u64 {
    let entries = std::fs::read_dir(directory).into_iter().flatten().flatten();
    let sizes = entries.map(|entry| match entry.metadata() {
        Ok(metadata) if metadata.is_dir() => size_of_files(&entry.path()),
        Ok(metadata) => metadata.len(),
        Err(_) => 0,
    });
    sizes.sum()
}

/// Where the objects of a database are, by the ID in its marker.
fn folder(name: &str, id: &str) -> String {
    match id.is_empty() {
        true => format!("{name}/"),
        false => format!("{name}/{id}/"),
    }
}

/// An ID of a database: 16 hexadecimal digits, which no folder of the store has as its name.
fn is_id(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Uploads the local log, and deletes what is no longer needed, until another server has the
/// database, or it is dropped: then `ended` has no sender any more.
fn look_after(served: &Served, owner: &Owner<Objects>, ended: &Receiver<()>) {
    let name = &served.name;
    let store = served.database.store().store();
    let mut reclaimed = Instant::now();
    let mut is_failing = false;
    loop {
        // Not `thread::park_timeout`: `block_on` wakes this thread too, and a wake that is left
        // over makes it return at once, so that it would ask S3 again and again.
        let wait = if is_failing { RETRY_AFTER } else { TICK };
        if ended.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
            return;
        }
        let result = block_on(async {
            store.flush_if_due().await?;
            // Only asks the first time.
            store.measure().await?;
            // One that is written to knows by itself. Another server that has started may not
            // have opened this one, so then only its own objects can tell.
            let is_idle = store.since_contact() >= OWNER_CHECK;
            if is_idle && !owner.is_newest(OWNER_CHECK).await {
                store.check_newest(OWNER_CHECK).await?;
            }
            if reclaimed.elapsed() >= RECLAIM_EVERY {
                reclaimed = Instant::now();
                store.reclaim().await?;
            }
            Ok::<_, Error>(())
        });
        if store.is_taken_over() {
            // Not opened again here, or two servers would take it from each other forever.
            eprintln!(
                "database {name:?}: another server has opened it, so this one no longer serves it"
            );
            return;
        }
        match &result {
            Ok(()) if is_failing => eprintln!("database {name:?}: storage works again"),
            Err(error) if !is_failing => eprintln!("database {name:?}: {error}"),
            _ => {}
        }
        is_failing = result.is_err();
        let mut problem = lock(&served.problem);
        *problem = result.err().map(|error| {
            let since = problem
                .take()
                .map_or_else(SystemTime::now, |(_, since)| since);
            (error.to_string(), since)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_disk_cache_leaves_half_of_the_disk() {
        const GB: u64 = 1 << 30;
        assert_eq!(share_of_disk(500 * GB, 0), 10 * GB);
        assert_eq!(share_of_disk(8 * GB, 0), 4 * GB);
        // The same after a restart, when the cache is full.
        assert_eq!(share_of_disk(4 * GB, 4 * GB), 4 * GB);
        assert_eq!(share_of_disk(0, 0), 128 << 20);
    }

    #[test]
    fn the_free_space_is_found_before_the_directory_exists() {
        let missing = std::env::temp_dir().join("visaldb-no-such-directory/data/cache");
        let sizes = LEAST_DISK_CACHE..=MOST_DISK_CACHE;
        assert!(sizes.contains(&default_disk_cache(&missing)));
        // That of the source has files, and those in directories count too.
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        assert!(size_of_files(&source) > size_of_files(&source.join("serve")));
        assert_eq!(size_of_files(&missing), 0);
    }
}
