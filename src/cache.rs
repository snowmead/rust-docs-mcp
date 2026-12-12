//! Versioned on-disk rustdoc JSON cache with atomic writes, per-crate locks,
//! and an in-memory LRU of parsed crates.

use crate::docs_rs::ResolvedCrate;
use crate::domain::{CrateName, CrateVersion, VersionSpec};
use crate::rustdoc::{self, Crate, RustdocError};
use crate::search::SearchIndex;
use etcetera::HomeDirError;
use etcetera::base_strategy::{BaseStrategy as _, choose_native_strategy};
use semver::Version;
use sha2::{Digest as _, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::future::Future;
use std::hash::Hash;
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::sync::{Mutex, OwnedMutexGuard};

/// Default number of parsed crates kept hot in memory.
pub const DEFAULT_LRU_CAPACITY: NonZeroUsize =
    NonZeroUsize::new(8).expect("default LRU capacity is non-zero");

/// Subdirectory version under the application cache root, kept distinct from
/// pre-1.0 `cache/` directories.
const CACHE_SCHEMA_DIR: &str = "v1";

/// Time-to-live for cached version resolutions (`latest` and semver ranges).
pub(crate) const VERSION_RESOLUTION_TTL: Duration = Duration::from_secs(300);

/// Interval between crates.io sparse-index checks for `latest` and semver ranges.
pub const INDEX_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

const INDEX_FILE: &str = "index";
const INDEX_OFFLINE_FILE: &str = "index-offline";

/// Errors produced by cache operations.
#[derive(Debug, Error)]
pub enum CacheError {
    /// Unable to determine the default OS cache directory.
    #[error("failed to locate cache directory: {0}")]
    CacheDirUnavailable(#[from] HomeDirError),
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
    /// A member or variant path segment failed single-component validation.
    #[error("invalid {kind} `{value}`: must be a single normal path component")]
    InvalidPathSegment {
        /// Segment role (`"member"` or `"variant"`).
        kind: &'static str,
        /// Rejected raw input.
        value: String,
    },
}

/// Returns `true` if `raw` is exactly one [`std::path::Component::Normal`] segment.
fn is_single_normal_component(raw: &str) -> bool {
    if raw.is_empty() || raw.contains(['\0', '/', '\\']) {
        return false;
    }
    let mut comps = Path::new(raw).components();
    matches!(comps.next(), Some(std::path::Component::Normal(_))) && comps.next().is_none()
}

fn validate_segment<'a>(kind: &'static str, raw: &'a str) -> Result<&'a str, CacheError> {
    if !is_single_normal_component(raw) {
        return Err(CacheError::InvalidPathSegment {
            kind,
            value: raw.to_owned(),
        });
    }
    Ok(raw)
}

/// Validates a workspace member name as a single normal path component.
///
/// # Errors
///
/// Returns [`CacheError::InvalidPathSegment`] if `raw` is empty, absolute, or contains traversal.
pub(crate) fn validate_member_name(raw: &str) -> Result<&str, CacheError> {
    validate_segment("member", raw)
}

/// Returns the default versioned cache directory (`<native_cache>/rust-docs-mcp/v1`).
///
/// # Errors
///
/// Returns [`CacheError::CacheDirUnavailable`] if the platform home/cache directory
/// cannot be determined.
pub fn default_cache_dir() -> Result<PathBuf, CacheError> {
    let strategy = choose_native_strategy()?;
    Ok(strategy
        .cache_dir()
        .join("rust-docs-mcp")
        .join(CACHE_SCHEMA_DIR))
}

/// On-disk cache namespace separating crates.io registry, Git, and local Path entries.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CacheSlot {
    /// Crates.io registry entry at `crates/<name>/<version>/`.
    Registry {
        /// Validated crate name.
        name: CrateName,
        /// Concrete registry version.
        version: CrateVersion,
    },
    /// Git repository entry at `git/<url-hash>/<commit>/`.
    Git {
        /// Short SHA-256 hex digest of the repository URL.
        url_hash: String,
        /// Short commit hash.
        commit: String,
    },
    /// Local filesystem entry at `path/<canonical-path-hash>/`.
    Path {
        /// Short SHA-256 hex digest of the canonical source path.
        path_hash: String,
    },
}

impl CacheSlot {
    /// Builds a [`Self::Registry`] slot.
    pub fn registry(name: CrateName, version: CrateVersion) -> Self {
        Self::Registry { name, version }
    }

    /// Builds a [`Self::Git`] slot from a validated repository URL and commit hash.
    pub fn git(url: &str, commit: String) -> Self {
        Self::Git {
            url_hash: short_sha256_hex(url.as_bytes(), 16),
            commit,
        }
    }

    /// Builds a [`Self::Path`] slot from a canonical local directory path.
    pub fn path(canonical_path: &Path) -> Self {
        Self::Path {
            path_hash: short_sha256_hex(canonical_path.as_os_str().as_encoded_bytes(), 16),
        }
    }

    /// Returns `true` when this slot is a crates.io registry crate.
    pub(crate) fn is_registry(&self) -> bool {
        matches!(
            self,
            Self::Registry {
                name: _,
                version: _
            }
        )
    }

    /// Returns the on-disk directory for this slot under `root`.
    pub(crate) fn dir(&self, root: &Path) -> PathBuf {
        match self {
            Self::Registry { name, version } => root
                .join("crates")
                .join(name.as_str())
                .join(version.to_string()),
            Self::Git { url_hash, commit } => root.join("git").join(url_hash).join(commit),
            Self::Path { path_hash } => root.join("path").join(path_hash),
        }
    }

    fn lock_tag(&self) -> String {
        match self {
            Self::Registry { name, version } => format!("r\0{}\0{version}", name.as_str()),
            Self::Git { url_hash, commit } => format!("g\0{url_hash}\0{commit}"),
            Self::Path { path_hash } => format!("p\0{path_hash}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    slot: CacheSlot,
    member: Option<String>,
    variant: Option<String>,
}

impl CacheKey {
    fn new(
        slot: CacheSlot,
        member: Option<&str>,
        variant: Option<&str>,
    ) -> Result<Self, CacheError> {
        let member = member
            .map(|m| validate_member_name(m).map(str::to_owned))
            .transpose()?;
        let variant = variant
            .map(|v| validate_segment("variant", v).map(str::to_owned))
            .transpose()?;
        Ok(Self {
            slot,
            member,
            variant,
        })
    }

    fn lock_tag(&self) -> String {
        format!(
            "{}\0{}\0{}",
            self.slot.lock_tag(),
            self.member.as_deref().unwrap_or(""),
            self.variant.as_deref().unwrap_or("")
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VersionCacheKey {
    normalized_name: String,
    spec: VersionSpec,
    docs: CachedDocs,
}

/// The cached docs that make a registry version count as cached.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum CachedDocs {
    /// The automatic `docs.json`, which `cache_crate` and the Source resource use.
    Automatic,
    /// What a read with omitted feature options loads; see [`ReadableDocs`].
    Readable,
    /// One explicit feature variant key.
    Variant(String),
    /// Automatic docs or any feature variant, even when a read must pick between several.
    Any,
}

/// The docs that a read with omitted feature options loads from a slot or member directory.
pub(crate) enum ReadableDocs {
    /// The automatic `docs.json`.
    Automatic,
    /// The only cached feature variant, when no automatic `docs.json` exists.
    Variant(String),
    /// Several cached feature variants and no automatic `docs.json`.
    Ambiguous(Vec<String>),
    /// No cached docs.
    Missing,
}

#[derive(Clone)]
struct CachedVersion {
    resolved: ResolvedCrate,
    expires_at: Instant,
}

/// Parsed rustdoc [`Crate`] paired with a lazily built [`SearchIndex`].
pub struct Docs {
    krate: Crate,
    search: OnceLock<SearchIndex>,
}

impl Docs {
    fn new(krate: Crate) -> Self {
        Self {
            krate,
            search: OnceLock::new(),
        }
    }

    /// Returns the cached [`SearchIndex`] for this crate, building it once on first use.
    ///
    /// Callers must pass the same `name` on every call: the first call builds the index and
    /// later names are ignored. The name only labels a root module that has no name.
    pub fn search_index(&self, name: &CrateName) -> &SearchIndex {
        self.search
            .get_or_init(|| SearchIndex::build(&self.krate, name))
    }
}

impl std::fmt::Debug for Docs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Docs")
            .field("format_version", &self.krate.format_version)
            .finish_non_exhaustive()
    }
}

impl Deref for Docs {
    type Target = Crate;

    fn deref(&self) -> &Self::Target {
        &self.krate
    }
}

struct LruEntry {
    key: CacheKey,
    krate: Arc<Docs>,
}

struct LruCache {
    capacity: NonZeroUsize,
    entries: VecDeque<LruEntry>,
}

impl LruCache {
    fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            entries: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<Arc<Docs>> {
        let pos = self.entries.iter().position(|entry| entry.key == *key)?;
        let entry = self.entries.remove(pos)?;
        let krate = Arc::clone(&entry.krate);
        self.entries.push_back(entry);
        Some(krate)
    }

    fn insert(&mut self, key: CacheKey, krate: Arc<Docs>) {
        if let Some(pos) = self.entries.iter().position(|entry| entry.key == key) {
            self.entries.remove(pos);
        } else if self.entries.len() >= self.capacity.get() {
            self.entries.pop_front();
        }
        self.entries.push_back(LruEntry { key, krate });
    }
}

type KeyedLocks<K> = Arc<StdMutex<HashMap<K, Weak<Mutex<()>>>>>;

struct KeyedGuard<K: Eq + Hash> {
    guard: Option<OwnedMutexGuard<()>>,
    key: K,
    locks: KeyedLocks<K>,
}

impl<K: Eq + Hash> Drop for KeyedGuard<K> {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&self.key).is_some_and(|w| w.strong_count() == 0) {
            map.remove(&self.key);
        }
    }
}

fn slot_mutex<K: Eq + Hash + Clone>(locks: &KeyedLocks<K>, key: &K) -> Arc<Mutex<()>> {
    let mut map = locks.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, weak| weak.strong_count() > 0);
    map.get(key).and_then(Weak::upgrade).unwrap_or_else(|| {
        let lock = Arc::new(Mutex::new(()));
        map.insert(key.clone(), Arc::downgrade(&lock));
        lock
    })
}

async fn keyed_lock<K: Eq + Hash + Clone>(locks: &KeyedLocks<K>, key: K) -> KeyedGuard<K> {
    let guard = Some(slot_mutex(locks, &key).lock_owned().await);
    KeyedGuard {
        guard,
        key,
        locks: Arc::clone(locks),
    }
}

fn try_keyed_lock<K: Eq + Hash + Clone>(locks: &KeyedLocks<K>, key: K) -> Option<KeyedGuard<K>> {
    let guard = Some(slot_mutex(locks, &key).try_lock_owned().ok()?);
    Some(KeyedGuard {
        guard,
        key,
        locks: Arc::clone(locks),
    })
}

/// Exclusive in-process and cross-process file lock for a [`CacheSlot`].
pub(crate) struct SlotLock {
    // Field order keeps drop order: file lock, then in-process mutex, then map entry.
    _file: File,
    _guard: KeyedGuard<CacheSlot>,
}

/// Disk-backed and memory-cached store of parsed rustdoc [`Docs`].
pub struct DocsCache {
    root: PathBuf,
    lru: Mutex<LruCache>,
    locks: KeyedLocks<CacheKey>,
    slot_locks: KeyedLocks<CacheSlot>,
    versions: StdMutex<HashMap<VersionCacheKey, CachedVersion>>,
}

impl DocsCache {
    /// Creates a cache rooted at `root` with the given in-memory LRU capacity.
    pub fn new(root: PathBuf, lru_capacity: NonZeroUsize) -> Self {
        Self {
            root,
            lru: Mutex::new(LruCache::new(lru_capacity)),
            locks: Arc::new(StdMutex::new(HashMap::new())),
            slot_locks: Arc::new(StdMutex::new(HashMap::new())),
            versions: StdMutex::new(HashMap::new()),
        }
    }

    /// Returns the root directory of this on-disk cache.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the on-disk directory for any [`CacheSlot`].
    pub fn slot_dir(&self, slot: &CacheSlot) -> PathBuf {
        slot.dir(&self.root)
    }

    /// Returns the on-disk path for a registry crate version's default `docs.json`.
    pub fn crate_json_path(&self, name: &CrateName, version: &CrateVersion) -> PathBuf {
        self.slot_variant_json_path(
            &CacheSlot::registry(name.clone(), version.clone()),
            None,
            None,
        )
    }

    /// Returns the on-disk path for a [`CacheSlot`]'s `docs.json` for an optional
    /// workspace member and feature variant fingerprint.
    pub fn slot_variant_json_path(
        &self,
        slot: &CacheSlot,
        member: Option<&str>,
        variant: Option<&str>,
    ) -> PathBuf {
        let mut dir = self.slot_dir(slot);
        if let Some(member) = member {
            dir = dir.join("members").join(member);
        }
        if let Some(variant) = variant {
            dir = dir.join("variants").join(variant);
        }
        dir.join("docs.json")
    }

    /// Resolves `(name, spec)` to a canonical [`ResolvedCrate`] from the in-memory TTL
    /// cache or on-disk cache first, calling `resolve_remote` only on a cache miss.
    ///
    /// # Errors
    ///
    /// Returns any error produced by `resolve_remote` or a blocking worker task failure.
    pub async fn resolve_crate<E, F, Fut>(
        &self,
        name: &CrateName,
        spec: &VersionSpec,
        resolve_remote: F,
    ) -> Result<ResolvedCrate, E>
    where
        E: From<CacheError>,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<ResolvedCrate, E>>,
    {
        let docs = match spec {
            VersionSpec::Exact(_) => CachedDocs::Any,
            VersionSpec::Latest | VersionSpec::Req(_) => CachedDocs::Automatic,
        };
        self.resolve_crate_for(name, spec, docs, resolve_remote)
            .await
    }

    /// Resolves `(name, spec)` to a canonical [`ResolvedCrate`] for the requested [`CachedDocs`].
    pub(crate) async fn resolve_crate_for<E, F, Fut>(
        &self,
        name: &CrateName,
        spec: &VersionSpec,
        docs: CachedDocs,
        resolve_remote: F,
    ) -> Result<ResolvedCrate, E>
    where
        E: From<CacheError>,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<ResolvedCrate, E>>,
    {
        let cache_key = VersionCacheKey {
            normalized_name: name.normalized_key(),
            spec: spec.clone(),
            docs: docs.clone(),
        };
        {
            let now = Instant::now();
            let mut map = self.versions.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, entry| entry.expires_at > now);
            if let Some(entry) = map.get(&cache_key) {
                return Ok(entry.resolved.clone());
            }
        }
        let resolved = match self.find_cached_crate(name, spec, docs).await? {
            Some(local) => local,
            None => resolve_remote().await?,
        };
        let entry = CachedVersion {
            resolved: resolved.clone(),
            expires_at: Instant::now() + VERSION_RESOLUTION_TTL,
        };
        self.versions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cache_key, entry);
        Ok(resolved)
    }

    /// Returns a parsed [`Docs`] entry from memory, from disk, or by running `fetch`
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
    ) -> Result<Arc<Docs>, E>
    where
        E: From<CacheError>,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>, E>>,
    {
        self.get_or_load_slot(
            &CacheSlot::registry(name.clone(), version.clone()),
            None,
            None,
            false,
            fetch,
        )
        .await
    }

    /// Returns a cached [`Docs`] entry for `(slot, member, variant)` without fetching.
    pub(crate) async fn get_cached_slot(
        &self,
        slot: &CacheSlot,
        member: Option<&str>,
        variant: Option<&str>,
    ) -> Option<Arc<Docs>> {
        let key = CacheKey::new(slot.clone(), member, variant).ok()?;
        self.read_cached_or_lru(&key, &self.slot_variant_json_path(slot, member, variant))
            .await
            .ok()
            .flatten()
    }

    /// Slot-, member-, and variant-aware version of [`Self::get_or_load`].
    ///
    /// # Errors
    ///
    /// Returns any error produced by `fetch`, cache I/O, or rustdoc JSON parsing.
    pub async fn get_or_load_slot<E, F, Fut>(
        &self,
        slot: &CacheSlot,
        member: Option<&str>,
        variant: Option<&str>,
        force: bool,
        fetch: F,
    ) -> Result<Arc<Docs>, E>
    where
        E: From<CacheError>,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>, E>>,
    {
        let key = CacheKey::new(slot.clone(), member, variant)?;
        if !force && let Some(hit) = self.lru.lock().await.get(&key) {
            return Ok(hit);
        }
        let _in_proc_guard = keyed_lock(&self.locks, key.clone()).await;
        let json_path = self.slot_variant_json_path(slot, member, variant);
        if !force && let Some(hit) = self.read_cached_or_lru(&key, &json_path).await? {
            return Ok(hit);
        }
        let _file_lock = acquire_file_lock(self.lock_file("", &key.lock_tag())).await?;
        if !force && let Some(hit) = self.read_cached_or_lru(&key, &json_path).await? {
            return Ok(hit);
        }
        let parsed = decode_parse_and_store(json_path, fetch().await?).await?;
        let krate = Arc::new(Docs::new(parsed));
        self.lru.lock().await.insert(key, Arc::clone(&krate));
        Ok(krate)
    }

    async fn read_cached_or_lru(
        &self,
        key: &CacheKey,
        json_path: &Path,
    ) -> Result<Option<Arc<Docs>>, CacheError> {
        if let Some(hit) = self.lru.lock().await.get(key) {
            return Ok(Some(hit));
        }
        let Some(parsed) = read_cached_crate(json_path.to_path_buf()).await? else {
            return Ok(None);
        };
        let krate = Arc::new(Docs::new(parsed));
        self.lru
            .lock()
            .await
            .insert(key.clone(), Arc::clone(&krate));
        Ok(Some(krate))
    }

    /// Evicts in-memory parsed crates and version resolutions for a registry crate.
    pub async fn evict(&self, name: &CrateName, version: Option<&CrateVersion>) {
        self.lru
            .lock()
            .await
            .entries
            .retain(|entry| match &entry.key.slot {
                CacheSlot::Registry {
                    name: entry_name,
                    version: entry_ver,
                } => !entry_name.same_package(name) || version.is_some_and(|ver| entry_ver != ver),
                CacheSlot::Git {
                    url_hash: _,
                    commit: _,
                }
                | CacheSlot::Path { path_hash: _ } => true,
            });
        let norm = name.normalized_key();
        self.versions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key, _| key.normalized_name != norm);
    }

    /// Evicts all in-memory parsed crates belonging to `slot`.
    pub async fn evict_slot(&self, slot: &CacheSlot) {
        self.lru
            .lock()
            .await
            .entries
            .retain(|entry| entry.key.slot != *slot);
    }

    /// Acquires the exclusive in-process and cross-process file lock for `slot`.
    ///
    /// Used to serialize source staging, local builds, and cache removals for a slot.
    pub(crate) async fn lock_slot(&self, slot: &CacheSlot) -> Result<SlotLock, CacheError> {
        let _guard = keyed_lock(&self.slot_locks, slot.clone()).await;
        let _file = acquire_file_lock(self.lock_file("slot-", &slot.lock_tag())).await?;
        Ok(SlotLock { _file, _guard })
    }

    /// Tries to acquire the exclusive lock for `slot` without waiting; returns `Ok(None)` if busy.
    pub(crate) async fn try_lock_slot(
        &self,
        s: &CacheSlot,
    ) -> Result<Option<SlotLock>, CacheError> {
        let Some(_guard) = try_keyed_lock(&self.slot_locks, s.clone()) else {
            return Ok(None);
        };
        let path = self.lock_file("slot-", &s.lock_tag());
        let file = tokio::task::spawn_blocking(move || {
            let file = open_lock_file(&path)?;
            match file.try_lock() {
                Ok(()) => Ok(Some(file)),
                Err(TryLockError::WouldBlock) => Ok(None),
                Err(TryLockError::Error(err)) => Err(io_err(&path)(err)),
            }
        })
        .await??;
        Ok(file.map(|_file| SlotLock { _file, _guard }))
    }

    fn lock_file(&self, prefix: &str, tag: &str) -> PathBuf {
        self.root.join("locks").join(format!(
            "{prefix}{}.lock",
            short_sha256_hex(tag.as_bytes(), 16)
        ))
    }

    /// Returns the cached crate name and version matching `(name, spec)` whose slot holds `docs`.
    pub(crate) async fn find_cached_crate(
        &self,
        name: &CrateName,
        spec: &VersionSpec,
        docs: CachedDocs,
    ) -> Result<Option<ResolvedCrate>, CacheError> {
        if let VersionSpec::Exact(ver) = spec {
            let version = CrateVersion::new(ver.clone());
            let variant = match &docs {
                CachedDocs::Variant(key) => Some(key.as_str()),
                CachedDocs::Automatic | CachedDocs::Readable | CachedDocs::Any => None,
            };
            let slot = CacheSlot::registry(name.clone(), version.clone());
            if let Ok(key) = CacheKey::new(slot, None, variant)
                && self.lru.lock().await.get(&key).is_some()
            {
                return Ok(Some(ResolvedCrate {
                    name: name.clone(),
                    version,
                }));
            }
        }
        let root = self.root.clone();
        let name_c = name.clone();
        let spec_c = spec.clone();
        tokio::task::spawn_blocking(move || {
            let dir_name = find_package_cache_dir(&root, &name_c)?;
            let version = match &spec_c {
                VersionSpec::Exact(ver) => {
                    let exact = CrateVersion::new(ver.clone());
                    let dir = CacheSlot::registry(dir_name.clone(), exact.clone()).dir(&root);
                    docs.is_cached_in(&dir).then_some(exact)?
                }
                VersionSpec::Latest | VersionSpec::Req(_) => {
                    let versions: Vec<Version> =
                        fs::read_dir(root.join("crates").join(dir_name.as_str()))
                            .ok()?
                            .filter_map(Result::ok)
                            .filter(|e| docs.is_cached_in(&e.path()))
                            .filter_map(|e| e.file_name().into_string().ok())
                            .filter_map(|raw| Version::parse(&raw).ok())
                            .collect();
                    spec_c.select(&versions)?
                }
            };
            Some(ResolvedCrate {
                name: dir_name,
                version,
            })
        })
        .await
        .map_err(CacheError::from)
    }

    /// Returns the fresh stored sparse-index body for `dir` if at least one entry parses.
    pub(crate) async fn stored_index(&self, dir: &CrateName, interval: Duration) -> Option<String> {
        let path = self.root.join("crates").join(dir.as_str()).join(INDEX_FILE);
        tokio::task::spawn_blocking(move || {
            marker_remaining_ttl(&path, interval)?;
            let body = fs::read_to_string(&path).ok()?;
            crate::docs_rs::has_valid_index_entry(&body).then_some(body)
        })
        .await
        .ok()?
    }

    /// Atomically writes the sparse-index body under `crates/<dir>/index`.
    pub(crate) async fn store_index(&self, dir: &CrateName, body: &str) {
        let path = self.root.join("crates").join(dir.as_str()).join(INDEX_FILE);
        let bytes = body.as_bytes().to_vec();
        if let Ok(Err(err)) = tokio::task::spawn_blocking(move || write_atomic(&path, &bytes)).await
        {
            tracing::debug!("store {INDEX_FILE} for {dir}: {err}");
        }
    }

    /// Returns `true` when the cache-wide offline marker is still within `ttl`.
    pub(crate) fn is_offline(&self, ttl: Duration) -> bool {
        marker_remaining_ttl(&self.root.join(INDEX_OFFLINE_FILE), ttl).is_some()
    }

    /// Writes the cache-wide offline marker.
    pub(crate) async fn mark_offline(&self) {
        let path = self.root.join(INDEX_OFFLINE_FILE);
        if let Ok(Err(err)) = tokio::task::spawn_blocking(move || write_atomic(&path, &[])).await {
            tracing::debug!("write {INDEX_OFFLINE_FILE}: {err}");
        }
    }
}

/// Returns the remaining lifetime of `path` within `ttl`, or `None` if missing or expired.
pub(crate) fn marker_remaining_ttl(path: &Path, ttl: Duration) -> Option<Duration> {
    let elapsed = fs::metadata(path).ok()?.modified().ok()?.elapsed().ok()?;
    ttl.checked_sub(elapsed).filter(|rem| !rem.is_zero())
}

/// Removes a registry crate directory (and its stored `index`) when no versions remain inside.
pub(crate) fn remove_empty_crate_dir_sync(dir: &Path) {
    let Ok(mut entries) = fs::read_dir(dir) else {
        return;
    };
    let only_index = entries.all(|e| {
        e.is_ok_and(|e| e.file_name() == INDEX_FILE && e.file_type().is_ok_and(|ft| ft.is_file()))
    });
    if only_index {
        let _ = fs::remove_file(dir.join(INDEX_FILE));
        let _ = fs::remove_dir(dir);
    }
}

/// Scans `root/crates/` once and returns the on-disk directory name matching `name`
/// modulo ASCII case and `-`/`_`.
pub(crate) fn find_package_cache_dir(root: &Path, name: &CrateName) -> Option<CrateName> {
    let entries = fs::read_dir(root.join("crates")).ok()?;
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|raw| raw.parse::<CrateName>().ok())
        .find(|cand| cand.same_package(name))
}

impl CachedDocs {
    /// Returns `true` when the slot or member directory `dir` holds these docs.
    pub(crate) fn is_cached_in(&self, dir: &Path) -> bool {
        match self {
            Self::Automatic => dir.join("docs.json").is_file(),
            Self::Readable => match ReadableDocs::in_dir(dir) {
                ReadableDocs::Automatic | ReadableDocs::Variant(_) => true,
                ReadableDocs::Ambiguous(_) | ReadableDocs::Missing => false,
            },
            Self::Variant(key) => dir.join("variants").join(key).join("docs.json").is_file(),
            Self::Any => match ReadableDocs::in_dir(dir) {
                ReadableDocs::Automatic | ReadableDocs::Variant(_) | ReadableDocs::Ambiguous(_) => {
                    true
                }
                ReadableDocs::Missing => false,
            },
        }
    }
}

impl ReadableDocs {
    /// Classifies the cached docs in `dir`.
    pub(crate) fn in_dir(dir: &Path) -> Self {
        if dir.join("docs.json").is_file() {
            return Self::Automatic;
        }
        let mut keys = cached_variants_in(dir);
        if keys.len() > 1 {
            return Self::Ambiguous(keys);
        }
        keys.pop().map_or(Self::Missing, Self::Variant)
    }
}

/// Lists sorted cached feature variant keys under `dir/variants/` that contain `docs.json`.
fn cached_variants_in(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir.join("variants")) else {
        return Vec::new();
    };
    let mut keys: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().join("docs.json").is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    keys.sort();
    keys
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
    fs::create_dir_all(parent).map_err(io_err(parent))?;

    let mut tmp = NamedTempFile::new_in(parent).map_err(io_err(parent))?;
    let tmp_path = tmp.path().to_path_buf();
    tmp.write_all(bytes).map_err(io_err(&tmp_path))?;
    tmp.as_file().sync_all().map_err(io_err(&tmp_path))?;
    tmp.persist(dest).map_err(|err| io_err(dest)(err.error))?;
    Ok(())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(crate) fn short_sha256_hex(bytes: &[u8], byte_len: usize) -> String {
    let digest = Sha256::digest(bytes);
    hex(&digest[..byte_len.min(digest.len())])
}

pub(crate) fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> CacheError + '_ {
    move |source| CacheError::Io {
        path: path.to_path_buf(),
        source,
    }
}

async fn read_cached_crate(path: PathBuf) -> Result<Option<Crate>, CacheError> {
    tokio::task::spawn_blocking(move || match fs::read(&path) {
        Ok(bytes) => Ok(rustdoc::parse_bytes(&bytes).ok()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_err(&path)(source)),
    })
    .await?
}

fn open_lock_file(path: &Path) -> Result<File, CacheError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_err(parent))?;
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    opts.open(path).map_err(io_err(path))
}

async fn acquire_file_lock(path: PathBuf) -> Result<File, CacheError> {
    tokio::task::spawn_blocking(move || {
        let file = open_lock_file(&path)?;
        file.lock().map_err(io_err(&path))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &[u8] = br#"{"root":0,"format_version":61,"index":{"0":{"id":0,"name":"demo","inner":{"module":{"items":[]}}}},"paths":{}}"#;

    fn demo() -> (CrateName, CrateVersion) {
        (
            "demo".parse().unwrap(),
            CrateVersion::new("0.1.0".parse().unwrap()),
        )
    }

    #[tokio::test]
    async fn locks_map_drops_unused_entries_after_load_and_error() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
        let (name, version) = demo();

        cache
            .get_or_load::<CacheError, _, _>(&name, &version, || async { Ok(MINIMAL.to_vec()) })
            .await
            .unwrap();
        assert!(cache.locks.lock().unwrap().is_empty());

        let other = CrateVersion::new("0.2.0".parse().unwrap());
        let err = cache
            .get_or_load::<CacheError, _, _>(&name, &other, || async {
                Err(CacheError::Io {
                    path: PathBuf::from("boom"),
                    source: std::io::Error::other("fetch failed"),
                })
            })
            .await;
        assert!(err.is_err());
        assert!(cache.locks.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn slot_lock_excludes_holders_drops_entries_and_keeps_lock_file_names() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache = Arc::new(DocsCache::new(
            dir.path().to_path_buf(),
            DEFAULT_LRU_CAPACITY,
        ));
        let (name, version) = demo();
        let slot = CacheSlot::registry(name.clone(), version.clone());

        let held = cache.lock_slot(&slot).await.unwrap();
        let mut contender = tokio::spawn({
            let (cache, slot) = (Arc::clone(&cache), slot.clone());
            async move { cache.lock_slot(&slot).await.map(drop) }
        });
        // Paused time advances only when every task is idle, so the contender is blocked.
        let blocked = tokio::time::timeout(Duration::from_secs(60), &mut contender).await;
        assert!(blocked.is_err());
        drop(held);
        contender.await.unwrap().unwrap();
        assert!(cache.slot_locks.lock().unwrap().is_empty());

        // Other processes, including older binaries, lock the same file names.
        cache
            .get_or_load::<CacheError, _, _>(&name, &version, || async { Ok(MINIMAL.to_vec()) })
            .await
            .unwrap();
        for file in [
            "slot-ab7bda60c774d5eeeec681a7827752e0.lock",
            "0eefc232493c42d0643334e062322d46.lock",
        ] {
            assert!(dir.path().join("locks").join(file).is_file(), "{file}");
        }
    }

    #[tokio::test]
    async fn lru_hits_share_docs_and_their_search_index() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
        let (name, version) = demo();
        let load = || {
            cache
                .get_or_load::<CacheError, _, _>(&name, &version, || async { Ok(MINIMAL.to_vec()) })
        };

        let first = load().await.unwrap();
        let second = load().await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(std::ptr::eq(
            first.search_index(&name),
            second.search_index(&name)
        ));
    }

    #[tokio::test]
    async fn cache_key_rejects_bad_member_and_variant_segments() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
        let (name, version) = demo();
        let slot = CacheSlot::registry(name, version);
        // Seed default docs so an unchecked `members/..` or `variants/..` would resolve to them.
        let slot_dir = cache.slot_dir(&slot);
        fs::create_dir_all(slot_dir.join("members")).unwrap();
        fs::create_dir_all(slot_dir.join("variants")).unwrap();
        write_atomic(&slot_dir.join("docs.json"), MINIMAL).unwrap();
        assert!(cache.get_cached_slot(&slot, None, None).await.is_some());

        for bad in ["..", "a/b", "", "/x"] {
            for (member, variant, want) in
                [(Some(bad), None, "member"), (None, Some(bad), "variant")]
            {
                let err = cache
                    .get_or_load_slot::<CacheError, _, _>(&slot, member, variant, false, || async {
                        Ok(MINIMAL.to_vec())
                    })
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err, CacheError::InvalidPathSegment { kind, value: _ } if kind == want),
                    "{want} `{bad}`: {err}"
                );
                assert!(
                    cache
                        .get_cached_slot(&slot, member, variant)
                        .await
                        .is_none(),
                    "{want} `{bad}`"
                );
            }
        }
    }
}
