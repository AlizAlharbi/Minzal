//! Puts bytes on disk at their final position, on a dedicated thread.
//!
//! Connections hand over blocks and go straight back to the network. Memory is
//! bounded by a semaphore: when the disk falls behind, connections wait.
//!
//! `written` is the only source of truth for progress.

use crate::error::{Error, Result};
use crate::ranges::RangeSet;
use bytes::Bytes;
use parking_lot::Mutex;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::{Arc, mpsc};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// Most memory one transfer may hold in blocks that wait for the disk.
const MAX_BUFFERED: usize = 8 * 1024 * 1024;

struct Block {
    offset: u64,
    parts: Vec<Bytes>,
    len: usize,
    _permit: OwnedSemaphorePermit,
}

struct Shared {
    file: File,
    written: Mutex<RangeSet>,
    error: Mutex<Option<Error>>,
    failed: CancellationToken,
}

pub struct Writer {
    shared: Arc<Shared>,
    queue: Option<mpsc::Sender<Block>>,
    memory: Arc<Semaphore>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Writer {
    /// Opens or creates the file. With a known size the space is reserved
    /// first, so a full disk is reported before downloading, not after.
    pub fn open(path: &Path, size: Option<u64>, written: RangeSet) -> Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(path)
            .map_err(Error::disk)?;
        if let Some(size) = size {
            let missing = size.saturating_sub(written.len());
            if let Some(free) = free_space(path)
                && free < missing
            {
                return Err(Error::DiskFull { needed: missing, free });
            }
            make_sparse(&file);
        }
        file.set_len(size.unwrap_or(0)).map_err(Error::disk)?;

        let shared = Arc::new(Shared {
            file,
            written: Mutex::new(written),
            error: Mutex::new(None),
            failed: CancellationToken::new(),
        });
        let (tx, rx) = mpsc::channel();
        let worker = shared.clone();
        let thread = std::thread::Builder::new()
            .name("minzal-writer".into())
            .spawn(move || run(&worker, rx))
            .map_err(Error::disk)?;
        Ok(Self {
            shared,
            queue: Some(tx),
            memory: Arc::new(Semaphore::new(MAX_BUFFERED)),
            thread: Some(thread),
        })
    }

    /// Queues a block. Waits only if too much is already queued.
    pub async fn write(&self, offset: u64, parts: Vec<Bytes>) -> Result<()> {
        let len: usize = parts.iter().map(Bytes::len).sum();
        if len == 0 {
            return Ok(());
        }
        let want = len.min(MAX_BUFFERED) as u32;
        let permit = tokio::select! {
            p = self.memory.clone().acquire_many_owned(want) => p.expect("never closed"),
            _ = self.shared.failed.cancelled() => return Err(self.error()),
        };
        let block = Block { offset, parts, len, _permit: permit };
        let queue = self.queue.as_ref().expect("open until dropped");
        queue.send(block).map_err(|_| self.error())
    }

    /// True if the next write would have to wait for the disk.
    pub fn is_behind(&self) -> bool {
        self.memory.available_permits() < MAX_BUFFERED / 4
    }

    /// Fires when the disk reports an error.
    pub fn failed(&self) -> &CancellationToken {
        &self.shared.failed
    }

    pub fn error(&self) -> Error {
        self.shared.error.lock().clone().unwrap_or(Error::Disk("the writer stopped".into()))
    }

    pub fn written_len(&self) -> u64 {
        self.shared.written.lock().len()
    }

    /// Waits until every queued block is written.
    pub async fn drain(&self) -> Result<()> {
        tokio::select! {
            p = self.memory.acquire_many(MAX_BUFFERED as u32) => drop(p.expect("never closed")),
            _ = self.shared.failed.cancelled() => {}
        }
        if self.shared.failed.is_cancelled() { Err(self.error()) } else { Ok(()) }
    }

    /// Returns ranges that are guaranteed to survive a power cut.
    pub async fn sync(&self) -> Result<RangeSet> {
        let shared = self.shared.clone();
        tokio::task::spawn_blocking(move || {
            // The order matters: first note what is written, then flush.
            let ranges = shared.written.lock().clone();
            shared.file.sync_data().map_err(Error::disk)?;
            Ok(ranges)
        })
        .await
        .map_err(|e| Error::Disk(e.to_string()))?
    }

    /// Cuts the file to its true length, once an unknown size becomes known.
    pub fn truncate(&self, len: u64) -> Result<()> {
        self.shared.file.set_len(len).map_err(Error::disk)
    }

    /// Forgets everything written, to start again from zero.
    pub fn reset(&self, size: Option<u64>) -> Result<()> {
        *self.shared.written.lock() = RangeSet::new();
        self.shared.file.set_len(size.unwrap_or(0)).map_err(Error::disk)
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        // Closing the queue ends the thread. Joining makes sure the file handle
        // is closed, because Windows cannot rename an open file.
        self.queue = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(shared: &Shared, queue: mpsc::Receiver<Block>) {
    let mut buf = Vec::with_capacity(1 << 20);
    for block in queue {
        if shared.failed.is_cancelled() {
            continue;
        }
        let data: &[u8] = if let [single] = &block.parts[..] {
            single
        } else {
            buf.clear();
            block.parts.iter().for_each(|p| buf.extend_from_slice(p));
            &buf
        };
        match write_all_at(&shared.file, data, block.offset) {
            Ok(()) => {
                let end = block.offset + block.len as u64;
                shared.written.lock().insert(block.offset..end);
            }
            Err(e) => {
                *shared.error.lock() = Some(Error::disk(e));
                shared.failed.cancel();
            }
        }
    }
}

#[cfg(unix)]
fn write_all_at(file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, offset)
}

#[cfg(windows)]
fn write_all_at(file: &File, mut data: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        match file.seek_write(data, offset)? {
            0 => return Err(std::io::ErrorKind::WriteZero.into()),
            n => {
                data = &data[n..];
                offset += n as u64;
            }
        }
    }
    Ok(())
}

/// On NTFS, writing near the end of a new large file makes Windows fill
/// everything before that point with zeros first. Sparse files skip this. Other
/// file systems either behave this way already or ignore the request.
#[cfg(windows)]
pub fn make_sparse(file: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_SPARSE};
    let mut returned = 0;
    // SAFETY: the handle is valid for the call and the control code takes no buffers.
    unsafe {
        DeviceIoControl(
            file.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        );
    }
}

#[cfg(not(windows))]
pub fn make_sparse(_: &File) {}

/// Free bytes for this user on the disk that holds `path`.
#[cfg(unix)]
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is a valid C string and `st` is a valid out pointer.
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(c.as_ptr(), &mut st) == 0).then(|| st.f_bavail as u64 * st.f_frsize as u64)
    }
}

#[cfg(windows)]
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.parent()?.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: `wide` ends in zero and `free` is a valid out pointer.
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(free)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn blocks_land_where_they_belong() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let w = Writer::open(&path, Some(10), RangeSet::new()).unwrap();
        w.write(5, vec![Bytes::from_static(b"wo"), Bytes::from_static(b"rld")]).await.unwrap();
        w.write(0, vec![Bytes::from_static(b"hello")]).await.unwrap();
        w.drain().await.unwrap();
        assert_eq!(w.sync().await.unwrap(), RangeSet::from_range(0..10));
        drop(w);
        assert_eq!(std::fs::read(&path).unwrap(), b"helloworld");
    }

    #[tokio::test]
    async fn an_impossible_size_is_refused_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let r = Writer::open(&dir.path().join("f"), Some(1 << 60), RangeSet::new());
        assert!(matches!(r, Err(Error::DiskFull { .. })));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_disk_error_reaches_the_caller() {
        let w = Writer::open(Path::new("/dev/full"), None, RangeSet::new());
        // Some systems refuse set_len on a device. Either way it is reported.
        if let Ok(w) = w {
            w.write(0, vec![Bytes::from_static(b"x")]).await.unwrap();
            assert!(matches!(w.drain().await, Err(Error::Disk(_))));
        }
    }
}
