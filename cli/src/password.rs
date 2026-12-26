//! Passwords of users, as SCRAM-SHA-256 of PostgreSQL has them: the server never sees the
//! password, and a config can have a text that only lets the server check it.

use std::{
    collections::HashMap,
    fmt,
    hash::{BuildHasher, RandomState},
    io::{self, BufRead, IsTerminal},
};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use pgwire::{
    api::auth::{
        AuthSource, LoginInfo, Password,
        sasl::scram::{MAX_SCRAM_ITERATIONS, SCRAM_ITERATIONS, ScramSecret, gen_salted_password},
    },
    error::{PgWireError, PgWireResult},
};

use crate::{Failure, HELP};

/// In front of what checks a password, as in PostgreSQL.
const SCHEME: &str = "SCRAM-SHA-256$";

/// Of SHA-256.
const KEY_BYTES: usize = 32;

/// What checks a password. It cannot be used to log in.
#[derive(Clone)]
pub struct Verifier {
    iterations: usize,
    salt: Vec<u8>,
    stored_key: Vec<u8>,
    server_key: Vec<u8>,
}

impl Verifier {
    /// From what `visaldb password` prints, or from a password.
    pub fn new(text: &str) -> Result<Self, &'static str> {
        if let Some(parts) = text.strip_prefix(SCHEME) {
            let reason = "\"password\" is damaged: copy all of what `visaldb password` prints";
            return Self::parse(parts).ok_or(reason);
        }
        Self::derive(text).ok_or("\"password\" cannot be used")
    }

    /// Reads `iterations:salt$stored key:server key`.
    fn parse(parts: &str) -> Option<Self> {
        let (salting, keys) = parts.split_once('$')?;
        let (iterations, salt) = salting.split_once(':')?;
        let (stored_key, server_key) = keys.split_once(':')?;
        let iterations = iterations.parse().ok()?;
        let is_allowed = (1..=MAX_SCRAM_ITERATIONS).contains(&iterations);
        let key = |text| {
            STANDARD
                .decode(text)
                .ok()
                .filter(|key| key.len() == KEY_BYTES)
        };
        Some(Self {
            iterations: is_allowed.then_some(iterations)?,
            salt: STANDARD.decode(salt).ok().filter(|salt| !salt.is_empty())?,
            stored_key: key(stored_key)?,
            server_key: key(server_key)?,
        })
    }

    fn derive(password: &str) -> Option<Self> {
        let salt = rand::random::<[u8; 16]>().to_vec();
        let salted = gen_salted_password(password, &salt, SCRAM_ITERATIONS).ok()?;
        match ScramSecret::verifier_from_salted_password(salt, salted, SCRAM_ITERATIONS) {
            ScramSecret::Verifier {
                salt,
                iterations,
                stored_key,
                server_key,
            } => Some(Self {
                iterations,
                salt,
                stored_key,
                server_key,
            }),
            ScramSecret::SaltedPassword { .. } => None,
        }
    }

    /// Whether this is the password. Takes as long as a login, on purpose.
    pub fn check(&self, password: &str) -> bool {
        let Ok(salted) = gen_salted_password(password, &self.salt, self.iterations) else {
            return false;
        };
        let secret =
            ScramSecret::verifier_from_salted_password(self.salt.clone(), salted, self.iterations);
        match secret {
            ScramSecret::Verifier { stored_key, .. } => same_bytes(&stored_key, &self.stored_key),
            ScramSecret::SaltedPassword { .. } => false,
        }
    }

    fn secret(&self) -> ScramSecret {
        ScramSecret::Verifier {
            salt: self.salt.clone(),
            iterations: self.iterations,
            stored_key: self.stored_key.clone(),
            server_key: self.server_key.clone(),
        }
    }
}

/// In the same time whichever byte differs, so that the time does not tell how much was right.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |differ, (a, b)| differ | (a ^ b)) == 0
}

impl fmt::Display for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [salt, stored, server] =
            [&self.salt, &self.stored_key, &self.server_key].map(|bytes| STANDARD.encode(bytes));
        write!(f, "{SCHEME}{}:{salt}${stored}:{server}", self.iterations)
    }
}

impl fmt::Debug for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Verifier")
    }
}

/// The users of a database.
#[derive(Debug)]
pub struct Users {
    users: HashMap<String, Verifier>,
    /// Makes the salt of users that do not exist.
    hasher: RandomState,
}

impl Users {
    pub fn new(users: HashMap<String, Verifier>) -> Self {
        let hasher = RandomState::new();
        Self { users, hasher }
    }

    /// Others, with the same answers for those that do not exist.
    pub fn with(&self, users: HashMap<String, Verifier>) -> Self {
        let hasher = self.hasher.clone();
        Self { users, hasher }
    }

    /// The verifier as a text, which changes with the password.
    pub fn verifier(&self, name: &str) -> Option<String> {
        self.users.get(name).map(Verifier::to_string)
    }
}

impl Users {
    /// Whether this user has this password. Takes as long for a user that does not exist.
    pub fn check(&self, name: &str, password: &str) -> bool {
        match self.users.get(name) {
            Some(verifier) => verifier.check(password),
            None => {
                // Random keys, which no password has.
                let nobody = Verifier {
                    iterations: SCRAM_ITERATIONS,
                    salt: rand::random::<[u8; 16]>().to_vec(),
                    stored_key: rand::random::<[u8; KEY_BYTES]>().to_vec(),
                    server_key: Vec::new(),
                };
                nobody.check(password);
                false
            }
        }
    }
}

#[async_trait]
impl AuthSource for Users {
    /// Only for other ways to log in.
    async fn get_password(&self, _login: &LoginInfo) -> PgWireResult<Password> {
        let reason = "only SCRAM-SHA-256 is supported";
        Err(PgWireError::InvalidScramMessage(reason.to_owned()))
    }

    async fn get_scram_secret(&self, login: &LoginInfo) -> PgWireResult<(ScramSecret, Option<()>)> {
        let name = login.user().unwrap_or_default();
        if let Some(verifier) = self.users.get(name) {
            return Ok((verifier.secret(), None));
        }
        // As in PostgreSQL, it looks as if the password was wrong. The salt is always the same
        // for a name, or trying twice would tell.
        let half = |part: u8| self.hasher.hash_one((name, part)).to_le_bytes();
        let nobody = ScramSecret::Verifier {
            salt: [half(0), half(1)].concat(),
            iterations: SCRAM_ITERATIONS,
            stored_key: rand::random::<[u8; KEY_BYTES]>().to_vec(),
            server_key: rand::random::<[u8; KEY_BYTES]>().to_vec(),
        };
        Ok((nobody, None))
    }
}

/// Asks for a password, and prints what a config can have for it.
pub fn run(arguments: &[String]) -> Result<(), Failure> {
    if !arguments.is_empty() {
        // Others on this computer see arguments.
        return Err(format!("password reads the password from the input\n\n{HELP}").into());
    }
    let password = if io::stdin().is_terminal() {
        let password = rpassword::prompt_password("Password: ")?;
        if rpassword::prompt_password("Again: ")? != password {
            return Err("the passwords are not the same".into());
        }
        password
    } else {
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    };
    if password.is_empty() {
        return Err("the password is empty".into());
    }
    let verifier = Verifier::derive(&password).ok_or("this password cannot be used")?;
    println!("{verifier}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_printed_can_be_read() {
        let verifier = Verifier::new("secret").unwrap();
        let text = verifier.to_string();
        assert_eq!(Verifier::new(&text).unwrap().to_string(), text);
        // Another salt each time.
        assert_ne!(Verifier::new("secret").unwrap().to_string(), text);
    }

    #[test]
    fn a_verifier_checks_a_password() {
        let verifier = Verifier::new("secret").unwrap();
        assert!(verifier.check("secret"));
        for wrong in ["", "Secret", "secret ", "secre"] {
            assert!(!verifier.check(wrong), "{wrong:?}");
        }
        // Also when it was read from what `visaldb password` printed.
        let read = Verifier::new(&verifier.to_string()).unwrap();
        assert!(read.check("secret") && !read.check("other"));
    }

    #[test]
    fn a_damaged_verifier_is_not_taken_for_a_password() {
        let text = Verifier::new("secret").unwrap().to_string();
        for damaged in [&text[..text.len() - 5], &text[..20], SCHEME] {
            assert!(Verifier::new(damaged).is_err(), "{damaged}");
        }
        assert!(Verifier::new(&text.replace("$4096:", "$0:")).is_err());
    }
}
