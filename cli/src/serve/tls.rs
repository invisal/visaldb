//! Encrypted connections.
//!
//! The files of the certificate are read again when they change, so that a renewed one is used
//! without a restart. Connections that are open keep theirs.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write as _},
    net::IpAddr,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use pgwire::{
    api::auth::sasl::scram::ScramAuth,
    tokio::{
        TlsAcceptor,
        tokio_rustls::rustls::{
            ServerConfig,
            crypto::aws_lc_rs,
            pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
        },
    },
};

use crate::password::Users;

/// The files are looked at when a client connects, but not more often than this.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// What clients say that they speak, when they start with TLS at once.
const PROTOCOL: &[u8] = b"postgresql";

/// What browsers say that they speak, for the admin pages.
const WEB_PROTOCOL: &[u8] = b"http/1.1";

/// Where the certificate is, in PEM.
#[derive(Clone, Debug, PartialEq)]
pub struct TlsFiles {
    /// The certificate, and after it those that lead to one that clients trust.
    pub certificate: PathBuf,
    pub key: PathBuf,
}

impl TlsFiles {
    /// The certificate that the server makes itself, in this directory, if it has none yet.
    /// It encrypts what is sent, but clients cannot check who the server is.
    pub fn own(directory: &Path) -> Result<Self, String> {
        let directory = directory.join(".tls");
        let files = Self {
            certificate: directory.join("server.crt"),
            key: directory.join("server.key"),
        };
        if files.certificate.exists() {
            return Ok(files);
        }
        let failed = |error: &dyn std::fmt::Display| {
            format!(
                "cannot make a certificate in {}: {error}",
                directory.display()
            )
        };
        let key = rcgen::KeyPair::generate().map_err(|error| failed(&error))?;
        let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
            .and_then(|parameters| parameters.self_signed(&key))
            .map_err(|error| failed(&error))?;
        fs::create_dir_all(&directory).map_err(|error| failed(&error))?;
        // The certificate last, as it says that both are there.
        for (path, text) in [
            (&files.key, key.serialize_pem()),
            (&files.certificate, certificate.pem()),
        ] {
            write_secret(path, &text).map_err(|error| failed(&error))?;
        }
        println!(
            "TLS: made the certificate {}. It encrypts, but clients cannot check that this is \
             the right server: for that, a config can have \"tls\" with another",
            files.certificate.display()
        );
        Ok(files)
    }

    fn read(&self) -> Result<Contents, String> {
        let read = |path: &PathBuf| {
            fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))
        };
        Ok(Contents {
            certificate: read(&self.certificate)?,
            key: read(&self.key)?,
        })
    }

    fn load(&self, contents: &Contents) -> Result<Identity, String> {
        let (certificate, key) = (self.certificate.display(), self.key.display());
        let chain = CertificateDer::pem_slice_iter(&contents.certificate);
        let chain = chain.collect::<Result<Vec<_>, _>>();
        let chain = chain.map_err(|error| format!("{certificate} is damaged: {error}"))?;
        if chain.is_empty() {
            return Err(format!("{certificate} has no certificate in PEM"));
        }
        let secret = PrivateKeyDer::from_pem_slice(&contents.key)
            .map_err(|error| format!("{key} has no key in PEM that can be used: {error}"))?;
        // Chosen here, as rustls cannot choose if other crates have asked for several.
        let provider = Arc::new(aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?
            .with_no_client_auth()
            .with_single_cert(chain, secret);
        let mut config =
            config.map_err(|error| format!("cannot use {certificate} with {key}: {error}"))?;
        let mut web = config.clone();
        web.alpn_protocols = vec![WEB_PROTOCOL.to_vec()];
        config.alpn_protocols = vec![PROTOCOL.to_vec()];
        // Not possible with some kinds, such as Ed25519. Then clients log in without it.
        let mut scram = ScramAuth::<()>::new(Arc::new(Users::new(Default::default())));
        let can_bind = scram.configure_certificate(&contents.certificate).is_ok();
        Ok(Identity {
            acceptor: TlsAcceptor::from(Arc::new(config)),
            web: TlsAcceptor::from(Arc::new(web)),
            binding: can_bind.then(|| contents.certificate.as_slice().into()),
        })
    }
}

/// Writes a file that only this user can read, all of it or nothing.
fn write_secret(path: &Path, text: &str) -> io::Result<()> {
    let temporary = path.with_extension("new");
    // From a try that did not finish. It would keep who can read it.
    let _ = fs::remove_file(&temporary);
    let mut options = OpenOptions::new();
    let mut file = options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&temporary, path)
}

#[derive(PartialEq)]
struct Contents {
    certificate: Vec<u8>,
    key: Vec<u8>,
}

/// What a connection needs to show who the server is.
#[derive(Clone)]
pub struct Identity {
    pub acceptor: TlsAcceptor,
    /// The same certificate, for the admin pages.
    pub web: TlsAcceptor,
    /// The certificate that a login is bound to, so that nobody in between can pass it on.
    pub binding: Option<Arc<[u8]>>,
}

pub struct Tls {
    files: TlsFiles,
    /// Whether other computers may also connect without TLS.
    is_optional: bool,
    loaded: Mutex<Loaded>,
}

struct Loaded {
    identity: Identity,
    /// What the files had, also if it could not be used.
    contents: Contents,
    looked: Instant,
    /// The last thing that went wrong, so that it is only reported once.
    problem: Option<String>,
}

impl Tls {
    pub fn load(files: TlsFiles, is_optional: bool) -> Result<Self, String> {
        let contents = files.read()?;
        let identity = files.load(&contents)?;
        Ok(Self {
            files,
            is_optional,
            loaded: Mutex::new(Loaded {
                identity,
                contents,
                looked: Instant::now(),
                problem: None,
            }),
        })
    }

    /// Whether this client must use TLS.
    pub fn is_needed(&self, client: IpAddr) -> bool {
        // An IPv4 address looks different on a socket for both kinds.
        !self.is_optional && !client.to_canonical().is_loopback()
    }

    /// For a new connection. If the files changed and cannot be used, such as when only one of
    /// them is new yet, it goes on with what it had.
    pub fn identity(&self) -> Identity {
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        if loaded.looked.elapsed() < LOOK_EVERY {
            return loaded.identity.clone();
        }
        loaded.looked = Instant::now();
        let problem = match self.files.read() {
            Ok(contents) if contents == loaded.contents => return loaded.identity.clone(),
            Ok(contents) => {
                let new = self.files.load(&contents);
                loaded.contents = contents;
                match new {
                    Ok(identity) => {
                        eprintln!("TLS: using the new {}", self.files.certificate.display());
                        loaded.identity = identity;
                        None
                    }
                    Err(problem) => Some(problem),
                }
            }
            Err(problem) => Some(problem),
        };
        if let Some(problem) = &problem
            && loaded.problem.as_ref() != Some(problem)
        {
            eprintln!("TLS: {problem}. Still using the certificate from before");
        }
        loaded.problem = problem;
        loaded.identity.clone()
    }
}
