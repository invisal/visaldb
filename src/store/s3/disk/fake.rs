//! A disk that knows what was not synced, and can lose it.
//!
//! The files are real ones, in a directory of the test, so reading needs nothing special. Next to
//! them, this remembers what a real disk would certainly have: only what was synced. When the power
//! fails, of the rest any part can be there, in blocks of 512 bytes, as nothing says in which order
//! a disk writes them. The same for names: one that was created, renamed or removed is only safe
//! once its directory was synced.
//!
//! An operation can also fail, or the program ends there. After a failed sync, what it should have
//! saved can still be read, but no later sync saves it, as on Linux (docs/lessons/001). That is only
//! so for the content of files. Names are kept in the journal of the file system, and if saving that
//! fails, we assume that it stops. So if a later sync of the directory works, they are safe.
//!
//! Otherwise it is as harsh as POSIX allows. Real file systems lose less, such as ext4, which keeps
//! the order of changes to names.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use super::DiskFile;
use crate::test_util::Random;

const BLOCK: usize = 512;

#[derive(Clone)]
pub struct FakeDisk(Arc<Mutex<State>>);

impl std::fmt::Debug for FakeDisk {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("FakeDisk")
    }
}

struct State {
    /// Everything is in here. This directory itself is safe.
    root: PathBuf,
    /// What is on the disk for certain.
    saved: BTreeMap<PathBuf, Node>,
    /// What a program sees.
    now: BTreeMap<PathBuf, Node>,
    /// Changes to names whose directory was not synced since.
    names: Vec<NameChange>,
    files: BTreeMap<u64, Content>,
    next_id: u64,
    /// The name of each operation so far.
    operations: Vec<&'static str>,
    plan: Option<(usize, DiskFailure)>,
    has_failed: bool,
    /// The program has ended, so nothing works any more.
    is_dead: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Node {
    Directory,
    File(u64),
}

#[derive(Clone, Debug)]
enum NameChange {
    Set(PathBuf, Node),
    Rename(PathBuf, PathBuf),
    Remove(PathBuf),
}

#[derive(Default)]
struct Content {
    saved: Vec<u8>,
    /// What was not synced.
    changes: Vec<ContentChange>,
}

enum ContentChange {
    Write(usize, Vec<u8>),
    Length(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskFailure {
    /// The operation returns an error. A write has written half of it.
    Error,
    /// The program ends before it, or halfway through a write.
    Kill,
}

const SIMULATED: &str = "simulated disk failure";

fn error() -> io::Error {
    io::Error::other(SIMULATED)
}

/// Whether a fake disk made this error up.
pub fn is_simulated(error: &io::Error) -> bool {
    error.to_string() == SIMULATED
}

impl NameChange {
    fn is_in(&self, directory: &Path) -> bool {
        let (Self::Set(path, _) | Self::Rename(path, _) | Self::Remove(path)) = self;
        path.parent() == Some(directory)
    }

    fn apply(&self, names: &mut BTreeMap<PathBuf, Node>) {
        match self {
            Self::Set(path, node) => {
                names.insert(path.clone(), *node);
            }
            Self::Rename(from, to) => {
                if let Some(node) = names.remove(from) {
                    names.insert(to.clone(), node);
                }
            }
            Self::Remove(path) => {
                names.remove(path);
            }
        }
    }
}

impl ContentChange {
    fn apply(&self, bytes: &mut Vec<u8>) {
        match self {
            Self::Write(at, new) => write_at(bytes, *at, new),
            Self::Length(length) => bytes.resize(*length, 0),
        }
    }
}

fn write_at(bytes: &mut Vec<u8>, at: usize, new: &[u8]) {
    if bytes.len() < at + new.len() {
        bytes.resize(at + new.len(), 0);
    }
    bytes[at..at + new.len()].copy_from_slice(new);
}

impl FakeDisk {
    /// Everything has to be in `root`, which is created.
    pub fn new(root: &Path) -> Self {
        fs::create_dir_all(root).unwrap();
        Self(Arc::new(Mutex::new(State {
            root: root.to_owned(),
            saved: BTreeMap::new(),
            now: BTreeMap::new(),
            names: Vec::new(),
            files: BTreeMap::new(),
            next_id: 1,
            operations: Vec::new(),
            plan: None,
            has_failed: false,
            is_dead: false,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Plans what goes wrong at the operation with this number, from 0 on.
    pub fn plan(&self, operation: usize, failure: DiskFailure) {
        self.lock().plan = Some((operation, failure));
    }

    pub fn operations(&self) -> Vec<&'static str> {
        self.lock().operations.clone()
    }

    pub fn has_failed(&self) -> bool {
        self.lock().has_failed
    }

    pub fn is_dead(&self) -> bool {
        self.lock().is_dead
    }

    /// The program starts again. It finds everything that it wrote, synced or not.
    pub fn restart(&self) {
        let mut state = self.lock();
        state.is_dead = false;
        state.plan = None;
    }

    /// The power fails, and then the program starts again. What was not synced can be there or not.
    pub fn lose_power(&self, random: &mut Random) {
        self.restart();
        let state = &mut *self.lock();
        // Sometimes nothing of it, and sometimes nearly all.
        let kept = random.below(5);
        let mut is_kept = || random.below(4) < kept;
        for change in std::mem::take(&mut state.names) {
            if is_kept() {
                change.apply(&mut state.saved);
            }
        }
        for content in state.files.values_mut() {
            for change in std::mem::take(&mut content.changes) {
                match change {
                    ContentChange::Write(at, bytes) => {
                        let mut start = 0;
                        while start < bytes.len() {
                            let end = ((at + start) / BLOCK + 1) * BLOCK - at;
                            let end = end.min(bytes.len());
                            if is_kept() {
                                write_at(&mut content.saved, at + start, &bytes[start..end]);
                            }
                            start = end;
                        }
                    }
                    length => {
                        if is_kept() {
                            length.apply(&mut content.saved);
                        }
                    }
                }
            }
        }
        // What is in a directory that is gone, is gone too.
        let names = state.saved.clone();
        let root = state.root.clone();
        state.saved.retain(|path, _| {
            let mut above = path.ancestors().skip(1).take_while(|path| *path != root);
            above.all(|path| names.get(path) == Some(&Node::Directory))
        });
        state.now = state.saved.clone();

        fs::remove_dir_all(&root).unwrap();
        fs::create_dir_all(&root).unwrap();
        for (path, node) in &state.saved {
            match node {
                Node::Directory => fs::create_dir(path).unwrap(),
                Node::File(id) => fs::write(path, &state.files[id].saved).unwrap(),
            }
        }
        let used: Vec<_> = state.saved.values().copied().collect();
        state.files.retain(|id, _| used.contains(&Node::File(*id)));
    }
}

/// The operations.
impl FakeDisk {
    /// Fails if the program has ended, or this is the operation that should fail.
    fn arrive(&self, name: &'static str) -> io::Result<MutexGuard<'_, State>> {
        let mut state = self.lock();
        if state.is_dead {
            return Err(error());
        }
        let number = state.operations.len();
        state.operations.push(name);
        match state.plan {
            Some((planned, failure)) if planned == number => {
                state.has_failed = true;
                state.is_dead = failure == DiskFailure::Kill;
                Err(error())
            }
            _ => Ok(state),
        }
    }

    pub fn create_directory(&self, path: &Path) -> io::Result<()> {
        let mut state = self.arrive("create directory")?;
        super::create_directory(path)?;
        if !state.now.contains_key(path) {
            state.change_name(NameChange::Set(path.to_owned(), Node::Directory));
        }
        Ok(())
    }

    pub fn sync_directory(&self, path: &Path) -> io::Result<()> {
        let state = &mut *self.arrive("sync directory")?;
        state.names.retain(|change| {
            let is_in = change.is_in(path);
            if is_in {
                change.apply(&mut state.saved);
            }
            !is_in
        });
        Ok(())
    }

    pub fn create(&self, path: &Path) -> io::Result<DiskFile> {
        let mut state = self.arrive("create")?;
        let file = super::create(path)?;
        let id = match state.now.get(path) {
            Some(Node::File(id)) => {
                let id = *id;
                state.content(id).changes.push(ContentChange::Length(0));
                id
            }
            _ => {
                let id = state.next_id;
                state.next_id += 1;
                state.files.insert(id, Content::default());
                state.change_name(NameChange::Set(path.to_owned(), Node::File(id)));
                id
            }
        };
        Ok(self.file(file, id))
    }

    pub fn create_new(&self, path: &Path) -> io::Result<DiskFile> {
        let mut state = self.arrive("create new")?;
        let file = super::create_new(path)?;
        let id = state.next_id;
        state.next_id += 1;
        state.files.insert(id, Content::default());
        state.change_name(NameChange::Set(path.to_owned(), Node::File(id)));
        Ok(self.file(file, id))
    }

    pub fn open(&self, path: &Path) -> io::Result<DiskFile> {
        let state = self.lock();
        if state.is_dead {
            return Err(error());
        }
        let file = super::open(path)?;
        let Some(Node::File(id)) = state.now.get(path) else {
            panic!("{} was not created with this disk", path.display());
        };
        Ok(self.file(file, *id))
    }

    fn file(&self, file: File, id: u64) -> DiskFile {
        DiskFile {
            file,
            fake: Some((self.clone(), id)),
        }
    }

    pub fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut state = self.arrive("rename")?;
        fs::rename(from, to)?;
        state.change_name(NameChange::Rename(from.to_owned(), to.to_owned()));
        Ok(())
    }

    /// Both names are the same file from then on, also for what is synced.
    pub fn link(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut state = self.arrive("link")?;
        fs::hard_link(from, to)?;
        let Some(node @ Node::File(_)) = state.now.get(from).copied() else {
            panic!("{} was not created with this disk", from.display());
        };
        state.change_name(NameChange::Set(to.to_owned(), node));
        Ok(())
    }

    pub fn remove(&self, path: &Path) -> io::Result<()> {
        let mut state = self.arrive("remove")?;
        fs::remove_file(path)?;
        state.change_name(NameChange::Remove(path.to_owned()));
        Ok(())
    }

    pub fn remove_directory(&self, path: &Path) -> io::Result<()> {
        let mut state = self.arrive("remove directory")?;
        fs::remove_dir(path)?;
        state.change_name(NameChange::Remove(path.to_owned()));
        Ok(())
    }

    pub fn set_length(&self, file: &File, id: u64, length: u64) -> io::Result<()> {
        let mut state = self.arrive("set length")?;
        file.set_len(length)?;
        let length = ContentChange::Length(length as usize);
        state.content(id).changes.push(length);
        Ok(())
    }

    pub fn write(&self, file: &File, id: u64, bytes: &[u8], offset: u64) -> io::Result<()> {
        let was_dead = self.is_dead();
        let is_whole = self.arrive("write").is_ok();
        if was_dead {
            return Err(error());
        }
        let bytes = if is_whole {
            bytes
        } else {
            &bytes[..bytes.len() / 2]
        };
        file.write_all_at(bytes, offset)?;
        let write = ContentChange::Write(offset as usize, bytes.to_vec());
        self.lock().content(id).changes.push(write);
        if is_whole { Ok(()) } else { Err(error()) }
    }

    pub fn sync(&self, id: u64) -> io::Result<()> {
        let is_saved = self.arrive("sync").is_ok();
        let mut state = self.lock();
        if state.is_dead {
            return Err(error());
        }
        let content = state.content(id);
        for change in std::mem::take(&mut content.changes) {
            if is_saved {
                change.apply(&mut content.saved);
            }
        }
        if is_saved { Ok(()) } else { Err(error()) }
    }
}

impl State {
    fn content(&mut self, id: u64) -> &mut Content {
        self.files.get_mut(&id).expect("a file of this disk")
    }

    fn change_name(&mut self, change: NameChange) {
        change.apply(&mut self.now);
        self.names.push(change);
    }
}
