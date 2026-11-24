//! Mount state, blob loading, readahead, and prefetch.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

use crate::cache::{BlobCache, DiskCache};
use crate::client::{Client, GraphqlBlob, Range, TreeEntry};
use crate::config::{Builder, Config};
use crate::error::{ErrorKind, GithubError, GithubResult};
use crate::oid::{Oid, is_full_sha};
use crate::runtime;
use crate::tree::{FileInfo, Found, Node, Tree, TreeBuilder};

/// Kind of a mounted path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// A file: a blob or a symlink presented as its target text.
    File,
    /// A directory, including submodules (always empty).
    Directory,
}

/// Metadata of a mounted path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metadata {
    /// File or directory.
    pub kind: EntryKind,
    /// File length in bytes; zero for directories.
    pub len: u64,
}

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Entry name.
    pub name: String,
    /// Entry metadata.
    pub metadata: Metadata,
}

/// What [`GithubRepo::prefetch`] loads.
#[derive(Debug, Clone)]
pub struct PrefetchOptions {
    /// Mount path whose files load. Defaults to `/`.
    pub path: String,
    /// Largest file to load. Defaults to the batch limit and never exceeds
    /// the large-file threshold.
    pub max_file_bytes: Option<u64>,
}

impl Default for PrefetchOptions {
    fn default() -> Self {
        Self {
            path: "/".to_owned(),
            max_file_bytes: None,
        }
    }
}

/// Outcome of [`GithubRepo::prefetch`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrefetchReport {
    /// Files newly cached.
    pub files: u64,
    /// Bytes newly cached.
    pub bytes: u64,
    /// Files that failed to load; the error hook received each failure.
    pub failed: u64,
}

pub(crate) struct Mounted {
    pub commit: String,
    pub tree: Tree,
}

type Slot = Option<GithubResult<Arc<[u8]>>>;

struct Inner {
    config: Arc<Config>,
    client: Client,
    cache: Arc<BlobCache>,
    disk: Option<DiskCache>,
    mounted: OnceLock<Arc<Mounted>>,
    /// Serializes mounting and remembers permanent mount failures.
    mounting: tokio::sync::Mutex<Option<GithubError>>,
    loading: Mutex<HashMap<Oid, watch::Receiver<Slot>>>,
    /// Blobs GraphQL returned as binary, truncated, or unverifiable.
    unbatchable: Mutex<HashSet<Oid>>,
}

/// A GitHub repository pinned to one commit, readable without tinysandbox.
///
/// Cloning is cheap and shares the mount, caches, and in-flight loads.
#[derive(Clone)]
pub struct GithubRepo {
    inner: Arc<Inner>,
}

impl GithubRepo {
    /// Starts configuring a mount of `owner/repo`.
    pub fn builder(owner: impl Into<String>, repo: impl Into<String>) -> Builder {
        Builder::new(owner, repo)
    }

    pub(crate) fn new(config: Config, cache: Arc<BlobCache>) -> Self {
        let config = Arc::new(config);
        let disk = config.cache_dir.clone().map(DiskCache::new);
        Self {
            inner: Arc::new(Inner {
                client: Client::new(Arc::clone(&config)),
                config,
                cache,
                disk,
                mounted: OnceLock::new(),
                mounting: tokio::sync::Mutex::new(None),
                loading: Mutex::new(HashMap::new()),
                unbatchable: Mutex::new(HashSet::new()),
            }),
        }
    }

    /// Resolves the ref and lists the tree, once. Transient failures retry on
    /// the next call; a missing repository, ref, or subdirectory, or rejected
    /// credentials, keep failing without new requests.
    pub async fn connect(&self) -> GithubResult<()> {
        let this = self.clone();
        runtime::spawn(async move { this.mounted().await.map(drop) }).await
    }

    /// The resolved commit SHA, once mounted.
    pub fn commit(&self) -> Option<&str> {
        self.inner.mounted.get().map(|mounted| mounted.commit.as_str())
    }

    /// The blob cache this mount reads through.
    pub fn cache(&self) -> &Arc<BlobCache> {
        &self.inner.cache
    }

    /// Returns metadata for a mount path such as `/src/main.rs`.
    pub async fn stat(&self, path: &str) -> GithubResult<Metadata> {
        let this = self.clone();
        let path = path.to_owned();
        runtime::spawn(async move {
            let mounted = this.mounted().await?;
            Ok(mounted.metadata(mounted.lookup(&path)?))
        })
        .await
    }

    /// Lists a directory in byte order of names.
    pub async fn readdir(&self, path: &str) -> GithubResult<Vec<Entry>> {
        let this = self.clone();
        let path = path.to_owned();
        runtime::spawn(async move {
            let mounted = this.mounted().await?;
            mounted.readdir(&path)
        })
        .await
    }

    /// Reads a whole file. Small files come from and enter the cache.
    pub async fn read(&self, path: &str) -> GithubResult<Arc<[u8]>> {
        let this = self.clone();
        let path = path.to_owned();
        runtime::spawn(async move {
            let mounted = this.mounted().await?;
            let index = mounted.file_index(&path)?;
            let file = &mounted.tree.files()[index];
            if file.len <= this.inner.config.large_file_bytes {
                this.load(&mounted, index).await
            } else {
                let range = Range { start: 0, end: file.len };
                Ok(this.fetch_range(&mounted, index, range).await?.into())
            }
        })
        .await
    }

    /// Loads files ahead of reads so later reads answer from memory.
    pub async fn prefetch(&self, options: PrefetchOptions) -> GithubResult<PrefetchReport> {
        let this = self.clone();
        runtime::spawn(async move { this.prefetch_inner(options).await }).await
    }

    #[cfg(feature = "tinysandbox")]
    pub(crate) fn mounted_now(&self) -> Option<Arc<Mounted>> {
        self.inner.mounted.get().cloned()
    }

    #[cfg(feature = "tinysandbox")]
    pub(crate) fn config(&self) -> &Config {
        &self.inner.config
    }

    pub(crate) async fn mounted(&self) -> GithubResult<Arc<Mounted>> {
        if let Some(mounted) = self.inner.mounted.get() {
            return Ok(Arc::clone(mounted));
        }
        let mut failure = self.inner.mounting.lock().await;
        if let Some(mounted) = self.inner.mounted.get() {
            return Ok(Arc::clone(mounted));
        }
        if let Some(error) = failure.as_ref() {
            return Err(error.clone());
        }
        match self.mount().await {
            Ok(mounted) => {
                let mounted = Arc::new(mounted);
                let _ = self.inner.mounted.set(Arc::clone(&mounted));
                Ok(mounted)
            }
            Err(error) => {
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
                ) {
                    *failure = Some(error.clone());
                }
                Err(error)
            }
        }
    }

    async fn mount(&self) -> GithubResult<Mounted> {
        let config = &self.inner.config;
        let commit = if is_full_sha(&config.git_ref) {
            config.git_ref.clone()
        } else {
            self.inner.client.resolve(&config.git_ref).await?
        };
        let listings = self
            .list(self.inner.client.root_treeish(&commit))
            .await
            .map_err(|error| match (error.kind(), &config.subdir) {
                // A whole-repository mount of a SHA that names a blob.
                (ErrorKind::NotADirectory, None) => {
                    GithubError::new(ErrorKind::NotFound, error.message().to_owned())
                }
                _ => error,
            })?;
        let mut builder = TreeBuilder::new();
        for (prefix, entries) in &listings {
            for entry in entries {
                builder.add(config, prefix, entry);
            }
        }
        Ok(Mounted {
            commit,
            tree: builder.finish(),
        })
    }

    /// Lists the mount root, splitting truncated recursive listings into
    /// child listings. Returns `(prefix, entries)` pairs.
    async fn list(&self, root: String) -> GithubResult<Vec<(String, Vec<TreeEntry>)>> {
        let permits = Arc::new(Semaphore::new(self.inner.config.concurrency));
        let mut listings = Vec::new();
        let mut wave = vec![(root, String::new(), true)];
        while !wave.is_empty() {
            let mut tasks = JoinSet::new();
            for (treeish, prefix, is_root) in wave.drain(..) {
                let this = self.clone();
                let permits = Arc::clone(&permits);
                tasks.spawn(async move {
                    let result = this.list_one(&treeish, &permits).await;
                    (prefix, is_root, result)
                });
            }
            let mut next = Vec::new();
            while let Some(joined) = tasks.join_next().await {
                let (prefix, is_root, result) = joined.map_err(|err| {
                    GithubError::new(ErrorKind::Transport, format!("listing task failed: {err}"))
                })?;
                let (entries, split) = match result {
                    Ok(listed) => listed,
                    Err(error) if !is_root => {
                        // A child tree named by its SHA must exist.
                        return Err(GithubError::new(ErrorKind::InvalidResponse, error.message().to_owned()));
                    }
                    Err(error) => return Err(error),
                };
                if split {
                    let mut children: Vec<&TreeEntry> =
                        entries.iter().filter(|entry| entry.kind == "tree").collect();
                    children.sort_by(|a, b| a.path.cmp(&b.path));
                    for child in children {
                        next.push((child.sha.clone(), format!("{prefix}{}/", child.path), false));
                    }
                }
                listings.push((prefix, entries));
            }
            wave = next;
        }
        Ok(listings)
    }

    /// Lists one tree. Returns its entries and whether the recursive listing
    /// truncated, in which case the entries are the direct children only.
    async fn list_one(&self, treeish: &str, permits: &Semaphore) -> GithubResult<(Vec<TreeEntry>, bool)> {
        let client = &self.inner.client;
        let recursive = {
            let _permit = permits.acquire().await.expect("semaphore stays open");
            client.tree(treeish, true).await?
        };
        if !recursive.truncated {
            return Ok((recursive.entries, false));
        }
        let _permit = permits.acquire().await.expect("semaphore stays open");
        Ok((client.tree(treeish, false).await?.entries, true))
    }

    /// Returns a small file's whole body, loading it once across callers.
    pub(crate) async fn load(&self, mounted: &Arc<Mounted>, index: usize) -> GithubResult<Arc<[u8]>> {
        let file = &mounted.tree.files()[index];
        if file.len == 0 {
            return Ok(Arc::from(&[][..]));
        }
        loop {
            if let Some(data) = self.inner.cache.get(&file.oid) {
                return Ok(data);
            }
            match self.claim(file.oid) {
                Claim::Wait(mut receiver) => {
                    if let Ok(slot) = receiver.wait_for(Option::is_some).await {
                        return slot.clone().expect("waited for a value");
                    }
                    // The loader gave up without a result; load it here.
                }
                Claim::Owner(guard) => return self.load_owned(mounted, index, guard).await,
            }
        }
    }

    async fn load_owned(&self, mounted: &Arc<Mounted>, index: usize, guard: LoadGuard) -> GithubResult<Arc<[u8]>> {
        let file = &mounted.tree.files()[index];
        if let Some(data) = self.load_from_disk(file) {
            guard.finish(Ok(Arc::clone(&data)));
            return Ok(data);
        }
        if self.batchable(file)
            && let Some(data) = self.load_batch(mounted, index).await {
                guard.finish(Ok(Arc::clone(&data)));
                return Ok(data);
            }
        let result = self.fetch_whole(mounted, file).await;
        guard.finish(result.clone());
        result
    }

    /// Sends the GraphQL batch for a read miss. Returns the requested body
    /// when the batch fetched it.
    async fn load_batch(&self, mounted: &Arc<Mounted>, index: usize) -> Option<Arc<[u8]>> {
        let config = &self.inner.config;
        let files = mounted.tree.files();
        let requested = &files[index];
        let mut members = Vec::new();
        let mut total = requested.len;
        for candidate in &files[index + 1..] {
            if members.len() >= config.readahead_files {
                break;
            }
            if candidate.len == 0
                || candidate.len > config.large_file_bytes
                || candidate.oid == requested.oid
                || !self.batchable(candidate)
                || self.inner.cache.contains(&candidate.oid)
                || self.is_loading(candidate.oid)
            {
                continue;
            }
            if self.load_from_disk(candidate).is_some() {
                continue;
            }
            if total + candidate.len > config.readahead_bytes {
                break;
            }
            let Some(guard) = self.claim_new(candidate.oid) else {
                continue;
            };
            total += candidate.len;
            members.push(guard);
        }

        let oids: Vec<Oid> = std::iter::once(requested.oid)
            .chain(members.iter().map(|guard| guard.oid))
            .collect();
        let Ok(results) = self.inner.client.graphql_blobs(&oids).await else {
            return None;
        };
        let mut results = results.into_iter();
        let first = self.accept_graphql(requested.oid, results.next()?);
        for (guard, result) in members.into_iter().zip(results) {
            if let Some(data) = self.accept_graphql(guard.oid, result) {
                guard.finish(Ok(data));
            }
        }
        first
    }

    fn accept_graphql(&self, oid: Oid, result: GraphqlBlob) -> Option<Arc<[u8]>> {
        match result {
            GraphqlBlob::Text(bytes) => Some(self.store(oid, bytes)),
            GraphqlBlob::Ineligible => {
                self.inner
                    .unbatchable
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(oid);
                None
            }
            GraphqlBlob::Missing => None,
        }
    }

    /// One request for a whole blob, checked against its SHA.
    async fn fetch_whole(&self, mounted: &Mounted, file: &FileInfo) -> GithubResult<Arc<[u8]>> {
        let client = &self.inner.client;
        let data = if self.inner.config.uses_raw() {
            client.raw(&mounted.commit, &self.repo_path(file), None).await?
        } else {
            client.blob(file.oid, None).await?
        };
        if Oid::for_blob(&data) != file.oid {
            let error = GithubError::new(
                ErrorKind::Integrity,
                format!("/{} did not hash to blob {}", file.path, file.oid),
            );
            self.inner.config.report(&error);
            return Err(error);
        }
        Ok(self.store(file.oid, data))
    }

    /// Fetches `range` of a file without caching it.
    pub(crate) async fn fetch_range(&self, mounted: &Mounted, index: usize, range: Range) -> GithubResult<Vec<u8>> {
        let file = &mounted.tree.files()[index];
        let client = &self.inner.client;
        let data = if self.inner.config.uses_raw() {
            client.raw(&mounted.commit, &self.repo_path(file), Some(range)).await?
        } else {
            client.blob(file.oid, Some(range)).await?
        };
        if data.len() as u64 != range.end - range.start {
            let error = GithubError::new(
                ErrorKind::InvalidResponse,
                format!(
                    "range {}-{} of /{} returned {} bytes",
                    range.start,
                    range.end,
                    file.path,
                    data.len()
                ),
            );
            self.inner.config.report(&error);
            return Err(error);
        }
        Ok(data)
    }

    async fn prefetch_inner(&self, options: PrefetchOptions) -> GithubResult<PrefetchReport> {
        let mounted = self.mounted().await?;
        let config = &self.inner.config;
        let components = normalize(&options.path)?;
        let found = mounted.tree.lookup(&components)?;
        let prefix = match found {
            Found::File(index) => mounted.tree.files()[index].path.to_string(),
            Found::Dir(_) if components.is_empty() => String::new(),
            Found::Dir(_) => format!("{}/", components.join("/")),
        };
        let under = |file: &FileInfo| match found {
            Found::File(_) => *file.path == *prefix,
            Found::Dir(_) => file.path.starts_with(&prefix),
        };
        let max = options
            .max_file_bytes
            .unwrap_or(config.batch_max_file_bytes)
            .min(config.large_file_bytes);

        let mut report = PrefetchReport::default();
        let mut candidates = Vec::new();
        for (index, file) in mounted.tree.files().iter().enumerate() {
            if !under(file) || file.len == 0 || file.len > max || self.inner.cache.contains(&file.oid) {
                continue;
            }
            if self.load_from_disk(file).is_some() {
                report.files += 1;
                report.bytes += file.len;
                continue;
            }
            candidates.push(index);
        }

        let mut singles = Vec::new();
        if config.uses_graphql() {
            let mut batches: Vec<Vec<usize>> = Vec::new();
            let mut total = 0;
            for &index in &candidates {
                let file = &mounted.tree.files()[index];
                if !self.batchable(file) {
                    singles.push(index);
                    continue;
                }
                let start_new = match batches.last() {
                    None => true,
                    Some(batch) => {
                        batch.len() >= config.graphql_batch_files
                            || total + file.len > config.graphql_batch_bytes
                    }
                };
                if start_new {
                    batches.push(Vec::new());
                    total = 0;
                }
                batches.last_mut().expect("a batch exists").push(index);
                total += file.len;
            }
            let mut tasks = JoinSet::new();
            let permits = Arc::new(Semaphore::new(config.concurrency.min(2)));
            for batch in batches {
                let this = self.clone();
                let mounted = Arc::clone(&mounted);
                let permits = Arc::clone(&permits);
                tasks.spawn(async move {
                    let _permit = permits.acquire().await.expect("semaphore stays open");
                    this.prefetch_batch(&mounted, batch).await
                });
            }
            let mut fallback = Vec::new();
            while let Some(joined) = tasks.join_next().await {
                let (loaded, missed) = joined.map_err(|err| {
                    GithubError::new(ErrorKind::Transport, format!("prefetch task failed: {err}"))
                })?;
                report.files += loaded.0;
                report.bytes += loaded.1;
                fallback.extend(missed);
            }
            fallback.sort_unstable();
            singles.extend(fallback);
        } else {
            singles = candidates;
        }

        let mut tasks = JoinSet::new();
        let permits = Arc::new(Semaphore::new(config.concurrency));
        for index in singles {
            let this = self.clone();
            let mounted = Arc::clone(&mounted);
            let permits = Arc::clone(&permits);
            tasks.spawn(async move {
                let _permit = permits.acquire().await.expect("semaphore stays open");
                let file = &mounted.tree.files()[index];
                if this.inner.cache.contains(&file.oid) {
                    return None;
                }
                let guard = match this.claim(file.oid) {
                    Claim::Owner(guard) => guard,
                    Claim::Wait(_) => return None,
                };
                let result = this.fetch_whole(&mounted, file).await;
                let ok = result.is_ok();
                guard.finish(result);
                Some((ok, file.len))
            });
        }
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok(Some((true, len))) => {
                    report.files += 1;
                    report.bytes += len;
                }
                Ok(Some((false, _))) | Err(_) => report.failed += 1,
                Ok(None) => {}
            }
        }
        Ok(report)
    }

    /// Loads one prefetch batch. Returns `(files, bytes)` loaded and the
    /// files left for single requests.
    async fn prefetch_batch(&self, mounted: &Mounted, batch: Vec<usize>) -> ((u64, u64), Vec<usize>) {
        let files = mounted.tree.files();
        let mut members = Vec::new();
        for index in batch {
            if let Some(guard) = self.claim_new(files[index].oid) {
                members.push((index, guard));
            }
        }
        if members.is_empty() {
            return ((0, 0), Vec::new());
        }
        let oids: Vec<Oid> = members.iter().map(|(_, guard)| guard.oid).collect();
        let Ok(results) = self.inner.client.graphql_blobs(&oids).await else {
            return ((0, 0), members.into_iter().map(|(index, _)| index).collect());
        };
        let mut loaded = (0, 0);
        let mut missed = Vec::new();
        for ((index, guard), result) in members.into_iter().zip(results) {
            match self.accept_graphql(guard.oid, result) {
                Some(data) => {
                    loaded.0 += 1;
                    loaded.1 += data.len() as u64;
                    guard.finish(Ok(data));
                }
                None => missed.push(index),
            }
        }
        (loaded, missed)
    }

    fn batchable(&self, file: &FileInfo) -> bool {
        let config = &self.inner.config;
        config.uses_graphql()
            && file.len <= config.batch_max_file_bytes
            && !self
                .inner
                .unbatchable
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&file.oid)
    }

    fn store(&self, oid: Oid, data: Vec<u8>) -> Arc<[u8]> {
        if let Some(disk) = &self.inner.disk {
            disk.put(&oid, &data);
        }
        let data: Arc<[u8]> = data.into();
        self.inner.cache.insert(oid, Arc::clone(&data));
        data
    }

    fn load_from_disk(&self, file: &FileInfo) -> Option<Arc<[u8]>> {
        let data: Arc<[u8]> = self.inner.disk.as_ref()?.get(&file.oid)?.into();
        self.inner.cache.insert(file.oid, Arc::clone(&data));
        Some(data)
    }

    fn repo_path(&self, file: &FileInfo) -> String {
        match &self.inner.config.subdir {
            Some(subdir) => format!("{subdir}/{}", file.path),
            None => file.path.to_string(),
        }
    }

    fn is_loading(&self, oid: Oid) -> bool {
        self.inner
            .loading
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&oid)
    }

    fn claim(&self, oid: Oid) -> Claim {
        let mut loading = self.inner.loading.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(receiver) = loading.get(&oid) {
            return Claim::Wait(receiver.clone());
        }
        let (sender, receiver) = watch::channel(None);
        loading.insert(oid, receiver);
        Claim::Owner(LoadGuard {
            repo: self.clone(),
            oid,
            sender: Some(sender),
        })
    }

    fn claim_new(&self, oid: Oid) -> Option<LoadGuard> {
        match self.claim(oid) {
            Claim::Owner(guard) => Some(guard),
            Claim::Wait(_) => None,
        }
    }

    fn release(&self, oid: Oid) {
        self.inner
            .loading
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&oid);
    }
}

enum Claim {
    Owner(LoadGuard),
    Wait(watch::Receiver<Slot>),
}

/// Ownership of one in-flight load. Dropping it unfinished lets waiters load
/// the blob themselves.
struct LoadGuard {
    repo: GithubRepo,
    oid: Oid,
    sender: Option<watch::Sender<Slot>>,
}

impl LoadGuard {
    fn finish(mut self, result: GithubResult<Arc<[u8]>>) {
        self.repo.release(self.oid);
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(Some(result));
        }
    }
}

impl Drop for LoadGuard {
    fn drop(&mut self) {
        if self.sender.take().is_some() {
            self.repo.release(self.oid);
        }
    }
}

impl Mounted {
    pub fn lookup(&self, path: &str) -> GithubResult<Found> {
        self.tree.lookup(&normalize(path)?)
    }

    pub fn metadata(&self, found: Found) -> Metadata {
        match found {
            Found::Dir(_) => Metadata {
                kind: EntryKind::Directory,
                len: 0,
            },
            Found::File(index) => Metadata {
                kind: EntryKind::File,
                len: self.tree.files()[index].len,
            },
        }
    }

    pub fn readdir(&self, path: &str) -> GithubResult<Vec<Entry>> {
        let Found::Dir(dir) = self.lookup(path)? else {
            return Err(GithubError::new(ErrorKind::NotADirectory, format!("{path} is a file")));
        };
        Ok(self
            .tree
            .children(dir)
            .iter()
            .map(|child| {
                let node = self.tree.node(*child);
                let metadata = match node {
                    Node::Dir { .. } => Metadata {
                        kind: EntryKind::Directory,
                        len: 0,
                    },
                    Node::File { index, .. } => Metadata {
                        kind: EntryKind::File,
                        len: self.tree.files()[*index].len,
                    },
                };
                Entry {
                    name: node.name().to_owned(),
                    metadata,
                }
            })
            .collect())
    }

    pub fn file_index(&self, path: &str) -> GithubResult<usize> {
        match self.lookup(path)? {
            Found::File(index) => Ok(index),
            Found::Dir(_) => Err(GithubError::new(ErrorKind::IsADirectory, format!("{path} is a directory"))),
        }
    }
}

/// Splits an absolute path into components, resolving `.` and `..` within
/// the root.
pub(crate) fn normalize(path: &str) -> GithubResult<Vec<&str>> {
    if !path.starts_with('/') || path.contains('\0') {
        return Err(GithubError::new(
            ErrorKind::InvalidInput,
            format!("{path:?} is not an absolute path"),
        ));
    }
    let mut components = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            component => components.push(component),
        }
    }
    Ok(components)
}
