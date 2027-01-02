//! What a server needs to know before it can start: where its databases are, and where it
//! listens. A file says it, or the command line, which only needs a directory.
//!
//! What can change while the server runs is not here but with the databases: which there are,
//! and the users. The file can have users too, which only it can change. The sizes of the
//! caches and the flush interval are the exception: they are of this server and not of the
//! databases. When the admin pages change one, the server writes it into a file of its own in
//! its directory, which counts over the config. The server never writes the config.
//!
//! Every mistake is reported, not only the first, and before anything is opened. A key that
//! is not known is a mistake too, so nothing in the file is ignored.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fmt::Display,
    fs,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Map, Value};
use visaldb::store::{LocalLog, MIN_RETENTION, S3Options};

use crate::{
    Failure,
    password::Verifier,
    serve::{DEFAULT_PORT, TlsFiles},
};

const MEMORY_CACHE: u64 = 256 << 20;

/// Where the admin pages are when the config does not say.
pub const ADMIN_PORT: u16 = 5480;

/// Longest name of a database, as in PostgreSQL.
const MAX_NAME: usize = 63;

#[derive(Debug)]
pub struct Config {
    pub listen: SocketAddr,
    pub tls: Option<TlsFiles>,
    /// Other computers may connect without TLS.
    pub allow_no_tls: bool,
    pub memory_cache: usize,
    /// How many bytes of rows one statement can keep in memory before it fails.
    pub statement_memory: u64,
    pub place: Place,
    /// Other computers can connect, and nothing says that they may without TLS. So without
    /// `tls`, the server makes a certificate itself.
    pub needs_certificate: bool,
    /// Those that only the config changes. Others are with the databases.
    pub users: Option<HashMap<String, Verifier>>,
    /// Other computers can connect, and nothing says that they may without a password. So
    /// without any users, the server makes the first one.
    pub needs_user: bool,
    /// The admin pages, in a browser. `None` with `"admin": false`.
    pub admin: Option<Admin>,
}

/// The admin pages. They have the users and the TLS of the server.
#[derive(Debug, PartialEq)]
pub struct Admin {
    pub listen: SocketAddr,
    /// Not in the config. Another program may have the port, and then the server starts
    /// without the pages rather than not at all.
    pub is_default: bool,
}

impl Default for Admin {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from((Ipv4Addr::LOCALHOST, ADMIN_PORT)),
            is_default: true,
        }
    }
}

/// Where all databases of the server are. Which ones there are is not in the config: the
/// server finds them there, and CREATE DATABASE adds one.
#[derive(Debug)]
pub enum Place {
    /// A directory on this computer.
    Files(Files),
    S3(S3),
}

/// A directory, with the databases kept as in S3.
#[derive(Debug)]
pub struct Files {
    pub path: PathBuf,
    /// When to write the log of a database into a segment. A commit is safe once it is in the
    /// log, and a restore finds what is in segments.
    pub flush: Flush,
    /// How far back a database can go.
    pub retention: Duration,
}

/// A bucket, and how the databases in it are kept.
#[derive(Debug)]
pub struct S3 {
    pub options: visaldb_s3::Options,
    /// Has the log of commits that are not in S3 yet, and the disk cache.
    pub local_path: PathBuf,
    /// `None` if the config does not say: then it depends on the free space.
    pub disk_cache: Option<u64>,
    /// When to flush the log into S3. A commit is safe once it is in the log.
    pub flush: Flush,
    /// How far back a database can go.
    pub retention: Duration,
}

#[derive(Debug, PartialEq)]
pub struct Flush {
    pub interval: Duration,
    pub size: u64,
    /// See `LocalLog::flush_limit`.
    pub limit: u64,
}

impl Flush {
    fn of(interval: Duration, size: u64) -> Self {
        let limit = size.saturating_mul(FLUSH_LIMIT);
        Self {
            interval,
            size,
            limit,
        }
    }
}

/// Without `flush_limit`, it is this many times `flush_size`: 256 MB for 16 MB. So one flush
/// is never much more than that, and a flush of the usual size is far below it.
const FLUSH_LIMIT: u64 = 16;

/// Whether a database can have this name. It is part of a path, or of the keys in S3.
pub fn is_name(name: &str) -> bool {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    !name.is_empty() && name.len() <= MAX_NAME && name.chars().all(is_plain)
}

/// Why a name cannot be one of a database.
pub const NAME_RULE: &str =
    "a database name can only have letters, digits, _ and -, and at most 63 of them";

/// What the command line can say about a server without a config.
#[derive(Debug, Default)]
pub struct Options {
    pub listen: Option<String>,
    pub admin_listen: Option<String>,
    pub allow_no_tls: bool,
}

/// For a server whose databases are in a directory, with the defaults for everything else.
pub fn of_directory(path: &Path, options: Options) -> Result<Config, Failure> {
    let read = |option: &str, text: Option<String>| -> Result<_, Failure> {
        let Some(text) = text else {
            return Ok(None);
        };
        let reason = || format!("{option} needs an address such as 0.0.0.0:5432, not {text:?}");
        Ok(Some(address(&text).ok_or_else(reason)?))
    };
    let listen = read("--listen", options.listen)?;
    let listen = listen.unwrap_or(SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PORT)));
    let admin = read("--admin-listen", options.admin_listen)?;
    let admin = admin.map_or_else(Admin::default, |listen| Admin {
        listen,
        is_default: false,
    });
    if admin.listen == listen && listen.port() != 0 {
        return Err(format!("the admin pages cannot be at {listen} too, as the server is").into());
    }
    let is_exposed = [listen, admin.listen]
        .iter()
        .any(|at| !at.ip().is_loopback());
    let defaults = LocalLog::new("");
    Ok(Config {
        listen,
        tls: None,
        allow_no_tls: options.allow_no_tls,
        needs_certificate: is_exposed && !options.allow_no_tls,
        memory_cache: MEMORY_CACHE as usize,
        statement_memory: visaldb::STATEMENT_MEMORY,
        place: Place::Files(Files {
            path: path.to_owned(),
            flush: Flush::of(defaults.flush_interval, defaults.flush_size),
            retention: S3Options::default().retention,
        }),
        users: None,
        needs_user: is_exposed,
        admin: Some(admin),
    })
}

/// Whether the file is a config, and not a database.
pub fn is_config(path: &Path) -> bool {
    let mut start = Vec::new();
    let file = fs::File::open(path);
    file.is_ok_and(|file| file.take(4096).read_to_end(&mut start).is_ok())
        && start.trim_ascii_start().starts_with(b"{")
}

pub fn read(path: &Path) -> Result<Config, Failure> {
    let show = path.display();
    let text = fs::read_to_string(path).map_err(|error| format!("cannot read {show}: {error}"))?;
    // Paths in the config start where the config is, wherever the server is started.
    let directory = path.parent().unwrap_or(Path::new(""));
    let config = parse(&text, directory).map_err(|errors| {
        let lines = errors.iter().map(|error| format!("{show}: {error}"));
        lines.collect::<Vec<_>>().join("\n")
    })?;
    Ok(config)
}

/// What the server can change while it runs. It keeps them in a file of its own, beside the
/// databases, and never writes the config: that may be read-only, as a file that Docker mounts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Setting {
    MemoryCache,
    /// Only with S3.
    DiskCache,
    FlushInterval,
}

impl Setting {
    const ALL: [Self; 3] = [Self::MemoryCache, Self::DiskCache, Self::FlushInterval];

    /// As the file and the admin pages call it.
    pub fn name(self) -> &'static str {
        match self {
            Self::MemoryCache => "memory_cache",
            Self::DiskCache => "disk_cache",
            Self::FlushInterval => "flush_interval",
        }
    }

    pub fn of_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|setting| setting.name() == name)
    }

    /// What a text such as `1GB` or `30s` says for it, in bytes or seconds.
    pub fn read(self, text: &str) -> Option<u64> {
        match self {
            Self::MemoryCache | Self::DiskCache => size(text),
            Self::FlushInterval => duration(text).map(|interval| interval.as_secs()),
        }
    }

    /// The text for so many bytes or seconds, such as `1GB` or `30s`.
    fn show(self, value: u64) -> String {
        let units = match self {
            Self::MemoryCache | Self::DiskCache => &SIZES[..],
            Self::FlushInterval => &DURATIONS[..],
        };
        let whole = units.iter().rev().find(|(_, factor)| value.is_multiple_of(*factor));
        whole.map_or_else(
            || value.to_string(),
            |(unit, factor)| format!("{}{unit}", value / factor),
        )
    }

    /// What the config has for it, in bytes or seconds.
    fn of(self, config: &Config) -> Option<u64> {
        match (self, &config.place) {
            (Self::MemoryCache, _) => Some(config.memory_cache as u64),
            (Self::DiskCache, Place::S3(s3)) => s3.disk_cache,
            (Self::DiskCache, Place::Files(_)) => None,
            (Self::FlushInterval, Place::S3(s3)) => Some(s3.flush.interval.as_secs()),
            (Self::FlushInterval, Place::Files(files)) => Some(files.flush.interval.as_secs()),
        }
    }

    fn put(self, config: &mut Config, value: u64) {
        match (self, &mut config.place) {
            (Self::MemoryCache, _) => {
                config.memory_cache = usize::try_from(value).unwrap_or(usize::MAX);
            }
            (Self::DiskCache, Place::S3(s3)) => s3.disk_cache = Some(value),
            (Self::DiskCache, Place::Files(_)) => {}
            (Self::FlushInterval, Place::S3(s3)) => s3.flush.interval = Duration::from_secs(value),
            (Self::FlushInterval, Place::Files(files)) => {
                files.flush.interval = Duration::from_secs(value);
            }
        }
    }
}

/// The file with the settings that the server changed, in its directory: that of the databases,
/// or `local_path` with S3. There, what starts with a dot is the server's. It is never in S3:
/// the settings are of this computer.
pub const LOCAL: &str = ".settings.json";

/// The settings that were changed while the server ran. They count over the config, so that the
/// server only writes where it writes anyway, and a change is the same after a restart also
/// without a config.
#[derive(Debug)]
pub struct Local {
    file: PathBuf,
    /// For each of `Setting::ALL`, what the config says. It counts again once the file no
    /// longer has the setting.
    config: [Option<u64>; 3],
    /// For each, what the file says, such as `1GB`.
    texts: [Option<String>; 3],
}

impl Local {
    /// Reads the file, and changes the config to what it says. Without the file, nothing was
    /// changed. Says each setting that is not as the config has it, as someone who changes the
    /// config would else not see why that does nothing.
    pub fn load(config: &mut Config) -> Result<Self, Failure> {
        let directory = match &config.place {
            Place::Files(files) => &files.path,
            Place::S3(s3) => &s3.local_path,
        };
        let mut local = Self {
            file: directory.join(LOCAL),
            config: Setting::ALL.map(|setting| setting.of(config)),
            texts: Default::default(),
        };
        let show = local.file.display().to_string();
        let text = match fs::read_to_string(&local.file) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(local),
            Err(error) => return Err(format!("cannot read {show}: {error}").into()),
        };
        let found = read_local(&text, matches!(config.place, Place::S3(_))).map_err(|errors| {
            let lines = errors.iter().map(|error| format!("{show}: {error}"));
            lines.collect::<Vec<_>>().join("\n")
        })?;
        for (setting, text, value) in found {
            let without = local.config[setting as usize];
            let without = without.map_or_else(
                || "the config does not say".to_owned(),
                |value| format!("{} without it", setting.show(value)),
            );
            println!("{}: {text}, from {show} ({without})", setting.name());
            setting.put(config, value);
            local.texts[setting as usize] = Some(text);
        }
        Ok(local)
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Whether the file has the setting, so that the config does not count for it.
    pub fn has(&self, setting: Setting) -> bool {
        self.texts[setting as usize].is_some()
    }

    /// What the config says for it, in bytes or seconds. `None` if it does not.
    pub fn of_config(&self, setting: Setting) -> Option<u64> {
        self.config[setting as usize]
    }

    /// Writes the file with this text for the setting, such as `1GB` or `30s`, or without the
    /// setting, so that the config counts again. The file is replaced and never written into,
    /// so a crash leaves the old one or the new one.
    pub fn save(&mut self, setting: Setting, text: Option<&str>) -> Result<(), String> {
        let mut texts = self.texts.clone();
        texts[setting as usize] = text.map(str::to_owned);
        let mut json = Map::new();
        for (setting, text) in Setting::ALL.iter().zip(&texts) {
            if let Some(text) = text {
                json.insert(setting.name().to_owned(), Value::from(text.as_str()));
            }
        }
        replace(&self.file, &format!("{:#}\n", Value::Object(json)))
            .map_err(|error| format!("cannot change {}: {error}", self.file.display()))?;
        self.texts = texts;
        Ok(())
    }
}

/// The settings of the file with their values, or every mistake in it.
fn read_local(text: &str, has_disk_cache: bool) -> Result<Vec<(Setting, String, u64)>, Vec<String>> {
    let json: Map<String, Value> =
        serde_json::from_str(text).map_err(|error| vec![error.to_string()])?;
    let mut found = Vec::new();
    let mut errors = Vec::new();
    for (key, value) in &json {
        let Some(setting) = Setting::of_name(key) else {
            errors.push(format!("unknown key {key:?}"));
            continue;
        };
        let example = match setting {
            Setting::FlushInterval => "10s",
            Setting::MemoryCache | Setting::DiskCache => "256MB",
        };
        let read = value.as_str().and_then(|text| Some((text, setting.read(text)?)));
        match read {
            _ if setting == Setting::DiskCache && !has_disk_cache => errors.push(format!(
                "{key:?}: there is no disk cache, as the databases are in a directory"
            )),
            Some((text, value)) => found.push((setting, text.to_owned(), value)),
            None => errors.push(format!("{key:?} must look like {example:?}, not {value}")),
        }
    }
    if errors.is_empty() { Ok(found) } else { Err(errors) }
}

/// Replaces a file by one with this text, or makes it.
fn replace(path: &Path, text: &str) -> io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".tmp");
    let temporary = path.with_file_name(name);
    let write = || {
        // One that a crash left.
        let _ = fs::remove_file(&temporary);
        let mut file = fs::File::create_new(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        // Else a crash could bring the old file back, with the old setting.
        #[cfg(unix)]
        fs::File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()?;
        Ok(())
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

fn parse(text: &str, directory: &Path) -> Result<Config, Vec<String>> {
    let json: Value = serde_json::from_str(text).map_err(|error| vec![error.to_string()])?;
    let errors = Errors::default();
    let config = read_config(&json, directory, &errors);
    match config {
        Some(config) if errors.0.borrow().is_empty() => Ok(config),
        _ => Err(errors.0.into_inner()),
    }
}

/// The mistakes found so far. Whoever adds one goes on with any value.
#[derive(Default)]
struct Errors(RefCell<Vec<String>>);

impl Errors {
    fn add(&self, at: &str, reason: impl Display) {
        let separator = if at.is_empty() { "" } else { ": " };
        let error = format!("{at}{separator}{reason}");
        self.0.borrow_mut().push(error);
    }
}

/// An object of the file, which knows which of its keys were asked for.
struct Object<'a> {
    at: String,
    values: &'a Map<String, Value>,
    known: RefCell<HashSet<&'static str>>,
    errors: &'a Errors,
}

impl<'a> Object<'a> {
    fn new(value: &'a Value, at: impl Into<String>, errors: &'a Errors) -> Option<Self> {
        let at = at.into();
        let Some(values) = value.as_object() else {
            errors.add(&at, "must be an object: { ... }");
            return None;
        };
        let known = RefCell::default();
        Some(Self {
            at,
            values,
            known,
            errors,
        })
    }

    fn fail(&self, reason: impl Display) {
        self.errors.add(&self.at, reason);
    }

    fn get(&self, key: &'static str) -> Option<&'a Value> {
        self.known.borrow_mut().insert(key);
        self.values.get(key)
    }

    fn text(&self, key: &'static str) -> Option<&'a str> {
        let value = self.get(key)?;
        let text = value.as_str().filter(|text| !text.is_empty());
        if text.is_none() {
            self.fail(format!("{key:?} must be a text that is not empty"));
        }
        text
    }

    fn needed_text(&self, key: &'static str) -> Option<&'a str> {
        let text = self.text(key);
        if !self.has(key) {
            self.fail(format!("{key:?} is missing"));
        }
        text
    }

    /// A text that `read` understands. `example` says what it looks like.
    fn parsed<T>(
        &self,
        key: &'static str,
        example: &str,
        read: impl Fn(&str) -> Option<T>,
    ) -> Option<T> {
        let value = self.get(key)?;
        let parsed = value.as_str().and_then(read);
        if parsed.is_none() {
            self.fail(format!("{key:?} must look like {example}, not {value}"));
        }
        parsed
    }

    /// Without it, `false`.
    fn flag(&self, key: &'static str) -> bool {
        let value = self.get(key);
        let flag = value.map_or(Some(false), Value::as_bool);
        if flag.is_none() {
            self.fail(format!("{key:?} must be true or false"));
        }
        // After a mistake, others that only follow from it do not help.
        flag.unwrap_or(true)
    }

    fn list(&self, key: &'static str) -> Option<&'a Vec<Value>> {
        let value = self.get(key)?;
        let list = value.as_array().filter(|list| !list.is_empty());
        if list.is_none() {
            self.fail(format!("{key:?} must be a list that is not empty"));
        }
        list
    }

    fn object(&self, key: &'static str) -> Option<Object<'a>> {
        let at = match self.at.as_str() {
            "" => key.to_owned(),
            at => format!("{at}: {key}"),
        };
        Object::new(self.get(key)?, at, self.errors)
    }

    fn has(&self, key: &'static str) -> bool {
        self.get(key).is_some()
    }

    /// After all known keys were asked for.
    fn finish(&self) {
        for key in self.values.keys() {
            if !self.known.borrow().contains(key.as_str()) {
                self.fail(format!("unknown key {key:?}"));
            }
        }
    }
}

fn read_config(json: &Value, directory: &Path, errors: &Errors) -> Option<Config> {
    let object = Object::new(json, "", errors)?;
    let listen = object.parsed("listen", "\"127.0.0.1:5432\"", address);
    let listen = listen.unwrap_or(SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PORT)));
    let admin = read_admin(&object, listen);
    // Whether other computers can connect to any. The pages ask for the same users and send
    // the same data, so they need what the server needs.
    let others = [Some(listen), admin.as_ref().map(|admin| admin.listen)];
    let exposed = others
        .into_iter()
        .flatten()
        .find(|at| !at.ip().is_loopback());
    let tls = object.object("tls").map(|tls| read_tls(&tls, directory));
    let allow_no_tls = object.flag("dangerous_allow_no_tls");
    let needs_certificate = exposed.is_some() && !object.has("tls") && !allow_no_tls;
    let memory_cache = object.parsed("memory_cache", "\"256MB\"", size);
    let statement_memory = object.parsed("statement_memory", "\"1GB\"", size);
    let place = match (object.has("files"), object.object("s3")) {
        (true, None) => read_files(&object, directory).map(Place::Files),
        (false, Some(s3)) => read_s3(&s3, directory).map(Place::S3),
        (true, Some(_)) => {
            object.fail("it can have \"files\" or \"s3\", not both");
            None
        }
        (false, None) => {
            if !object.has("s3") {
                object.fail("it needs \"files\": a directory for the databases, or \"s3\"");
            }
            None
        }
    };
    if object.has("databases") {
        object.fail(
            "\"databases\" are no longer in the config: the server finds them in \"files\" or \
             \"s3\", and CREATE DATABASE adds one",
        );
    }
    let users = read_users(&object);
    let is_open = object.flag("dangerous_allow_no_password");
    let needs_user = exposed.is_some() && !is_open;
    object.finish();
    Some(Config {
        listen,
        tls: tls.flatten(),
        allow_no_tls,
        needs_certificate,
        memory_cache: memory_cache.unwrap_or(MEMORY_CACHE) as usize,
        statement_memory: statement_memory.unwrap_or(visaldb::STATEMENT_MEMORY),
        place: place?,
        users,
        needs_user,
        admin,
    })
}

fn address(text: &str) -> Option<SocketAddr> {
    text.replace("localhost:", "127.0.0.1:").parse().ok()
}

/// On by default, only for this computer.
fn read_admin(object: &Object, listen: SocketAddr) -> Option<Admin> {
    let admin = match object.get("admin") {
        None | Some(Value::Bool(true)) => Admin::default(),
        Some(Value::Bool(false)) => return None,
        Some(Value::Object(_)) => {
            let settings = object.object("admin")?;
            let chosen = settings.parsed("listen", "\"127.0.0.1:5480\"", address);
            settings.finish();
            Admin {
                listen: chosen.unwrap_or(Admin::default().listen),
                is_default: false,
            }
        }
        Some(other) => {
            object.fail(format!(
                "\"admin\" must be true, false or {{ \"listen\": \"127.0.0.1:5480\" }}, not {other}"
            ));
            return None;
        }
    };
    if admin.listen == listen && listen.port() != 0 {
        object.fail(format!(
            "\"admin\" cannot listen on {listen} too, as the server does"
        ));
    }
    Some(admin)
}

fn read_tls(object: &Object, directory: &Path) -> Option<TlsFiles> {
    let (certificate, key) = (object.needed_text("cert"), object.needed_text("key"));
    object.finish();
    Some(TlsFiles {
        certificate: directory.join(certificate?),
        key: directory.join(key?),
    })
}

/// A path, or `{ "path": ..., "retention": "7d", "flush_interval": "10s", ... }`.
fn read_files(object: &Object, directory: &Path) -> Option<Files> {
    let defaults = LocalLog::new("");
    let mut flush = Flush::of(defaults.flush_interval, defaults.flush_size);
    let (path, retention) = match object.get("files") {
        Some(Value::Object(_)) => {
            let files = object.object("files")?;
            let path = files.needed_text("path");
            let retention = read_retention(&files);
            flush = read_flush(&files);
            files.finish();
            (path, retention)
        }
        _ => (object.text("files"), Some(S3Options::default().retention)),
    };
    Some(Files {
        path: directory.join(path?),
        flush,
        retention: retention?,
    })
}

fn read_flush(object: &Object) -> Flush {
    let defaults = LocalLog::new("");
    let interval = object.parsed("flush_interval", "\"10s\"", duration);
    let size = object.parsed("flush_size", "\"16MB\"", size);
    let limit = object.parsed("flush_limit", "\"256MB\"", self::size);
    let mut flush = Flush::of(
        interval.unwrap_or(defaults.flush_interval),
        size.unwrap_or(defaults.flush_size),
    );
    if let Some(limit) = limit {
        if limit < flush.size {
            // Or every commit would wait for a flush.
            object.fail("\"flush_limit\" must be at least \"flush_size\"");
        }
        flush.limit = limit;
    }
    flush
}

/// How long the history of a database is kept, or `None` after a mistake.
fn read_retention(object: &Object) -> Option<Duration> {
    match object.parsed("retention", "\"7d\"", duration) {
        Some(chosen) if chosen < MIN_RETENTION => {
            object.fail("\"retention\" must be at least 5m");
            None
        }
        Some(chosen) => Some(chosen),
        None if object.has("retention") => None,
        None => Some(S3Options::default().retention),
    }
}

fn read_s3(object: &Object, directory: &Path) -> Option<S3> {
    let bucket = object.needed_text("bucket");
    let local_path = object.needed_text("local_path");
    let text = |key| object.text(key).map(str::to_owned);
    let mut prefix = text("prefix").unwrap_or_default();
    if !prefix.is_empty() && !prefix.ends_with('/') {
        prefix.push('/');
    }
    let (region, endpoint) = (text("region"), text("endpoint"));
    let keys = match (text("access_key_id"), text("secret_access_key")) {
        (Some(access_key_id), Some(secret_access_key)) => Some(visaldb_s3::Keys {
            access_key_id,
            secret_access_key,
        }),
        _ => {
            if object.has("access_key_id") != object.has("secret_access_key") {
                object
                    .fail("it needs both \"access_key_id\" and \"secret_access_key\", or neither");
            }
            None
        }
    };
    let disk_cache = object.parsed("local_disk_cache", "\"10GB\"", size);
    // There was a choice to wait for S3 on every commit. A PUT for each commit costs too
    // much, so a commit is always safe once it is in the local log.
    if object.has("durability") {
        object.fail(
            "\"durability\" is no longer a setting: a commit is safe once it is in the log in \
             \"local_path\", and \"flush_interval\" and \"flush_size\" say when it goes to S3",
        );
    }
    let flush = read_flush(object);
    let retention = read_retention(object);
    object.finish();
    Some(S3 {
        options: visaldb_s3::Options {
            bucket: bucket?.to_owned(),
            prefix,
            region,
            endpoint,
            keys,
        },
        local_path: directory.join(local_path?),
        disk_cache,
        flush,
        retention: retention?,
    })
}

fn read_users(object: &Object) -> Option<HashMap<String, Verifier>> {
    if !object.has("users") {
        return None;
    }
    if object.flag("dangerous_allow_no_password") {
        object.fail("it can have \"users\" or \"dangerous_allow_no_password\", not both");
    }
    let mut users = HashMap::new();
    for (index, value) in object.list("users")?.iter().enumerate() {
        let at = match object.at.as_str() {
            "" => format!("user {}", index + 1),
            at => format!("{at}: user {}", index + 1),
        };
        let Some(user) = Object::new(value, at, object.errors) else {
            continue;
        };
        let (name, password) = (user.text("user"), user.text("password"));
        for key in ["user", "password"] {
            if !user.has(key) {
                user.fail(format!("{key:?} is missing"));
            }
        }
        user.finish();
        let (Some(name), Some(password)) = (name, password) else {
            continue;
        };
        match Verifier::new(password) {
            Ok(verifier) => {
                if users.insert(name.to_owned(), verifier).is_some() {
                    user.fail(format!("there are two users {name:?}"));
                }
            }
            Err(error) => user.fail(error),
        }
    }
    Some(users)
}

/// The units of a size and of a duration, from the smallest.
const SIZES: [(&str, u64); 4] = [
    ("KB", 1 << 10),
    ("MB", 1 << 20),
    ("GB", 1 << 30),
    ("TB", 1 << 40),
];
const DURATIONS: [(&str, u64); 4] = [("s", 1), ("m", 60), ("h", 3600), ("d", 24 * 3600)];

/// Reads a number that is not zero and its unit.
fn quantity(text: &str, units: &[(&str, u64)]) -> Option<u64> {
    let digits = text.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = text.split_at(digits);
    let (_, factor) = units.iter().find(|(name, _)| *name == unit.trim())?;
    let number: u64 = number.parse().ok()?;
    number.checked_mul(*factor).filter(|number| *number > 0)
}

/// Such as `256MB`.
pub fn size(text: &str) -> Option<u64> {
    quantity(text, &SIZES)
}

/// Such as `10s`.
pub fn duration(text: &str) -> Option<Duration> {
    quantity(text, &DURATIONS).map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn errors(text: &str) -> Vec<String> {
        parse(text, Path::new("/etc")).expect_err(text)
    }

    #[test]
    fn a_config_has_the_databases_in_s3() {
        let text = r#"{
            "listen": "0.0.0.0:6000",
            "tls": { "cert": "tls/server.crt", "key": "/keys/server.key" },
            "memory_cache": "1GB",
            "statement_memory": "64MB",
            "s3": { "bucket": "b", "prefix": "p", "region": "r", "local_path": "data",
                    "local_disk_cache": "512MB", "retention": "7d", "flush_interval": "1m" },
            "users": [{ "user": "app", "password": "secret" }]
        }"#;
        let config = parse(text, Path::new("/etc")).unwrap();
        assert_eq!(config.listen, "0.0.0.0:6000".parse().unwrap());
        let tls = TlsFiles {
            certificate: "/etc/tls/server.crt".into(),
            key: "/keys/server.key".into(),
        };
        assert_eq!((config.tls, config.allow_no_tls), (Some(tls), false));
        assert_eq!(config.memory_cache, 1 << 30);
        assert_eq!(config.statement_memory, 64 << 20);
        let Place::S3(s3) = config.place else {
            panic!("{:?}", config.place);
        };
        assert_eq!(s3.options.prefix, "p/");
        assert_eq!(s3.local_path, Path::new("/etc/data"));
        assert_eq!(s3.disk_cache, Some(512 << 20));
        let flush = Flush::of(Duration::from_secs(60), 16 << 20);
        assert_eq!(s3.flush, flush);
        assert_eq!(s3.retention, Duration::from_secs(7 * 24 * 3600));
        assert!(config.users.unwrap().contains_key("app"));

        let text = r#"{"s3": {"bucket": "b", "local_path": "d"}}"#;
        let Place::S3(s3) = parse(text, Path::new("")).unwrap().place else {
            panic!("not in S3");
        };
        let flush = Flush::of(Duration::from_secs(10), 16 << 20);
        assert_eq!((s3.flush, s3.retention), (flush, Duration::from_secs(3600)));
        assert!(s3.options.keys.is_none());
    }

    #[test]
    fn the_flush_limit_is_16_times_the_flush_size_unless_it_is_set() {
        let flush = |s3: &str| {
            let text = format!(r#"{{"s3": {{"bucket": "b", "local_path": "d", {s3}}}}}"#);
            parse(&text, Path::new("")).map(|config| match config.place {
                Place::S3(s3) => (s3.flush.size, s3.flush.limit),
                place => panic!("{place:?}"),
            })
        };
        assert_eq!(
            flush(r#""retention": "7d""#).unwrap(),
            (16 << 20, 256 << 20)
        );
        assert_eq!(
            flush(r#""flush_size": "1MB""#).unwrap(),
            (1 << 20, 16 << 20)
        );
        let both = r#""flush_size": "32MB", "flush_limit": "1GB""#;
        assert_eq!(flush(both).unwrap(), (32 << 20, 1 << 30));
        // Or every commit would wait for a flush.
        let errors = flush(r#""flush_limit": "8MB""#).unwrap_err();
        let is_about_it = |error: &String| error.contains("at least \"flush_size\"");
        assert!(errors.iter().any(is_about_it), "{errors:?}");
        // The same for a directory.
        let text = r#"{"files": {"path": "a", "flush_limit": "64MB"}}"#;
        let Place::Files(files) = parse(text, Path::new("")).unwrap().place else {
            panic!("not in files");
        };
        assert_eq!(files.flush.limit, 64 << 20);
    }

    #[test]
    fn a_config_can_have_the_keys_of_s3() {
        let text = r#"{"s3": {"bucket": "b", "local_path": "d", "endpoint": "http://localhost:9000",
                       "access_key_id": "id", "secret_access_key": "hidden"}}"#;
        let Place::S3(s3) = parse(text, Path::new("")).unwrap().place else {
            panic!("not in S3");
        };
        let keys = s3.options.keys.as_ref().unwrap();
        let pair = (keys.access_key_id.as_str(), keys.secret_access_key.as_str());
        assert_eq!(pair, ("id", "hidden"));
        // A log that shows the config does not show the secret.
        let shown = format!("{s3:?}");
        assert!(
            shown.contains("\"id\"") && !shown.contains("hidden"),
            "{shown}"
        );
    }

    #[test]
    fn a_config_has_the_databases_in_a_directory() {
        let config = parse(r#"{"files": "data"}"#, Path::new("/etc")).unwrap();
        let Place::Files(files) = &config.place else {
            panic!("{:?}", config.place);
        };
        assert_eq!(files.path, Path::new("/etc/data"));
        assert_eq!(files.retention, Duration::from_secs(3600));
        assert_eq!(files.flush.interval, Duration::from_secs(10));

        let text = r#"{"files": {"path": "data", "retention": "7d", "flush_interval": "1m"}}"#;
        let Place::Files(files) = parse(text, Path::new("/etc")).unwrap().place else {
            panic!("not in files");
        };
        assert_eq!(files.path, Path::new("/etc/data"));
        assert_eq!(files.retention, Duration::from_secs(7 * 24 * 3600));
        assert_eq!(files.flush.interval, Duration::from_secs(60));
        for (text, error) in [
            (r#"{"files": {"retention": "7d"}}"#, "\"path\" is missing"),
            (
                r#"{"files": {"path": "d", "retention": "1m"}}"#,
                "at least 5m",
            ),
            (
                r#"{"files": {"path": "d", "bucket": "b"}}"#,
                "unknown key \"bucket\"",
            ),
        ] {
            let found = errors(text);
            assert!(
                found.iter().any(|found| found.contains(error)),
                "{text}: {found:?}"
            );
        }
        // Only this computer can connect, so it needs no passwords.
        assert_eq!(config.listen, "127.0.0.1:5432".parse().unwrap());
        assert!(config.users.is_none());
    }

    #[test]
    fn a_directory_needs_no_config() {
        let config = of_directory(Path::new("data"), Options::default()).unwrap();
        assert_eq!(config.listen, "127.0.0.1:5432".parse().unwrap());
        assert_eq!(config.admin, Some(Admin::default()));
        assert!(!config.needs_user && !config.needs_certificate);
        let Place::Files(files) = config.place else {
            panic!("not in files");
        };
        assert_eq!(files.path, Path::new("data"));

        let start = |listen: &str, admin: &str, allow_no_tls| {
            let options = Options {
                listen: Some(listen.to_owned()),
                admin_listen: Some(admin.to_owned()),
                allow_no_tls,
            };
            of_directory(Path::new("data"), options)
        };
        // One that others can reach is enough.
        for (listen, admin) in [("0.0.0.0:1", "127.0.0.1:2"), ("127.0.0.1:1", "0.0.0.0:2")] {
            let config = start(listen, admin, false).unwrap();
            assert!(config.needs_user && config.needs_certificate);
            let config = start(listen, admin, true).unwrap();
            assert!(config.needs_user && !config.needs_certificate);
        }
        assert!(start("5432", "127.0.0.1:2", false).is_err());
        assert!(start("127.0.0.1:1", "127.0.0.1:1", false).is_err());
    }

    #[test]
    fn other_computers_need_tls_unless_a_dangerous_setting_says_not() {
        let start = |settings: &str| {
            let text =
                format!(r#"{{{settings}, "files": "data", "dangerous_allow_no_password": true}}"#);
            let config = parse(&text, Path::new(""))?;
            Ok::<_, Vec<String>>((config.allow_no_tls, config.needs_certificate))
        };
        let tls = r#""tls": {"cert": "c", "key": "k"}"#;
        for listen in ["0.0.0.0:1", "10.0.0.5:1", "[::]:1"] {
            let listen = format!(r#""listen": "{listen}""#);
            assert_eq!(start(&listen), Ok((false, true)));
            let no = format!(r#"{listen}, "dangerous_allow_no_tls": false"#);
            assert_eq!(start(&no), Ok((false, true)));
            let yes = format!(r#"{listen}, "dangerous_allow_no_tls": true"#);
            assert_eq!(start(&yes), Ok((true, false)));
            assert_eq!(start(&format!("{listen}, {tls}")), Ok((false, false)));
            assert_eq!(start(&format!("{yes}, {tls}")), Ok((true, false)));
        }
        for listen in ["127.0.0.1:1", "localhost:1", "[::1]:1"] {
            assert_eq!(
                start(&format!(r#""listen": "{listen}""#)),
                Ok((false, false))
            );
        }
        for (settings, reason) in [
            (
                r#""dangerous_allow_no_tls": "yes""#,
                "must be true or false",
            ),
            (r#""tls": {"cert": "c"}"#, "tls: \"key\" is missing"),
            (
                r#""tls": {"cert": "c", "key": "k", "ca": "x"}"#,
                "unknown key \"ca\"",
            ),
        ] {
            let errors = start(settings).unwrap_err();
            assert!(
                errors.len() == 1 && errors[0].contains(reason),
                "{errors:?}"
            );
        }
    }

    #[test]
    fn every_mistake_is_reported() {
        let found = errors(
            r#"{
            "listen": "0.0.0.0:5432", "port": 1, "memory_cache": "lots",
            "s3": { "local_path": "d", "retension": "7d" },
            "databases": [{ "name": "dev", "file": "dev.db" }],
            "users": [{ "user": "u" }]
        }"#,
        );
        assert_eq!(
            found,
            [
                "\"memory_cache\" must look like \"256MB\", not \"lots\"",
                "s3: \"bucket\" is missing",
                "s3: unknown key \"retension\"",
                "\"databases\" are no longer in the config: the server finds them in \"files\" \
                 or \"s3\", and CREATE DATABASE adds one",
                "user 1: \"password\" is missing",
                "unknown key \"port\"",
            ]
        );
    }

    #[test]
    fn settings_that_cannot_work_are_mistakes() {
        let with = |s3: &str| {
            errors(&format!(
                r#"{{"s3": {{"bucket": "b", "local_path": "d", {s3}}}}}"#
            ))
        };
        for (s3, reason) in [
            (r#""retention": "299s""#, "at least 5m"),
            (r#""durability": "local""#, "no longer a setting"),
            (r#""flush_interval": "0s""#, "must look like \"10s\""),
            (r#""pitr": {"retention": "7d"}"#, "unknown key \"pitr\""),
            (r#""access_key_id": "id""#, "both"),
            (r#""secret_access_key": "s""#, "both"),
            (
                r#""access_key_id": "id", "secret_access_key": """#,
                "not empty",
            ),
        ] {
            let found = with(s3);
            assert!(found[0].contains(reason), "{s3}: {found:?}");
        }
        for (config, reason) in [
            ("{}", "it needs \"files\""),
            (r#"{"files": 3}"#, "must be a text"),
            (
                r#"{"files": "a", "s3": {"bucket": "b", "local_path": "d"}}"#,
                "not both",
            ),
            (
                r#"{"files": "a", "users": []}"#,
                "must be a list that is not empty",
            ),
            (
                r#"{"files": "a", "users": [{"user": "u", "password": "SCRAM-SHA-256$x"}]}"#,
                "visaldb password",
            ),
            (
                r#"{"files": "a", "users": [{"user": "u", "password": "p"}],
                    "dangerous_allow_no_password": true}"#,
                "not both",
            ),
            ("[]", "must be an object"),
            ("{", "line 1"),
        ] {
            let found = errors(config);
            assert!(found[0].contains(reason), "{config}: {found:?}");
        }
    }

    #[test]
    fn other_computers_need_a_password_unless_a_dangerous_setting_says_not() {
        for (settings, needs_user) in [
            (r#""listen": "0.0.0.0:1""#, true),
            (r#""admin": { "listen": "0.0.0.0:1" }"#, true),
            (r#""listen": "127.0.0.1:1""#, false),
            (
                r#""listen": "0.0.0.0:1", "dangerous_allow_no_password": true"#,
                false,
            ),
        ] {
            let text = format!(r#"{{ "files": "a", {settings} }}"#);
            let config = parse(&text, Path::new("")).unwrap();
            assert_eq!(config.needs_user, needs_user, "{settings}");
        }
    }

    #[test]
    fn the_admin_pages_are_on_for_this_computer_unless_turned_off() {
        let admin = |settings: &str| {
            let text = format!(r#"{{"files": "data"{settings}}}"#);
            parse(&text, Path::new("")).map(|config| config.admin)
        };
        assert_eq!(admin(""), Ok(Some(Admin::default())));
        assert_eq!(admin(r#", "admin": true"#), Ok(Some(Admin::default())));
        assert_eq!(admin(r#", "admin": false"#), Ok(None));
        let chosen = Admin {
            listen: "127.0.0.1:9000".parse().unwrap(),
            is_default: false,
        };
        assert_eq!(
            admin(r#", "admin": {"listen": "localhost:9000"}"#),
            Ok(Some(chosen))
        );
        let chosen = admin(r#", "admin": {}"#).unwrap().unwrap();
        assert!(!chosen.is_default && chosen.listen.port() == ADMIN_PORT);
        for (settings, reason) in [
            (r#", "admin": "on""#, "must be true, false or"),
            (
                r#", "admin": {"listen": "nowhere"}"#,
                "admin: \"listen\" must look like",
            ),
            (r#", "admin": {"port": 1}"#, "admin: unknown key \"port\""),
            (
                r#", "listen": "127.0.0.1:5480""#,
                "cannot listen on 127.0.0.1:5480 too",
            ),
        ] {
            let found = admin(settings).unwrap_err();
            assert!(
                found.len() == 1 && found[0].contains(reason),
                "{settings}: {found:?}"
            );
        }
        // Both on port 0 get a port each.
        assert!(admin(r#", "listen": "127.0.0.1:0", "admin": {"listen": "127.0.0.1:0"}"#).is_ok());
    }

    #[test]
    fn admin_pages_for_other_computers_need_what_the_server_needs() {
        let start = |settings: &str| {
            let text =
                format!(r#"{{"files": "data", "admin": {{"listen": "0.0.0.0:5480"}}{settings}}}"#);
            parse(&text, Path::new(""))
        };
        let needs = |settings: &str| {
            let config = start(settings).unwrap();
            (config.needs_certificate, config.needs_user)
        };
        assert_eq!(needs(""), (true, true));
        assert_eq!(
            needs(r#", "tls": {"cert": "c", "key": "k"}"#),
            (false, true)
        );
        let open = r#", "dangerous_allow_no_tls": true, "dangerous_allow_no_password": true"#;
        assert_eq!(needs(open), (false, false));
    }

    #[test]
    fn database_names_can_be_part_of_a_file_name_or_a_key() {
        for name in ["shop", "Shop_2", "a-b", &"x".repeat(63)] {
            assert!(is_name(name), "{name}");
        }
        for name in ["", "a/b", "a.b", ".databases", "a b", "ä", &"x".repeat(64)] {
            assert!(!is_name(name), "{name}");
        }
    }

    #[test]
    fn a_changed_setting_is_in_a_file_of_the_server_and_counts_over_the_config() {
        let directory = std::env::temp_dir().join(format!("visaldb-local-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).unwrap();
        let config = || {
            let text = r#"{"files": {"path": "data", "flush_interval": "1m"}, "memory_cache": "64MB"}"#;
            parse(text, &directory).unwrap()
        };
        let file = directory.join("data").join(LOCAL);
        let flush = |config: &Config| match &config.place {
            Place::Files(files) => files.flush.interval.as_secs(),
            Place::S3(s3) => s3.flush.interval.as_secs(),
        };

        // Without the file, as the config says. The directory may not be there yet.
        let mut started = config();
        let local = Local::load(&mut started).unwrap();
        assert_eq!(local.file(), file);
        assert_eq!((started.memory_cache, flush(&started)), (64 << 20, 60));
        assert!(!local.has(Setting::MemoryCache));

        // The file has what was changed and nothing else, and the next start reads it.
        fs::create_dir(directory.join("data")).unwrap();
        let mut local = local;
        local.save(Setting::MemoryCache, Some("2GB")).unwrap();
        local.save(Setting::FlushInterval, Some("30s")).unwrap();
        local.save(Setting::FlushInterval, None).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "{\n  \"memory_cache\": \"2GB\"\n}\n"
        );
        assert_eq!(fs::read_dir(directory.join("data")).unwrap().count(), 1);
        let mut started = config();
        let local = Local::load(&mut started).unwrap();
        assert_eq!((started.memory_cache, flush(&started)), (2 << 30, 60));
        assert!(local.has(Setting::MemoryCache) && !local.has(Setting::FlushInterval));
        // What it goes back to.
        assert_eq!(local.of_config(Setting::MemoryCache), Some(64 << 20));
        assert_eq!(local.of_config(Setting::DiskCache), None);

        // Nothing in it is ignored, and every mistake is said.
        fs::write(
            &file,
            r#"{"memory_cache": 5, "disk_cache": "1GB", "flush_interval": "0s", "port": 1}"#,
        )
        .unwrap();
        let refused = Local::load(&mut config()).unwrap_err().to_string();
        for reason in [
            "\"memory_cache\" must look like \"256MB\", not 5",
            "there is no disk cache",
            "\"flush_interval\" must look like \"10s\", not \"0s\"",
            "unknown key \"port\"",
        ] {
            assert!(refused.contains(reason), "{reason}: {refused}");
        }
        assert_eq!(refused.lines().count(), 4, "{refused}");

        // With S3 it is in `local_path`, and has the disk cache too.
        fs::write(&file, r#"{"disk_cache": "1GB", "flush_interval": "5s"}"#).unwrap();
        let text = r#"{"s3": {"bucket": "b", "local_path": "data"}}"#;
        let mut started = parse(text, &directory).unwrap();
        let local = Local::load(&mut started).unwrap();
        let Place::S3(s3) = &started.place else {
            panic!("not S3");
        };
        assert_eq!((s3.disk_cache, flush(&started)), (Some(1 << 30), 5));
        assert_eq!(local.file(), file);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_setting_is_shown_as_the_config_would_say_it() {
        for (setting, value, text) in [
            (Setting::MemoryCache, 256 << 20, "256MB"),
            (Setting::DiskCache, 3 << 29, "1536MB"),
            (Setting::DiskCache, 1 << 40, "1TB"),
            (Setting::FlushInterval, 10, "10s"),
            (Setting::FlushInterval, 7200, "2h"),
            (Setting::MemoryCache, 1000, "1000"),
        ] {
            assert_eq!(setting.show(value), text);
            if value != 1000 {
                assert_eq!(setting.read(text), Some(value));
            }
        }
    }

    #[test]
    fn sizes_and_durations_have_a_unit() {
        assert_eq!(size("128MB"), Some(128 << 20));
        assert_eq!(size("1 GB"), Some(1 << 30));
        assert_eq!(duration("7d"), Some(Duration::from_secs(604_800)));
        for wrong in ["", "5", "MB", "0MB", "-1MB", "1.5GB", "99999999999TB"] {
            assert_eq!(size(wrong), None, "{wrong}");
        }
    }
}
