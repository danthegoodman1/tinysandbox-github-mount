//! tinysandbox [`Vfs`] adapter.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tinysandbox::vfs::{
    DirEntry, Errno, FileHandle, FileType, Metadata, OpenMode, Vfs, VfsError, VfsResult, VfsSnapshot,
};

use crate::client::Range;
use crate::config::Builder;
use crate::error::ErrorKind;
use crate::repo::{EntryKind, GithubRepo, Mounted};
use crate::runtime;
use crate::tree::Found;

/// Read-only tinysandbox mount of a GitHub repository at one commit.
///
/// `stat`, `readdir`, and `open` answer from memory once the tree is listed,
/// and report themselves fast so the sandbox runs them inline. Reads load
/// blobs on first use and serve repeats from the blob cache.
pub struct GithubVfs {
    repo: GithubRepo,
    handles: Mutex<HashMap<u64, Handle>>,
    next_handle: AtomicU64,
}

struct Handle {
    mounted: Arc<Mounted>,
    index: usize,
    /// Whole body of a small file once loaded.
    data: Option<Arc<[u8]>>,
    /// Range window of a large file.
    window: Option<Window>,
}

struct Window {
    start: u64,
    /// Requested size, which the next sequential window doubles.
    size: u64,
    data: Arc<[u8]>,
}

impl Window {
    fn end(&self) -> u64 {
        self.start + self.data.len() as u64
    }
}

impl GithubVfs {
    /// Starts configuring a mount of `owner/repo`.
    pub fn builder(owner: impl Into<String>, repo: impl Into<String>) -> Builder {
        Builder::new(owner, repo)
    }

    /// Wraps a configured repository.
    pub fn new(repo: GithubRepo) -> Self {
        Self {
            repo,
            handles: Mutex::new(HashMap::new()),
            next_handle: AtomicU64::new(1),
        }
    }

    /// The repository behind this mount, for prefetch and async reads.
    pub fn repo(&self) -> &GithubRepo {
        &self.repo
    }

    fn mounted(&self) -> VfsResult<Arc<Mounted>> {
        if let Some(mounted) = self.repo.mounted_now() {
            return Ok(mounted);
        }
        let repo = self.repo.clone();
        Ok(runtime::block_on(async move { repo.mounted().await })?)
    }

    fn handles(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Handle>> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read_small(&self, handle: FileHandle, mounted: Arc<Mounted>, index: usize, data: Option<Arc<[u8]>>) -> VfsResult<Arc<[u8]>> {
        if let Some(data) = data {
            return Ok(data);
        }
        let oid = mounted.tree.files()[index].oid;
        let data = match self.repo.cache().get(&oid) {
            Some(data) => data,
            None => {
                let repo = self.repo.clone();
                let mounted = Arc::clone(&mounted);
                runtime::block_on(async move { repo.load(&mounted, index).await })?
            }
        };
        if let Some(entry) = self.handles().get_mut(&handle.raw()) {
            entry.data = Some(Arc::clone(&data));
        }
        Ok(data)
    }

    fn read_large(&self, handle: FileHandle, mounted: Arc<Mounted>, index: usize, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        let len = mounted.tree.files()[index].len;
        let chunk = self.repo.config().range_chunk_bytes;
        let previous = {
            let handles = self.handles();
            let entry = handles.get(&handle.raw()).ok_or(VfsError::new(Errno::EBADF))?;
            if let Some(window) = &entry.window
                && offset >= window.start && offset < window.end() {
                    return Ok(copy_from(&window.data, offset - window.start, buf));
                }
            entry.window.as_ref().map(|window| (window.end(), window.size))
        };
        let size = match previous {
            Some((end, size)) if end == offset => size.saturating_mul(2).min(chunk.saturating_mul(8)),
            _ => chunk,
        };
        let range = Range {
            start: offset,
            end: offset.saturating_add(size).min(len),
        };
        let repo = self.repo.clone();
        let fetched = Arc::clone(&mounted);
        let data: Arc<[u8]> =
            runtime::block_on(async move { repo.fetch_range(&fetched, index, range).await })?.into();
        let read = copy_from(&data, 0, buf);
        if let Some(entry) = self.handles().get_mut(&handle.raw()) {
            entry.window = Some(Window {
                start: offset,
                size,
                data,
            });
        }
        Ok(read)
    }
}

fn copy_from(data: &[u8], offset: u64, buf: &mut [u8]) -> usize {
    let Ok(offset) = usize::try_from(offset) else {
        return 0;
    };
    if offset >= data.len() {
        return 0;
    }
    let count = buf.len().min(data.len() - offset);
    buf[..count].copy_from_slice(&data[offset..offset + count]);
    count
}

fn read_only() -> VfsError {
    VfsError::new(Errno::EACCES)
}

fn metadata(kind: EntryKind, len: u64) -> Metadata {
    Metadata {
        file_type: match kind {
            EntryKind::File => FileType::File,
            EntryKind::Directory => FileType::Directory,
        },
        len,
    }
}

impl Vfs for GithubVfs {
    fn stat(&self, path: &str) -> VfsResult<Metadata> {
        let mounted = self.mounted()?;
        let found = mounted.metadata(mounted.lookup(path)?);
        Ok(metadata(found.kind, found.len))
    }

    fn readdir(&self, path: &str) -> VfsResult<Vec<DirEntry>> {
        let mounted = self.mounted()?;
        Ok(mounted
            .readdir(path)?
            .into_iter()
            .map(|entry| DirEntry {
                name: entry.name,
                metadata: metadata(entry.metadata.kind, entry.metadata.len),
            })
            .collect())
    }

    fn mkdir(&self, _path: &str) -> VfsResult<()> {
        Err(read_only())
    }

    fn rename(&self, _from: &str, _to: &str) -> VfsResult<()> {
        Err(read_only())
    }

    fn unlink(&self, _path: &str) -> VfsResult<()> {
        Err(read_only())
    }

    fn rmdir(&self, _path: &str) -> VfsResult<()> {
        Err(read_only())
    }

    fn open(&self, path: &str, mode: OpenMode) -> VfsResult<FileHandle> {
        if (!mode.read && !mode.write) || ((mode.truncate || mode.append) && !mode.write) {
            return Err(VfsError::new(Errno::EINVAL));
        }
        let mounted = self.mounted()?;
        let found = match mounted.lookup(path) {
            Ok(found) => found,
            Err(error) if error.kind() == ErrorKind::NotFound && mode.create => {
                return Err(read_only());
            }
            Err(error) => return Err(error.into()),
        };
        if mode.create_new {
            return Err(VfsError::new(Errno::EEXIST));
        }
        let index = match found {
            Found::Dir(_) => return Err(VfsError::new(Errno::EISDIR)),
            Found::File(index) => index,
        };
        if mode.write || mode.truncate || mode.append {
            return Err(read_only());
        }
        let raw = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.handles().insert(
            raw,
            Handle {
                mounted,
                index,
                data: None,
                window: None,
            },
        );
        Ok(FileHandle::new(raw))
    }

    fn read_at(&self, handle: FileHandle, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        let (mounted, index, data) = {
            let handles = self.handles();
            let entry = handles.get(&handle.raw()).ok_or(VfsError::new(Errno::EBADF))?;
            (Arc::clone(&entry.mounted), entry.index, entry.data.clone())
        };
        let len = mounted.tree.files()[index].len;
        if offset >= len || buf.is_empty() {
            return Ok(0);
        }
        if len <= self.repo.config().large_file_bytes {
            let data = self.read_small(handle, mounted, index, data)?;
            Ok(copy_from(&data, offset, buf))
        } else {
            self.read_large(handle, mounted, index, offset, buf)
        }
    }

    fn write_at(&self, _handle: FileHandle, _offset: u64, _data: &[u8]) -> VfsResult<usize> {
        Err(VfsError::new(Errno::EBADF))
    }

    fn truncate(&self, _handle: FileHandle, _len: u64) -> VfsResult<()> {
        Err(VfsError::new(Errno::EBADF))
    }

    fn close(&self, handle: FileHandle) -> VfsResult<()> {
        self.handles()
            .remove(&handle.raw())
            .map(drop)
            .ok_or(VfsError::new(Errno::EBADF))
    }

    fn is_fast_path(&self, _path: &str) -> bool {
        self.repo.mounted_now().is_some()
    }

    fn is_fast_handle(&self, handle: FileHandle) -> bool {
        let mut handles = self.handles();
        let Some(entry) = handles.get_mut(&handle.raw()) else {
            return true;
        };
        if entry.data.is_some() {
            return true;
        }
        let file = &entry.mounted.tree.files()[entry.index];
        if file.len == 0 {
            return true;
        }
        if file.len > self.repo.config().large_file_bytes {
            return false;
        }
        // Pin a cached body now so eviction cannot turn an inline read into
        // a network wait.
        match self.repo.cache().get(&file.oid) {
            Some(data) => {
                entry.data = Some(data);
                true
            }
            None => false,
        }
    }
}

/// Snapshots of an immutable mount are trivial: the pinned commit is the
/// state. Restoring closes every open handle; a branch shares the mount and
/// its caches.
impl VfsSnapshot for GithubVfs {
    type Snapshot = ();

    fn snapshot(&self) -> VfsResult<()> {
        Ok(())
    }

    fn restore(&self, _snapshot: &()) -> VfsResult<()> {
        self.handles().clear();
        Ok(())
    }

    fn branch(&self, _snapshot: &()) -> VfsResult<Self> {
        Ok(Self::new(self.repo.clone()))
    }
}
