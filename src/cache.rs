use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::watch;

use crate::{config::Config, runtime};

use crate::error::{ErrorKind, GithubError, GithubResult};
use crate::oid::Oid;

/// Byte-bounded LRU of blob bodies keyed by SHA. Share one across mounts with
/// [`crate::Builder::cache`]; blobs are immutable, so entries never go stale.
pub struct BlobCache {
    max_bytes: u64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    entries: HashMap<Oid, Entry>,
    loading: HashMap<Oid, Weak<Interest>>,
    recency: BTreeMap<u64, Oid>,
    tick: u64,
    bytes: u64,
}

struct Entry {
    data: Arc<[u8]>,
    tick: u64,
}

impl BlobCache {
    /// Creates a cache holding up to `max_bytes` of blob data.
    pub fn new(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            state: Mutex::new(State::default()),
        }
    }

    /// Returns the cached body and marks it recently used.
    pub fn get(&self, oid: &Oid) -> Option<Arc<[u8]>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.get(oid)
    }

    /// Reports whether a body is cached without touching its recency.
    pub fn contains(&self, oid: &Oid) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .contains_key(oid)
    }

    /// Take one snapshot so concurrent eviction cannot make two blobs
    /// appear resident together when there is only room for one.
    pub(crate) fn prefetch_report(
        &self,
        targets: &HashMap<Oid, (u64, bool)>,
        failed: u64,
    ) -> GithubResult<crate::PrefetchReport> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut report = crate::PrefetchReport {
            failed,
            ..Default::default()
        };
        for (oid, &(len, was_cached)) in targets {
            match state.entries.get(oid) {
                None => report.remaining += 1,
                Some(entry) if entry.data.len() as u64 != len => return Err(size_error(*oid)),
                Some(_) if !was_cached => {
                    report.files += 1;
                    report.bytes += len;
                }
                Some(_) => {}
            }
        }
        Ok(report)
    }

    /// Caches a body, evicting least recently used entries to fit. A body
    /// larger than the whole cache is not kept.
    pub fn insert(&self, oid: Oid, data: Arc<[u8]>) -> GithubResult<()> {
        if Oid::for_blob(&data) != oid {
            return Err(GithubError::new(
                ErrorKind::Integrity,
                format!("cache entry does not match {oid}"),
            ));
        }
        self.insert_verified(oid, data);
        Ok(())
    }

    pub(crate) fn insert_verified(&self, oid: Oid, data: Arc<[u8]>) {
        let len = data.len() as u64;
        if len > self.max_bytes {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = &mut *state;
        if let Some(old) = state.entries.remove(&oid) {
            state.recency.remove(&old.tick);
            state.bytes -= old.data.len() as u64;
        }
        while state.bytes + len > self.max_bytes {
            let Some((_, victim)) = state.recency.pop_first() else {
                break;
            };
            if let Some(evicted) = state.entries.remove(&victim) {
                state.bytes -= evicted.data.len() as u64;
            }
        }
        state.tick += 1;
        state.recency.insert(state.tick, oid);
        state.entries.insert(
            oid,
            Entry {
                data,
                tick: state.tick,
            },
        );
        state.bytes += len;
    }

    /// Bytes currently cached.
    pub fn bytes(&self) -> u64 {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).bytes
    }

    /// Number of cached blobs.
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len()
    }

    /// Reports whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub(crate) fn size_error(oid: Oid) -> GithubError {
    GithubError::new(
        ErrorKind::InvalidResponse,
        format!("conflicting sizes for blob {oid}"),
    )
}

impl State {
    fn get(&mut self, oid: &Oid) -> Option<Arc<[u8]>> {
        let entry = self.entries.get_mut(oid)?;
        self.recency.remove(&entry.tick);
        self.tick += 1;
        entry.tick = self.tick;
        self.recency.insert(entry.tick, *oid);
        Some(Arc::clone(&entry.data))
    }
}

// A caller holds an interest in a specific SHA. Only callers keep these
// alive. A batch may have several interests sharing the same task.
type Body = Arc<[u8]>;
type Slot = Option<GithubResult<Body>>;

struct Interest {
    source: Weak<Config>,
    result: watch::Receiver<Slot>,
    task: Mutex<Option<Arc<runtime::AbortOnDrop>>>,
}

pub(crate) enum Claim {
    Hit(Body),
    Wait(Waiter),
    Owner(Owner),
}

pub(crate) struct Waiter(Arc<Interest>);

impl Waiter {
    /// None releases a speculative miss, or lets a different mount try its own source.
    pub async fn wait(self, source: &Arc<Config>) -> Option<GithubResult<Body>> {
        let mut rx = self.0.result.clone();
        let result = rx.wait_for(Option::is_some).await.ok()?.clone()?;
        if result.is_err() && !self.0.source.ptr_eq(&Arc::downgrade(source)) {
            return None;
        }
        Some(result)
    }
}

pub(crate) struct Owner {
    interest: Arc<Interest>,
    publisher: Publisher,
}

pub(crate) struct Publisher {
    cache: Arc<BlobCache>,
    pub oid: Oid,
    interest: Weak<Interest>,
    sender: watch::Sender<Slot>,
}

impl Drop for Publisher {
    fn drop(&mut self) {
        let mut state = self.cache.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state
            .loading
            .get(&self.oid)
            .is_some_and(|current| current.ptr_eq(&self.interest))
        {
            state.loading.remove(&self.oid);
        }
    }
}

impl Publisher {
    /// Retain the claim across the gap between GraphQL and REST dispatch.
    pub fn fallback(self) -> Option<Owner> {
        Some(Owner {
            interest: self.interest.upgrade()?,
            publisher: self,
        })
    }

    pub fn finish(self, result: GithubResult<Body>) {
        // Unregister before waking waiters, including those retrying a foreign error.
        let sender = self.sender.clone();
        drop(self);
        sender.send_replace(Some(result));
    }
}

impl Owner {
    /// Move only publishers onto the worker. Cancelling the initiating
    /// caller drops its interests, but joined readers keep the job alive.
    pub async fn run<T: Send + 'static, F: Future<Output = T> + Send + 'static>(
        owners: Vec<Self>,
        work: impl FnOnce(Vec<Publisher>) -> F,
    ) -> GithubResult<T> {
        let (interests, publishers): (Vec<_>, Vec<_>) =
            owners.into_iter().map(|o| (o.interest, o.publisher)).unzip();
        let job = runtime::runtime()?.spawn(work(publishers));
        let abort = Arc::new(runtime::AbortOnDrop(job.abort_handle()));
        for interest in &interests {
            *interest.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(abort.clone());
        }
        job.await.map_err(runtime::join_error)
    }
}

impl BlobCache {
    pub(crate) fn claim(self: &Arc<Self>, oid: Oid, source: &Arc<Config>) -> Claim {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(data) = state.get(&oid) {
            return Claim::Hit(data);
        }
        if let Some(existing) = state.loading.get(&oid).and_then(Weak::upgrade) {
            return Claim::Wait(Waiter(existing));
        }
        let (sender, result) = watch::channel(None);
        let interest = Arc::new(Interest {
            source: Arc::downgrade(source),
            result,
            task: Mutex::new(None),
        });
        let weak = Arc::downgrade(&interest);
        state.loading.insert(oid, weak.clone());
        Claim::Owner(Owner {
            interest,
            publisher: Publisher {
                cache: self.clone(),
                oid,
                interest: weak,
                sender,
            },
        })
    }
}

/// Content-addressed blob files under one directory: `{dir}/{aa}/{rest}`.
#[derive(Clone)]
pub(crate) struct DiskCache {
    dir: PathBuf,
}

impl DiskCache {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn path(&self, oid: &Oid) -> PathBuf {
        let hex = oid.to_hex();
        self.dir.join(&hex[..2]).join(&hex[2..])
    }

    /// Returns the stored body when it still hashes to `oid`.
    pub async fn get(&self, oid: Oid) -> Option<Vec<u8>> {
        let path = self.path(&oid);
        disk_job(move || {
            let data = fs::read(path).ok()?;
            (Oid::for_blob(&data) == oid).then_some(data)
        })
        .await
        .flatten()
    }

    /// Stores a verified body; failures only cost a later refetch.
    pub async fn put(&self, oid: Oid, data: Body) {
        let disk = self.clone();
        disk_job(move || disk.write(&oid, &data)).await;
    }

    fn write(&self, oid: &Oid, data: &[u8]) {
        let path = self.path(oid);
        let Some(parent) = path.parent() else { return };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        // Independent mounts may publish the same SHA to a shared directory.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".{}.{}.{id}.tmp", oid.to_hex(), std::process::id()));
        let written = fs::File::create(&temp).and_then(|mut file| file.write_all(data));
        if written.is_err() || fs::rename(&temp, &path).is_err() {
            let _ = fs::remove_file(&temp);
        }
    }
}

// The private runtime serves every mount. Keep blocking filesystem work
// off its network threads and bound it even across concurrent prefetches.
async fn disk_job<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    let permit = SLOTS.acquire().await.ok()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        run()
    })
    .await
    .ok()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::BlobCache;
    use crate::oid::Oid;

    fn blob(text: &str) -> (Oid, Arc<[u8]>) {
        (Oid::for_blob(text.as_bytes()), Arc::from(text.as_bytes()))
    }

    #[tokio::test]
    async fn slow_disk_jobs_leave_the_network_runtime_responsive() {
        use std::time::Duration;

        let runtime = crate::runtime::runtime().unwrap();
        let timeout = Duration::from_secs(3);
        let mut held = Vec::new();
        for _ in 0..2 {
            let (start, started) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let job = runtime.spawn(super::disk_job(move || {
                start.send(()).unwrap();
                released.recv_timeout(timeout).unwrap()
            }));
            tokio::time::timeout(timeout, started).await.unwrap().unwrap();
            held.push((release, job));
        }
        // Both network threads would be occupied if disk_job ran inline.
        tokio::time::timeout(timeout, runtime.spawn(async {}))
            .await
            .unwrap()
            .unwrap();
        for (release, job) in held {
            release.send(()).unwrap();
            job.await.unwrap().unwrap();
        }
    }

    #[test]
    fn evicts_least_recently_used() {
        let cache = BlobCache::new(10);
        let (a, a_data) = blob("aaaa");
        let (b, b_data) = blob("bbbb");
        let (c, c_data) = blob("cccc");
        cache.insert(a, a_data).unwrap();
        cache.insert(b, b_data).unwrap();
        assert!(cache.get(&a).is_some());
        cache.insert(c, c_data).unwrap();
        assert!(cache.contains(&a));
        assert!(!cache.contains(&b));
        assert!(cache.contains(&c));
        assert_eq!(cache.bytes(), 8);
    }

    #[test]
    fn skips_bodies_larger_than_the_cache() {
        let cache = BlobCache::new(3);
        let (a, a_data) = blob("aaaa");
        cache.insert(a, a_data).unwrap();
        assert!(cache.is_empty());
    }
}
