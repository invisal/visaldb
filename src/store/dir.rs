//! Objects in a directory on a local disk, so that a database on one computer is kept the same
//! way as one in S3, with its history.
//!
//! The key `segment/00000000000000000042` is the file `<root>/segment/00000000000000000042`.
//! An object is written to a temporary file and synced first, and only then gets its name, with a
//! hard link: that fails if the name is taken, which is `If-None-Match: *`. So an object is
//! always complete, and never changes.
//!
//! Names that start with a dot are not objects: temporary files and the lock.
//!
//! I/O is blocking, so the futures here finish on the first poll.

use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::{Error, ObjectStore, Put, Result, object::read_start, s3::disk::Disk};

const LOCK: &str = ".lock";
const TEMPORARY_END: &str = ".tmp";

/// The objects in a directory. Clones and [`DirObjects::within`] share the same lock, which
/// only one process can have.
#[derive(Clone)]
pub struct DirObjects {
    root: PathBuf,
    /// Put in front of every key, like the prefix of a bucket.
    prefix: String,
    /// In tests, it can be one that fails, and that loses what was not synced.
    disk: Disk,
    _lock: Arc<File>,
}

impl DirObjects {
    /// Opens the directory, or creates it. Fails if another process has it open.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        Self::open_on(Disk::default(), root)
    }

    pub(crate) fn open_on(disk: Disk, root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        create_directories(&disk, &root)?;
        // A crash may have come just after it was created. Often someone else made it, and then
        // this may not be allowed.
        match disk.sync_directory(parent(&root)) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            result => result?,
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join(LOCK))?;
        lock.try_lock().map_err(io::Error::from)?;
        make_safe(&disk, &root)?;
        Ok(Self {
            root,
            prefix: String::new(),
            disk,
            _lock: Arc::new(lock),
        })
    }

    /// The objects whose keys start with `prefix`, with keys that leave it out.
    pub fn within(&self, prefix: &str) -> Self {
        Self {
            root: self.root.clone(),
            prefix: format!("{}{prefix}", self.prefix),
            disk: self.disk.clone(),
            _lock: self._lock.clone(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, key: &str) -> Result<PathBuf> {
        let key = format!("{}{key}", self.prefix);
        let parts: Vec<_> = key.split('/').collect();
        let is_plain = |part: &&str| !part.is_empty() && *part != "." && *part != "..";
        let name = parts.last().copied().unwrap_or_default();
        if !parts.iter().all(is_plain) || name.starts_with('.') {
            return Err(Error::InvalidSetting(format!(
                "{key:?} cannot be the key of an object in a directory"
            )));
        }
        Ok(self.root.join(key))
    }
}

/// Creates the directories that are missing, and syncs the one that has each, so that their
/// names survive a power failure.
fn create_directories(disk: &Disk, path: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut at = path;
    while !at.as_os_str().is_empty() && !at.is_dir() {
        missing.push(at);
        at = at.parent().unwrap_or(Path::new(""));
    }
    for directory in missing.into_iter().rev() {
        // Also if someone else created it meanwhile: their sync may fail.
        disk.create_directory(directory)?;
        if let Err(error) = disk.sync_directory(parent(directory)) {
            // Or the next put finds it, and takes its name for safe.
            let _ = disk.remove_directory(directory);
            return Err(error);
        }
    }
    Ok(())
}

fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Deletes what writes that a crash interrupted left behind, and syncs every directory: a crash
/// may have come before the sync of a name that can be read now, and a store builds on what it
/// finds (see `docs/lessons/049-a-name-that-can-be-read.md`).
fn make_safe(disk: &Disk, directory: &Path) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if entry.file_type()?.is_dir() {
            make_safe(disk, &entry.path())?;
        } else if name.starts_with('.') && name.ends_with(TEMPORARY_END) {
            disk.remove(&entry.path())?;
        }
    }
    disk.sync_directory(directory)
}

/// Adds the keys of the objects in `directory`, whose key starts with `key`.
fn walk(directory: &Path, key: &str, keys: &mut Vec<String>) -> io::Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if entry.file_type()?.is_dir() {
            walk(&entry.path(), &format!("{key}{name}/"), keys)?;
        } else if !name.starts_with('.') {
            keys.push(format!("{key}{name}"));
        }
    }
    Ok(())
}

fn is_not_found(error: &io::Error) -> bool {
    // A part of the path that is a file, not a directory, also means there is no such object.
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

impl DirObjects {
    fn put_new_now(&self, key: &str, bytes: &[u8]) -> Result<Put> {
        let path = self.path(key)?;
        let directory = parent(&path);
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let random = u64::from_le_bytes(random_bytes()?);
        let temporary = directory.join(format!(".{name}.{random:016x}{TEMPORARY_END}"));
        let written = (|| {
            let create = || {
                create_directories(&self.disk, directory)?;
                self.disk.create_new(&temporary)
            };
            // A delete can remove the directory once it is empty, also right after it was
            // created here.
            let file = create().or_else(|error| match error.kind() {
                io::ErrorKind::NotFound => create(),
                _ => Err(error),
            })?;
            file.write_all_at(bytes, 0)?;
            // Before it has its name, so that an object is never torn. If this fails, it never
            // gets one.
            file.sync_all()
        })();
        if let Err(error) = written {
            let _ = self.disk.remove(&temporary);
            return Err(error.into());
        }
        let linked = self.disk.link(&temporary, &path);
        let _ = self.disk.remove(&temporary);
        self.finish_put(&path, linked)
    }

    /// Gives the file a second name, instead of writing it again: a large write to the disk
    /// that also has the local log makes every commit wait.
    fn put_file_now(&self, key: &str, from: &Path, length: u64) -> Result<Put> {
        let path = self.path(key)?;
        let link = || {
            let file = self.disk.open(from)?;
            // Only the end can be missing on the disk, as the rest was synced.
            file.set_length(length)?;
            file.sync_all()?;
            create_directories(&self.disk, parent(&path))?;
            self.disk.link(from, &path)
        };
        match link() {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                // Such as a file on another disk.
                self.put_new_now(key, &read_start(from, length)?)
            }
            linked => self.finish_put(&path, linked),
        }
    }

    /// `linked` says whether the object got its name.
    fn finish_put(&self, path: &Path, linked: io::Result<()>) -> Result<Put> {
        match linked {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(Put::Exists),
            Err(error) => return Err(error.into()),
        }
        if let Err(error) = self.disk.sync_directory(parent(path)) {
            // The name may be on the disk or not, and a later sync would not tell (see
            // `docs/lessons/001-failed-sync.md`). Without it, the store sends the same bytes again,
            // which then are synced. It may still come back after a power failure: then it
            // arrived, as a request to S3 can.
            let _ = self.disk.remove(path);
            return Err(error.into());
        }
        Ok(Put::Created)
    }

    fn get_range_now(&self, key: &str, start: u64, length: u64) -> Result<Option<Vec<u8>>> {
        let file = match File::open(self.path(key)?) {
            Ok(file) => file,
            Err(error) if is_not_found(&error) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let size = file.metadata()?.len();
        let start = start.min(size);
        let length = length.min(size - start);
        let mut bytes = vec![0; usize::try_from(length).map_err(io::Error::other)?];
        file.read_exact_at(&mut bytes, start)?;
        Ok(Some(bytes))
    }

    fn list_now(&self, prefix: &str, after: Option<&str>) -> Result<Vec<String>> {
        let full = format!("{}{prefix}", self.prefix);
        // Only the directory that has the prefix is read.
        let folder = &full[..full.rfind('/').map_or(0, |end| end + 1)];
        let mut keys = Vec::new();
        walk(&self.root.join(folder), folder, &mut keys)?;
        let after = after.map(|after| format!("{}{after}", self.prefix));
        keys.retain(|key| key.starts_with(&full) && after.as_ref().is_none_or(|after| key > after));
        keys.sort_unstable();
        let start = self.prefix.len();
        Ok(keys
            .into_iter()
            .map(|key| key[start..].to_owned())
            .collect())
    }

    fn delete_now(&self, keys: &[String]) -> Result<()> {
        let mut directories = Vec::new();
        for key in keys {
            let path = self.path(key)?;
            match self.disk.remove(&path) {
                Ok(()) => {}
                Err(error) if is_not_found(&error) => continue,
                Err(error) => return Err(error.into()),
            }
            let directory = parent(&path).to_owned();
            if !directories.contains(&directory) {
                directories.push(directory);
            }
        }
        // Before the next delete, which can count on this one, as reclaim does: it deletes
        // checkpoints before the segments that they need.
        for directory in &directories {
            self.disk.sync_directory(directory)?;
        }
        // Directories that are empty now, such as those of a dropped database. If one is not
        // removed, or comes back after a power failure, it is only empty.
        for directory in directories {
            let mut at = directory.as_path();
            let remove = |at: &Path| self.disk.remove_directory(at).is_ok();
            while at != self.root && at.starts_with(&self.root) && remove(at) {
                at = parent(at);
            }
        }
        Ok(())
    }
}

fn random_bytes() -> io::Result<[u8; 8]> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(bytes)
}

impl ObjectStore for DirObjects {
    async fn put_new(&self, key: &str, bytes: Vec<u8>) -> Result<Put> {
        self.put_new_now(key, &bytes)
    }

    async fn put_file(&self, key: &str, path: &Path, length: u64) -> Result<Put> {
        self.put_file_now(key, path, length)
    }

    async fn get_range(&self, key: &str, start: u64, length: u64) -> Result<Option<Vec<u8>>> {
        self.get_range_now(key, start, length)
    }

    async fn list(&self, prefix: &str, after: Option<&str>) -> Result<Vec<String>> {
        self.list_now(prefix, after)
    }

    async fn list_sizes(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        let mut sizes = Vec::new();
        for key in self.list_now(prefix, None)? {
            match fs::metadata(self.path(&key)?) {
                Ok(metadata) => sizes.push((key, metadata.len())),
                // Deleted meanwhile.
                Err(error) if is_not_found(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(sizes)
    }

    async fn delete(&self, keys: &[String]) -> Result<()> {
        self.delete_now(keys)
    }
}

#[cfg(test)]
mod on_fake_disk;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{TemporaryDirectory, run};

    #[test]
    fn creates_once() {
        let directory = TemporaryDirectory::new("dir-once");
        let objects = DirObjects::open(directory.path()).unwrap();
        let first = run(objects.put_new("s/a", vec![1, 2, 3])).unwrap();
        let second = run(objects.put_new("s/a", vec![9])).unwrap();
        assert_eq!((first, second), (Put::Created, Put::Exists));
        assert_eq!(run(objects.get("s/a")).unwrap(), Some(vec![1, 2, 3]));
        // No temporary file is left.
        let names: Vec<_> = fs::read_dir(directory.path().join("s")).unwrap().collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn reads_ranges_like_s3() {
        let directory = TemporaryDirectory::new("dir-ranges");
        let objects = DirObjects::open(directory.path()).unwrap();
        run(objects.put_new("a", (0..10).collect())).unwrap();
        let range = |start, length| run(objects.get_range("a", start, length)).unwrap();
        assert_eq!(range(2, 3), Some(vec![2, 3, 4]));
        assert_eq!(range(8, 5), Some(vec![8, 9]));
        assert_eq!(range(10, 1), Some(vec![]));
        assert_eq!(range(u64::MAX, u64::MAX), Some(vec![]));
        assert_eq!(run(objects.get("missing")).unwrap(), None);
        assert_eq!(run(objects.get("a/below")).unwrap(), None);
    }

    #[test]
    fn lists_in_order_after_a_key() {
        let directory = TemporaryDirectory::new("dir-list");
        let objects = DirObjects::open(directory.path()).unwrap();
        for key in ["s/3", "s/1", "t/1", "s/2", "r/9", "s/x/1", ".m/a"] {
            run(objects.put_new(key, Vec::new())).unwrap();
        }
        let list = |prefix, after| run(objects.list(prefix, after)).unwrap();
        assert_eq!(list("s/", None), ["s/1", "s/2", "s/3", "s/x/1"]);
        assert_eq!(list("s/", Some("s/1")), ["s/2", "s/3", "s/x/1"]);
        assert_eq!(list("s/x", None), ["s/x/1"]);
        assert_eq!(list(".m/", None), [".m/a"]);
        assert!(list("x/", None).is_empty());
        // The lock is not an object.
        assert_eq!(list("", None).len(), 7);
    }

    #[test]
    fn within_a_prefix() {
        let directory = TemporaryDirectory::new("dir-within");
        let objects = DirObjects::open(directory.path()).unwrap();
        let inner = objects.within("db/1/");
        run(inner.put_new("segment/1", vec![1])).unwrap();
        run(objects.put_new("db/2/segment/1", vec![2])).unwrap();
        assert_eq!(run(inner.list("", None)).unwrap(), ["segment/1"]);
        assert_eq!(run(objects.get("db/1/segment/1")).unwrap(), Some(vec![1]));
        run(inner.delete(&["segment/1".to_owned(), "missing".to_owned()])).unwrap();
        assert!(run(inner.list("", None)).unwrap().is_empty());
        assert_eq!(run(objects.list("db/", None)).unwrap(), ["db/2/segment/1"]);
        // What became empty is gone, and what is still needed stays.
        assert!(!directory.path().join("db/1").exists());
        run(objects.delete(&["db/2/segment/1".to_owned()])).unwrap();
        assert!(!directory.path().join("db").exists() && directory.path().exists());
        run(inner.put_new("segment/2", vec![2])).unwrap();
        assert_eq!(run(inner.get("segment/2")).unwrap(), Some(vec![2]));
    }

    #[test]
    fn refuses_keys_outside() {
        let directory = TemporaryDirectory::new("dir-keys");
        let objects = DirObjects::open(directory.path()).unwrap();
        for key in ["../a", "a//b", "/a", "a/.hidden", "", "a/"] {
            assert!(run(objects.put_new(key, Vec::new())).is_err(), "{key}");
        }
    }

    #[test]
    fn one_process_at_a_time() {
        let directory = TemporaryDirectory::new("dir-lock");
        let objects = DirObjects::open(directory.path()).unwrap();
        // The lock is per open file, so this is like another process.
        assert!(DirObjects::open(directory.path()).is_err());
        drop(objects);
        DirObjects::open(directory.path()).unwrap();
    }

    #[test]
    fn deletes_what_a_crash_left() {
        let directory = TemporaryDirectory::new("dir-left");
        fs::create_dir_all(directory.path().join("segment")).unwrap();
        let left = directory.path().join("segment/.1.0000000000000000.tmp");
        fs::write(&left, b"half").unwrap();
        DirObjects::open(directory.path()).unwrap();
        assert!(!left.exists());
    }

    /// The file has more than the object should have, as a log does.
    #[test]
    fn a_file_becomes_an_object_without_a_copy() {
        use std::os::unix::fs::MetadataExt;

        let directory = TemporaryDirectory::new("put-file");
        let objects = DirObjects::open(directory.path().join("objects")).unwrap();
        let path = directory.path().join("file");
        fs::write(&path, b"content and zeros").unwrap();
        assert_eq!(
            objects.put_file_now("log/1", &path, 7).unwrap(),
            Put::Created
        );
        assert_eq!(run(objects.get("log/1")).unwrap().unwrap(), b"content");
        let object = directory.path().join("objects/log/1");
        let inode = |path| fs::metadata(path).unwrap().ino();
        assert_eq!(inode(&object), inode(&path));

        // Trying again, and the file being deleted, do not change the object.
        assert_eq!(
            objects.put_file_now("log/1", &path, 7).unwrap(),
            Put::Exists
        );
        fs::remove_file(&path).unwrap();
        assert_eq!(run(objects.get("log/1")).unwrap().unwrap(), b"content");
    }
}
