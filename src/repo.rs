//! Mount state, blob loading, readahead, and prefetch.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use tokio::task::JoinSet;

use crate::cache::{BlobCache, Claim, DiskCache, Owner, Waiter, size_error};
use crate::client::{Client, GraphqlBlob, TreeEntry};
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
    /// Distinct eligible blobs newly resident when the call finishes.
    pub files: u64,
    /// Total bytes of those newly resident blobs.
    pub bytes: u64,
    /// Distinct blob loads that failed. Evictions alone do not count.
    pub failed: u64,
    /// Eligible unique blobs absent from memory when prefetch finished.
    pub remaining: u64,
}

pub(crate) struct Mounted {
    pub commit: String,
    pub tree: Tree,
}

struct Inner {
    config: Arc<Config>,
    client: Client,
    cache: Arc<BlobCache>,
    disk: Option<DiskCache>,
    mounted: OnceLock<Arc<Mounted>>,
    /// Serializes mounting and remembers permanent mount failures.
    mounting: tokio::sync::Mutex<Option<GithubError>>,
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
                unbatchable: Mutex::new(HashSet::new()),
            }),
        }
    }

    /// Resolves the ref and lists the tree, once. Transient failures retry on
    /// the next call; a missing repository, ref, or subdirectory, or rejected
    /// credentials, keep failing without new requests.
    pub async fn connect(&self) -> GithubResult<()> {
        self.ready().await.map(drop)
    }

    pub(crate) async fn ready(&self) -> GithubResult<Arc<Mounted>> {
        if let Some(mounted) = self.mounted_now() {
            return Ok(mounted);
        }
        let repo = self.clone();
        runtime::spawn(async move { repo.mounted().await }).await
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
        let mounted = self.ready().await?;
        Ok(mounted.metadata(mounted.lookup(path)?))
    }

    /// Lists a directory in byte order of names.
    pub async fn readdir(&self, path: &str) -> GithubResult<Vec<Entry>> {
        self.ready().await?.readdir(path)
    }

    /// Reads a whole file. Small files come from and enter the cache.
    pub async fn read(&self, path: &str) -> GithubResult<Arc<[u8]>> {
        let mounted = self.ready().await?;
        let index = mounted.file_index(path)?;
        if mounted.tree.files()[index].len <= self.inner.config.large_file_bytes {
            return self.load(&mounted, index).await;
        }
        let repo = self.clone();
        runtime::spawn(async move {
            let file = &mounted.tree.files()[index];
            Ok(repo
                .inner
                .client
                .content(&mounted.commit, file, None)
                .await?
                .into())
        })
        .await
    }

    /// Loads files ahead of reads so later reads answer from memory.
    pub async fn prefetch(&self, options: PrefetchOptions) -> GithubResult<PrefetchReport> {
        let this = self.clone();
        runtime::spawn(async move { this.prefetch_inner(options).await }).await
    }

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
        let tree = self
            .list(self.inner.client.root_treeish(&commit))
            .await
            .map_err(|error| match (error.kind(), &config.subdir) {
                // A whole-repository mount of a SHA that names a blob.
                (ErrorKind::NotADirectory, None) => {
                    GithubError::new(ErrorKind::NotFound, error.message().to_owned())
                }
                _ => error,
            })?;
        Ok(Mounted { commit, tree })
    }

    /// Only the active frontier owns tasks. Fold each result into the index
    /// immediately, retaining just the prefix and SHA for pending children.
    async fn list(&self, root: String) -> GithubResult<Tree> {
        let mut builder = TreeBuilder::new();
        let mut pending = VecDeque::from([(root, String::new())]);
        let mut jobs = JoinSet::new();
        loop {
            while jobs.len() < self.inner.config.concurrency {
                let Some((treeish, prefix)) = pending.pop_front() else {
                    break;
                };
                let this = self.clone();
                jobs.spawn(async move {
                    let result = this.list_one(&treeish).await;
                    (prefix, result)
                });
            }
            let Some(joined) = jobs.join_next().await else {
                break;
            };
            let (prefix, result) = joined
                .map_err(|e| GithubError::new(ErrorKind::Transport, format!("listing task failed: {e}")))?;
            let (mut entries, flat) = result.map_err(|e| {
                if prefix.is_empty() {
                    e
                } else {
                    GithubError::new(ErrorKind::InvalidResponse, e.to_string())
                }
            })?;
            if flat {
                entries.sort_by(|a, b| a.path.cmp(&b.path));
            }
            for entry in entries {
                if builder.add(&self.inner.config, &prefix, &entry, flat) && flat {
                    pending.push_back((entry.sha.to_hex(), format!("{prefix}{}/", entry.path)));
                }
            }
        }
        Ok(builder.finish())
    }

    async fn list_one(&self, treeish: &str) -> GithubResult<(Vec<TreeEntry>, bool)> {
        let client = &self.inner.client;
        let recursive = client.tree(treeish, true).await?;
        if !recursive.truncated {
            return Ok((recursive.entries, false));
        }
        drop(recursive);
        Ok((client.tree(treeish, false).await?.entries, true))
    }

    /// Load a single body. Demand reads can claim the following files for
    /// readahead. Prefetch singles have already had their GraphQL chance.
    pub(crate) async fn load(&self, mounted: &Arc<Mounted>, index: usize) -> GithubResult<Arc<[u8]>> {
        let data = self.load_one(mounted, index, true).await?;
        let file = &mounted.tree.files()[index];
        // A hit or a shared load may come from a different tree.
        if data.len() as u64 != file.len {
            let error = size_error(file.oid);
            self.inner.config.report(&error);
            return Err(error);
        }
        Ok(data)
    }

    async fn load_one(&self, mounted: &Arc<Mounted>, index: usize, demand: bool) -> GithubResult<Arc<[u8]>> {
        let file = &mounted.tree.files()[index];
        if file.len == 0 {
            return Ok(Arc::from(&[][..]));
        }
        loop {
            match self.cache().claim(file.oid, &self.inner.config) {
                Claim::Hit(data) => return Ok(data),
                Claim::Wait(waiter) => {
                    if let Some(result) = waiter.wait(&self.inner.config).await {
                        return result;
                    }
                }
                Claim::Owner(owner) => {
                    return self.load_owned(mounted, index, owner, demand).await;
                }
            }
        }
    }

    async fn load_owned(
        &self,
        mounted: &Arc<Mounted>,
        index: usize,
        owner: Owner,
        demand: bool,
    ) -> GithubResult<Arc<[u8]>> {
        let config = &self.inner.config;
        let files = mounted.tree.files();
        let requested = &files[index];
        let batch = demand && self.batchable(requested);
        let mut owners = vec![owner];
        let mut indices = vec![index];
        if batch {
            let mut total = requested.len;
            for (next, file) in files.iter().enumerate().skip(index + 1) {
                if indices.len() > config.readahead_files {
                    break;
                }
                if file.len == 0 || file.len > config.large_file_bytes || !self.batchable(file) {
                    continue;
                }
                let Claim::Owner(extra) = self.cache().claim(file.oid, config) else {
                    continue;
                };
                if file.len > config.readahead_bytes.saturating_sub(total) {
                    break;
                }
                total += file.len;
                owners.push(extra);
                indices.push(next);
            }
        }

        let this = self.clone();
        let mounted = mounted.clone();
        Owner::run(owners, move |publishers| async move {
            let mut members = indices.into_iter().zip(publishers);
            let (_, main) = members.next().expect("requested file");
            let file = &mounted.tree.files()[index];
            let result = if let Some(data) = this.load_from_disk(file).await {
                Ok(data)
            } else {
                let mut fetched = None;
                if batch {
                    let mut extras = Vec::new();
                    for (next, extra) in members {
                        if let Some(bytes) = this.load_from_disk(&mounted.tree.files()[next]).await {
                            extra.finish(Ok(bytes));
                        } else {
                            extras.push((next, extra));
                        }
                    }
                    let oids: Vec<_> = std::iter::once(file.oid)
                        .chain(extras.iter().map(|(_, p)| p.oid))
                        .collect();
                    if let Ok(results) = this.inner.client.graphql_blobs(&oids).await {
                        let mut results = results.into_iter();
                        let first = results.next().expect("requested result");
                        for ((next, extra), reply) in extras.into_iter().zip(results) {
                            if let Some(data) = this.accept_graphql(&mounted.tree.files()[next], reply).await
                            {
                                extra.finish(Ok(data));
                            }
                        }
                        // Admit the demand read last so speculative data cannot evict it.
                        fetched = this.accept_graphql(file, first).await;
                    }
                }
                match fetched {
                    Some(data) => Ok(data),
                    None => this.fetch_whole(&mounted, file).await,
                }
            };
            main.finish(result.clone());
            result
        })
        .await?
    }

    async fn accept_graphql(&self, file: &FileInfo, result: GraphqlBlob) -> Option<Arc<[u8]>> {
        match result {
            GraphqlBlob::Text(bytes) if bytes.len() as u64 == file.len => {
                Some(self.store(file.oid, bytes).await)
            }
            GraphqlBlob::Text(_) | GraphqlBlob::Ineligible => {
                self.inner
                    .unbatchable
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(file.oid);
                None
            }
            GraphqlBlob::Missing => None,
        }
    }

    async fn fetch_whole(&self, mounted: &Mounted, file: &FileInfo) -> GithubResult<Arc<[u8]>> {
        let data = self.inner.client.content(&mounted.commit, file, None).await?;
        Ok(self.store(file.oid, data).await)
    }

    #[cfg(feature = "tinysandbox")]
    pub(crate) async fn fetch_range(
        &self,
        mounted: &Mounted,
        index: usize,
        range: crate::client::Range,
    ) -> GithubResult<Vec<u8>> {
        self.inner
            .client
            .content(&mounted.commit, &mounted.tree.files()[index], Some(range))
            .await
    }

    async fn prefetch_inner(&self, options: PrefetchOptions) -> GithubResult<PrefetchReport> {
        let mounted = self.mounted().await?;
        let config = &self.inner.config;
        let range = mounted.tree.file_range(mounted.lookup(&options.path)?);
        let files = mounted.tree.files();
        let max = options
            .max_file_bytes
            .unwrap_or(config.batch_max_file_bytes)
            .min(config.large_file_bytes);
        let mut targets = HashMap::new();
        let mut singles = Vec::new();
        let mut batches = Vec::new();
        let mut batch = Vec::new();
        let mut total = 0;
        for index in range {
            let file = &files[index];
            if file.len == 0 || file.len > max {
                continue;
            }
            if let Some(&(len, _)) = targets.get(&file.oid) {
                if len != file.len {
                    let error = size_error(file.oid);
                    config.report(&error);
                    return Err(error);
                }
                continue;
            }
            let cached = self.cache().contains(&file.oid);
            targets.insert(file.oid, (file.len, cached));
            if cached {
                continue;
            }
            if !self.batchable(file) {
                singles.push(index);
                continue;
            }
            if !batch.is_empty()
                && (batch.len() >= config.graphql_batch_files
                    || file.len > config.graphql_batch_bytes.saturating_sub(total))
            {
                batches.push(std::mem::take(&mut batch));
                total = 0;
            }
            batch.push(index);
            total += file.len;
        }
        if !batch.is_empty() {
            batches.push(batch);
        }

        // Drain our own fallback work before joining another prefetch. Two
        // overlapping prefetches must never wait for one another's batches.
        let mut fallback = Vec::new();
        let mut waiting = Vec::new();
        let mut failed = 0;
        run_limited(
            batches,
            config.concurrency.min(2),
            |batch| {
                let repo = self.clone();
                let mounted = mounted.clone();
                async move { repo.prefetch_batch(&mounted, batch).await }
            },
            |(misses, waits)| {
                fallback.extend(misses);
                waiting.extend(waits);
            },
        )
        .await?;

        fallback.sort_unstable_by_key(|(index, _)| *index);
        run_limited(
            fallback,
            config.concurrency,
            |(index, owner)| {
                let repo = self.clone();
                let mounted = mounted.clone();
                async move { Ok(repo.load_owned(&mounted, index, owner, false).await.is_err()) }
            },
            |error| failed += u64::from(error),
        )
        .await?;

        run_limited(
            singles,
            config.concurrency,
            |index| {
                let repo = self.clone();
                let mounted = mounted.clone();
                async move { Ok(repo.load_one(&mounted, index, false).await.is_err()) }
            },
            |error| failed += u64::from(error),
        )
        .await?;
        for (index, waiter) in waiting {
            let result = match waiter.wait(config).await {
                Some(result) => result,
                None => self.load_one(&mounted, index, false).await,
            };
            failed += u64::from(result.is_err());
        }

        self.cache()
            .prefetch_report(&targets, failed)
            .inspect_err(|error| config.report(error))
    }

    async fn prefetch_batch(
        &self,
        mounted: &Arc<Mounted>,
        batch: Vec<usize>,
    ) -> GithubResult<(Vec<(usize, Owner)>, Vec<(usize, Waiter)>)> {
        let mut owners = Vec::new();
        let mut indices = Vec::new();
        let mut waiting = Vec::new();
        for index in batch {
            let file = &mounted.tree.files()[index];
            match self.cache().claim(file.oid, &self.inner.config) {
                Claim::Hit(_) => {}
                Claim::Wait(waiter) => waiting.push((index, waiter)),
                Claim::Owner(owner) => {
                    indices.push(index);
                    owners.push(owner);
                }
            }
        }
        if owners.is_empty() {
            return Ok((vec![], waiting));
        }
        let this = self.clone();
        let mounted = mounted.clone();
        let missed = Owner::run(owners, move |publishers| async move {
            let mut members = Vec::new();
            for (index, publisher) in indices.into_iter().zip(publishers) {
                if let Some(data) = this.load_from_disk(&mounted.tree.files()[index]).await {
                    publisher.finish(Ok(data));
                } else {
                    members.push((index, publisher));
                }
            }
            if members.is_empty() {
                return Vec::new();
            }
            let oids: Vec<_> = members.iter().map(|(_, p)| p.oid).collect();
            let mut results = this
                .inner
                .client
                .graphql_blobs(&oids)
                .await
                .unwrap_or_default()
                .into_iter();
            let mut missed = Vec::new();
            for (index, publisher) in members {
                let reply = results.next().unwrap_or(GraphqlBlob::Missing);
                if let Some(data) = this.accept_graphql(&mounted.tree.files()[index], reply).await {
                    publisher.finish(Ok(data));
                } else if let Some(owner) = publisher.fallback() {
                    missed.push((index, owner));
                }
            }
            missed
        })
        .await?;
        Ok((missed, waiting))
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

    async fn store(&self, oid: Oid, data: Vec<u8>) -> Arc<[u8]> {
        let data: Arc<[u8]> = data.into();
        if let Some(disk) = &self.inner.disk {
            disk.put(oid, data.clone()).await;
        }
        self.cache().insert_verified(oid, data.clone());
        data
    }

    async fn load_from_disk(&self, file: &FileInfo) -> Option<Arc<[u8]>> {
        let disk = self.inner.disk.as_ref()?;
        let data: Arc<[u8]> = disk.get(file.oid).await?.into();
        if data.len() as u64 != file.len {
            return None;
        }
        self.cache().insert_verified(file.oid, data.clone());
        Some(data)
    }
}

/// Backpressure at dispatch keeps both live tasks and uncollected results bounded.
async fn run_limited<I, T, F>(
    items: Vec<I>,
    limit: usize,
    mut start: impl FnMut(I) -> F,
    mut collect: impl FnMut(T),
) -> GithubResult<()>
where
    F: Future<Output = GithubResult<T>> + Send + 'static,
    T: Send + 'static,
{
    let mut jobs = JoinSet::new();
    for item in items {
        if jobs.len() == limit {
            collect(jobs.join_next().await.unwrap().map_err(runtime::join_error)??);
        }
        jobs.spawn(start(item));
    }
    while let Some(result) = jobs.join_next().await {
        collect(result.map_err(runtime::join_error)??);
    }
    Ok(())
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
            return Err(GithubError::new(
                ErrorKind::NotADirectory,
                format!("{path} is a file"),
            ));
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
            Found::Dir(_) => Err(GithubError::new(
                ErrorKind::IsADirectory,
                format!("{path} is a directory"),
            )),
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

#[cfg(test)]
mod tests {
    use super::{GithubRepo, TreeBuilder, TreeEntry, run_limited};
    use crate::Oid;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    #[test]
    fn prefetch_ranges_visit_only_the_selected_files() {
        let repo = GithubRepo::builder("fixture", "basic").build_repo().unwrap();
        let mut tree = TreeBuilder::new();
        for path in ["z", "src/sub/file", "src/main", "a"] {
            tree.add(
                &repo.inner.config,
                "",
                &TreeEntry {
                    path: path.into(),
                    mode: "100644".into(),
                    kind: "blob".into(),
                    sha: Oid::for_blob(b"x"),
                    size: Some(1),
                },
                false,
            );
        }
        let tree = tree.finish();
        let selected = |path: &[&str]| tree.file_range(tree.lookup(path).unwrap());
        assert_eq!(selected(&[]), 0..4);
        assert_eq!(selected(&["src"]), 1..3);
        assert_eq!(selected(&["src", "sub"]), 2..3);
        assert_eq!(selected(&["src", "sub", "file"]), 2..3);
    }

    #[tokio::test]
    async fn dispatch_bounds_jobs_before_the_first_completion() {
        for limit in [1, 8] {
            let started = AtomicUsize::new(0);
            let release = Arc::new(Semaphore::new(0));
            let jobs = run_limited(
                (0..50_000).collect(),
                limit,
                |_| {
                    started.fetch_add(1, Ordering::Relaxed);
                    let release = release.clone();
                    async move {
                        let _permit = release.acquire().await.unwrap();
                        Ok(())
                    }
                },
                |_| {},
            );
            tokio::pin!(jobs);
            tokio::select! {
                biased;
                _ = &mut jobs => panic!("jobs completed before release"),
                _ = std::future::ready(()) => {}
            }
            assert_eq!(started.load(Ordering::Relaxed), limit);
        }
    }
}
