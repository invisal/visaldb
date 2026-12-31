//! The local log: changes that are safe on a local disk, and not in a segment yet.
//!
//! ```text
//! <directory>/id                         random ID of this log, made once, in hex
//! <directory>/<database id>/lock         held while a store uses it
//! <directory>/<database id>/<number>.log
//!   records: length of the content (u32), content, CRC-32 of the content
//!   the first record of a file is its base: the time and the branches when the file began
//!   then one record for each change: its time, what it replaced, the branches that it moved,
//!   made or deleted, the next page ID, its pages, as `log_pages.rs` writes them
//! ```
//!
//! A change has only the branches that differ from the record before it, so that a database
//! with many branches does not write them all with every commit. Reading a file puts them
//! together again, from its base on.
//!
//! A file can be read without the ones before it: with what was flushed before it began, it
//! has every state that the database went through after that, and when. So once its changes are
//! in a segment, the store uploads it, for restores to a time between two segments.
//!
//! Every record is synced before the change is visible. A record is written first, and synced
//! in a second step, so that one sync can save several records: whoever writes the next one
//! does not wait for the disk (see docs/optimizations/018-one-sync-for-several-commits.md).
//! Until its sync, a record counts as little as one that was never written. A flush begins a
//! new file, so once its
//! segment is in the objects, all files before can be deleted. Only the end of the newest file
//! can be torn by a crash, and is cut off there. Damage anywhere else stops opening, as it
//! would lose changes that were reported as saved.
//!
//! A file is filled with zeros ahead of its records, and synced: first [`FIRST_ZEROS`], and
//! each time after twice as much as before, up to [`ALLOCATE`]. Every flush begins a new file,
//! so a database that changes rarely only writes a little, and a busy one soon writes 4 MB at a
//! time.
//! Then a record overwrites blocks that the file has already, and the sync after it saves only
//! data: if the file grew, the sync would also have to save its new size, which on ext4 is a
//! second write to the journal and makes a commit about twice as slow. `fallocate` would not do,
//! as writing to the space it reserves still changes metadata. A record has at least one byte
//! of content, so a length of zero is where the records end.
//!
//! On the next start, the branches in the objects are one of the states that the log went
//! through: the base of its first file, or the state after one of its records. What comes
//! after that state is not in a segment yet. That is only true if no other writer wrote after
//! the last segment of this log, which the ID of the log in that segment says.

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::disk::{Disk, DiskFile};
use super::encoding::{DatabaseId, Reader, Writer};
pub(super) use super::log_pages::LogPage;
use super::log_pages::{LogPages, MOST_IN_MEMORY, Source};
use crate::store::{Error, Page, PageId, Result, Root};

const MAGIC: &[u8; 8] = b"vdblog\0\0";
/// The version that is written. Versions 1 and 2 were never in a release.
const FORMAT_VERSION: u32 = 4;
/// Still read, and never written: each change has all branches after it.
const ALL_BRANCHES_VERSION: u32 = 3;
const BASE: u8 = 0;
const CHANGE: u8 = 1;

/// The most that a file is filled with zeros ahead of its records at once.
pub(super) const ALLOCATE: u64 = 4 << 20;

/// What a new file is filled with first.
const FIRST_ZEROS: u64 = 64 << 10;

/// A change to add to the log.
pub(super) struct Entry<'a> {
    /// In milliseconds since 1970.
    pub time: u64,
    /// After the change.
    pub branches: &'a BTreeMap<String, Root>,
    pub next_page_id: u64,
    pub pages: &'a [(PageId, Page)],
    /// See `Commit::made_from`.
    pub made_from: &'a HashMap<PageId, PageId>,
    /// See `Commit::replaced`. `None` if it is not a commit.
    pub replaced: Option<&'a [PageId]>,
}

/// A state that the database went through.
pub(super) struct LoggedState {
    /// When it began.
    pub time: u64,
    pub branches: BTreeMap<String, Root>,
    /// What made it, or `None` for the base of a file.
    pub change: Option<LoggedChange>,
}

pub(super) struct LoggedChange {
    pub next_page_id: u64,
    pub pages: Vec<(PageId, LogPage)>,
    /// See `Commit::replaced`. `None` if it was not a commit, or that is not known.
    pub replaced: Option<Vec<PageId>>,
}

/// What the log had when it was opened.
pub(super) struct Recovered {
    /// The ID of this log.
    pub id: u64,
    /// The states that the log went through, oldest first: the base of each file, and the
    /// change after which it is.
    pub states: Vec<LoggedState>,
}

/// What [`Log::history_before`] returns.
pub(super) enum History {
    /// So many bytes of this file.
    File(PathBuf, u64),
    /// The records of several files, one after the other.
    Several(Vec<u8>),
}

struct LogFile {
    file: Arc<DiskFile>,
    /// Where its records end. Only known for the last one once the next begins: until then, it
    /// is `Log::end`.
    end: u64,
    /// Whether another machine can use it for a restore: it has a change, and times.
    is_history: bool,
}

pub(super) struct Log {
    disk: Disk,
    directory: PathBuf,
    /// The files, by number. The last one is written to.
    files: BTreeMap<u64, LogFile>,
    /// Where the next record goes in the last file.
    end: u64,
    /// Up to where the records of the last file are synced. What is between this and `end` was
    /// written, and can be lost.
    synced: u64,
    /// How long the last file is, with the zeros after its records.
    allocated: u64,
    /// How many zeros to write next time.
    zeros: u64,
    /// The pages of the last file.
    pages: Option<LogPages>,
    /// The branches after the last record of the last file. The next change is written as the
    /// difference to them.
    branches: BTreeMap<String, Root>,
    /// Writing a record failed, so some of it can be after the records of the last file.
    is_torn: bool,
    /// A new file could not be made, and what there is of it could not be removed. It has an
    /// older state than a change after it would, so there can be none.
    has_broken_file: bool,
    /// See [`MOST_IN_MEMORY`]. Tests set less.
    pub most_in_memory: usize,
    _lock: File,
    /// Makes the next append fail, for tests.
    #[cfg(test)]
    pub fail_next: bool,
}

impl Log {
    /// Opens the log of a database in `root`, and reads what it has. Fails if another store
    /// uses it.
    pub fn open(disk: &Disk, root: &Path, database: DatabaseId) -> Result<(Self, Recovered)> {
        let id = log_id(disk, root)?;
        let hex: String = database
            .0
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let directory = root.join(hex);
        disk.create_directory(&directory)?;
        // Its name, and the one of the ID. Without them, all that is in it is lost.
        disk.sync_directory(root)?;
        let lock = File::create(directory.join("lock"))?;
        if lock.try_lock().is_err() {
            return Err(Error::Io(io::Error::other(format!(
                "another process uses the local log in {}",
                directory.display()
            ))));
        }
        let mut numbers = Vec::new();
        for entry in fs::read_dir(&directory)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if let Some(number) = name
                .strip_suffix(".log")
                .and_then(|n| n.parse::<u64>().ok())
            {
                numbers.push(number);
            }
        }
        numbers.sort_unstable();
        let mut log = Self {
            disk: disk.clone(),
            directory,
            files: BTreeMap::new(),
            end: 0,
            synced: 0,
            allocated: 0,
            zeros: FIRST_ZEROS,
            pages: None,
            branches: BTreeMap::new(),
            is_torn: false,
            has_broken_file: false,
            most_in_memory: MOST_IN_MEMORY,
            _lock: lock,
            #[cfg(test)]
            fail_next: false,
        };
        let mut states = Vec::new();
        for (index, number) in numbers.iter().enumerate() {
            let is_last = index + 1 == numbers.len();
            let path = log.path(*number);
            let file = Arc::new(disk.open(&path)?);
            let bytes = file.read_all()?;
            let (read, end) = read_records(&bytes, &Source::File(file.clone()), database)?;
            let only_zeros_after = bytes[end as usize..].iter().all(|byte| *byte == 0);
            let length = file.length()?;
            if !only_zeros_after && !is_last {
                let reason = "the local log is damaged before its end";
                return Err(Error::CorruptObject(reason));
            }
            if read.is_empty() {
                // Its base was interrupted.
                drop(file);
                disk.remove(&path)?;
                continue;
            }
            if is_last {
                // The last record may never have been synced, or that failed, and then syncing
                // again proves nothing (see docs/lessons/001-failed-sync.md). But from now on, it
                // counts. The rest is a record that a crash interrupted, which was never reported
                // as saved. If it is zeros already, those may be from the last try to open, whose
                // sync failed.
                file.write_all_at(&bytes[..end as usize], 0)?;
                fill_with_zeros(&file, end, length - end)?;
                file.sync_all()?;
            }
            let is_history = read.iter().any(|state| state.change.is_some())
                && read.iter().all(|state| state.time > 0);
            states.extend(read);
            let file = LogFile {
                file,
                end,
                is_history,
            };
            log.files.insert(*number, file);
            log.end = end;
            log.synced = end;
            log.allocated = length;
        }
        Ok((log, Recovered { id, states }))
    }

    fn path(&self, number: u64) -> PathBuf {
        self.directory.join(format!("{number:020}.log"))
    }

    /// Begins a new file, whose base is `branches`. Returns its number: the files before it
    /// can be deleted once what they have is in a segment.
    pub fn begin(
        &mut self,
        branches: &BTreeMap<String, Root>,
        database: DatabaseId,
        time: u64,
    ) -> Result<u64> {
        // Or the file before could end with records that nobody was told about, and that are
        // newer than the base of this one.
        if self.end != self.synced {
            self.lose_unsynced();
        }
        self.clean_end()?;
        let number = self.files.keys().next_back().map_or(1, |last| last + 1);
        let path = self.path(number);
        self.has_broken_file = true;
        let begun = self.begin_file(&path, branches, database, time);
        let (file, end, allocated) = match begun {
            Ok(begun) => begun,
            Err(error) => {
                // Or the next start would take its state for the newest.
                let removed = match self.disk.remove(&path) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                    _ => self.disk.sync_directory(&self.directory),
                };
                self.has_broken_file = removed.is_err();
                return Err(error);
            }
        };
        self.has_broken_file = false;
        self.branches.clone_from(branches);
        let source = Source::File(file.clone());
        self.pages = Some(LogPages::new(source, self.most_in_memory));
        if let Some(mut last) = self.files.last_entry() {
            last.get_mut().end = self.end;
        }
        let file = LogFile {
            file,
            end,
            is_history: false,
        };
        self.files.insert(number, file);
        self.end = end;
        self.synced = end;
        self.allocated = allocated;
        self.zeros = (FIRST_ZEROS * 2).min(ALLOCATE);
        Ok(number)
    }

    /// Removes what a failed write left, before another file comes after it. Not by making the
    /// file shorter: if that is not saved, trying again would do nothing.
    fn clean_end(&mut self) -> Result<()> {
        if self.is_torn {
            let last = self.files.last_key_value().expect("a file to write to").1;
            fill_with_zeros(&last.file, self.end, self.allocated - self.end)?;
            last.file.sync_all()?;
            self.is_torn = false;
        }
        Ok(())
    }

    /// Returns the file, where its base ends, and how long it is.
    fn begin_file(
        &self,
        path: &Path,
        branches: &BTreeMap<String, Root>,
        database: DatabaseId,
        time: u64,
    ) -> Result<(Arc<DiskFile>, u64, u64)> {
        let mut writer = Writer::default();
        writer.u8(BASE);
        writer.bytes(MAGIC);
        writer.u32(FORMAT_VERSION);
        writer.bytes(&database.0);
        writer.u64(time);
        writer.branches(branches)?;
        let record = frame(writer.0)?;
        // One whose base failed before can be there.
        let file = self.disk.create(path)?;
        file.write_all_at(&record, 0)?;
        let allocated = fill_with_zeros(&file, record.len() as u64, FIRST_ZEROS)?;
        file.sync_all()?;
        // So that the file is there after a crash.
        self.disk.sync_directory(&self.directory)?;
        Ok((Arc::new(file), record.len() as u64, allocated))
    }

    /// Adds a change, and returns where its pages are once it is safe on the disk.
    pub fn append(&mut self, entry: &Entry) -> Result<Vec<(PageId, LogPage)>> {
        let logged = self.write(entry)?;
        let (file, end) = self.unsynced();
        if let Err(error) = file.sync_data() {
            self.lose_unsynced();
            return Err(error.into());
        }
        self.synced_to(end);
        Ok(logged)
    }

    /// The file that is written to, and where its records end. Syncing the file saves them up
    /// to there, and then [`synced_to`](Self::synced_to) says so.
    pub fn unsynced(&self) -> (Arc<DiskFile>, u64) {
        let last = self.files.last_key_value().expect("a file to write to").1;
        (last.file.clone(), self.end)
    }

    /// The records up to `end` are safe on the disk.
    pub fn synced_to(&mut self, end: u64) {
        self.synced = self.synced.max(end);
    }

    /// Whether every record that was written is synced.
    pub fn is_synced(&self) -> bool {
        self.end == self.synced
    }

    /// A sync failed, or a write. The records that were not synced do not count, and nothing
    /// is written to this file any more: what the disk has of them is unknown
    /// (see docs/lessons/001-failed-sync.md). The next file begins after zeros in their place.
    pub fn lose_unsynced(&mut self) {
        self.end = self.synced;
        self.is_torn = true;
    }

    /// Writes a change without syncing it, and returns where its pages are. They can be read
    /// from there at once, but the change only counts once the file is synced.
    pub fn write(&mut self, entry: &Entry) -> Result<Vec<(PageId, LogPage)>> {
        if self.is_torn || self.has_broken_file {
            let reason = "the local log could not be written before";
            return Err(Error::Io(io::Error::other(reason)));
        }
        let mut last = self.files.last_entry().expect("a file to write to");
        let file = last.get().file.clone();
        last.get_mut().is_history = true;
        let mut writer = Writer::default();
        writer.u8(CHANGE);
        writer.u64(entry.time);
        write_replaced(&mut writer, entry.replaced);
        write_branch_changes(&mut writer, &self.branches, entry.branches)?;
        writer.u64(entry.next_page_id);
        writer.u32(entry.pages.len() as u32);
        let log_pages = self.pages.as_mut().expect("a file to write to");
        log_pages.begin_record();
        let packed = log_pages.pack_all(entry.pages, entry.made_from)?;
        let mut logged = Vec::with_capacity(entry.pages.len());
        for ((id, page), packed) in entry.pages.iter().zip(packed) {
            writer.u64(id.0);
            // The content is after the length of the record.
            let page = log_pages.write(&mut writer, self.end + 4, *id, page, packed);
            logged.push((*id, page));
        }
        let record = frame(writer.0)?;
        // Until it is written.
        self.is_torn = true;
        let end = self.end + record.len() as u64;
        if end > self.allocated {
            let size = self.zeros.max(end - self.allocated);
            self.allocated = fill_with_zeros(&file, self.allocated, size)?;
            file.sync_data()?;
            self.zeros = (self.zeros * 2).min(ALLOCATE);
        }
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next) {
            // Half of it, like a disk that fails while writing.
            file.write_all_at(&record[..record.len() / 2], self.end)?;
            return Err(Error::Io(io::Error::other("the disk failed")));
        }
        file.write_all_at(&record, self.end)?;
        self.is_torn = false;
        self.end += record.len() as u64;
        log_pages.saved();
        self.branches.clone_from(entry.branches);
        Ok(logged)
    }

    /// Whether a restore can need something of it: the database can be what it was before, and
    /// still have been something else in between.
    pub fn has_history(&self) -> bool {
        self.files.values().any(|file| file.is_history)
    }

    /// The same for the files before `number`.
    pub fn has_history_before(&self, number: u64) -> bool {
        self.files.range(..number).any(|(_, file)| file.is_history)
    }

    /// The records of the files before `number`, if a restore can use them.
    pub fn history_before(&self, number: u64) -> Result<Option<History>> {
        let files = self.files.range(..number);
        let files: Vec<_> = files.filter(|(_, file)| file.is_history).collect();
        if let [(number, file)] = files[..] {
            return Ok(Some(History::File(self.path(*number), file.end)));
        }
        let mut bytes = Vec::with_capacity(files.iter().map(|(_, file)| file.end as usize).sum());
        for (_, file) in &files {
            let start = bytes.len();
            bytes.resize(start + file.end as usize, 0);
            file.file.read_exact_at(&mut bytes[start..], 0)?;
        }
        Ok((!files.is_empty()).then_some(History::Several(bytes)))
    }

    /// Deletes the files before `number`, whose changes are in a segment.
    pub fn delete_before(&mut self, number: u64) -> Result<()> {
        let old: Vec<_> = self
            .files
            .range(..number)
            .map(|(number, _)| *number)
            .collect();
        for number in old {
            // Reads of its pages still work, as they have the file open.
            self.disk.remove(&self.path(number))?;
            self.files.remove(&number);
        }
        Ok(())
    }

    /// Keeps the files, but so that they are never read again: another writer wrote after
    /// them, so their changes are lost. Someone can still look at them.
    pub fn set_aside(&mut self) -> Result<()> {
        for number in std::mem::take(&mut self.files).into_keys() {
            let path = self.path(number);
            self.disk.rename(&path, &path.with_extension("lost"))?;
        }
        self.disk.sync_directory(&self.directory)?;
        Ok(())
    }
}

/// Creates a directory and those above it, so that a power failure does not lose them.
fn create_directories(disk: &Disk, path: &Path) -> io::Result<()> {
    let above = path.parent().filter(|above| !above.as_os_str().is_empty());
    let above = above.unwrap_or(Path::new("."));
    if path.is_dir() {
        // A crash may have come just after it was created. Often someone else made it, and then
        // this may not be allowed.
        return match disk.sync_directory(above) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(()),
            result => result,
        };
    }
    create_directories(disk, above)?;
    disk.create_directory(path)?;
    disk.sync_directory(above)
}

/// The ID of the log in `root`, which is made the first time.
pub(super) fn log_id(disk: &Disk, root: &Path) -> Result<u64> {
    create_directories(disk, root)?;
    let path = root.join("id");
    match fs::read_to_string(&path) {
        Ok(text) => u64::from_str_radix(text.trim(), 16)
            .ok()
            .filter(|id| *id != 0)
            .ok_or(Error::CorruptObject(
                "the ID of the local log is not a number",
            )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let id = u64::from_le_bytes(super::random_bytes()).max(1);
            let temporary = root.join("id.tmp");
            let file = disk.create(&temporary)?;
            file.write_all_at(format!("{id:016x}\n").as_bytes(), 0)?;
            file.sync_all()?;
            disk.rename(&temporary, &path)?;
            disk.sync_directory(root)?;
            Ok(id)
        }
        Err(error) => Err(error.into()),
    }
}

/// Writes `size` bytes of zeros from `start` on, and returns where they end.
fn fill_with_zeros(file: &DiskFile, start: u64, size: u64) -> Result<u64> {
    let zeros = vec![0; 1 << 20];
    let mut at = start;
    while at < start + size {
        let length = (start + size - at).min(zeros.len() as u64);
        file.write_all_at(&zeros[..length as usize], at)?;
        at += length;
    }
    Ok(at)
}

/// Length, content, and CRC.
fn frame(content: Vec<u8>) -> Result<Vec<u8>> {
    let length = u32::try_from(content.len())
        .map_err(|_| Error::InvalidCommit("a change is too large for the local log"))?;
    let mut record = Vec::with_capacity(content.len() + 8);
    record.extend_from_slice(&length.to_le_bytes());
    record.extend_from_slice(&content);
    record.extend_from_slice(&crc32fast::hash(&content).to_le_bytes());
    Ok(record)
}

/// Which pages a change replaced, in increasing order: 0 if it was not a commit, or 1, how many,
/// and the difference of each to the one before.
fn write_replaced(writer: &mut Writer, replaced: Option<&[PageId]>) {
    writer.u8(replaced.is_some().into());
    let Some(replaced) = replaced else { return };
    let mut ids: Vec<_> = replaced.iter().map(|id| id.0).collect();
    ids.sort_unstable();
    writer.varint(ids.len() as u64);
    let mut last = 0;
    for id in ids {
        writer.varint(id - last);
        last = id;
    }
}

fn read_replaced(reader: &mut Reader) -> Result<Option<Vec<PageId>>> {
    if reader.u8()? == 0 {
        return Ok(None);
    }
    let mut last = 0;
    let ids = (0..reader.count()?).map(|_| {
        let malformed = Error::CorruptObject("a record of the local log is malformed");
        last = reader.varint()?.checked_add(last).ok_or(malformed)?;
        Ok(PageId(last))
    });
    ids.collect::<Result<Vec<_>>>().map(Some)
}

/// What differs in `after`: the branches that moved or are new, as [`Writer::branches`] writes
/// them, then how many are gone, and the name of each.
fn write_branch_changes(
    writer: &mut Writer,
    before: &BTreeMap<String, Root>,
    after: &BTreeMap<String, Root>,
) -> Result<()> {
    let moved = after
        .iter()
        .filter(|(name, root)| before.get(*name) != Some(*root))
        .map(|(name, root)| (name.clone(), *root))
        .collect();
    writer.branches(&moved)?;
    let gone = before.keys().filter(|name| !after.contains_key(*name));
    let gone: Vec<_> = gone.collect();
    writer.u32(u32::try_from(gone.len()).map_err(|_| Error::BranchTableFull)?);
    for name in gone {
        // It was written before, so it is not too long.
        writer.u16(name.len() as u16);
        writer.bytes(name.as_bytes());
    }
    Ok(())
}

/// The branches after a change that [`write_branch_changes`] wrote, from those before it.
fn read_branch_changes(
    reader: &mut Reader,
    before: &BTreeMap<String, Root>,
) -> Result<BTreeMap<String, Root>> {
    let mut branches = before.clone();
    branches.extend(reader.branches()?);
    for _ in 0..reader.u32()? {
        let length = reader.u16()?.into();
        let name = std::str::from_utf8(reader.bytes(length)?).ok();
        // One that is gone was there before.
        if name.and_then(|name| branches.remove(name)).is_none() {
            return Err(Error::CorruptObject(
                "a record of the local log is malformed",
            ));
        }
    }
    Ok(branches)
}

/// Reads what [`Log::history_before`] returned: every state, oldest first.
pub(super) fn read_history(bytes: Vec<u8>, database: DatabaseId) -> Result<Vec<LoggedState>> {
    let bytes = Arc::new(bytes);
    let (states, end) = read_records(&bytes, &Source::Object(bytes.clone()), database)?;
    if end != bytes.len() as u64 {
        return Err(Error::CorruptObject("a log that was uploaded is damaged"));
    }
    Ok(states)
}

/// Reads the records of a file, or of several after each other, until the first that is not
/// whole. Returns the states, and where the records end.
fn read_records(
    bytes: &[u8],
    source: &Source,
    database: DatabaseId,
) -> Result<(Vec<LoggedState>, u64)> {
    let mut states = Vec::new();
    let mut log_pages = LogPages::new(source.clone(), MOST_IN_MEMORY);
    // Of the file that is read. Files of both can come after each other.
    let mut has_all_branches = false;
    let mut at = 0;
    loop {
        let Some(content) = record_at(bytes, at) else {
            return Ok((states, at as u64));
        };
        let content_at = at + 4;
        at += content.len() + 8;
        let mut reader = Reader(content);
        let malformed = Error::CorruptObject("a record of the local log is malformed");
        match (reader.u8()?, states.is_empty()) {
            (BASE, _) => {
                // Its pages need none of the file before.
                log_pages = LogPages::new(source.clone(), MOST_IN_MEMORY);
                let is_log = reader.bytes(MAGIC.len())? == MAGIC;
                has_all_branches = match (is_log, reader.u32()?) {
                    (true, FORMAT_VERSION) => false,
                    (true, ALL_BRANCHES_VERSION) => true,
                    _ => {
                        let reason = "the local log is of another version of visaldb";
                        return Err(Error::CorruptObject(reason));
                    }
                };
                if DatabaseId(reader.array()?) != database {
                    return Err(Error::CorruptObject("the local log is of another database"));
                }
                states.push(LoggedState {
                    time: reader.u64()?,
                    branches: reader.branches()?,
                    change: None,
                });
            }
            (CHANGE, false) => {
                let time = reader.u64()?;
                let replaced = read_replaced(&mut reader)?;
                let before = &states.last().expect("a base").branches;
                let branches = match has_all_branches {
                    true => reader.branches()?,
                    false => read_branch_changes(&mut reader, before)?,
                };
                let next_page_id = reader.u64()?;
                let count = reader.u32()? as usize;
                let mut pages = Vec::with_capacity(count.min(content.len() / 8));
                for _ in 0..count {
                    let id = PageId(reader.u64()?);
                    let page = log_pages.read(&mut reader, (content_at + content.len()) as u64)?;
                    pages.push((id, page));
                }
                states.push(LoggedState {
                    time,
                    branches,
                    change: Some(LoggedChange {
                        next_page_id,
                        pages,
                        replaced,
                    }),
                });
            }
            _ => return Err(malformed),
        }
        reader.end()?;
    }
}

/// The content of the record at `at`, if it is whole and its CRC is right. The zeros after the
/// records are none, although the CRC of nothing is zero too.
fn record_at(bytes: &[u8], at: usize) -> Option<&[u8]> {
    let length = u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize;
    if length == 0 {
        return None;
    }
    let content = bytes.get(at + 4..at + 4 + length)?;
    let checksum = bytes.get(at + 4 + length..at + 8 + length)?;
    (crc32fast::hash(content).to_le_bytes() == checksum).then_some(content)
}

#[cfg(test)]
mod on_fake_disk;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{PAGE_SIZE, Version};
    use crate::test_util::{Random, TemporaryDirectory};

    const DATABASE: DatabaseId = DatabaseId([5; 16]);

    fn branches(version: u64) -> BTreeMap<String, Root> {
        let root = Root {
            version: Version(version),
            page: Some(PageId(version)),
        };
        BTreeMap::from([("main".to_owned(), root)])
    }

    /// The only log in `directory`.
    fn path(directory: &TemporaryDirectory, number: u64) -> PathBuf {
        let database = directory.path().join("05".repeat(16));
        database.join(format!("{number:020}.log"))
    }

    fn entry<'a>(
        branches: &'a BTreeMap<String, Root>,
        pages: &'a [(PageId, Page)],
        made_from: &'a HashMap<PageId, PageId>,
    ) -> Entry<'a> {
        Entry {
            time: 1_000,
            branches,
            next_page_id: 99,
            pages,
            made_from,
            replaced: None,
        }
    }

    /// The branches after a change, and its pages.
    type Saved = (BTreeMap<String, Root>, Vec<(PageId, Page)>);

    /// The changes that the log has.
    fn changes(recovered: Recovered) -> Vec<Saved> {
        let logged = recovered.states.into_iter();
        let logged = logged.filter_map(|state| Some((state.branches, state.change?)));
        let read = |(id, page): (PageId, LogPage)| (id, page.read().unwrap());
        logged
            .map(|(branches, change)| {
                let pages = change.pages.into_iter().map(read).collect();
                (branches, pages)
            })
            .collect()
    }

    fn change_a_little(random: &mut Random, page: &Page) -> Page {
        let mut bytes = *page.bytes();
        for _ in 0..=random.below(3) {
            let at = random.below(PAGE_SIZE - 200);
            let length = random.below(200);
            bytes[at..at + length].fill(random.below(256) as u8);
        }
        Page::new(&bytes)
    }

    /// Random changes, whose pages are made from older ones or not, with IDs that are used
    /// again, wrong hints, new files, files before them that are deleted, and more pages than
    /// memory may have. Then the power fails during the last one: of its blocks, any can be on
    /// the disk, as nothing says in which order the disk writes them.
    #[test]
    fn a_power_failure_leaves_the_last_change_or_nothing_of_it() {
        let (mut kept, mut lost) = (0, 0);
        for seed in 0..150 {
            let mut random = Random::from_seed(seed);
            let directory = TemporaryDirectory::new("log-power");
            let (mut log, _) = Log::open(&Disk::default(), directory.path(), DATABASE).unwrap();
            if random.below(2) == 0 {
                log.most_in_memory = random.below(40) * PAGE_SIZE;
            }
            let mut file = log.begin(&branches(0), DATABASE, 1).unwrap();
            let mut newest: HashMap<PageId, Page> = HashMap::new();
            // The changes in each file.
            let mut saved: BTreeMap<u64, Vec<_>> = BTreeMap::new();
            let mut before = Vec::new();
            let count = 1 + random.below(30) as u64;
            for version in 1..=count {
                if random.below(12) == 0 {
                    file = log.begin(&branches(version - 1), DATABASE, 1).unwrap();
                    if random.below(2) == 0 {
                        log.delete_before(file).unwrap();
                        saved = saved.split_off(&file);
                    }
                }
                let mut pages: BTreeMap<PageId, Page> = BTreeMap::new();
                let mut made_from = HashMap::new();
                for _ in 0..random.below(5) {
                    let (id, old) = (
                        PageId(random.below(20) as u64),
                        PageId(random.below(20) as u64),
                    );
                    let page = match newest.get(&old) {
                        Some(old) => change_a_little(&mut random, old),
                        None => Page::new(&std::array::from_fn(|_| random.below(256) as u8)),
                    };
                    pages.insert(id, page);
                    let hint = if random.below(8) == 0 { PageId(3) } else { old };
                    made_from.insert(id, hint);
                }
                newest.extend(pages.clone());
                let pages: Vec<_> = pages.into_iter().collect();
                before = std::fs::read(path(&directory, file)).unwrap();
                let branches = branches(version);
                let logged = log.append(&entry(&branches, &pages, &made_from)).unwrap();
                for ((id, page), (logged_id, logged)) in pages.iter().zip(&logged) {
                    assert!(id == logged_id && logged.read().unwrap() == *page);
                }
                saved.entry(file).or_default().push((branches, pages));
            }
            drop(log);

            let path = path(&directory, file);
            let after = std::fs::read(&path).unwrap();
            before.resize(after.len(), 0);
            let mut torn = after.clone();
            // Sometimes all of them arrive.
            let missing = random.below(4);
            for at in (0..after.len()).step_by(512) {
                let block = at..(at + 512).min(after.len());
                if random.below(4) < missing {
                    torn[block.clone()].copy_from_slice(&before[block]);
                }
            }
            std::fs::write(&path, &torn).unwrap();

            let (_, recovered) = Log::open(&Disk::default(), directory.path(), DATABASE).unwrap();
            let found = changes(recovered);
            let mut expected: Vec<_> = saved.into_values().flatten().collect();
            if torn != after {
                expected.pop();
                lost += 1;
            } else {
                kept += 1;
            }
            assert!(found == expected, "seed {seed}");
        }
        assert!(kept > 20 && lost > 20, "{kept} kept, {lost} lost");
    }

    /// A small change takes little space, and only what is in the same file counts, so that
    /// the files before can be deleted.
    #[test]
    fn a_new_file_needs_none_before_it() {
        let directory = TemporaryDirectory::new("log-alone");
        let (mut log, _) = Log::open(&Disk::default(), directory.path(), DATABASE).unwrap();
        let mut random = Random::from_seed(1);
        let noise = Page::new(&std::array::from_fn(|_| random.below(256) as u8));
        let similar = |byte: u8| {
            let mut bytes = *noise.bytes();
            bytes[70] = byte;
            Page::new(&bytes)
        };
        let append = |log: &mut Log, id: u64| {
            let pages = [(PageId(id), similar(id as u8))];
            let made_from = HashMap::from([(PageId(id), PageId(id - 1))]);
            let start = log.end;
            log.append(&entry(&branches(id), &pages, &made_from))
                .unwrap();
            log.end - start
        };
        log.begin(&branches(0), DATABASE, 1).unwrap();
        assert!(append(&mut log, 1) > 4096);
        assert!(append(&mut log, 2) < 200);
        let second = log.begin(&branches(2), DATABASE, 1).unwrap();
        assert!(append(&mut log, 3) > 4096);
        assert!(append(&mut log, 4) < 200);
        log.delete_before(second).unwrap();
        drop(log);
        let (_, recovered) = Log::open(&Disk::default(), directory.path(), DATABASE).unwrap();
        let expected = [3, 4].map(|id| (branches(id), vec![(PageId(id), similar(id as u8))]));
        assert!(changes(recovered) == expected);
    }

    /// An ID can be used again after GC, and then the difference must not be to the page that
    /// had it before, unless the hint means that one.
    #[test]
    fn an_id_that_is_used_again_does_not_confuse_the_pages() {
        let directory = TemporaryDirectory::new("log-replaced");
        let (mut log, _) = Log::open(&Disk::default(), directory.path(), DATABASE).unwrap();
        log.begin(&branches(0), DATABASE, 1).unwrap();
        let mut random = Random::from_seed(1);
        let mut noise = || Page::new(&std::array::from_fn(|_| random.below(256) as u8));
        let first = noise();
        let near = |seed| change_a_little(&mut Random::from_seed(seed), &first);
        let steps = [
            (1, first.clone(), 1),
            (2, near(2), 1),
            // ID 1 is another page now, and 2 still needs the first one.
            (1, noise(), 9),
            (3, near(3), 2),
            (4, near(4), 1),
        ];
        let mut expected = Vec::new();
        for (version, (id, page, older)) in (1..).zip(steps) {
            let made_from = HashMap::from([(PageId(id), PageId(older))]);
            let (branches, pages) = (branches(version), vec![(PageId(id), page)]);
            log.append(&entry(&branches, &pages, &made_from)).unwrap();
            expected.push((branches, pages));
        }
        drop(log);
        let (_, recovered) = Log::open(&Disk::default(), directory.path(), DATABASE).unwrap();
        assert!(changes(recovered) == expected);
    }

    /// With many branches, a change takes no more than with one, and every state is whole again
    /// after it is read: branches that moved, that are new, and that are gone.
    #[test]
    fn a_change_has_only_the_branches_that_differ() {
        let directory = TemporaryDirectory::new("log-many-branches");
        let (mut log, _) = Log::open(&Disk::default(), directory.path(), DATABASE).unwrap();
        let root = |version| Root {
            version: Version(version),
            page: Some(PageId(version)),
        };
        let mut all: BTreeMap<_, _> = (0..1000)
            .map(|n| (format!("branch-{n}"), root(0)))
            .collect();
        log.begin(&all, DATABASE, 1).unwrap();
        let after_base = log.end;
        let mut expected = Vec::new();
        // One moves, one is new and has no tree, one is gone, and then nothing differs.
        all.insert("branch-500".to_owned(), root(1));
        expected.push(all.clone());
        let empty = Root {
            version: Version(0),
            page: None,
        };
        all.insert("new".to_owned(), empty);
        expected.push(all.clone());
        all.remove("branch-7");
        all.remove("new");
        expected.push(all.clone());
        expected.push(all.clone());
        for branches in &expected {
            log.append(&entry(branches, &[], &HashMap::new())).unwrap();
        }
        let for_each = (log.end - after_base) / expected.len() as u64;
        assert!(for_each < 100, "{for_each} bytes for each change");
        // The next file begins with all of them, and a change after it is the difference to that.
        log.begin(&all, DATABASE, 2).unwrap();
        all.insert("branch-1".to_owned(), root(9));
        log.append(&entry(&all, &[], &HashMap::new())).unwrap();
        expected.push(all);
        drop(log);
        let (_, recovered) = Log::open(&Disk::default(), directory.path(), DATABASE).unwrap();
        let read: Vec<_> = changes(recovered)
            .into_iter()
            .map(|saved| saved.0)
            .collect();
        assert!(read == expected);
    }

    fn base_of(version: u32, branches: &BTreeMap<String, Root>) -> Vec<u8> {
        let mut base = Writer::default();
        base.u8(BASE);
        base.bytes(MAGIC);
        base.u32(version);
        base.bytes(&DATABASE.0);
        base.u64(7);
        base.branches(branches).unwrap();
        frame(base.0).unwrap()
    }

    /// A file of version 3 can have changes that are in no segment yet, and one that was
    /// uploaded is needed for a restore. Its changes have all branches.
    #[test]
    fn a_log_of_the_version_before_is_read() {
        let directory = TemporaryDirectory::new("log-version-before");
        drop(Log::open(&Disk::default(), directory.path(), DATABASE).unwrap());
        let mut bytes = base_of(ALL_BRANCHES_VERSION, &branches(0));
        for version in 1..=2 {
            let mut change = Writer::default();
            change.u8(CHANGE);
            change.u64(1_000);
            write_replaced(&mut change, None);
            change.branches(&branches(version)).unwrap();
            change.u64(99);
            change.u32(0);
            bytes.extend(frame(change.0).unwrap());
        }
        bytes.extend([0; 5000]);
        std::fs::write(path(&directory, 1), &bytes).unwrap();
        let (_, recovered) = Log::open(&Disk::default(), directory.path(), DATABASE).unwrap();
        let read: Vec<_> = changes(recovered)
            .into_iter()
            .map(|saved| saved.0)
            .collect();
        assert!(read == [branches(1), branches(2)]);
    }

    /// Versions 1 and 2 were never in a release. A version that is not known is refused, and
    /// not taken for a torn end.
    #[test]
    fn a_log_of_another_version_is_refused() {
        let directory = TemporaryDirectory::new("log-other-version");
        drop(Log::open(&Disk::default(), directory.path(), DATABASE).unwrap());
        let file = |version: u32| {
            let mut bytes = base_of(version, &branches(0));
            bytes.extend([0; 5000]);
            std::fs::write(path(&directory, 1), &bytes).unwrap();
            Log::open(&Disk::default(), directory.path(), DATABASE).map(|_| ())
        };
        file(FORMAT_VERSION).unwrap();
        file(ALL_BRANCHES_VERSION).unwrap();
        for version in [1, 2, FORMAT_VERSION + 1] {
            assert!(file(version).is_err(), "{version}");
        }
    }
}
