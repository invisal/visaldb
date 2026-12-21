//! The databases of a server, and what they need while it runs.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use visaldb::{
    Database, Error,
    store::{Cache, DiskCache, Durability, LocalLog, Pool, S3Options, S3Store},
};
use visaldb_s3::S3Objects;

use super::tls::Tls;
use crate::{
    CACHE_BYTES, Failure, block_on,
    config::{Config, DatabaseConfig, Flush, Place, S3},
    open_file,
    password::Users,
    storage::Storage,
};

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
pub struct Served {
    pub name: String,
    pub database: Database<Store>,
    /// Without any, everyone may use it.
    pub users: Option<Arc<Users>>,
}

pub struct Server {
    databases: Vec<Served>,
    pub tls: Option<Tls>,
    /// Whether there is one database, which clients get whatever name they ask for.
    any_name: bool,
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
    fn new(databases: Vec<Served>, tls: Option<Tls>, any_name: bool) -> Self {
        Self {
            databases,
            tls,
            any_name,
            stopping: AtomicBool::new(false),
            running: AtomicUsize::new(0),
        }
    }

    /// Serves one file, without passwords.
    pub fn of_file(path: &Path) -> Result<Self, Failure> {
        let pool = Arc::new(Pool::new(CACHE_BYTES));
        let store = Storage::File(open_file(path)?);
        let served = Served {
            name: path.display().to_string(),
            database: Database::new(Cache::with_pool(store, &pool)),
            users: None,
        };
        Ok(Self::new(vec![served], None, true))
    }

    /// Opens all databases, and prints where each is.
    pub fn of_config(config: Config, tls: Option<Tls>) -> Result<Self, Failure> {
        let pool = Arc::new(Pool::new(config.memory_cache));
        let is_used = |each: &DatabaseConfig| matches!(each.place, Place::S3 { .. });
        let s3 = match &config.s3 {
            Some(s3) if config.databases.iter().any(is_used) => Some(SharedS3::connect(s3)?),
            _ => None,
        };
        let mut databases = Vec::new();
        for each in config.databases {
            let name = each.name;
            let failed = |error: &dyn std::fmt::Display| format!("database {name:?}: {error}");
            let store = match (&each.place, &s3) {
                (Place::File(path), _) => {
                    let store = open_file(path).map_err(|error| failed(&error))?;
                    println!("database {name:?}: {}", path.display());
                    Storage::File(store)
                }
                (Place::S3 { local, retention }, Some(s3)) => {
                    let store = s3.open(&name, local.as_ref(), *retention);
                    let store = store.map_err(|error| failed(&error))?;
                    println!("database {name:?}: {}", s3.address(&name));
                    Storage::S3(Box::new(store))
                }
                (Place::S3 { .. }, None) => return Err(failed(&"no \"s3\" in the config").into()),
            };
            databases.push(Served {
                database: Database::new(Cache::with_pool(store, &pool)),
                users: each.users.map(|users| Arc::new(Users::new(users))),
                name,
            });
        }
        Ok(Self::new(databases, tls, false))
    }

    pub fn find(&self, name: &str) -> Option<&Served> {
        let mut databases = self.databases.iter();
        databases.find(|each| self.any_name || each.name == name)
    }

    /// Before a statement. Returns `None` if the server is about to end.
    pub fn begin(&'static self) -> Option<Running> {
        // First this, so that `stop` either sees it, or is seen here.
        self.running.fetch_add(1, Ordering::SeqCst);
        let running = Running(self);
        (!self.stopping.load(Ordering::SeqCst)).then_some(running)
    }

    /// Starts a thread for each database that has something to do from time to time.
    pub fn look_after(&'static self) -> std::io::Result<()> {
        for served in &self.databases {
            if let Some(store) = served.database.store().store().s3() {
                let thread = thread::Builder::new().name(format!("care of {}", served.name));
                thread.spawn(move || look_after(&served.name, store))?;
            }
        }
        Ok(())
    }

    /// Refuses statements from now on, waits for those that run, and uploads what is only on
    /// the local disk, so that another machine can go on without losing anything.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let start = Instant::now();
        while self.running.load(Ordering::SeqCst) > 0 && start.elapsed() < PATIENCE {
            thread::sleep(Duration::from_millis(10));
        }
        thread::scope(|scope| {
            for served in &self.databases {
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

/// What the databases in S3 share.
struct SharedS3<'a> {
    config: &'a S3,
    objects: S3Objects,
    cache: DiskCache,
}

impl<'a> SharedS3<'a> {
    fn connect(config: &'a S3) -> Result<Self, Failure> {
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

    /// Creates the database if there is none.
    fn open(
        &self,
        name: &str,
        local: Option<&Flush>,
        retention: Duration,
    ) -> visaldb::Result<S3Store<S3Objects>> {
        let durability = match local {
            None => Durability::S3,
            Some(flush) => Durability::Local(LocalLog {
                directory: self.config.local_path.join("log"),
                flush_interval: flush.interval,
                flush_size: flush.size,
            }),
        };
        let options = S3Options {
            retention,
            disk_cache: Some(self.cache.clone()),
            durability,
            ..S3Options::default()
        };
        let objects = self.objects.within(&format!("{name}/"));
        block_on(S3Store::open_with(objects, options))
    }
}

/// Uploads the local log, and deletes what is no longer needed, until another server has the
/// database.
fn look_after(name: &str, store: &S3Store<S3Objects>) {
    let mut reclaimed = Instant::now();
    let mut is_failing = false;
    loop {
        thread::sleep(if is_failing { RETRY_AFTER } else { TICK });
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
