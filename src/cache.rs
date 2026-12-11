//! Versioned on-disk rustdoc JSON cache with atomic writes, per-crate locks,
//! and an in-memory LRU of parsed crates.

use crate::domain::{CrateName, CrateVersion};
use crate::rustdoc::{self, Crate, RustdocError};
use etcetera::{BaseStrategy as _, choose_base_strategy};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;
use tokio::sync::Mutex;

/// Default number of parsed crates kept hot in memory.
const DEFAULT_LRU_CAPACITY: usize = 8;

/// Subdirectory version under the application cache root, kept distinct from
/// pre-1.0 `cache/` directories.
const CACHE_SCHEMA_DIR: &str = "v1";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Errors produced by cache operations.
#[derive(Debug, Error)]
pub enum CacheError {
    /// Unable to determine the default OS cache directory.
    #[error("failed to locate cache directory: {0}")]
    CacheDirUnavailable(String),
    /// Filesystem I/O failure.
    #[error("cache I/O error at `{path}`: {source}")]
    Io {
        /// Path involved in the failed operation.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// Blocking worker task panicked or was cancelled.
    #[error("cache background task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
    /// Cached or fetched rustdoc JSON failed to decode or parse.
    #[error(transparent)]
    Rustdoc(#[from] RustdocError),
}

/// Returns the default versioned cache directory (`<base_cache>/rust-docs-mcp/v1`).
///
/// # Errors
///
/// Returns [`CacheError::CacheDirUnavailable`] if the platform home/cache directory
/// cannot be determined.
pub fn default_cache_dir() -> Result<PathBuf, CacheError> {
    let strategy =
        choose_base_strategy().map_err(|err| CacheError::CacheDirUnavailable(err.to_string()))?;
    Ok(strategy
        .cache_dir()
        .join("rust-docs-mcp")
        .join(CACHE_SCHEMA_DIR))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    crate_name: CrateName,
    version: CrateVersion,
}

struct LruEntry {
    key: CacheKey,
    krate: Arc<Crate>,
}

struct LruCache {
    capacity: usize,
    entries: VecDeque<LruEntry>,
}

impl LruCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<Arc<Crate>> {
        let pos = self.entries.iter().position(|entry| entry.key == *key)?;
        let entry = self.entries.remove(pos)?;
        let krate = Arc::clone(&entry.krate);
        self.entries.push_back(entry);
        Some(krate)
    }

    fn insert(&mut self, key: CacheKey, krate: Arc<Crate>) {
        if let Some(pos) = self.entries.iter().position(|entry| entry.key == key) {
            self.entries.remove(pos);
        } else if self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(LruEntry { key, krate });
    }
}

/// Disk-backed and memory-cached store of parsed rustdoc [`Crate`] documents.
pub struct DocsCache {
    root: PathBuf,
    lru: Mutex<LruCache>,
    locks: Mutex<HashMap<CacheKey, Arc<Mutex<()>>>>,
}

impl DocsCache {
    /// Creates a cache rooted at `root` with the default in-memory LRU capacity.
    pub fn new(root: PathBuf) -> Self {
        Self::with_capacity(root, DEFAULT_LRU_CAPACITY)
    }

    /// Creates a cache rooted at `root` with an explicit in-memory LRU capacity.
    pub fn with_capacity(root: PathBuf, lru_capacity: usize) -> Self {
        Self {
            root,
            lru: Mutex::new(LruCache::new(lru_capacity)),
            locks: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the on-disk path for a crate version's `docs.json`.
    pub fn crate_json_path(&self, name: &CrateName, version: &CrateVersion) -> PathBuf {
        self.root
            .join("crates")
            .join(name.as_str())
            .join(version.to_string())
            .join("docs.json")
    }

    /// Returns a parsed [`Crate`] from memory, from disk, or by running `fetch`
    /// under a per-crate lock and atomically persisting the decoded JSON to disk.
    ///
    /// # Errors
    ///
    /// Returns any error produced by `fetch`, cache I/O, or rustdoc JSON parsing.
    pub async fn get_or_load<E, F, Fut>(
        &self,
        name: &CrateName,
        version: &CrateVersion,
        fetch: F,
    ) -> Result<Arc<Crate>, E>
    where
        E: From<CacheError>,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>, E>>,
    {
        let key = CacheKey {
            crate_name: name.clone(),
            version: version.clone(),
        };

        if let Some(hit) = self.lru.lock().await.get(&key) {
            return Ok(hit);
        }

        let crate_lock = self.crate_mutex(&key).await;
        let _in_proc_guard = crate_lock.lock().await;

        if let Some(hit) = self.lru.lock().await.get(&key) {
            return Ok(hit);
        }

        let json_path = self.crate_json_path(name, version);
        if let Some(parsed) = read_cached_crate(json_path.clone()).await? {
            let krate = Arc::new(parsed);
            self.lru.lock().await.insert(key, Arc::clone(&krate));
            return Ok(krate);
        }

        let lock_path = self
            .root
            .join("locks")
            .join(format!("{}-{}.lock", name.as_str(), version));
        let _file_lock = acquire_file_lock(lock_path).await?;

        // Another process may have populated the cache while we waited for the lock.
        if let Some(parsed) = read_cached_crate(json_path.clone()).await? {
            let krate = Arc::new(parsed);
            self.lru.lock().await.insert(key, Arc::clone(&krate));
            return Ok(krate);
        }

        let raw_bytes = fetch().await?;
        let parsed = decode_parse_and_store(json_path, raw_bytes).await?;
        let krate = Arc::new(parsed);
        self.lru.lock().await.insert(key, Arc::clone(&krate));
        Ok(krate)
    }

    async fn crate_mutex(&self, key: &CacheKey) -> Arc<Mutex<()>> {
        let mut map = self.locks.lock().await;
        Arc::clone(
            map.entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }
}

/// Writes `bytes` to a sibling temporary file and renames it over `dest` so
/// readers never observe a half-written file.
///
/// # Errors
///
/// Returns [`CacheError::Io`] if creating parent directories, writing, syncing,
/// or renaming fails.
pub fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<(), CacheError> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| CacheError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let file_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let pid = std::process::id();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));

    let mut cleanup = TempFileCleanup {
        path: Some(tmp_path.clone()),
    };

    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|source| CacheError::Io {
                path: tmp_path.clone(),
                source,
            })?;
        file.write_all(bytes).map_err(|source| CacheError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| CacheError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }

    fs::rename(&tmp_path, dest).map_err(|source| CacheError::Io {
        path: dest.to_path_buf(),
        source,
    })?;
    cleanup.path = None;
    Ok(())
}

struct TempFileCleanup {
    path: Option<PathBuf>,
}

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

async fn read_cached_crate(path: PathBuf) -> Result<Option<Crate>, CacheError> {
    tokio::task::spawn_blocking(move || match fs::read(&path) {
        Ok(bytes) => rustdoc::parse_bytes(&bytes)
            .map(Some)
            .map_err(CacheError::from),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(CacheError::Io { path, source }),
    })
    .await?
}

async fn acquire_file_lock(path: PathBuf) -> Result<File, CacheError> {
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| CacheError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| CacheError::Io {
                path: path.clone(),
                source,
            })?;
        file.lock()
            .map_err(|source| CacheError::Io { path, source })?;
        Ok(file)
    })
    .await?
}

async fn decode_parse_and_store(path: PathBuf, raw_bytes: Vec<u8>) -> Result<Crate, CacheError> {
    tokio::task::spawn_blocking(move || {
        let json_bytes = rustdoc::decode_bytes(&raw_bytes)?;
        let parsed = rustdoc::parse_bytes(&json_bytes)?;
        write_atomic(&path, &json_bytes)?;
        Ok(parsed)
    })
    .await?
}
