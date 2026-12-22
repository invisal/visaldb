//! The databases of a server, and what they need while it runs.
//!
//! Which databases there are is not in the config. The server finds them where its config
//! says they are, a directory or a bucket, and CREATE DATABASE and DROP DATABASE change them
//! while it runs.

use std::{
    collections::BTreeMap,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use visaldb::{
    Database, Error,
    store::{Cache, DiskCache, Durability, LocalLog, ObjectStore, Pool, Put, S3Options, S3Store},
};
use visaldb_s3::S3Objects;

use super::tls::Tls;
use crate::{
    CACHE_BYTES, Failure, block_on,
    config::{Config, NAME_RULE, Place, S3, is_name},
    open_file,
    password::Users,
    storage::Storage,
};

/// The database that a server makes when its storage has none, so that clients have one to
/// connect to, as in PostgreSQL.
pub const FIRST_DATABASE: &str = "postgres";

/// In S3, an empty object here for each database, so that finding them is one short list.
/// A database name has no dot, so this is never where a database is.
const MARKERS: &str = ".databases/";

/// How often a database in S3 is looked after.
const TICK: Duration = Duration::from_secs(1);

/// How long a database without writes can be read here after another server took it. Each
/// time, this is one request.
const OWNER_CHECK: Duration = Duration::from_secs(10);

const RECLAIM_EVERY: Duration = Duration::from_secs(5 * 60);

/// After an error, such as when S3 does not answer.
const RETRY_AFTER: Duration = Duration::from_secs(10);

/// How long the end of the server waits for statements that run.
const PATIENCE: Duration = Duration::from_secs(10);

pub type Store = Cache<Storage>;

/// A database that clients can use.
///
/// It lives until the server ends, also after DROP DATABASE: sessions hold on to it without
/// counting references. What it keeps open of a dropped database is small, such as a file
/// that is deleted already.
pub struct Served {
    pub name: String,
    pub database: Database<Store>,
    /// How many sessions use it. It cannot be dropped while any do.
    sessions: AtomicUsize,
    /// The thread that looks after it, and what ends that thread once it is dropped.
    care: Mutex<Option<(JoinHandle<()>, Sender<()>)>>,
}

/// That a session uses a database, until it is dropped.
pub struct Attached(pub &'static Served);

impl Drop for Attached {
    fn drop(&mut self) {
        self.0.sessions.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Why CREATE DATABASE or DROP DATABASE did not work: the code of PostgreSQL, and the reason.
pub struct Refusal(pub &'static str, pub String);

/// Where the databases are.
enum Home {
    /// One file, which clients get whatever name they ask for.
    File,
    Files(PathBuf),
    S3(Box<SharedS3>),
}

pub struct Server {
    databases: RwLock<BTreeMap<String, &'static Served>>,
    home: Home,
    pool: Arc<Pool>,
    /// Without any, everyone may use every database.
    pub users: Option<Arc<Users>>,
    pub tls: Option<Tls>,
    /// One CREATE or DROP DATABASE at a time.
    changing: Mutex<()>,
    stopping: AtomicBool,
    /// How many statements run now.
    running: AtomicUsize,
}

/// Counts as a statement that runs until it is dropped.
pub struct Running(&'static Server);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Server {
    fn new(home: Home, pool: Arc<Pool>, users: Option<Arc<Users>>, tls: Option<Tls>) -> Self {
        Self {
            databases: RwLock::default(),
            home,
            pool,
            users,
            tls,
            changing: Mutex::default(),
            stopping: AtomicBool::new(false),
            running: AtomicUsize::new(0),
        }
    }

    /// Serves one file, without passwords.
    pub fn of_file(path: &Path) -> Result<Self, Failure> {
        let pool = Arc::new(Pool::new(CACHE_BYTES));
        let store = Storage::File(open_file(path)?);
        let server = Self::new(Home::File, pool, None, None);
        server.add(path.display().to_string(), store);
        Ok(server)
    }

    /// Opens all databases, and prints where each is. Makes the first if there are none.
    pub fn of_config(config: Config, tls: Option<Tls>) -> Result<Self, Failure> {
        let pool = Arc::new(Pool::new(config.memory_cache));
        let home = match config.place {
            Place::Files(directory) => {
                fs::create_dir_all(&directory)
                    .map_err(|error| format!("cannot use {}: {error}", directory.display()))?;
                Home::Files(directory)
            }
            Place::S3(s3) => Home::S3(Box::new(SharedS3::connect(s3)?)),
        };
        let users = config.users.map(|users| Arc::new(Users::new(users)));
        let server = Self::new(home, pool, users, tls);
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
        let mut names = match &self.home {
            Home::File => Vec::new(),
            Home::Files(directory) => {
                let show = directory.display();
                let entries = fs::read_dir(directory);
                let entries = entries.map_err(|error| format!("cannot read {show}: {error}"))?;
                let mut names = Vec::new();
                for entry in entries {
                    let entry = entry.map_err(|error| format!("cannot read {show}: {error}"))?;
                    let file = entry.file_name().to_string_lossy().into_owned();
                    if let Some(name) = file.strip_suffix(".db").filter(|name| is_name(name)) {
                        names.push(name.to_owned());
                    }
                }
                names
            }
            Home::S3(s3) => s3.find_all()?,
        };
        names.sort();
        Ok(names)
    }

    /// Opens a database that is in storage, or creates it there.
    fn open(&self, name: &str) -> Result<&'static Served, Failure> {
        let store = match &self.home {
            Home::File => unreachable!("a server of one file opens no other"),
            Home::Files(directory) => {
                let path = directory.join(format!("{name}.db"));
                let store = open_file(&path)?;
                say(&format!("database {name:?}: {}", path.display()));
                Storage::File(store)
            }
            Home::S3(s3) => {
                let store = s3.open(name)?;
                say(&format!("database {name:?}: {}", s3.address(name)));
                Storage::S3(Box::new(store))
            }
        };
        Ok(self.add(name.to_owned(), store))
    }

    fn add(&self, name: String, store: Storage) -> &'static Served {
        let served: &'static _ = Box::leak(Box::new(Served {
            database: Database::new(Cache::with_pool(store, &self.pool)),
            name: name.clone(),
            sessions: AtomicUsize::new(0),
            care: Mutex::default(),
        }));
        start_care(served);
        write(&self.databases).insert(name, served);
        served
    }

    /// Where the databases are: `file` for a server of one file, `files` or `s3`. Only those in
    /// S3 can go back in time.
    pub fn storage(&self) -> &'static str {
        match self.home {
            Home::File => "file",
            Home::Files(_) => "files",
            Home::S3(_) => "s3",
        }
    }

    /// How far back a database can go, for those in S3.
    pub fn retention(&self) -> Option<Duration> {
        match &self.home {
            Home::S3(s3) => Some(s3.config.retention),
            _ => None,
        }
    }

    /// The names of the databases, in order, and how many sessions use each.
    pub fn databases(&self) -> Vec<(String, usize)> {
        let databases = read(&self.databases);
        let sessions = |served: &Served| served.sessions.load(Ordering::SeqCst);
        databases
            .iter()
            .map(|(name, served)| (name.clone(), sessions(served)))
            .collect()
    }

    /// The database with this name, which cannot be dropped until the result is.
    pub fn attach(&self, name: &str) -> Option<Attached> {
        // Counted while the lock keeps others from dropping it.
        let databases = read(&self.databases);
        let served = match self.home {
            Home::File => databases.values().next().copied(),
            _ => databases.get(name).copied(),
        }?;
        served.sessions.fetch_add(1, Ordering::SeqCst);
        Some(Attached(served))
    }

    pub fn create(&self, name: &str) -> Result<(), Refusal> {
        let _changing = lock(&self.changing);
        if !is_name(name) {
            return Err(Refusal("42602", NAME_RULE.to_owned()));
        }
        self.check_changeable()?;
        let exists = || Refusal("42P04", format!("database {name:?} already exists"));
        if read(&self.databases).contains_key(name) {
            return Err(exists());
        }
        let failed = |error: &dyn std::fmt::Display| {
            Refusal("58030", format!("cannot create database {name:?}: {error}"))
        };
        match &self.home {
            Home::File => unreachable!("was checked above"),
            Home::Files(directory) => {
                // A file that was not there when the server started.
                if directory.join(format!("{name}.db")).exists() {
                    return Err(exists());
                }
            }
            Home::S3(s3) => {
                // Another server can have created it since this one looked.
                if !s3.make_room(name).map_err(|error| failed(&error))? {
                    return Err(exists());
                }
            }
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
        let removed = match &self.home {
            Home::File => unreachable!("was checked above"),
            Home::Files(directory) => {
                fs::remove_file(directory.join(format!("{name}.db"))).map_err(Error::Io)
            }
            Home::S3(s3) => s3.remove(name),
        };
        if let Err(error) = removed {
            // Still there, so it can still be used, and dropped again.
            start_care(served);
            write(&self.databases).insert(name.to_owned(), served);
            let reason = format!("cannot drop database {name:?}: {error}");
            return Err(Refusal("58030", reason));
        }
        Ok(())
    }

    /// Fails if databases cannot be created or dropped here.
    fn check_changeable(&self) -> Result<(), Refusal> {
        if matches!(self.home, Home::File) {
            let reason = "this server has one file, and no others: use a config with \"files\" \
                          or \"s3\" for several databases";
            return Err(Refusal("0A000", reason.to_owned()));
        }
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

    /// Refuses statements from now on, waits for those that run, and uploads what is only on
    /// the local disk, so that another machine can go on without losing anything.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let start = Instant::now();
        while self.running.load(Ordering::SeqCst) > 0 && start.elapsed() < PATIENCE {
            thread::sleep(Duration::from_millis(10));
        }
        let databases: Vec<_> = read(&self.databases).values().copied().collect();
        thread::scope(|scope| {
            for served in databases {
                let Some(store) = served.database.store().store().s3() else {
                    continue;
                };
                scope.spawn(move || match block_on(store.flush()) {
                    Ok(_) | Err(Error::TakenOver) => {}
                    Err(error) => eprintln!(
                        "database {:?}: the newest commits are not in S3, only in the log on this \
                         computer: {error}",
                        served.name
                    ),
                });
            }
        });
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

/// Starts the thread that looks after a database in S3.
fn start_care(served: &'static Served) {
    if served.database.store().store().s3().is_none() {
        return;
    }
    let thread = thread::Builder::new().name(format!("care of {}", served.name));
    let (end, ended) = mpsc::channel();
    match thread.spawn(move || look_after(served, &ended)) {
        Ok(care) => *lock(&served.care) = Some((care, end)),
        Err(error) => eprintln!(
            "database {:?}: cannot start what uploads the local log and deletes old segments: \
             {error}",
            served.name
        ),
    }
}

/// What the databases in S3 share.
struct SharedS3 {
    config: S3,
    objects: S3Objects,
    cache: DiskCache,
}

impl SharedS3 {
    fn connect(config: S3) -> Result<Self, Failure> {
        let cache = config.local_path.join("cache");
        let cache = DiskCache::open(&cache, config.disk_cache)
            .map_err(|error| format!("cannot use {}: {error}", cache.display()))?;
        let objects = block_on(S3Objects::connect(config.options.clone()))?;
        Ok(Self {
            config,
            objects,
            cache,
        })
    }

    fn address(&self, name: &str) -> String {
        let options = &self.config.options;
        format!("s3://{}/{}{name}", options.bucket, options.prefix)
    }

    fn find_all(&self) -> visaldb::Result<Vec<String>> {
        let keys = block_on(self.objects.list(MARKERS, None))?;
        let names = keys.iter().filter_map(|key| key.strip_prefix(MARKERS));
        Ok(names
            .filter(|name| is_name(name))
            .map(str::to_owned)
            .collect())
    }

    /// Opens a database, or creates it if there is none.
    fn open(&self, name: &str) -> visaldb::Result<S3Store<S3Objects>> {
        let durability = Durability::Local(LocalLog {
            directory: self.config.local_path.join("log"),
            flush_interval: self.config.flush.interval,
            flush_size: self.config.flush.size,
        });
        let options = S3Options {
            retention: self.config.retention,
            disk_cache: Some(self.cache.clone()),
            durability,
            ..S3Options::default()
        };
        let id = self.id(name)?.ok_or_else(|| {
            visaldb::Error::InvalidSetting(format!("database {name:?} was dropped meanwhile"))
        })?;
        block_on(S3Store::open_with(self.of(name, &id), options))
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
    fn of(&self, name: &str, id: &str) -> S3Objects {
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
                 still in S3: {error}"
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
                keys.retain(|key| key.starts_with("segment/") || key.starts_with("checkpoint/"));
            }
            objects.delete(&keys).await
        });
        if let Err(error) = deleted {
            eprintln!(
                "database {name:?}: dropped, but some of its objects are still in S3 until a \
                 database with this name is created: {error}"
            );
        }
        Ok(())
    }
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
fn look_after(served: &Served, ended: &Receiver<()>) {
    let name = &served.name;
    let store = served
        .database
        .store()
        .store()
        .s3()
        .expect("a database in S3");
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
            store.check_newest(OWNER_CHECK).await?;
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
            Ok(()) if is_failing => eprintln!("database {name:?}: S3 works again"),
            Err(error) if !is_failing => eprintln!("database {name:?}: {error}"),
            _ => {}
        }
        is_failing = result.is_err();
    }
}
