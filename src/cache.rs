use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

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
        let state = &mut *state;
        let entry = state.entries.get_mut(oid)?;
        state.recency.remove(&entry.tick);
        state.tick += 1;
        entry.tick = state.tick;
        state.recency.insert(entry.tick, *oid);
        Some(Arc::clone(&entry.data))
    }

    /// Reports whether a body is cached without touching its recency.
    pub fn contains(&self, oid: &Oid) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .contains_key(oid)
    }

    /// Caches a body, evicting least recently used entries to fit. A body
    /// larger than the whole cache is not kept.
    pub fn insert(&self, oid: Oid, data: Arc<[u8]>) -> GithubResult<()> {
        if Oid::for_blob(&data) != oid {
            return Err(GithubError::new(ErrorKind::Integrity, format!("cache entry does not match {oid}")));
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

/// Content-addressed blob files under one directory: `{dir}/{aa}/{rest}`.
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
    pub fn get(&self, oid: &Oid) -> Option<Vec<u8>> {
        let data = fs::read(self.path(oid)).ok()?;
        (Oid::for_blob(&data) == *oid).then_some(data)
    }

    /// Stores a verified body; failures only cost a later refetch.
    pub fn put(&self, oid: &Oid, data: &[u8]) {
        let path = self.path(oid);
        let Some(parent) = path.parent() else { return };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let temp = parent.join(format!(".{}.{}.tmp", oid.to_hex(), std::process::id()));
        let written = fs::File::create(&temp).and_then(|mut file| file.write_all(data));
        if written.is_err() || fs::rename(&temp, &path).is_err() {
            let _ = fs::remove_file(&temp);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::BlobCache;
    use crate::oid::Oid;

    fn blob(text: &str) -> (Oid, Arc<[u8]>) {
        (Oid::for_blob(text.as_bytes()), Arc::from(text.as_bytes()))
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
