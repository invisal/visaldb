//! The file that says which databases a server has.
//!
//! Every mistake is reported, not only the first, and before anything is opened. A key that
//! is not known is a mistake too, so nothing in the file is ignored.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fmt::Display,
    fs,
    io::Read,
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
const DISK_CACHE: u64 = 128 << 20;

/// Longest name of a database, as in PostgreSQL.
const MAX_NAME: usize = 63;

#[derive(Debug)]
pub struct Config {
    pub listen: SocketAddr,
    pub tls: Option<TlsFiles>,
    /// Other computers may connect without TLS.
    pub allow_no_tls: bool,
    pub memory_cache: usize,
    pub s3: Option<S3>,
    pub databases: Vec<DatabaseConfig>,
}

/// What all databases in S3 share.
#[derive(Debug)]
pub struct S3 {
    pub options: visaldb_s3::Options,
    /// Has the log of commits that are not in S3 yet, and the disk cache.
    pub local_path: PathBuf,
    pub disk_cache: u64,
}

#[derive(Debug)]
pub struct DatabaseConfig {
    pub name: String,
    pub place: Place,
    /// Without any, everyone who can connect may use the database.
    pub users: Option<HashMap<String, Verifier>>,
}

#[derive(Debug, PartialEq)]
pub enum Place {
    File(PathBuf),
    S3 {
        /// When to flush, or `None` if every commit waits for S3.
        local: Option<Flush>,
        retention: Duration,
    },
}

#[derive(Debug, PartialEq)]
pub struct Flush {
    pub interval: Duration,
    pub size: u64,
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
    parse(&text, directory).map_err(|errors| {
        let lines = errors.iter().map(|error| format!("{show}: {error}"));
        lines.collect::<Vec<_>>().join("\n").into()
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
    let listen = object.parsed("listen", "\"127.0.0.1:5432\"", |text| {
        text.replace("localhost:", "127.0.0.1:").parse().ok()
    });
    let listen = listen.unwrap_or(SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PORT)));
    let tls = object.object("tls").map(|tls| read_tls(&tls, directory));
    let allow_no_tls = object.flag("dangerous_allow_no_tls");
    if !object.has("tls") && !allow_no_tls && !listen.ip().is_loopback() {
        object.fail(format!(
            "other computers can connect to {listen}, so it needs \"tls\" with a certificate, or \
             \"dangerous_allow_no_tls\": true to let everyone on the way read the data"
        ));
    }
    let memory_cache = object.parsed("memory_cache", "\"256MB\"", size);
    let s3 = object.object("s3").map(|s3| read_s3(&s3, directory));
    let mut databases = Vec::new();
    let (mut names, mut files) = (HashSet::new(), HashSet::new());
    let list = object.list("databases");
    if list.is_none() && !object.has("databases") {
        object.fail("\"databases\" is missing");
    }
    for (index, value) in list.into_iter().flatten().enumerate() {
        let name = value.get("name").and_then(Value::as_str);
        let at = match name {
            Some(name) => format!("database {name:?}"),
            None => format!("database {}", index + 1),
        };
        let Some(object) = Object::new(value, at, errors) else {
            continue;
        };
        let database = read_database(&object, directory, listen, s3.is_some());
        object.finish();
        let Some(database) = database else {
            continue;
        };
        if !names.insert(database.name.clone()) {
            object.fail("there are two with this name");
        }
        if let Place::File(path) = &database.place
            && !files.insert(path.clone())
        {
            object.fail(format!("another one also uses {}", path.display()));
        }
        databases.push(database);
    }
    object.finish();
    Some(Config {
        listen,
        tls: tls.flatten(),
        allow_no_tls,
        memory_cache: memory_cache.unwrap_or(MEMORY_CACHE) as usize,
        s3: s3.flatten(),
        databases,
    })
}

fn read_tls(object: &Object, directory: &Path) -> Option<TlsFiles> {
    let (certificate, key) = (object.needed_text("cert"), object.needed_text("key"));
    object.finish();
    Some(TlsFiles {
        certificate: directory.join(certificate?),
        key: directory.join(key?),
    })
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
    let disk_cache = object.parsed("local_disk_cache", "\"128MB\"", size);
    object.finish();
    Some(S3 {
        options: visaldb_s3::Options {
            bucket: bucket?.to_owned(),
            prefix,
            region,
            endpoint,
        },
        local_path: directory.join(local_path?),
        disk_cache: disk_cache.unwrap_or(DISK_CACHE),
    })
}

fn read_database(
    object: &Object,
    directory: &Path,
    listen: SocketAddr,
    has_s3: bool,
) -> Option<DatabaseConfig> {
    let name = object.text("name");
    if !object.has("name") {
        object.fail("\"name\" is missing");
    }
    // It is part of the keys in S3.
    let is_plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    if name.is_some_and(|name| name.len() > MAX_NAME || !name.chars().all(is_plain)) {
        object.fail(format!(
            "a name can only have letters, digits, _ and -, and at most {MAX_NAME} of them"
        ));
    }
    let users = read_users(object, listen);
    let place = match (object.text("file"), object.text("storage")) {
        (Some(file), None) => {
            for key in ["durability", "flush_interval", "flush_size", "pitr"] {
                if object.has(key) {
                    object.fail(format!("{key:?} is only for databases in S3"));
                }
            }
            Some(Place::File(directory.join(file)))
        }
        (None, Some("s3")) => {
            if !has_s3 {
                object.fail("it is in S3, but the config has no \"s3\" with the bucket");
            }
            Some(read_s3_place(object))
        }
        (None, Some(other)) => {
            object.fail(format!("\"storage\" can only be \"s3\", not {other:?}"));
            None
        }
        (Some(_), Some(_)) => {
            object.fail("it can have \"file\" or \"storage\", not both");
            None
        }
        (None, None) => {
            if !object.has("file") && !object.has("storage") {
                object.fail("it needs \"file\": a path, or \"storage\": \"s3\"");
            }
            None
        }
    };
    Some(DatabaseConfig {
        name: name?.to_owned(),
        place: place?,
        users,
    })
}

fn read_s3_place(object: &Object) -> Place {
    let is_local = match object.text("durability") {
        None | Some("local") => true,
        Some("s3") => false,
        Some(other) => {
            let reason = format!("\"durability\" can be \"local\" or \"s3\", not {other:?}");
            object.fail(reason);
            true
        }
    };
    let interval = object.parsed("flush_interval", "\"10s\"", duration);
    let size = object.parsed("flush_size", "\"16MB\"", size);
    if !is_local && (object.has("flush_interval") || object.has("flush_size")) {
        object.fail("with durability \"s3\", every commit is flushed, so it has no flush settings");
    }
    let mut retention = S3Options::default().retention;
    if let Some(pitr) = object.object("pitr") {
        match pitr.parsed("retention", "\"7d\"", duration) {
            Some(chosen) if chosen < MIN_RETENTION => {
                pitr.fail("\"retention\" must be at least 5m");
            }
            Some(chosen) => retention = chosen,
            None if !pitr.has("retention") => pitr.fail("\"retention\" is missing"),
            None => {}
        }
        pitr.finish();
    }
    let defaults = LocalLog::new("");
    Place::S3 {
        local: is_local.then(|| Flush {
            interval: interval.unwrap_or(defaults.flush_interval),
            size: size.unwrap_or(defaults.flush_size),
        }),
        retention,
    }
}

fn read_users(object: &Object, listen: SocketAddr) -> Option<HashMap<String, Verifier>> {
    let is_open = object.flag("dangerous_allow_no_password");
    if !object.has("users") {
        if !is_open && !listen.ip().is_loopback() {
            object.fail(format!(
                "other computers can connect to {listen}, so it needs \"users\", or \
                 \"dangerous_allow_no_password\": true to let everyone in"
            ));
        }
        return None;
    }
    if is_open {
        object.fail("it can have \"users\" or \"dangerous_allow_no_password\", not both");
    }
    let mut users = HashMap::new();
    for (index, value) in object.list("users")?.iter().enumerate() {
        let at = format!("{}: user {}", object.at, index + 1);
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

/// Reads a number that is not zero and its unit.
fn quantity(text: &str, units: &[(&str, u64)]) -> Option<u64> {
    let digits = text.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = text.split_at(digits);
    let (_, factor) = units.iter().find(|(name, _)| *name == unit.trim())?;
    let number: u64 = number.parse().ok()?;
    number.checked_mul(*factor).filter(|number| *number > 0)
}

fn size(text: &str) -> Option<u64> {
    let units = [
        ("KB", 1 << 10),
        ("MB", 1 << 20),
        ("GB", 1 << 30),
        ("TB", 1 << 40),
    ];
    quantity(text, &units)
}

fn duration(text: &str) -> Option<Duration> {
    let units = [("s", 1), ("m", 60), ("h", 3600), ("d", 24 * 3600)];
    quantity(text, &units).map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn errors(text: &str) -> Vec<String> {
        parse(text, Path::new("/etc")).expect_err(text)
    }

    #[test]
    fn a_config_can_mix_files_and_s3() {
        let text = r#"{
            "listen": "0.0.0.0:6000",
            "tls": { "cert": "tls/server.crt", "key": "/keys/server.key" },
            "memory_cache": "1GB",
            "s3": { "bucket": "b", "prefix": "p", "region": "r", "local_path": "data",
                    "local_disk_cache": "512MB" },
            "databases": [
                { "name": "dev", "file": "dev.db", "dangerous_allow_no_password": true },
                { "name": "shop", "storage": "s3", "pitr": { "retention": "7d" },
                  "flush_interval": "1m",
                  "users": [{ "user": "app", "password": "secret" }] },
                { "name": "bank", "storage": "s3", "durability": "s3", "dangerous_allow_no_password": true }
            ]
        }"#;
        let config = parse(text, Path::new("/etc")).unwrap();
        assert_eq!(config.listen, "0.0.0.0:6000".parse().unwrap());
        let tls = TlsFiles {
            certificate: "/etc/tls/server.crt".into(),
            key: "/keys/server.key".into(),
        };
        assert_eq!((config.tls, config.allow_no_tls), (Some(tls), false));
        assert_eq!(config.memory_cache, 1 << 30);
        let s3 = config.s3.unwrap();
        assert_eq!(s3.options.prefix, "p/");
        assert_eq!(s3.local_path, Path::new("/etc/data"));
        assert_eq!(s3.disk_cache, 512 << 20);
        let places: Vec<_> = config.databases.iter().map(|each| &each.place).collect();
        assert_eq!(*places[0], Place::File("/etc/dev.db".into()));
        let shop = Place::S3 {
            local: Some(Flush {
                interval: Duration::from_secs(60),
                size: 16 << 20,
            }),
            retention: Duration::from_secs(7 * 24 * 3600),
        };
        assert_eq!(*places[1], shop);
        let bank = Place::S3 {
            local: None,
            retention: Duration::from_secs(3600),
        };
        assert_eq!(*places[2], bank);
        assert!(
            config.databases[1]
                .users
                .as_ref()
                .unwrap()
                .contains_key("app")
        );
    }

    #[test]
    fn without_settings_only_this_computer_can_connect() {
        let config = parse(
            r#"{"databases": [{"name": "a", "file": "a.db"}]}"#,
            Path::new(""),
        );
        assert_eq!(config.unwrap().listen, "127.0.0.1:5432".parse().unwrap());
    }

    #[test]
    fn without_tls_other_computers_need_a_dangerous_setting() {
        let start = |settings: &str| {
            let database = r#"{"name": "a", "file": "a.db", "dangerous_allow_no_password": true}"#;
            let text = format!(r#"{{{settings}, "databases": [{database}]}}"#);
            parse(&text, Path::new("")).map(|config| config.allow_no_tls)
        };
        let tls = r#""tls": {"cert": "c", "key": "k"}"#;
        for listen in ["0.0.0.0:1", "10.0.0.5:1", "[::]:1"] {
            let listen = format!(r#""listen": "{listen}""#);
            let refused = start(&listen).unwrap_err();
            assert!(refused.len() == 1 && refused[0].contains("dangerous_allow_no_tls"));
            let no = format!(r#"{listen}, "dangerous_allow_no_tls": false"#);
            assert!(start(&no).is_err());
            let yes = format!(r#"{listen}, "dangerous_allow_no_tls": true"#);
            assert_eq!(start(&yes), Ok(true));
            assert_eq!(start(&format!("{listen}, {tls}")), Ok(false));
            assert_eq!(start(&format!("{yes}, {tls}")), Ok(true));
        }
        for listen in ["127.0.0.1:1", "localhost:1", "[::1]:1"] {
            assert_eq!(start(&format!(r#""listen": "{listen}""#)), Ok(false));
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
            "databases": [
                { "name": "dev", "file": "dev.db", "dangerous_allow_no_password": true, "pitr": { "retention": "7d" } },
                { "name": "shop", "storage": "s3", "pitr": { "retension": "7d" } },
                { "name": "a/b", "file": "dev.db", "dangerous_allow_no_password": true },
                { "file": "x.db", "users": [{ "user": "u" }] }
            ]
        }"#,
        );
        assert_eq!(
            found,
            [
                "other computers can connect to 0.0.0.0:5432, so it needs \"tls\" with a \
                 certificate, or \"dangerous_allow_no_tls\": true to let everyone on the way \
                 read the data",
                "\"memory_cache\" must look like \"256MB\", not \"lots\"",
                "database \"dev\": \"pitr\" is only for databases in S3",
                "database \"shop\": other computers can connect to 0.0.0.0:5432, so it needs \
                 \"users\", or \"dangerous_allow_no_password\": true to let everyone in",
                "database \"shop\": it is in S3, but the config has no \"s3\" with the bucket",
                "database \"shop\": pitr: \"retention\" is missing",
                "database \"shop\": pitr: unknown key \"retension\"",
                "database \"a/b\": a name can only have letters, digits, _ and -, and at most \
                 63 of them",
                "database \"a/b\": another one also uses /etc/dev.db",
                "database 4: \"name\" is missing",
                "database 4: user 1: \"password\" is missing",
                "unknown key \"port\"",
            ]
        );
    }

    #[test]
    fn settings_that_cannot_work_are_mistakes() {
        let with = |database: &str| {
            errors(&format!(
                r#"{{"s3": {{"bucket": "b", "local_path": "d"}},
                    "databases": [{{"name": "a", {database}}}]}}"#
            ))
        };
        for (database, reason) in [
            (
                r#""storage": "s3", "pitr": {"retention": "299s"}"#,
                "at least 5m",
            ),
            (
                r#""storage": "s3", "durability": "s3", "flush_size": "1MB""#,
                "no flush settings",
            ),
            (
                r#""storage": "s3", "flush_interval": "0s""#,
                "must look like \"10s\"",
            ),
            (
                r#""storage": "s3", "durability": "none""#,
                "can be \"local\" or \"s3\"",
            ),
            (r#""storage": "gcs""#, "can only be \"s3\""),
            (r#""storage": "s3", "file": "a.db""#, "not both"),
            (r#""storage": 3"#, "must be a text"),
            (r#""port": 3"#, "it needs \"file\""),
            (
                r#""file": "a.db", "users": []"#,
                "must be a list that is not empty",
            ),
            (
                r#""file": "a.db", "users": [{"user": "u", "password": "SCRAM-SHA-256$x"}]"#,
                "visaldb password",
            ),
        ] {
            let found = with(database);
            assert!(found[0].contains(reason), "{database}: {found:?}");
        }
        assert!(errors("{}")[0].contains("\"databases\" is missing"));
        assert!(errors("[]")[0].contains("must be an object"));
        assert!(errors("{")[0].contains("line 1"));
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
