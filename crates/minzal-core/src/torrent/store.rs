//! Where the files of a torrent live on disk.
//!
//! Like every other download, a file carries the part suffix until all of it
//! has arrived. Pieces do not end where files do, so a chosen file often brings
//! bits of its neighbours along. Those go to a folder of their own, and the
//! user never sees files that they did not choose.

use super::meta::Torrent;
use crate::files;
use librqbit::storage::filesystem::FilesystemStorageFactory;
use librqbit::storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage};
use librqbit::{ManagedTorrentShared, TorrentMetadata};
use parking_lot::Mutex;
use std::any::TypeId;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

/// Files kept open at the same time. Torrents can have many thousands.
const MAX_OPEN: usize = 200;

pub struct Files {
    entries: Vec<Option<Entry>>,
    /// The file or folder that the user sees.
    target: PathBuf,
    single: bool,
    edges: PathBuf,
    open: Mutex<Open>,
}

struct Entry {
    finished: PathBuf,
    part: PathBuf,
    size: u64,
    wanted: bool,
}

#[derive(Default)]
struct Open {
    closed: bool,
    files: HashMap<usize, Arc<File>>,
}

/// Length and time of change. Tells whether a file was touched in between.
pub type Stamp = (u64, u64);

impl Files {
    pub fn new(torrent: &Torrent, only: Option<&[usize]>, target: &Path, edges: PathBuf) -> Self {
        let entry = |(i, f): (usize, &super::meta::TorrentFile)| {
            if f.padding {
                return None;
            }
            let wanted = only.is_none_or(|o| o.contains(&i));
            let finished = match (wanted, torrent.single) {
                (false, _) => edges.join(i.to_string()),
                (true, true) => target.to_path_buf(),
                (true, false) => target.join(&f.path),
            };
            let part = if wanted { files::with_suffix(&finished) } else { finished.clone() };
            Some(Entry { finished, part, size: f.size, wanted })
        };
        Self {
            entries: torrent.files.iter().enumerate().map(entry).collect(),
            target: target.to_path_buf(),
            single: torrent.single,
            edges,
            open: Mutex::default(),
        }
    }

    fn get(&self, i: usize, create: bool) -> Result<Arc<File>> {
        let mut open = self.open.lock();
        if open.closed {
            return Err(Error::other("the torrent was stopped"));
        }
        if let Some(f) = open.files.get(&i) {
            return Ok(f.clone());
        }
        let e = self.entries.get(i).and_then(Option::as_ref).ok_or(ErrorKind::NotFound)?;
        let file = match e.present() {
            Some(path) => {
                let rw = File::options().read(true).write(true).open(path);
                // A finished file may be write-protected and can still be shared.
                rw.or_else(|e| if e.kind() == ErrorKind::PermissionDenied { File::open(path) } else { Err(e) })?
            }
            None if create => {
                std::fs::create_dir_all(e.part.parent().ok_or(ErrorKind::InvalidInput)?)?;
                let f = File::options().read(true).write(true).create(true).truncate(false).open(&e.part)?;
                minzal_engine::make_sparse(&f);
                f
            }
            None => return Err(ErrorKind::NotFound.into()),
        };
        if open.files.len() >= MAX_OPEN {
            open.files.clear();
        }
        let file = Arc::new(file);
        open.files.insert(i, file.clone());
        Ok(file)
    }

    /// Ends all access. Whatever still tries to read or write gets an error.
    pub fn close(&self) {
        let mut open = self.open.lock();
        open.closed = true;
        open.files.clear();
    }

    /// Makes sure that the data is on the disk itself.
    pub fn sync(&self) -> Result<()> {
        for path in self.entries.iter().flatten().filter_map(Entry::present) {
            match File::options().write(true).open(path) {
                Ok(f) => f.sync_data()?,
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn stamps(&self) -> Vec<Option<Stamp>> {
        let stamp = |e: &Entry| {
            let m = std::fs::metadata(e.present()?).ok()?;
            let changed = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
            Some((m.len(), changed.as_nanos() as u64))
        };
        self.entries.iter().map(|e| e.as_ref().and_then(stamp)).collect()
    }

    /// Gives all finished files their real names. Returns the name of the file
    /// or folder, which differs if somebody else took it in the meantime.
    pub fn finish(&self) -> Result<String> {
        let name = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut result = name(&self.target);
        for e in self.entries.iter().flatten().filter(|e| e.wanted) {
            let dir = e.finished.parent().ok_or(ErrorKind::InvalidInput)?;
            if e.part.exists() {
                let given = files::finish(&e.part, dir, &name(&e.finished))?;
                if self.single {
                    result = given;
                }
            } else if !e.finished.exists() {
                if e.size > 0 {
                    return Err(Error::new(ErrorKind::NotFound, format!("{} is gone", e.finished.display())));
                }
                std::fs::create_dir_all(dir)?;
                File::create_new(&e.finished)?;
            }
        }
        Ok(result)
    }

    pub fn finished(&self) -> Vec<PathBuf> {
        self.entries.iter().flatten().filter(|e| e.wanted).map(|e| e.finished.clone()).collect()
    }

    /// Deletes the torrent's own files, and folders that are empty then.
    pub fn remove_all(&self) {
        let _ = std::fs::remove_dir_all(&self.edges);
        for e in self.entries.iter().flatten().filter(|e| e.wanted) {
            for path in [&e.part, &e.finished] {
                let _ = std::fs::remove_file(path);
            }
            if self.single {
                continue;
            }
            let mut dir = e.finished.parent();
            while let Some(d) = dir.filter(|d| d.starts_with(&self.target)) {
                // Fails if something else is inside, and that is the point.
                if std::fs::remove_dir(d).is_err() {
                    break;
                }
                dir = d.parent();
            }
        }
    }
}

impl Entry {
    /// The file as it is now. The part goes first, because a foreign file may
    /// have appeared under the final name.
    fn present(&self) -> Option<&Path> {
        if self.part.exists() {
            return Some(&self.part);
        }
        let same = std::fs::metadata(&self.finished).is_ok_and(|m| m.is_file() && m.len() == self.size);
        same.then_some(&self.finished)
    }
}

pub struct Factory(pub Arc<Files>);

impl Factory {
    pub fn boxed_storage(files: &Arc<Files>) -> BoxStorageFactory {
        Factory(files.clone()).boxed()
    }
}

impl StorageFactory for Factory {
    type Storage = Storage;

    fn create(&self, _: &ManagedTorrentShared, _: &TorrentMetadata) -> anyhow::Result<Storage> {
        Ok(Storage(self.0.clone()))
    }

    /// librqbit only remembers finished pieces for storage of this type. All it
    /// needs from it is plain files, and that is what this is.
    fn is_type_id(&self, id: TypeId) -> bool {
        id == TypeId::of::<FilesystemStorageFactory>()
    }

    fn clone_box(&self) -> BoxStorageFactory {
        Self::boxed_storage(&self.0)
    }
}

pub struct Storage(Arc<Files>);

impl TorrentStorage for Storage {
    fn init(&mut self, _: &ManagedTorrentShared, _: &TorrentMetadata) -> anyhow::Result<()> {
        Ok(())
    }

    fn pread_exact(&self, file: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        Ok(read_at(&*self.0.get(file, false)?, buf, offset)?)
    }

    fn pwrite_all(&self, file: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        Ok(write_at(&*self.0.get(file, true)?, buf, offset)?)
    }

    fn remove_file(&self, _: usize, _: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn remove_directory_if_empty(&self, _: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn ensure_file_length(&self, file: usize, length: u64) -> anyhow::Result<()> {
        let f = self.0.get(file, true)?;
        if f.metadata()?.len() != length {
            f.set_len(length)?;
        }
        Ok(())
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(Storage(self.0.clone())))
    }
}

#[cfg(unix)]
fn read_at(f: &File, buf: &mut [u8], offset: u64) -> Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, offset)
}

#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], offset: u64) -> Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, offset)
}

#[cfg(windows)]
fn read_at(f: &File, mut buf: &mut [u8], mut offset: u64) -> Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_read(buf, offset)? {
            0 => return Err(ErrorKind::UnexpectedEof.into()),
            n => (buf, offset) = (&mut buf[n..], offset + n as u64),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn write_at(f: &File, mut buf: &[u8], mut offset: u64) -> Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_write(buf, offset)? {
            0 => return Err(ErrorKind::WriteZero.into()),
            n => (buf, offset) = (&buf[n..], offset + n as u64),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::meta::tests::sample;
    use super::*;

    #[test]
    fn only_chosen_files_appear_and_others_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let t = Torrent::parse(sample(&[("sub|a.txt", 5), ("b.txt", 5), ("empty", 0)])).unwrap();
        let target = dir.path().join("T");
        let make = || Arc::new(Files::new(&t, Some(&[0, 2]), &target, dir.path().join("edges")));
        let s = Storage(make());
        s.pwrite_all(0, 0, b"hello").unwrap();
        s.pwrite_all(1, 3, b"xy").unwrap();
        assert!(target.join("sub/a.txt.minzal-part").exists());
        assert!(!target.join("b.txt").exists() && !target.join("b.txt.minzal-part").exists());
        s.0.close();
        assert!(s.pwrite_all(0, 0, b"late").is_err());

        assert_eq!(make().finish().unwrap(), "T");
        assert_eq!(std::fs::read(target.join("sub/a.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(target.join("empty")).unwrap(), b"");
        // The finished file is found again for sharing.
        let mut buf = [0; 5];
        Storage(make()).pread_exact(0, 0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello");

        std::fs::write(target.join("mine.srt"), "mine").unwrap();
        make().remove_all();
        assert!(!target.join("sub").exists() && target.join("mine.srt").exists());
    }
}
