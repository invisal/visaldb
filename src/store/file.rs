//! Stores everything in one file. Page `n` is at byte `n * PAGE_SIZE`.
//!
//! Pages 0 and 1 are the root slots. Each holds a complete `Meta`, and every
//! change overwrites the older slot, so the newest one is never at risk. If
//! power fails while a slot is written, its checksum does not match and the
//! other slot is used.
//!
//! A commit writes its pages and the slot, then waits for the disk once. Power
//! may fail when the slot is on disk but some of the pages are not. So the slot
//! also lists those pages with a checksum of their content, and if that does not
//! match, the other slot is used too. Large commits do not fit in that list.
//! They wait for the pages first, and then for the slot.
//!
//! I/O is blocking, so the futures here finish on the first poll.
//!
//! Some steps here look unnecessary, but only are until the disk fails. Read `docs/lessons`
//! before you change them.

use std::{
    collections::{BTreeMap, HashSet},
    fs::{File, OpenOptions},
    io,
    os::unix::fs::FileExt,
    path::Path,
    sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard},
};

use super::{
    Commit, Error, Gc, MAIN_BRANCH, PAGE_SIZE, Page, PageId, PageStore, PinnedRoot, Restore,
    Result, Root, Version, space::Space,
};

const MAGIC: &[u8; 8] = b"visaldb\0";
const FORMAT_VERSION: u32 = 1;
const SLOTS: u64 = 2;
const CHECKSUM_AT: usize = PAGE_SIZE - 4;

/// Most pages of a commit to list in its slot. Opening the store reads them all,
/// and for a larger commit, waiting for the disk twice matters less.
const MAX_LISTED_PAGES: usize = 128;

/// A disk writes this many bytes completely or not at all.
pub(super) const SECTOR_SIZE: usize = 512;

/// Most pages to write at once (1 MB).
const WRITE_BATCH: usize = 256;

/// The file operations the store needs. Tests replace the real file with one
/// that simulates power failures.
pub trait Disk: Send + Sync {
    fn size(&self) -> io::Result<u64>;
    fn read_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<()>;
    fn write_at(&self, bytes: &[u8], offset: u64) -> io::Result<()>;
    /// Returns once all earlier writes would survive a power failure.
    fn sync(&self) -> io::Result<()>;
}

impl Disk for File {
    fn size(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn read_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<()> {
        self.read_exact_at(bytes, offset)
    }

    fn write_at(&self, bytes: &[u8], offset: u64) -> io::Result<()> {
        self.write_all_at(bytes, offset)
    }

    fn sync(&self) -> io::Result<()> {
        self.sync_data()
    }
}

/// A store in a local file, which only one process can have open at a time.
///
/// The file never shrinks, but new pages use the space of pages that GC freed.
///
/// If `commit` or `create_branch` returns [`Error::Io`], the change is not
/// visible, but it may still turn up if the store is closed or crashes before
/// the next change.
pub struct FileStore<D = File> {
    disk: D,
    /// The content of the newest root slot, which is always safe on disk. It is
    /// locked only briefly, so that reading a root never waits for the disk.
    meta: RwLock<Meta>,
    /// Held while saving a change, so that changes happen one after another.
    writing: Mutex<()>,
    space: Space,
}

/// The content of a root slot.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Meta {
    /// Increases by one with every change to any branch. The slot with the
    /// higher number is the newer one.
    sequence: u64,
    /// No page of any branch has this ID or a higher one.
    next_page_id: u64,
    branches: BTreeMap<String, Root>,
    /// The pages that may be missing if power failed while this was saved.
    written: Written,
}

/// Pages that were written together with a slot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Written {
    ids: Vec<PageId>,
    /// CRC-32 of the content of all these pages, one after another.
    checksum: u32,
}

impl FileStore {
    /// Opens the store at `path`, creating it if the file is missing or empty.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock().map_err(io::Error::from)?;
        let store = Self::open_on(file)?;
        if store.meta().sequence == 0 {
            // The name of a new file is saved separately, in its directory. Without any
            // changes, whoever created the file may have been killed before this.
            let directory = match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            };
            File::open(directory)?.sync_all()?;
        }
        Ok(store)
    }
}

impl<D: Disk> FileStore<D> {
    /// Opens the store, or creates it if there is none.
    pub(crate) fn open_on(disk: D) -> Result<Self> {
        match is_unfinished(&disk)? {
            true => Self::create(disk),
            false => Self::load(disk),
        }
    }

    #[cfg(test)]
    pub(super) fn branch_names(&self) -> Vec<String> {
        self.meta().branches.keys().cloned().collect()
    }

    fn create(disk: D) -> Result<Self> {
        let meta = Meta::empty();
        let bytes = meta.encode()?;
        for slot in 0..SLOTS {
            disk.write_at(&bytes, slot * PAGE_SIZE as u64)?;
        }
        disk.sync()?;
        Ok(Self::new(disk, meta))
    }

    fn load(disk: D) -> Result<Self> {
        let mut found = Vec::new();
        // Slots that are damaged, or whose pages are.
        let mut rejected = Vec::new();
        for slot in 0..SLOTS {
            let mut bytes = [0; PAGE_SIZE];
            match disk.read_at(&mut bytes, slot * PAGE_SIZE as u64) {
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => continue,
                result => result?,
            }
            match Meta::decode(&bytes) {
                Some(meta) => found.push((meta, slot, bytes)),
                None if bytes != [0; PAGE_SIZE] => rejected.push(slot),
                None => {}
            }
        }
        // From the newest to the oldest.
        found.sort_by_key(|(meta, ..)| std::cmp::Reverse(meta.sequence));
        for (meta, slot, bytes) in found {
            let Some(pages) = meta.written.read(&disk)? else {
                rejected.push(slot);
                continue;
            };
            // This slot may not be on the disk yet, if the process was killed during a
            // commit. It must be before the other one is overwritten. To wait for the disk
            // is not enough: if that failed before, the system may have forgotten that it
            // still has to write this. So write it again.
            for (id, page) in meta.written.ids.iter().zip(pages.chunks(PAGE_SIZE)) {
                disk.write_at(page, offset(*id))?;
            }
            disk.write_at(&bytes, offset(PageId(slot)))?;
            disk.sync()?;
            // From now on, everyone sees that the commit of a rejected slot is not there. If
            // the slot stayed, a later commit could write just what is missing and then fail,
            // and the old one would come back.
            for slot in &rejected {
                disk.write_at(&[0; PAGE_SIZE], offset(PageId(*slot)))?;
            }
            if !rejected.is_empty() {
                disk.sync()?;
            }
            return Ok(Self::new(disk, meta));
        }
        Err(Error::CorruptPage("no valid root slot"))
    }

    fn new(disk: D, meta: Meta) -> Self {
        Self {
            disk,
            space: Space::new(SLOTS, meta.next_page_id),
            meta: RwLock::new(meta),
            writing: Mutex::new(()),
        }
    }

    fn meta(&self) -> RwLockReadGuard<'_, Meta> {
        self.meta.read().expect("store lock poisoned")
    }

    fn start_writing(&self) -> MutexGuard<'_, ()> {
        self.writing.lock().expect("store lock poisoned")
    }

    /// Saves `pages` and `meta`, then makes `meta` visible. The caller must hold
    /// the `writing` lock, and `meta` must be the latest state with changed
    /// branches.
    fn save(&self, mut meta: Meta, pages: &[(PageId, Page)]) -> Result<()> {
        let slot = self.prepare(&mut meta, pages).inspect_err(|_| {
            // Nothing points to these pages.
            self.space.release(pages.iter().map(|(id, _)| *id));
        })?;
        // If this fails, the IDs stay reserved until the store is opened again, because the
        // slot may have reached the disk after all. The next change builds on the last good
        // version and writes the same slot, so it needs nothing that may be missing.
        self.disk
            .write_at(&slot, offset(PageId(meta.sequence % SLOTS)))?;
        self.disk.sync()?;
        *self.meta.write().expect("store lock poisoned") = meta;
        Ok(())
    }

    /// Writes the pages, and returns the slot that makes them visible.
    fn prepare(&self, meta: &mut Meta, pages: &[(PageId, Page)]) -> Result<[u8; PAGE_SIZE]> {
        meta.sequence += 1;
        meta.next_page_id = self.space.next();
        meta.written = Written::default();
        // First without the list, because this fails if there are too many
        // branches, and then nothing must be written.
        let mut slot = meta.encode()?;
        let mut is_listed = pages.is_empty();
        if !is_listed && pages.len() <= MAX_LISTED_PAGES {
            meta.written = Written::new(pages);
            if let Ok(with_list) = meta.encode() {
                slot = with_list;
                is_listed = true;
            }
        }

        // Writing many pages at once is much faster than one by one, and new
        // pages mostly are next to each other.
        for run in pages.chunk_by(|(a, _), (b, _)| a.0 + 1 == b.0) {
            for batch in run.chunks(WRITE_BATCH) {
                let bytes: Vec<_> = batch.iter().map(|(_, page)| &page.bytes()[..]).collect();
                self.disk.write_at(&bytes.concat(), offset(batch[0].0))?;
            }
        }
        if !is_listed {
            // The pages must be safe on disk before a slot points to them.
            self.disk.sync()?;
        }
        Ok(slot)
    }
}

/// Returns whether creating this store was interrupted, so that it cannot have any data.
fn is_unfinished(disk: &impl Disk) -> Result<bool> {
    let size = disk.size()?;
    if size > SLOTS * PAGE_SIZE as u64 {
        return Ok(false);
    }
    let mut bytes = vec![0; size as usize];
    disk.read_at(&mut bytes, 0)?;
    // `create` writes the same to each slot. Any part of that may be missing.
    let slot = Meta::empty().encode()?;
    let mut sectors = bytes.chunks(PAGE_SIZE).flat_map(|page| {
        let expected = slot.chunks(SECTOR_SIZE);
        page.chunks(SECTOR_SIZE).zip(expected)
    });
    Ok(sectors.all(|(sector, expected)| {
        expected.starts_with(sector) || sector.iter().all(|byte| *byte == 0)
    }))
}

impl Written {
    fn new(pages: &[(PageId, Page)]) -> Self {
        let mut hasher = crc32fast::Hasher::new();
        for (_, page) in pages {
            hasher.update(page.bytes());
        }
        Self {
            ids: pages.iter().map(|(id, _)| *id).collect(),
            checksum: hasher.finalize(),
        }
    }

    /// Returns the content of all pages, or `None` if it is not what was written.
    fn read(&self, disk: &impl Disk) -> Result<Option<Vec<u8>>> {
        let mut pages = vec![0; self.ids.len() * PAGE_SIZE];
        for (id, page) in self.ids.iter().zip(pages.chunks_mut(PAGE_SIZE)) {
            match disk.read_at(page, offset(*id)) {
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                result => result?,
            }
        }
        Ok(Some(pages).filter(|pages| crc32fast::hash(pages) == self.checksum))
    }
}

impl<D: Disk> PageStore for FileStore<D> {
    async fn branches(&self) -> Result<Vec<String>> {
        Ok(self.meta().branches.keys().cloned().collect())
    }

    async fn restore(&self, _restore: Restore<'_>) -> Result<u64> {
        Err(Error::Unsupported(
            "going back in time, as only databases in S3 keep their history".to_owned(),
        ))
    }

    async fn root(&self, branch: &str) -> Result<PinnedRoot> {
        let meta = self.meta();
        Ok(self.space.pin(meta.root(branch)?))
    }

    async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
        let _writing = self.start_writing();
        let mut meta = self.meta().clone();
        let root = meta.root(from)?;
        if meta.branches.contains_key(name) {
            return Err(Error::BranchExists(name.to_owned()));
        }
        meta.branches.insert(name.to_owned(), root);
        self.save(meta, &[])?;
        Ok(root)
    }

    async fn delete_branch(&self, name: &str) -> Result<()> {
        if name == MAIN_BRANCH {
            return Err(Error::DeleteMainBranch);
        }
        let _writing = self.start_writing();
        let mut meta = self.meta().clone();
        meta.root(name)?;
        meta.branches.remove(name);
        self.save(meta, &[])
    }

    async fn allocate(&self, runs: &[u64]) -> Result<Vec<PageId>> {
        Ok(self.space.allocate(runs))
    }

    async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        let next_page_id = self.space.next();
        ids.iter()
            .map(|id| {
                if !(SLOTS..next_page_id).contains(&id.0) {
                    return Err(Error::PageNotFound(*id));
                }
                let mut bytes = [0; PAGE_SIZE];
                match self.disk.read_at(&mut bytes[..], offset(*id)) {
                    Ok(()) => Ok(Page::new(&bytes)),
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                        Err(Error::PageNotFound(*id))
                    }
                    Err(error) => Err(error.into()),
                }
            })
            .collect()
    }

    async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
        let _writing = self.start_writing();
        let mut meta = self.meta().clone();

        let ids = commit.pages.iter().map(|(id, _)| *id);
        let current = meta.root(branch);
        if !matches!(&current, Ok(root) if *root == commit.base) {
            self.space.release(ids);
            return Err(Error::Conflict {
                expected: commit.base.version,
                actual: current?.version,
            });
        }
        self.space.validate(&commit)?;

        let root = Root {
            version: Version(commit.base.version.0 + 1),
            page: commit.root,
        };
        meta.branches.insert(branch.to_owned(), root);
        self.save(meta, &commit.pages)?;
        self.space.committed(ids);
        Ok(root)
    }

    async fn used_pages(&self) -> Result<u64> {
        Ok(self.space.used())
    }

    async fn begin_gc(&self) -> Result<Gc> {
        let meta = self.meta();
        let mut gc = self.space.begin_gc()?;
        gc.roots
            .extend(meta.branches.values().filter_map(|root| root.page));
        Ok(gc)
    }

    async fn finish_gc(&self, gc: Gc, live: &HashSet<PageId>) -> Result<u64> {
        Ok(self.space.finish_gc(gc, live))
    }
}

fn offset(id: PageId) -> u64 {
    id.0 * PAGE_SIZE as u64
}

/// The layout of a root slot. All integers are little-endian.
///
/// ```text
/// magic(8) | format version(4) | page size(4) | sequence(8) | next page ID(8)
/// | branch count(4) | branches | written count(4) | written checksum(4)
/// | written page IDs(8 each) | zeros | checksum(4)
///
/// Branch:  name length(2) | name | version(8) | root page ID(8), 0 if empty
/// ```
impl Meta {
    /// A new store.
    fn empty() -> Self {
        let root = Root {
            version: Version(0),
            page: None,
        };
        Self {
            sequence: 0,
            next_page_id: SLOTS,
            branches: BTreeMap::from([(MAIN_BRANCH.to_owned(), root)]),
            written: Written::default(),
        }
    }

    fn root(&self, branch: &str) -> Result<Root> {
        self.branches
            .get(branch)
            .copied()
            .ok_or_else(|| Error::BranchNotFound(branch.to_owned()))
    }

    fn encode(&self) -> Result<[u8; PAGE_SIZE]> {
        let mut bytes = Vec::with_capacity(PAGE_SIZE);
        bytes.extend(MAGIC);
        bytes.extend(FORMAT_VERSION.to_le_bytes());
        bytes.extend((PAGE_SIZE as u32).to_le_bytes());
        bytes.extend(self.sequence.to_le_bytes());
        bytes.extend(self.next_page_id.to_le_bytes());
        bytes.extend((self.branches.len() as u32).to_le_bytes());
        for (name, root) in &self.branches {
            bytes.extend((name.len() as u16).to_le_bytes());
            bytes.extend(name.as_bytes());
            bytes.extend(root.version.0.to_le_bytes());
            bytes.extend(root.page.map_or(0, |id| id.0).to_le_bytes());
        }
        bytes.extend((self.written.ids.len() as u32).to_le_bytes());
        bytes.extend(self.written.checksum.to_le_bytes());
        for id in &self.written.ids {
            bytes.extend(id.0.to_le_bytes());
        }
        if bytes.len() > CHECKSUM_AT {
            return Err(Error::BranchTableFull);
        }
        bytes.resize(CHECKSUM_AT, 0);
        bytes.extend(crc32fast::hash(&bytes).to_le_bytes());
        Ok(bytes.try_into().expect("slot is one page"))
    }

    /// Returns `None` if the slot is damaged or not in a format we know.
    fn decode(bytes: &[u8; PAGE_SIZE]) -> Option<Self> {
        let (mut rest, checksum) = bytes.split_at(CHECKSUM_AT);
        if checksum != crc32fast::hash(rest).to_le_bytes()
            || take(&mut rest, 8)? != MAGIC
            || take_u32(&mut rest)? != FORMAT_VERSION
            || take_u32(&mut rest)? != PAGE_SIZE as u32
        {
            return None;
        }
        let sequence = take_u64(&mut rest)?;
        let next_page_id = take_u64(&mut rest)?;
        let mut branches = BTreeMap::new();
        for _ in 0..take_u32(&mut rest)? {
            let length = u16::from_le_bytes(take(&mut rest, 2)?.try_into().ok()?);
            let name = std::str::from_utf8(take(&mut rest, length.into())?).ok()?;
            let root = Root {
                version: Version(take_u64(&mut rest)?),
                page: Some(take_u64(&mut rest)?).filter(|id| *id != 0).map(PageId),
            };
            branches.insert(name.to_owned(), root);
        }
        let written_count = take_u32(&mut rest)?;
        let checksum = take_u32(&mut rest)?;
        let ids = (0..written_count).map(|_| take_u64(&mut rest).map(PageId));
        let ids = ids.collect::<Option<_>>()?;
        Some(Self {
            sequence,
            next_page_id,
            branches,
            written: Written { ids, checksum },
        })
    }
}

fn take<'b>(bytes: &mut &'b [u8], length: usize) -> Option<&'b [u8]> {
    let (taken, rest) = bytes.split_at_checked(length)?;
    *bytes = rest;
    Some(taken)
}

fn take_u32(bytes: &mut &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(take(bytes, 4)?.try_into().ok()?))
}

fn take_u64(bytes: &mut &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(take(bytes, 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{
        btree::{Snapshot, WriteTxn, collect_garbage},
        store::sim::{Operation, SimDisk, crash},
        test_util::{self, Random, run},
    };

    type Records = BTreeMap<Vec<u8>, Vec<u8>>;

    fn read_all<S: PageStore>(store: &S, branch: &str) -> Records {
        let snapshot = run(Snapshot::open(store, branch)).unwrap();
        run(test_util::read_all(&snapshot)).unwrap()
    }

    fn put<S: PageStore>(store: &S, branch: &str, key: &[u8], value: &[u8]) -> Result<Root> {
        let mut txn = run(WriteTxn::begin(store, branch))?;
        run(txn.put(key, value))?;
        run(txn.commit())
    }

    /// A path for a test database, which is deleted when this is dropped.
    struct TempPath(PathBuf);

    impl TempPath {
        fn new(name: &str) -> Self {
            let name = format!("visaldb-{}-{name}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn data_survives_reopening() {
        let path = TempPath::new("reopen");
        let large = vec![7; 100_000];
        {
            let store = FileStore::open(&path.0).unwrap();
            put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
            run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
            put(&store, "dev", b"large", &large).unwrap();
        }
        let store = FileStore::open(&path.0).unwrap();
        let main = read_all(&store, MAIN_BRANCH);
        let dev = read_all(&store, "dev");
        assert_eq!(main, Records::from([(b"a".to_vec(), b"1".to_vec())]));
        assert_eq!(dev.len(), 2);
        assert!(dev[&b"large"[..]] == large);

        // New pages must not overwrite the ones from before.
        put(&store, MAIN_BRANCH, b"b", b"2").unwrap();
        assert!(read_all(&store, "dev") == dev);
        assert_eq!(read_all(&store, MAIN_BRANCH).len(), 2);
    }

    #[test]
    fn file_can_only_be_opened_once() {
        let path = TempPath::new("lock");
        let store = FileStore::open(&path.0).unwrap();
        assert!(matches!(FileStore::open(&path.0), Err(Error::Io(_))));
        drop(store);
        FileStore::open(&path.0).unwrap();
    }

    #[test]
    fn other_files_are_left_alone() {
        let path = TempPath::new("other");
        for size in [1, 512, 5_000, 10_000] {
            let content = vec![b'x'; size];
            std::fs::write(&path.0, &content).unwrap();
            assert!(matches!(
                FileStore::open(&path.0),
                Err(Error::CorruptPage(_))
            ));
            assert_eq!(std::fs::read(&path.0).unwrap(), content);
        }
    }

    #[test]
    fn interrupted_creation_starts_again() {
        let path = TempPath::new("unfinished");
        drop(FileStore::open(&path.0).unwrap());
        let complete = std::fs::read(&path.0).unwrap();
        for size in [0, 100, 512, PAGE_SIZE, PAGE_SIZE + 700, complete.len()] {
            let mut content = complete[..size].to_vec();
            content[..size / 3].fill(0);
            // Only whole sectors can be missing.
            let sector = size / 3 / SECTOR_SIZE * SECTOR_SIZE;
            content[sector..size / 3].copy_from_slice(&complete[sector..size / 3]);
            std::fs::write(&path.0, &content).unwrap();
            drop(FileStore::open(&path.0).unwrap());
            assert_eq!(std::fs::read(&path.0).unwrap(), complete);
        }

        // With a change it must not start again, also if both slots are damaged.
        let store = FileStore::open(&path.0).unwrap();
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
        drop(store);
        let mut content = std::fs::read(&path.0).unwrap();
        content[100] ^= 1;
        content[PAGE_SIZE + 100] ^= 1;
        std::fs::write(&path.0, &content).unwrap();
        assert!(matches!(
            FileStore::open(&path.0),
            Err(Error::CorruptPage(_))
        ));
        assert_eq!(std::fs::read(&path.0).unwrap(), content);
    }

    #[test]
    fn writes_continue_after_a_failed_sync() {
        let disk = SimDisk::default();
        let store = FileStore::open_on(disk.clone()).unwrap();
        put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
        disk.fail_next_sync();
        let failed = put(&store, MAIN_BRANCH, b"a", b"2");
        assert!(matches!(failed, Err(Error::Io(_))));
        assert_eq!(read_all(&store, MAIN_BRANCH)[&b"a"[..]], b"1");
        put(&store, MAIN_BRANCH, b"b", b"3").unwrap();
        drop(store);
        let store = FileStore::open_on(crash(&disk.lock().operations, &mut Random(1))).unwrap();
        let expected = [(b"a", b"1"), (b"b", b"3")];
        let expected = expected.map(|(key, value)| (key.to_vec(), value.to_vec()));
        assert_eq!(read_all(&store, MAIN_BRANCH), Records::from(expected));
    }

    #[test]
    fn full_disk_loses_no_space() {
        let disk = SimDisk::default();
        let store = FileStore::open_on(disk.clone()).unwrap();
        put(&store, MAIN_BRANCH, b"a", &[1; 50_000]).unwrap();
        let used = run(store.used_pages()).unwrap();
        for _ in 0..10 {
            disk.fail_next_write();
            let failed = put(&store, MAIN_BRANCH, b"b", &[2; 50_000]);
            assert!(matches!(failed, Err(Error::Io(_))));
        }
        assert_eq!(run(store.used_pages()).unwrap(), used);
        put(&store, MAIN_BRANCH, b"b", &[3; 50_000]).unwrap();
        assert_eq!(read_all(&store, MAIN_BRANCH).len(), 2);
    }

    #[test]
    fn rejected_changes_write_nothing() {
        let disk = SimDisk::default();
        let store = FileStore::create(disk.clone()).unwrap();
        put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
        let first = run(store.allocate(&[1])).unwrap()[0];
        let page = run(store.read(&[PageId(first.0 - 1)])).unwrap().remove(0);
        let operations = disk.lock().operations.len();

        let current = *run(store.root(MAIN_BRANCH)).unwrap();
        let commit = |base, root, ids: &[u64]| {
            let commit = Commit {
                base: Root {
                    version: Version(base),
                    page: current.page,
                },
                root: Some(PageId(root)),
                pages: ids.iter().map(|id| (PageId(*id), page.clone())).collect(),
            };
            run(store.commit(MAIN_BRANCH, commit)).unwrap_err()
        };
        let id = first.0;
        // A slot, a page in use, an ID that was not allocated, a duplicate, and a
        // bad root.
        assert!(matches!(commit(1, id, &[id, 0]), Error::InvalidCommit(_)));
        assert!(matches!(
            commit(1, id, &[id, id - 1]),
            Error::InvalidCommit(_)
        ));
        assert!(matches!(
            commit(1, id, &[id, id + 1]),
            Error::InvalidCommit(_)
        ));
        assert!(matches!(commit(1, id, &[id, id]), Error::InvalidCommit(_)));
        assert!(matches!(commit(1, id + 1, &[id]), Error::InvalidCommit(_)));
        assert!(matches!(
            run(store.create_branch(&"x".repeat(5_000), MAIN_BRANCH)),
            Err(Error::BranchTableFull)
        ));
        assert!(matches!(commit(0, id, &[id]), Error::Conflict { .. }));
        assert_eq!(disk.lock().operations.len(), operations);
        // A conflict gives the ID back.
        assert_eq!(run(store.allocate(&[1])).unwrap(), [first]);
    }

    #[test]
    fn gc_keeps_the_file_small() {
        let disk = SimDisk::default();
        let store = FileStore::create(disk.clone()).unwrap();
        for i in 0..1_000u32 {
            put(&store, MAIN_BRANCH, b"key", &[i as u8; 10_000]).unwrap();
            if i % 10 == 0 {
                run(collect_garbage(&store)).unwrap();
            }
        }
        // Each commit writes 4 pages, so without GC there would be 4000.
        let pages = disk.lock().bytes.len() / PAGE_SIZE;
        assert!(pages < 60, "{pages} pages");
    }

    #[test]
    fn power_failure_after_a_killed_process_is_safe() {
        let disk = SimDisk::default();
        let store = FileStore::create(disk.clone()).unwrap();
        put(&store, MAIN_BRANCH, b"key", b"1").unwrap();
        put(&store, MAIN_BRANCH, b"key", b"2").unwrap();

        // The process is killed right before the sync. The system still has all
        // writes, so the new root is found, but it may not be on disk.
        let last = disk.lock().operations.pop();
        assert!(matches!(last, Some(Operation::Sync)));
        let store = FileStore::load(disk.clone()).unwrap();
        assert_eq!(read_all(&store, MAIN_BRANCH)[&b"key"[..]], b"2");
        let start = disk.lock().operations.len();
        run(collect_garbage(&store)).unwrap();
        put(&store, MAIN_BRANCH, b"key", b"3").unwrap();

        let sim = disk.lock();
        let mut random = Random(1);
        for crash_at in start..=sim.operations.len() {
            for _ in 0..50 {
                let disk = crash(&sim.operations[..crash_at], &mut random);
                let records = read_all(&FileStore::load(disk).unwrap(), MAIN_BRANCH);
                assert!([&b"2"[..], b"3"].contains(&&records[&b"key"[..]][..]));
            }
        }
    }

    #[test]
    fn small_commits_wait_for_the_disk_once() {
        let disk = SimDisk::default();
        let store = FileStore::create(disk.clone()).unwrap();
        let syncs = |value_size| {
            let start = disk.lock().operations.len();
            put(&store, MAIN_BRANCH, b"key", &vec![1; value_size]).unwrap();
            let operations = &disk.lock().operations[start..];
            let syncs = operations.iter();
            syncs.filter(|o| matches!(o, Operation::Sync)).count()
        };
        assert_eq!(syncs(10), 1);
        assert_eq!(syncs(100_000), 1);
        assert_eq!(syncs(1_000_000), 2);
    }

    #[test]
    fn power_failure_never_loses_or_damages_a_commit() {
        let disk = SimDisk::default();
        let store = FileStore::create(disk.clone()).unwrap();
        let operation_count = || disk.lock().operations.len();
        let mut random = Random(1);

        // The content of every branch after each change, and the number of disk
        // operations at the moment the change was reported as done.
        let mut branches = BTreeMap::from([(MAIN_BRANCH, Records::new())]);
        let mut states = vec![(operation_count(), branches.clone())];
        let mut freed = 0;
        for i in 0..40 {
            if i == 10 {
                run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
                branches.insert("dev", branches[MAIN_BRANCH].clone());
            } else if i == 30 {
                run(store.delete_branch("dev")).unwrap();
                branches.remove("dev");
            } else {
                let branch = if branches.contains_key("dev") && random.below(2) == 0 {
                    "dev"
                } else {
                    MAIN_BRANCH
                };
                let records = branches.get_mut(branch).unwrap();
                let mut txn = run(WriteTxn::begin(&store, branch)).unwrap();
                for _ in 0..10 {
                    let (key, value) = (random.bytes(6), random.bytes(3_000));
                    run(txn.put(&key, &value)).unwrap();
                    records.insert(key, value);
                }
                if i % 8 == 0 {
                    // Too many pages to list in the slot.
                    let value = vec![i as u8; 2 * MAX_LISTED_PAGES * PAGE_SIZE];
                    run(txn.put(b"large", &value)).unwrap();
                    records.insert(b"large".to_vec(), value);
                }
                let key = records.keys().next().unwrap().clone();
                run(txn.delete(&key)).unwrap();
                records.remove(&key);
                run(txn.commit()).unwrap();
            }
            states.push((operation_count(), branches.clone()));
            if i % 3 == 0 {
                freed += run(collect_garbage(&store)).unwrap();
            }
        }
        assert!(freed > 100);

        let sim = disk.lock();
        for crash_at in states[0].0..=sim.operations.len() {
            for _ in 0..5 {
                let disk = crash(&sim.operations[..crash_at], &mut random);
                let store = FileStore::load(disk).unwrap();
                let names: Vec<_> = store.meta().branches.keys().cloned().collect();
                let found: BTreeMap<&str, Records> = names
                    .iter()
                    .map(|name| (name.as_str(), read_all(&store, name)))
                    .collect();

                // Every change reported as done must be there. The one being
                // saved may be there too, but only as a whole.
                let done = states.partition_point(|(count, _)| *count <= crash_at);
                let saved = found == states[done - 1].1;
                let in_progress = states.get(done).is_some_and(|(_, state)| found == *state);
                assert!(saved || in_progress, "wrong state after {crash_at}");

                // The store must keep working, without damaging other branches,
                // also when it reuses space.
                run(collect_garbage(&store)).unwrap();
                put(&store, MAIN_BRANCH, b"after", b"crash").unwrap();
                let mut expected = found[MAIN_BRANCH].clone();
                expected.insert(b"after".to_vec(), b"crash".to_vec());
                assert!(read_all(&store, MAIN_BRANCH) == expected);
                if let Some(dev) = found.get("dev") {
                    assert!(read_all(&store, "dev") == *dev);
                }
            }
        }
    }
}
