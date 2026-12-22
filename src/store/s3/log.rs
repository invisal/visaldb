//! The local log: changes that are safe on a local disk, and not in a segment yet.
//!
//! ```text
//! <directory>/id                         random ID of this log, made once, in hex
//! <directory>/<database id>/lock         held while a store uses it
//! <directory>/<database id>/<number>.log
//!   records: length of the content (u32), content, CRC-32 of the content
//!   the first record of a file is its base: the branches when the file began
//!   then one record for each change: the branches after it, the next page ID, its pages
//! ```
//!
//! Every record is synced before the change is visible. A flush begins a new file, so once its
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
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::encoding::{DatabaseId, Reader, Writer};
use crate::store::{Error, PAGE_SIZE, Page, PageId, Result, Root};

const MAGIC: &[u8; 8] = b"vdblog\0\0";
const FORMAT_VERSION: u32 = 1;
const BASE: u8 = 0;
const CHANGE: u8 = 1;

/// The most that a file is filled with zeros ahead of its records at once.
pub(super) const ALLOCATE: u64 = 4 << 20;

/// What a new file is filled with first.
const FIRST_ZEROS: u64 = 64 << 10;

/// One file of the log. Pages that are not in a segment yet are read from it.
pub(super) struct LogFile {
    file: File,
}

impl LogFile {
    pub fn read_page(&self, offset: u64) -> io::Result<Page> {
        let mut bytes = [0; PAGE_SIZE];
        self.file.read_exact_at(&mut bytes, offset)?;
        Ok(Page::new(&bytes))
    }
}

/// Where a page is in the log.
#[derive(Clone)]
pub(super) struct LogPage {
    pub file: Arc<LogFile>,
    pub offset: u64,
}

/// A change that the log has.
pub(super) struct Logged {
    pub branches: BTreeMap<String, Root>,
    pub next_page_id: u64,
    pub pages: Vec<(PageId, LogPage)>,
}

/// What the log had when it was opened.
pub(super) struct Recovered {
    /// The ID of this log.
    pub id: u64,
    /// The states that the log went through, oldest first: the base of each file, and the
    /// change after which it is.
    pub states: Vec<(BTreeMap<String, Root>, Option<Logged>)>,
}

pub(super) struct Log {
    directory: PathBuf,
    /// The files, by number. The last one is written to.
    files: BTreeMap<u64, Arc<LogFile>>,
    /// Where the next record goes in the last file.
    end: u64,
    /// How long the last file is, with the zeros after its records.
    allocated: u64,
    /// How many zeros to write next time.
    zeros: u64,
    _lock: File,
    /// Makes the next append fail, for tests.
    #[cfg(test)]
    pub fail_next: bool,
}

impl Log {
    /// Opens the log of a database in `root`, and reads what it has. Fails if another store
    /// uses it.
    pub fn open(root: &Path, database: DatabaseId) -> Result<(Self, Recovered)> {
        fs::create_dir_all(root)?;
        let id = log_id(root)?;
        let hex: String = database
            .0
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let directory = root.join(hex);
        fs::create_dir_all(&directory)?;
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
            directory,
            files: BTreeMap::new(),
            end: 0,
            allocated: 0,
            zeros: FIRST_ZEROS,
            _lock: lock,
            #[cfg(test)]
            fail_next: false,
        };
        let mut states = Vec::new();
        for (index, number) in numbers.iter().enumerate() {
            let is_last = index + 1 == numbers.len();
            let path = log.path(*number);
            let file = File::options().read(true).write(true).open(&path)?;
            let file = Arc::new(LogFile { file });
            let (read, end, only_zeros_after) = read_file(&file, database)?;
            let mut length = file.file.metadata()?.len();
            if !only_zeros_after {
                if !is_last {
                    let reason = "the local log is damaged before its end";
                    return Err(Error::CorruptObject(reason));
                }
                // A record that a crash interrupted, which was never reported as saved.
                file.file.set_len(end)?;
                file.file.sync_all()?;
                length = end;
            }
            if read.is_empty() {
                // Its base was interrupted.
                drop(file);
                fs::remove_file(&path)?;
                continue;
            }
            states.extend(read);
            log.files.insert(*number, file);
            log.end = end;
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
    ) -> Result<u64> {
        let number = self.files.keys().next_back().map_or(1, |last| last + 1);
        let mut writer = Writer::default();
        writer.u8(BASE);
        writer.bytes(MAGIC);
        writer.u32(FORMAT_VERSION);
        writer.bytes(&database.0);
        writer.branches(branches)?;
        let record = frame(writer.0)?;
        let path = self.path(number);
        // Not `create_new`: a file whose base failed before can be there.
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        file.write_all_at(&record, 0)?;
        let allocated = fill_with_zeros(&file, record.len() as u64, FIRST_ZEROS)?;
        file.sync_all()?;
        // So that the file is there after a crash.
        File::open(&self.directory)?.sync_all()?;
        self.files.insert(number, Arc::new(LogFile { file }));
        self.end = record.len() as u64;
        self.allocated = allocated;
        self.zeros = (FIRST_ZEROS * 2).min(ALLOCATE);
        Ok(number)
    }

    /// Adds a change, and returns where its pages are once it is safe on the disk.
    pub fn append(
        &mut self,
        branches: &BTreeMap<String, Root>,
        next_page_id: u64,
        pages: &[(PageId, Page)],
    ) -> Result<Vec<(PageId, LogPage)>> {
        let file = self
            .files
            .values()
            .next_back()
            .expect("a file to write to")
            .clone();
        let mut writer = Writer::default();
        writer.u8(CHANGE);
        writer.branches(branches)?;
        writer.u64(next_page_id);
        writer.u32(pages.len() as u32);
        let mut offsets = Vec::with_capacity(pages.len());
        for (id, page) in pages {
            writer.u64(id.0);
            // After the length of the record.
            offsets.push((*id, self.end + 4 + writer.0.len() as u64));
            writer.bytes(page.bytes());
        }
        let record = frame(writer.0)?;
        let end = self.end + record.len() as u64;
        if end > self.allocated {
            let size = self.zeros.max(end - self.allocated);
            self.allocated = fill_with_zeros(&file.file, self.allocated, size)?;
            file.file.sync_data()?;
            self.zeros = (self.zeros * 2).min(ALLOCATE);
        }
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next) {
            // Half of it, like a disk that fails while writing.
            file.file
                .write_all_at(&record[..record.len() / 2], self.end)?;
            return Err(Error::Io(io::Error::other("the disk failed")));
        }
        file.file.write_all_at(&record, self.end)?;
        file.file.sync_data()?;
        self.end += record.len() as u64;
        let at = |(id, offset)| {
            let file = file.clone();
            (id, LogPage { file, offset })
        };
        Ok(offsets.into_iter().map(at).collect())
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
            fs::remove_file(self.path(number))?;
            self.files.remove(&number);
        }
        Ok(())
    }

    /// Keeps the files, but so that they are never read again: another writer wrote after
    /// them, so their changes are lost. Someone can still look at them.
    pub fn set_aside(&mut self) -> Result<()> {
        for number in std::mem::take(&mut self.files).into_keys() {
            let path = self.path(number);
            fs::rename(&path, path.with_extension("lost"))?;
        }
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

/// The ID of the log in `root`, which is made the first time.
pub(super) fn log_id(root: &Path) -> Result<u64> {
    fs::create_dir_all(root)?;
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
            fs::write(&temporary, format!("{id:016x}\n"))?;
            File::open(&temporary)?.sync_all()?;
            fs::rename(&temporary, &path)?;
            File::open(root)?.sync_all()?;
            Ok(id)
        }
        Err(error) => Err(error.into()),
    }
}

/// Writes `size` bytes of zeros from `start` on, and returns where they end.
fn fill_with_zeros(file: &File, start: u64, size: u64) -> Result<u64> {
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

type States = Vec<(BTreeMap<String, Root>, Option<Logged>)>;

/// Reads the records of a file, until the first that is not whole. Returns them, where they
/// end, and whether only zeros come after them.
fn read_file(file: &Arc<LogFile>, database: DatabaseId) -> Result<(States, u64, bool)> {
    let mut bytes = Vec::new();
    (&file.file).read_to_end(&mut bytes)?;
    let mut states = Vec::new();
    let mut at = 0;
    loop {
        let Some(content) = record_at(&bytes, at) else {
            let only_zeros = bytes[at..].iter().all(|byte| *byte == 0);
            return Ok((states, at as u64, only_zeros));
        };
        let content_at = at + 4;
        at += content.len() + 8;
        let mut reader = Reader(content);
        let malformed = Error::CorruptObject("a record of the local log is malformed");
        match (reader.u8()?, states.is_empty()) {
            (BASE, true) => {
                if reader.bytes(MAGIC.len())? != MAGIC || reader.u32()? != FORMAT_VERSION {
                    let reason = "the local log is of another version of visaldb";
                    return Err(Error::CorruptObject(reason));
                }
                if DatabaseId(reader.array()?) != database {
                    return Err(Error::CorruptObject("the local log is of another database"));
                }
                states.push((reader.branches()?, None));
            }
            (CHANGE, false) => {
                let branches = reader.branches()?;
                let next_page_id = reader.u64()?;
                let count = reader.u32()? as usize;
                let mut pages = Vec::with_capacity(count.min(content.len() / PAGE_SIZE));
                for _ in 0..count {
                    let id = PageId(reader.u64()?);
                    let offset = content_at + (content.len() - reader.0.len());
                    reader.bytes(PAGE_SIZE)?;
                    let page = LogPage {
                        file: file.clone(),
                        offset: offset as u64,
                    };
                    pages.push((id, page));
                }
                let logged = Logged {
                    branches: branches.clone(),
                    next_page_id,
                    pages,
                };
                states.push((branches, Some(logged)));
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
