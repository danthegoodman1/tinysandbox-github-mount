//! Synchronous and asynchronous tinysandbox filesystem adapters.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tinysandbox::vfs::{
    DirEntry, Errno, FileHandle, FileType, Metadata, OpenMode, Vfs, VfsContext, VfsError, VfsFuture,
    VfsResult, VfsSnapshot,
};

use crate::client::Range;
use crate::config::Builder;
use crate::error::{ErrorKind, GithubResult};
use crate::repo::{EntryKind, GithubRepo, Mounted};
use crate::runtime;
use crate::tree::Found;

/// Read-only tinysandbox mount of a GitHub repository at one commit.
///
/// Use `Sandbox::builder().mount_async(...)` for cancellable network reads.
/// The synchronous [`Vfs`] adapter also supports snapshots and fast inline
/// reads of pinned blobs. Both adapters share the same handles and cache.
pub struct GithubVfs {
    repo: GithubRepo,
    handles: Mutex<HashMap<u64, Handle>>,
    next_handle: AtomicU64,
}

struct Handle {
    mounted: Arc<Mounted>,
    index: usize,
    /// The whole body for a small file, or the last range of a large one.
    window: Option<Window>,
}

#[derive(Clone)]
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

impl Handle {
    /// Pin a verified small blob so eviction cannot turn an inline read into
    /// a network wait between classification and dispatch.
    fn pin(&mut self, repo: &GithubRepo) -> bool {
        let file = &self.mounted.tree.files()[self.index];
        if file.len > repo.config().large_file_bytes {
            return false;
        }
        if self.window.is_none() && file.len > 0 {
            let Some(data) = repo
                .cache()
                .get(&file.oid)
                .filter(|data| data.len() as u64 == file.len)
            else {
                return false;
            };
            self.window = Some(Window {
                start: 0,
                size: file.len,
                data,
            });
        }
        true
    }
}

enum Read {
    Eof,
    Hit(Window),
    Miss(Load),
}

struct Load {
    repo: GithubRepo,
    mounted: Arc<Mounted>,
    index: usize,
    range: Option<(Range, u64)>,
}

impl Load {
    async fn fetch(self) -> GithubResult<Window> {
        let Self {
            repo,
            mounted,
            index,
            range,
        } = self;
        if let Some((range, size)) = range {
            let start = range.start;
            let data = runtime::spawn(async move { repo.fetch_range(&mounted, index, range).await }).await?;
            Ok(Window {
                start,
                size,
                data: data.into(),
            })
        } else {
            let data = repo.load(&mounted, index).await?;
            Ok(Window {
                start: 0,
                size: data.len() as u64,
                data,
            })
        }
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

    /// Compute a miss under the handle lock. Neither adapter holds the lock
    /// across a network wait or while copying bytes to the caller.
    fn prepare(&self, handle: FileHandle, offset: u64, empty: bool) -> VfsResult<Read> {
        let mut handles = self.handles();
        let entry = handles
            .get_mut(&handle.raw())
            .ok_or(VfsError::new(Errno::EBADF))?;
        let len = entry.mounted.tree.files()[entry.index].len;
        if offset >= len || empty {
            return Ok(Read::Eof);
        }
        entry.pin(&self.repo);
        if let Some(window) = &entry.window
            && offset >= window.start
            && offset < window.end()
        {
            return Ok(Read::Hit(window.clone()));
        }
        let range = (len > self.repo.config().large_file_bytes).then(|| {
            let chunk = self.repo.config().range_chunk_bytes;
            let size = match &entry.window {
                Some(w) if w.end() == offset => w.size.saturating_mul(2).min(chunk.saturating_mul(8)),
                _ => chunk,
            };
            (
                Range {
                    start: offset,
                    end: offset.saturating_add(size).min(len),
                },
                size,
            )
        });
        Ok(Read::Miss(Load {
            repo: self.repo.clone(),
            mounted: entry.mounted.clone(),
            index: entry.index,
            range,
        }))
    }

    fn remember(&self, handle: FileHandle, window: Window) -> Window {
        if let Some(entry) = self.handles().get_mut(&handle.raw()) {
            entry.window = Some(window.clone());
        }
        window
    }

    fn open_mounted(&self, mounted: Arc<Mounted>, path: &str, mode: OpenMode) -> VfsResult<FileHandle> {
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
                window: None,
            },
        );
        Ok(FileHandle::new(raw))
    }
}

fn check_mode(mode: &OpenMode) -> VfsResult<()> {
    if (!mode.read && !mode.write) || ((mode.truncate || mode.append) && !mode.write) {
        return Err(VfsError::new(Errno::EINVAL));
    }
    Ok(())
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

fn dir_entries(entries: Vec<crate::Entry>) -> Vec<DirEntry> {
    entries
        .into_iter()
        .map(|entry| DirEntry {
            name: entry.name,
            metadata: metadata(entry.metadata.kind, entry.metadata.len),
        })
        .collect()
}

impl Vfs for GithubVfs {
    fn stat(&self, path: &str) -> VfsResult<Metadata> {
        let mounted = self.mounted()?;
        let found = mounted.metadata(mounted.lookup(path)?);
        Ok(metadata(found.kind, found.len))
    }

    fn readdir(&self, path: &str) -> VfsResult<Vec<DirEntry>> {
        let mounted = self.mounted()?;
        Ok(dir_entries(mounted.readdir(path)?))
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
        check_mode(&mode)?;
        self.open_mounted(self.mounted()?, path, mode)
    }

    fn read_at(&self, handle: FileHandle, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        let window = match self.prepare(handle, offset, buf.is_empty())? {
            Read::Eof => return Ok(0),
            Read::Hit(window) => window,
            Read::Miss(load) => self.remember(handle, runtime::block_on(load.fetch())?),
        };
        Ok(copy_from(&window.data, offset - window.start, buf))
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
        self.handles()
            .get_mut(&handle.raw())
            .is_none_or(|entry| entry.pin(&self.repo))
    }
}

/// Avoid registering a timer or notification for operations that complete
/// on their first poll. Dropping pending work releases its load interests.
fn cancellable<'a, T>(
    ctx: &'a VfsContext,
    work: impl Future<Output = VfsResult<T>> + Send + 'a,
) -> VfsFuture<'a, T> {
    Box::pin(async move {
        if ctx.is_cancelled() {
            return Err(VfsError::new(Errno::EIO));
        }
        tokio::select! {
            biased;
            result = work => result,
            _ = ctx.cancelled() => Err(VfsError::new(Errno::EIO)),
        }
    })
}

impl tinysandbox::vfs::AsyncVfs for GithubVfs {
    fn stat<'a>(&'a self, path: &'a str, ctx: &'a VfsContext) -> VfsFuture<'a, Metadata> {
        cancellable(ctx, async move {
            let entry = self.repo.stat(path).await?;
            Ok(metadata(entry.kind, entry.len))
        })
    }

    fn readdir<'a>(&'a self, path: &'a str, ctx: &'a VfsContext) -> VfsFuture<'a, Vec<DirEntry>> {
        cancellable(
            ctx,
            async move { Ok(dir_entries(self.repo.readdir(path).await?)) },
        )
    }

    fn open<'a>(&'a self, path: &'a str, mode: OpenMode, ctx: &'a VfsContext) -> VfsFuture<'a, FileHandle> {
        cancellable(ctx, async move {
            check_mode(&mode)?;
            self.open_mounted(self.repo.ready().await?, path, mode)
        })
    }

    fn read_at<'a>(
        &'a self,
        handle: FileHandle,
        offset: u64,
        mut buf: Vec<u8>,
        ctx: &'a VfsContext,
    ) -> VfsFuture<'a, (Vec<u8>, usize)> {
        cancellable(ctx, async move {
            let window = match self.prepare(handle, offset, buf.is_empty())? {
                Read::Eof => return Ok((buf, 0)),
                Read::Hit(window) => window,
                Read::Miss(load) => self.remember(handle, load.fetch().await?),
            };
            let count = copy_from(&window.data, offset - window.start, &mut buf);
            Ok((buf, count))
        })
    }

    fn mkdir<'a>(&'a self, _: &'a str, _: &'a VfsContext) -> VfsFuture<'a, ()> {
        Box::pin(async { Err(read_only()) })
    }

    fn rename<'a>(&'a self, _: &'a str, _: &'a str, _: &'a VfsContext) -> VfsFuture<'a, ()> {
        Box::pin(async { Err(read_only()) })
    }

    fn unlink<'a>(&'a self, _: &'a str, _: &'a VfsContext) -> VfsFuture<'a, ()> {
        Box::pin(async { Err(read_only()) })
    }

    fn rmdir<'a>(&'a self, _: &'a str, _: &'a VfsContext) -> VfsFuture<'a, ()> {
        Box::pin(async { Err(read_only()) })
    }

    fn write_at<'a>(&'a self, _: FileHandle, _: u64, _: Vec<u8>, _: &'a VfsContext) -> VfsFuture<'a, usize> {
        Box::pin(async { Err(VfsError::new(Errno::EBADF)) })
    }

    fn truncate<'a>(&'a self, _: FileHandle, _: u64, _: &'a VfsContext) -> VfsFuture<'a, ()> {
        Box::pin(async { Err(VfsError::new(Errno::EBADF)) })
    }

    fn close<'a>(&'a self, handle: FileHandle, _: &'a VfsContext) -> VfsFuture<'a, ()> {
        // Release the handle even when its execution has been cancelled.
        Box::pin(async move { Vfs::close(self, handle) })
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
