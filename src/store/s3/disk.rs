//! What the local log and the objects in a directory need of a disk: files, names, and when they
//! are safe.
//!
//! These only call `std::fs`. In tests, a disk can also be a `fake` one, which knows what was not
//! synced yet, and can lose it.

use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::FileExt,
    path::Path,
};

#[cfg(test)]
pub mod fake;

#[derive(Clone, Debug, Default)]
pub struct Disk {
    #[cfg(test)]
    pub fake: Option<fake::FakeDisk>,
}

#[derive(Debug)]
pub struct DiskFile {
    file: File,
    #[cfg(test)]
    fake: Option<(fake::FakeDisk, u64)>,
}

impl From<File> for DiskFile {
    fn from(file: File) -> Self {
        Self {
            file,
            #[cfg(test)]
            fake: None,
        }
    }
}

impl Disk {
    /// Creates a directory, but not those above it. Does nothing if it exists.
    pub fn create_directory(&self, path: &Path) -> io::Result<()> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake.create_directory(path);
        }
        create_directory(path)
    }

    /// Saves which names are in a directory, but not what those files have.
    pub fn sync_directory(&self, path: &Path) -> io::Result<()> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake.sync_directory(path);
        }
        File::open(path)?.sync_all()
    }

    /// Creates an empty file, or empties the one that is there.
    pub fn create(&self, path: &Path) -> io::Result<DiskFile> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake.create(path);
        }
        create(path).map(DiskFile::from)
    }

    /// Creates an empty file. Fails if the name is taken.
    pub fn create_new(&self, path: &Path) -> io::Result<DiskFile> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake.create_new(path);
        }
        create_new(path).map(DiskFile::from)
    }

    pub fn open(&self, path: &Path) -> io::Result<DiskFile> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake.open(path);
        }
        open(path).map(DiskFile::from)
    }

    /// Gives a file a second name. Fails if that name is taken.
    pub fn link(&self, from: &Path, to: &Path) -> io::Result<()> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake.link(from, to);
        }
        fs::hard_link(from, to)
    }

    pub fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake.rename(from, to);
        }
        fs::rename(from, to)
    }

    pub fn remove(&self, path: &Path) -> io::Result<()> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake.remove(path);
        }
        fs::remove_file(path)
    }

    /// Fails if the directory is not empty.
    pub fn remove_directory(&self, path: &Path) -> io::Result<()> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake.remove_directory(path);
        }
        fs::remove_dir(path)
    }
}

fn create_directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        result => result,
    }
}

fn create(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

fn create_new(path: &Path) -> io::Result<File> {
    File::options().write(true).create_new(true).open(path)
}

fn open(path: &Path) -> io::Result<File> {
    File::options().read(true).write(true).open(path)
}

impl DiskFile {
    pub fn length(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    /// The whole file. Only once, as it goes on from where the last one ended.
    pub fn read_all(&self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        (&self.file).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    pub fn read_exact_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.read_exact_at(bytes, offset)
    }

    /// Cuts the end off, or adds zeros.
    pub fn set_length(&self, length: u64) -> io::Result<()> {
        #[cfg(test)]
        if let Some((fake, id)) = &self.fake {
            return fake.set_length(&self.file, *id, length);
        }
        self.file.set_len(length)
    }

    pub fn write_all_at(&self, bytes: &[u8], offset: u64) -> io::Result<()> {
        #[cfg(test)]
        if let Some((fake, id)) = &self.fake {
            return fake.write(&self.file, *id, bytes, offset);
        }
        self.file.write_all_at(bytes, offset)
    }

    /// Saves the content, and the length if it is needed to read the content.
    pub fn sync_data(&self) -> io::Result<()> {
        #[cfg(test)]
        if let Some((fake, id)) = &self.fake {
            return fake.sync(*id);
        }
        self.file.sync_data()
    }

    pub fn sync_all(&self) -> io::Result<()> {
        #[cfg(test)]
        if let Some((fake, id)) = &self.fake {
            return fake.sync(*id);
        }
        self.file.sync_all()
    }
}
