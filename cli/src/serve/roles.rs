//! The users of a server, and what each may do.
//!
//! They are where the databases are, beside them and not in one: going back in time with a
//! database must not bring back a user that is gone, or an old password. All of them are one
//! small JSON object, and each change writes the whole list as the next number. An object is
//! never changed, so a crash leaves the old list or the new one.
//!
//! Those in the config are here too. They are always admins, and only the config changes them.
//!
//! A role can have a token, for a program that uses the server for someone, such as an agent
//! with MCP. Only what checks it is stored, as for a password.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Display,
    sync::{Arc, Mutex, PoisonError, RwLock},
};

use aws_lc_rs::digest::{SHA256, digest};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value as Json, json};
use visaldb::{
    sql::pg::{Level, Role as Shown},
    store::{ObjectStore, Put},
};

use super::server::Refusal;
use crate::{
    Failure, block_on,
    password::{Users, Verifier},
    storage::Objects,
};

/// Where the list is. A database name has no dot, so this is never where a database is.
pub const KEYS: &str = ".roles/";

/// What this version writes, and the only one that it reads.
const FORMAT: u64 = 1;

/// How often a change is tried when other servers change the list at the same time.
const ATTEMPTS: usize = 5;

/// What every token starts with, so that one is known when it is seen, such as in a file that
/// should not have it.
const TOKEN_START: &str = "vdb_";

/// Longest name, as in PostgreSQL.
const MAX_NAME: usize = 63;

/// A user that is in storage.
#[derive(Clone, Debug, PartialEq)]
pub struct Role {
    pub name: String,
    /// As [`Verifier`] shows it.
    password: String,
    pub is_admin: bool,
    /// In every database, also in those that are created later.
    pub everywhere: Option<Level>,
    /// By the name of the database, with its ID: another one with the same name is not it.
    pub databases: BTreeMap<String, (String, Level)>,
    /// What [`hash`] gives for its token, if it has one.
    token: Option<String>,
}

struct State {
    stored: Vec<Role>,
    /// Everyone who can log in. `None` if there are no users at all: then everyone who can
    /// connect may do everything.
    users: Option<Arc<Users>>,
}

pub struct Roles {
    objects: Objects,
    config: HashMap<String, Verifier>,
    /// Without anyone, for the first list. Later ones keep what it answers for unknown names.
    nobody: Users,
    state: RwLock<Arc<State>>,
    /// One change at a time.
    changing: Mutex<()>,
}

impl Roles {
    /// Fails if the list cannot be read. It must never be taken for one without users.
    pub fn open(
        objects: Objects,
        config: Option<HashMap<String, Verifier>>,
    ) -> Result<Self, Failure> {
        let roles = Self {
            objects,
            config: config.unwrap_or_default(),
            nobody: Users::new(HashMap::new()),
            state: RwLock::new(Arc::new(State {
                stored: Vec::new(),
                users: None,
            })),
            changing: Mutex::default(),
        };
        let (_, stored) = roles.load().map_err(|error| format!("users: {error}"))?;
        roles.set(stored)?;
        Ok(roles)
    }

    fn state(&self) -> Arc<State> {
        let state = self.state.read();
        state.unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn set(&self, stored: Vec<Role>) -> Result<(), String> {
        let mut all = HashMap::new();
        for role in &stored {
            let verifier = Verifier::new(&role.password)
                .map_err(|_| format!("the password of {:?} is damaged", role.name))?;
            all.insert(role.name.clone(), verifier);
        }
        // Those of the config win.
        all.extend(self.config.clone());
        let users = (!all.is_empty()).then(|| Arc::new(self.nobody.with(all)));
        let state = State { stored, users };
        *self.state.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(state);
        Ok(())
    }

    /// Who can log in, or `None` if there is no login.
    pub fn users(&self) -> Option<Arc<Users>> {
        self.state().users.clone()
    }

    pub fn has_users(&self) -> bool {
        self.state().users.is_some()
    }

    /// Without users, everyone is one.
    pub fn is_admin(&self, user: &str) -> bool {
        let state = self.state();
        let is_stored = |role: &Role| role.name == user && role.is_admin;
        state.users.is_none()
            || self.config.contains_key(user)
            || state.stored.iter().any(is_stored)
    }

    /// What a user may do in the database with this name and ID. `None` is nothing at all.
    pub fn level(&self, user: &str, database: &str, id: &str) -> Option<Level> {
        if self.is_admin(user) {
            return Some(Level::Admin);
        }
        let state = self.state();
        let role = state.stored.iter().find(|role| role.name == user)?;
        let here = role.databases.get(database);
        let here = here.filter(|(of, _)| of == id).map(|(_, level)| *level);
        role.everywhere.max(here)
    }

    /// Whose token this is. A role of the config has none.
    pub fn of_token(&self, token: &str) -> Option<String> {
        let hash = hash(token)?;
        let state = self.state();
        let mut stored = state.stored.iter();
        let role = stored.find(|role| role.token.as_ref() == Some(&hash))?;
        (!self.config.contains_key(&role.name)).then(|| role.name.clone())
    }

    /// All names, for `pg_roles`.
    pub fn list(&self) -> Vec<Shown> {
        let config = self.config.keys().map(|name| (name.clone(), true));
        let stored = self.state();
        let stored = stored.stored.iter();
        let mut all: BTreeMap<_, _> = stored
            .map(|role| (role.name.clone(), role.is_admin))
            .collect();
        all.extend(config);
        all.into_iter()
            .map(|(name, is_admin)| Shown { name, is_admin })
            .collect()
    }

    /// For the admin pages. `is_there` says whether a database with this name and ID exists.
    pub fn describe(&self, is_there: impl Fn(&str, &str) -> bool) -> Json {
        let state = self.state();
        let all = self.list().into_iter().map(|Shown { name, is_admin }| {
            let in_config = self.config.contains_key(&name);
            let role = state.stored.iter().find(|role| role.name == name);
            let role = role.filter(|_| !in_config);
            let databases = role.iter().flat_map(|role| &role.databases);
            let databases = databases.filter(|(name, (id, _))| is_there(name, id));
            let databases =
                databases.map(|(name, (_, level))| json!({ "name": name, "level": level.name() }));
            json!({
                "name": name,
                "admin": is_admin,
                "in_config": in_config,
                "all_databases": role.and_then(|role| role.everywhere).map(Level::name),
                "databases": databases.collect::<Vec<_>>(),
                "has_token": role.is_some_and(|role| role.token.is_some()),
            })
        });
        Json::Array(all.collect())
    }

    /// Adds a user.
    pub fn create(&self, role: Role) -> Result<(), Refusal> {
        self.change(|roles| {
            if self.config.contains_key(&role.name) || find(roles, &role.name).is_some() {
                let reason = format!("role {:?} already exists", role.name);
                return Err(Refusal("42710", reason));
            }
            roles.push(role.clone());
            Ok(())
        })
    }

    /// Changes users that must exist, all of them or none.
    pub fn update(
        &self,
        names: &[String],
        change: impl Fn(&mut Role) -> Result<(), Refusal>,
    ) -> Result<(), Refusal> {
        self.change(|roles| {
            for name in names {
                self.check_not_in_config(name)?;
                let role = find(roles, name).ok_or_else(|| not_found(name))?;
                change(role)?;
            }
            Ok(())
        })
    }

    pub fn remove(&self, names: &[String], if_exists: bool) -> Result<(), Refusal> {
        self.change(|roles| {
            for name in names {
                self.check_not_in_config(name)?;
                if find(roles, name).is_none() && !if_exists {
                    return Err(not_found(name));
                }
                roles.retain(|role| role.name != *name);
            }
            Ok(())
        })
    }

    /// After a database was dropped. Its grants mean nothing without it.
    pub fn forget(&self, database: &str, id: &str) -> Result<(), Refusal> {
        let is_it = |role: &Role| role.databases.get(database).is_some_and(|(of, _)| of == id);
        if !self.state().stored.iter().any(is_it) {
            return Ok(());
        }
        self.change(|roles| {
            for role in roles.iter_mut().filter(|role| is_it(role)) {
                role.databases.remove(database);
            }
            Ok(())
        })
    }

    /// Whether the config has this user, so that nothing here can change it.
    pub fn is_in_config(&self, name: &str) -> bool {
        self.config.contains_key(name)
    }

    fn check_not_in_config(&self, name: &str) -> Result<(), Refusal> {
        if !self.config.contains_key(name) {
            return Ok(());
        }
        let reason = format!("role {name:?} is in the config, so only the config can change it");
        Err(Refusal("55000", reason))
    }

    /// Reads the newest list, lets `change` change it, and saves it. Another server may do
    /// the same, for a moment, while one takes over from the other.
    fn change(
        &self,
        change: impl Fn(&mut Vec<Role>) -> Result<(), Refusal>,
    ) -> Result<(), Refusal> {
        let _changing = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        for _ in 0..ATTEMPTS {
            let (number, before) = self.load().map_err(failed)?;
            let mut roles = before.clone();
            change(&mut roles)?;
            self.check_admin(&before, &roles)?;
            if roles == before {
                return self.set(roles).map_err(failed);
            }
            roles.sort_by(|a, b| a.name.cmp(&b.name));
            let next = number + 1;
            if self.save(next, &roles)? {
                return self.set(roles).map_err(failed);
            }
        }
        Err(failed("other servers change them all the time"))
    }

    /// Someone must be able to let others in.
    fn check_admin(&self, before: &[Role], after: &[Role]) -> Result<(), Refusal> {
        let has_admin = |roles: &[Role]| roles.iter().any(|role| role.is_admin);
        if !self.config.is_empty() || has_admin(after) || before == after {
            return Ok(());
        }
        let reason = match before.is_empty() {
            true => {
                "the first role has to be an admin, as from then on everyone has to log in: \
                 CREATE ROLE name LOGIN SUPERUSER PASSWORD '...'"
            }
            false => "this is the last admin, and without one nobody could change roles",
        };
        Err(Refusal("55000", reason.to_owned()))
    }

    /// Creates the list with this number. Returns false if another server was faster.
    fn save(&self, number: u64, roles: &[Role]) -> Result<bool, Refusal> {
        let bytes = write(roles);
        let key = key(number);
        let put = block_on(self.objects.put_new(&key, bytes.clone()));
        if !matches!(put, Ok(Put::Created)) {
            // It can be ours, from a try whose answer was lost.
            let is_ours = block_on(self.objects.get(&key)).map_err(failed)?;
            match (is_ours, put) {
                (Some(found), _) if found == bytes => {}
                (None, Err(error)) => return Err(failed(error)),
                _ => return Ok(false),
            }
        }
        // Old numbers are deleted, so ours can be one that was used before: another server
        // may have gone on from it since we looked. Then a later one is there already, as it
        // is written before the old one is deleted.
        let all = block_on(self.objects.list("", None)).map_err(failed)?;
        let all: Vec<_> = all
            .into_iter()
            .filter_map(|key| Some((number_of(&key)?, key)))
            .collect();
        if all.iter().any(|(other, _)| *other > number) {
            block_on(self.objects.delete(&[key])).map_err(failed)?;
            return Ok(false);
        }
        let old = all.into_iter().filter(|(other, _)| *other < number);
        let old: Vec<_> = old.map(|(_, key)| key).collect();
        if let Err(error) = block_on(self.objects.delete(&old)) {
            // Never read again, and the next change deletes them too.
            eprintln!("users: saved, but an old list is still there: {error}");
        }
        Ok(true)
    }

    /// The newest list and its number.
    fn load(&self) -> Result<(u64, Vec<Role>), String> {
        for _ in 0..ATTEMPTS {
            let keys = block_on(self.objects.list("", None)).map_err(|error| error.to_string())?;
            let newest = keys.iter().filter_map(|key| number_of(key)).max();
            let Some(number) = newest else {
                return Ok((0, Vec::new()));
            };
            let key = key(number);
            let found = block_on(self.objects.get(&key)).map_err(|error| error.to_string())?;
            // Another server can replace it at any time.
            if let Some(bytes) = found {
                let roles = read(&bytes).map_err(|error| format!("{KEYS}{key} {error}"))?;
                return Ok((number, roles));
            }
        }
        Err("other servers change them all the time".to_owned())
    }
}

impl Role {
    pub fn new(name: String, password: &str) -> Result<Self, Refusal> {
        let is_plain = !name.is_empty() && !name.chars().any(char::is_control);
        if !is_plain || name.len() > MAX_NAME {
            let reason = "a role needs a name, of at most 63 bytes and in one line";
            return Err(Refusal("42602", reason.to_owned()));
        }
        Ok(Self {
            name,
            password: verifier(password)?,
            is_admin: false,
            everywhere: None,
            databases: BTreeMap::new(),
            token: None,
        })
    }

    /// A role for a program, which only gets in with a token: nobody knows its password.
    pub fn for_token(name: String) -> Result<Self, Refusal> {
        let password = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        Self::new(name, &password)
    }

    /// From now on this token is the role's, and one from before is not. `None` takes it away.
    pub fn set_token(&mut self, token: Option<&str>) {
        self.token = token.and_then(hash);
    }

    pub fn set_password(&mut self, password: &str) -> Result<(), Refusal> {
        self.password = verifier(password)?;
        Ok(())
    }

    /// Adds a level. It never takes one away, as GRANT does not in PostgreSQL.
    pub fn grant(&mut self, database: Option<(&str, &str)>, level: Level) -> Result<(), Refusal> {
        let has = self.granted(database);
        if let Some(has) = has.filter(|has| *has > level) {
            let (name, has, level) = (&self.name, has.name(), level.name());
            let reason = format!(
                "role {name:?} is {has} there already, which is more: REVOKE {has} first to \
                 make it {level}"
            );
            return Err(Refusal("55000", reason));
        }
        match database {
            None => self.everywhere = Some(level),
            Some((database, id)) => {
                let grant = (id.to_owned(), level);
                self.databases.insert(database.to_owned(), grant);
            }
        }
        Ok(())
    }

    pub fn revoke(&mut self, database: Option<(&str, &str)>, level: Level) -> Result<(), Refusal> {
        if self.granted(database) != Some(level) {
            let (name, level) = (&self.name, level.name());
            let mut reason = match database {
                None => format!("role {name:?} is not {level} ON ALL DATABASES"),
                Some((database, _)) => {
                    format!("role {name:?} is not {level} ON DATABASE {database:?}")
                }
            };
            if let Some(everywhere) = self.everywhere.filter(|_| database.is_some()) {
                reason += &format!(
                    ". It is {} ON ALL DATABASES, which has no exceptions: revoke that, and \
                     grant those it needs",
                    everywhere.name()
                );
            }
            return Err(Refusal("55000", reason));
        }
        match database {
            None => self.everywhere = None,
            Some((database, _)) => drop(self.databases.remove(database)),
        }
        Ok(())
    }

    fn granted(&self, database: Option<(&str, &str)>) -> Option<Level> {
        let Some((database, id)) = database else {
            return self.everywhere;
        };
        let (of, level) = self.databases.get(database)?;
        (of == id).then_some(*level)
    }
}

/// A token that nobody can guess.
pub fn new_token() -> String {
    format!(
        "{TOKEN_START}{}",
        URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
    )
}

/// What is stored for a token. It is long and random, so nobody finds it by trying, and it
/// needs nothing slow as a password does. `None` if it is not one of ours.
fn hash(token: &str) -> Option<String> {
    if !token.starts_with(TOKEN_START) {
        return None;
    }
    let hash = digest(&SHA256, token.as_bytes());
    Some(
        hash.as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

fn verifier(password: &str) -> Result<String, Refusal> {
    let invalid = |reason: &str| Refusal("28P01", reason.to_owned());
    if password.is_empty() {
        return Err(invalid("the password is empty"));
    }
    let verifier = Verifier::new(password).map_err(invalid)?;
    Ok(verifier.to_string())
}

fn find<'a>(roles: &'a mut [Role], name: &str) -> Option<&'a mut Role> {
    roles.iter_mut().find(|role| role.name == name)
}

fn not_found(name: &str) -> Refusal {
    Refusal("42704", format!("role {name:?} does not exist"))
}

fn failed(reason: impl Display) -> Refusal {
    Refusal("58030", format!("cannot change the users: {reason}"))
}

/// With zeros in front, so that the order of the texts is that of the numbers.
fn key(number: u64) -> String {
    format!("{number:020}")
}

fn number_of(key: &str) -> Option<u64> {
    let is_ours = key.len() == 20 && key.bytes().all(|byte| byte.is_ascii_digit());
    is_ours.then(|| key.parse().ok()).flatten()
}

fn write(roles: &[Role]) -> Vec<u8> {
    let roles = roles.iter().map(|role| {
        let databases = role
            .databases
            .iter()
            .map(|(name, (id, level))| json!({ "name": name, "id": id, "level": level.name() }));
        let mut written = json!({
            "name": role.name,
            "password": role.password,
            "admin": role.is_admin,
            "all_databases": role.everywhere.map(Level::name),
            "databases": databases.collect::<Vec<_>>(),
        });
        // Only where there is one, so that a list without tokens is as it always was.
        if let Some(token) = &role.token {
            written["token"] = json!(token);
        }
        written
    });
    let list = json!({ "format": FORMAT, "roles": roles.collect::<Vec<_>>() });
    let mut bytes = serde_json::to_vec_pretty(&list).expect("only has texts");
    bytes.push(b'\n');
    bytes
}

fn read(bytes: &[u8]) -> Result<Vec<Role>, String> {
    let damaged = || "is damaged".to_owned();
    let list: Json = serde_json::from_slice(bytes).map_err(|_| damaged())?;
    match list.get("format").and_then(Json::as_u64) {
        Some(FORMAT) => {}
        Some(_) => return Err("is from a newer version of this program".to_owned()),
        None => return Err(damaged()),
    }
    let roles = list.get("roles").and_then(Json::as_array);
    let roles = roles.ok_or_else(damaged)?.iter().map(read_role);
    roles.collect::<Option<_>>().ok_or_else(damaged)
}

fn read_role(role: &Json) -> Option<Role> {
    let role = role.as_object()?;
    let text = |of: &Map<String, Json>, key: &str| Some(of.get(key)?.as_str()?.to_owned());
    let everywhere = match role.get("all_databases")? {
        Json::Null => None,
        level => Some(level_of(level.as_str()?)?),
    };
    let databases = role.get("databases")?.as_array()?.iter().map(|grant| {
        let grant = grant.as_object()?;
        let level = level_of(grant.get("level")?.as_str()?)?;
        Some((text(grant, "name")?, (text(grant, "id")?, level)))
    });
    Some(Role {
        name: text(role, "name")?,
        password: text(role, "password")?,
        is_admin: role.get("admin")?.as_bool()?,
        everywhere,
        databases: databases.collect::<Option<_>>()?,
        token: match role.get("token") {
            None => None,
            Some(token) => Some(token.as_str()?.to_owned()),
        },
    })
}

/// A level in a database. An admin is one of the whole server.
pub fn level_of(name: &str) -> Option<Level> {
    [Level::Reader, Level::Editor]
        .into_iter()
        .find(|level| level.name() == name)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;

    struct Directory(PathBuf);

    impl Directory {
        fn new(name: &str) -> Self {
            let name = format!("visaldb-roles-{}-{name}", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }

        fn objects(&self) -> Objects {
            Objects::open_directory(&self.0).unwrap().within(KEYS)
        }

        fn files(&self) -> Vec<String> {
            let all = fs::read_dir(self.0.join(KEYS)).unwrap();
            let all = all.map(|file| file.unwrap().file_name().into_string().unwrap());
            let mut all: Vec<_> = all.collect();
            all.sort();
            all
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn admin(name: &str) -> Role {
        let mut role = Role::new(name.to_owned(), "secret").unwrap();
        role.is_admin = true;
        role
    }

    fn names(roles: &Roles) -> Vec<String> {
        roles.list().into_iter().map(|role| role.name).collect()
    }

    fn reason(result: Result<(), Refusal>) -> String {
        result.expect_err("it worked").1
    }

    #[test]
    fn a_change_replaces_the_list_and_is_there_after_a_restart() {
        let directory = Directory::new("restart");
        let roles = Roles::open(directory.objects(), None).unwrap();
        assert!(!roles.has_users() && roles.is_admin("anyone"));
        roles.create(admin("root")).unwrap();
        let ana = Role::new("ana".to_owned(), "secret").unwrap();
        roles.create(ana).unwrap();
        let ana = ["ana".to_owned()];
        roles
            .update(&ana, |role| role.grant(Some(("shop", "1")), Level::Editor))
            .unwrap();
        roles
            .update(&ana, |role| role.grant(None, Level::Reader))
            .unwrap();
        assert_eq!(directory.files(), [key(4)]);
        drop(roles);

        let roles = Roles::open(directory.objects(), None).unwrap();
        assert_eq!(names(&roles), ["ana", "root"]);
        assert!(roles.is_admin("root") && !roles.is_admin("ana") && !roles.is_admin("anyone"));
        // The higher one wins, and a database with the same name is another one.
        assert_eq!(roles.level("ana", "shop", "1"), Some(Level::Editor));
        assert_eq!(roles.level("ana", "shop", "2"), Some(Level::Reader));
        assert_eq!(roles.level("nobody", "shop", "1"), None);
        assert!(roles.users().unwrap().check("ana", "secret"));
        assert!(!roles.users().unwrap().check("ana", "other"));
    }

    #[test]
    fn someone_can_always_let_others_in() {
        let directory = Directory::new("last");
        let roles = Roles::open(directory.objects(), None).unwrap();
        let ana = Role::new("ana".to_owned(), "secret").unwrap();
        assert!(reason(roles.create(ana)).contains("first role has to be an admin"));
        assert!(!roles.has_users());
        roles.create(admin("root")).unwrap();
        let root = ["root".to_owned()];
        assert!(reason(roles.remove(&root, false)).contains("last admin"));
        let demote = |role: &mut Role| {
            role.is_admin = false;
            Ok(())
        };
        assert!(reason(roles.update(&root, demote)).contains("last admin"));
        roles.create(admin("other")).unwrap();
        roles.remove(&root, false).unwrap();
        assert_eq!(names(&roles), ["other"]);
    }

    #[test]
    fn those_of_the_config_only_change_there() {
        let directory = Directory::new("config");
        let config = HashMap::from([("app".to_owned(), Verifier::new("plain").unwrap())]);
        let roles = Roles::open(directory.objects(), Some(config)).unwrap();
        assert!(roles.is_admin("app"));
        // It is an admin, so the first in storage needs not be one.
        let ana = Role::new("ana".to_owned(), "secret").unwrap();
        roles.create(ana).unwrap();
        let app = ["app".to_owned()];
        assert!(reason(roles.create(admin("app"))).contains("already exists"));
        assert!(reason(roles.remove(&app, true)).contains("in the config"));
        assert!(reason(roles.update(&app, |_| Ok(()))).contains("in the config"));
    }

    #[test]
    fn a_list_that_cannot_be_read_is_not_one_without_users() {
        let directory = Directory::new("damaged");
        let roles = Roles::open(directory.objects(), None).unwrap();
        roles.create(admin("root")).unwrap();
        drop(roles);
        let path = directory.0.join(KEYS).join(key(1));
        let good = fs::read_to_string(&path).unwrap();
        for (bad, expected) in [
            (String::new(), "damaged"),
            (good[..good.len() / 2].to_owned(), "damaged"),
            ("{}".to_owned(), "damaged"),
            (r#"{ "format": 1 }"#.to_owned(), "damaged"),
            (good.replace("SCRAM-SHA-256$", "SCRAM-SHA-256$x"), "damaged"),
            (good.replace("\"admin\": true", "\"admin\": 1"), "damaged"),
            (
                good.replace("\"format\": 1", "\"format\": 2"),
                "newer version",
            ),
        ] {
            fs::write(&path, &bad).unwrap();
            let error = Roles::open(directory.objects(), None).err();
            let error = error.unwrap_or_else(|| panic!("opened {bad}")).to_string();
            assert!(error.contains(expected), "{bad}: {error}");
        }
    }

    /// Numbers of old lists are free again, so creating one does not show that it is the newest.
    #[test]
    fn a_number_that_was_used_before_is_not_the_newest_list() {
        let directory = Directory::new("stale");
        let objects = directory.objects();
        let ours = Roles::open(objects.within(""), None).unwrap();
        let theirs = Roles::open(objects.within(""), None).unwrap();
        for name in ["a", "b", "c"] {
            theirs.create(admin(name)).unwrap();
        }
        assert_eq!(directory.files(), [key(3)]);
        // As if we had looked before the second one was created.
        assert!(!ours.save(2, &[admin("lost")]).unwrap());
        assert_eq!(directory.files(), [key(3)]);
        // A whole change looks again.
        ours.create(admin("d")).unwrap();
        assert_eq!(names(&ours), ["a", "b", "c", "d"]);
        // Another list with the same number.
        assert!(!theirs.save(4, &[admin("e")]).unwrap());
        // The answer was lost, but it is ours.
        let same = ours.state().stored.clone();
        assert!(ours.save(4, &same).unwrap());
    }

    #[test]
    fn a_token_is_of_one_role_until_it_is_replaced() {
        let directory = Directory::new("token");
        let roles = Roles::open(directory.objects(), None).unwrap();
        roles.create(admin("root")).unwrap();
        roles
            .create(Role::for_token("agent".to_owned()).unwrap())
            .unwrap();
        let agent = ["agent".to_owned()];
        let (first, second) = (new_token(), new_token());
        let set = |roles: &Roles, token: Option<&str>| {
            let change = |role: &mut Role| {
                role.set_token(token);
                Ok(())
            };
            roles.update(&agent, change).unwrap();
        };
        assert!(first.starts_with("vdb_") && first.len() == 47 && first != second);
        assert_eq!(roles.of_token(&first), None);
        set(&roles, Some(&first));
        assert_eq!(roles.of_token(&first).as_deref(), Some("agent"));
        // The token is not in the file, and it is still the role's after a restart.
        let path = directory.0.join(KEYS).join(key(3));
        let written = fs::read_to_string(path).unwrap();
        assert!(
            written.contains("\"token\"") && !written.contains(&first),
            "{written}"
        );
        drop(roles);
        let roles = Roles::open(directory.objects(), None).unwrap();
        assert_eq!(roles.of_token(&first).as_deref(), Some("agent"));
        assert_eq!(roles.of_token(&first[..40]), None);
        assert_eq!(roles.of_token(""), None);
        // Nobody knows the password of such a role.
        assert!(!roles.users().unwrap().check("agent", ""));

        set(&roles, Some(&second));
        assert_eq!(roles.of_token(&first), None);
        assert_eq!(roles.of_token(&second).as_deref(), Some("agent"));
        set(&roles, None);
        assert_eq!(roles.of_token(&second), None);
        set(&roles, Some(&second));
        roles.remove(&agent, false).unwrap();
        assert_eq!(roles.of_token(&second), None);
    }

    #[test]
    fn a_grant_never_takes_away() {
        let mut role = Role::new("ana".to_owned(), "secret").unwrap();
        let shop = Some(("shop", "1"));
        role.grant(shop, Level::Reader).unwrap();
        role.grant(shop, Level::Editor).unwrap();
        assert!(reason(role.grant(shop, Level::Reader)).contains("REVOKE editor first"));
        assert!(reason(role.revoke(shop, Level::Reader)).contains("is not reader"));
        role.revoke(shop, Level::Editor).unwrap();
        role.grant(None, Level::Reader).unwrap();
        let error = reason(role.revoke(shop, Level::Reader));
        assert!(error.contains("no exceptions"), "{error}");
        // One of a database that is gone does not count.
        role.grant(Some(("shop", "0")), Level::Editor).unwrap();
        role.grant(shop, Level::Reader).unwrap();
    }
}
