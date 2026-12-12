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
use std::fs::{self, File, OpenOptions};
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
const VERSION_RESOLUTION_TTL: Duration = Duration::from_secs(300);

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
    canonical_name: Option<CrateName>,
    version: CrateVersion,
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

    /// Promotes and returns the cached canonical name for a matching registry `(name, version, variant)`,
    /// preferring an exact name match over a `same_package` match in one pass.
    fn get_matching_registry(
        &mut self,
        name: &CrateName,
        version: &CrateVersion,
        variant: Option<&str>,
    ) -> Option<CrateName> {
        let mut fallback: Option<(usize, &CrateName)> = None;
        let mut exact: Option<(usize, &CrateName)> = None;
        for (idx, entry) in self.entries.iter().enumerate() {
            let CacheSlot::Registry {
                name: entry_name,
                version: entry_ver,
            } = &entry.key.slot
            else {
                continue;
            };
            if entry_ver != version
                || entry.key.member.is_some()
                || entry.key.variant.as_deref() != variant
            {
                continue;
            }
            if entry_name == name {
                exact = Some((idx, entry_name));
                break;
            }
            if fallback.is_none() && entry_name.same_package(name) {
                fallback = Some((idx, entry_name));
            }
        }
        let (pos, cached_name) = exact.or(fallback)?;
        let cached_name = cached_name.clone();
        let entry = self.entries.remove(pos)?;
        self.entries.push_back(entry);
        Some(cached_name)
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

async fn keyed_lock<K: Eq + Hash + Clone>(locks: &KeyedLocks<K>, key: K) -> KeyedGuard<K> {
    let mutex = {
        let mut map = locks.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
            existing
        } else {
            let lock = Arc::new(Mutex::new(()));
            map.insert(key.clone(), Arc::downgrade(&lock));
            lock
        }
    };
    KeyedGuard {
        guard: Some(mutex.lock_owned().await),
        key,
        locks: Arc::clone(locks),
    }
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

    /// Resolves `(name, spec)` from the in-memory TTL cache or on-disk cached
    /// versions first, calling `resolve_remote` only on a cache miss.
    ///
    /// # Errors
    ///
    /// Returns any error produced by `resolve_remote` or a blocking worker task failure.
    pub async fn resolve_version<E, F, Fut>(
        &self,
        name: &CrateName,
        spec: &VersionSpec,
        resolve_remote: F,
    ) -> Result<CrateVersion, E>
    where
        E: From<CacheError>,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<CrateVersion, E>>,
    {
        let docs = CachedDocs::for_spec(spec);
        let cache_key = VersionCacheKey {
            normalized_name: name.normalized_key(),
            spec: spec.clone(),
            docs: docs.clone(),
        };
        if let Some(entry) = self.cached_version(&cache_key) {
            return Ok(entry.version);
        }
        if let Some(local) = self.find_cached_crate(name, spec, docs).await? {
            self.store_cached_version(cache_key, Some(local.name), local.version.clone());
            return Ok(local.version);
        }
        let version = resolve_remote().await?;
        // Remote closure returns only a version, not a canonical name; record `None` so
        // `resolve_crate_for` never inherits an uncanonicalized caller spelling.
        self.store_cached_version(cache_key, None, version.clone());
        Ok(version)
    }

    /// Resolves `(name, spec)` to a canonical [`ResolvedCrate`] using [`CachedDocs::for_spec`].
    pub(crate) async fn resolve_crate<E, F, Fut>(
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
        self.resolve_crate_for(name, spec, CachedDocs::for_spec(spec), resolve_remote)
            .await
    }

    /// Resolves `(name, spec)` to a canonical [`ResolvedCrate`] from the in-memory TTL cache
    /// or on-disk cache first, calling `resolve_remote` only on a cache miss.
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
        if let Some(entry) = self.cached_version(&cache_key)
            && let Some(canonical_name) = entry.canonical_name
        {
            return Ok(ResolvedCrate {
                name: canonical_name,
                version: entry.version,
            });
        }

        if let Some(local) = self.find_cached_crate(name, spec, docs).await? {
            self.store_cached_version(cache_key, Some(local.name.clone()), local.version.clone());
            return Ok(local);
        }

        let resolved = resolve_remote().await?;
        self.store_cached_version(
            cache_key,
            Some(resolved.name.clone()),
            resolved.version.clone(),
        );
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
        let guard = keyed_lock(&self.slot_locks, slot.clone()).await;
        let file = acquire_file_lock(self.lock_file("slot-", &slot.lock_tag())).await?;
        Ok(SlotLock {
            _file: file,
            _guard: guard,
        })
    }

    fn lock_file(&self, prefix: &str, tag: &str) -> PathBuf {
        self.root.join("locks").join(format!(
            "{prefix}{}.lock",
            short_sha256_hex(tag.as_bytes(), 16)
        ))
    }

    fn cached_version(&self, key: &VersionCacheKey) -> Option<CachedVersion> {
        let now = Instant::now();
        let mut map = self.versions.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, entry| entry.expires_at > now);
        map.get(key).cloned()
    }

    fn store_cached_version(
        &self,
        key: VersionCacheKey,
        canonical_name: Option<CrateName>,
        version: CrateVersion,
    ) {
        let expires_at = Instant::now() + VERSION_RESOLUTION_TTL;
        let mut map = self.versions.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            key,
            CachedVersion {
                canonical_name,
                version,
                expires_at,
            },
        );
    }

    /// Returns the version matching `spec` whose exact `crates/<name>/` slot holds `docs`.
    pub(crate) async fn find_cached_version(
        &self,
        name: &CrateName,
        spec: &VersionSpec,
        docs: CachedDocs,
    ) -> Result<Option<CrateVersion>, CacheError> {
        if let VersionSpec::Exact(ver) = spec {
            let exact = CrateVersion::new(ver.clone());
            let slot = CacheSlot::registry(name.clone(), exact.clone());
            let variant = match &docs {
                CachedDocs::Variant(key) => Some(key.as_str()),
                CachedDocs::Automatic | CachedDocs::Readable | CachedDocs::Any => None,
            };
            if let Ok(key) = CacheKey::new(slot.clone(), None, variant)
                && self.lru.lock().await.get(&key).is_some()
            {
                return Ok(Some(exact));
            }
            let dir = self.slot_dir(&slot);
            let exists = tokio::task::spawn_blocking(move || docs.is_cached_in(&dir)).await?;
            return Ok(exists.then_some(exact));
        }
        let root = self.root.clone();
        let name_c = name.clone();
        let spec_c = spec.clone();
        tokio::task::spawn_blocking(move || {
            let versions = cached_versions_in_dir(&root, &name_c, &docs);
            spec_c.select(&versions)
        })
        .await
        .map_err(CacheError::from)
    }

    /// Returns the cached crate name and version matching `(name, spec)` whose slot holds `docs`.
    ///
    /// Matches on-disk directory entries modulo ASCII case and `-`/`_` so alternate spellings
    /// and existing pre-canonical caches share the same entry offline while always returning
    /// the true on-disk directory spelling (avoiding case-folding drift on APFS/NTFS).
    pub(crate) async fn find_cached_crate(
        &self,
        name: &CrateName,
        spec: &VersionSpec,
        docs: CachedDocs,
    ) -> Result<Option<ResolvedCrate>, CacheError> {
        match spec {
            VersionSpec::Exact(ver) => {
                self.find_cached_exact(name, CrateVersion::new(ver.clone()), docs)
                    .await
            }
            VersionSpec::Latest | VersionSpec::Req(_) => {
                self.find_cached_non_exact(name, spec, docs).await
            }
        }
    }

    async fn find_cached_exact(
        &self,
        name: &CrateName,
        exact: CrateVersion,
        docs: CachedDocs,
    ) -> Result<Option<ResolvedCrate>, CacheError> {
        let variant = match &docs {
            CachedDocs::Variant(key) => Some(key.as_str()),
            CachedDocs::Automatic | CachedDocs::Readable | CachedDocs::Any => None,
        };
        if let Some(cached_name) = self
            .lru
            .lock()
            .await
            .get_matching_registry(name, &exact, variant)
        {
            return Ok(Some(ResolvedCrate {
                name: cached_name,
                version: exact,
            }));
        }
        let root = self.root.clone();
        let name_c = name.clone();
        let exact_c = exact.clone();
        let found = tokio::task::spawn_blocking(move || {
            matching_package_cache_dirs(&root, &name_c)
                .into_iter()
                .find(|cand| {
                    let dir = CacheSlot::registry(cand.clone(), exact_c.clone()).dir(&root);
                    docs.is_cached_in(&dir)
                })
        })
        .await?;
        Ok(found.map(|cached_name| ResolvedCrate {
            name: cached_name,
            version: exact,
        }))
    }

    async fn find_cached_non_exact(
        &self,
        name: &CrateName,
        spec: &VersionSpec,
        docs: CachedDocs,
    ) -> Result<Option<ResolvedCrate>, CacheError> {
        let root = self.root.clone();
        let name_c = name.clone();
        let spec_c = spec.clone();
        tokio::task::spawn_blocking(move || {
            let mut candidates: Vec<(CrateName, Version)> = Vec::new();
            for cand in matching_package_cache_dirs(&root, &name_c) {
                for ver in cached_versions_in_dir(&root, &cand, &docs) {
                    candidates.push((cand.clone(), ver));
                }
            }
            let versions: Vec<Version> = candidates.iter().map(|(_, v)| v.clone()).collect();
            let picked = spec_c.select(&versions)?;
            let owner = candidates
                .into_iter()
                .find(|(_, v)| v == picked.as_semver())
                .map(|(cand, _)| cand)?;
            Some(ResolvedCrate {
                name: owner,
                version: picked,
            })
        })
        .await
        .map_err(CacheError::from)
    }
}

fn cached_versions_in_dir(root: &Path, name: &CrateName, docs: &CachedDocs) -> Vec<Version> {
    let crate_dir = root.join("crates").join(name.as_str());
    let Ok(entries) = fs::read_dir(&crate_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| docs.is_cached_in(&entry.path()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|raw| Version::parse(&raw).ok())
        .collect()
}

/// Returns on-disk entry names under `root/crates/` whose exact filenames parse as valid
/// [`CrateName`]s matching `name` modulo ASCII case and `-`/`_`.
///
/// An exact-spelling entry is sorted first, followed by other matching entries in
/// lexicographical order, with no duplicates.
pub(crate) fn matching_package_cache_dirs(root: &Path, name: &CrateName) -> Vec<CrateName> {
    let Ok(entries) = fs::read_dir(root.join("crates")) else {
        return Vec::new();
    };
    let mut dirs: Vec<CrateName> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|raw| {
            raw.parse::<CrateName>()
                .ok()
                .filter(|cand| cand.as_str() == raw && cand.same_package(name))
        })
        .collect();
    dirs.sort_by(|a, b| {
        (a != name)
            .cmp(&(b != name))
            .then_with(|| a.as_str().cmp(b.as_str()))
    });
    dirs.dedup();
    dirs
}

impl CachedDocs {
    /// Returns the cached-docs requirement for resolving `spec`: an exact version is the
    /// answer either way, so any cached docs spare the remote lookup.
    pub(crate) fn for_spec(spec: &VersionSpec) -> Self {
        match spec {
            VersionSpec::Exact(_) => Self::Any,
            VersionSpec::Latest | VersionSpec::Req(_) => Self::Automatic,
        }
    }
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

async fn acquire_file_lock(path: PathBuf) -> Result<File, CacheError> {
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io_err(parent))?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(io_err(&path))?;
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

    #[tokio::test]
    async fn resolve_version_does_not_poison_canonical_ttl_and_evict_clears_aliases() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::TempDir::new().unwrap();
        let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
        let under: CrateName = "futures_util".parse().unwrap();
        let dash: CrateName = "futures-util".parse().unwrap();
        let v31 = CrateVersion::new("0.3.31".parse().unwrap());

        // 1. A remote `resolve_version` miss records version-only (no canonical name):
        // subsequent `resolve_version` calls hit that TTL across spellings, while
        // `resolve_crate` still runs its canonical resolver and never inherits `futures_util`.
        let v = cache
            .resolve_version::<CacheError, _, _>(&under, &VersionSpec::Latest, || async {
                Ok(v31.clone())
            })
            .await
            .unwrap();
        assert_eq!(v, v31);
        let v_hit = cache
            .resolve_version::<CacheError, _, _>(&dash, &VersionSpec::Latest, || async {
                panic!("must hit version-only TTL cache across spellings")
            })
            .await
            .unwrap();
        assert_eq!(v_hit, v31);

        let remote_calls = AtomicUsize::new(0);
        let resolved = cache
            .resolve_crate::<CacheError, _, _>(&under, &VersionSpec::Latest, || async {
                remote_calls.fetch_add(1, Ordering::SeqCst);
                Ok(ResolvedCrate {
                    name: dash.clone(),
                    version: v31.clone(),
                })
            })
            .await
            .unwrap();
        assert_eq!(remote_calls.load(Ordering::SeqCst), 1);
        assert_eq!(resolved.name, dash);

        // 2. Subsequent `resolve_crate` under either spelling hits the shared TTL entry.
        let hit = cache
            .resolve_crate::<CacheError, _, _>(&dash, &VersionSpec::Latest, || async {
                panic!("must hit TTL cache across spellings")
            })
            .await
            .unwrap();
        assert_eq!(hit, resolved);

        // 3. Remove disk files immediately after loading so the exact lookup can succeed ONLY
        // via the warm LRU entry across alternate spellings, then verify `evict` clears both.
        cache
            .get_or_load::<CacheError, _, _>(&dash, &v31, || async { Ok(MINIMAL.to_vec()) })
            .await
            .unwrap();
        fs::remove_dir_all(dir.path().join("crates")).unwrap();
        let exact_spec = VersionSpec::Exact(v31.as_semver().clone());
        let lru_hit = cache
            .find_cached_crate(&under, &exact_spec, CachedDocs::Any)
            .await
            .unwrap()
            .expect("warm LRU hit across alternate spelling without disk files");
        assert_eq!(lru_hit.name, dash);
        assert_eq!(lru_hit.version, v31);

        cache.evict(&under, None).await;
        assert!(
            cache
                .find_cached_crate(&dash, &exact_spec, CachedDocs::Any)
                .await
                .unwrap()
                .is_none(),
            "evict under alternate spelling must clear LRU"
        );
        let after_evict = cache
            .resolve_crate::<CacheError, _, _>(&dash, &VersionSpec::Latest, || async {
                remote_calls.fetch_add(1, Ordering::SeqCst);
                Ok(ResolvedCrate {
                    name: dash.clone(),
                    version: v31.clone(),
                })
            })
            .await
            .unwrap();
        assert_eq!(after_evict.name, dash);
        assert_eq!(
            remote_calls.load(Ordering::SeqCst),
            2,
            "evict under alternate spelling must clear versions TTL"
        );
    }

    #[tokio::test]
    async fn find_cached_crate_preserves_on_disk_casing_picks_newest_and_ignores_padded_dirs() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);

        // 1. Mixed-case on-disk directory `Inflector` returns true on-disk casing even when
        // queried as `inflector` on case-insensitive filesystems (macOS APFS / Windows NTFS).
        let inflector_path = dir.path().join("crates/Inflector/0.11.4/docs.json");
        write_atomic(&inflector_path, MINIMAL).unwrap();
        let lower: CrateName = "inflector".parse().unwrap();
        let exact = VersionSpec::Exact("0.11.4".parse().unwrap());
        assert_eq!(
            cache
                .find_cached_crate(&lower, &exact, CachedDocs::Any)
                .await
                .unwrap()
                .unwrap()
                .name
                .as_str(),
            "Inflector"
        );
        assert_eq!(
            cache
                .find_cached_crate(&lower, &VersionSpec::Latest, CachedDocs::Readable)
                .await
                .unwrap()
                .unwrap()
                .name
                .as_str(),
            "Inflector"
        );

        // 2. Non-exact lookup selects the newest/stable version across all matching dirs
        // rather than getting stuck on an older or prerelease exact-spelling directory.
        write_atomic(
            &dir.path().join("crates/futures_util/0.3.30/docs.json"),
            MINIMAL,
        )
        .unwrap();
        write_atomic(
            &dir.path().join("crates/futures-util/0.3.31/docs.json"),
            MINIMAL,
        )
        .unwrap();
        // Stray whitespace-padded dir name must be ignored, not aliased.
        write_atomic(
            &dir.path().join("crates/ padded-only /9.9.9/docs.json"),
            MINIMAL,
        )
        .unwrap();
        assert!(
            matching_package_cache_dirs(dir.path(), &"padded-only".parse().unwrap()).is_empty()
        );

        let under: CrateName = "futures_util".parse().unwrap();
        let picked = cache
            .find_cached_crate(&under, &VersionSpec::Latest, CachedDocs::Readable)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(picked.name.as_str(), "futures-util");
        assert_eq!(picked.version.to_string(), "0.3.31");

        // Exact version on disk with alternate spelling hits cold cache.
        let exact_31 = VersionSpec::Exact("0.3.31".parse().unwrap());
        let cold_exact = cache
            .find_cached_crate(&under, &exact_31, CachedDocs::Any)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cold_exact.name.as_str(), "futures-util");
    }
}
