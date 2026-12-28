//! How the local log saves a page: only what is new in it, if it can.
//!
//! ```text
//! page:  ID (u64), kind (u8), and then
//!   0  whole:       the page
//!   1  compressed:  CRC-32 of the page (u32), length (u16), LZ4 of the page
//!   2  changed:     number of the base (u32), and then as in 1, but with the base as the
//!                   dictionary of LZ4, so that what is the same takes almost nothing
//! ```
//!
//! A page that is only changed a little is a new page here, as pages are never overwritten.
//! Every page of kind 0 or 1 is a **base**. They are numbered from 0 in each file, and a changed
//! page is the difference to one in a record before, **in the same file**. So a file needs
//! nothing else to be read, and can be deleted, or read much later, on its own.
//!
//! A base is never a changed page itself, so any page takes at most two reads. A page that
//! differs too much from its base becomes a new one.
//!
//! Records have a checksum already. The one of the page finds a mistake in how it was put
//! together again, and not only damage.

use std::{collections::HashMap, io, panic::resume_unwind, sync::Arc, thread};

use lz4_flex::block::{compress, compress_with_dict, decompress_into, decompress_into_with_dict};

use super::{
    disk::DiskFile,
    encoding::{Reader, Writer},
};
use crate::store::{Error, PAGE_SIZE, Page, PageId, Result};

const WHOLE: u8 = 0;
const COMPRESSED: u8 = 1;
const CHANGED: u8 = 2;

/// If the difference takes more, the page becomes a base.
const MOST_CHANGED: usize = PAGE_SIZE / 4;

/// Bytes before what LZ4 wrote: the checksum of the page, and the length.
const PACKED_HEAD: usize = 6;

/// The most memory for the bases of one file. The others are read from it, so a long time
/// without a flush costs disk, not memory.
pub(super) const MOST_IN_MEMORY: usize = 32 << 20;

/// With fewer pages for each, starting a thread costs more than it saves.
const PAGES_FOR_A_THREAD: usize = 12;

/// The most threads that pack the pages of one record, with the one that writes it.
const MOST_THREADS: usize = 4;

const DAMAGED: Error = Error::CorruptObject("a page of the local log is damaged");

/// Where a log is read from.
#[derive(Clone)]
pub(super) enum Source {
    File(Arc<DiskFile>),
    /// One that was uploaded.
    Object(Arc<Vec<u8>>),
}

/// Where bytes are in a file.
#[derive(Clone, Copy)]
struct Place {
    offset: u64,
    length: usize,
}

impl Place {
    fn read(self, source: &Source) -> io::Result<Vec<u8>> {
        match source {
            Source::File(file) => {
                let mut bytes = vec![0; self.length];
                file.read_exact_at(&mut bytes, self.offset)?;
                Ok(bytes)
            }
            Source::Object(bytes) => {
                let start = self.offset as usize;
                let bytes = bytes.get(start..start + self.length);
                Ok(bytes.ok_or(io::ErrorKind::UnexpectedEof)?.to_vec())
            }
        }
    }
}

/// A page that others can be the difference to.
struct Base {
    source: Source,
    /// Counted from 0 in each file.
    number: u32,
    /// Of its bytes, or of what they were packed to if that is shorter.
    place: Place,
}

impl Base {
    fn page(&self) -> Result<Page> {
        let bytes = self.place.read(&self.source)?;
        match bytes.as_slice().try_into() {
            Ok(page) => Ok(Page::new(page)),
            Err(_) => unpack(&bytes, None),
        }
    }
}

/// A page that is in the log.
#[derive(Clone)]
pub(super) struct LogPage {
    base: Arc<Base>,
    /// Where the difference is, unless it is the base itself.
    changed: Option<Place>,
}

impl LogPage {
    /// All bytes of the page are at `offset`.
    pub fn whole(source: Source, offset: u64) -> Self {
        let place = Place {
            offset,
            length: PAGE_SIZE,
        };
        let base = Base {
            source,
            number: 0,
            place,
        };
        Self {
            base: Arc::new(base),
            changed: None,
        }
    }

    pub fn read(&self) -> Result<Page> {
        let base = self.base.page()?;
        match self.changed {
            Some(place) => unpack(&place.read(&self.base.source)?, Some(&base)),
            None => Ok(base),
        }
    }
}

#[derive(Clone, Copy)]
struct Totals {
    count: u32,
    memory: usize,
}

/// A base, and its page if there was memory for it.
#[derive(Clone)]
pub(super) struct Known {
    base: Arc<Base>,
    in_memory: Option<Page>,
}

impl Known {
    fn page(&self) -> Result<Page> {
        match &self.in_memory {
            Some(page) => Ok(page.clone()),
            None => self.base.page(),
        }
    }
}

/// A page as the file gets it.
pub(super) enum Packed {
    /// The difference to this base.
    Changed(Known, Vec<u8>),
    Compressed(Vec<u8>),
    Whole,
}

/// The pages of one file, while it is written or read.
pub(super) struct LogPages {
    source: Source,
    /// The base of each page. If an ID was used again, of the newest page.
    bases: HashMap<PageId, Known>,
    /// How many bases the file has, and how much memory they may still take.
    totals: Totals,
    /// The same, with the record that is being written.
    new_totals: Totals,
    /// The bases of the pages in the record that is being written.
    new: Vec<(PageId, Known)>,
    /// Only while reading a file: its bases, by their number.
    read: Vec<Known>,
}

impl LogPages {
    pub fn new(source: Source, memory: usize) -> Self {
        let totals = Totals { count: 0, memory };
        Self {
            source,
            bases: HashMap::new(),
            totals,
            new_totals: totals,
            new: Vec::new(),
            read: Vec::new(),
        }
    }

    /// Before each record. What was written since [`saved`](Self::saved) is not in the file.
    pub fn begin_record(&mut self) {
        self.new.clear();
        self.new_totals = self.totals;
    }

    /// After a record is in the file, as only then its pages can be used by later ones.
    pub fn saved(&mut self) {
        self.bases.extend(self.new.drain(..));
        self.totals = self.new_totals;
    }

    fn add_base(&mut self, page: &Page, place: Place) -> Known {
        let in_memory = (self.new_totals.memory >= PAGE_SIZE).then(|| page.clone());
        self.new_totals.memory -= in_memory.as_ref().map_or(0, |_| PAGE_SIZE);
        let base = Arc::new(Base {
            source: self.source.clone(),
            number: self.new_totals.count,
            place,
        });
        self.new_totals.count += 1;
        Known { base, in_memory }
    }

    /// Packs the pages of a record, which is most of the work of writing them. `older` gives
    /// the ID of the page that each was made from. It is only a hint: what is written is the
    /// difference to a page that the file has, so a wrong one only takes more space.
    ///
    /// Each page only needs the bases of the records before, so many pages are packed by a few
    /// threads at once. Only one change is saved at a time, and all others that are ready wait
    /// for it, so this is where their time goes. The result is the same with any number of
    /// threads.
    pub fn pack_all(
        &self,
        pages: &[(PageId, Page)],
        older: &HashMap<PageId, PageId>,
    ) -> Result<Vec<Packed>> {
        let pack_some = |pages: &[(PageId, Page)]| -> Result<Vec<Packed>> {
            let pages = pages.iter();
            let packed = pages.map(|(id, page)| self.pack(page, older.get(id).copied()));
            packed.collect()
        };
        let threads = (pages.len() / PAGES_FOR_A_THREAD).min(MOST_THREADS);
        if threads < 2 {
            return pack_some(pages);
        }
        let mut parts = pages.chunks(pages.len().div_ceil(threads));
        let first = parts.next().unwrap_or_default();
        thread::scope(|scope| {
            // Without a name and with the default stack, as it only packs.
            let start = |part| thread::Builder::new().spawn_scoped(scope, move || pack_some(part));
            let others: Vec<_> = parts.map(|part| (part, start(part))).collect();
            let mut all = pack_some(first)?;
            for (part, started) in others {
                let packed = match started {
                    Ok(thread) => thread.join().unwrap_or_else(|panic| resume_unwind(panic)),
                    // There was no thread to be had, so this one does it.
                    Err(_) => pack_some(part),
                };
                all.extend(packed?);
            }
            Ok(all)
        })
    }

    fn pack(&self, page: &Page, older: Option<PageId>) -> Result<Packed> {
        if let Some(known) = older.and_then(|id| self.bases.get(&id)) {
            let older = known.page()?;
            let packed = pack(page, Some(&older));
            if let Some(packed) = packed.filter(|packed| packed.len() <= MOST_CHANGED) {
                return Ok(Packed::Changed(known.clone(), packed));
            }
        }
        Ok(match pack(page, None).filter(|packed| packed.len() < PAGE_SIZE) {
            Some(packed) => Packed::Compressed(packed),
            None => Packed::Whole,
        })
    }

    /// Writes a page as [`pack_all`](Self::pack_all) packed it. The file has what the writer
    /// has from `start` on.
    pub fn write(
        &mut self,
        writer: &mut Writer,
        start: u64,
        id: PageId,
        page: &Page,
        packed: Packed,
    ) -> LogPage {
        // Without the kind before it.
        let place = |writer: &Writer, length| Place {
            offset: start + (writer.0.len() - length) as u64,
            length,
        };
        let length = match packed {
            Packed::Changed(known, packed) => {
                writer.u8(CHANGED);
                writer.u32(known.base.number);
                writer.bytes(&packed);
                let changed = Some(place(writer, packed.len()));
                let base = known.base.clone();
                self.new.push((id, known));
                return LogPage { base, changed };
            }
            Packed::Compressed(packed) => {
                writer.u8(COMPRESSED);
                writer.bytes(&packed);
                packed.len()
            }
            Packed::Whole => {
                writer.u8(WHOLE);
                writer.bytes(page.bytes());
                PAGE_SIZE
            }
        };
        let place = place(writer, length);
        let known = self.add_base(page, place);
        let base = known.base.clone();
        self.new.push((id, known));
        LogPage {
            base,
            changed: None,
        }
    }

    /// Reads what [`write`](Self::write) wrote, and checks it. `end` is where the file has the
    /// end of what the reader has.
    pub fn read(&mut self, reader: &mut Reader, end: u64) -> Result<LogPage> {
        let kind = reader.u8()?;
        let base = match kind {
            WHOLE | COMPRESSED => None,
            CHANGED => {
                let missing = "the local log lacks a page that another one is the difference to";
                let base = self.read.get(reader.u32()? as usize);
                Some(base.ok_or(Error::CorruptObject(missing))?.clone())
            }
            _ => return Err(Error::CorruptObject("a page of the local log is malformed")),
        };
        let offset = end - reader.0.len() as u64;
        let length = match (kind, reader.0.get(4..PACKED_HEAD)) {
            (WHOLE, _) => PAGE_SIZE,
            (_, Some(length)) => {
                PACKED_HEAD + usize::from(length[0]) + usize::from(length[1]) * 256
            }
            _ => return Err(DAMAGED),
        };
        let bytes = reader.bytes(length)?;
        let place = Place { offset, length };
        if let Some(known) = base {
            unpack(bytes, Some(&known.page()?))?;
            return Ok(LogPage {
                base: known.base,
                changed: Some(place),
            });
        }
        let page = match kind {
            WHOLE => Page::new(bytes.try_into().expect("the size of a page")),
            _ => unpack(bytes, None)?,
        };
        let known = self.add_base(&page, place);
        let base = known.base.clone();
        self.read.push(known);
        Ok(LogPage {
            base,
            changed: None,
        })
    }
}

/// The checksum of the page, the length of what follows, and the page as an LZ4 block. None if
/// that does not give the same page again. This tries it now, while the page is there, and not
/// only after a crash.
fn pack(page: &Page, base: Option<&Page>) -> Option<Vec<u8>> {
    let packed = match base {
        Some(base) => compress_with_dict(page.bytes(), base.bytes()),
        None => compress(page.bytes()),
    };
    let mut writer = Writer::default();
    writer.u32(crc32fast::hash(page.bytes()));
    writer.u16(packed.len() as u16);
    writer.bytes(&packed);
    let same = unpack(&writer.0, base).is_ok_and(|unpacked| unpacked == *page);
    same.then_some(writer.0)
}

fn unpack(bytes: &[u8], base: Option<&Page>) -> Result<Page> {
    let mut reader = Reader(bytes);
    let checksum = reader.u32()?;
    let length = reader.u16()?.into();
    let packed = reader.bytes(length)?;
    let mut page = [0; PAGE_SIZE];
    let length = match base {
        Some(base) => decompress_into_with_dict(packed, &mut page, base.bytes()),
        None => decompress_into(packed, &mut page),
    };
    if length.ok() != Some(PAGE_SIZE) || crc32fast::hash(&page) != checksum {
        return Err(DAMAGED);
    }
    Ok(Page::new(&page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{Random, TemporaryDirectory};

    type Bytes = [u8; PAGE_SIZE];

    const OLD: PageId = PageId(7);
    const NEW: PageId = PageId(8);

    fn write(
        pages: &mut LogPages,
        writer: &mut Writer,
        id: PageId,
        page: &Page,
        older: Option<PageId>,
    ) -> LogPage {
        let packed = pages.pack(page, older).unwrap();
        pages.write(writer, 0, id, page, packed)
    }

    /// Bytes that cannot be compressed.
    fn noise(random: &mut Random) -> Bytes {
        std::array::from_fn(|_| random.below(256) as u8)
    }

    fn file_with(directory: &TemporaryDirectory, bytes: &[u8]) -> Arc<DiskFile> {
        std::fs::create_dir_all(directory.path()).unwrap();
        let path = directory.path().join("file");
        std::fs::write(&path, bytes).unwrap();
        let file = std::fs::File::options().read(true).write(true).open(path);
        Arc::new(file.unwrap().into())
    }

    /// Writes `old` and then `new`, without records. Returns the bytes of each.
    fn written(old: &Bytes, new: &Page, older: Option<PageId>, memory: usize) -> [Vec<u8>; 2] {
        let directory = TemporaryDirectory::new("log-pages");
        let file = file_with(&directory, &[]);
        let mut pages = LogPages::new(Source::File(file.clone()), memory);
        let mut writer = Writer::default();
        let old = Page::new(old);
        write(&mut pages, &mut writer, OLD, &old, None);
        pages.saved();
        file.write_all_at(&writer.0, 0).unwrap();
        let start = writer.0.len();
        let page = write(&mut pages, &mut writer, NEW, new, older);
        file.write_all_at(&writer.0, 0).unwrap();
        assert!(page.read().unwrap() == *new);
        let new = writer.0.split_off(start);
        [writer.0, new]
    }

    /// Reads all pages, and returns the last one.
    fn read(bytes: &[u8]) -> Result<Page> {
        let directory = TemporaryDirectory::new("log-pages-read");
        let mut pages = LogPages::new(Source::File(file_with(&directory, bytes)), 0);
        let mut reader = Reader(bytes);
        loop {
            let page = pages.read(&mut reader, bytes.len() as u64)?;
            if reader.0.is_empty() {
                return page.read();
            }
        }
    }

    /// With enough pages, several threads pack them. Some are a difference, some new, and
    /// some cannot be compressed.
    #[test]
    fn many_pages_are_packed_as_one_at_a_time() {
        let mut random = Random::from_seed(3);
        for count in [1, PAGES_FOR_A_THREAD * 2 - 1, PAGES_FOR_A_THREAD * 2, 151] {
            let directory = TemporaryDirectory::new("log-pages-many");
            let file = file_with(&directory, &[]);
            // Memory for half of the bases, so the others are read from the file.
            let memory = count / 2 * PAGE_SIZE;
            let mut pages = LogPages::new(Source::File(file.clone()), memory);
            let mut writer = Writer::default();
            let mut old = Vec::new();
            for id in 0..count as u64 {
                let mut bytes = [id as u8; PAGE_SIZE];
                if id % 5 == 0 {
                    bytes = noise(&mut random);
                }
                old.push((PageId(id), Page::new(&bytes)));
                write(&mut pages, &mut writer, PageId(id), &old[id as usize].1, None);
            }
            pages.saved();
            file.write_all_at(&writer.0, 0).unwrap();

            let new: Vec<_> = (old.iter().enumerate())
                .map(|(number, (id, page))| {
                    let mut bytes: Bytes = *page.bytes();
                    match number % 3 {
                        0 => bytes[random.below(PAGE_SIZE)] ^= 1,
                        1 => bytes = noise(&mut random),
                        _ => {}
                    }
                    (PageId(id.0 + count as u64), Page::new(&bytes))
                })
                .collect();
            // Every fourth one has no page that it was made from.
            let ids = new.iter().zip(&old).enumerate();
            let ids = ids.filter(|(number, _)| number % 4 != 0);
            let older: HashMap<_, _> = ids.map(|(_, (new, old))| (new.0, old.0)).collect();

            let bytes = |packed: Vec<Packed>, pages: &mut LogPages| {
                let mut writer = Writer::default();
                pages.begin_record();
                for ((id, page), packed) in new.iter().zip(packed) {
                    pages.write(&mut writer, 0, *id, page, packed);
                }
                writer.0
            };
            let one_by_one = new.iter().map(|(id, page)| pages.pack(page, older.get(id).copied()));
            let one_by_one = one_by_one.collect::<Result<Vec<_>>>().unwrap();
            let expected = bytes(one_by_one, &mut pages);
            let together = pages.pack_all(&new, &older).unwrap();
            assert_eq!(together.len(), count);
            let is_changed = |packed: &Packed| matches!(packed, Packed::Changed(..));
            assert_eq!(together.iter().any(is_changed), count > 1);
            assert!(bytes(together, &mut pages) == expected);
        }
    }

    #[test]
    fn a_page_is_the_same_after_any_change() {
        let mut random = Random::from_seed(1);
        for round in 0..1_000 {
            let mut old = [0; PAGE_SIZE];
            let filled = random.below(PAGE_SIZE + 1);
            old[..filled].copy_from_slice(&noise(&mut random)[..filled]);
            let mut new = old;
            for _ in 0..random.below(6) {
                // Like a node: bytes move to make space, and others are overwritten.
                let at = random.below(PAGE_SIZE);
                let length = random.below(PAGE_SIZE - at + 1);
                let from = random.below(PAGE_SIZE - length + 1);
                match random.below(2) {
                    0 => new.copy_within(from..from + length, at),
                    _ => new[at..at + length.min(50)].fill(random.below(256) as u8),
                }
            }
            let new = Page::new(&new);
            // With and without the base in memory.
            let memory = random.below(2) * PAGE_SIZE;
            for older in [Some(OLD), None, Some(PageId(9))] {
                let bytes = written(&old, &new, older, memory);
                assert!(bytes[1].len() <= PAGE_SIZE + 1);
                assert!(read(&bytes.concat()).unwrap() == new, "round {round}");
            }
        }
    }

    #[test]
    fn a_small_change_takes_little_space() {
        let old = noise(&mut Random::from_seed(2));
        let mut new = old;
        new[1000..1010].fill(0);
        let new = Page::new(&new);
        assert!(written(&old, &new, Some(OLD), 0)[1].len() < 100);
        // Without the older page, noise only fits whole.
        assert_eq!(written(&old, &new, None, 0)[1].len(), PAGE_SIZE + 1);
    }

    /// The checksum of the record would not find these: it is right for what was written.
    #[test]
    fn a_page_with_the_wrong_base_is_an_error() {
        let mut random = Random::from_seed(3);
        let old = noise(&mut random);
        let mut new = old;
        new[0] ^= 1;
        let new = Page::new(&new);
        let [_, bytes] = written(&old, &new, Some(OLD), 0);
        assert!(read(&bytes).is_err());
        let [wrong, _] = written(&noise(&mut random), &new, None, 0);
        assert!(read(&[wrong, bytes].concat()).is_err());
    }

    /// A record can fail before it is in the file. Then the numbers must not go on.
    #[test]
    fn a_record_that_was_not_written_leaves_nothing() {
        let directory = TemporaryDirectory::new("log-pages-failed");
        let file = file_with(&directory, &[]);
        let mut pages = LogPages::new(Source::File(file.clone()), 2 * PAGE_SIZE);
        let mut random = Random::from_seed(5);
        let [failed, old] = [(); 2].map(|_| Page::new(&noise(&mut random)));
        let mut unused = Writer::default();
        pages.begin_record();
        write(&mut pages, &mut unused, OLD, &failed, None);
        // Again, with other pages.
        let mut writer = Writer::default();
        pages.begin_record();
        write(&mut pages, &mut writer, OLD, &old, None);
        pages.saved();
        let mut new = *old.bytes();
        new[9] ^= 1;
        let new = Page::new(&new);
        pages.begin_record();
        write(&mut pages, &mut writer, NEW, &new, Some(OLD));
        assert!(writer.0.len() < PAGE_SIZE + 100);
        assert!(read(&writer.0).unwrap() == new);
    }

    #[test]
    fn damaged_bytes_are_an_error_and_never_a_wrong_page() {
        let old = noise(&mut Random::from_seed(4));
        let mut new = old;
        new[500..900].fill(3);
        let new = Page::new(&new);
        let [base, bytes] = written(&old, &new, Some(OLD), 0);
        for at in 0..bytes.len() {
            for bit in 0..8 {
                let mut damaged = bytes.clone();
                damaged[at] ^= 1 << bit;
                if let Ok(page) = read(&[&base[..], &damaged].concat()) {
                    assert!(page == new, "byte {at}, bit {bit}");
                }
            }
            if at > 0 {
                assert!(read(&[&base[..], &bytes[..at]].concat()).is_err());
            }
        }
    }
}
