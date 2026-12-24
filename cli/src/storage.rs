//! Where the objects of the databases are: in a directory, or in S3. Both keep a database the
//! same way, as segments, so both can go back in time.

use std::path::Path;

use visaldb::{
    Error, Result,
    store::{DirObjects, ObjectStore, Put, S3Store},
};
use visaldb_s3::S3Objects;

pub type Storage = S3Store<Objects>;

pub enum Objects {
    Dir(DirObjects),
    S3(S3Objects),
}

impl Objects {
    /// Opens a directory, or creates it. Only one program can have it open.
    pub fn open_directory(path: &Path) -> std::result::Result<Self, String> {
        let show = path.display();
        DirObjects::open(path)
            .map(Self::Dir)
            .map_err(|error| match error {
                Error::Io(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    format!("{show} is in use by another program")
                }
                error => format!("cannot use {show}: {error}"),
            })
    }

    /// The objects whose keys start with `prefix`, with keys that leave it out.
    pub fn within(&self, prefix: &str) -> Self {
        match self {
            Self::Dir(objects) => Self::Dir(objects.within(prefix)),
            Self::S3(objects) => Self::S3(objects.within(prefix)),
        }
    }
}

/// Calls the same function of the objects that they are.
macro_rules! forward {
    ($self:ident.$function:ident($($argument:expr),*)) => {
        match $self {
            Self::Dir(objects) => objects.$function($($argument),*).await,
            Self::S3(objects) => objects.$function($($argument),*).await,
        }
    };
}

impl ObjectStore for Objects {
    async fn put_new(&self, key: &str, bytes: Vec<u8>) -> Result<Put> {
        forward!(self.put_new(key, bytes))
    }

    async fn put_file(&self, key: &str, path: &Path, length: u64) -> Result<Put> {
        forward!(self.put_file(key, path, length))
    }

    async fn get_range(&self, key: &str, start: u64, length: u64) -> Result<Option<Vec<u8>>> {
        forward!(self.get_range(key, start, length))
    }

    async fn list(&self, prefix: &str, after: Option<&str>) -> Result<Vec<String>> {
        forward!(self.list(prefix, after))
    }

    async fn list_sizes(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        forward!(self.list_sizes(prefix))
    }

    async fn delete(&self, keys: &[String]) -> Result<()> {
        forward!(self.delete(keys))
    }
}
