//! Pieces of segments on a local disk, so that reading a page again needs no request.
//!
//! ```text
//! <cache>/lock
//! <cache>/<database id>/<segment>-<piece>
//!   CRC-32 of each PAGE_SIZE of the piece, 4 bytes each, PIECE / PAGE_SIZE of them
//!   the piece: PIECE bytes of the segment, or fewer at its end
//! ```
//!
//! Segments never change, so a piece never needs to be updated, only deleted. One cache is
//! shared by all databases of a server, and its size is the same however many there are.
//!
//! A piece is written to a temporary file and renamed, and never synced: after a crash, a
//! checksum finds what is broken, and it is read again. An error of the cache is never an
//! error of a read. A file can be deleted while it is read, as the read still sees it.

use std::{
    collections::HashMap,
    fmt, fs,
    fs::File,
    io,
    os::unix::fs::FileExt,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use super::encoding::DatabaseId;
use crate::store::{CacheUsage, Error, ObjectStore, PAGE_SIZE, Result};

/// A miss reads this much, so that the pages around a page need no request of their own.
pub const PIECE: u64 = 1 << 20;
const CHUNKS: usize = PIECE as usize / PAGE_SIZE;
const HEADER: u64 = (CHUNKS * 4) as u64;

/// All clones are the same cache.
#[derive(Clone)]
pub struct DiskCache(Arc<Inner>);

struct Inner {
    root: PathBuf,
    /// Can change while it is open.
    capacity: AtomicU64,
    state: Mutex<Pieces>,
    /// Names of temporary files.
    next_temporary: AtomicU64,
    /// Reads of a piece from the disk.
    hits: AtomicU64,
    /// Reads of a piece that was not there.
    misses: AtomicU64,
    /// Held while the cache is open, so that no other process uses the same directory.
    _lock: File,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    database: DatabaseId,
    segment: u64,
    piece: u64,
}

/// The pieces on the disk, evicted with CLOCK.
#[derive(Default)]
struct Pieces {
    entries: HashMap<Key, Entry>,
    ring: Vec<Key>,
    hand: usize,
    /// Of all files.
    bytes: u64,
}

struct Entry {
    /// Of the file.
    length: u64,
    referenced: bool,
    /// Where it is in `ring`.
    position: usize,
}

impl Pieces {
    fn insert(&mut self, key: Key, length: u64) -> bool {
        if self.entries.contains_key(&key) {
            return false;
        }
        let position = self.ring.len();
        self.ring.push(key);
        let entry = Entry {
            length,
            referenced: true,
            position,
        };
        self.entries.insert(key, entry);
        self.bytes += length;
        true
    }

    fn remove(&mut self, key: &Key) -> bool {
        let Some(entry) = self.entries.remove(key) else {
            return false;
        };
        self.bytes -= entry.length;
        self.ring.swap_remove(entry.position);
        if let Some(moved) = self.ring.get(entry.position) {
            self.entries.get_mut(moved).expect("in the ring").position = entry.position;
        }
        true
    }

    /// Removes pieces until they fit, and returns them.
    fn evict(&mut self, capacity: u64) -> Vec<Key> {
        let mut evicted = Vec::new();
        while self.bytes > capacity {
            if self.hand >= self.ring.len() {
                self.hand = 0;
            }
            let key = self.ring[self.hand];
            let entry = self.entries.get_mut(&key).expect("in the ring");
            if entry.referenced {
                entry.referenced = false;
                self.hand += 1;
            } else {
                // The last one takes its place in the ring, and the hand stays to look at it.
                self.remove(&key);
                evicted.push(key);
            }
        }
        evicted
    }
}

impl fmt::Debug for DiskCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let root = &self.0.root;
        write!(f, "DiskCache({root:?}, {} bytes)", self.capacity())
    }
}

impl DiskCache {
    /// Opens the cache in `root`, creating it if needed, with what an earlier process left
    /// there. Fails if another process has it open.
    pub fn open(root: impl Into<PathBuf>, capacity: u64) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        let lock = File::create(root.join("lock"))?;
        if lock.try_lock().is_err() {
            return Err(io::Error::other(format!(
                "another process uses the disk cache in {}",
                root.display()
            )));
        }
        let mut pieces = Pieces::default();
        for directory in fs::read_dir(&root)? {
            let directory = directory?;
            let Some(database) = parse_database(&directory.file_name().to_string_lossy()) else {
                continue;
            };
            for file in fs::read_dir(directory.path())? {
                let file = file?;
                let name = file.file_name().to_string_lossy().into_owned();
                match parse_piece(&name) {
                    Some((segment, piece)) => {
                        let key = Key {
                            database,
                            segment,
                            piece,
                        };
                        pieces.insert(key, file.metadata()?.len());
                    }
                    // A temporary file of a write that did not finish.
                    None if name.ends_with(".tmp") => fs::remove_file(file.path())?,
                    None => {}
                }
            }
        }
        let cache = Self(Arc::new(Inner {
            root,
            capacity: AtomicU64::new(0),
            state: Mutex::new(pieces),
            next_temporary: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            _lock: lock,
        }));
        cache.resize(capacity);
        Ok(cache)
    }

    fn capacity(&self) -> u64 {
        self.0.capacity.load(Ordering::Relaxed)
    }

    /// Keeps at most `capacity` bytes from now on, and deletes the pieces that no longer fit.
    pub fn resize(&self, capacity: u64) {
        let evicted = {
            // With the lock, so that a write that ends now evicts for the new size, or this does.
            let mut state = self.state();
            self.0.capacity.store(capacity, Ordering::Relaxed);
            state.evict(capacity)
        };
        self.delete(&evicted);
    }

    fn state(&self) -> MutexGuard<'_, Pieces> {
        self.0.state.lock().expect("disk cache lock poisoned")
    }

    fn path(&self, key: &Key) -> PathBuf {
        let database: String = key
            .database
            .0
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let name = format!("{:020}-{}", key.segment, key.piece);
        self.0.root.join(database).join(name)
    }

    fn delete(&self, keys: &[Key]) {
        for key in keys {
            let _ = fs::remove_file(self.path(key));
        }
    }

    /// Reads `length` bytes at `offset` of a segment of `segment_length` bytes, from the disk
    /// or from `objects`, and keeps what it read. `None` if the segment does not exist.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn read(
        &self,
        objects: &impl ObjectStore,
        key: &str,
        database: DatabaseId,
        segment: u64,
        segment_length: u64,
        offset: u64,
        length: u64,
    ) -> Result<Option<Vec<u8>>> {
        let end = offset + length;
        if length == 0 || end > segment_length {
            return objects.get_range(key, offset, length).await;
        }
        let at = |piece| Key {
            database,
            segment,
            piece,
        };
        let last = (end - 1) / PIECE;
        let mut bytes = Vec::with_capacity(length as usize);
        let mut piece = offset / PIECE;
        while piece <= last {
            // The part of this piece that is wanted.
            let from = offset.max(piece * PIECE) - piece * PIECE;
            let to = end.min((piece + 1) * PIECE) - piece * PIECE;
            if let Some(found) = self.read_piece(&at(piece), from, to) {
                bytes.extend_from_slice(&found);
                piece += 1;
                continue;
            }
            // The pieces that are not here, read with one request.
            let mut until = piece + 1;
            while until <= last && !self.state().entries.contains_key(&at(until)) {
                until += 1;
            }
            let start = piece * PIECE;
            let stop = segment_length.min(until * PIECE);
            let Some(read) = objects.get_range(key, start, stop - start).await? else {
                return Ok(None);
            };
            if read.len() as u64 != stop - start {
                let reason = "a segment is shorter than its header says";
                return Err(Error::CorruptObject(reason));
            }
            for (index, content) in read.chunks(PIECE as usize).enumerate() {
                self.store(at(piece + index as u64), content);
            }
            let wanted = offset.max(start) - start..end.min(stop) - start;
            bytes.extend_from_slice(&read[wanted.start as usize..wanted.end as usize]);
            piece = until;
        }
        Ok(Some(bytes))
    }

    /// Bytes `from..to` of a piece, if it is here and not broken.
    fn read_piece(&self, key: &Key, from: u64, to: u64) -> Option<Vec<u8>> {
        let length = {
            let mut state = self.state();
            let Some(entry) = state.entries.get_mut(key) else {
                self.0.misses.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            entry.referenced = true;
            entry.length
        };
        let read = || -> io::Result<Option<Vec<u8>>> {
            let file = File::open(self.path(key))?;
            // Cut short, by a crash or by someone else.
            if file.metadata()?.len() != length {
                return Ok(None);
            }
            // Whole chunks, so that their checksums can be checked.
            let size = PAGE_SIZE as u64;
            let (first, end) = (from / size, to.div_ceil(size));
            let mut checksums = vec![0; (end - first) as usize * 4];
            file.read_exact_at(&mut checksums, first * 4)?;
            let stop = (end * size).min(length - HEADER);
            let mut content = vec![0; (stop - first * size) as usize];
            file.read_exact_at(&mut content, HEADER + first * size)?;
            let chunks = content.chunks(PAGE_SIZE).zip(checksums.as_chunks::<4>().0);
            if chunks
                .into_iter()
                .any(|(chunk, sum)| crc32fast::hash(chunk).to_le_bytes() != *sum)
            {
                return Ok(None);
            }
            let start = (from - first * size) as usize;
            Ok(Some(content[start..start + (to - from) as usize].to_vec()))
        };
        match read() {
            Ok(Some(bytes)) => {
                self.0.hits.fetch_add(1, Ordering::Relaxed);
                Some(bytes)
            }
            // Broken, or deleted by someone else: it is read again.
            _ => {
                self.0.misses.fetch_add(1, Ordering::Relaxed);
                if self.state().remove(key) {
                    self.delete(&[*key]);
                }
                None
            }
        }
    }

    /// Keeps a piece. If that fails, it is not kept.
    fn store(&self, key: Key, content: &[u8]) {
        let path = self.path(&key);
        let number = self.0.next_temporary.fetch_add(1, Ordering::Relaxed);
        let temporary = path.with_extension(format!("{number}.tmp"));
        let write = || -> io::Result<()> {
            let mut bytes = Vec::with_capacity(HEADER as usize + content.len());
            for chunk in 0..CHUNKS {
                let chunk = content.get(chunk * PAGE_SIZE..).unwrap_or_default();
                let chunk = &chunk[..chunk.len().min(PAGE_SIZE)];
                bytes.extend_from_slice(&crc32fast::hash(chunk).to_le_bytes());
            }
            bytes.extend_from_slice(content);
            fs::create_dir_all(path.parent().expect("in a directory"))?;
            fs::write(&temporary, &bytes)?;
            fs::rename(&temporary, &path)
        };
        if write().is_err() {
            let _ = fs::remove_file(&temporary);
            return;
        }
        let evicted = {
            let mut state = self.state();
            state.insert(key, HEADER + content.len() as u64);
            state.evict(self.capacity())
        };
        self.delete(&evicted);
    }

    /// Keeps a whole segment.
    pub(super) fn store_segment(&self, database: DatabaseId, segment: u64, bytes: &[u8]) {
        for (piece, content) in bytes.chunks(PIECE as usize).enumerate() {
            let key = Key {
                database,
                segment,
                piece: piece as u64,
            };
            self.store(key, content);
        }
    }

    /// Forgets a segment, which was deleted, or whose name is used again.
    pub(super) fn forget(&self, database: DatabaseId, segment: u64) {
        let removed: Vec<_> = {
            let mut state = self.state();
            let keys = state.entries.keys();
            let keys = keys.filter(|key| key.database == database && key.segment == segment);
            let keys: Vec<_> = keys.copied().collect();
            keys.into_iter().filter(|key| state.remove(key)).collect()
        };
        self.delete(&removed);
    }

    /// The bytes of all pieces.
    pub fn bytes(&self) -> u64 {
        self.state().bytes
    }

    /// How full it is, and how often it had what was looked for.
    pub fn usage(&self) -> CacheUsage {
        CacheUsage {
            bytes: self.bytes(),
            capacity: self.capacity(),
            hits: self.0.hits.load(Ordering::Relaxed),
            misses: self.0.misses.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    pub(super) fn hits(&self) -> u64 {
        self.0.hits.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn pieces(&self) -> usize {
        self.state().entries.len()
    }

    #[cfg(test)]
    pub(super) fn file_of(&self, database: DatabaseId, segment: u64, piece: u64) -> PathBuf {
        self.path(&Key {
            database,
            segment,
            piece,
        })
    }
}

fn parse_database(name: &str) -> Option<DatabaseId> {
    if name.len() != 32 {
        return None;
    }
    let mut id = [0; 16];
    for (index, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(name.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(DatabaseId(id))
}

fn parse_piece(name: &str) -> Option<(u64, u64)> {
    let (segment, piece) = name.split_once('-')?;
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(segment) || !digits(piece) {
        return None;
    }
    Some((segment.parse().ok()?, piece.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TemporaryDirectory;
    use crate::{
        store::MemoryObjects,
        test_util::{Random, run},
    };

    const DATABASE: DatabaseId = DatabaseId([3; 16]);

    /// A segment of a few pieces, the last one short.
    fn segment(objects: &MemoryObjects, sequence: u64, random: &mut Random) -> Vec<u8> {
        let length = 3 * PIECE as usize + 5 * PAGE_SIZE;
        let bytes: Vec<u8> = (0..length).map(|_| random.below(256) as u8).collect();
        run(objects.put_new(&key(sequence), bytes.clone())).unwrap();
        bytes
    }

    fn key(sequence: u64) -> String {
        format!("segment/{sequence:020}")
    }

    fn read(
        cache: &DiskCache,
        objects: &MemoryObjects,
        segment: (u64, &[u8]),
        offset: u64,
        length: u64,
    ) -> Option<Vec<u8>> {
        let (sequence, bytes) = segment;
        let length_of = bytes.len() as u64;
        let key = key(sequence);
        let read = cache.read(objects, &key, DATABASE, sequence, length_of, offset, length);
        run(read).unwrap()
    }

    #[test]
    fn reads_are_right_and_the_second_needs_no_request() {
        let directory = TemporaryDirectory::new("cache-reads");
        let cache = DiskCache::open(directory.path(), 64 * PIECE).unwrap();
        let objects = MemoryObjects::new();
        let mut random = Random(1);
        let bytes = segment(&objects, 1, &mut random);
        for _ in 0..200 {
            let offset = random.below(bytes.len()) as u64;
            let length = random.below(bytes.len() - offset as usize) as u64 + 1;
            let wanted = &bytes[offset as usize..(offset + length) as usize];
            let first = read(&cache, &objects, (1, &bytes), offset, length).unwrap();
            assert_eq!(first, wanted);
            let gets = objects.requests().gets;
            let second = read(&cache, &objects, (1, &bytes), offset, length).unwrap();
            assert_eq!(second, wanted);
            assert_eq!(objects.requests().gets, gets);
        }
        // All pieces of the segment, and nothing else.
        assert_eq!(cache.pieces(), 4);
        assert_eq!(cache.bytes(), bytes.len() as u64 + 4 * HEADER);
    }

    #[test]
    fn pieces_that_are_not_there_are_read_with_one_request() {
        let directory = TemporaryDirectory::new("cache-one-request");
        let cache = DiskCache::open(directory.path(), 64 * PIECE).unwrap();
        let objects = MemoryObjects::new();
        let bytes = segment(&objects, 1, &mut Random(2));
        read(&cache, &objects, (1, &bytes), PIECE + 10, 1).unwrap();
        let gets = objects.requests().gets;
        // Pieces 0, 2 and 3 are not there, so it takes one for 0, and one for 2 and 3.
        let all = read(&cache, &objects, (1, &bytes), 0, bytes.len() as u64).unwrap();
        assert_eq!(all, bytes);
        assert_eq!(objects.requests().gets, gets + 2);
    }

    #[test]
    fn it_never_grows_beyond_its_size() {
        let directory = TemporaryDirectory::new("cache-size");
        let capacity = 5 * PIECE;
        let cache = DiskCache::open(directory.path(), capacity).unwrap();
        let objects = MemoryObjects::new();
        let mut random = Random(3);
        let segments: Vec<_> = (1..=4)
            .map(|sequence| segment(&objects, sequence, &mut random))
            .collect();
        for _ in 0..100 {
            let index = random.below(segments.len());
            let bytes = &segments[index];
            let offset = random.below(bytes.len()) as u64;
            let length =
                random.below((bytes.len() - offset as usize).min(PAGE_SIZE * 3)) as u64 + 1;
            let found = read(&cache, &objects, (index as u64 + 1, bytes), offset, length).unwrap();
            assert_eq!(found, bytes[offset as usize..(offset + length) as usize]);
            assert!(cache.bytes() <= capacity);
        }
        let files = fs::read_dir(
            directory
                .path()
                .join(format!("{:032x}", u128::from_be_bytes([3; 16]))),
        )
        .unwrap()
        .count();
        assert_eq!(files, cache.pieces());

        // Smaller: what no longer fits is deleted at once. Larger: it fills up again.
        cache.resize(2 * PIECE);
        assert!(cache.bytes() <= 2 * PIECE && cache.pieces() > 0);
        assert_eq!(cache.usage().capacity, 2 * PIECE);
        let folder = directory
            .path()
            .join(format!("{:032x}", u128::from_be_bytes([3; 16])));
        assert_eq!(fs::read_dir(&folder).unwrap().count(), cache.pieces());
        cache.resize(8 * PIECE);
        for (bytes, sequence) in segments.iter().zip(1..) {
            read(&cache, &objects, (sequence, bytes), 0, bytes.len() as u64).unwrap();
        }
        assert!(cache.bytes() > 2 * PIECE && cache.bytes() <= 8 * PIECE);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), cache.pieces());
    }

    #[test]
    fn a_broken_piece_is_read_again() {
        let directory = TemporaryDirectory::new("cache-broken");
        let cache = DiskCache::open(directory.path(), 64 * PIECE).unwrap();
        let objects = MemoryObjects::new();
        let bytes = segment(&objects, 1, &mut Random(4));
        let length = bytes.len() as u64;
        read(&cache, &objects, (1, &bytes), 0, length).unwrap();
        let file = cache.file_of(DATABASE, 1, 1);
        // A byte of the content, then the end of a file, then a file that is gone.
        let mut content = fs::read(&file).unwrap();
        content[HEADER as usize + 3 * PAGE_SIZE + 7] ^= 1;
        fs::write(&file, &content).unwrap();
        let short = cache.file_of(DATABASE, 1, 2);
        let content = fs::read(&short).unwrap();
        fs::write(&short, &content[..content.len() / 2]).unwrap();
        fs::remove_file(cache.file_of(DATABASE, 1, 3)).unwrap();
        for piece in 1..=3 {
            let gets = objects.requests().gets;
            let offset = piece * PIECE + 3 * PAGE_SIZE as u64;
            let found = read(&cache, &objects, (1, &bytes), offset.min(length - 1), 1).unwrap();
            assert_eq!(found, [bytes[offset.min(length - 1) as usize]]);
            assert_eq!(objects.requests().gets, gets + 1, "piece {piece}");
        }
        let gets = objects.requests().gets;
        assert_eq!(
            read(&cache, &objects, (1, &bytes), 0, length).unwrap(),
            bytes
        );
        assert_eq!(objects.requests().gets, gets);
    }

    #[test]
    fn what_was_cached_is_there_after_a_restart() {
        let directory = TemporaryDirectory::new("cache-restart");
        let objects = MemoryObjects::new();
        let bytes = segment(&objects, 1, &mut Random(5));
        let length = bytes.len() as u64;
        {
            let cache = DiskCache::open(directory.path(), 64 * PIECE).unwrap();
            read(&cache, &objects, (1, &bytes), 0, length).unwrap();
            // A write that a crash interrupted.
            let unfinished = cache.file_of(DATABASE, 2, 0).with_extension("7.tmp");
            fs::write(unfinished, b"half").unwrap();
        }
        let cache = DiskCache::open(directory.path(), 64 * PIECE).unwrap();
        assert_eq!(cache.pieces(), 4);
        let gets = objects.requests().gets;
        assert_eq!(
            read(&cache, &objects, (1, &bytes), 0, length).unwrap(),
            bytes
        );
        assert_eq!(objects.requests().gets, gets);
        assert!(
            !cache
                .file_of(DATABASE, 2, 0)
                .with_extension("7.tmp")
                .exists()
        );
        drop(cache);
        // A smaller size takes effect when it is opened.
        let cache = DiskCache::open(directory.path(), 2 * PIECE).unwrap();
        assert!(cache.bytes() <= 2 * PIECE);
    }

    #[test]
    fn two_processes_cannot_share_a_cache() {
        let directory = TemporaryDirectory::new("cache-lock");
        let cache = DiskCache::open(directory.path(), PIECE).unwrap();
        // A second open file is locked like by another process.
        let error = DiskCache::open(directory.path(), PIECE).unwrap_err();
        assert!(error.to_string().contains("another process"), "{error}");
        drop(cache);
        DiskCache::open(directory.path(), PIECE).unwrap();
    }

    #[test]
    fn a_forgotten_segment_is_read_again() {
        let directory = TemporaryDirectory::new("cache-forget");
        let cache = DiskCache::open(directory.path(), 64 * PIECE).unwrap();
        let objects = MemoryObjects::new();
        let bytes = segment(&objects, 1, &mut Random(6));
        read(&cache, &objects, (1, &bytes), 0, 10).unwrap();
        cache.forget(DATABASE, 1);
        assert_eq!(cache.pieces(), 0);
        assert!(!cache.file_of(DATABASE, 1, 0).exists());
        // Another segment with this name.
        run(objects.delete(&[key(1)])).unwrap();
        let other = segment(&objects, 1, &mut Random(7));
        assert_eq!(
            read(&cache, &objects, (1, &other), 0, 10).unwrap(),
            other[..10]
        );
    }

    #[test]
    fn a_missing_segment_is_none() {
        let directory = TemporaryDirectory::new("cache-missing");
        let cache = DiskCache::open(directory.path(), 64 * PIECE).unwrap();
        let objects = MemoryObjects::new();
        let key = key(9);
        let read = cache.read(&objects, &key, DATABASE, 9, 3 * PIECE, PIECE, 10);
        assert_eq!(run(read).unwrap(), None);
        assert_eq!(cache.pieces(), 0);
    }
}
